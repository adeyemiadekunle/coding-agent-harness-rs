//! Compares two evaluations, to show whether a change makes Kestrel better.
//!
//! Models do not answer the same way twice, so a task that fails once says little. Each task runs
//! several times with both versions, and the difference only counts if chance rarely makes one as
//! large.

use crate::eval::{EvalRunRow, EvalSuiteReport, EvalTry};
use anyhow::{bail, Result};
use serde::Serialize;

/// How many runs passed, and how many count.
pub type Runs = (usize, usize);

/// A difference counts if chance alone makes one as large in fewer than 1 of 20 comparisons.
const RARE: f64 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Better,
    Worse,
    NoClearDifference,
}

#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    pub model: String,
    pub base_model: String,
    pub tasks: Vec<TaskComparison>,
    pub verdict: Verdict,
    /// How often chance alone makes a difference at least this large.
    pub chance: f64,
    /// Whether so few runs could show any difference at all.
    pub enough_runs: bool,
    /// Tasks that only one report has, or that changed.
    pub left_out: Vec<String>,
    /// Medians of the runs that count, before and after.
    pub seconds: (f64, f64),
    pub tokens: (f64, f64),
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskComparison {
    pub id: String,
    pub base: Runs,
    pub new: Runs,
}

/// Compares the models that both reports have. If each has only one, those are compared.
pub fn compare(base: &EvalSuiteReport, new: &EvalSuiteReport) -> Result<Vec<Comparison>> {
    let mut found = Vec::new();
    for row in &new.rows {
        let same = base.rows.iter().find(|b| b.model == row.model);
        let only = || match (base.rows.as_slice(), new.rows.len()) {
            ([one], 1) => Some(one),
            _ => None,
        };
        if let Some(base) = same.or_else(only) {
            found.push(compare_rows(base, row)?);
        }
    }
    if found.is_empty() {
        bail!("the two reports have no model in common");
    }
    Ok(found)
}

fn compare_rows(base: &EvalRunRow, new: &EvalRunRow) -> Result<Comparison> {
    let mut tasks = Vec::new();
    let mut left_out = Vec::new();
    let (mut base_runs, mut new_runs) = (Vec::new(), Vec::new());
    for task in &new.task_outcomes {
        let same = |t: &&crate::eval::EvalTaskOutcome| t.id == task.id && t.digest == task.digest;
        let Some(before) = base.task_outcomes.iter().find(same) else {
            left_out.push(task.id.clone());
            continue;
        };
        let counted = |tries: &[EvalTry]| {
            let counted = tries.iter().filter(|t| !t.unavailable);
            counted.cloned().collect::<Vec<_>>()
        };
        let (b, n) = (counted(&before.tries), counted(&task.tries));
        let passed = |tries: &[EvalTry]| (tries.iter().filter(|t| t.passed).count(), tries.len());
        if b.is_empty() || n.is_empty() {
            left_out.push(task.id.clone());
            continue;
        }
        tasks.push(TaskComparison {
            id: task.id.clone(),
            base: passed(&b),
            new: passed(&n),
        });
        base_runs.extend(b);
        new_runs.extend(n);
    }
    let known = |id: &String| new.task_outcomes.iter().any(|t| t.id == *id);
    let gone = base.task_outcomes.iter().map(|t| t.id.clone());
    left_out.extend(gone.filter(|id| !known(id)));
    if tasks.is_empty() {
        bail!("the two reports have no task in common that ran in both");
    }

    let counts: Vec<_> = tasks.iter().map(|t| (t.base, t.new)).collect();
    let (chance, above) = chance_of(&counts);
    // What the clearest result with as many runs would give.
    let clearest: Vec<_> = counts
        .iter()
        .map(|((_, b), (_, n))| ((0, *b), (*n, *n)))
        .collect();
    let both = |of: fn(&EvalTry) -> f64| (median(&base_runs, of), median(&new_runs, of));
    Ok(Comparison {
        model: new.model.clone(),
        base_model: base.model.clone(),
        tasks,
        verdict: match (chance < RARE, above) {
            (true, true) => Verdict::Better,
            (true, false) => Verdict::Worse,
            _ => Verdict::NoClearDifference,
        },
        chance,
        enough_runs: chance_of(&clearest).0 < RARE,
        left_out,
        seconds: both(|t| t.wall_ms / 1000.0),
        tokens: both(|t| (t.input_tokens + t.output_tokens) as f64),
    })
}

/// The exact test of Cochran, Mantel and Haenszel. If the version made no difference, the passes of
/// each task would be spread over its runs by chance. Returns how often chance alone gives the new
/// version a number of passes at least as far from the expected one, and whether it has more.
fn chance_of(tasks: &[(Runs, Runs)]) -> (f64, bool) {
    // How likely each total number of passes of the new version is.
    let mut totals = vec![1.0];
    let mut expected = 0.0;
    let mut seen = 0;
    for ((base_passed, base_runs), (new_passed, new_runs)) in tasks {
        let passed = base_passed + new_passed;
        let runs = base_runs + new_runs;
        expected += (passed * new_runs) as f64 / runs as f64;
        seen += new_passed;
        let all = ways(runs, *new_runs);
        let one: Vec<f64> = (0..=*new_runs)
            .map(|k| match passed.checked_sub(k) {
                Some(_) if new_runs - k <= runs - passed => {
                    ways(passed, k) * ways(runs - passed, new_runs - k) / all
                }
                _ => 0.0,
            })
            .collect();
        let mut sum = vec![0.0; totals.len() + one.len() - 1];
        for (i, a) in totals.iter().enumerate() {
            for (j, b) in one.iter().enumerate() {
                sum[i + j] += a * b;
            }
        }
        totals = sum;
    }
    let distance = (seen as f64 - expected).abs();
    let as_far = |n: usize| (n as f64 - expected).abs() >= distance - 1e-9;
    let chance: f64 = (0..totals.len())
        .filter(|n| as_far(*n))
        .map(|n| totals[n])
        .sum();
    (chance.min(1.0), seen as f64 > expected)
}

/// The number of ways to choose `k` of `n`.
fn ways(n: usize, k: usize) -> f64 {
    (0..k).fold(1.0, |ways, i| ways * (n - i) as f64 / (i + 1) as f64)
}

fn median(tries: &[EvalTry], of: fn(&EvalTry) -> f64) -> f64 {
    let mut values: Vec<f64> = tries.iter().map(of).collect();
    values.sort_by(f64::total_cmp);
    match values.len() {
        0 => 0.0,
        n if n % 2 == 1 => values[n / 2],
        n => (values[n / 2 - 1] + values[n / 2]) / 2.0,
    }
}

pub fn format(comparison: &Comparison) -> String {
    let c = comparison;
    let mut out = match c.model == c.base_model {
        true => format!("{}: before and after\n", c.model),
        false => format!("{} (before) and {} (after)\n", c.base_model, c.model),
    };
    let width = c.tasks.iter().map(|t| t.id.len()).max().unwrap_or(0);
    for t in &c.tasks {
        out.push_str(&format!(
            "  {:<width$}  {:>2}/{:<2} -> {:>2}/{}\n",
            t.id, t.base.0, t.base.1, t.new.0, t.new.1
        ));
    }
    let sum = |of: fn(&TaskComparison) -> (usize, usize)| {
        let all = c.tasks.iter().map(of);
        all.fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    };
    let (base, new) = (sum(|t| t.base), sum(|t| t.new));
    let percent = |(passed, runs): (usize, usize)| 100.0 * passed as f64 / runs as f64;
    out.push_str(&format!(
        "Passed: {:.0}% -> {:.0}%. Median time: {:.1}s -> {:.1}s. Median tokens: {:.0} -> {:.0}.\n",
        percent(base),
        percent(new),
        c.seconds.0,
        c.seconds.1,
        c.tokens.0,
        c.tokens.1
    ));
    if !c.left_out.is_empty() {
        let left_out = c.left_out.join(", ");
        out.push_str(&format!(
            "Not compared, as they are not the same or did not run in both: {left_out}\n"
        ));
    }
    out.push_str(match c.verdict {
        Verdict::Better => "Result: better",
        Verdict::Worse => "Result: worse",
        Verdict::NoClearDifference => "Result: no clear difference",
    });
    out.push_str(&match (c.verdict, c.enough_runs) {
        (Verdict::NoClearDifference, false) => {
            ". There are too few runs to show any: use a larger --repeat, or more tasks.\n".into()
        }
        _ => format!(
            ". Without a real change, chance makes a difference this large in {:.1}% of comparisons.\n",
            100.0 * c.chance
        ),
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_test_gives_known_values() {
        // Fisher's exact test for 1 of 10 and 8 of 10, from the usual tables.
        let (chance, above) = chance_of(&[((1, 10), (8, 10))]);
        assert!((chance - 0.005_477).abs() < 1e-5 && above, "{chance}");
        let (chance, above) = chance_of(&[((8, 10), (1, 10))]);
        assert!((chance - 0.005_477).abs() < 1e-5 && !above);
        // The same everywhere: chance explains it always.
        assert!(chance_of(&[((3, 5), (3, 5)), ((5, 5), (5, 5))]).0 > 0.999);
        // One run of one task can show nothing, however clear.
        assert!(chance_of(&[((0, 1), (1, 1))]).0 > 0.999);
        // A little better in each of many tasks adds up.
        let small = ((1, 3), (3, 3));
        assert!(chance_of(&[small]).0 > 0.3);
        assert!(chance_of(&[small; 6]).0 < 0.01);
    }

    #[test]
    fn chance_alone_is_rarely_taken_for_a_difference() {
        // Two versions that are the same, compared many times.
        let mut state = 7u64;
        let mut coin = |odds: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % 100 < odds
        };
        let mut wrong = 0;
        for _ in 0..2000 {
            let odds = [20, 50, 80, 95];
            let tasks = odds.map(|odds| {
                let mut runs = || (0..5).filter(|_| coin(odds)).count();
                ((runs(), 5), (runs(), 5))
            });
            wrong += usize::from(chance_of(&tasks).0 < RARE);
        }
        assert!(wrong <= 120, "{wrong} of 2000");
    }
}
