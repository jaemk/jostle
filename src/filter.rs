//! The seccomp filter and the thread that answers for it.
//!
//! The filter is installed in the child before the command starts and is inherited by all
//! that the command starts. It stops the calls that a condition cares about and hands them to
//! a listener in jostle, which waits as long as the condition says and then lets the call
//! go on. What the filter holds back, and why:
//!
//! - `disk`: opening a file for writing, `mkdir`, `sync`, `rename`, and removal. Opening a file
//!   only for reading is held back too, except in the system directories (`SYSTEM_DIRS`), so
//!   that the start of a program, which opens its libraries, is not slowed.
//! - `net`: connect, accept, and the calls that send and receive. `read`, `write`, `readv`,
//!   `writev`, and `close` count only on a socket, which the listener finds by looking at
//!   `/proc/PID/fd/N`; the filter itself lets standard input, output, and error go by.
//! - `threads`: `clone`, `fork`, `futex` waits and wakes, and `sched_yield`.
//! - `offline`: `connect`, `sendto`, `sendmsg`, and `sendmmsg` with an address.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::condition::{Call, Condition, Delay, Kind};
use crate::rng::Rng;

pub const ALLOW: u32 = 0x7fff_0000;
pub const NOTIFY: u32 = 0x7fc0_0000;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const AUDIT_ARCH: u32 = 0;

/// Whether this build has syscall numbers to filter by.
pub const SUPPORTED: bool = cfg!(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_endian = "little"
));

/// Directories whose files are not held back when they are opened only for reading.
const SYSTEM_DIRS: [&str; 14] = [
    "/usr/",
    "/lib/",
    "/lib64/",
    "/bin/",
    "/sbin/",
    "/etc/",
    "/proc/",
    "/sys/",
    "/dev/",
    "/opt/",
    "/run/",
    "/snap/",
    "/var/lib/",
    "/var/cache/",
];

/// What the calls of a command are held back for.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub disk: Option<Delay>,
    pub net: Option<Delay>,
    pub threads: Option<Delay>,
    pub offline: bool,
}

impl Plan {
    pub fn from_conditions(conditions: &[Condition]) -> Plan {
        let mut plan = Plan::default();
        for condition in conditions {
            match condition {
                Condition::Disk(d) => plan.disk = Some(d.clone()),
                Condition::Net(d) => plan.net = Some(d.clone()),
                Condition::Threads(d) => plan.threads = Some(d.clone()),
                Condition::Offline => plan.offline = true,
                _ => {}
            }
        }
        plan
    }

    pub fn is_empty(&self) -> bool {
        *self == Plan::default()
    }

    fn applies(delay: &Option<Delay>, call: Call) -> bool {
        delay
            .as_ref()
            .is_some_and(|d| d.call.is_none_or(|c| c == call))
    }

    fn wants(&self, sys: Sys) -> bool {
        match sys {
            Sys::Futex => {
                Plan::applies(&self.threads, Call::Wait) || Plan::applies(&self.threads, Call::Wake)
            }
            _ => match sys.call() {
                (Kind::Disk, call) => Plan::applies(&self.disk, call),
                (Kind::Net, call) => {
                    Plan::applies(&self.net, call) || (self.offline && sys.has_address())
                }
                (Kind::Threads, call) => Plan::applies(&self.threads, call),
                _ => false,
            },
        }
    }
}

/// What a filtered system call is, for what the listener has to look at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sys {
    /// `openat`: path in argument 1, flags in 2.
    Openat,
    /// `open`: path in argument 0, flags in 1.
    Open,
    Creat,
    Openat2,
    Mkdir,
    Sync,
    Rename,
    Remove,
    Connect,
    Accept,
    SendTo,
    SendMsg,
    SendMMsg,
    RecvFrom,
    RecvMsg,
    RecvMMsg,
    Read,
    Write,
    Close,
    Clone,
    Futex,
    Yield,
}

impl Sys {
    /// The condition and the kind of call it is counted as.
    fn call(self) -> (Kind, Call) {
        match self {
            Sys::Openat | Sys::Open | Sys::Creat | Sys::Openat2 | Sys::Mkdir => {
                (Kind::Disk, Call::Open)
            }
            Sys::Sync => (Kind::Disk, Call::Sync),
            Sys::Rename => (Kind::Disk, Call::Rename),
            Sys::Remove => (Kind::Disk, Call::Remove),
            Sys::Connect => (Kind::Net, Call::Connect),
            Sys::Accept => (Kind::Net, Call::Accept),
            Sys::SendTo | Sys::SendMsg | Sys::SendMMsg | Sys::Write => (Kind::Net, Call::Send),
            Sys::RecvFrom | Sys::RecvMsg | Sys::RecvMMsg | Sys::Read => (Kind::Net, Call::Recv),
            Sys::Close => (Kind::Net, Call::Close),
            Sys::Clone => (Kind::Threads, Call::Start),
            Sys::Futex => (Kind::Threads, Call::Wait),
            Sys::Yield => (Kind::Threads, Call::Yield),
        }
    }

    /// Calls that can name a destination.
    fn has_address(self) -> bool {
        matches!(
            self,
            Sys::Connect | Sys::SendTo | Sys::SendMsg | Sys::SendMMsg
        )
    }

    /// Calls on a descriptor that is a socket only some of the time.
    fn on_any_fd(self) -> bool {
        matches!(self, Sys::Read | Sys::Write | Sys::Close)
    }
}

fn table() -> Vec<(i64, Sys)> {
    #[allow(unused_mut)]
    let mut t = vec![
        (libc::SYS_openat, Sys::Openat),
        (libc::SYS_openat2, Sys::Openat2),
        (libc::SYS_mkdirat, Sys::Mkdir),
        (libc::SYS_fsync, Sys::Sync),
        (libc::SYS_fdatasync, Sys::Sync),
        (libc::SYS_sync, Sys::Sync),
        (libc::SYS_syncfs, Sys::Sync),
        (libc::SYS_renameat2, Sys::Rename),
        (libc::SYS_unlinkat, Sys::Remove),
        (libc::SYS_connect, Sys::Connect),
        (libc::SYS_accept, Sys::Accept),
        (libc::SYS_accept4, Sys::Accept),
        (libc::SYS_sendto, Sys::SendTo),
        (libc::SYS_sendmsg, Sys::SendMsg),
        (libc::SYS_sendmmsg, Sys::SendMMsg),
        (libc::SYS_recvfrom, Sys::RecvFrom),
        (libc::SYS_recvmsg, Sys::RecvMsg),
        (libc::SYS_recvmmsg, Sys::RecvMMsg),
        (libc::SYS_read, Sys::Read),
        (libc::SYS_readv, Sys::Read),
        (libc::SYS_write, Sys::Write),
        (libc::SYS_writev, Sys::Write),
        (libc::SYS_close, Sys::Close),
        (libc::SYS_clone, Sys::Clone),
        (libc::SYS_clone3, Sys::Clone),
        (libc::SYS_futex, Sys::Futex),
        (libc::SYS_sched_yield, Sys::Yield),
    ];
    #[cfg(target_arch = "x86_64")]
    t.extend([
        (libc::SYS_open, Sys::Open),
        (libc::SYS_creat, Sys::Creat),
        (libc::SYS_mkdir, Sys::Mkdir),
        (libc::SYS_rename, Sys::Rename),
        (libc::SYS_unlink, Sys::Remove),
        (libc::SYS_rmdir, Sys::Remove),
        (libc::SYS_renameat, Sys::Rename),
        (libc::SYS_sync_file_range, Sys::Sync),
        (libc::SYS_fork, Sys::Clone),
        (libc::SYS_vfork, Sys::Clone),
    ]);
    // glibc renames with `renameat` there. The libc crate has no name for these two, so the
    // numbers are those of the kernel's `asm-generic/unistd.h`.
    #[cfg(target_arch = "aarch64")]
    t.extend([(38, Sys::Rename), (84, Sys::Sync)]);
    t
}

fn lookup(nr: i32) -> Option<Sys> {
    static MAP: OnceLock<HashMap<i64, Sys>> = OnceLock::new();
    MAP.get_or_init(|| table().into_iter().collect())
        .get(&i64::from(nr))
        .copied()
}

// Offsets into struct seccomp_data.
const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
const fn off_arg(i: u32) -> u32 {
    16 + 8 * i
}

// The classic BPF instructions that the program uses.
const LD_ABS: u16 = 0x20;
const ALU_AND: u16 = 0x54;
const JEQ: u16 = 0x15;
const JGT: u16 = 0x25;
const RET: u16 = 0x06;

fn insn(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

/// The filter. `ctl_fd` is the descriptor that the child sends the listener through: a
/// `sendmsg` on it goes by, since the listener is not served until it has been sent.
pub fn program(plan: &Plan, ctl_fd: u32) -> Vec<libc::sock_filter> {
    let mut wanted: BTreeMap<i64, Sys> = BTreeMap::new();
    for (nr, sys) in table() {
        if plan.wants(sys) {
            wanted.insert(nr, sys);
        }
    }
    let mut prog = vec![
        insn(LD_ABS, 0, 0, OFF_ARCH),
        insn(JEQ, 1, 0, AUDIT_ARCH),
        insn(RET, 0, 0, ALLOW),
        insn(LD_ABS, 0, 0, OFF_NR),
    ];
    for (nr, sys) in wanted {
        let block = block_for(sys, plan, ctl_fd);
        prog.push(insn(JEQ, 0, block.len() as u8, nr as u32));
        prog.extend(block);
    }
    prog.push(insn(RET, 0, 0, ALLOW));
    prog
}

fn block_for(sys: Sys, plan: &Plan, ctl_fd: u32) -> Vec<libc::sock_filter> {
    match sys {
        // Standard input, output, and error go by.
        s if s.on_any_fd() => vec![
            insn(LD_ABS, 0, 0, off_arg(0)),
            insn(JGT, 0, 1, 2),
            insn(RET, 0, 0, NOTIFY),
            insn(RET, 0, 0, ALLOW),
        ],
        Sys::SendMsg => vec![
            insn(LD_ABS, 0, 0, off_arg(0)),
            insn(JEQ, 0, 1, ctl_fd),
            insn(RET, 0, 0, ALLOW),
            insn(RET, 0, 0, NOTIFY),
        ],
        Sys::Futex => {
            let mut ops = Vec::new();
            if Plan::applies(&plan.threads, Call::Wait) {
                ops.extend([FUTEX_WAIT, FUTEX_WAIT_BITSET]);
            }
            if Plan::applies(&plan.threads, Call::Wake) {
                ops.extend([FUTEX_WAKE, FUTEX_WAKE_BITSET]);
            }
            let mut block = vec![
                insn(LD_ABS, 0, 0, off_arg(1)),
                insn(ALU_AND, 0, 0, FUTEX_CMD_MASK),
            ];
            for (i, op) in ops.iter().enumerate() {
                block.push(insn(JEQ, (ops.len() - i) as u8, 0, *op));
            }
            block.push(insn(RET, 0, 0, ALLOW));
            block.push(insn(RET, 0, 0, NOTIFY));
            block
        }
        _ => vec![insn(RET, 0, 0, NOTIFY)],
    }
}

const FUTEX_WAIT: u32 = 0;
const FUTEX_WAKE: u32 = 1;
const FUTEX_WAIT_BITSET: u32 = 9;
const FUTEX_WAKE_BITSET: u32 = 10;
const FUTEX_CMD_MASK: u32 = 0x7f;

// The kernel's structures and ioctl numbers for the listener.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Data {
    nr: i32,
    arch: u32,
    ip: u64,
    args: [u64; 6],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Notif {
    id: u64,
    pid: u32,
    flags: u32,
    data: Data,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Resp {
    id: u64,
    val: i64,
    error: i32,
    flags: u32,
}

const IOCTL_RECV: u64 = 0xC050_2100;
const IOCTL_SEND: u64 = 0xC018_2101;
const IOCTL_ID_VALID: u64 = 0x4008_2102;
const FLAG_CONTINUE: u32 = 1;

const SECCOMP_SET_MODE_FILTER: libc::c_long = 1;
const FLAG_NEW_LISTENER: libc::c_long = 1 << 3;
const FLAG_WAIT_KILLABLE_RECV: libc::c_long = 1 << 5;

/// Everything that the child needs between `fork` and `exec`, made beforehand so that the
/// child does nothing but system calls. The child's descriptors close when this is dropped,
/// which is after `spawn`.
pub struct Prepared {
    prog: Vec<libc::sock_filter>,
    ctl: OwnedFd,
    _child_end: OwnedFd,
    parent_end: Option<OwnedFd>,
}

impl Prepared {
    pub fn new(plan: &Plan) -> io::Result<Prepared> {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: `fds` has room for the two descriptors that socketpair fills in.
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both descriptors are new and owned by nothing else.
        let (parent_end, child_end) =
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        // A number that a program is unlikely to use, so that the filter can name it.
        // SAFETY: plain fcntl on a descriptor that we own.
        let ctl = unsafe { libc::fcntl(child_end.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 900) };
        if ctl < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fcntl returned a new descriptor.
        let ctl = unsafe { OwnedFd::from_raw_fd(ctl) };
        Ok(Prepared {
            prog: program(plan, ctl.as_raw_fd() as u32),
            ctl,
            _child_end: child_end,
            parent_end: Some(parent_end),
        })
    }

    /// The end that the listener comes back on, for `Supervisor::start`.
    pub fn take_parent_end(&mut self) -> OwnedFd {
        self.parent_end.take().expect("taken once")
    }

    /// Runs in the child between `fork` and `exec`: only system calls, no allocation.
    pub fn install(&self) -> io::Result<()> {
        // SAFETY: the calls below take no memory but what is passed, which lives as long as
        // `self`. After the filter is on, only the sendmsg on the control descriptor and
        // `_exit` are called, which the filter lets by or which do not wait.
        unsafe {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            let prog = libc::sock_fprog {
                len: self.prog.len() as u16,
                filter: self.prog.as_ptr().cast_mut(),
            };
            let mut fd = libc::syscall(
                libc::SYS_seccomp,
                SECCOMP_SET_MODE_FILTER,
                FLAG_NEW_LISTENER | FLAG_WAIT_KILLABLE_RECV,
                &prog as *const libc::sock_fprog,
            );
            if fd < 0 && *libc::__errno_location() == libc::EINVAL {
                fd = libc::syscall(
                    libc::SYS_seccomp,
                    SECCOMP_SET_MODE_FILTER,
                    FLAG_NEW_LISTENER,
                    &prog as *const libc::sock_fprog,
                );
            }
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // The listener closes at exec, so that it is not closed here: a close would be
            // held back under `net`.
            if self.send_listener(fd as RawFd) != 0 {
                libc::_exit(126);
            }
        }
        Ok(())
    }

    /// # Safety
    /// Only for `install`, in the child.
    unsafe fn send_listener(&self, listener: RawFd) -> libc::c_int {
        let mut byte = 0u8;
        let mut iov = libc::iovec {
            iov_base: (&mut byte as *mut u8).cast(),
            iov_len: 1,
        };
        let mut control = [0u64; 8];
        // SAFETY: `control` is aligned and large enough for one descriptor, and the msghdr
        // points only at locals that outlive the call.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(4) as _;
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(4) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), listener);
            let sent = libc::sendmsg(self.ctl.as_raw_fd(), &msg, 0);
            if sent == 1 { 0 } else { -1 }
        }
    }
}

/// How many calls the listener answered, and how many it could not look into.
#[derive(Default)]
pub struct Counters {
    pub seen: AtomicUsize,
    pub unreadable: AtomicUsize,
}

struct Shared {
    plan: Plan,
    listener: OnceLock<OwnedFd>,
    heap: Mutex<BinaryHeap<Reverse<(Instant, u64)>>>,
    wake: Condvar,
    done: AtomicBool,
    rng: Mutex<Rng>,
    locals: Vec<IpAddr>,
    counters: Counters,
}

/// The threads that serve a command's listener until `finish`.
pub struct Supervisor {
    shared: Arc<Shared>,
    stop: OwnedFd,
    threads: Vec<JoinHandle<()>>,
}

impl Supervisor {
    /// Starts at once, before the child exists, since the child cannot go on until it is
    /// served: the thread waits for the listener on `from_child`.
    pub fn start(plan: Plan, from_child: OwnedFd, seed: u64) -> io::Result<Supervisor> {
        // SAFETY: a new eventfd.
        let stop = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
        if stop < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: eventfd returned a new descriptor.
        let stop = unsafe { OwnedFd::from_raw_fd(stop) };
        let stop_for_thread = dup(&stop)?;
        let shared = Arc::new(Shared {
            locals: if plan.offline {
                local_addresses()
            } else {
                Vec::new()
            },
            plan,
            listener: OnceLock::new(),
            heap: Mutex::new(BinaryHeap::new()),
            wake: Condvar::new(),
            done: AtomicBool::new(false),
            rng: Mutex::new(Rng::new(seed)),
            counters: Counters::default(),
        });
        let receiver = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("jostle-listen".into())
                .spawn(move || receive_loop(&shared, from_child, stop_for_thread))?
        };
        let responder = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("jostle-answer".into())
                .spawn(move || answer_loop(&shared))?
        };
        Ok(Supervisor {
            shared,
            stop,
            threads: vec![receiver, responder],
        })
    }

    pub fn counters(&self) -> (usize, usize) {
        (
            self.shared.counters.seen.load(Ordering::Relaxed),
            self.shared.counters.unreadable.load(Ordering::Relaxed),
        )
    }

    pub fn finish(self) -> (usize, usize) {
        let counts = self.counters();
        {
            // Under the lock, so that the answering thread is not between its check and
            // its wait.
            let _heap = self.shared.heap.lock().unwrap();
            self.shared.done.store(true, Ordering::SeqCst);
        }
        let one = 1u64;
        // SAFETY: writes 8 bytes from a live local to our own eventfd.
        unsafe {
            libc::write(
                self.stop.as_raw_fd(),
                (&one as *const u64).cast(),
                std::mem::size_of::<u64>(),
            );
        }
        self.shared.wake.notify_all();
        for thread in self.threads {
            let _ = thread.join();
        }
        counts
    }
}

fn dup(fd: &OwnedFd) -> io::Result<OwnedFd> {
    fd.try_clone()
}

fn poll2(a: RawFd, b: RawFd) -> (i16, i16) {
    let mut fds = [
        libc::pollfd {
            fd: a,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: b,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: two valid pollfd structures.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return (fds[0].revents, fds[1].revents);
        }
    }
}

fn receive_loop(shared: &Shared, from_child: OwnedFd, stop: OwnedFd) {
    let Some(listener) = receive_listener(&from_child, &stop) else {
        return;
    };
    let fd = listener.as_raw_fd();
    // The listener is given out to the answering thread through the shared state.
    let _ = shared.listener.set(listener);
    // SAFETY: fcntl on a descriptor that we own.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    loop {
        let (events, stopped) = poll2(fd, stop.as_raw_fd());
        if stopped != 0 || shared.done.load(Ordering::SeqCst) {
            return;
        }
        if events & libc::POLLIN == 0 {
            if events != 0 {
                return;
            }
            continue;
        }
        let mut notif = Notif::default();
        // SAFETY: the ioctl fills a structure of the size that its number names.
        let rc = unsafe { libc::ioctl(fd, IOCTL_RECV as _, &mut notif as *mut Notif) };
        if rc != 0 {
            continue;
        }
        shared.counters.seen.fetch_add(1, Ordering::Relaxed);
        match shared.verdict(fd, &notif) {
            Verdict::Vanished => {}
            Verdict::Go => respond(fd, notif.id, 0),
            Verdict::Fail(errno) => respond(fd, notif.id, errno),
            Verdict::Late(time) => {
                shared
                    .heap
                    .lock()
                    .unwrap()
                    .push(Reverse((Instant::now() + time, notif.id)));
                shared.wake.notify_all();
            }
        }
    }
}

fn receive_listener(from_child: &OwnedFd, stop: &OwnedFd) -> Option<OwnedFd> {
    let (events, stopped) = poll2(from_child.as_raw_fd(), stop.as_raw_fd());
    if stopped != 0 || events == 0 {
        return None;
    }
    let mut byte = 0u8;
    let mut iov = libc::iovec {
        iov_base: (&mut byte as *mut u8).cast(),
        iov_len: 1,
    };
    let mut control = [0u64; 8];
    // SAFETY: the msghdr points at locals that outlive the call, and the control buffer is
    // aligned and large enough for one descriptor. The descriptor that arrives is ours.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&control) as _;
        if libc::recvmsg(from_child.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) <= 0 {
            return None;
        }
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() || (*cmsg).cmsg_type != libc::SCM_RIGHTS {
            return None;
        }
        let fd = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>());
        Some(OwnedFd::from_raw_fd(fd))
    }
}

fn respond(fd: RawFd, id: u64, errno: i32) {
    let mut resp = Resp {
        id,
        val: 0,
        error: -errno,
        flags: if errno == 0 { FLAG_CONTINUE } else { 0 },
    };
    // SAFETY: the ioctl reads a structure of the size that its number names. A notification
    // that is gone answers with an error that there is nothing to do about.
    unsafe {
        libc::ioctl(fd, IOCTL_SEND as _, &mut resp as *mut Resp);
    }
}

fn answer_loop(shared: &Shared) {
    let mut heap = shared.heap.lock().unwrap();
    loop {
        if shared.done.load(Ordering::SeqCst) {
            return;
        }
        let now = Instant::now();
        match heap.peek().copied() {
            None => heap = shared.wake.wait(heap).unwrap(),
            Some(Reverse((due, _))) if due > now => {
                heap = shared.wake.wait_timeout(heap, due - now).unwrap().0;
            }
            Some(Reverse((_, id))) => {
                heap.pop();
                if let Some(fd) = shared.listener.get() {
                    respond(fd.as_raw_fd(), id, 0);
                }
            }
        }
    }
}

enum Verdict {
    Go,
    Late(Duration),
    Fail(i32),
    /// The call has been ended while we looked at it.
    Vanished,
}

impl Shared {
    fn verdict(&self, fd: RawFd, n: &Notif) -> Verdict {
        let Some(sys) = lookup(n.data.nr) else {
            return Verdict::Go;
        };
        let pid = n.pid as i32;
        let valid = || id_valid(fd, n.id);
        if self.plan.offline && sys.has_address() {
            match self.destination(pid, sys, &n.data.args) {
                Err(()) => self.counters.unreadable.fetch_add(1, Ordering::Relaxed),
                Ok(true) => {
                    return if valid() {
                        Verdict::Fail(libc::ENETUNREACH)
                    } else {
                        Verdict::Vanished
                    };
                }
                Ok(false) => 0,
            };
        }
        let (kind, mut call) = sys.call();
        let delay = match kind {
            Kind::Disk => &self.plan.disk,
            Kind::Net => &self.plan.net,
            _ => &self.plan.threads,
        };
        let Some(delay) = delay.as_ref() else {
            return Verdict::Go;
        };
        if sys == Sys::Futex {
            call = match n.data.args[1] as u32 & FUTEX_CMD_MASK {
                FUTEX_WAIT | FUTEX_WAIT_BITSET => Call::Wait,
                FUTEX_WAKE | FUTEX_WAKE_BITSET => Call::Wake,
                _ => return Verdict::Go,
            };
        }
        if delay.call.is_some_and(|c| c != call) {
            return Verdict::Go;
        }
        let late = match sys {
            Sys::Openat | Sys::Open | Sys::Creat | Sys::Openat2 => {
                let held = self.open_is_held(pid, sys, &n.data.args);
                if !valid() {
                    return Verdict::Vanished;
                }
                held
            }
            s if s.on_any_fd() => {
                let socket = is_socket(pid, n.data.args[0]);
                if !valid() {
                    return Verdict::Vanished;
                }
                socket
            }
            _ => true,
        };
        if !late {
            return Verdict::Go;
        }
        let time = if kind == Kind::Threads {
            delay.time.mul_f64(self.rng.lock().unwrap().unit())
        } else {
            delay.time
        };
        Verdict::Late(time)
    }

    /// Whether an open is held back: any that writes, and one that reads outside of the system
    /// directories. A path that cannot be read is held back too.
    fn open_is_held(&self, pid: i32, sys: Sys, args: &[u64; 6]) -> bool {
        let (path, flags) = match sys {
            Sys::Openat => (args[1], Some(args[2] as i32)),
            Sys::Open => (args[0], Some(args[1] as i32)),
            Sys::Creat => (args[0], None),
            _ => {
                let how = read_memory(pid, args[2], 8);
                let flags = how.map(|b| u64::from_ne_bytes(b[..8].try_into().unwrap()) as i32);
                (args[1], flags)
            }
        };
        if flags.is_none_or(opens_for_writing) {
            return true;
        }
        match read_path(pid, path) {
            Some(path) => !is_system_path(&path),
            None => {
                self.counters.unreadable.fetch_add(1, Ordering::Relaxed);
                true
            }
        }
    }

    /// Whether a call goes to an address that is on another machine. `Err` when the address
    /// could not be read.
    fn destination(&self, pid: i32, sys: Sys, args: &[u64; 6]) -> Result<bool, ()> {
        let one = |ptr: u64, len: u64| -> Result<bool, ()> {
            if ptr == 0 {
                return Ok(false);
            }
            let bytes = read_memory(pid, ptr, (len as usize).min(128)).ok_or(())?;
            Ok(is_remote(&bytes, &self.locals))
        };
        match sys {
            Sys::Connect => one(args[1], args[2]),
            Sys::SendTo => one(args[4], args[5]),
            Sys::SendMsg => self.message_destination(pid, args[1]),
            _ => {
                // sendmmsg: an array of messages, each a msghdr and a length.
                let count = (args[2] as usize).min(64);
                for i in 0..count {
                    if self.message_destination(pid, args[1] + 64 * i as u64)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }

    fn message_destination(&self, pid: i32, header: u64) -> Result<bool, ()> {
        let head = read_memory(pid, header, 12).ok_or(())?;
        let name = u64::from_ne_bytes(head[..8].try_into().unwrap());
        let len = u64::from(u32::from_ne_bytes(head[8..12].try_into().unwrap()));
        if name == 0 {
            return Ok(false);
        }
        let bytes = read_memory(pid, name, (len as usize).min(128)).ok_or(())?;
        Ok(is_remote(&bytes, &self.locals))
    }
}

fn opens_for_writing(flags: i32) -> bool {
    flags & libc::O_ACCMODE != libc::O_RDONLY
        || flags & (libc::O_CREAT | libc::O_TRUNC | libc::O_APPEND) != 0
}

pub fn is_system_path(path: &str) -> bool {
    SYSTEM_DIRS.iter().any(|d| path.starts_with(d))
}

fn id_valid(fd: RawFd, id: u64) -> bool {
    let mut id = id;
    // SAFETY: the ioctl reads one u64.
    unsafe { libc::ioctl(fd, IOCTL_ID_VALID as _, &mut id as *mut u64) == 0 }
}

/// Whether descriptor `fd` of process `pid` is a socket.
fn is_socket(pid: i32, fd: u64) -> bool {
    std::fs::read_link(format!("/proc/{pid}/fd/{}", fd as i32))
        .is_ok_and(|target| target.to_string_lossy().starts_with("socket:"))
}

/// Reads up to `len` bytes of another process's memory; fewer if the end is not mapped.
pub fn read_memory(pid: i32, addr: u64, len: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; len];
    let local = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: len,
    };
    let remote = libc::iovec {
        iov_base: addr as usize as *mut libc::c_void,
        iov_len: len,
    };
    // SAFETY: `local` points at `buf`, which has `len` bytes; the remote range is only read
    // by the kernel.
    let got = unsafe { libc::process_vm_readv(pid, &local, 1, &remote, 1, 0) };
    if got <= 0 {
        return None;
    }
    buf.truncate(got as usize);
    Some(buf)
}

fn read_path(pid: i32, addr: u64) -> Option<String> {
    let bytes = read_memory(pid, addr, 256)?;
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    Some(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

/// Whether a socket address, as a program passes it to the kernel, is on another machine.
/// Loopback, this machine's own addresses, unix sockets, and netlink are not.
pub fn is_remote(addr: &[u8], locals: &[IpAddr]) -> bool {
    if addr.len() < 2 {
        return false;
    }
    let family = i32::from(u16::from_ne_bytes([addr[0], addr[1]]));
    match family {
        libc::AF_UNSPEC | libc::AF_UNIX | libc::AF_NETLINK => false,
        libc::AF_INET if addr.len() >= 8 => {
            let ip = Ipv4Addr::new(addr[4], addr[5], addr[6], addr[7]);
            !is_local(IpAddr::V4(ip), locals)
        }
        libc::AF_INET6 if addr.len() >= 24 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&addr[8..24]);
            !is_local(IpAddr::V6(Ipv6Addr::from(octets)), locals)
        }
        libc::AF_INET | libc::AF_INET6 => false,
        _ => true,
    }
}

fn is_local(ip: IpAddr, locals: &[IpAddr]) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified() || locals.contains(&ip),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_local(IpAddr::V4(v4), locals),
            None => v6.is_loopback() || v6.is_unspecified() || locals.contains(&ip),
        },
    }
}

/// The addresses of this machine's interfaces.
fn local_addresses() -> Vec<IpAddr> {
    let mut out = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a chain that freeifaddrs releases; the chain is
    // only read in between.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut cur = list;
        while !cur.is_null() {
            let addr = (*cur).ifa_addr;
            if !addr.is_null() {
                match i32::from((*addr).sa_family) {
                    libc::AF_INET => {
                        let a = &*(addr as *const libc::sockaddr_in);
                        out.push(IpAddr::V4(Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr))));
                    }
                    libc::AF_INET6 => {
                        let a = &*(addr as *const libc::sockaddr_in6);
                        out.push(IpAddr::V6(Ipv6Addr::from(a.sin6_addr.s6_addr)));
                    }
                    _ => {}
                }
            }
            cur = (*cur).ifa_next;
        }
        libc::freeifaddrs(list);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bit of the kernel's classic BPF machine: what the program uses.
    fn run(prog: &[libc::sock_filter], data: &Data) -> u32 {
        let bytes: Vec<u8> = {
            let mut b = Vec::new();
            b.extend(data.nr.to_ne_bytes());
            b.extend(data.arch.to_ne_bytes());
            b.extend(data.ip.to_ne_bytes());
            for a in data.args {
                b.extend(a.to_ne_bytes());
            }
            b
        };
        let (mut acc, mut pc) = (0u32, 0usize);
        loop {
            let i = prog[pc];
            pc += 1;
            match i.code {
                LD_ABS => {
                    let k = i.k as usize;
                    acc = u32::from_ne_bytes(bytes[k..k + 4].try_into().unwrap());
                }
                ALU_AND => acc &= i.k,
                JEQ => pc += if acc == i.k { i.jt } else { i.jf } as usize,
                JGT => pc += if acc > i.k { i.jt } else { i.jf } as usize,
                RET => return i.k,
                other => panic!("unexpected instruction {other:#x}"),
            }
        }
    }

    fn call(nr: i64, args: [u64; 6]) -> Data {
        Data {
            nr: nr as i32,
            arch: AUDIT_ARCH,
            ip: 0,
            args,
        }
    }

    fn plan(texts: &[&str]) -> Plan {
        let conditions: Vec<Condition> =
            texts.iter().map(|t| Condition::parse(t).unwrap()).collect();
        Plan::from_conditions(&conditions)
    }

    const CTL: u32 = 901;

    #[test]
    fn another_architecture_goes_by() {
        let prog = program(&plan(&["disk"]), CTL);
        let mut data = call(libc::SYS_openat, [0; 6]);
        assert_eq!(run(&prog, &data), NOTIFY);
        data.arch ^= 1;
        assert_eq!(run(&prog, &data), ALLOW);
    }

    #[test]
    fn net_holds_back_both_accept_calls_on_every_architecture() {
        let prog = program(&plan(&["net"]), CTL);
        for nr in [libc::SYS_accept, libc::SYS_accept4] {
            assert_eq!(run(&prog, &call(nr, [0; 6])), NOTIFY, "syscall {nr}");
        }
    }

    #[test]
    fn disk_holds_back_files_and_nothing_else() {
        let prog = program(&plan(&["disk"]), CTL);
        for nr in [
            libc::SYS_openat,
            libc::SYS_fsync,
            libc::SYS_fdatasync,
            libc::SYS_renameat2,
            libc::SYS_unlinkat,
            libc::SYS_mkdirat,
        ] {
            assert_eq!(run(&prog, &call(nr, [0; 6])), NOTIFY, "syscall {nr}");
        }
        for nr in [
            libc::SYS_connect,
            libc::SYS_futex,
            libc::SYS_clone,
            libc::SYS_getpid,
            libc::SYS_read,
        ] {
            assert_eq!(run(&prog, &call(nr, [0; 6])), ALLOW, "syscall {nr}");
        }
    }

    #[test]
    fn reads_and_writes_count_only_beyond_the_standard_descriptors() {
        let prog = program(&plan(&["net"]), CTL);
        for nr in [
            libc::SYS_read,
            libc::SYS_write,
            libc::SYS_close,
            libc::SYS_writev,
        ] {
            for fd in 0..=2 {
                assert_eq!(run(&prog, &call(nr, [fd, 0, 0, 0, 0, 0])), ALLOW);
            }
            assert_eq!(run(&prog, &call(nr, [3, 0, 0, 0, 0, 0])), NOTIFY);
        }
        assert_eq!(run(&prog, &call(libc::SYS_connect, [0; 6])), NOTIFY);
        assert_eq!(run(&prog, &call(libc::SYS_openat, [0; 6])), ALLOW);
    }

    #[test]
    fn the_control_descriptor_may_send_its_message() {
        let prog = program(&plan(&["net"]), CTL);
        let on = |fd| call(libc::SYS_sendmsg, [fd, 0, 0, 0, 0, 0]);
        assert_eq!(run(&prog, &on(u64::from(CTL))), ALLOW);
        assert_eq!(run(&prog, &on(7)), NOTIFY);
    }

    #[test]
    fn threads_holds_back_waits_and_wakes_and_not_other_futex_calls() {
        let prog = program(&plan(&["threads"]), CTL);
        let futex = |op: u64| call(libc::SYS_futex, [0, op, 0, 0, 0, 0]);
        // FUTEX_WAIT, WAKE, WAIT_BITSET, WAKE_BITSET, and the same with the private flag.
        for op in [0, 1, 9, 10, 128, 129, 137, 138, 128 | 256 | 9] {
            assert_eq!(run(&prog, &futex(op)), NOTIFY, "op {op}");
        }
        for op in [3, 4, 5, 6, 130, 133] {
            assert_eq!(run(&prog, &futex(op)), ALLOW, "op {op}");
        }
        for nr in [libc::SYS_clone, libc::SYS_clone3, libc::SYS_sched_yield] {
            assert_eq!(run(&prog, &call(nr, [0; 6])), NOTIFY);
        }
    }

    #[test]
    fn one_kind_of_call_alone_leaves_the_others() {
        let wake = program(&plan(&["threads:wake=5ms"]), CTL);
        let futex = |op: u64| call(libc::SYS_futex, [0, op, 0, 0, 0, 0]);
        assert_eq!(run(&wake, &futex(129)), NOTIFY);
        assert_eq!(run(&wake, &futex(128)), ALLOW);
        assert_eq!(run(&wake, &call(libc::SYS_clone, [0; 6])), ALLOW);
        let sync = program(&plan(&["disk:sync=20ms"]), CTL);
        assert_eq!(run(&sync, &call(libc::SYS_fsync, [0; 6])), NOTIFY);
        assert_eq!(run(&sync, &call(libc::SYS_openat, [0; 6])), ALLOW);
        let connect = program(&plan(&["net:connect=20ms"]), CTL);
        assert_eq!(run(&connect, &call(libc::SYS_connect, [0; 6])), NOTIFY);
        assert_eq!(
            run(&connect, &call(libc::SYS_read, [9, 0, 0, 0, 0, 0])),
            ALLOW
        );
    }

    #[test]
    fn offline_stops_the_calls_that_have_an_address() {
        let prog = program(&plan(&["offline"]), CTL);
        for nr in [libc::SYS_connect, libc::SYS_sendto, libc::SYS_sendmmsg] {
            assert_eq!(run(&prog, &call(nr, [0; 6])), NOTIFY);
        }
        assert_eq!(run(&prog, &call(libc::SYS_read, [5, 0, 0, 0, 0, 0])), ALLOW);
        assert_eq!(
            run(
                &prog,
                &call(libc::SYS_sendmsg, [u64::from(CTL), 0, 0, 0, 0, 0])
            ),
            ALLOW
        );
    }

    #[test]
    fn no_plan_stops_nothing() {
        let prog = program(&Plan::default(), CTL);
        assert_eq!(run(&prog, &call(libc::SYS_openat, [0; 6])), ALLOW);
        assert!(plan(&["cpu", "zone"]).is_empty());
    }

    #[test]
    fn the_program_fits_the_kernel_limit() {
        let all = plan(&["disk", "net", "threads", "offline"]);
        assert!(program(&all, CTL).len() < 4096);
    }

    fn sockaddr_in(ip: [u8; 4]) -> Vec<u8> {
        let mut b = (libc::AF_INET as u16).to_ne_bytes().to_vec();
        b.extend([0x1f, 0x90]);
        b.extend(ip);
        b.extend([0; 8]);
        b
    }

    fn sockaddr_in6(ip: Ipv6Addr) -> Vec<u8> {
        let mut b = (libc::AF_INET6 as u16).to_ne_bytes().to_vec();
        b.extend([0x1f, 0x90, 0, 0, 0, 0]);
        b.extend(ip.octets());
        b.extend([0; 4]);
        b
    }

    #[test]
    fn only_addresses_on_other_machines_are_remote() {
        let mine: Vec<IpAddr> = vec!["192.168.1.20".parse().unwrap()];
        assert!(!is_remote(&sockaddr_in([127, 0, 0, 1]), &mine));
        assert!(!is_remote(&sockaddr_in([127, 5, 5, 5]), &mine));
        assert!(!is_remote(&sockaddr_in([0, 0, 0, 0]), &mine));
        assert!(!is_remote(&sockaddr_in([192, 168, 1, 20]), &mine));
        // TEST-NET-1
        assert!(is_remote(&sockaddr_in([192, 0, 2, 1]), &mine));
        assert!(is_remote(&sockaddr_in([8, 8, 8, 8]), &mine));
        assert!(!is_remote(&sockaddr_in6(Ipv6Addr::LOCALHOST), &mine));
        assert!(!is_remote(
            &sockaddr_in6("::ffff:127.0.0.1".parse().unwrap()),
            &mine
        ));
        assert!(is_remote(
            &sockaddr_in6("2001:db8::1".parse().unwrap()),
            &mine
        ));
        let mut unix = (libc::AF_UNIX as u16).to_ne_bytes().to_vec();
        unix.extend(b"/run/x.sock\0");
        assert!(!is_remote(&unix, &mine));
        let netlink = (libc::AF_NETLINK as u16).to_ne_bytes().to_vec();
        assert!(!is_remote(&netlink, &mine));
        let packet = (libc::AF_PACKET as u16).to_ne_bytes().to_vec();
        assert!(is_remote(&packet, &mine));
    }

    #[test]
    fn system_files_are_not_held_back_for_reading() {
        assert!(is_system_path("/usr/lib/x86_64-linux-gnu/libc.so.6"));
        assert!(is_system_path("/etc/ld.so.cache"));
        assert!(is_system_path("/proc/self/maps"));
        assert!(!is_system_path("/tmp/data.json"));
        assert!(!is_system_path("data.json"));
        assert!(!is_system_path("/home/me/project/Cargo.toml"));
        assert!(opens_for_writing(libc::O_WRONLY));
        assert!(opens_for_writing(libc::O_RDONLY | libc::O_CREAT));
        assert!(opens_for_writing(libc::O_RDWR));
        assert!(!opens_for_writing(libc::O_RDONLY | libc::O_CLOEXEC));
    }

    #[test]
    fn memory_of_a_child_can_be_read() {
        static WORDS: [u8; 8] = *b"jostle!\0";
        // A process that waits on a pipe, so that its memory stays while we read it.
        let mut fds = [0; 2];
        // SAFETY: the child only calls read and _exit.
        unsafe {
            assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
            let pid = libc::fork();
            if pid == 0 {
                let mut b = 0u8;
                libc::read(fds[0], (&mut b as *mut u8).cast(), 1);
                libc::_exit(0);
            }
            let got = read_memory(pid, WORDS.as_ptr() as u64, 8);
            let path = read_path(pid, WORDS.as_ptr() as u64);
            libc::write(fds[1], b"x".as_ptr().cast(), 1);
            let mut status = 0;
            libc::waitpid(pid, &mut status, 0);
            assert_eq!(got.as_deref(), Some(&WORDS[..]));
            assert_eq!(path.as_deref(), Some("jostle!"));
        }
    }

    #[test]
    fn a_syscall_that_is_not_filtered_has_no_name() {
        assert_eq!(lookup(libc::SYS_getpid as i32), None);
        assert_eq!(lookup(libc::SYS_openat as i32), Some(Sys::Openat));
    }
}
