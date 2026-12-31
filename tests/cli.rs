//! Runs the built binary on small programs, so that every condition is tried for real.
//!
//! Real runs share one lock: a search measures time, and tests that ran side by side would
//! load the machine for each other. A condition that does not work on this machine is left
//! out, and the test says so on its standard output.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

static LOCK: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn fixture(name: &str) -> String {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("tests/fixtures");
    path.push(name);
    path.display().to_string()
}

fn command(state: &std::path::Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_jostle"));
    c.env("XDG_STATE_HOME", state)
        .env("TZ", "UTC")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null());
    c
}

fn jostle(args: &[&str]) -> Out {
    let state = tempfile::tempdir().unwrap();
    let out = command(state.path()).args(args).output().unwrap();
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// Whether `--list` says that the condition works here. Says so when it does not.
fn works(name: &str) -> bool {
    static LIST: OnceLock<String> = OnceLock::new();
    let list = LIST.get_or_init(|| jostle(&["--list"]).stdout);
    let mut lines = list.lines();
    let prefix = format!("  {name}");
    while let Some(line) = lines.next() {
        let rest = line.strip_prefix(&prefix);
        if rest.is_some_and(|r| r.starts_with(' ') || r.starts_with('=')) {
            let ok = lines.next().is_some_and(|l| l.trim() == "works here");
            if !ok {
                println!("left out: {name} does not work on this machine");
            }
            return ok;
        }
    }
    panic!("--list does not mention {name}");
}

fn python_fixture(name: &str) -> Vec<String> {
    vec!["python3".into(), fixture(name)]
}

fn search(args: &[&str], program: &[String]) -> Out {
    let mut all: Vec<&str> = args.to_vec();
    all.push("--");
    all.extend(program.iter().map(String::as_str));
    jostle(&all)
}

fn finds(condition: &str, try_value: &str, fixture_name: &str) {
    let _lock = serial();
    if !works(condition) {
        return;
    }
    let out = search(
        &["--try", try_value, "--for", "90s", "--color", "never"],
        &python_fixture(fixture_name),
    );
    assert_eq!(
        out.code, 1,
        "stdout:\n{}\nstderr:\n{}",
        out.stdout, out.stderr
    );
    let again = format!("jostle --with {condition}");
    assert!(out.stdout.contains(&again), "stdout:\n{}", out.stdout);
}

fn pid_is_gone(pid: i32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}"))
        .exists()
        .then(|| {
            // A zombie still has a directory; it does not count as running.
            std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| s.contains(") Z "))
        })
        != Some(false)
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    done()
}

#[test]
fn help_is_short_and_has_three_examples() {
    let out = jostle(&["--help"]);
    assert_eq!(out.code, 0);
    assert!(out.stdout.lines().count() <= 60, "{}", out.stdout);
    assert!(out.stdout.matches("jostle ").count() >= 3, "{}", out.stdout);
    assert!(out.stdout.to_lowercase().contains("flak"), "{}", out.stdout);
}

#[test]
fn list_names_every_condition() {
    let out = jostle(&["--list"]);
    assert_eq!(out.code, 0);
    for name in [
        "plain", "cpu", "cores", "busy", "disk", "net", "threads", "offline", "together", "zone",
        "clock",
    ] {
        assert!(
            out.stdout.contains(&format!("  {name}")),
            "{name}:\n{}",
            out.stdout
        );
    }
}

#[test]
fn without_a_command_it_says_what_to_write() {
    let out = jostle(&[]);
    assert_eq!(out.code, 2);
    assert!(
        out.stderr.contains("COMMAND") || out.stderr.contains("command"),
        "{}",
        out.stderr
    );
    assert!(out.stdout.is_empty());
}

#[test]
fn an_unknown_condition_points_to_the_list() {
    let out = jostle(&["--with", "nonsense", "--", "true"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("--list"), "{}", out.stderr);
    let out = jostle(&["--with", "cpu=banana", "--", "true"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("cpu"), "{}", out.stderr);
}

#[test]
fn a_missing_program_is_a_usage_error() {
    let out = jostle(&["--with", "zone", "--", "jostle-no-such-program"]);
    assert_eq!(out.code, 2);
    assert!(
        out.stderr.contains("jostle-no-such-program"),
        "{}",
        out.stderr
    );
}

#[test]
fn a_program_that_never_fails_exits_zero() {
    let _lock = serial();
    let out = jostle(&[
        "--try", "zone", "--for", "3s", "--color", "never", "--", "true",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("never failed"), "{}", out.stdout);
}

#[test]
fn a_failure_without_a_cause_is_called_flaky() {
    let _lock = serial();
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("count").display().to_string();
    let mut program = python_fixture("random_fail.py");
    program.push(counter);
    let out = search(
        &["--try", "zone", "--for", "6s", "--color", "never"],
        &program,
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("random failure 7"), "{}", out.stdout);
    assert!(!out.stdout.contains("jostle --with"), "{}", out.stdout);
}

#[test]
fn a_program_that_always_fails_is_not_searched() {
    let _lock = serial();
    let out = jostle(&["--for", "10s", "--color", "never", "--", "false"]);
    assert_eq!(out.code, 1);
    assert!(out.stdout.contains("every"), "{}", out.stdout);
}

#[test]
fn finds_a_race_between_threads() {
    finds("threads", "threads=100ms", "race.py");
}

#[test]
fn finds_a_file_that_changes_under_it() {
    finds("disk", "disk=40ms", "toctou.py");
}

#[test]
fn finds_a_time_limit_that_is_too_short() {
    finds("cpu", "cpu=5", "slow_cpu.py");
}

#[test]
fn finds_a_dependence_on_the_time_zone() {
    finds("zone", "zone", "zone.py");
}

#[test]
fn offline_blocks_other_machines_and_not_this_one() {
    let _lock = serial();
    if !works("offline") {
        return;
    }
    let out = jostle(&[
        "--with",
        "offline",
        "--times",
        "1",
        "--",
        "python3",
        &fixture("offline.py"),
    ]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let both = format!("{}{}", out.stdout, out.stderr);
    assert!(both.contains("loopback ok"), "{both}");
    assert!(both.contains("Network is unreachable"), "{both}");
}

#[test]
fn a_run_with_a_held_back_call_still_passes_and_is_slower() {
    let _lock = serial();
    if !works("disk") {
        return;
    }
    let program = python_fixture("slow_opens.py");
    let out = search(&["--with", "disk=30ms", "--times", "2"], &program);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let out = search(&["--with", "zone", "--times", "1"], &program);
    assert_eq!(
        out.code, 1,
        "five opens are not slow without the condition: {}",
        out.stdout
    );
}

#[test]
fn json_goes_to_standard_output_alone() {
    let _lock = serial();
    let out = jostle(&["--json", "--try", "zone", "--for", "3s", "--", "true"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect(&out.stdout);
    assert!(value.get("answer").is_some(), "{}", out.stdout);
    assert!(value.get("runs").is_some(), "{}", out.stdout);
}

#[test]
fn until_fail_stops_at_the_first_failure() {
    let _lock = serial();
    let out = jostle(&["--until-fail", "--times", "20", "--", "false"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
}

#[test]
fn match_text_counts_only_failures_that_print_it() {
    let _lock = serial();
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("count").display().to_string();
    let mut program = python_fixture("random_fail.py");
    program.push(counter);
    let out = search(
        &[
            "--try",
            "zone",
            "--for",
            "3s",
            "--match",
            "no such text",
            "--color",
            "never",
        ],
        &program,
    );
    assert!(out.stdout.contains("other"), "{}", out.stdout);
    let out = search(
        &[
            "--try",
            "zone",
            "--for",
            "3s",
            "--match",
            "random failure",
            "--color",
            "never",
        ],
        &program,
    );
    assert!(!out.stdout.contains(" other"), "{}", out.stdout);
}

#[test]
fn nothing_is_left_running_after_a_run() {
    let _lock = serial();
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let out = jostle(&[
        "--with",
        "zone",
        "--times",
        "1",
        "--",
        "python3",
        &fixture("sleeper.py"),
        &pidfile.display().to_string(),
    ]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || pid_is_gone(pid)),
        "pid {pid} still runs"
    );
}

#[test]
fn control_c_stops_everything_and_exits_130() {
    let _lock = serial();
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let state = tempfile::tempdir().unwrap();
    let mut child = command(state.path())
        .args(["--with", "zone", "--times", "5", "--", "python3"])
        .arg(fixture("sleeper.py"))
        .arg(&pidfile)
        .arg("wait")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(wait_until(Duration::from_secs(20), || {
        std::fs::read_to_string(&pidfile).is_ok_and(|s| !s.is_empty())
    }));
    // SAFETY: kill with a pid of a child that this test started.
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(130), "{stdout}");
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || pid_is_gone(pid)),
        "pid {pid} still runs"
    );
}

#[test]
fn the_block_draws_in_a_terminal_and_gives_the_cursor_back() {
    let _lock = serial();
    if Command::new("script").arg("--version").output().is_err() {
        println!("left out: the terminal test needs script from util-linux");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let wrapper = dir.path().join("run.sh");
    let text = format!(
        "stty cols 80 rows 24\nexport XDG_STATE_HOME={}\nexport NO_COLOR=1\nexec {} --try zone --for 5s -- python3 {}\n",
        state.display(),
        env!("CARGO_BIN_EXE_jostle"),
        fixture("zone.py"),
    );
    std::fs::write(&wrapper, text).unwrap();
    let out = Command::new("script")
        .arg("-qec")
        .arg(format!("bash {}", wrapper.display()))
        .arg("/dev/null")
        .env("TZ", "UTC")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(shown.contains("\x1b[?25l"), "the cursor was never hidden");
    let hide = shown.rfind("\x1b[?25l").unwrap();
    let show = shown
        .rfind("\x1b[?25h")
        .expect("the cursor was never shown again");
    assert!(show > hide, "the cursor stays hidden");
    assert!(shown.contains("F"), "no failure mark in the block");
}

#[test]
fn busy_programs_end_with_the_run() {
    let _lock = serial();
    if !works("busy") {
        return;
    }
    let out = search(
        &["--with", "busy=2", "--times", "1"],
        &python_fixture("siblings.py"),
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let line = out
        .stdout
        .lines()
        .find(|l| l.contains("siblings:"))
        .expect(&out.stdout);
    let pids: Vec<i32> = line
        .split("siblings:")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect();
    assert!(pids.len() >= 2, "expected two busy programs: {line}");
    for pid in pids {
        assert!(
            wait_until(Duration::from_secs(5), || pid_is_gone(pid)),
            "pid {pid} still runs"
        );
    }
}

#[test]
fn together_runs_copies() {
    let _lock = serial();
    let out = jostle(&["--with", "together=3", "--times", "1", "--", "true"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn limit_stops_a_run_that_takes_too_long() {
    let _lock = serial();
    let out = jostle(&[
        "--with", "zone", "--times", "1", "--limit", "1s", "--", "sleep", "30",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("too long"), "{}", out.stdout);
}
