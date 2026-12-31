use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use jostle::available::{self, Status};
use jostle::condition::{Condition, Kind, parse_time, round_time};
use jostle::json;
use jostle::report::{self, Context, Style};
use jostle::rng::Rng;
use jostle::run::{self, INTERRUPTED, Real, StartError};
use jostle::screen::{self, Mode};
use jostle::search::{self, Budget, Env, Mark, Outcome, Params, RealClock, Row};
use jostle::watch::{self, Display, Keeper, Watch};

const EXAMPLES: &str = "\
Examples:
  jostle cargo test new_moon                 find what makes it fail
  jostle --with cpu=20 cargo test new_moon   run it under one condition
  jostle --list                              the conditions, and which work here

The options come first. Use -- before a command that starts with a dash.
Build the program first, so that the first run does not include the build.";

#[derive(Parser)]
#[command(
    name = "jostle",
    version,
    about = "Finds out why a test is flaky: runs a command many times as it is and under\nconditions such as little CPU, a slow disk, or no network, compares how often it\nfails, and says which condition makes it fail.",
    override_usage = "jostle [OPTIONS] COMMAND [ARGS]...",
    after_help = EXAMPLES,
    max_term_width = 100
)]
struct Cli {
    /// Run under this condition, 10 times; repeat to combine
    #[arg(long = "with", value_name = "CONDITION", value_parser = Condition::parse)]
    with: Vec<Condition>,
    /// Search only these conditions
    #[arg(long = "try", value_name = "CONDITION", value_parser = Condition::parse)]
    try_conditions: Vec<Condition>,
    /// Show the conditions and which of them work here
    #[arg(long)]
    list: bool,
    /// How long to search (default 5m)
    #[arg(long = "for", value_name = "TIME", value_parser = parse_time)]
    for_time: Option<Duration>,
    /// Runs of each condition, instead of a time
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=100_000))]
    times: Option<u32>,
    /// Keep searching after the first condition is found
    #[arg(long)]
    all: bool,
    /// Stop at the first failure and print its whole output
    #[arg(long)]
    until_fail: bool,
    /// Count only the failures whose output has this text
    #[arg(long = "match", value_name = "TEXT")]
    match_text: Option<String>,
    /// Stop a run after this long (default: 10 times the slowest plain run, at least 30s)
    #[arg(long, value_name = "TIME", value_parser = parse_time)]
    limit: Option<Duration>,
    /// Print the answer as one JSON object
    #[arg(long)]
    json: bool,
    /// When to use color
    #[arg(long, value_enum, default_value_t = When::Auto, value_name = "WHEN")]
    color: When,
    /// The command to run and its arguments
    #[arg(trailing_var_arg = true, value_name = "COMMAND")]
    command: Vec<String>,
}

#[derive(Clone, Copy, ValueEnum, PartialEq, Eq)]
enum When {
    Auto,
    Always,
    Never,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run_cli(cli) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("jostle: {message}");
            ExitCode::from(2)
        }
    }
}

fn use_color(when: When, terminal: bool) -> bool {
    match when {
        When::Always => true,
        When::Never => false,
        When::Auto => terminal && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()),
    }
}

fn run_cli(cli: Cli) -> Result<ExitCode, String> {
    let color_out = use_color(cli.color, std::io::stdout().is_terminal());
    let color_err = use_color(cli.color, std::io::stderr().is_terminal());
    if cli.list {
        print_text(&list(color_out));
        return Ok(ExitCode::SUCCESS);
    }
    if cli.command.is_empty() {
        return Err(
            "give the command to run after the options, as in: jostle cargo test (see `jostle --help`)"
                .to_string(),
        );
    }
    let with_mode = !cli.with.is_empty() || cli.until_fail;
    check_options(&cli, with_mode)?;
    let program = find_program(&cli.command[0])?;
    run::install_interrupt_handler();
    let mut real = Real::new(cli.command.clone(), Rng::from_time());
    let mut rng = Rng::from_time();
    let clock = RealClock(Instant::now());
    let command_text = report::command_line(&cli.command);
    let terminal = std::io::stderr().is_terminal()
        && screen::terminal_size().is_some_and(|(w, _)| w >= screen::MIN_WIDTH);
    let display = if terminal {
        Display::Block
    } else {
        Display::Lines
    };
    let keeper = Keeper::new(watch::state_dir());
    let mode = if with_mode { Mode::With } else { Mode::Search };
    let mut watch = Watch::new(keeper, display, command_text.clone(), mode, color_err);
    if terminal {
        screen::restore_cursor_on_panic();
    }

    let left_out;
    let outcome = if with_mode {
        left_out = Vec::new();
        let row = with_row(&cli)?;
        warn_about_setuid(&cli.command, &program, &row);
        let times = cli.times.unwrap_or(10) as usize;
        let params = params_for(&cli, Vec::new(), Budget::Times(times));
        let mut env = Env {
            runner: &mut real,
            clock: &clock,
            rng: &mut rng,
            observer: &mut watch,
        };
        search::repeat(&params, row, times, cli.until_fail, &mut env)
    } else {
        let (conditions, left) = conditions_to_try(&cli)?;
        left_out = left;
        let all_row = Row {
            conditions: conditions.clone(),
        };
        warn_about_setuid(&cli.command, &program, &all_row);
        let budget = match (cli.times, cli.for_time) {
            (Some(n), _) => Budget::Times(n as usize),
            (None, Some(t)) => Budget::Time(t),
            (None, None) => Budget::Time(Duration::from_secs(300)),
        };
        if !terminal {
            eprintln!(
                "jostle: trying {} against plain runs, {}",
                plural_conditions(conditions.len()),
                describe_budget(budget)
            );
        }
        let params = params_for(&cli, conditions, budget);
        let mut env = Env {
            runner: &mut real,
            clock: &clock,
            rng: &mut rng,
            observer: &mut watch,
        };
        search::search(&params, &mut env)
    };
    let outcome = match outcome {
        Ok(o) => o,
        Err(StartError(message)) => return Err(message),
    };
    watch.finish(&outcome.state);
    answer(&cli, &outcome, &left_out, &watch, color_out)?;
    Ok(exit_code(&outcome))
}

fn plural_conditions(n: usize) -> String {
    format!("{n} {}", if n == 1 { "condition" } else { "conditions" })
}

fn describe_budget(budget: Budget) -> String {
    match budget {
        Budget::Time(t) => format!("for up to {}", jostle::condition::clock_time(t)),
        Budget::Times(n) => format!("{n} runs of each"),
    }
}

fn check_options(cli: &Cli, with_mode: bool) -> Result<(), String> {
    if !cli.with.is_empty() && !cli.try_conditions.is_empty() {
        return Err(
            "--with runs the given conditions and --try chooses what to search. Use one of them."
                .into(),
        );
    }
    if with_mode && (cli.all || cli.for_time.is_some()) {
        return Err(
            "--all and --for are for a search. With --with or --until-fail, --times says how often to run."
                .into(),
        );
    }
    if !with_mode
        && !cli.try_conditions.is_empty()
        && cli.try_conditions.contains(&Condition::Plain)
    {
        return Err("plain is always run. Leave it out of --try.".into());
    }
    Ok(())
}

fn params_for(cli: &Cli, conditions: Vec<Condition>, budget: Budget) -> Params {
    Params {
        conditions,
        budget,
        all: cli.all,
        match_text: cli.match_text.clone(),
        limit: cli.limit,
        cpus: run::allowed_cpus().len().max(1),
        narrow: true,
    }
}

/// The conditions of `--with`, which all have to work here, each given once.
fn with_row(cli: &Cli) -> Result<Row, String> {
    let mut seen: Vec<Kind> = Vec::new();
    for condition in &cli.with {
        if condition.kind() == Kind::Plain {
            continue;
        }
        if seen.contains(&condition.kind()) {
            return Err(format!(
                "{} is given twice. Give each condition once, as in --with cpu=20 --with net=50ms",
                condition.kind().name()
            ));
        }
        seen.push(condition.kind());
        if let Status::Not { why, fix } = available::check_condition(condition) {
            return Err(format!(
                "{} does not work here: {why}. To fix: {fix}. See `jostle --list`.",
                condition.kind().name()
            ));
        }
    }
    Ok(Row {
        conditions: cli
            .with
            .iter()
            .filter(|c| c.kind() != Kind::Plain)
            .cloned()
            .collect(),
    })
}

type LeftOut = Vec<(Condition, String, String)>;

fn conditions_to_try(cli: &Cli) -> Result<(Vec<Condition>, LeftOut), String> {
    if cli.try_conditions.is_empty() {
        return Ok(available::split(Condition::defaults()));
    }
    for condition in &cli.try_conditions {
        if let Status::Not { why, fix } = available::check_condition(condition) {
            return Err(format!(
                "{} does not work here: {why}. To fix: {fix}. See `jostle --list`.",
                condition.kind().name()
            ));
        }
    }
    Ok((cli.try_conditions.clone(), Vec::new()))
}

/// Finds the program like a shell would, so that a wrong name is an error before any run.
fn find_program(name: &str) -> Result<PathBuf, String> {
    let missing = || {
        format!(
            "can't start '{name}': not found. Check the name, and that it is in a directory of PATH"
        )
    };
    if name.contains('/') {
        let path = PathBuf::from(name);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(missing())
        };
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
        .ok_or_else(missing)
}

/// `sudo` and other setuid programs do not work under a filter, which sets `no_new_privs`.
fn warn_about_setuid(command: &[String], program: &std::path::Path, row: &Row) {
    use std::os::unix::fs::PermissionsExt;
    if !row.conditions.iter().any(Condition::needs_filter) {
        return;
    }
    let setuid = std::fs::metadata(program).is_ok_and(|m| m.permissions().mode() & 0o4000 != 0);
    let named = command.iter().any(|a| {
        a.split_whitespace()
            .any(|w| matches!(w, "sudo" | "su" | "doas" | "pkexec"))
    });
    if setuid || named {
        eprintln!(
            "jostle: the command seems to use sudo or another setuid program. Under disk, net, threads, and offline it can't gain privileges (the filter sets no_new_privs), so it will fail there. Use the other conditions, or run the command as the user it needs."
        );
    }
}

fn answer(
    cli: &Cli,
    outcome: &Outcome,
    left_out: &LeftOut,
    watch: &Watch,
    color: bool,
) -> Result<(), String> {
    let for_text = match outcome.state.budget {
        // Three times as long as this one, and at least twice what a finding needs.
        Budget::Time(t) => round_time((t * 3).max(outcome.state.needs.unwrap_or_default() * 2)),
        Budget::Times(_) => "15m".to_string(),
    };
    let ctx = Context {
        command: &cli.command,
        left_out,
        match_text: cli.match_text.as_deref(),
        saved_in: watch.keeper().dir(),
        for_text,
    };
    if cli.json {
        let value = json::answer(outcome, &ctx);
        print_text(&format!(
            "{}\n",
            serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?
        ));
        return Ok(());
    }
    let width = match screen::terminal_size() {
        Some((columns, _)) if std::io::stdout().is_terminal() => {
            columns.clamp(screen::MIN_WIDTH, report::LINE_WIDTH)
        }
        _ => report::LINE_WIDTH,
    };
    let mut text = report::render(outcome, &ctx, &Style { color, width });
    if cli.until_fail {
        text.push_str(&first_failure_output(outcome));
    }
    print_text(&text);
    Ok(())
}

/// `--until-fail`: the output of the failing run in full, from the file that holds it.
fn first_failure_output(outcome: &Outcome) -> String {
    let Some(record) = outcome
        .state
        .records
        .iter()
        .find(|r| matches!(r.mark, Mark::Fail | Mark::Other))
    else {
        return String::new();
    };
    let full = record
        .file
        .as_ref()
        .and_then(|f| std::fs::read_to_string(f).ok())
        .or_else(|| record.output.clone())
        .unwrap_or_default();
    format!(
        "\nThe whole output of the failing run ({}):\n{}{}",
        record.exit.describe(),
        full,
        if full.ends_with('\n') || full.is_empty() {
            ""
        } else {
            "\n"
        }
    )
}

fn print_text(text: &str) {
    let mut out = std::io::stdout().lock();
    // `jostle | head` closing early is not a failure.
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

fn exit_code(outcome: &Outcome) -> ExitCode {
    if INTERRUPTED.load(Ordering::SeqCst) || outcome.interrupted {
        ExitCode::from(130)
    } else if outcome.state.any_failed() {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// `--list`: each condition, what it does, its default, and whether it works here.
fn list(color: bool) -> String {
    let paint = |code: &str, text: &str| {
        if color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    };
    let mut out = String::from(
        "Conditions. A search tries each one that works here; --with NAME or NAME=VALUE runs\nthe command under it. A value that is left out is the default.\n\n",
    );
    let mut broken = 0;
    for kind in Kind::ALL {
        let name = if kind.value_name().is_empty() {
            kind.name().to_string()
        } else {
            format!("{}={}", kind.name(), kind.value_name())
        };
        let default = match kind {
            Kind::Plain | Kind::Offline => String::new(),
            Kind::Clock => " (default: the last second of the month)".to_string(),
            _ => {
                let d = Condition::default_of(kind).to_string();
                format!(" (default: {})", d.split_once('=').map_or("", |(_, v)| v))
            }
        };
        out.push_str(&format!("  {name:<16}{}{default}\n", kind.summary()));
        if let Status::Not { why, fix } = available::check(kind) {
            broken += 1;
            out.push_str(&format!(
                "  {:<16}{}\n",
                "",
                paint("31", &format!("does not work here: {why}. To fix: {fix}."))
            ));
        }
    }
    out.push_str(
        "\ndisk, net, and threads also take a kind of call, to hold back only that one:\n",
    );
    for kind in [Kind::Disk, Kind::Net, Kind::Threads] {
        let calls: Vec<&str> = jostle::condition::Call::of(kind)
            .iter()
            .map(|c| c.name())
            .collect();
        out.push_str(&format!(
            "  {:<17}  CALL is one of {}\n",
            format!("{}:CALL=TIME", kind.name()),
            calls.join(", ")
        ));
    }
    out.push('\n');
    out.push_str(if broken == 0 {
        "All of them work here.\n"
    } else {
        "All others work here.\n"
    });
    out
}
