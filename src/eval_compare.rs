//! Compares two evaluations, to show whether a change makes Kestrel better.
//!
//! Models do not answer the same way twice, so a task that fails once says little. Each task runs
//! several times with both versions, and the difference only counts if chance rarely makes one as
//! large. A run scores by the share of the checks it passed, so work that got better without being
//! right in the end shows as well. What the runs took is compared in the same way.

use crate::eval::{EvalRunRow, EvalSuiteReport, EvalTry};
use anyhow::{bail, Result};
use serde::Serialize;

/// Takes a number from a run.
type Of = fn(&EvalTry) -> f64;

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
    /// What the runs took, such as time and tokens.
    pub efforts: Vec<Effort>,
}

/// What the runs took, compared within each task, as tasks differ much more than versions.
#[derive(Debug, Clone, Serialize)]
pub struct Effort {
    pub name: &'static str,
    /// How much more it is than before, in percent, for a typical task.
    pub change_pct: f64,
    /// How often chance alone makes a difference at least this large.
    pub chance: f64,
}

impl Effort {
    pub fn is_clear(&self) -> bool {
        self.chance < RARE
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskComparison {
    pub id: String,
    pub base: Runs,
    pub new: Runs,
    /// The average share of the checks that passed, from 0 to 1.
    pub scores: (f64, f64),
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
    let mut runs: Vec<(Vec<EvalTry>, Vec<EvalTry>)> = Vec::new();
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
            scores: (0.0, 0.0),
        });
        runs.push((b, n));
    }
    let known = |id: &String| new.task_outcomes.iter().any(|t| t.id == *id);
    let gone = base.task_outcomes.iter().map(|t| t.id.clone());
    left_out.extend(gone.filter(|id| !known(id)));
    if tasks.is_empty() {
        bail!("the two reports have no task in common that ran in both");
    }

    // An older report has no scores, so both count what passed.
    let all = || runs.iter().flat_map(|(b, n)| b.iter().chain(n));
    let has_scores = all().all(|t| t.score.is_some());
    let score = |t: &EvalTry| match t.score {
        Some(score) if has_scores => score,
        _ => f64::from(u8::from(t.passed)),
    };
    for (task, (b, n)) in tasks.iter_mut().zip(&runs) {
        let average = |tries: &[EvalTry]| tries.iter().map(score).sum::<f64>() / tries.len() as f64;
        task.scores = (average(b), average(n));
    }
    let percent = |tries: &[EvalTry]| -> Vec<usize> {
        let percent = tries.iter().map(|t| (100.0 * score(t)).round() as usize);
        percent.collect()
    };
    let scores: Vec<_> = runs.iter().map(|(b, n)| (percent(b), percent(n))).collect();
    let (chance, above) = chance_of(&scores);
    // What the clearest result with as many runs would give.
    let clearest: Vec<_> = runs
        .iter()
        .map(|(b, n)| (vec![0; b.len()], vec![1; n.len()]))
        .collect();
    let (base_runs, new_runs): (Vec<_>, Vec<_>) = runs.iter().cloned().unzip();
    let (base_runs, new_runs) = (base_runs.concat(), new_runs.concat());
    let both = |of: Of| (median(&base_runs, of), median(&new_runs, of));
    let tokens: Of = |t| (t.input_tokens + t.output_tokens) as f64;
    let efforts: [(&str, Of); 4] = [
        ("Time", |t| t.wall_ms),
        ("Tokens", tokens),
        ("Cost", |t| t.cost_usd),
        ("Steps", |t| t.steps as f64),
    ];
    let efforts = efforts.into_iter();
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
        tokens: both(tokens),
        efforts: efforts
            .filter_map(|(name, of)| effort(name, &runs, of))
            .collect(),
    })
}

/// Compares what the runs took. `None` if that is not known, such as the cost with a free model.
fn effort(name: &'static str, runs: &[(Vec<EvalTry>, Vec<EvalTry>)], of: Of) -> Option<Effort> {
    let mut change = 0.0;
    let mut ranks = Vec::new();
    for (base, new) in runs {
        let (before, after) = (median(base, of), median(new, of));
        if before <= 0.0 || after <= 0.0 {
            return None;
        }
        change += (after / before).ln();
        // Ranks, so that one run that took very long does not decide. Twice, as ties share a place.
        let all: Vec<f64> = base.iter().chain(new).map(of).collect();
        let rank = |t: &EvalTry| {
            let below = all.iter().filter(|other| **other < of(t)).count();
            let same = all.iter().filter(|other| **other == of(t)).count();
            2 * below + same
        };
        let rank_all = |tries: &[EvalTry]| tries.iter().map(rank).collect::<Vec<_>>();
        ranks.push((rank_all(base), rank_all(new)));
    }
    Some(Effort {
        name,
        change_pct: 100.0 * ((change / runs.len() as f64).exp() - 1.0),
        chance: chance_of(&ranks).0,
    })
}

/// An exact test, which for runs that only pass or fail is the one of Cochran, Mantel and Haenszel.
/// If the version made no difference, the values of each task would be spread over its runs by
/// chance. Returns how often chance alone gives the new version a sum at least as far from the
/// expected one, and whether it has more.
fn chance_of(tasks: &[(Vec<usize>, Vec<usize>)]) -> (f64, bool) {
    // How likely each sum of the new version is.
    let mut totals = vec![1.0];
    let mut expected = 0.0;
    let mut seen = 0;
    // Smaller numbers with the same proportions need less work.
    let values = || tasks.iter().flat_map(|(base, new)| base.iter().chain(new));
    let unit = values().fold(0, |a, b| common_divisor(a, *b)).max(1);
    for (base, new) in tasks {
        let values: Vec<usize> = base.iter().chain(new).map(|v| v / unit).collect();
        let sum: usize = values.iter().sum();
        expected += (sum * new.len()) as f64 / values.len() as f64;
        seen += new.iter().map(|v| v / unit).sum::<usize>();
        // In how many ways some of the values have each sum, by how many values they are.
        let mut found = vec![vec![0.0; sum + 1]; new.len() + 1];
        found[0][0] = 1.0;
        for value in &values {
            for count in (1..=new.len()).rev() {
                for total in (*value..=sum).rev() {
                    found[count][total] += found[count - 1][total - value];
                }
            }
        }
        let all = ways(values.len(), new.len());
        let mut both = vec![0.0; totals.len() + sum];
        for (i, a) in totals.iter().enumerate().filter(|(_, a)| **a > 0.0) {
            for (j, b) in found[new.len()].iter().enumerate() {
                both[i + j] += a * b / all;
            }
        }
        totals = both;
    }
    let distance = (seen as f64 - expected).abs();
    let as_far = |n: usize| (n as f64 - expected).abs() >= distance - 1e-9;
    let chance: f64 = (0..totals.len())
        .filter(|n| as_far(*n))
        .map(|n| totals[n])
        .sum();
    (chance.min(1.0), seen as f64 > expected)
}

fn common_divisor(a: usize, b: usize) -> usize {
    match b {
        0 => a,
        _ => common_divisor(b, a % b),
    }
}

/// The number of ways to choose `k` of `n`.
fn ways(n: usize, k: usize) -> f64 {
    (0..k).fold(1.0, |ways, i| ways * (n - i) as f64 / (i + 1) as f64)
}

fn median(tries: &[EvalTry], of: Of) -> f64 {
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
            "  {:<width$}  {:>2}/{:<2} -> {:>2}/{:<2}  score {:>3.0}% -> {:.0}%\n",
            t.id,
            t.base.0,
            t.base.1,
            t.new.0,
            t.new.1,
            100.0 * t.scores.0,
            100.0 * t.scores.1
        ));
    }
    let sum = |of: fn(&TaskComparison) -> (usize, usize)| {
        let all = c.tasks.iter().map(of);
        all.fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    };
    let (base, new) = (sum(|t| t.base), sum(|t| t.new));
    let percent = |(passed, runs): (usize, usize)| 100.0 * passed as f64 / runs as f64;
    let score = |of: fn(&TaskComparison) -> f64| {
        100.0 * c.tasks.iter().map(of).sum::<f64>() / c.tasks.len() as f64
    };
    out.push_str(&format!(
        "Passed: {:.0}% -> {:.0}%. Score: {:.0}% -> {:.0}%. Median time: {:.1}s -> {:.1}s. Median tokens: {:.0} -> {:.0}.\n",
        percent(base),
        percent(new),
        score(|t| t.scores.0),
        score(|t| t.scores.1),
        c.seconds.0,
        c.seconds.1,
        c.tokens.0,
        c.tokens.1
    ));
    for effort in &c.efforts {
        out.push_str(&format!(
            "{}: {:+.0}% for a typical task{}\n",
            effort.name,
            effort.change_pct,
            match effort.is_clear() {
                true => ".",
                false => ", but that can be chance.",
            }
        ));
    }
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

    /// Runs of which some pass.
    fn runs(passed: usize, all: usize) -> Vec<usize> {
        (0..all).map(|n| usize::from(n < passed)).collect()
    }

    #[test]
    fn the_test_gives_known_values() {
        // Fisher's exact test for 1 of 10 and 8 of 10, from the usual tables.
        let (chance, above) = chance_of(&[(runs(1, 10), runs(8, 10))]);
        assert!((chance - 0.005_477).abs() < 1e-5 && above, "{chance}");
        let (chance, above) = chance_of(&[(runs(8, 10), runs(1, 10))]);
        assert!((chance - 0.005_477).abs() < 1e-5 && !above);
        // The same everywhere: chance explains it always.
        let same = [(runs(3, 5), runs(3, 5)), (runs(5, 5), runs(5, 5))];
        assert!(chance_of(&same).0 > 0.999);
        // One run of one task can show nothing, however clear.
        assert!(chance_of(&[(runs(0, 1), runs(1, 1))]).0 > 0.999);
        // A little better in each of many tasks adds up.
        let small = (runs(1, 3), runs(3, 3));
        assert!(chance_of(std::slice::from_ref(&small)).0 > 0.3);
        assert!(chance_of(&vec![small; 6]).0 < 0.01);
        // Of the 20 ways to choose 3 of 1 to 6, two are as far from the middle as 4, 5 and 6.
        let (chance, above) = chance_of(&[(vec![100, 200, 300], vec![400, 500, 600])]);
        assert!((chance - 0.1).abs() < 1e-9 && above, "{chance}");
    }

    /// Repeats comparisons of two versions, and returns how many of 1,000 show a difference.
    /// `odds` are those that each of ten checks passes, before and after.
    fn found(odds: [(u64, u64); 4], by_score: bool) -> usize {
        let mut state = 7u64;
        let mut run = |odds: u64| {
            let passed = (0..10).filter(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % 1000 < odds
            });
            let passed = passed.count();
            match by_score {
                true => 10 * passed,
                false => usize::from(passed == 10),
            }
        };
        let mut found = 0;
        for _ in 0..1000 {
            let tasks = odds.map(|(before, after)| {
                let mut five = |odds| (0..5).map(|_| run(odds)).collect::<Vec<_>>();
                (five(before), five(after))
            });
            found += usize::from(chance_of(&tasks).0 < RARE);
        }
        found
    }

    #[test]
    fn scores_show_more_than_what_passed_and_chance_is_rarely_taken_for_a_difference() {
        let same = [(500, 500), (800, 800), (900, 900), (980, 980)];
        assert!(found(same, true) <= 65 && found(same, false) <= 65);
        let better = [(500, 620), (800, 880), (900, 950), (980, 990)];
        let (scores, passes) = (found(better, true), found(better, false));
        assert!(scores > 3 * passes && scores > 300, "{scores} and {passes}");
    }
}
