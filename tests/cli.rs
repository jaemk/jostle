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

/// The library of libfaketime that `local/faketime/` holds, when it was extracted there
/// (`apt-get download libfaketime`, then `dpkg-deb -x FILE.deb local/faketime/root`).
fn local_faketime() -> Option<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("local/faketime/root/usr/lib");
    ["x86_64-linux-gnu", "aarch64-linux-gnu"]
        .iter()
        .map(|arch| root.join(arch).join("faketime/libfaketime.so.1"))
        .find(|p| p.is_file())
}

fn command(state: &std::path::Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_jostle"));
    c.env("XDG_STATE_HOME", state)
        .env("TZ", "UTC")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null());
    if std::env::var_os("JOSTLE_LIBFAKETIME").is_none()
        && let Some(lib) = local_faketime()
    {
        c.env("JOSTLE_LIBFAKETIME", lib);
    }
    c
}

fn output_of(mut command: Command, args: &[&str]) -> Out {
    let out = command.args(args).output().unwrap();
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn jostle(args: &[&str]) -> Out {
    let state = tempfile::tempdir().unwrap();
    output_of(command(state.path()), args)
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
            let ok = lines
                .next()
                .is_none_or(|l| !l.trim().starts_with("does not work here"));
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
    finds_any(&[condition], &[try_value], fixture_name);
}

/// A search over the `tries` (those that work here) on a fixture ends with one of the
/// `kinds`, and the command that it gives to reproduce the failure fails more often than a
/// plain run.
fn finds_any(kinds: &[&str], tries: &[&str], fixture_name: &str) {
    let _lock = serial();
    let usable: Vec<&str> = tries
        .iter()
        .copied()
        .filter(|t| works(t.split(['=', ':']).next().unwrap_or(t)))
        .collect();
    if usable.is_empty() {
        return;
    }
    let mut args: Vec<&str> = Vec::new();
    for t in &usable {
        args.extend(["--try", t]);
    }
    args.extend(["--for", "120s", "--color", "never"]);
    let program = python_fixture(fixture_name);
    let out = search(&args, &program);
    assert_eq!(
        out.code, 1,
        "stdout:\n{}\nstderr:\n{}",
        out.stdout, out.stderr
    );
    assert!(
        kinds
            .iter()
            .any(|k| out.stdout.contains(&format!("jostle --with {k}"))),
        "stdout:\n{}",
        out.stdout
    );
    let again = reproduce_line(&out.stdout);
    let under = failures_of(&again, &program);
    let plain = failures_of(&[], &program);
    assert!(
        under > plain && under >= 3,
        "{under} of 10 failed under '{}', {plain} of 10 plain",
        again.join(" ")
    );
}

/// The conditions of the line `jostle --with COND ... COMMAND` that the answer gives.
fn reproduce_line(stdout: &str) -> Vec<String> {
    let line = stdout
        .lines()
        .skip_while(|l| !l.starts_with("To run it under this condition again"))
        .nth(1)
        .unwrap_or_else(|| panic!("no command to reproduce it in:\n{stdout}"));
    let mut words = line.split_whitespace().skip(1);
    let mut conditions = Vec::new();
    while words.next() == Some("--with") {
        conditions.push(words.next().expect("a condition").to_string());
    }
    conditions
}

/// How many of 10 runs failed under the conditions (none: as it is), by `--json`.
fn failures_of(conditions: &[String], program: &[String]) -> usize {
    let mut args: Vec<&str> = vec!["--json", "--times", "10"];
    if conditions.is_empty() {
        args.extend(["--with", "plain"]);
    }
    for c in conditions {
        args.extend(["--with", c]);
    }
    let out = search(&args, program);
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect(&out.stdout);
    value["conditions"]
        .as_array()
        .expect(&out.stdout)
        .iter()
        .map(|c| c["failed"].as_u64().expect(&out.stdout) as usize)
        .sum()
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

#[test]
fn a_server_that_is_asked_before_it_listens_is_found_by_a_slow_start() {
    finds_any(
        &["cpu", "busy", "disk", "threads"],
        &["cpu", "busy", "threads", "disk"],
        "server_first.py",
    );
}

#[test]
fn a_fixed_port_is_found_by_running_copies_together() {
    finds_any(&["together"], &["together", "zone"], "fixed_port.py");
}

#[test]
fn a_fixed_temp_file_is_found_by_running_copies_together() {
    finds_any(&["together"], &["together", "zone"], "fixed_temp.py");
}

#[test]
fn an_answer_that_comes_too_late_is_found_by_holding_back_the_network() {
    finds("net", "net=100ms", "slow_answer.py");
}

#[test]
fn a_need_for_two_cores_is_found_by_giving_one() {
    finds_any(&["cores"], &["cores", "zone"], "two_cores.py");
}

#[test]
fn a_busy_machine_is_found_by_other_programs_that_run() {
    finds("busy", "busy=16", "slow_cpu.py");
}

#[test]
fn the_end_of_a_month_is_found_by_changing_the_clock() {
    let _lock = serial();
    if !works("clock") {
        return;
    }
    let out = search(
        &["--try", "clock", "--for", "120s", "--color", "never"],
        &python_fixture("month_end.py"),
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("jostle --with clock"), "{}", out.stdout);
}

#[test]
fn a_command_needs_no_dashes_before_it() {
    let _lock = serial();
    let out = jostle(&["--try", "zone", "--times", "3", "sh", "-c", "exit 0"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn an_option_after_the_command_belongs_to_the_command() {
    let _lock = serial();
    let out = jostle(&[
        "--with",
        "zone",
        "--times",
        "1",
        "python3",
        "-c",
        "import sys; sys.exit(0 if sys.argv[1:] == ['--all', '-x'] else 3)",
        "--all",
        "-x",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn an_unknown_option_before_the_command_is_an_error() {
    let out = jostle(&["--nope", "ls"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("--nope"), "{}", out.stderr);
}

#[test]
fn the_list_has_a_line_per_condition_and_a_second_line_only_for_those_that_do_not_work() {
    let out = jostle(&["--list"]);
    assert_eq!(out.code, 0);
    assert!(!out.stdout.contains("works here\n"), "{}", out.stdout);
    let lines: Vec<&str> = out.stdout.lines().collect();
    let last = lines.last().copied().unwrap_or("");
    let broken = lines
        .iter()
        .filter(|l| l.trim().starts_with("does not work here"))
        .count();
    if broken == 0 {
        assert_eq!(last, "All of them work here.", "{}", out.stdout);
    } else {
        assert_eq!(last, "All others work here.", "{}", out.stdout);
    }
    for (i, line) in lines.iter().enumerate() {
        if line.trim().starts_with("does not work here") {
            assert!(line.contains("To fix:"), "{line}");
            assert!(
                !lines[i - 1].trim().starts_with("does not work here"),
                "{}",
                out.stdout
            );
        }
    }
}

#[test]
fn a_condition_that_is_left_out_is_told_once_and_in_the_answer() {
    let _lock = serial();
    let state = tempfile::tempdir().unwrap();
    let mut c = command(state.path());
    c.env("JOSTLE_LIBFAKETIME", "/nonexistent/libfaketime.so.1");
    let out = output_of(c, &["--for", "5s", "--color", "never", "true"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!out.stderr.contains("leaving out"), "{}", out.stderr);
    assert_eq!(out.stdout.matches("Left out").count(), 1, "{}", out.stdout);
    assert!(out.stdout.contains("clock"), "{}", out.stdout);
}

#[test]
fn the_answer_says_where_the_outputs_are() {
    let _lock = serial();
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("count").display().to_string();
    let mut program = python_fixture("random_fail.py");
    program.push(counter);
    let out = search(
        &["--try", "zone", "--for", "6s", "--color", "never"],
        &program,
    );
    assert!(out.stdout.contains("\nAll outputs: "), "{}", out.stdout);
    assert!(
        out.stdout.contains("One of them in full: "),
        "{}",
        out.stdout
    );
    assert!(!out.stdout.contains("named after"), "{}", out.stdout);
}

#[test]
fn two_searches_at_the_same_time_keep_their_own_outputs() {
    let _lock = serial();
    let state = tempfile::tempdir().unwrap();
    let base = state.path().join("jostle");
    let mut first = command(state.path())
        .args([
            "--with",
            "zone",
            "--times",
            "4",
            "--",
            "sh",
            "-c",
            "echo a; sleep 1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let searches = |base: &std::path::Path| -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(base)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && !p.is_symlink())
            .collect();
        found.sort();
        found
    };
    assert!(wait_until(Duration::from_secs(20), || {
        searches(&base)
            .iter()
            .any(|d| std::fs::read_dir(d).is_ok_and(|mut e| e.next().is_some()))
    }));
    let a = searches(&base).remove(0);
    let out = output_of(
        command(state.path()),
        &["--with", "zone", "--times", "1", "--", "sh", "-c", "echo b"],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let status = first.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    let all = searches(&base);
    assert_eq!(all.len(), 2, "{all:?}");
    assert!(a.is_dir());
    assert!(
        std::fs::read_dir(&a).unwrap().next().is_some(),
        "the first search lost its outputs"
    );
    let b = all.iter().find(|d| **d != a).unwrap();
    let last = std::fs::read_link(base.join("last")).unwrap();
    assert_eq!(
        base.join(&last).canonicalize().unwrap(),
        b.canonicalize().unwrap()
    );
}
