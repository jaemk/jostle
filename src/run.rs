//! Starts the command under some conditions, limits it, captures what it says, and cleans up
//! everything that it started.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::available;
use crate::condition::Condition;
use crate::filter::{Plan, Prepared, Supervisor};
use crate::rng::Rng;

/// Set by the handler of Ctrl-C and `SIGTERM`.
pub static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// The most output that one run keeps: its last part.
const KEEP_OUTPUT: usize = 4 << 20;

#[derive(Clone, Debug, PartialEq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
    /// Stopped for taking longer than the limit.
    Slow,
}

impl Exit {
    pub fn passed(&self) -> bool {
        *self == Exit::Code(0)
    }

    /// For grouping and for lists.
    pub fn short(&self) -> String {
        match self {
            Exit::Code(c) => format!("exit {c}"),
            Exit::Signal(s) => format!("signal {s}"),
            Exit::Slow => "too slow".to_string(),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Exit::Code(c) => format!("exited with status {c}"),
            Exit::Signal(s) => format!("was ended by signal {s} ({})", signal_name(*s)),
            Exit::Slow => "was stopped for taking too long".to_string(),
        }
    }
}

pub fn signal_name(signal: i32) -> &'static str {
    match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGALRM => "SIGALRM",
        libc::SIGTERM => "SIGTERM",
        _ => "signal",
    }
}

#[derive(Clone, Debug)]
pub struct RunResult {
    pub exit: Exit,
    pub output: String,
    pub time: Duration,
    /// Jostle was interrupted during the run, which then says nothing.
    pub interrupted: bool,
    /// How many calls of the command the filter held and looked at, and how many of them it
    /// could not look into.
    pub filtered: usize,
    pub unreadable: usize,
}

/// The command could not be started.
#[derive(Clone, Debug, PartialEq)]
pub struct StartError(pub String);

/// Something that runs the command under conditions. The search takes one as a parameter.
pub trait Runner {
    fn run(&mut self, conditions: &[Condition], limit: Duration) -> Result<RunResult, StartError>;
}

/// What a set of conditions asks of one run.
#[derive(Clone, Debug, Default)]
struct Setup {
    quota: Option<u32>,
    cores: Option<u32>,
    busy: Option<u32>,
    together: u32,
    plan: Plan,
    zone: Option<String>,
    clock: Option<String>,
}

fn setup(conditions: &[Condition], now: i64) -> Setup {
    let mut s = Setup {
        together: 1,
        plan: Plan::from_conditions(conditions),
        ..Setup::default()
    };
    for condition in conditions {
        match condition {
            Condition::Cpu(p) => s.quota = Some(*p),
            Condition::Cores(n) => s.cores = Some(*n),
            Condition::Busy(n) => s.busy = Some(*n),
            Condition::Together(n) => s.together = *n,
            Condition::Zone(z) => s.zone = Some(z.clone()),
            Condition::Clock(None) => s.clock = Some(crate::condition::last_second_of_month(now)),
            Condition::Clock(Some(d)) => s.clock = crate::condition::parse_date(d),
            _ => {}
        }
    }
    s
}

pub struct Real {
    command: Vec<String>,
    rng: Rng,
    allowed: Vec<usize>,
}

impl Real {
    pub fn new(command: Vec<String>, rng: Rng) -> Real {
        // Everything that the command leaves behind comes to jostle, which ends it.
        // SAFETY: plain prctl.
        unsafe {
            libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
        }
        Real {
            command,
            rng,
            allowed: allowed_cpus(),
        }
    }
}

impl Runner for Real {
    fn run(&mut self, conditions: &[Condition], limit: Duration) -> Result<RunResult, StartError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let s = setup(conditions, now);
        let (command_cpus, spinner_cpu) = self.pick_cpus(&s);
        let started = Instant::now();
        let spinners: Vec<libc::pid_t> = match (s.busy, spinner_cpu) {
            (Some(n), Some(cpu)) => (0..n).filter_map(|_| spawn_spinner(cpu)).collect(),
            _ => Vec::new(),
        };
        let mut copies: Vec<Copy> = Vec::new();
        let mut failure = None;
        for _ in 0..s.together {
            match self.start_copy(&s, &command_cpus) {
                Ok(copy) => copies.push(copy),
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = failure {
            finish_all(&mut copies, &spinners);
            return Err(e);
        }
        let deadline = started + limit;
        let timed_out = wait_for(&mut copies, deadline);
        let interrupted = INTERRUPTED.load(Ordering::SeqCst);
        let time = started.elapsed();
        finish_all(&mut copies, &spinners);
        Ok(combine(copies, timed_out, interrupted, time))
    }
}

impl Real {
    /// The CPUs of the command, and the one that the busy programs sit on.
    fn pick_cpus(&mut self, s: &Setup) -> (Vec<usize>, Option<usize>) {
        let all = &self.allowed;
        if all.is_empty() {
            return (Vec::new(), None);
        }
        let take = match (s.cores, s.busy) {
            (Some(n), _) => (n as usize).min(all.len()),
            (None, Some(_)) => 1,
            (None, None) => return (Vec::new(), None),
        };
        let first = self.rng.below(all.len());
        let cpus: Vec<usize> = (0..take).map(|i| all[(first + i) % all.len()]).collect();
        let spinner = s.busy.map(|_| cpus[0]);
        (cpus, spinner)
    }

    fn start_copy(&mut self, s: &Setup, cpus: &[usize]) -> Result<Copy, StartError> {
        let mut argv: Vec<String> = Vec::new();
        if let Some(percent) = s.quota {
            argv.extend(
                ["systemd-run", "--user", "--scope", "-q", "-p"]
                    .iter()
                    .map(|a| a.to_string()),
            );
            argv.push(format!("CPUQuota={percent}%"));
            argv.push("--".to_string());
        }
        argv.extend(self.command.iter().cloned());

        let (read, write) =
            pipe().map_err(|e| StartError(format!("no pipe for the output: {e}")))?;
        let write2 = write
            .try_clone()
            .map_err(|e| StartError(format!("no pipe for the output: {e}")))?;
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::from(write))
            .stderr(Stdio::from(write2))
            .process_group(0);
        if let Some(zone) = &s.zone {
            command.env("TZ", zone);
        }
        if let Some(date) = &s.clock
            && let Some(lib) = available::faketime_library()
        {
            let preload = match std::env::var("LD_PRELOAD") {
                Ok(old) if !old.is_empty() => format!("{} {old}", lib.display()),
                _ => lib.display().to_string(),
            };
            command.env("LD_PRELOAD", preload);
            command.env("FAKETIME", format!("@{date}"));
            command.env("FAKETIME_DID_REEXEC", "true");
        }
        let cpu_set = cpu_set(cpus);
        let set_cpus = !cpus.is_empty();
        // SAFETY: the closure calls only prctl and sched_setaffinity, which are safe between
        // fork and exec.
        unsafe {
            command.pre_exec(move || {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
                if set_cpus
                    && libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &cpu_set)
                        != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut supervisor = None;
        if !s.plan.is_empty() {
            let mut prepared =
                Prepared::new(&s.plan).map_err(|e| StartError(format!("seccomp setup: {e}")))?;
            let from_child = prepared.take_parent_end();
            supervisor = Some(
                Supervisor::start(s.plan.clone(), from_child, self.rng.next_u64())
                    .map_err(|e| StartError(format!("seccomp listener: {e}")))?,
            );
            let prepared = Arc::new(prepared);
            let for_child = prepared.clone();
            // SAFETY: `install` makes only system calls and no allocation.
            unsafe {
                command.pre_exec(move || for_child.install());
            }
            let spawned = command.spawn();
            drop(command);
            drop(prepared);
            return finish_start(spawned, &argv, read, supervisor);
        }
        let spawned = command.spawn();
        drop(command);
        finish_start(spawned, &argv, read, supervisor)
    }
}

fn finish_start(
    spawned: io::Result<std::process::Child>,
    argv: &[String],
    read: OwnedFd,
    supervisor: Option<Supervisor>,
) -> Result<Copy, StartError> {
    match spawned {
        Ok(child) => {
            let pid = child.id() as libc::pid_t;
            // Waited for by pid below; the Child must not wait for itself.
            std::mem::forget(child);
            set_nonblocking(read.as_raw_fd());
            Ok(Copy {
                pid,
                pidfd: pidfd_open(pid),
                read: Some(read),
                output: Vec::new(),
                status: None,
                supervisor,
                counts: (0, 0),
            })
        }
        Err(e) => {
            if let Some(s) = supervisor {
                s.finish();
            }
            Err(StartError(start_message(&argv[0], &e)))
        }
    }
}

fn start_message(program: &str, e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => format!(
            "can't start '{program}': not found. Check the name, and that it is in a directory of PATH"
        ),
        io::ErrorKind::PermissionDenied => format!(
            "can't start '{program}': permission denied. Check that the file can be run (chmod +x)"
        ),
        _ => format!("can't start '{program}': {e}"),
    }
}

/// One copy of the command that is running.
struct Copy {
    pid: libc::pid_t,
    pidfd: Option<OwnedFd>,
    read: Option<OwnedFd>,
    output: Vec<u8>,
    status: Option<libc::c_int>,
    supervisor: Option<Supervisor>,
    /// From the supervisor, once it is finished.
    counts: (usize, usize),
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: room for two descriptors.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both are new.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn set_nonblocking(fd: RawFd) {
    // SAFETY: fcntl on a descriptor that we own.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
}

fn pidfd_open(pid: libc::pid_t) -> Option<OwnedFd> {
    // SAFETY: pidfd_open takes a pid and flags and returns a new descriptor.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    // SAFETY: a non-negative result is a new descriptor.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

fn cpu_set(cpus: &[usize]) -> libc::cpu_set_t {
    // SAFETY: an all-zero cpu_set_t is the empty set.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    for cpu in cpus {
        // SAFETY: `set` is a valid set, and the CPU numbers are below its size.
        unsafe { libc::CPU_SET(*cpu, &mut set) };
    }
    set
}

/// The CPUs that jostle itself may run on.
pub fn allowed_cpus() -> Vec<usize> {
    // SAFETY: the kernel fills the set.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return Vec::new();
        }
        (0..libc::CPU_SETSIZE as usize)
            .filter(|c| libc::CPU_ISSET(*c, &set))
            .collect()
    }
}

/// A process that never rests, on one CPU, in a session of its own, that ends when jostle does.
fn spawn_spinner(cpu: usize) -> Option<libc::pid_t> {
    let set = cpu_set(&[cpu]);
    // SAFETY: the child calls only system calls and then loops. The parent's other threads do
    // not exist in it.
    unsafe {
        let parent = libc::getpid();
        match libc::fork() {
            -1 => None,
            0 => {
                libc::setsid();
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
                if libc::getppid() != parent {
                    libc::_exit(0);
                }
                libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
                loop {
                    std::hint::spin_loop();
                }
            }
            pid => Some(pid),
        }
    }
}

/// Waits until every copy has ended, the deadline has passed, or jostle is interrupted.
/// Returns true for the deadline.
fn wait_for(copies: &mut [Copy], deadline: Instant) -> bool {
    loop {
        let mut fds: Vec<libc::pollfd> = Vec::new();
        let mut owners: Vec<(usize, bool)> = Vec::new();
        for (i, copy) in copies.iter().enumerate() {
            if let Some(read) = &copy.read {
                fds.push(poll_for(read.as_raw_fd()));
                owners.push((i, true));
            }
            if copy.status.is_none()
                && let Some(pidfd) = &copy.pidfd
            {
                fds.push(poll_for(pidfd.as_raw_fd()));
                owners.push((i, false));
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if INTERRUPTED.load(Ordering::SeqCst) {
            return false;
        }
        if remaining.is_zero() {
            return true;
        }
        // Without a pidfd the exit is found by looking now and then.
        let step = remaining.min(Duration::from_millis(100)).as_millis() as libc::c_int;
        // SAFETY: valid pollfd structures.
        unsafe {
            libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, step.max(1));
        }
        for (fd, (i, is_output)) in fds.iter().zip(&owners) {
            if fd.revents != 0 && *is_output {
                read_available(&mut copies[*i]);
            }
        }
        for copy in copies.iter_mut() {
            if copy.status.is_none() {
                copy.status = try_wait(copy.pid);
            }
        }
        if copies.iter().all(|c| c.status.is_some()) {
            return false;
        }
    }
}

fn poll_for(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

fn try_wait(pid: libc::pid_t) -> Option<libc::c_int> {
    let mut status = 0;
    // SAFETY: waitpid with a pointer to a local.
    let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
    (rc == pid).then_some(status)
}

/// Reads what is there, without waiting. Closes the pipe at its end.
fn read_available(copy: &mut Copy) {
    let Some(read) = &copy.read else { return };
    let mut buf = [0u8; 65536];
    loop {
        // SAFETY: reads into a local buffer of the length given.
        let n = unsafe { libc::read(read.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            copy.output.extend_from_slice(&buf[..n as usize]);
            if copy.output.len() > KEEP_OUTPUT * 2 {
                copy.output.drain(..copy.output.len() - KEEP_OUTPUT);
            }
        } else if n == 0 {
            copy.read = None;
            return;
        } else {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
    }
}

/// Ends everything that the copies and the spinners started, and collects the rest of the
/// output.
fn finish_all(copies: &mut [Copy], spinners: &[libc::pid_t]) {
    for copy in copies.iter() {
        // SAFETY: signals a group that jostle created.
        unsafe {
            libc::kill(-copy.pid, libc::SIGKILL);
        }
    }
    kill_descendants();
    for copy in copies.iter_mut() {
        if copy.status.is_none() {
            let mut status = 0;
            // SAFETY: waitpid with a pointer to a local; the process has been killed.
            let rc = unsafe { libc::waitpid(copy.pid, &mut status, 0) };
            if rc == copy.pid {
                copy.status = Some(status);
            }
        }
    }
    for pid in spinners {
        // SAFETY: our own child.
        unsafe {
            libc::kill(*pid, libc::SIGKILL);
            libc::waitpid(*pid, std::ptr::null_mut(), 0);
        }
    }
    for copy in copies.iter_mut() {
        // Everything that held the pipe is gone, so it ends.
        read_available(copy);
        if let Some(s) = copy.supervisor.take() {
            copy.counts = s.finish();
        }
    }
}

/// Ends all that is below jostle in the process tree: what the command started and what has
/// left its group (those come to jostle, which is the subreaper), then reaps it.
pub fn kill_descendants() {
    // SAFETY: getpid has no arguments.
    let me = unsafe { libc::getpid() };
    for _ in 0..50 {
        let found = descendants(me);
        if found.is_empty() {
            return;
        }
        for pid in &found {
            // SAFETY: kill of a process that is below us.
            unsafe {
                libc::kill(*pid, libc::SIGKILL);
            }
        }
        for pid in &found {
            // Only our children can be reaped; the rest come to us when their parent is gone.
            // SAFETY: waitpid with a null status.
            unsafe {
                libc::waitpid(*pid, std::ptr::null_mut(), libc::WNOHANG);
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The pids below `root`, found by walking `/proc` by parent.
fn descendants(root: libc::pid_t) -> Vec<libc::pid_t> {
    let mut children: std::collections::HashMap<libc::pid_t, Vec<libc::pid_t>> =
        std::collections::HashMap::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    for entry in dir.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        if let Some(parent) = parent_of(pid) {
            children.entry(parent).or_default().push(pid);
        }
    }
    let mut found = Vec::new();
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        for child in children.get(&pid).into_iter().flatten() {
            found.push(*child);
            stack.push(*child);
        }
    }
    found
}

/// The parent in `/proc/PID/stat`, whose second field is a name that can hold anything.
fn parent_of(pid: libc::pid_t) -> Option<libc::pid_t> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_name = &stat[stat.rfind(')')? + 1..];
    after_name.split_whitespace().nth(1)?.parse().ok()
}

fn combine(copies: Vec<Copy>, timed_out: bool, interrupted: bool, time: Duration) -> RunResult {
    let exit_of = |c: &Copy| match c.status {
        Some(s) if libc::WIFEXITED(s) => Exit::Code(libc::WEXITSTATUS(s)),
        Some(s) if libc::WIFSIGNALED(s) => Exit::Signal(libc::WTERMSIG(s)),
        _ => Exit::Code(-1),
    };
    let text = |c: &Copy| String::from_utf8_lossy(&c.output).into_owned();
    let filtered = copies.iter().map(|c| c.counts.0).sum();
    let unreadable = copies.iter().map(|c| c.counts.1).sum();
    let failing: Vec<&Copy> = copies.iter().filter(|c| !exit_of(c).passed()).collect();
    let (exit, output) = if timed_out {
        (Exit::Slow, copies.iter().map(text).collect::<String>())
    } else if let Some(first) = failing.first() {
        (exit_of(first), failing.iter().map(|c| text(c)).collect())
    } else {
        (Exit::Code(0), copies.iter().map(text).collect())
    };
    RunResult {
        exit,
        output,
        time,
        interrupted,
        filtered,
        unreadable,
    }
}

/// Handles Ctrl-C and `SIGTERM` by setting `INTERRUPTED`; a second Ctrl-C ends jostle at once.
pub fn install_interrupt_handler() {
    extern "C" fn handler(_: libc::c_int) {
        if INTERRUPTED.swap(true, Ordering::SeqCst) {
            // SAFETY: _exit is async-signal-safe.
            unsafe { libc::_exit(130) };
        }
    }
    // SAFETY: installs an async-signal-safe handler.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditions_become_a_setup() {
        let parse = |t: &str| Condition::parse(t).unwrap();
        let s = setup(
            &[
                parse("cpu=40"),
                parse("disk"),
                parse("together=3"),
                parse("zone=UTC"),
            ],
            0,
        );
        assert_eq!(s.quota, Some(40));
        assert_eq!(s.together, 3);
        assert_eq!(s.zone.as_deref(), Some("UTC"));
        assert!(s.plan.disk.is_some());
        let s = setup(&[parse("clock")], 1_798_664_400);
        assert_eq!(s.clock.as_deref(), Some("2026-12-31 23:59:59"));
        assert_eq!(setup(&[], 0).together, 1);
    }

    #[test]
    fn exits_are_described() {
        assert!(Exit::Code(0).passed());
        assert!(!Exit::Code(1).passed());
        assert!(!Exit::Slow.passed());
        assert_eq!(Exit::Code(3).short(), "exit 3");
        assert_eq!(
            Exit::Signal(11).describe(),
            "was ended by signal 11 (SIGSEGV)"
        );
    }

    #[test]
    fn the_process_tree_is_read_from_proc() {
        // SAFETY: getpid has no arguments.
        let me = unsafe { libc::getpid() };
        let child = Command::new("sleep").arg("5").spawn().unwrap();
        let found = descendants(me);
        assert!(found.contains(&(child.id() as libc::pid_t)));
        assert_eq!(parent_of(child.id() as libc::pid_t), Some(me));
        let mut child = child;
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_missing_program_says_what_to_do() {
        let e = io::Error::from(io::ErrorKind::NotFound);
        assert!(start_message("nope", &e).contains("Check the name"));
        let e = io::Error::from(io::ErrorKind::PermissionDenied);
        assert!(start_message("nope", &e).contains("chmod +x"));
    }
}
