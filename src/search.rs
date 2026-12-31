//! The search: plain runs, then rounds of every condition against plain ones, until one
//! condition makes the command fail more often than chance explains. Then the narrowing.
//!
//! Time, random numbers, and the runner come in as parameters, so that tests can use made-up
//! runs.

use std::path::PathBuf;
use std::time::Duration;

use crate::condition::Condition;
use crate::failure::strip_colors;
use crate::rng::Rng;
use crate::run::{Exit, RunResult, Runner, StartError};
use crate::stats::fisher_greater;

/// The first plain runs, which show whether the command is flaky and not broken.
const FIRST_PLAIN: usize = 3;
/// A condition is found with at least this many failures.
const MIN_FAILURES: usize = 3;
/// Its p value, before it is divided by the number of conditions that are tried.
const SIGNIFICANCE: f64 = 0.01;
/// The runs of each value that the narrowing tries.
const NARROW_RUNS: usize = 8;
/// A run is never stopped for being slow before this long.
const LEAST_LIMIT: Duration = Duration::from_secs(30);
/// How many times as long as the slowest plain run a run may take.
const LIMIT_FACTOR: f64 = 10.0;
/// The limit of the very first run, when the budget is a number of runs.
const FIRST_LIMIT: Duration = Duration::from_secs(300);
/// The most output kept in memory for a failure.
const KEEP_FAILURE: usize = 64 * 1024;

pub trait Clock {
    /// Time since the search began.
    fn now(&self) -> Duration;
}

pub struct RealClock(pub std::time::Instant);

impl Clock for RealClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Pass,
    Fail,
    /// Stopped for taking too long. It is no failure by itself.
    Slow,
    /// A failure without the text that `--match` asks for.
    Other,
}

impl Mark {
    pub fn name(self) -> &'static str {
        match self {
            Mark::Pass => "pass",
            Mark::Fail => "fail",
            Mark::Slow => "too slow",
            Mark::Other => "other failure",
        }
    }
}

/// What a line of the result is about: no condition (plain), or one or more at once.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub conditions: Vec<Condition>,
}

impl Row {
    pub fn plain() -> Row {
        Row {
            conditions: Vec::new(),
        }
    }

    pub fn is_plain(&self) -> bool {
        self.conditions.is_empty()
    }

    pub fn describe(&self) -> String {
        if self.is_plain() {
            return "as it is".to_string();
        }
        let parts: Vec<String> = self.conditions.iter().map(Condition::describe).collect();
        parts.join(", ")
    }

    /// As `--with` arguments: `--with cpu=20 --with net=50ms`.
    pub fn with_args(&self) -> String {
        self.conditions
            .iter()
            .map(|c| format!("--with {c}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn name(&self) -> String {
        if self.is_plain() {
            return "plain".to_string();
        }
        let parts: Vec<String> = self.conditions.iter().map(Condition::to_string).collect();
        parts.join("+")
    }

    pub fn file_name(&self) -> String {
        if self.is_plain() {
            return "plain".to_string();
        }
        let parts: Vec<String> = self.conditions.iter().map(Condition::file_name).collect();
        parts.join("+")
    }

    fn slowdown(&self, cpus: usize) -> f64 {
        self.conditions
            .iter()
            .map(|c| c.slowdown(cpus))
            .product::<f64>()
            .max(1.0)
    }
}

#[derive(Clone, Debug)]
pub struct Record {
    pub row: usize,
    /// Counts from 1 in each row.
    pub n: usize,
    pub mark: Mark,
    pub exit: Exit,
    pub time: Duration,
    /// Kept for failures only.
    pub output: Option<String>,
    pub file: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Budget {
    Time(Duration),
    /// Runs of each condition.
    Times(usize),
}

pub struct Params {
    /// The conditions to try, each at its value.
    pub conditions: Vec<Condition>,
    pub budget: Budget,
    /// Go on after the first finding.
    pub all: bool,
    pub match_text: Option<String>,
    pub limit: Option<Duration>,
    /// How many CPUs there are, for the limit of a run under a condition that takes them away.
    pub cpus: usize,
    /// Narrow what is found.
    pub narrow: bool,
}

#[derive(Clone, Debug)]
pub struct State {
    pub rows: Vec<Row>,
    pub records: Vec<Record>,
    pub elapsed: Duration,
    pub budget: Budget,
    pub phase: Phase,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub runs: usize,
    pub passed: usize,
    pub failed: usize,
    pub slow: usize,
    pub other: usize,
}

impl State {
    pub fn counts(&self, row: usize) -> Counts {
        let mut c = Counts::default();
        for r in self.records.iter().filter(|r| r.row == row) {
            c.runs += 1;
            match r.mark {
                Mark::Pass => c.passed += 1,
                Mark::Fail => c.failed += 1,
                Mark::Slow => c.slow += 1,
                Mark::Other => c.other += 1,
            }
        }
        c
    }

    pub fn marks(&self, row: usize) -> Vec<Mark> {
        self.records
            .iter()
            .filter(|r| r.row == row)
            .map(|r| r.mark)
            .collect()
    }

    /// Whether any run failed, with the text or without.
    pub fn any_failed(&self) -> bool {
        self.records
            .iter()
            .any(|r| matches!(r.mark, Mark::Fail | Mark::Other))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Finding {
    pub row: usize,
    pub failed: usize,
    pub runs: usize,
    pub p: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Conditions that make it fail, the likeliest first.
    Found(Vec<Finding>),
    /// It fails at times, and no condition makes a difference.
    Flaky,
    Never,
    /// All of the first plain runs failed.
    Always,
    /// `--with`: the runs are all there is to say.
    Ran,
    /// Every condition was left out, so that nothing was tried.
    NothingToTry,
}

/// What the narrowing tried and found for one finding.
#[derive(Clone, Debug, PartialEq)]
pub struct Narrowing {
    pub found: usize,
    /// Milder values, in the order that they were tried.
    pub tried: Vec<usize>,
    /// The mildest value that still fails about as often: the found row itself if none does.
    pub mildest: usize,
    /// Each kind of call alone, in the order that they were tried.
    pub alone: Vec<usize>,
    /// The kinds of call that are enough by themselves.
    pub enough: Vec<usize>,
}

pub struct Outcome {
    pub state: State,
    pub verdict: Verdict,
    pub narrowing: Vec<Narrowing>,
    pub interrupted: bool,
    pub rounds: usize,
    /// How long the search took, without the narrowing.
    pub search_time: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Plain,
    Rounds,
    Narrowing,
}

/// What watches a search: the block on a terminal, the lines of a round, the files of outputs.
pub trait Observer {
    fn row_added(&mut self, _state: &State, _row: usize) {}
    fn phase(&mut self, _state: &State) {}
    fn run_started(&mut self, _state: &State, _row: usize) {}
    /// Gives the output of a finished run to be kept; returns where it was kept.
    fn keep_output(&mut self, _row: &Row, _n: usize, _output: &str) -> Option<PathBuf> {
        None
    }
    fn run_finished(&mut self, _state: &State, _record: &Record) {}
    fn round_over(&mut self, _state: &State, _round: usize) {}
}

pub struct NoObserver;
impl Observer for NoObserver {}

/// What a search is given to work with.
pub struct Env<'a> {
    pub runner: &'a mut dyn Runner,
    pub clock: &'a dyn Clock,
    pub rng: &'a mut Rng,
    pub observer: &'a mut dyn Observer,
}

pub fn classify(result: &RunResult, match_text: Option<&str>) -> Mark {
    match &result.exit {
        Exit::Slow => Mark::Slow,
        Exit::Code(0) => Mark::Pass,
        _ => match match_text {
            Some(text) if !strip_colors(&result.output).contains(text) => Mark::Other,
            _ => Mark::Fail,
        },
    }
}

struct Search<'a, 'b> {
    params: &'a Params,
    env: &'a mut Env<'b>,
    state: State,
    interrupted: bool,
    /// When the narrowing began.
    search_end: Option<Duration>,
}

/// Runs the conditions against plain runs, in rounds, until one is found or the budget is
/// spent.
pub fn search(params: &Params, env: &mut Env) -> Result<Outcome, StartError> {
    let mut rows = vec![Row::plain()];
    rows.extend(params.conditions.iter().map(|c| Row {
        conditions: vec![c.clone()],
    }));
    Search::new(params, env, rows, params.budget).go()
}

/// Runs one row again and again: `--with`.
pub fn repeat(
    params: &Params,
    row: Row,
    times: usize,
    until_fail: bool,
    env: &mut Env,
) -> Result<Outcome, StartError> {
    let mut s = Search::new(params, env, vec![row], Budget::Times(times));
    s.observer_rows();
    s.phase(Phase::Rounds);
    for _ in 0..times {
        match s.run_one(0)? {
            Some(Mark::Fail) if until_fail => break,
            Some(_) => {}
            None => break,
        }
    }
    s.tick();
    Ok(s.finish(Verdict::Ran, 0, Vec::new()))
}

impl<'a, 'b> Search<'a, 'b> {
    fn new(params: &'a Params, env: &'a mut Env<'b>, rows: Vec<Row>, budget: Budget) -> Self {
        Search {
            params,
            env,
            state: State {
                rows,
                records: Vec::new(),
                elapsed: Duration::ZERO,
                budget,
                phase: Phase::Plain,
            },
            interrupted: false,
            search_end: None,
        }
    }

    fn observer_rows(&mut self) {
        for row in 0..self.state.rows.len() {
            self.env.observer.row_added(&self.state, row);
        }
    }

    fn tick(&mut self) {
        self.state.elapsed = self.env.clock.now();
    }

    fn phase(&mut self, phase: Phase) {
        self.tick();
        self.state.phase = phase;
        self.env.observer.phase(&self.state);
    }

    fn tried(&self) -> usize {
        self.params.conditions.len()
    }

    fn go(&mut self) -> Result<Outcome, StartError> {
        self.observer_rows();
        self.phase(Phase::Plain);
        if self.tried() == 0 {
            return Ok(self.finish(Verdict::NothingToTry, 0, Vec::new()));
        }
        for _ in 0..FIRST_PLAIN {
            if self.run_one(0)?.is_none() {
                return Ok(self.finish(Verdict::Never, 0, Vec::new()));
            }
        }
        let plain = self.state.counts(0);
        if plain.failed + plain.other == plain.runs {
            return Ok(self.finish(Verdict::Always, 0, Vec::new()));
        }
        self.phase(Phase::Rounds);
        let mut rounds = 0;
        loop {
            if !self.round()? {
                break;
            }
            rounds += 1;
            self.tick();
            self.env.observer.round_over(&self.state, rounds);
            if !self.params.all && !self.findings().is_empty() {
                break;
            }
            if self.spent(rounds) {
                break;
            }
        }
        let found = self.findings();
        let verdict = self.verdict(found);
        self.tick();
        self.search_end = Some(self.state.elapsed);
        let narrowing = match &verdict {
            Verdict::Found(findings) if self.params.narrow && !self.interrupted => {
                self.narrow_all(findings)?
            }
            _ => Vec::new(),
        };
        Ok(self.finish(verdict, rounds, narrowing))
    }

    fn finish(&mut self, verdict: Verdict, rounds: usize, narrowing: Vec<Narrowing>) -> Outcome {
        self.tick();
        Outcome {
            state: self.state.clone(),
            verdict,
            narrowing,
            interrupted: self.interrupted,
            rounds,
            search_time: self.search_end.unwrap_or(self.state.elapsed),
        }
    }

    /// One run of every condition in a random order, and then one plain run. False when the
    /// search is to stop before the round is over.
    fn round(&mut self) -> Result<bool, StartError> {
        let mut order: Vec<usize> = (1..=self.tried()).collect();
        self.env.rng.shuffle(&mut order);
        for row in order {
            if self.out_of_time() {
                return Ok(false);
            }
            if self.leave_for_later(row) {
                continue;
            }
            if self.run_one(row)?.is_none() {
                return Ok(false);
            }
        }
        if self.out_of_time() {
            return Ok(false);
        }
        Ok(self.run_one(0)?.is_some())
    }

    fn out_of_time(&mut self) -> bool {
        self.tick();
        matches!(self.state.budget, Budget::Time(t) if self.state.elapsed >= t)
    }

    fn spent(&self, rounds: usize) -> bool {
        match self.state.budget {
            Budget::Time(t) => self.state.elapsed >= t,
            Budget::Times(n) => rounds >= n,
        }
    }

    /// A condition whose run is long does not get more than a third of the time that is left,
    /// so that the others still get their runs. The first run of one that would not fit at
    /// all is left out too. With one condition only, nothing is left out.
    fn leave_for_later(&self, row: usize) -> bool {
        let Budget::Time(total) = self.state.budget else {
            return false;
        };
        let left = total.saturating_sub(self.state.elapsed);
        let mine = self.state.counts(row).runs;
        let cost = self.estimate(row);
        self.tried() > 1 && cost > left / 3 && (mine > 0 || cost > left)
    }

    /// How long a run of the row is expected to take.
    fn estimate(&self, row: usize) -> Duration {
        let mean = |row: usize| -> Option<Duration> {
            let times: Vec<Duration> = self
                .state
                .records
                .iter()
                .filter(|r| r.row == row && r.mark != Mark::Slow)
                .map(|r| r.time)
                .collect();
            (!times.is_empty()).then(|| times.iter().sum::<Duration>() / times.len() as u32)
        };
        mean(row).unwrap_or_else(|| {
            mean(0)
                .unwrap_or_default()
                .mul_f64(self.state.rows[row].slowdown(self.params.cpus))
        })
    }

    /// When a run is stopped for taking too long.
    fn limit_for(&self, row: usize) -> Duration {
        if let Some(limit) = self.params.limit {
            return limit;
        }
        let slowest = self
            .state
            .records
            .iter()
            .filter(|r| r.row == 0 && r.mark != Mark::Slow)
            .map(|r| r.time)
            .max();
        match (slowest, self.state.budget) {
            (Some(s), _) => {
                let scaled =
                    s.mul_f64(LIMIT_FACTOR * self.state.rows[row].slowdown(self.params.cpus));
                scaled.max(LEAST_LIMIT)
            }
            (None, Budget::Time(t)) => t.max(LEAST_LIMIT),
            (None, Budget::Times(_)) => FIRST_LIMIT,
        }
    }

    /// One run. None when jostle was interrupted.
    fn run_one(&mut self, row: usize) -> Result<Option<Mark>, StartError> {
        self.tick();
        self.env.observer.run_started(&self.state, row);
        let limit = self.limit_for(row);
        let result = self
            .env
            .runner
            .run(&self.state.rows[row].conditions, limit)?;
        if result.interrupted {
            self.interrupted = true;
            return Ok(None);
        }
        let mark = classify(&result, self.params.match_text.as_deref());
        let n = self.state.counts(row).runs + 1;
        let file = self
            .env
            .observer
            .keep_output(&self.state.rows[row], n, &result.output);
        let output = (mark != Mark::Pass).then(|| tail_bytes(&result.output, KEEP_FAILURE));
        self.state.records.push(Record {
            row,
            n,
            mark,
            exit: result.exit,
            time: result.time,
            output,
            file,
        });
        self.tick();
        let record = self.state.records.last().expect("just pushed").clone();
        self.env.observer.run_finished(&self.state, &record);
        Ok(Some(mark))
    }

    /// The conditions that make it fail, the likeliest first.
    pub fn findings(&self) -> Vec<Finding> {
        let plain = self.state.counts(0);
        let threshold = SIGNIFICANCE / self.tried() as f64;
        let mut found: Vec<Finding> = (1..=self.tried())
            .filter_map(|row| {
                let c = self.state.counts(row);
                if c.failed < MIN_FAILURES {
                    return None;
                }
                let p = fisher_greater(
                    c.failed as u64,
                    c.passed as u64,
                    plain.failed as u64,
                    plain.passed as u64,
                );
                (p < threshold).then_some(Finding {
                    row,
                    failed: c.failed,
                    runs: c.runs,
                    p,
                })
            })
            .collect();
        found.sort_by(|a, b| a.p.total_cmp(&b.p).then(b.failed.cmp(&a.failed)));
        found
    }

    fn verdict(&self, found: Vec<Finding>) -> Verdict {
        if !found.is_empty() {
            Verdict::Found(found)
        } else if self.state.any_failed() {
            Verdict::Flaky
        } else {
            Verdict::Never
        }
    }

    fn add_row(&mut self, condition: Condition) -> usize {
        self.state.rows.push(Row {
            conditions: vec![condition],
        });
        let row = self.state.rows.len() - 1;
        self.env.observer.row_added(&self.state, row);
        row
    }

    /// Narrows each finding, within half as much time again as the search took.
    fn narrow_all(&mut self, findings: &[Finding]) -> Result<Vec<Narrowing>, StartError> {
        let began = self.state.elapsed;
        let until = began + began / 2;
        self.phase(Phase::Narrowing);
        let mut out = Vec::new();
        for finding in findings {
            if self.interrupted || self.clock_now() >= until {
                break;
            }
            out.push(self.narrow(finding.row, until)?);
        }
        Ok(out)
    }

    fn clock_now(&mut self) -> Duration {
        self.tick();
        self.state.elapsed
    }

    fn narrow(&mut self, found: usize, until: Duration) -> Result<Narrowing, StartError> {
        let condition = self.state.rows[found].conditions[0].clone();
        let c = self.state.counts(found);
        let rate = c.failed as f64 / (c.passed + c.failed).max(1) as f64;
        // Half as often as the found value did, over the runs that each value gets.
        let need = ((rate / 2.0 * NARROW_RUNS as f64).ceil() as usize).max(1);
        let mut narrowing = Narrowing {
            found,
            tried: Vec::new(),
            mildest: found,
            alone: Vec::new(),
            enough: Vec::new(),
        };
        for milder in condition.milder() {
            if self.interrupted || self.clock_now() >= until {
                return Ok(narrowing);
            }
            let row = self.add_row(milder);
            narrowing.tried.push(row);
            if self.fails_enough(row, need, until)? {
                narrowing.mildest = row;
                break;
            }
        }
        let base = self.state.rows[narrowing.mildest].conditions[0].clone();
        for alone in base.alone() {
            if self.interrupted || self.clock_now() >= until {
                break;
            }
            let row = self.add_row(alone);
            narrowing.alone.push(row);
            if self.fails_enough(row, need, until)? {
                narrowing.enough.push(row);
            }
        }
        Ok(narrowing)
    }

    /// Runs the row up to `NARROW_RUNS` times, until it is clear whether it fails `need` times.
    fn fails_enough(
        &mut self,
        row: usize,
        need: usize,
        until: Duration,
    ) -> Result<bool, StartError> {
        for _ in 0..NARROW_RUNS {
            if self.interrupted || self.clock_now() >= until {
                break;
            }
            if self.run_one(row)?.is_none() {
                break;
            }
            let c = self.state.counts(row);
            if c.failed >= need {
                return Ok(true);
            }
            if c.failed + NARROW_RUNS.saturating_sub(c.runs) < need {
                return Ok(false);
            }
        }
        Ok(self.state.counts(row).failed >= need)
    }
}

/// The last `max` bytes of a text, from the start of a character.
fn tail_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut from = text.len() - max;
    while !text.is_char_boundary(from) {
        from += 1;
    }
    text[from..].to_string()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;

    /// A runner of made-up runs. `behavior` says what a run under the conditions does, from
    /// the number of the run and a random number between 0 and 1. Every run takes `seconds`
    /// of the fake clock, times the slowdown of the conditions.
    struct Fake<F: FnMut(&[Condition], f64) -> bool> {
        clock: Rc<Cell<Duration>>,
        rng: Rng,
        seconds: f64,
        behavior: F,
        runs: usize,
        log: Vec<Vec<Condition>>,
    }

    impl<F: FnMut(&[Condition], f64) -> bool> Runner for Fake<F> {
        fn run(
            &mut self,
            conditions: &[Condition],
            _limit: Duration,
        ) -> Result<RunResult, StartError> {
            self.runs += 1;
            self.log.push(conditions.to_vec());
            let fails = (self.behavior)(conditions, self.rng.unit());
            let slow: f64 = conditions.iter().map(|c| c.slowdown(4)).product();
            let time = Duration::from_secs_f64(self.seconds * slow);
            self.clock.set(self.clock.get() + time);
            Ok(RunResult {
                exit: Exit::Code(i32::from(fails)),
                output: if fails {
                    "boom 7\n".into()
                } else {
                    "ok\n".into()
                },
                time,
                interrupted: false,
                filtered: 0,
                unreadable: 0,
            })
        }
    }

    struct FakeClock(Rc<Cell<Duration>>);
    impl Clock for FakeClock {
        fn now(&self) -> Duration {
            self.0.get()
        }
    }

    fn params(budget: Budget, conditions: &[&str]) -> Params {
        Params {
            conditions: conditions
                .iter()
                .map(|c| Condition::parse(c).unwrap())
                .collect(),
            budget,
            all: false,
            match_text: None,
            limit: None,
            cpus: 4,
            narrow: true,
        }
    }

    fn go<F: FnMut(&[Condition], f64) -> bool>(
        params: &Params,
        seconds: f64,
        behavior: F,
    ) -> (Outcome, Vec<Vec<Condition>>) {
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let mut fake = Fake {
            clock: clock.clone(),
            rng: Rng::new(11),
            seconds,
            behavior,
            runs: 0,
            log: Vec::new(),
        };
        let fake_clock = FakeClock(clock);
        let mut rng = Rng::new(5);
        let mut observer = NoObserver;
        let mut env = Env {
            runner: &mut fake,
            clock: &fake_clock,
            rng: &mut rng,
            observer: &mut observer,
        };
        let outcome = search(params, &mut env).unwrap();
        (outcome, fake.log)
    }

    fn minutes(m: u64) -> Budget {
        Budget::Time(Duration::from_secs(m * 60))
    }

    fn found_names(o: &Outcome) -> Vec<String> {
        match &o.verdict {
            Verdict::Found(f) => f.iter().map(|f| o.state.rows[f.row].name()).collect(),
            other => panic!("not found: {other:?}"),
        }
    }

    #[test]
    fn a_condition_that_fails_every_time_is_found_and_the_search_stops() {
        let p = params(minutes(5), &["cpu", "disk", "zone"]);
        let (o, _) = go(&p, 1.0, |c, _| c.contains(&Condition::Cpu(20)));
        assert_eq!(found_names(&o), ["cpu=20"]);
        // Nothing but cpu fails, and the search did not go on to the end of five minutes.
        assert!(o.state.elapsed < Duration::from_secs(240));
        let c = o.state.counts(1);
        assert!(c.failed >= 3 && c.passed == 0);
        assert_eq!(o.state.counts(0).failed, 0);
    }

    #[test]
    fn narrowing_finds_the_mildest_value_that_still_fails() {
        // Fails at 40% of a CPU and below.
        let mut p = params(minutes(30), &["cpu=20", "zone"]);
        p.all = true;
        let (o, _) = go(&p, 1.0, |c, _| {
            c.iter().any(|c| matches!(c, Condition::Cpu(n) if *n <= 40))
        });
        assert_eq!(o.narrowing.len(), 1);
        let n = &o.narrowing[0];
        let names: Vec<String> = n.tried.iter().map(|r| o.state.rows[*r].name()).collect();
        assert_eq!(names, ["cpu=80", "cpu=60", "cpu=40"]);
        assert_eq!(o.state.rows[n.mildest].name(), "cpu=40");
    }

    #[test]
    fn narrowing_finds_the_kind_of_call_that_is_enough() {
        let mut p = params(minutes(30), &["net", "zone"]);
        p.all = true;
        let (o, _) = go(&p, 0.5, |c, _| {
            c.iter().any(|c| match c {
                Condition::Net(d) => {
                    d.call.is_none() || d.call == Some(crate::condition::Call::Connect)
                }
                _ => false,
            })
        });
        let n = &o.narrowing[0];
        let enough: Vec<String> = n.enough.iter().map(|r| o.state.rows[*r].name()).collect();
        assert_eq!(enough, ["net:connect=1.25ms"]);
        assert_eq!(n.alone.len(), 5);
    }

    fn answer_text(o: &Outcome) -> String {
        let command = vec!["prog".to_string()];
        let ctx = crate::report::Context {
            command: &command,
            left_out: &[],
            match_text: None,
            saved_in: None,
            for_text: "--for 5m".to_string(),
        };
        crate::report::render(o, &ctx, &crate::report::Style { color: false })
    }

    #[test]
    fn the_answer_says_when_no_single_kind_of_call_is_enough() {
        let mut p = params(minutes(30), &["net", "zone"]);
        p.all = true;
        // Fails only when both connect and send are held back, which no kind alone does.
        let (o, _) = go(&p, 0.5, |c, _| {
            c.iter()
                .any(|c| matches!(c, Condition::Net(d) if d.call.is_none()))
        });
        let text = answer_text(&o);
        assert!(text.contains("Each kind of call alone"), "{text}");
        assert!(text.contains("None of them is enough by itself"), "{text}");
    }

    #[test]
    fn the_answer_names_the_kind_of_call_that_is_enough() {
        let mut p = params(minutes(30), &["net", "zone"]);
        p.all = true;
        let (o, _) = go(&p, 0.5, |c, _| {
            c.iter().any(|c| match c {
                Condition::Net(d) => {
                    d.call.is_none() || d.call == Some(crate::condition::Call::Connect)
                }
                _ => false,
            })
        });
        let text = answer_text(&o);
        assert!(text.contains("enough by itself"), "{text}");
        assert!(!text.contains("None of them is enough"), "{text}");
    }

    #[test]
    fn a_command_that_never_fails_runs_until_the_time_is_over() {
        let p = params(minutes(2), &["cpu", "zone"]);
        let (o, _) = go(&p, 1.0, |_, _| false);
        assert_eq!(o.verdict, Verdict::Never);
        assert!(o.state.elapsed >= Duration::from_secs(120));
        assert!(!o.state.any_failed());
    }

    #[test]
    fn a_command_that_always_fails_is_broken_not_flaky() {
        let p = params(minutes(5), &["cpu", "zone"]);
        let (o, log) = go(&p, 1.0, |_, _| true);
        assert_eq!(o.verdict, Verdict::Always);
        assert_eq!(log.len(), 3);
        assert!(log.iter().all(Vec::is_empty));
    }

    #[test]
    fn failures_that_no_condition_causes_are_flaky() {
        let p = params(minutes(10), &["cpu", "disk", "zone"]);
        let (o, _) = go(&p, 1.0, |_, r| r < 0.25);
        assert_eq!(o.verdict, Verdict::Flaky);
        assert!(o.state.any_failed());
    }

    #[test]
    fn a_number_of_runs_gives_that_many_runs_of_each_condition() {
        let p = params(Budget::Times(4), &["cpu", "zone"]);
        let (o, _) = go(&p, 1.0, |_, _| false);
        assert_eq!(o.state.counts(1).runs, 4);
        assert_eq!(o.state.counts(2).runs, 4);
        // Three first, then one in each round.
        assert_eq!(o.state.counts(0).runs, 3 + 4);
        assert_eq!(o.rounds, 4);
    }

    #[test]
    fn every_round_has_every_condition_once_and_one_plain_run() {
        let p = params(Budget::Times(3), &["cpu", "zone", "disk"]);
        let (_, log) = go(&p, 1.0, |_, _| false);
        let after_first: &[Vec<Condition>] = &log[3..];
        for round in after_first.chunks(4) {
            assert_eq!(round.len(), 4);
            assert_eq!(round.last().unwrap().len(), 0, "plain run is last");
            let mut kinds: Vec<String> = round[..3].iter().map(|c| c[0].to_string()).collect();
            kinds.sort();
            assert_eq!(kinds, ["cpu=20", "disk=20ms", "zone=Pacific/Kiritimati"]);
        }
    }

    #[test]
    fn two_failures_are_not_enough() {
        // Two failures under cpu, whatever the p value.
        let mut n = 0;
        let p = params(Budget::Times(6), &["cpu", "zone"]);
        let (o, _) = go(&p, 1.0, move |c, _| {
            if c == [Condition::Cpu(20)] {
                n += 1;
                n <= 2
            } else {
                false
            }
        });
        assert_eq!(o.verdict, Verdict::Flaky);
    }

    #[test]
    fn the_p_value_is_divided_by_the_number_of_conditions() {
        // 3 failures against 0 in 6 plain runs has p = 1/84, below 0.01 and not below 0.01/10.
        let many = [
            "cpu", "cores", "busy", "disk", "net", "threads", "offline", "together", "zone",
            "clock",
        ];
        let p = params(Budget::Times(3), &many);
        let (o, _) = go(&p, 1.0, |c, _| c == [Condition::Cpu(20)]);
        assert_eq!(o.state.counts(1).failed, 3);
        assert_eq!(o.state.counts(0).passed, 6);
        assert!(
            !matches!(o.verdict, Verdict::Found(_)),
            "found with p = 1/84 among ten conditions"
        );
        // The same runs among two conditions need p below 0.005, which 4 of 4 against 7 gives
        // (1/330) and 3 of 3 against 6 does not.
        let few = params(Budget::Times(6), &["cpu", "zone"]);
        let (o, _) = go(&few, 1.0, |c, _| c == [Condition::Cpu(20)]);
        assert_eq!(found_names(&o), ["cpu=20"]);
        assert_eq!(o.state.counts(1).failed, 4);
    }

    #[test]
    fn all_goes_on_to_find_more_than_one() {
        let mut p = params(minutes(3), &["cpu", "disk", "zone"]);
        p.all = true;
        p.narrow = false;
        let (o, _) = go(&p, 1.0, |c, _| {
            c.contains(&Condition::Cpu(20)) || matches!(c.first(), Some(Condition::Disk(_)))
        });
        let mut names = found_names(&o);
        names.sort();
        assert_eq!(names, ["cpu=20", "disk=20ms"]);
        assert!(o.state.elapsed >= Duration::from_secs(180));
    }

    #[test]
    fn slow_runs_are_no_failures_and_no_passes() {
        let p = params(Budget::Times(3), &["cpu", "zone"]);
        let clock = Rc::new(Cell::new(Duration::ZERO));
        struct Slow(Rc<Cell<Duration>>);
        impl Runner for Slow {
            fn run(&mut self, c: &[Condition], _: Duration) -> Result<RunResult, StartError> {
                self.0.set(self.0.get() + Duration::from_secs(1));
                let slow = c == [Condition::Cpu(20)];
                Ok(RunResult {
                    exit: if slow { Exit::Slow } else { Exit::Code(0) },
                    output: String::new(),
                    time: Duration::from_secs(1),
                    interrupted: false,
                    filtered: 0,
                    unreadable: 0,
                })
            }
        }
        let mut runner = Slow(clock.clone());
        let fake_clock = FakeClock(clock);
        let mut rng = Rng::new(1);
        let mut observer = NoObserver;
        let mut env = Env {
            runner: &mut runner,
            clock: &fake_clock,
            rng: &mut rng,
            observer: &mut observer,
        };
        let o = search(&p, &mut env).unwrap();
        let c = o.state.counts(1);
        assert_eq!((c.slow, c.passed, c.failed), (3, 0, 0));
        assert_eq!(o.verdict, Verdict::Never);
    }

    #[test]
    fn match_counts_only_failures_with_the_text() {
        let r = |out: &str, code| RunResult {
            exit: Exit::Code(code),
            output: out.to_string(),
            time: Duration::ZERO,
            interrupted: false,
            filtered: 0,
            unreadable: 0,
        };
        assert_eq!(
            classify(&r("a\nrace detected\n", 1), Some("race")),
            Mark::Fail
        );
        assert_eq!(classify(&r("a\ntimeout\n", 1), Some("race")), Mark::Other);
        assert_eq!(classify(&r("race\n", 0), Some("race")), Mark::Pass);
        assert_eq!(
            classify(&r("\x1b[31mrace\x1b[0m", 1), Some("race")),
            Mark::Fail
        );
        assert_eq!(classify(&r("x", 1), None), Mark::Fail);
        let slow = RunResult {
            exit: Exit::Slow,
            ..r("", 0)
        };
        assert_eq!(classify(&slow, None), Mark::Slow);
    }

    #[test]
    fn other_failures_do_not_make_a_condition_found() {
        let mut p = params(Budget::Times(5), &["cpu", "zone"]);
        p.match_text = Some("never in the output".into());
        let (o, _) = go(&p, 1.0, |c, _| c == [Condition::Cpu(20)]);
        assert_eq!(o.state.counts(1).other, 5);
        assert_eq!(o.state.counts(1).failed, 0);
        assert!(!matches!(o.verdict, Verdict::Found(_)));
        assert!(o.state.any_failed());
    }

    #[test]
    fn a_condition_that_takes_long_does_not_take_the_time_of_the_others() {
        // cpu=2 makes a run 50 times as long. Five minutes and 1s plain runs: it gets one run
        // while the others have had none, and then it waits for the others.
        let p = params(minutes(5), &["cpu=2", "zone", "disk"]);
        let (o, _) = go(&p, 1.0, |_, _| false);
        let slow = o.state.counts(1).runs;
        let quick = o.state.counts(2).runs;
        assert!(slow <= 3, "slow got {slow} runs");
        assert!(quick > slow * 3, "quick got {quick} runs");
    }

    #[test]
    fn repeat_stops_at_the_first_failure_when_asked() {
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let mut calls = 0;
        let mut fake = Fake {
            clock: clock.clone(),
            rng: Rng::new(1),
            seconds: 0.1,
            behavior: |_: &[Condition], _| {
                calls += 1;
                calls == 4
            },
            runs: 0,
            log: Vec::new(),
        };
        let fake_clock = FakeClock(clock);
        let mut rng = Rng::new(1);
        let mut observer = NoObserver;
        let mut env = Env {
            runner: &mut fake,
            clock: &fake_clock,
            rng: &mut rng,
            observer: &mut observer,
        };
        let p = params(Budget::Times(10), &[]);
        let row = Row {
            conditions: vec![Condition::Cpu(20)],
        };
        let o = repeat(&p, row, 10, true, &mut env).unwrap();
        assert_eq!(o.state.counts(0).runs, 4);
        assert_eq!(o.state.counts(0).failed, 1);
        assert_eq!(o.verdict, Verdict::Ran);
    }

    #[test]
    fn the_limit_scales_with_the_slowest_plain_run_and_the_condition() {
        let p = params(minutes(5), &["cpu=10", "zone"]);
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let mut fake = Fake {
            clock: clock.clone(),
            rng: Rng::new(1),
            seconds: 20.0,
            behavior: |_: &[Condition], _| false,
            runs: 0,
            log: Vec::new(),
        };
        let fake_clock = FakeClock(clock);
        let mut rng = Rng::new(1);
        let mut observer = NoObserver;
        let mut env = Env {
            runner: &mut fake,
            clock: &fake_clock,
            rng: &mut rng,
            observer: &mut observer,
        };
        let rows = vec![
            Row::plain(),
            Row {
                conditions: vec![Condition::Cpu(10)],
            },
        ];
        let mut s = Search::new(&p, &mut env, rows, p.budget);
        // No plain run yet: the whole budget.
        assert_eq!(s.limit_for(0), Duration::from_secs(300));
        s.run_one(0).unwrap();
        // 10 times 20 s, and 10 times that again for a tenth of a CPU.
        assert_eq!(s.limit_for(0), Duration::from_secs(200));
        assert_eq!(s.limit_for(1), Duration::from_secs(2000));
    }

    #[test]
    fn tail_bytes_cuts_at_a_character() {
        assert_eq!(tail_bytes("abcdef", 3), "def");
        assert_eq!(tail_bytes("ab", 3), "ab");
        assert_eq!(tail_bytes("a\u{e9}b", 2), "b");
    }
}
