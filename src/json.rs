//! The answer as one JSON object, with every run.

use serde_json::{Value, json};

use crate::failure;
use crate::report::{Context, after_options, corrected, reproduce_row};
use crate::run::Exit;
use crate::search::{Mark, Outcome, Verdict};

fn exit_fields(exit: &Exit) -> (Value, Value) {
    match exit {
        Exit::Code(c) => (json!(c), Value::Null),
        Exit::Signal(s) => (Value::Null, json!(s)),
        Exit::Slow => (Value::Null, Value::Null),
    }
}

fn answer_name(verdict: &Verdict) -> &'static str {
    match verdict {
        Verdict::Found(_) => "found",
        Verdict::Flaky => "flaky",
        Verdict::Never => "never_failed",
        Verdict::Always => "always_fails",
        Verdict::Ran => "ran",
        Verdict::NothingToTry => "nothing_to_try",
    }
}

pub fn answer(outcome: &Outcome, ctx: &Context) -> Value {
    let state = &outcome.state;
    let found: Vec<Value> = match &outcome.verdict {
        Verdict::Found(findings) => findings
            .iter()
            .map(|f| {
                let row = &state.rows[f.row];
                let narrowing = outcome.narrowing.iter().find(|n| n.found == f.row);
                let name = |r: usize| state.rows[r].name();
                json!({
                    "condition": row.name(),
                    "words": row.describe(),
                    "sentence": row.conditions[0].sentence(),
                    "failed": f.failed,
                    "runs": f.runs,
                    "p": f.p,
                    "chance": corrected(f.p, outcome.tried),
                    "stronger": narrowing
                        .map(|n| n.stronger.iter().map(|r| name(*r)).collect::<Vec<_>>()),
                    "most_often": narrowing.map(|n| name(n.best)),
                    "mildest": narrowing.map(|n| name(n.mildest)),
                    "tried": narrowing.map(|n| n.tried.iter().map(|r| name(*r)).collect::<Vec<_>>()),
                    "enough_alone": narrowing
                        .map(|n| n.enough.iter().map(|r| name(*r)).collect::<Vec<_>>()),
                    "reproduce": format!(
                        "jostle {} {}",
                        state.rows[reproduce_row(outcome, f.row)].with_args(),
                        after_options(ctx.command)
                    ),
                })
            })
            .collect(),
        _ => Vec::new(),
    };
    // Only said when no condition was found.
    let quick = match outcome.verdict {
        Verdict::Flaky => state.fails_when_quick(),
        _ => None,
    }
    .map(|q| {
        json!({
            "failed_when_slowed": q.slowed_failed,
            "runs_when_slowed": q.slowed_runs,
            "failed_otherwise": q.other_failed,
            "runs_otherwise": q.other_runs,
            "chance": q.p,
        })
    });
    let conditions: Vec<Value> = (0..state.rows.len())
        .filter(|r| state.counts(*r).runs > 0)
        .map(|r| {
            let c = state.counts(r);
            json!({
                "condition": state.rows[r].name(),
                "words": state.rows[r].describe(),
                "runs": c.runs,
                "passed": c.passed,
                "failed": c.failed,
                "too_slow": c.slow,
                "other_failures": c.other,
            })
        })
        .collect();
    let failures: Vec<(&Exit, &str)> = state
        .records
        .iter()
        .filter(|r| r.mark == Mark::Fail)
        .map(|r| (&r.exit, r.output.as_deref().unwrap_or("")))
        .collect();
    let groups: Vec<Value> = failure::group(&failures)
        .iter()
        .map(|g| {
            let (exit, output) = failures[g.first];
            json!({
                "count": g.count,
                "exit": exit.short(),
                "output_tail": failure::tail(output, 20),
            })
        })
        .collect();
    let runs: Vec<Value> = state
        .records
        .iter()
        .map(|r| {
            let (code, signal) = exit_fields(&r.exit);
            json!({
                "condition": state.rows[r.row].name(),
                "n": r.n,
                "result": r.mark.name(),
                "exit": code,
                "signal": signal,
                "seconds": r.time.as_secs_f64(),
                "file": r.file.as_ref().map(|f| f.display().to_string()),
            })
        })
        .collect();
    let left_out: Vec<Value> = ctx
        .left_out
        .iter()
        .map(|(c, why, fix)| json!({ "condition": c.to_string(), "why": why, "fix": fix }))
        .collect();
    json!({
        "command": ctx.command,
        "answer": answer_name(&outcome.verdict),
        "interrupted": outcome.interrupted,
        "elapsed_seconds": state.elapsed.as_secs_f64(),
        "rounds": outcome.rounds,
        "found": found,
        "less_often_when_slowed": quick,
        "conditions": conditions,
        "failures": groups,
        "left_out": left_out,
        "runs": runs,
    })
}
