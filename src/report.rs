//! The answer, in words, with the counts behind it.

use std::fmt::Write;
use std::path::PathBuf;

use crate::condition::{Condition, clock_time, words_time};
use crate::failure::{self, Group};
use crate::run::Exit;
use crate::search::{Counts, Finding, Mark, Narrowing, Outcome, Quick, Verdict};

/// How many lines of the most frequent failure are shown.
const SHOWN_LINES: usize = 20;
/// Output lines are cut to this many characters where the answer does not go to a terminal.
pub const LINE_WIDTH: usize = 110;
/// The width for texts of any length.
const TEXT_WIDTH: usize = 80;

pub struct Style {
    pub color: bool,
    /// The columns that the answer has.
    pub width: usize,
}

impl Style {
    fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn bold(&self, text: &str) -> String {
        self.paint("1", text)
    }

    fn dim(&self, text: &str) -> String {
        self.paint("2", text)
    }

    fn red(&self, text: &str) -> String {
        self.paint("1;31", text)
    }
}

/// What the answer needs besides the outcome.
pub struct Context<'a> {
    pub command: &'a [String],
    pub left_out: &'a [(Condition, String, String)],
    pub match_text: Option<&'a str>,
    /// The directory of the outputs of the runs, when they were kept.
    pub saved_in: Option<&'a PathBuf>,
    /// The search budget as it was given (`--for 5m` or `--times 8`), for what to try next.
    pub for_text: String,
}

pub fn shell_quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if plain {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// The command as it follows the options of jostle: after `-- ` only when it starts with a
/// dash.
pub fn after_options(command: &[String]) -> String {
    let dash = command.first().is_some_and(|c| c.starts_with('-'));
    format!("{}{}", if dash { "-- " } else { "" }, command_line(command))
}

pub fn command_line(command: &[String]) -> String {
    command
        .iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The chance that one of the conditions that were tried would look like this by luck: the
/// p value times how many there were, at most 1.
pub fn corrected(p: f64, tried: usize) -> f64 {
    (p * tried.max(1) as f64).min(1.0)
}

/// `about 1 in 1300`, for a p value.
pub fn chance(p: f64) -> String {
    if p >= 0.1 {
        return format!("p = {p:.2}");
    }
    let n = 1.0 / p.max(1e-12);
    let digits = n.log10().floor() as i32;
    let unit = 10f64.powi((digits - 1).max(0));
    let rounded = (n / unit).round() * unit;
    format!("about 1 in {}", group_digits(rounded as u64))
}

fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn counts_text(c: &Counts) -> String {
    let mut text = format!("{} of {} failed", c.failed, plural(c.runs, "run", "runs"));
    if c.slow > 0 {
        let _ = write!(text, ", {} too slow", c.slow);
    }
    if c.other > 0 {
        let _ = write!(text, ", {} other", c.other);
    }
    text
}

/// The answer as text for a terminal or a file.
pub fn render(outcome: &Outcome, ctx: &Context, style: &Style) -> String {
    let mut out = String::new();
    let state = &outcome.state;
    if outcome.interrupted {
        out.push_str("Stopped early. What was found so far:\n\n");
    }
    match &outcome.verdict {
        Verdict::Found(findings) => {
            for (i, f) in findings.iter().enumerate() {
                found(&mut out, outcome, ctx, style, f, i == 0);
            }
        }
        Verdict::Flaky => flaky(&mut out, outcome, ctx, style),
        Verdict::Never => never(&mut out, outcome, ctx, style),
        Verdict::Always => always(&mut out, outcome, style),
        Verdict::NothingToTry => {
            out.push_str(&style.bold("Nothing was tried: none of the conditions works here."));
            out.push('\n');
            out.push_str("Run `jostle --list` to see why, and what would make each work.\n");
        }
        Verdict::Ran => ran(&mut out, outcome, ctx, style),
    }
    while out.ends_with("\n\n") {
        out.pop();
    }
    if state.records.iter().any(|r| r.mark == Mark::Slow) {
        out.push_str(
            "\nSome runs were stopped for taking too long. They count as neither passed nor\nfailed. `--limit TIME` sets how long a run may take.\n",
        );
    }
    let unreadable: usize = state.records.iter().map(|r| r.unreadable).sum();
    if unreadable > 0 {
        let _ = writeln!(
            out,
            "\noffline could not read the address of {}. Those went through.",
            plural(unreadable, "call", "calls")
        );
    }
    if let Some(dir) = ctx.saved_in {
        let _ = writeln!(out, "\nAll outputs: {}", dir.display());
    }
    left_out(&mut out, ctx);
    out
}

fn found(
    out: &mut String,
    outcome: &Outcome,
    ctx: &Context,
    style: &Style,
    f: &Finding,
    first: bool,
) {
    let state = &outcome.state;
    let row = &state.rows[f.row];
    let _ = writeln!(out, "{}", style.bold(&row.conditions[0].sentence()));
    out.push('\n');
    let plain = state.counts(0);
    let c = state.counts(f.row);
    let label_width = row.describe().len().max("as it is".len());
    let _ = writeln!(
        out,
        "  {:<label_width$}  {}",
        "as it is",
        counts_text(&plain)
    );
    let _ = writeln!(
        out,
        "  {:<label_width$}  {}  ({} by luck)",
        row.describe(),
        style.red(&counts_text(&c)),
        chance(corrected(f.p, outcome.tried))
    );
    if let Some(n) = outcome.narrowing.iter().find(|n| n.found == f.row) {
        narrowing(out, outcome, n, style);
    }
    if first {
        failure_detail(out, outcome, ctx, style);
    }
    let target = reproduce_row(outcome, f.row);
    out.push('\n');
    out.push_str("To run it under this condition again:\n");
    let _ = writeln!(
        out,
        "  jostle {}{} {}",
        state.rows[target].with_args(),
        match_arg(ctx),
        after_options(ctx.command)
    );
    out.push('\n');
}

fn match_arg(ctx: &Context) -> String {
    ctx.match_text
        .map_or(String::new(), |t| format!(" --match {}", shell_quote(t)))
}

/// The row to give to `--with`: the one kind of call that is enough when there is exactly
/// one, else the value that failed most often.
pub fn reproduce_row(outcome: &Outcome, found: usize) -> usize {
    match outcome.narrowing.iter().find(|n| n.found == found) {
        Some(n) if n.enough.len() == 1 => n.enough[0],
        Some(n) => n.best,
        None => found,
    }
}

fn narrowing(out: &mut String, outcome: &Outcome, n: &Narrowing, style: &Style) {
    let state = &outcome.state;
    if !n.stronger.is_empty() {
        out.push_str("\nStronger values:\n");
        let width = n
            .stronger
            .iter()
            .map(|r| state.rows[*r].describe().len())
            .max()
            .unwrap_or(0);
        for r in &n.stronger {
            let c = state.counts(*r);
            let note = if *r == n.best {
                "  <- fails most often"
            } else {
                ""
            };
            let text = counts_text(&c);
            let text = if c.failed > 0 { style.red(&text) } else { text };
            let _ = writeln!(out, "  {:<width$}  {text}{note}", state.rows[*r].describe());
        }
        if n.best == n.found {
            out.push_str("  None of them failed as often, so the value above is the one to use.\n");
        }
    }
    if !n.tried.is_empty() {
        out.push_str("\nMilder values, from the mildest:\n");
        let width = n
            .tried
            .iter()
            .map(|r| state.rows[*r].describe().len())
            .max()
            .unwrap_or(0);
        for r in &n.tried {
            let c = state.counts(*r);
            let note = if *r == n.mildest {
                "  <- the mildest that still fails"
            } else {
                ""
            };
            let text = counts_text(&c);
            let text = if c.failed > 0 { style.red(&text) } else { text };
            let _ = writeln!(out, "  {:<width$}  {text}{note}", state.rows[*r].describe());
        }
        if n.mildest == n.found {
            out.push_str("  None of them failed as often, so the value above is the one to use.\n");
        }
    }
    if !n.alone.is_empty() {
        let at = state.rows[n.best].conditions[0]
            .delay()
            .map(|d| format!(", at {}", words_time(d.time)))
            .unwrap_or_default();
        let _ = writeln!(out, "\nEach kind of call alone{at}:");
        let width = n
            .alone
            .iter()
            .map(|r| state.rows[*r].describe().len())
            .max()
            .unwrap_or(0);
        for r in &n.alone {
            let c = state.counts(*r);
            let note = if n.enough.contains(r) {
                "  <- enough by itself"
            } else {
                ""
            };
            let text = counts_text(&c);
            let text = if c.failed > 0 { style.red(&text) } else { text };
            let _ = writeln!(out, "  {:<width$}  {text}{note}", state.rows[*r].describe());
        }
        if n.enough.is_empty() {
            out.push_str("  No single one made it fail as often.\n");
        }
    }
}

/// The failures, grouped, with the most frequent in full.
fn failure_detail(out: &mut String, outcome: &Outcome, ctx: &Context, style: &Style) {
    let failures: Vec<(&Exit, &str, Option<&PathBuf>)> = outcome
        .state
        .records
        .iter()
        .filter(|r| r.mark == Mark::Fail)
        .map(|r| (&r.exit, r.output.as_deref().unwrap_or(""), r.file.as_ref()))
        .collect();
    if failures.is_empty() {
        return;
    }
    let pairs: Vec<(&Exit, &str)> = failures.iter().map(|(e, o, _)| (*e, *o)).collect();
    let groups = failure::group(&pairs);
    let top = &groups[0];
    let (exit, output, file) = failures[top.first];
    out.push('\n');
    let _ = writeln!(
        out,
        "What it says when it fails ({} of {}, it {}):",
        top.count,
        plural(failures.len(), "failure", "failures"),
        exit.describe()
    );
    for line in failure::tail(output, SHOWN_LINES) {
        let _ = writeln!(out, "  {}", style.dim(&cut_line(&line, style.width - 2)));
    }
    if let Some(file) = file {
        let _ = writeln!(out, "One of them in full: {}", file.display());
    }
    other_groups(out, &groups[1..], &failures, style);
    other_failures(out, outcome, ctx);
}

fn other_groups(
    out: &mut String,
    groups: &[Group],
    failures: &[(&Exit, &str, Option<&PathBuf>)],
    style: &Style,
) {
    if groups.is_empty() {
        return;
    }
    out.push_str("\nOther failures:\n");
    for g in groups {
        let (exit, output, file) = failures[g.first];
        let lines = failure::tail(output, 5);
        let first = lines.first().map_or("(no output)", |l| l.trim());
        let (count, exit) = (g.count, exit.short());
        let around = format!("  {count}x    ({exit})").len();
        let first = cut_line(first, style.width - around);
        let _ = writeln!(out, "  {count}x  {first}  ({exit})");
        if let Some(file) = file {
            let _ = writeln!(out, "      {}", file.display());
        }
    }
}

fn other_failures(out: &mut String, outcome: &Outcome, ctx: &Context) {
    let other = outcome
        .state
        .records
        .iter()
        .filter(|r| r.mark == Mark::Other)
        .count();
    if let (Some(text), true) = (ctx.match_text, other > 0) {
        let _ = writeln!(
            out,
            "\n{} failed without '{text}' in the output. They are not counted above.",
            plural(other, "other run", "other runs")
        );
    }
}

fn cut_line(line: &str, room: usize) -> String {
    if line.chars().count() <= room {
        line.to_string()
    } else {
        let kept: String = line.chars().take(room - 3).collect();
        format!("{kept}...")
    }
}

/// All rows with their counts.
fn table(out: &mut String, outcome: &Outcome, style: &Style) {
    let state = &outcome.state;
    let rows: Vec<usize> = (0..state.rows.len())
        .filter(|r| state.counts(*r).runs > 0)
        .collect();
    let width = rows
        .iter()
        .map(|r| state.rows[*r].describe().len())
        .max()
        .unwrap_or(0);
    for r in rows {
        let c = state.counts(r);
        let text = counts_text(&c);
        let text = if c.failed > 0 { style.red(&text) } else { text };
        let _ = writeln!(out, "  {:<width$}  {text}", state.rows[r].describe());
    }
}

fn flaky(out: &mut String, outcome: &Outcome, ctx: &Context, style: &Style) {
    let state = &outcome.state;
    let (failed, runs) = totals(outcome);
    let quick = state.fails_when_quick();
    let _ = writeln!(
        out,
        "{}",
        style.bold(if quick.is_some() {
            "It fails now and then, and less often when it is slowed down."
        } else {
            "It fails now and then, and no condition made a difference."
        })
    );
    out.push('\n');
    let _ = writeln!(
        out,
        "{} of {} failed ({}%), over {}.",
        failed,
        plural(runs, "run", "runs"),
        failed * 100 / runs.max(1),
        clock_time(state.elapsed)
    );
    out.push('\n');
    table(out, outcome, style);
    out.push('\n');
    if let Some(q) = quick {
        fails_when_quick(out, &q);
    } else if !too_short(out, outcome) {
        out.push_str(
            "The cause is something that these conditions do not change, or that needs more runs\nto show.\n",
        );
    }
    let command = after_options(ctx.command);
    let _ = writeln!(
        out,
        "To search longer:\n  jostle --for {} {command}",
        ctx.for_text
    );
    let _ = writeln!(
        out,
        "To stop at the first failure and see all of it:\n  jostle --until-fail {command}"
    );
    failure_detail(out, outcome, ctx, style);
}

fn fails_when_quick(out: &mut String, q: &Quick) {
    let text = format!(
        "It failed less often when it was slowed down: {} of {}, against {} of {} otherwise \
         ({} by luck). Something in it may go on before another part is ready. A slower run \
         gives that part more time.",
        q.slowed_failed,
        plural(q.slowed_runs, "run", "runs"),
        q.other_failed,
        q.other_runs,
        chance(q.p),
    );
    for line in wrap(&text, TEXT_WIDTH) {
        let _ = writeln!(out, "{line}");
    }
    out.push('\n');
}

/// Says that the search had too little time to find anything, when it did.
fn too_short(out: &mut String, outcome: &Outcome) -> bool {
    let Some((run, needs)) = outcome.state.too_short() else {
        return false;
    };
    let _ = writeln!(
        out,
        "That was too short. A run takes {}, and finding a cause takes at least {}.",
        clock_time(run),
        clock_time(needs)
    );
    out.push('\n');
    true
}

fn never(out: &mut String, outcome: &Outcome, ctx: &Context, style: &Style) {
    let state = &outcome.state;
    let (_, runs) = totals(outcome);
    let _ = writeln!(out, "{}", style.bold("It never failed."));
    out.push('\n');
    let _ = writeln!(
        out,
        "{} in {}:",
        plural(runs, "run", "runs"),
        clock_time(state.elapsed)
    );
    out.push('\n');
    table(out, outcome, style);
    out.push('\n');
    too_short(out, outcome);
    let _ = writeln!(
        out,
        "To search longer:\n  jostle --for {} {}",
        ctx.for_text,
        after_options(ctx.command)
    );
    out.push_str("It helps to run only the test that flakes, as more runs fit into the time.\n");
    if !ctx.left_out.is_empty() {
        out.push_str("Some conditions were left out. See below for how to make them work.\n");
    }
}

fn always(out: &mut String, outcome: &Outcome, style: &Style) {
    let _ = writeln!(
        out,
        "{}",
        style.bold("It fails every time, so it is broken and not flaky.")
    );
    out.push('\n');
    let plain = outcome.state.counts(0);
    let _ = writeln!(
        out,
        "All {} of the plain runs failed. Fix that first, then run jostle again.",
        plain.runs
    );
    let first = outcome
        .state
        .records
        .iter()
        .find(|r| matches!(r.mark, Mark::Fail | Mark::Other));
    if let Some(first) = first {
        let _ = writeln!(out, "\nWhat it says ({}):", first.exit.describe());
        for line in failure::tail(first.output.as_deref().unwrap_or(""), SHOWN_LINES) {
            let _ = writeln!(out, "  {}", style.dim(&cut_line(&line, style.width - 2)));
        }
        if let Some(file) = &first.file {
            let _ = writeln!(out, "The whole output: {}", file.display());
        }
    }
}

fn ran(out: &mut String, outcome: &Outcome, ctx: &Context, style: &Style) {
    let state = &outcome.state;
    let row = &state.rows[0];
    let c = state.counts(0);
    let _ = writeln!(
        out,
        "{}",
        style.bold(&format!(
            "{} under {}: {}.",
            plural(c.runs, "run", "runs"),
            row.describe(),
            if c.failed + c.other == 0 {
                "none failed".to_string()
            } else {
                format!("{} failed", c.failed + c.other)
            }
        ))
    );
    if c.slow > 0 {
        let _ = writeln!(out, "{} were stopped for taking too long.", c.slow);
    }
    failure_detail(out, outcome, ctx, style);
    if c.failed + c.other == 0 && c.runs > 0 {
        out.push_str("\nTo look for a cause, run `jostle COMMAND` without --with.\n");
    }
}

fn totals(outcome: &Outcome) -> (usize, usize) {
    let failed = outcome
        .state
        .records
        .iter()
        .filter(|r| matches!(r.mark, Mark::Fail | Mark::Other))
        .count();
    (failed, outcome.state.records.len())
}

fn left_out(out: &mut String, ctx: &Context) {
    if ctx.left_out.is_empty() {
        return;
    }
    out.push_str("\nLeft out, because they do not work here:\n");
    for (condition, why, fix) in ctx.left_out {
        let text = format!("{}: {why}. To fix: {fix}.", condition.kind().name());
        for (i, line) in wrap(&text, TEXT_WIDTH - 4).iter().enumerate() {
            let _ = writeln!(out, "{}{line}", if i == 0 { "  " } else { "    " });
        }
    }
}

/// Breaks a text at spaces into lines of at most `width` columns. A longer word keeps a line
/// of its own.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.chars().count() + 1 + word.chars().count() <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_string()),
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_texts_break_at_spaces() {
        assert_eq!(wrap("one two three four", 9), ["one two", "three", "four"]);
        assert_eq!(wrap("a verylongword b", 5), ["a", "verylongword", "b"]);
        assert_eq!(wrap("fits as it is", 80), ["fits as it is"]);
        assert!(wrap("", 10).is_empty());
    }

    #[test]
    fn a_p_value_reads_as_a_chance() {
        assert_eq!(chance(1.0 / 1287.0), "about 1 in 1,300");
        assert_eq!(chance(1.0 / 70.0), "about 1 in 70");
        assert_eq!(chance(0.00001), "about 1 in 100,000");
        assert_eq!(chance(0.5), "p = 0.50");
    }

    #[test]
    fn dashes_come_before_a_command_only_when_it_starts_with_one() {
        let c = |s: &[&str]| s.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert_eq!(
            after_options(&c(&["cargo", "test", "--all"])),
            "cargo test --all"
        );
        assert_eq!(after_options(&c(&["-x", "a"])), "-- -x a");
    }

    #[test]
    fn arguments_are_quoted_for_a_shell() {
        assert_eq!(shell_quote("cargo"), "cargo");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("--flag=x/y"), "--flag=x/y");
        let command: Vec<String> = ["sh", "-c", "echo hi"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(command_line(&command), "sh -c 'echo hi'");
    }

    #[test]
    fn digits_are_grouped() {
        assert_eq!(group_digits(1), "1");
        assert_eq!(group_digits(1234), "1,234");
        assert_eq!(group_digits(1_000_000), "1,000,000");
    }
}
