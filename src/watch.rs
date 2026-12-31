//! What watches a search while it runs: the block on a terminal or one line for each round,
//! and the files that keep the output of every run.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::condition::clock_time;
use crate::screen::{Block, Mode, View};
use crate::search::{Mark, Observer, Phase, Record, Row, State};

/// Where the output of every run of the last search is kept.
pub fn last_dir() -> Option<PathBuf> {
    last_dir_from(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
}

fn last_dir_from(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let base = match xdg {
        Some(p) if !p.is_empty() && Path::new(&p).is_absolute() => PathBuf::from(p),
        _ => PathBuf::from(home?).join(".local/state"),
    };
    Some(base.join("jostle").join("last"))
}

/// Keeps the output of each run in a file. The next search replaces them.
pub struct Keeper {
    dir: Option<PathBuf>,
}

impl Keeper {
    pub fn new(dir: Option<PathBuf>) -> Keeper {
        let dir = dir.and_then(|d| match fresh_dir(&d) {
            Ok(()) => Some(d),
            Err(e) => {
                eprintln!(
                    "jostle: can't keep the output of the runs in {}: {e}. Set XDG_STATE_HOME to a directory that can be written.",
                    d.display()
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

/// An empty directory: what the last search left there is removed.
fn fresh_dir(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "log") {
                std::fs::remove_file(path)?;
            }
        }
    }
    std::fs::create_dir_all(dir)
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
        if matches!(self.display, Display::Lines) && state.phase == Phase::Narrowing {
            self.line("found one; looking for the mildest value that still fails");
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
        };
        assert_eq!(
            round_line(&state, 2),
            "round 2, 1m 15s: as it is: 0 of 4 failed; 20% of one CPU: 1 of 2 failed; 2 other conditions with no failures"
        );
    }

    #[test]
    fn outputs_are_kept_by_condition_and_run_and_replaced_by_the_next_search() {
        let dir = tempfile::tempdir().unwrap();
        let last = dir.path().join("jostle").join("last");
        std::fs::create_dir_all(&last).unwrap();
        std::fs::write(last.join("plain-1.log"), "old").unwrap();
        std::fs::write(last.join("notes.txt"), "mine").unwrap();
        let keeper = Keeper::new(Some(last.clone()));
        assert!(!last.join("plain-1.log").exists());
        assert!(last.join("notes.txt").exists());
        let row = Row {
            conditions: vec![Condition::parse("net:connect=20ms").unwrap()],
        };
        let path = keeper.keep(&row, 3, "hello\n").unwrap();
        assert_eq!(path, last.join("net-connect-20ms-3.log"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "hello\n");
        assert_eq!(
            keeper.keep(&Row::plain(), 1, "x"),
            Some(last.join("plain-1.log"))
        );
    }

    #[test]
    fn the_state_dir_follows_xdg_state_home_or_home() {
        let os = |s: &str| Some(OsString::from(s));
        assert_eq!(
            last_dir_from(os("/state"), os("/home/a")),
            Some(PathBuf::from("/state/jostle/last"))
        );
        assert_eq!(
            last_dir_from(None, os("/home/a")),
            Some(PathBuf::from("/home/a/.local/state/jostle/last"))
        );
        // A path that is not absolute, or empty, is not used.
        assert_eq!(
            last_dir_from(os("state"), os("/home/a")),
            Some(PathBuf::from("/home/a/.local/state/jostle/last"))
        );
        assert_eq!(last_dir_from(os(""), None), None);
    }
}
