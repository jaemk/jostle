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
/// The least and the most runs of each value that the closer look tries.
const LEAST_RUNS: usize = 8;
const MOST_RUNS: usize = 30;
/// A stronger value is strong enough when it fails in this share of its runs.
const STRONG_ENOUGH: f64 = 0.8;
/// The closer look takes at least this long.
const LEAST_LOOK: Duration = Duration::from_secs(30);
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
    /// Calls whose address `offline` could not read, which went through.
    pub unreadable: usize,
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
    /// The least time in which a search like this one can find a cause: what is known of how
    /// long the runs take, times the rounds that it takes at the least.
    pub needs: Option<Duration>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub runs: usize,
    pub passed: usize,
    pub failed: usize,
    pub slow: usize,
    pub other: usize,
}

/// The runs under conditions that slow the command down, and the others.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Quick {
    pub slowed_failed: usize,
    pub slowed_runs: usize,
    pub other_failed: usize,
    pub other_runs: usize,
    pub p: f64,
}

/// Below this chance of luck, the answer says that it fails less often when it is slowed down.
const QUICK_P: f64 = 0.02;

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

    /// How long a plain run takes and what the search needs, when that is more than it has.
    pub fn too_short(&self) -> Option<(Duration, Duration)> {
        let (Budget::Time(has), Some(needs)) = (self.budget, self.needs) else {
            return None;
        };
        (needs > has).then(|| (median(&mut self.times(0)).unwrap_or_default(), needs))
    }

    /// Whether it failed less often under the conditions that slow it down, all together, than
    /// in its other runs. A program that goes on before something is ready fails like that.
    pub fn fails_when_quick(&self) -> Option<Quick> {
        let mut quick = Quick::default();
        for (r, row) in self.rows.iter().enumerate() {
            let c = self.counts(r);
            let runs = c.passed + c.failed;
            if row.conditions.iter().any(Condition::slows) {
                quick.slowed_failed += c.failed;
                quick.slowed_runs += runs;
            } else {
                quick.other_failed += c.failed;
                quick.other_runs += runs;
            }
        }
        quick.p = fisher_greater(
            quick.other_failed as u64,
            (quick.other_runs - quick.other_failed) as u64,
            quick.slowed_failed as u64,
            (quick.slowed_runs - quick.slowed_failed) as u64,
        );
        (quick.p < QUICK_P).then_some(quick)
    }

    /// The times of the runs of a row that were not stopped, in the order that they ran.
    fn times(&self, row: usize) -> Vec<Duration> {
        self.records
            .iter()
            .filter(|r| r.row == row && r.mark != Mark::Slow)
            .map(|r| r.time)
            .collect()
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
    /// Stronger values, in the order that they were tried. Only when it failed in less than
    /// half of its runs.
    pub stronger: Vec<usize>,
    /// Milder values, in the order that they were tried. Only when it failed in half of its
    /// runs or more.
    pub tried: Vec<usize>,
    /// The mildest value that still fails about as often: the found row itself if none does.
    pub mildest: usize,
    /// The value that failed most often, the found one or a stronger one. The kinds of call
    /// were tried at it.
    pub best: usize,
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
    /// How many conditions were tried against plain runs.
    pub tried: usize,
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
                needs: None,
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
            if !self.params.all && is_look_round(rounds) && !self.findings().is_empty() {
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
            tried: self.tried(),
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
        // The median: the first run of a test program can include a build.
        let typical = |row: usize| -> Option<Duration> { median(&mut self.state.times(row)) };
        typical(row).unwrap_or_else(|| {
            typical(0)
                .unwrap_or_default()
                .mul_f64(self.state.rows[row].slowdown(self.params.cpus))
        })
    }

    /// Whether the search has not had the least rounds yet, so that it can still learn how long
    /// they take.
    fn early(&self) -> bool {
        let tried = self.tried();
        let timed = matches!(self.state.budget, Budget::Time(_));
        timed
            && tried > 0
            && self.state.phase != Phase::Narrowing
            && self.state.records.len() <= FIRST_PLAIN + least_rounds(tried) * (tried + 1)
    }

    /// The least time that the search needs, from the start. A condition that has not run yet
    /// counts as long as a plain run, as it can turn out to be no slower.
    fn needs(&self) -> Option<Duration> {
        let plain = median(&mut self.state.times(0))?;
        let round: Duration = (1..=self.tried())
            .map(|row| median(&mut self.state.times(row)).unwrap_or(plain))
            .sum::<Duration>()
            + plain;
        Some(plain * FIRST_PLAIN as u32 + round * least_rounds(self.tried()) as u32)
    }

    /// The slowest plain run, without the first when that took more than three times as long
    /// as the next slowest.
    fn slowest_plain(&self) -> Option<Duration> {
        let times = self.state.times(0);
        let (first, rest) = times.split_first()?;
        let next = rest.iter().max().copied();
        match next {
            Some(next) if *first > next * 3 => Some(next),
            Some(next) => Some(next.max(*first)),
            None => Some(*first),
        }
    }

    /// When a run is stopped for taking too long.
    fn limit_for(&self, row: usize) -> Duration {
        if let Some(limit) = self.params.limit {
            return limit;
        }
        match (self.slowest_plain(), self.state.budget) {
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
            unreadable: result.unreadable,
            output,
            file,
        });
        self.tick();
        if self.early() {
            self.state.needs = self.needs();
        }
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

    /// Narrows each finding, within as much time again as the search took, and at least 30 seconds.
    fn narrow_all(&mut self, findings: &[Finding]) -> Result<Vec<Narrowing>, StartError> {
        let began = self.state.elapsed;
        let until = began + began.max(LEAST_LOOK);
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
        let rate = self.rate(found);
        let mut narrowing = Narrowing {
            found,
            stronger: Vec::new(),
            tried: Vec::new(),
            mildest: found,
            best: found,
            alone: Vec::new(),
            enough: Vec::new(),
        };
        if rate < 0.5 {
            // Luck could have made it fail. A stronger value shows whether it does.
            for stronger in condition.stronger() {
                if self.interrupted || self.clock_now() >= until {
                    return Ok(narrowing);
                }
                let row = self.add_row(stronger);
                narrowing.stronger.push(row);
                for _ in 0..runs_for(rate) {
                    if self.interrupted || self.clock_now() >= until {
                        break;
                    }
                    if self.run_one(row)?.is_none() || self.strong_enough(row) {
                        break;
                    }
                }
                if self.fails_more_often(row, narrowing.best) {
                    narrowing.best = row;
                }
                if self.strong_enough(row) {
                    break;
                }
            }
        } else {
            for milder in condition.milder() {
                if self.interrupted || self.clock_now() >= until {
                    return Ok(narrowing);
                }
                let row = self.add_row(milder);
                narrowing.tried.push(row);
                if self.fails_enough(row, rate, until)? {
                    narrowing.mildest = row;
                    break;
                }
            }
        }
        let best_rate = self.rate(narrowing.best);
        let base = self.state.rows[narrowing.best].conditions[0].clone();
        for alone in base.alone() {
            if self.interrupted || self.clock_now() >= until {
                break;
            }
            let row = self.add_row(alone);
            narrowing.alone.push(row);
            if self.fails_enough(row, best_rate, until)? {
                narrowing.enough.push(row);
            }
        }
        Ok(narrowing)
    }

    /// Whether a row has had the least number of runs. A value that the time ran out on after a
    /// run or two says nothing about how often it fails.
    fn enough_runs(&self, row: usize) -> bool {
        let c = self.state.counts(row);
        c.passed + c.failed >= LEAST_RUNS
    }

    fn fails_more_often(&self, row: usize, than: usize) -> bool {
        self.enough_runs(row) && self.rate(row) > self.rate(than)
    }

    fn strong_enough(&self, row: usize) -> bool {
        self.enough_runs(row) && self.rate(row) >= STRONG_ENOUGH
    }

    /// The share of the runs of a row that failed.
    fn rate(&self, row: usize) -> f64 {
        let c = self.state.counts(row);
        c.failed as f64 / (c.passed + c.failed).max(1) as f64
    }

    /// Runs the row, as often as the rate it is compared with calls for, until it is clear
    /// whether it fails half as often: half of the failures that the rate would give, and 2
    /// at the least.
    fn fails_enough(&mut self, row: usize, rate: f64, until: Duration) -> Result<bool, StartError> {
        let runs = runs_for(rate);
        let need = ((rate / 2.0 * runs as f64).ceil() as usize).max(2);
        for _ in 0..runs {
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
            if c.failed + runs.saturating_sub(c.runs) < need {
                return Ok(false);
            }
        }
        Ok(self.state.counts(row).failed >= need)
    }
}

/// Whether the search looks for a finding after this round: after rounds 3, 4, 5, 7, 10, 14,
/// 20 and so on, each about 1.4 times the one before. Looking after every round would find
/// something by luck sooner or later.
pub fn is_look_round(round: usize) -> bool {
    let mut look = 3;
    while look < round {
        look = if look < 5 {
            look + 1
        } else {
            (look * 7).div_ceil(5)
        };
    }
    look == round
}

/// The rounds after which a condition that fails every time can be found, when no plain run
/// fails.
fn least_rounds(tried: usize) -> usize {
    let threshold = SIGNIFICANCE / tried as f64;
    (MIN_FAILURES..)
        .filter(|rounds| is_look_round(*rounds))
        .find(|rounds| {
            let plain = rounds + FIRST_PLAIN;
            fisher_greater(*rounds as u64, 0, 0, plain as u64) < threshold
        })
        .expect("more rounds make the chance smaller")
}

/// The middle one of the times, the mean of the two middle ones when there is an even number.
fn median(times: &mut [Duration]) -> Option<Duration> {
    times.sort();
    let n = times.len();
    match n {
        0 => None,
        _ if n % 2 == 1 => Some(times[n / 2]),
        _ => Some((times[n / 2 - 1] + times[n / 2]) / 2),
    }
}

/// The runs that a value gets, so that the rate it is compared with would give 5 failures.
fn runs_for(rate: f64) -> usize {
    if rate <= 0.0 {
        return MOST_RUNS;
    }
    ((5.0 / rate).ceil() as usize).clamp(LEAST_RUNS, MOST_RUNS)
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
        // The kinds are tried at the value that failed most often, which is the found one.
        assert_eq!(enough, ["net:connect=20ms"]);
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
        crate::report::render(
            o,
            &ctx,
            &crate::report::Style {
                color: false,
                width: crate::report::LINE_WIDTH,
            },
        )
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
        assert!(
            text.contains("No single one made it fail as often."),
            "{text}"
        );
        assert!(
            text.contains("Each kind of call alone, at 20 ms:"),
            "{text}"
        );
    }

    #[test]
    fn the_answer_says_when_offline_could_not_read_addresses() {
        let p = params(minutes(5), &["cpu", "zone"]);
        let (mut o, _) = go(&p, 1.0, |c, _| c.contains(&Condition::Cpu(20)));
        let text = answer_text(&o);
        assert!(!text.contains("could not read"), "{text}");
        o.state.records[0].unreadable = 2;
        o.state.records[1].unreadable = 1;
        let text = answer_text(&o);
        assert!(
            text.contains("offline could not read the address of 3 calls. Those went through."),
            "{text}"
        );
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
        assert!(!text.contains("No single one"), "{text}");
        assert!(
            text.contains("jostle --with net:connect=20ms prog"),
            "{text}"
        );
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
    fn a_program_that_fails_only_when_it_is_quick_is_told_so() {
        let p = params(Budget::Times(12), &["cpu", "busy", "threads", "zone"]);
        let slowed = |c: &[Condition]| c.iter().any(Condition::slows);
        let (o, _) = go(&p, 1.0, |c, r| !slowed(c) && r < 0.3);
        assert_eq!(o.verdict, Verdict::Flaky);
        let quick = o
            .state
            .fails_when_quick()
            .expect("36 slowed runs without a failure");
        assert_eq!((quick.slowed_failed, quick.slowed_runs), (0, 36));
        assert_eq!(quick.other_runs, 3 + 12 + 12);
        let text = answer_text(&o);
        assert!(
            text.contains(&format!(
                "It failed less often when it was slowed down: 0 of 36 runs, against {} of 27",
                quick.other_failed
            )),
            "{text}"
        );
        assert!(!text.contains("no condition made a difference"), "{text}");
        assert!(!text.contains("The cause is something"), "{text}");
    }

    #[test]
    fn a_program_that_fails_at_random_is_not_said_to_fail_when_it_is_quick() {
        let p = params(Budget::Times(12), &["cpu", "busy", "threads", "zone"]);
        let (o, _) = go(&p, 1.0, |_, r| r < 0.3);
        assert_eq!(o.state.fails_when_quick(), None);
        assert!(!answer_text(&o).contains("slowed down"));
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

    fn go_seeded<F: FnMut(&[Condition], f64) -> bool>(
        params: &Params,
        seed: u64,
        behavior: F,
    ) -> Outcome {
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let mut fake = Fake {
            clock: clock.clone(),
            rng: Rng::new(seed),
            seconds: 0.01,
            behavior,
            runs: 0,
            log: Vec::new(),
        };
        let fake_clock = FakeClock(clock);
        let mut rng = Rng::new(seed.wrapping_mul(7919).wrapping_add(13));
        let mut observer = NoObserver;
        let mut env = Env {
            runner: &mut fake,
            clock: &fake_clock,
            rng: &mut rng,
            observer: &mut observer,
        };
        search(params, &mut env).unwrap()
    }

    #[test]
    fn the_search_looks_after_rounds_that_are_about_1_4_times_apart() {
        let looks: Vec<usize> = (1..=60).filter(|r| is_look_round(*r)).collect();
        assert_eq!(looks, [3, 4, 5, 7, 10, 14, 20, 28, 40, 56]);
    }

    #[test]
    fn a_program_that_fails_at_random_is_rarely_given_a_cause() {
        let names = [
            "cpu", "cores", "busy", "disk", "net", "threads", "offline", "together", "zone",
        ];
        let mut p = params(Budget::Times(100), &names);
        p.narrow = false;
        let mut found = 0;
        for seed in 1..=200 {
            let o = go_seeded(&p, seed, |_, r| r < 0.25);
            if matches!(o.verdict, Verdict::Found(_)) {
                found += 1;
            }
        }
        // Looking after every round found a cause in 7 of these 200, looking as the spec says
        // in 1. The bound of 6% is the spec's; 2% is what tells the two ways apart.
        assert!(
            found * 100 < 2 * 200,
            "{found} of 200 searches found a cause"
        );
    }

    #[test]
    fn a_real_cause_is_still_found_with_looks_only_at_some_rounds() {
        let p = params(Budget::Times(100), &["cpu", "disk", "zone"]);
        for seed in 1..=20 {
            let o = go_seeded(&p, seed, |c, r| c.contains(&Condition::Cpu(20)) && r < 0.5);
            assert_eq!(found_names(&o), ["cpu=20"], "seed {seed}");
        }
    }

    #[test]
    fn the_chance_is_the_p_value_times_the_conditions_and_at_most_one() {
        use crate::report::corrected;
        assert!((corrected(0.001, 9) - 0.009).abs() < 1e-12);
        assert_eq!(corrected(0.5, 9), 1.0);
        assert_eq!(corrected(0.01, 0), 0.01);
    }

    #[test]
    fn a_rare_failure_is_tried_at_stronger_values_and_the_best_is_used() {
        // Fails now and then at 5 ms, mostly at 10 ms, and always from 20 ms.
        let mut p = params(minutes(30), &["threads", "zone"]);
        p.all = true;
        let (o, _) = go(&p, 0.5, |c, r| {
            c.iter().any(|c| match c {
                Condition::Threads(d) if d.call.is_none() => {
                    let ms = d.time.as_secs_f64() * 1000.0;
                    r < if ms < 6.0 {
                        0.3
                    } else if ms < 15.0 {
                        0.6
                    } else {
                        1.0
                    }
                }
                _ => false,
            })
        });
        let n = &o.narrowing[0];
        let stronger: Vec<String> = n.stronger.iter().map(|r| o.state.rows[*r].name()).collect();
        assert_eq!(stronger, ["threads=10ms", "threads=20ms"]);
        assert_eq!(o.state.rows[n.best].name(), "threads=20ms");
        assert!(
            n.tried.is_empty(),
            "milder values are for rates of half or more"
        );
        let alone_at: Vec<String> = n.alone.iter().map(|r| o.state.rows[*r].name()).collect();
        assert!(
            alone_at.iter().all(|a| a.ends_with("=20ms")),
            "{alone_at:?}"
        );
        let text = answer_text(&o);
        assert!(text.contains("Stronger values:"), "{text}");
        assert!(text.contains("<- fails most often"), "{text}");
        assert!(
            text.contains("Each kind of call alone, at 20 ms:"),
            "{text}"
        );
        assert!(!text.contains("Milder values"), "{text}");
    }

    #[test]
    fn a_failure_that_is_common_is_tried_at_milder_values_only() {
        let mut p = params(minutes(30), &["cpu=20", "zone"]);
        p.all = true;
        let (o, _) = go(&p, 1.0, |c, _| {
            c.iter().any(|c| matches!(c, Condition::Cpu(n) if *n <= 40))
        });
        let n = &o.narrowing[0];
        assert!(n.stronger.is_empty());
        assert!(!n.tried.is_empty());
    }

    #[test]
    fn each_value_gets_enough_runs_for_the_rate_between_8_and_30() {
        assert_eq!(runs_for(1.0), 8);
        assert_eq!(runs_for(0.5), 10);
        assert_eq!(runs_for(0.2), 25);
        assert_eq!(runs_for(0.05), 30);
        assert_eq!(runs_for(0.0), 30);
    }

    fn timed(row: usize, n: usize, secs: u64) -> Record {
        Record {
            row,
            n,
            mark: Mark::Pass,
            exit: Exit::Code(0),
            time: Duration::from_secs(secs),
            unreadable: 0,
            output: None,
            file: None,
        }
    }

    fn search_with_plain_times(times: &[u64], f: impl FnOnce(&mut Search)) {
        let p = params(minutes(30), &["cpu=10", "zone"]);
        let clock = Rc::new(Cell::new(Duration::ZERO));
        let mut fake = Fake {
            clock: clock.clone(),
            rng: Rng::new(1),
            seconds: 1.0,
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
        for (i, t) in times.iter().enumerate() {
            s.state.records.push(timed(0, i + 1, *t));
        }
        f(&mut s);
    }

    #[test]
    fn a_condition_that_always_fails_is_found_after_the_least_rounds() {
        assert_eq!(least_rounds(1), 4);
        assert_eq!(least_rounds(10), 5);
        let names = ["cpu", "cores", "busy", "disk", "net", "threads", "zone"];
        let mut p = params(minutes(60), &names);
        p.narrow = false;
        let (o, _) = go(&p, 1.0, |c, _| c.contains(&Condition::Cpu(20)));
        assert_eq!(o.rounds, least_rounds(names.len()));
    }

    #[test]
    fn a_search_that_is_too_short_to_find_anything_says_what_it_needs() {
        // Each run takes 60 s: 3 plain ones, and 4 rounds of 2 conditions and a plain run.
        let p = params(minutes(5), &["disk", "zone"]);
        let (o, _) = go(&p, 60.0, |_, _| false);
        let needs = Duration::from_secs(60 * (3 + 3 * least_rounds(2) as u64));
        assert_eq!(o.state.too_short(), Some((Duration::from_secs(60), needs)));
        let text = answer_text(&o);
        assert!(
            text.contains(
                "That was too short. A run takes 1m 00s, and finding a cause takes at least"
            ),
            "{text}"
        );
        // With enough time nothing is said.
        let p = params(minutes(60), &["disk", "zone"]);
        let (o, _) = go(&p, 60.0, |_, _| false);
        assert_eq!(o.state.too_short(), None);
        assert!(!answer_text(&o).contains("too short"));
        // Nor with a number of runs, or for `--with`.
        let p = params(Budget::Times(3), &["disk", "zone"]);
        let (o, _) = go(&p, 60.0, |_, _| false);
        assert_eq!(o.state.too_short(), None);
    }

    #[test]
    fn a_value_with_fewer_than_8_runs_is_not_the_one_that_fails_most_often() {
        let run = |row: usize, n: usize, failed: bool| Record {
            mark: if failed { Mark::Fail } else { Mark::Pass },
            ..timed(row, n, 1)
        };
        search_with_plain_times(&[1], |s| {
            for n in 1..=8 {
                s.state.records.push(run(0, n, n <= 3));
            }
            for n in 1..=7 {
                s.state.records.push(run(1, n, true));
            }
            assert!(!s.fails_more_often(1, 0));
            assert!(!s.strong_enough(1));
            s.state.records.push(run(1, 8, true));
            assert!(s.fails_more_often(1, 0));
            assert!(s.strong_enough(1));
        });
    }

    #[test]
    fn the_estimate_is_the_median_so_that_a_first_build_does_not_count() {
        search_with_plain_times(&[600, 4, 5, 6], |s| {
            assert_eq!(s.estimate(0), Duration::from_millis(5500));
        });
        search_with_plain_times(&[600, 4, 5], |s| {
            assert_eq!(s.estimate(0), Duration::from_secs(5));
        });
    }

    #[test]
    fn the_limit_leaves_out_a_first_run_that_took_over_three_times_the_next() {
        // 10 times the 20 s run, not the 600 s one.
        search_with_plain_times(&[600, 20, 12], |s| {
            assert_eq!(s.limit_for(0), Duration::from_secs(200));
        });
        // A first run that is only twice as long counts.
        search_with_plain_times(&[40, 20, 12], |s| {
            assert_eq!(s.limit_for(0), Duration::from_secs(400));
        });
        // With one run, that one.
        search_with_plain_times(&[600], |s| {
            assert_eq!(s.limit_for(0), Duration::from_secs(6000));
        });
    }

    #[test]
    fn tail_bytes_cuts_at_a_character() {
        assert_eq!(tail_bytes("abcdef", 3), "def");
        assert_eq!(tail_bytes("ab", 3), "ab");
        assert_eq!(tail_bytes("a\u{e9}b", 2), "b");
    }
}
