//! What watches a search while it runs: the block on a terminal or one line for each round,
//! and the files that keep the output of every run.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::condition::{civil_from_days, clock_time};
use crate::screen::{Block, Mode, View, too_short_lines};
use crate::search::{Mark, Observer, Phase, Record, Row, State};

/// The directory that holds the outputs of the searches, one directory for each.
pub fn state_dir() -> Option<PathBuf> {
    state_dir_from(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
}

fn state_dir_from(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let base = match xdg {
        Some(p) if !p.is_empty() && Path::new(&p).is_absolute() => PathBuf::from(p),
        _ => PathBuf::from(home?).join(".local/state"),
    };
    Some(base.join("jostle"))
}

/// The searches that are kept, the newest one included. One that still runs is kept too.
const KEPT_SEARCHES: usize = 5;

/// Keeps the output of each run in a file, in a directory of its own for this search
/// (`DATE-TIME-PID`). `last` points to the newest one.
pub struct Keeper {
    dir: Option<PathBuf>,
}

impl Keeper {
    pub fn new(base: Option<PathBuf>) -> Keeper {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        Keeper::start(base, std::process::id(), now)
    }

    fn start(base: Option<PathBuf>, pid: u32, now: i64) -> Keeper {
        let dir = base.and_then(|base| match begin(&base, pid, now) {
            Ok(dir) => Some(dir),
            Err(e) => {
                eprintln!(
                    "jostle: can't keep the output of the runs in {}: {e}. Set XDG_STATE_HOME to a directory that can be written.",
                    base.display()
                );
                None
            }
        });
        Keeper { dir }
    }

    pub fn dir(&self) -> Option<&PathBuf> {
        self.dir.as_ref()
    }

    fn keep(&self, row: &Row, n: usize, output: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        let path = dir.join(format!("{}-{n}.log", row.file_name()));
        std::fs::write(&path, output).ok()?;
        Some(path)
    }
}

/// `20261230-213045`, for seconds since the epoch, in UTC.
fn stamp(secs: i64) -> String {
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let rest = secs.rem_euclid(86_400);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Makes the directory of this search, points `last` to it, and removes the old ones.
fn begin(base: &Path, pid: u32, now: i64) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(base)?;
    let name = format!("{}-{pid}", stamp(now));
    let dir = base.join(&name);
    std::fs::create_dir_all(&dir)?;
    point_last_to(base, &name, pid)?;
    prune(base, &name);
    Ok(dir)
}

/// `last` is a symbolic link to the newest directory. The link is made beside it and moved
/// over it, so that it is never missing. A plain directory named `last` is from an older
/// version and holds only outputs.
fn point_last_to(base: &Path, name: &str, pid: u32) -> std::io::Result<()> {
    let last = base.join("last");
    if last.is_dir() && !last.is_symlink() {
        std::fs::remove_dir_all(&last)?;
    }
    let temporary = base.join(format!("last.{pid}"));
    let _ = std::fs::remove_file(&temporary);
    std::os::unix::fs::symlink(name, &temporary)?;
    std::fs::rename(&temporary, &last)
}

/// Whether a directory name is one that a search makes: `DATE-TIME-PID`.
fn search_pid(name: &str) -> Option<u32> {
    let mut parts = name.split('-');
    let (date, time, pid) = (parts.next()?, parts.next()?, parts.next()?);
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    if parts.next().is_some() || !digits(date, 8) || !digits(time, 6) {
        return None;
    }
    pid.parse().ok()
}

/// Removes the directories of searches older than the newest `KEPT_SEARCHES`, unless the
/// program that made them is still running.
fn prune(base: &Path, current: &str) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    let mut searches: Vec<(String, u32)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let pid = search_pid(&name)?;
            Some((name, pid))
        })
        .collect();
    searches.sort_by(|a, b| b.0.cmp(&a.0));
    for (name, pid) in searches.into_iter().skip(KEPT_SEARCHES) {
        if name != current && !Path::new(&format!("/proc/{pid}")).exists() {
            let _ = std::fs::remove_dir_all(base.join(name));
        }
    }
}

pub enum Display {
    /// The block, redrawn in place.
    Block,
    /// A line when a round is over.
    Lines,
}

pub struct Watch {
    keeper: Keeper,
    display: Display,
    command: String,
    mode: Mode,
    color: bool,
    began: Instant,
    block: Option<Block>,
    running: Option<usize>,
    rounds: usize,
    /// The failure summary and the time of the last round line printed.
    last_line: Option<(String, Duration)>,
}

impl Watch {
    pub fn new(
        keeper: Keeper,
        display: Display,
        command: String,
        mode: Mode,
        color: bool,
    ) -> Watch {
        Watch {
            keeper,
            display,
            command,
            mode,
            color,
            began: Instant::now(),
            block: None,
            running: None,
            rounds: 0,
            last_line: None,
        }
    }

    pub fn keeper(&self) -> &Keeper {
        &self.keeper
    }

    fn view(&self, state: &State) -> View {
        View::from_state(state, &self.command, self.mode, self.running, self.rounds)
    }

    fn show(&mut self, state: &State) {
        if !matches!(self.display, Display::Block) {
            return;
        }
        let view = self.view(state);
        match &self.block {
            Some(block) => block.update(view),
            None => self.block = Some(Block::start(view, self.color, self.began)),
        }
    }

    /// Draws the block a last time and gives the terminal back.
    pub fn finish(&mut self, state: &State) {
        self.running = None;
        let view = self.view(state);
        if let Some(block) = self.block.take() {
            block.finish(view);
            // Between the block and the answer.
            self.line("");
        }
    }

    fn line(&self, text: &str) {
        let _ = writeln!(std::io::stderr(), "{text}");
    }
}

impl Observer for Watch {
    fn row_added(&mut self, state: &State, _row: usize) {
        self.show(state);
    }

    fn phase(&mut self, state: &State) {
        if matches!(self.display, Display::Lines) {
            match state.phase {
                Phase::Narrowing => {
                    self.line("found one; trying other values of it to see how sure it is");
                }
                // The plain runs are over, so it is known how long a run takes.
                Phase::Rounds => {
                    if let Some((run, needs)) = state.too_short() {
                        self.line(&too_short_lines(run, needs).join(" "));
                    }
                }
                Phase::Plain => {}
            }
        }
        self.show(state);
    }

    fn run_started(&mut self, state: &State, row: usize) {
        self.running = Some(row);
        self.show(state);
    }

    fn keep_output(&mut self, row: &Row, n: usize, output: &str) -> Option<PathBuf> {
        self.keeper.keep(row, n, output)
    }

    fn run_finished(&mut self, state: &State, record: &Record) {
        self.running = None;
        self.show(state);
        if matches!(self.display, Display::Lines) && self.mode == Mode::With {
            let total = match state.budget {
                crate::search::Budget::Times(n) => n,
                crate::search::Budget::Time(_) => 0,
            };
            self.line(&format!(
                "run {} of {total}: {} ({}, {})",
                record.n,
                record_word(record.mark),
                record.exit.short(),
                clock_time(record.time)
            ));
        }
    }

    fn round_over(&mut self, state: &State, round: usize) {
        self.rounds = round;
        self.show(state);
        if matches!(self.display, Display::Lines) {
            let failures = failure_summary(state);
            if worth_printing(self.last_line.as_ref(), &failures, state.elapsed) {
                self.line(&round_line(state, round));
                self.last_line = Some((failures, state.elapsed));
            }
        }
    }
}

fn record_word(mark: Mark) -> &'static str {
    match mark {
        Mark::Pass => "passed",
        Mark::Fail | Mark::Other => "failed",
        Mark::Slow => "too slow",
    }
}

/// The line for a round: plain, and each condition that has failed, then the rest.
pub fn round_line(state: &State, round: usize) -> String {
    format!(
        "round {round}, {}: {}",
        clock_time(state.elapsed),
        round_body(state)
    )
}

/// Whether a round's line is worth printing: when the failures changed, but not twice in
/// one second, and at least every 10 seconds otherwise. The counts of runs change every
/// round, so only the failures are compared.
fn worth_printing(last: Option<&(String, Duration)>, failures: &str, elapsed: Duration) -> bool {
    let Some((text, at)) = last else {
        return true;
    };
    let since = elapsed.saturating_sub(*at);
    (text != failures && since >= Duration::from_secs(1)) || since >= Duration::from_secs(10)
}

/// The failure counts of a round, with the number of runs left out.
fn failure_summary(state: &State) -> String {
    let mut parts = Vec::new();
    for (r, row) in state.rows.iter().enumerate() {
        let c = state.counts(r);
        if c.failed > 0 {
            parts.push(format!("{} {}", row.describe(), c.failed));
        } else if r == 0 && c.runs > 0 {
            parts.push(format!("{} 0", row.describe()));
        }
    }
    parts.join(";")
}

fn round_body(state: &State) -> String {
    let mut parts = Vec::new();
    let mut quiet = 0;
    for (r, row) in state.rows.iter().enumerate() {
        let c = state.counts(r);
        if c.runs == 0 {
            continue;
        }
        if r == 0 || c.failed > 0 {
            parts.push(format!(
                "{}: {} of {} failed",
                row.describe(),
                c.failed,
                c.runs
            ));
        } else {
            quiet += 1;
        }
    }
    if quiet > 0 {
        parts.push(format!(
            "{quiet} other {} with no failures",
            if quiet == 1 {
                "condition"
            } else {
                "conditions"
            }
        ));
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::condition::Condition;
    use crate::run::Exit;
    use crate::search::Budget;

    fn record(row: usize, n: usize, mark: Mark) -> Record {
        Record {
            row,
            n,
            mark,
            exit: Exit::Code(i32::from(mark == Mark::Fail)),
            time: Duration::from_millis(100),
            unreadable: 0,
            output: None,
            file: None,
        }
    }

    #[test]
    fn round_lines_are_printed_when_failures_change_or_time_passes() {
        let s = Duration::from_secs;
        let last = Some(("plain 0".to_string(), s(5)));
        assert!(worth_printing(None, "plain 0", s(0)));
        assert!(!worth_printing(last.as_ref(), "plain 0", s(9)));
        assert!(worth_printing(last.as_ref(), "plain 0", s(15)));
        assert!(worth_printing(last.as_ref(), "plain 0;cpu 1", s(7)));
        assert!(!worth_printing(last.as_ref(), "plain 0;cpu 1", s(5)));
    }

    #[test]
    fn a_round_is_one_line_with_the_conditions_that_failed() {
        let rows = vec![
            Row::plain(),
            Row {
                conditions: vec![Condition::Cpu(20)],
            },
            Row {
                conditions: vec![Condition::Offline],
            },
            Row {
                conditions: vec![Condition::Cores(1)],
            },
        ];
        let mut records = Vec::new();
        for n in 1..=4 {
            records.push(record(0, n, Mark::Pass));
        }
        records.push(record(1, 1, Mark::Fail));
        records.push(record(1, 2, Mark::Pass));
        records.push(record(2, 1, Mark::Pass));
        records.push(record(3, 1, Mark::Pass));
        let state = State {
            rows,
            records,
            elapsed: Duration::from_secs(75),
            budget: Budget::Time(Duration::from_secs(300)),
            phase: Phase::Rounds,
            needs: None,
        };
        assert_eq!(
            round_line(&state, 2),
            "round 2, 1m 15s: as it is: 0 of 4 failed; 20% of one CPU: 1 of 2 failed; 2 other conditions with no failures"
        );
    }

    #[test]
    fn outputs_are_kept_by_condition_and_run_in_a_directory_of_the_search() {
        let base = tempfile::tempdir().unwrap();
        let keeper = Keeper::start(Some(base.path().to_path_buf()), 4242, 1_798_666_245);
        let dir = base.path().join("20261230-213045-4242");
        assert_eq!(keeper.dir(), Some(&dir));
        let row = Row {
            conditions: vec![Condition::parse("net:connect=20ms").unwrap()],
        };
        let path = keeper.keep(&row, 3, "hello\n").unwrap();
        assert_eq!(path, dir.join("net-connect-20ms-3.log"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "hello\n");
        assert_eq!(
            keeper.keep(&Row::plain(), 1, "x"),
            Some(dir.join("plain-1.log"))
        );
    }

    #[test]
    fn last_points_to_the_newest_search_and_a_second_search_leaves_the_first_alone() {
        let base = tempfile::tempdir().unwrap();
        let first = Keeper::start(
            Some(base.path().to_path_buf()),
            std::process::id(),
            1_000_000,
        );
        let file = first.keep(&Row::plain(), 1, "first").unwrap();
        let second = Keeper::start(Some(base.path().to_path_buf()), 1, 2_000_000);
        second.keep(&Row::plain(), 1, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "first");
        let last = base.path().join("last");
        assert_eq!(
            std::fs::read_link(&last).unwrap(),
            PathBuf::from("19700124-033320-1")
        );
        assert_eq!(
            std::fs::read_to_string(last.join("plain-1.log")).unwrap(),
            "second"
        );
    }

    #[test]
    fn a_plain_last_directory_from_an_older_version_is_replaced_by_the_link() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(base.path().join("last")).unwrap();
        std::fs::write(base.path().join("last/plain-1.log"), "old").unwrap();
        Keeper::start(Some(base.path().to_path_buf()), 7, 1_000_000);
        assert!(base.path().join("last").is_symlink());
    }

    #[test]
    fn searches_older_than_the_newest_five_go_unless_they_are_in_use() {
        let base = tempfile::tempdir().unwrap();
        // pid 4194000 is not running; this program's own pid is.
        let running = std::process::id();
        Keeper::start(Some(base.path().to_path_buf()), running, 1_000);
        for n in 1..=6 {
            Keeper::start(
                Some(base.path().to_path_buf()),
                4_194_000 + n,
                1_000 + 100 * i64::from(n),
            );
        }
        let mut names: Vec<String> = std::fs::read_dir(base.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .filter(|n| n != "last")
            .collect();
        names.sort();
        // The oldest belongs to a running program and stays. Of the others, the oldest of the
        // seven that are not among the newest five went.
        assert_eq!(names.len(), 6, "{names:?}");
        assert!(names[0].ends_with(&format!("-{running}")), "{names:?}");
        assert!(names.iter().all(|n| !n.ends_with("-4194001")), "{names:?}");
    }

    #[test]
    fn a_stamp_is_the_date_and_time_in_utc() {
        assert_eq!(stamp(0), "19700101-000000");
        assert_eq!(stamp(1_798_666_245), "20261230-213045");
        assert_eq!(search_pid("20261230-213045-4242"), Some(4242));
        assert_eq!(search_pid("last"), None);
        assert_eq!(search_pid("20261230-213045-4242-x"), None);
    }

    #[test]
    fn the_state_dir_follows_xdg_state_home_or_home() {
        let os = |s: &str| Some(OsString::from(s));
        assert_eq!(
            state_dir_from(os("/state"), os("/home/a")),
            Some(PathBuf::from("/state/jostle"))
        );
        assert_eq!(
            state_dir_from(None, os("/home/a")),
            Some(PathBuf::from("/home/a/.local/state/jostle"))
        );
        // A path that is not absolute, or empty, is not used.
        assert_eq!(
            state_dir_from(os("state"), os("/home/a")),
            Some(PathBuf::from("/home/a/.local/state/jostle"))
        );
        assert_eq!(state_dir_from(os(""), None), None);
    }
}
