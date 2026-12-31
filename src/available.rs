//! Which conditions work here, and for those that do not, why and what would make them work.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use crate::condition::{Condition, Kind};
use crate::filter;
use crate::rng::Rng;
use crate::run::{Real, Runner, allowed_cpus};

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Works,
    Not { why: String, fix: String },
}

impl Status {
    pub fn works(&self) -> bool {
        *self == Status::Works
    }

    fn not(why: impl Into<String>, fix: impl Into<String>) -> Status {
        Status::Not {
            why: why.into(),
            fix: fix.into(),
        }
    }
}

pub fn check(kind: Kind) -> Status {
    match kind {
        Kind::Plain => Status::Works,
        Kind::Cpu => cpu().clone(),
        Kind::Cores | Kind::Busy | Kind::Together => {
            if allowed_cpus().is_empty() {
                Status::not(
                    "the CPUs that this program may use can't be read",
                    "run it where sched_getaffinity works (not in a restricted sandbox)",
                )
            } else {
                Status::Works
            }
        }
        Kind::Zone => {
            if std::path::Path::new("/usr/share/zoneinfo").is_dir() {
                Status::Works
            } else {
                Status::not(
                    "there is no time zone database in /usr/share/zoneinfo",
                    "install tzdata (apt install tzdata)",
                )
            }
        }
        Kind::Clock => {
            if faketime_library().is_some() {
                Status::Works
            } else {
                Status::not(
                    "libfaketime is not installed",
                    "install it (apt install faketime, or dnf install libfaketime), or name the library in JOSTLE_LIBFAKETIME",
                )
            }
        }
        Kind::Disk | Kind::Net | Kind::Threads => seccomp().0.clone(),
        Kind::Offline => match &seccomp().0 {
            Status::Works if !seccomp().1 => Status::not(
                "jostle can't read the memory of the command, which it needs to see where a call goes",
                "allow it with `sudo sysctl kernel.yama.ptrace_scope=0`, or run in a setup without ptrace limits",
            ),
            other => other.clone(),
        },
    }
}

/// The conditions to try in a search that work here, and the ones left out with their reasons.
pub fn split(conditions: Vec<Condition>) -> (Vec<Condition>, Vec<(Condition, String, String)>) {
    let mut keep = Vec::new();
    let mut left_out = Vec::new();
    for condition in conditions {
        match check_condition(&condition) {
            Status::Works => keep.push(condition),
            Status::Not { why, fix } => left_out.push((condition, why, fix)),
        }
    }
    (keep, left_out)
}

/// Whether one condition, with its value, works here.
pub fn check_condition(condition: &Condition) -> Status {
    if let Condition::Cores(n) = condition {
        let cpus = allowed_cpus().len();
        if cpus > 0 && *n as usize > cpus {
            return Status::not(
                format!("this program may use only {cpus} CPUs, fewer than {n}"),
                format!("write cores=N with N up to {cpus}"),
            );
        }
    }
    check(condition.kind())
}

fn cpu() -> &'static Status {
    static CPU: OnceLock<Status> = OnceLock::new();
    CPU.get_or_init(probe_cpu)
}

/// Starts a scope with a quota and reads the quota back from its cgroup.
fn probe_cpu() -> Status {
    let fix_user =
        "log in with a user systemd (`systemctl --user status` should work), or use busy instead";
    let output = Command::new("systemd-run")
        .args(["--user", "--scope", "-q", "-p", "CPUQuota=50%", "sh", "-c"])
        .arg(r#"cat "/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/cpu.max""#)
        .stdin(Stdio::null())
        .output();
    let output = match output {
        Ok(o) => o,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Status::not(
                "systemd-run is not installed",
                "install systemd, or use cores or busy to take CPU away",
            );
        }
        Err(e) => return Status::not(format!("systemd-run failed: {e}"), fix_user),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let line = stderr
            .lines()
            .next()
            .unwrap_or("it failed without a message");
        return Status::not(
            format!("the user systemd can't start a scope: {line}"),
            fix_user,
        );
    }
    if stdout.trim().starts_with("50000 ") {
        Status::Works
    } else {
        Status::not(
            "your user systemd does not give the cpu controller to scopes, so a quota has no effect",
            "enable it with `systemctl edit user@.service` and the lines [Service] Delegate=cpu cpuset, then log in again; or use busy instead",
        )
    }
}

/// The result of running `true` under a filter: whether that works, and whether memory of the
/// command can be read.
fn seccomp() -> &'static (Status, bool) {
    static SECCOMP: OnceLock<(Status, bool)> = OnceLock::new();
    SECCOMP.get_or_init(probe_seccomp)
}

fn probe_seccomp() -> (Status, bool) {
    if !filter::SUPPORTED {
        return (
            Status::not(
                "this build has the filter only for x86_64 and aarch64",
                "build jostle on one of those",
            ),
            false,
        );
    }
    let mut real = Real::new(vec!["true".to_string()], Rng::from_time());
    let disk = Condition::parse("disk=1us").expect("a valid condition");
    match real.run(&[disk], Duration::from_secs(20)) {
        Err(e) => (
            Status::not(
                format!("a command with a seccomp filter can't be started: {}", e.0),
                "needs Linux 5.6 or later, and a container or sandbox that allows the seccomp system call",
            ),
            false,
        ),
        Ok(r) if !r.exit.passed() || r.filtered == 0 => (
            Status::not(
                format!(
                    "a command with a seccomp filter did not run as expected ({}, {} calls seen)",
                    r.exit.short(),
                    r.filtered
                ),
                "needs Linux 5.6 or later, and a container or sandbox that allows the seccomp system call",
            ),
            false,
        ),
        Ok(r) => (Status::Works, r.unreadable == 0),
    }
}

/// The library that `clock` loads into the command.
///
/// `JOSTLE_LIBFAKETIME` names one that is somewhere else than usual.
pub fn faketime_library() -> Option<PathBuf> {
    find_faketime(std::env::var_os("JOSTLE_LIBFAKETIME"))
}

fn find_faketime(named: Option<std::ffi::OsString>) -> Option<PathBuf> {
    if let Some(path) = named.filter(|p| !p.is_empty()) {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    [
        "/usr/lib/x86_64-linux-gnu/faketime/libfaketime.so.1",
        "/usr/lib/aarch64-linux-gnu/faketime/libfaketime.so.1",
        "/usr/lib/faketime/libfaketime.so.1",
        "/usr/lib64/faketime/libfaketime.so.1",
        "/usr/local/lib/faketime/libfaketime.so.1",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_library_that_is_named_is_the_one_used_when_it_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("libfaketime.so.1");
        std::fs::write(&lib, "").unwrap();
        assert_eq!(find_faketime(Some(lib.clone().into())), Some(lib));
        // A name that points nowhere is not replaced by one of the usual places.
        let missing = dir.path().join("nothing.so");
        assert_eq!(find_faketime(Some(missing.into())), None);
    }

    #[test]
    fn plain_and_the_cpu_conditions_always_work() {
        assert!(check(Kind::Plain).works());
        assert!(check(Kind::Busy).works());
    }

    #[test]
    fn more_cores_than_the_machine_has_is_refused_with_a_way_out() {
        let too_many = Condition::Cores(100_000);
        match check_condition(&too_many) {
            Status::Not { why, fix } => {
                assert!(why.contains("fewer than 100000"));
                assert!(fix.starts_with("write cores=N"));
            }
            Status::Works => panic!("should not work"),
        }
        assert!(check_condition(&Condition::Cores(1)).works());
    }

    #[test]
    fn a_search_leaves_out_what_does_not_work() {
        let (keep, left_out) = split(vec![Condition::Cores(1), Condition::Cores(100_000)]);
        assert_eq!(keep, vec![Condition::Cores(1)]);
        assert_eq!(left_out.len(), 1);
        assert_eq!(left_out[0].0, Condition::Cores(100_000));
    }
}
