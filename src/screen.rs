//! The block that shows the search on a terminal, drawn again in place.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::condition::{Condition, clock_time, round_time};
use crate::search::{Budget, Mark, Phase, Row, State};

/// The narrowest width that the block is made for.
pub const MIN_WIDTH: usize = 60;
/// The least room for the marks of a row, which a long label does not take.
const LEAST_MARKS: usize = 10;
/// The room kept for `12 of 12 failed`, so that the marks do not move when the counts grow.
const SUFFIX_ROOM: usize = 15;
const SPINNER: [char; 4] = ['|', '/', '-', '\\'];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Search,
    /// `--with`: the same command under given conditions.
    With,
}

#[derive(Clone, Debug)]
pub struct ViewRow {
    pub label: String,
    pub marks: Vec<Mark>,
    pub failed: usize,
}

/// What the block shows, apart from the time.
#[derive(Clone, Debug)]
pub struct View {
    pub command: String,
    pub mode: Mode,
    pub rows: Vec<ViewRow>,
    pub running: Option<usize>,
    pub phase: Phase,
    pub budget: Budget,
    pub rounds: usize,
    /// How long the runs before this moment took, for when the block is drawn once.
    pub elapsed: Duration,
    /// The width of the longest label that a row can get later, so that the columns stay
    /// where they are when a row is added.
    pub reserve: usize,
    /// How long a run takes and what the search needs at the least, when that is more than
    /// it has.
    pub too_short: Option<(Duration, Duration)>,
    /// The search is over, and the answer follows below.
    pub finished: bool,
}

/// The longest label of the rows that the closer look can add for the conditions of a state.
fn longest_later_label(state: &State) -> usize {
    let label = |c: &Condition| {
        Row {
            conditions: vec![c.clone()],
        }
        .describe()
        .chars()
        .count()
    };
    let mut longest = 0;
    for row in state.rows.iter().filter(|r| r.conditions.len() == 1) {
        let found = &row.conditions[0];
        let mut values = found.stronger();
        values.extend(found.milder());
        values.push(found.clone());
        for value in values {
            longest = longest.max(label(&value));
            for alone in value.alone() {
                longest = longest.max(label(&alone));
            }
        }
    }
    longest
}

impl View {
    pub fn from_state(
        state: &State,
        command: &str,
        mode: Mode,
        running: Option<usize>,
        rounds: usize,
    ) -> View {
        View {
            command: command.to_string(),
            mode,
            rows: (0..state.rows.len())
                .map(|r| ViewRow {
                    label: state.rows[r].describe(),
                    marks: state.marks(r),
                    failed: state.counts(r).failed,
                })
                .collect(),
            running,
            phase: state.phase,
            budget: state.budget,
            rounds,
            elapsed: state.elapsed,
            reserve: longest_later_label(state),
            too_short: state.too_short(),
            finished: false,
        }
    }
}

/// A line to print, and how many columns it takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    pub width: usize,
}

fn mark_char(mark: Mark) -> char {
    match mark {
        Mark::Pass => '.',
        Mark::Fail => 'F',
        Mark::Slow => 's',
        Mark::Other => 'f',
    }
}

fn paint(color: bool, code: &str, text: &str) -> String {
    if color && !text.is_empty() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn cut(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let kept: String = text.chars().take(width.saturating_sub(3)).collect();
    format!("{kept}...")
}

/// The marks of one row in `room` columns. Those that do not fit are summed up at the front.
fn fit_marks(marks: &[Mark], running: bool, frame: usize, room: usize, color: bool) -> String {
    let mut cells: Vec<(char, &str)> = marks
        .iter()
        .map(|m| {
            let code = match m {
                Mark::Pass => "2",
                Mark::Fail => "1;31",
                Mark::Slow => "33",
                Mark::Other => "31",
            };
            (mark_char(*m), code)
        })
        .collect();
    if running {
        cells.push((SPINNER[frame % SPINNER.len()], "36"));
    }
    let mut dropped = 0;
    while cells.len() - dropped + prefix_width(dropped) > room && dropped < cells.len() {
        dropped += 1;
    }
    let mut out = String::new();
    if dropped > 0 {
        out.push_str(&format!("+{dropped} "));
    }
    for (c, code) in &cells[dropped..] {
        out.push_str(&paint(color, code, &c.to_string()));
    }
    out
}

fn prefix_width(dropped: usize) -> usize {
    if dropped == 0 {
        0
    } else {
        format!("+{dropped} ").len()
    }
}

fn suffix(row: &ViewRow) -> String {
    let runs = row.marks.len();
    if runs == 0 {
        "not run yet".to_string()
    } else {
        format!("{} of {runs} failed", row.failed)
    }
}

/// The block, as lines of at most `width - 1` columns, for a terminal `height` rows high.
pub fn draw(
    view: &View,
    elapsed: Duration,
    width: usize,
    height: usize,
    frame: usize,
    color: bool,
) -> Vec<Line> {
    let width = width.max(MIN_WIDTH);
    let line = |text: String, shown: usize| Line { text, width: shown };
    let mut lines = Vec::new();

    let title = cut(&format!("jostle: {}", view.command), width - 1);
    lines.push(line(paint(color, "1", &title), title.chars().count()));
    lines.push(line(String::new(), 0));

    let shown = rows_to_show(view, height);
    let longest = shown
        .iter()
        .flatten()
        .map(|r| view.rows[*r].label.chars().count())
        .max()
        .unwrap_or(0)
        .max(view.reserve);
    let suffix_width = shown
        .iter()
        .flatten()
        .map(|r| suffix(&view.rows[*r]).len())
        .max()
        .unwrap_or(0)
        .max(SUFFIX_ROOM);
    let label_room = width - 2 - 1 - 1 - suffix_width - LEAST_MARKS;
    let label_width = longest.min(label_room);
    let marks_width = width - 1 - 2 - label_width - 1 - 1 - suffix_width;
    let mut hidden = 0;
    for entry in &shown {
        let Some(r) = entry else {
            hidden += 1;
            continue;
        };
        let row = &view.rows[*r];
        let label = cut(&row.label, label_width);
        let marks_text = fit_marks(
            &row.marks,
            view.running == Some(*r),
            frame,
            marks_width,
            color,
        );
        let marks_shown = fit_marks(
            &row.marks,
            view.running == Some(*r),
            frame,
            marks_width,
            false,
        );
        let pad_marks = marks_width.saturating_sub(marks_shown.chars().count());
        let suffix = suffix(row);
        let suffix_text = if row.failed > 0 {
            paint(color, "1;31", &suffix)
        } else {
            paint(color, "2", &suffix)
        };
        let text = format!(
            "  {label:<label_width$} {marks_text}{} {suffix_text}",
            " ".repeat(pad_marks)
        );
        let shown_width = 2 + label_width + 1 + marks_width + 1 + suffix.chars().count();
        lines.push(line(text, shown_width));
    }
    if hidden > 0 {
        let text = format!("  and {hidden} more, none of them failed");
        lines.push(line(text.clone(), text.len()));
    }

    lines.push(line(String::new(), 0));
    let any_other = view.rows.iter().any(|r| r.marks.contains(&Mark::Other));
    let mut legend = ". passed  F failed".to_string();
    if any_other {
        legend.push_str("  f failed without the text");
    }
    legend.push_str("  s too slow");
    if !view.finished {
        legend.push_str("  | running");
    }
    let legend = cut(&legend, width - 1);
    lines.push(line(paint(color, "2", &legend), legend.len()));
    for text in footer(view, elapsed) {
        let text = cut(&text, width - 1);
        lines.push(line(text.clone(), text.chars().count()));
    }
    lines
}

/// The rows that fit: the plain one, the one that runs, those with failures, then the rest.
/// A `None` stands for a row that is left out.
fn rows_to_show(view: &View, height: usize) -> Vec<Option<usize>> {
    let fixed = if view.too_short.is_some() { 9 } else { 7 };
    let room = height.saturating_sub(fixed).max(4);
    let total = view.rows.len();
    if total <= room {
        return (0..total).map(Some).collect();
    }
    let mut keep = vec![false; total];
    let mut left = room - 1;
    let wanted = std::iter::once(0)
        .chain(view.running)
        .chain((0..total).filter(|r| view.rows[*r].failed > 0))
        .chain(0..total);
    for r in wanted {
        if left > 0 && !keep[r] {
            keep[r] = true;
            left -= 1;
        }
    }
    let mut out: Vec<Option<usize>> = Vec::new();
    for (r, kept) in keep.iter().enumerate() {
        out.push(kept.then_some(r));
    }
    // Rows that are left out are summed up in one line at the end.
    out.sort_by_key(|e| e.is_none());
    out
}

fn footer(view: &View, real_elapsed: Duration) -> Vec<String> {
    let elapsed = clock_time(real_elapsed);
    if view.finished {
        return vec![format!("Finished after {elapsed}.")];
    }
    let phase = match (view.mode, view.phase) {
        (Mode::With, _) => "Running it again and again under the conditions above.".to_string(),
        (_, Phase::Plain) => "First it runs as it is, to see that it can pass.".to_string(),
        (_, Phase::Rounds) => "Each round: every condition once, then as it is.".to_string(),
        (_, Phase::Narrowing) => {
            "Found one. Trying other values of it to see how sure it is.".to_string()
        }
    };
    let time = match (view.mode, view.budget, view.phase) {
        (_, _, Phase::Narrowing) => format!("{elapsed} so far."),
        (Mode::With, Budget::Times(n), _) => {
            let done = view.rows.first().map_or(0, |r| r.marks.len());
            format!("{elapsed} so far, run {} of {n}.", (done + 1).min(n))
        }
        (_, Budget::Time(total), _) => {
            let left = total.saturating_sub(real_elapsed);
            if left < Duration::from_secs(1) {
                format!("{elapsed} so far.")
            } else {
                format!("{elapsed} so far, at most {} more.", clock_time(left))
            }
        }
        (_, Budget::Times(n), _) => {
            format!(
                "{elapsed} so far, round {} of {n}.",
                (view.rounds + 1).min(n)
            )
        }
    };
    let mut lines = vec![phase, time];
    if let Some((run, needs)) = view.too_short
        && view.phase != Phase::Narrowing
    {
        lines.extend(too_short_lines(run, needs));
    }
    lines
}

/// Two lines that say that the search has too little time, and what to do.
pub fn too_short_lines(run: Duration, needs: Duration) -> [String; 2] {
    [
        format!(
            "A run takes {}. Finding a cause takes at least {}.",
            clock_time(run),
            clock_time(needs)
        ),
        format!(
            "Give it more time (--for {}) or fewer conditions (--try).",
            round_time(needs * 2)
        ),
    ]
}

/// The size of the terminal on standard error, in columns and rows.
pub fn terminal_size() -> Option<(usize, usize)> {
    // SAFETY: the ioctl fills a winsize that lives on the stack.
    unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut size) == 0 && size.ws_col > 0 {
            return Some((size.ws_col as usize, size.ws_row as usize));
        }
    }
    None
}

/// Draws lines in place and puts the cursor back when it ends.
pub struct Terminal {
    previous: Vec<usize>,
}

impl Terminal {
    pub fn new() -> Terminal {
        Terminal {
            previous: Vec::new(),
        }
    }

    /// The escape codes that replace what was drawn last with `lines`. After a change of
    /// width, the lines that were drawn take as many rows as they now wrap to.
    pub fn frame(&mut self, lines: &[Line], width: usize) -> String {
        let mut out = String::new();
        if self.previous.is_empty() {
            out.push_str("\x1b[?25l");
        } else {
            let rows: usize = self
                .previous
                .iter()
                .map(|w| w.div_ceil(width.max(1)).max(1))
                .sum();
            out.push_str(&format!("\x1b[{rows}A\r"));
        }
        for l in lines {
            out.push_str("\x1b[2K");
            out.push_str(&l.text);
            out.push('\n');
        }
        out.push_str("\x1b[J");
        self.previous = lines.iter().map(|l| l.width).collect();
        out
    }

    pub fn show_cursor() -> &'static str {
        "\x1b[?25h"
    }
}

impl Default for Terminal {
    fn default() -> Self {
        Terminal::new()
    }
}

struct Inner {
    view: View,
    terminal: Terminal,
    frame: usize,
}

struct Shared {
    inner: Mutex<Inner>,
    stop: AtomicBool,
    began: Instant,
    color: bool,
}

impl Drop for Shared {
    /// The cursor is hidden while the block is drawn.
    fn drop(&mut self) {
        let mut err = std::io::stderr();
        let _ = err.write_all(Terminal::show_cursor().as_bytes());
        let _ = err.flush();
    }
}

impl Shared {
    fn redraw(&self) {
        let mut inner = self.inner.lock().unwrap();
        let (width, height) = terminal_size().unwrap_or((80, 24));
        let elapsed = self.began.elapsed();
        let lines = draw(&inner.view, elapsed, width, height, inner.frame, self.color);
        inner.frame += 1;
        let text = inner.terminal.frame(&lines, width.max(MIN_WIDTH));
        let mut err = std::io::stderr();
        let _ = err.write_all(text.as_bytes());
        let _ = err.flush();
    }
}

/// The block on a terminal: redrawn when something changes and every quarter second.
pub struct Block {
    shared: Arc<Shared>,
    ticker: Option<JoinHandle<()>>,
}

impl Block {
    pub fn start(view: View, color: bool, began: Instant) -> Block {
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                view,
                terminal: Terminal::new(),
                frame: 0,
            }),
            stop: AtomicBool::new(false),
            began,
            color,
        });
        shared.redraw();
        let for_ticker = shared.clone();
        let ticker = std::thread::spawn(move || {
            while !for_ticker.stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(250));
                if for_ticker.stop.load(Ordering::SeqCst) {
                    break;
                }
                for_ticker.redraw();
            }
        });
        Block {
            shared,
            ticker: Some(ticker),
        }
    }

    pub fn update(&self, view: View) {
        self.shared.inner.lock().unwrap().view = view;
        self.shared.redraw();
    }

    /// Draws it a last time, without a run under way, and gives the terminal back.
    pub fn finish(mut self, mut view: View) {
        self.stop();
        view.running = None;
        view.finished = true;
        self.shared.inner.lock().unwrap().view = view;
        self.shared.redraw();
    }

    fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(ticker) = self.ticker.take() {
            let _ = ticker.join();
        }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Makes a panic give the cursor back before it prints its message.
pub fn restore_cursor_on_panic() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let mut err = std::io::stderr();
        let _ = err.write_all(Terminal::show_cursor().as_bytes());
        let _ = err.flush();
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::Phase;

    fn row(label: &str, marks: &str, failed: usize) -> ViewRow {
        ViewRow {
            label: label.to_string(),
            marks: marks
                .chars()
                .map(|c| match c {
                    'F' => Mark::Fail,
                    's' => Mark::Slow,
                    'f' => Mark::Other,
                    _ => Mark::Pass,
                })
                .collect(),
            failed,
        }
    }

    fn view() -> View {
        View {
            command: "cargo test new_moon".to_string(),
            mode: Mode::Search,
            rows: vec![
                row("as it is", "......", 0),
                row("20% of one CPU", "..FF.F", 3),
                row("only 1 CPU", "..", 0),
                row("4 busy programs on its CPU", "", 0),
            ],
            running: Some(2),
            phase: Phase::Rounds,
            budget: Budget::Time(Duration::from_secs(300)),
            rounds: 2,
            elapsed: Duration::from_secs(72),
            reserve: 0,
            too_short: None,
            finished: false,
        }
    }

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.text.clone()).collect()
    }

    #[test]
    fn a_row_has_a_label_marks_and_the_counts() {
        let lines = draw(&view(), Duration::from_secs(72), 80, 40, 0, false);
        let t = text(&lines);
        assert_eq!(t[0], "jostle: cargo test new_moon");
        assert!(t[2].starts_with("  as it is "), "{:?}", t[2]);
        assert!(t[2].ends_with("0 of 6 failed"));
        assert!(t[3].contains("20% of one CPU"));
        assert!(t[3].contains("..FF.F"));
        assert!(t[3].ends_with("3 of 6 failed"));
        // The one under way has its mark after the finished ones.
        assert!(t[4].contains("..|"), "{:?}", t[4]);
        assert!(t[5].ends_with("not run yet"));
    }

    #[test]
    fn the_end_of_a_block_says_what_the_marks_mean_and_where_the_time_is() {
        let t = text(&draw(&view(), Duration::from_secs(72), 80, 40, 0, false));
        let n = t.len();
        assert!(t[n - 3].starts_with(". passed  F failed  s too slow  | running"));
        assert!(t[n - 2].starts_with("Each round: every condition"));
        assert_eq!(t[n - 1], "1m 12s so far, at most 3m 48s more.");
    }

    #[test]
    fn no_line_is_wider_than_the_terminal_at_any_width() {
        for width in [60, 61, 70, 80, 100, 120, 200] {
            let mut v = view();
            v.rows[1].marks = vec![Mark::Fail; 100];
            v.rows[1].failed = 100;
            for l in draw(&v, Duration::from_secs(3), width, 40, 1, false) {
                assert!(l.text.chars().count() < width, "{width}: {:?}", l.text);
                assert_eq!(l.text.chars().count(), l.width, "{width}: {:?}", l.text);
            }
        }
    }

    #[test]
    fn marks_that_do_not_fit_are_summed_up_at_the_front() {
        let mut v = view();
        v.rows[1].marks = std::iter::repeat_n(Mark::Pass, 40).collect();
        v.rows[1].marks.extend([Mark::Fail, Mark::Pass]);
        v.rows[1].failed = 1;
        let t = text(&draw(&v, Duration::ZERO, 60, 40, 0, false));
        let line = &t[3];
        assert!(line.contains(" +"), "{line:?}");
        assert!(
            line.contains("F.") && line.contains("1 of 42 failed"),
            "{line:?}"
        );
        // Two spaces, the label, the marks in the room that is left, and the counts.
        assert_eq!(line.chars().count(), 2 + 26 + 1 + 14 + 1 + 14);
        // The last marks are the ones that stay.
        let wide = text(&draw(&v, Duration::ZERO, 120, 40, 0, false));
        assert!(!wide[3].contains(" +"));
    }

    #[test]
    fn a_search_with_too_little_time_says_so_under_the_block_at_any_width() {
        let mut v = view();
        v.too_short = Some((Duration::from_secs(130), Duration::from_secs(7540)));
        for width in [MIN_WIDTH, 100] {
            let lines = text(&draw(&v, Duration::from_secs(9), width, 40, 0, false));
            let end = &lines[lines.len() - 2..];
            assert_eq!(
                end,
                [
                    "A run takes 2m 10s. Finding a cause takes at least 2h 05m.",
                    "Give it more time (--for 5h) or fewer conditions (--try).",
                ]
            );
        }
        v.phase = Phase::Narrowing;
        let lines = text(&draw(&v, Duration::from_secs(9), 100, 40, 0, false));
        assert!(!lines.iter().any(|l| l.contains("at least")), "{lines:?}");
    }

    #[test]
    fn a_finished_block_leaves_the_rest_to_the_answer() {
        let mut v = view();
        v.running = None;
        v.finished = true;
        v.too_short = Some((Duration::from_secs(130), Duration::from_secs(7540)));
        let lines = text(&draw(&v, Duration::from_secs(72), 80, 40, 0, false));
        assert_eq!(
            lines[lines.len() - 3..],
            [
                "",
                ". passed  F failed  s too slow",
                "Finished after 1m 12s."
            ]
        );
    }

    #[test]
    fn the_columns_stay_when_a_longer_row_is_added_later() {
        let state = |rows: Vec<Row>| State {
            rows,
            records: Vec::new(),
            elapsed: Duration::ZERO,
            budget: Budget::Time(Duration::from_secs(60)),
            phase: Phase::Rounds,
            needs: None,
        };
        let conditions = |names: &[&str]| -> Vec<Row> {
            let mut rows = vec![Row::plain()];
            rows.extend(names.iter().map(|n| Row {
                conditions: vec![Condition::parse(n).unwrap()],
            }));
            rows
        };
        let before = state(conditions(&["threads=5ms", "zone"]));
        let mut after = before.clone();
        after.rows.push(Row {
            conditions: vec![Condition::parse("threads:start=40ms").unwrap()],
        });
        let draw_state = |s: &State| {
            let v = View::from_state(s, "prog", Mode::Search, None, 0);
            text(&draw(&v, Duration::ZERO, 100, 40, 0, false))
        };
        let (a, b) = (draw_state(&before), draw_state(&after));
        let marks_column = |line: &str| line.find("not run yet").unwrap();
        assert_eq!(marks_column(&a[2]), marks_column(&b[2]));
        assert_eq!(marks_column(&a[3]), marks_column(&b[3]));
    }

    #[test]
    fn a_long_label_is_cut_and_marks_keep_their_room() {
        let mut v = view();
        v.rows[3].label = "x".repeat(70);
        let t = text(&draw(&v, Duration::ZERO, 60, 40, 0, false));
        assert!(t[5].contains("..."), "{:?}", t[5]);
        assert!(t[5].chars().count() < 60);
    }

    #[test]
    fn too_many_rows_for_the_height_keep_the_ones_that_matter() {
        let mut v = view();
        for i in 0..30 {
            v.rows.push(row(&format!("cond {i}"), "..", 0));
        }
        v.rows[20].failed = 1;
        v.rows[20].marks = vec![Mark::Fail];
        let lines = draw(&v, Duration::ZERO, 80, 16, 0, false);
        assert!(lines.len() < 16, "{} lines", lines.len());
        let t = text(&lines);
        assert!(t.iter().any(|l| l.contains("as it is")));
        assert!(
            t.iter().any(|l| l.contains("cond 16")),
            "the failing row stays"
        );
        assert!(t.iter().any(|l| l.contains("more, none of them failed")));
    }

    #[test]
    fn color_does_not_change_the_text() {
        let plain = draw(&view(), Duration::from_secs(1), 80, 40, 2, false);
        let colored = draw(&view(), Duration::from_secs(1), 80, 40, 2, true);
        assert!(colored.iter().any(|l| l.text.contains("\x1b[")));
        for (p, c) in plain.iter().zip(&colored) {
            assert_eq!(p.width, c.width);
            assert_eq!(crate::failure::strip_colors(&c.text), p.text);
        }
        // Failures never rely on color: the letter is there.
        assert!(plain[3].text.contains('F'));
    }

    #[test]
    fn the_spinner_turns() {
        let a = text(&draw(&view(), Duration::ZERO, 80, 40, 0, false));
        let b = text(&draw(&view(), Duration::ZERO, 80, 40, 1, false));
        assert_ne!(a[4], b[4]);
    }

    #[test]
    fn the_footer_does_not_promise_less_than_a_second_more() {
        let mut v = view();
        v.budget = Budget::Time(Duration::from_secs(20));
        let t = text(&draw(&v, Duration::from_millis(20_300), 80, 40, 0, false));
        assert_eq!(t[t.len() - 1], "20s so far.");
    }

    #[test]
    fn with_mode_and_other_budgets_have_their_own_footers() {
        let mut v = view();
        v.mode = Mode::With;
        v.budget = Budget::Times(10);
        v.rows = vec![row("20% of one CPU", "..F", 1)];
        v.running = Some(0);
        let t = text(&draw(&v, Duration::from_secs(5), 80, 40, 0, false));
        assert_eq!(t[t.len() - 1], "5.0s so far, run 4 of 10.");
        v.mode = Mode::Search;
        v.rounds = 3;
        let t = text(&draw(&v, Duration::from_secs(5), 80, 40, 0, false));
        assert_eq!(t[t.len() - 1], "5.0s so far, round 4 of 10.");
        v.phase = Phase::Narrowing;
        let t = text(&draw(&v, Duration::from_secs(5), 80, 40, 0, false));
        assert!(t[t.len() - 2].starts_with("Found one."));
    }

    #[test]
    fn a_redraw_goes_back_over_what_was_drawn_and_follows_the_width() {
        let mut term = Terminal::new();
        let two = vec![
            Line {
                text: "a".into(),
                width: 1,
            },
            Line {
                text: "b".repeat(70),
                width: 70,
            },
        ];
        let first = term.frame(&two, 80);
        assert!(first.starts_with("\x1b[?25l"));
        assert!(!first.contains("A\r"));
        // The same lines take 2 rows at 80 columns and 3 at 40, where the long one wraps.
        let again = term.frame(&two[..1], 80);
        assert!(again.starts_with("\x1b[2A\r"), "{again:?}");
        assert!(again.ends_with("\x1b[J"));
        let _ = term.frame(&two, 80);
        let narrower = term.frame(&two, 40);
        assert!(narrower.starts_with("\x1b[3A\r"), "{narrower:?}");
    }
}
