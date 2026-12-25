//! Shows what a change does to a text, for the user.

const CONTEXT: usize = 3;
/// Above this many comparisons, the changed part is shown as replaced as a whole.
const MOST_WORK: usize = 4_000_000;

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Same,
    Old,
    New,
}

/// The changed lines with a few around them, or nothing if the texts are the same. At most `limit`
/// lines, followed by how many were left out.
pub fn between(old: &str, new: &str, limit: usize) -> String {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let steps = steps(&a, &b);
    let near = |at: usize| {
        let (from, to) = (at.saturating_sub(CONTEXT), at + CONTEXT + 1);
        steps[from..to.min(steps.len())]
            .iter()
            .any(|step| *step != Step::Same)
    };
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    let mut skipped = true;
    for (at, step) in steps.iter().enumerate() {
        let shown = near(at);
        if shown && skipped {
            out.push(format!("@@ line {} @@", j + 1));
        }
        skipped = !shown;
        let line = match step {
            Step::Same => format!("  {}", a[i]),
            Step::Old => format!("- {}", a[i]),
            Step::New => format!("+ {}", b[j]),
        };
        i += usize::from(*step != Step::New);
        j += usize::from(*step != Step::Old);
        if shown {
            out.push(line);
        }
    }
    if out.is_empty() && old != new {
        return "(only the line endings change)".into();
    }
    if out.len() > limit {
        let more = out.len() - limit;
        out.truncate(limit);
        out.push(format!("({more} more lines)"));
    }
    out.join("\n")
}

fn steps(a: &[&str], b: &[&str]) -> Vec<Step> {
    let start = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let rest = a.len().min(b.len()) - start;
    let ends = a.iter().rev().zip(b.iter().rev());
    let end = ends.take(rest).take_while(|(x, y)| x == y).count();
    let (x, y) = (&a[start..a.len() - end], &b[start..b.len() - end]);

    let mut steps = vec![Step::Same; start];
    if x.len().saturating_mul(y.len()) > MOST_WORK {
        steps.extend(x.iter().map(|_| Step::Old));
        steps.extend(y.iter().map(|_| Step::New));
    } else {
        // How many lines the rest of both have in common, from each pair of places.
        let width = y.len() + 1;
        let mut common = vec![0u32; (x.len() + 1) * width];
        for i in (0..x.len()).rev() {
            for j in (0..y.len()).rev() {
                common[i * width + j] = if x[i] == y[j] {
                    common[(i + 1) * width + j + 1] + 1
                } else {
                    common[(i + 1) * width + j].max(common[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < x.len() || j < y.len() {
            let step = if i < x.len() && j < y.len() && x[i] == y[j] {
                Step::Same
            } else if j == y.len()
                || i < x.len() && common[(i + 1) * width + j] >= common[i * width + j + 1]
            {
                Step::Old
            } else {
                Step::New
            };
            i += usize::from(step != Step::New);
            j += usize::from(step != Step::Old);
            steps.push(step);
        }
    }
    steps.extend(std::iter::repeat_n(Step::Same, end));
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_changes_is_shown() {
        let old: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        let new = old
            .replace("line 10\n", "line ten\n")
            .replace("line 25\n", "");
        let shown = between(&old, &new, 99);
        let lines: Vec<_> = shown.lines().collect();
        assert_eq!(lines[0], "@@ line 7 @@");
        assert_eq!(lines[4..6], ["- line 10", "+ line ten"]);
        assert!(shown.contains("@@ line 22 @@") && shown.contains("- line 25"));
        assert!(!shown.contains("line 15"));

        assert_eq!(between("a\n", "a\n", 9), "");
        assert_eq!(between("", "a\nb\n", 9), "@@ line 1 @@\n+ a\n+ b");
        assert_eq!(
            between("", "a\nb\nc\n", 2),
            "@@ line 1 @@\n+ a\n(2 more lines)"
        );
        assert!(between("a\r\n", "a\n", 9).contains("line endings"));
        // Too much to compare line by line.
        let (many, more) = ("x\ny\n".repeat(3000), "y\nz\n".repeat(3000));
        assert!(between(&many, &more, 5).contains("more lines"));
    }
}
