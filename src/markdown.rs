//! Lays out the Markdown of replies for a terminal.
//!
//! Only what models commonly write. Whatever is not clearly Markdown is shown as it is, because
//! replies are full of names such as `__init__`, `*.rs` and `a_b_c`.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Characters with their style, which is easier to wrap than spans.
type Text = Vec<(char, Style)>;

const CODE: Color = Color::Cyan;

fn width_of(c: char) -> usize {
    let mut buffer = [0; 4];
    Span::raw(&*c.encode_utf8(&mut buffer)).width()
}

fn width(text: &Text) -> usize {
    text.iter().map(|(c, _)| width_of(*c)).sum()
}

fn styled(text: &str, style: Style) -> Text {
    text.chars().map(|c| (c, style)).collect()
}

fn to_line(text: &[(char, Style)]) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (c, style) in text {
        match spans.last_mut() {
            Some(last) if last.style == *style => last.content.to_mut().push(*c),
            _ => spans.push(Span::styled(c.to_string(), *style)),
        }
    }
    Line::from(spans)
}

/// Splits a text into rows, preferably at spaces. `start` comes before the first row, and as much
/// space before the others, or `start` itself if it `repeats`.
fn wrap(start: &Text, text: &Text, width: usize, repeats: bool) -> Vec<Line<'static>> {
    let indent = self::width(start);
    if indent > 0 && indent + 8 > width {
        // There is no room for an indent in a very narrow window.
        let all = [&start[..], &text[..]].concat();
        return wrap(&Text::new(), &all, width, false);
    }
    let next: Text = match repeats {
        true => start.clone(),
        false => styled(&" ".repeat(indent), Style::default()),
    };
    let room = width.saturating_sub(indent).max(1);
    let mut rows = Vec::new();
    let (mut from, mut used, mut last_space) = (0, 0, None);
    let mut add = |part: &[(char, Style)]| {
        let mut row = match rows.is_empty() {
            true => start.clone(),
            false => next.clone(),
        };
        row.extend_from_slice(part);
        rows.push(to_line(&row));
    };
    for (i, (c, _)) in text.iter().enumerate() {
        let wide = width_of(*c);
        if used + wide > room && i > from {
            let cut = last_space.filter(|at| *at > from).unwrap_or(i);
            add(&text[from..cut]);
            from = cut;
            used = self::width(&text[from..i].to_vec());
            last_space = None;
        }
        used += wide;
        if *c == ' ' {
            last_space = Some(i + 1);
        }
    }
    add(&text[from..]);
    rows
}

/// The style of code, bold text and links within a line.
fn inline(text: &str, style: Style) -> Text {
    // Looking for the end of each mark takes too long in a line of this length.
    if text.len() > 10_000 {
        return styled(text, style);
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = Text::new();
    read_inline(&chars, style, &mut out);
    out
}

fn find(chars: &[char], from: usize, wanted: &[char]) -> Option<usize> {
    let rest = chars.get(from..)?;
    let at = rest.windows(wanted.len()).position(|part| part == wanted)?;
    Some(from + at)
}

/// Where a run of stars that opens at `at` is closed.
fn closing_stars(chars: &[char], at: usize, count: usize) -> Option<usize> {
    let from = at + count;
    let is_word = |c: Option<&char>| c.is_some_and(|c| c.is_alphanumeric());
    let is_space = |c: Option<&char>| c.is_none_or(|c| c.is_whitespace());
    // `a*b` and `2 * 3` open nothing.
    let before = at.checked_sub(1).and_then(|i| chars.get(i));
    if is_word(before) && count == 1 || is_space(chars.get(from)) {
        return None;
    }
    // Nor do patterns such as `**/*.rs`.
    let is_pattern = |c: Option<&char>| c == Some(&'/') || count == 1 && c == Some(&'.');
    if is_pattern(before) || is_pattern(chars.get(from)) {
        return None;
    }
    let mut i = from;
    while i < chars.len() {
        match chars[i] {
            '`' => {
                let run = chars[i..].iter().take_while(|c| **c == '`').count();
                i = closing_ticks(chars, i, run).unwrap_or(i) + run;
            }
            '*' => {
                let run = chars[i..].iter().take_while(|c| **c == '*').count();
                let is_end = i > from && !is_space(chars.get(i - 1));
                if is_end && run >= count && (count == 2 || run % 2 == 1) {
                    // Of `***`, the inner one closes first.
                    let end = i + run - count;
                    if count == 2 || !is_word(chars.get(end + 1)) {
                        return Some(end);
                    }
                }
                i += run;
            }
            _ => i += 1,
        }
    }
    None
}

fn closing_ticks(chars: &[char], at: usize, run: usize) -> Option<usize> {
    let mut i = at + run;
    while i < chars.len() {
        let found = chars[i..].iter().take_while(|c| **c == '`').count();
        if found == run {
            return Some(i);
        }
        i += found.max(1);
    }
    None
}

fn read_inline(chars: &[char], style: Style, out: &mut Text) {
    let mut i = 0;
    while i < chars.len() {
        let rest = &chars[i..];
        match chars[i] {
            '\\' if rest.get(1).is_some_and(|c| "*_`[]#|".contains(*c)) => {
                out.push((rest[1], style));
                i += 2;
                continue;
            }
            '`' => {
                let run = rest.iter().take_while(|c| **c == '`').count();
                if let Some(end) = closing_ticks(chars, i, run) {
                    let code: String = chars[i + run..end].iter().collect();
                    // `` ` `` needs the spaces around it.
                    let inner = code.strip_prefix(' ').and_then(|c| c.strip_suffix(' '));
                    let code = inner.filter(|c| c.contains('`')).unwrap_or(&code);
                    out.extend(styled(code, style.fg(CODE)));
                    i = end + run;
                } else {
                    out.extend(rest[..run].iter().map(|c| (*c, style)));
                    i += run;
                }
                continue;
            }
            '*' => {
                let run = rest.iter().take_while(|c| **c == '*').count();
                let count = if run >= 2 { 2 } else { 1 };
                let more = match count {
                    2 => Modifier::BOLD,
                    _ => Modifier::ITALIC,
                };
                let end = (run <= 3).then(|| closing_stars(chars, i, count)).flatten();
                if let Some(end) = end {
                    read_inline(&chars[i + count..end], style.add_modifier(more), out);
                    i = end + count;
                } else {
                    out.extend(rest[..run].iter().map(|c| (*c, style)));
                    i += run;
                }
                continue;
            }
            '[' => {
                let link = find(chars, i, &[']', '(']).and_then(|middle| {
                    let end = find(chars, middle, &[')'])?;
                    let (name, target) = (&chars[i + 1..middle], &chars[middle + 2..end]);
                    let is_link = !name.is_empty()
                        && !target.is_empty()
                        && !name.contains(&'[')
                        && !target.iter().any(|c| c.is_whitespace() || *c == '(');
                    is_link.then_some((name, target, end))
                });
                if let Some((name, target, end)) = link {
                    let from = out.len();
                    read_inline(name, style.add_modifier(Modifier::UNDERLINED), out);
                    // The user sees where it leads.
                    let shown: String = out[from..].iter().map(|(c, _)| c).collect();
                    let target: String = target.iter().collect();
                    if shown != target {
                        out.extend(styled(&format!(" ({target})"), style.fg(Color::DarkGray)));
                    }
                    i = end + 1;
                    continue;
                }
            }
            _ => {}
        }
        out.push((chars[i], style));
        i += 1;
    }
}

/// The start of a block of code: its indent, its mark, and its language.
fn fence(line: &str) -> Option<(usize, &str, &str)> {
    let rest = line.trim_start();
    let c = rest.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let count = rest.chars().take_while(|x| *x == c).count();
    let language = rest[count..].trim();
    let is_fence = count >= 3 && !(c == '`' && language.contains('`'));
    is_fence.then(|| (line.len() - rest.len(), &rest[..count], language))
}

fn closes(line: &str, mark: &str) -> bool {
    let line = line.trim();
    line.starts_with(mark) && line.chars().all(|c| mark.starts_with(c))
}

/// Without the indent of the block around it, and with tabs as a terminal would show them.
fn code_line(line: &str, indent: usize) -> String {
    let spaces = line.bytes().take_while(|b| *b == b' ').count();
    line[spaces.min(indent)..].to_string()
}

/// The content of the last block of code.
pub(crate) fn last_code(text: &str) -> Option<String> {
    let mut last = None;
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if let Some((indent, mark, _)) = fence(line) {
            let mut code = String::new();
            for line in lines.by_ref().take_while(|line| !closes(line, mark)) {
                code.push_str(&code_line(line, indent));
                code.push('\n');
            }
            last = Some(code);
        }
    }
    last.filter(|code| !code.trim().is_empty())
}

/// The mark of a list item, as it is shown, and what follows it.
fn list_item(line: &str) -> Option<(String, &str)> {
    let rest = line.trim_start();
    let indent = &line[..line.len() - rest.len()];
    let (mark, text) = rest.split_once(' ')?;
    let digits = mark.strip_suffix(['.', ')']);
    let is_number =
        digits.is_some_and(|d| (1..=3).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit()));
    let mark = match mark {
        "-" | "*" | "+" => "•",
        _ if is_number => mark,
        _ => return None,
    };
    Some((format!("{indent}{mark} "), text.trim_start()))
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let level = line.bytes().take_while(|b| *b == b'#').count();
    let text = line[level..].strip_prefix(' ')?.trim();
    let without = text.trim_end_matches('#');
    // A mark at the end needs a space before it, unlike in `C#`.
    let text = if without.ends_with(' ') {
        without.trim_end()
    } else {
        text
    };
    ((1..=6).contains(&level) && !text.is_empty()).then_some((level, text))
}

fn is_rule(line: &str) -> bool {
    let marks: Vec<char> = line.chars().filter(|c| !c.is_whitespace()).collect();
    marks.len() >= 3 && ['-', '*', '_'].iter().any(|m| marks.iter().all(|c| c == m))
}

/// The cells of a row of a table, if it is one.
fn cells(line: &str) -> Option<Vec<String>> {
    let line = line.trim();
    let inner = line.strip_prefix('|')?;
    let mut cells = vec![String::new()];
    let mut in_code = false;
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                chars.next();
                cells.last_mut()?.push('|');
            }
            '|' if !in_code => cells.push(String::new()),
            _ => {
                in_code ^= c == '`';
                cells.last_mut()?.push(c);
            }
        }
    }
    if cells.last()?.trim().is_empty() {
        cells.pop();
    }
    Some(cells.iter().map(|cell| cell.trim().to_string()).collect())
}

/// Lays out a table that starts at the first line, and returns how many lines it has. `None` if
/// there is none, or if it does not fit.
fn table(lines: &[&str], width: usize, style: Style) -> Option<(Vec<Line<'static>>, usize)> {
    let head = cells(lines.first()?)?;
    let under = cells(lines.get(1)?)?;
    let is_under = |cell: &String| {
        let dashes = cell.trim_matches(':');
        !dashes.is_empty() && dashes.bytes().all(|b| b == b'-')
    };
    if head.len() != under.len() || !under.iter().all(is_under) {
        return None;
    }
    let is_right: Vec<bool> = under
        .iter()
        .map(|c| c.ends_with(':') && !c.starts_with(':'))
        .collect();
    let body: Vec<Vec<String>> = lines[2..].iter().map_while(|line| cells(line)).collect();
    let count = 2 + body.len();
    if body.iter().any(|row| row.len() > head.len()) {
        return None;
    }
    let bold = style.add_modifier(Modifier::BOLD);
    let mut rows = vec![head.iter().map(|c| inline(c, bold)).collect::<Vec<_>>()];
    rows.extend(
        body.iter()
            .map(|row| row.iter().map(|c| inline(c, style)).collect()),
    );
    let widths: Vec<usize> = (0..head.len())
        .map(|i| {
            let cells = rows.iter().filter_map(|row| row.get(i));
            cells.map(self::width).max().unwrap_or(0)
        })
        .collect();
    let total = widths.iter().sum::<usize>() + 2 * widths.len().saturating_sub(1);
    if total > width {
        return None;
    }
    let mut shown = Vec::new();
    for row in &rows {
        let mut line = Text::new();
        for (i, wide) in widths.iter().enumerate() {
            if i > 0 {
                line.extend(styled("  ", style));
            }
            let cell = row.get(i).cloned().unwrap_or_default();
            let space = styled(&" ".repeat(wide - self::width(&cell)), style);
            let parts = if is_right[i] {
                [space, cell]
            } else {
                [cell, space]
            };
            line.extend(parts.into_iter().flatten());
        }
        while line.last().is_some_and(|(c, _)| *c == ' ') {
            line.pop();
        }
        shown.push(to_line(&line));
        if shown.len() == 1 {
            shown.push(Line::styled("─".repeat(total), style.fg(Color::DarkGray)));
        }
    }
    Some((shown, count))
}

/// The rows of a reply, none of them wider than `width`.
pub(crate) fn rows(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    let width = width.max(1);
    let text = text.replace('\t', "    ");
    let lines: Vec<&str> = text.lines().collect();
    let gray = style.fg(Color::DarkGray);
    let none = Text::new();
    let mut rows = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some((indent, mark, language)) = fence(line) {
            let start = styled(&" ".repeat(indent + 2), style);
            while i < lines.len() && !closes(lines[i], mark) {
                let code = code_line(lines[i], indent);
                let color = match code.as_bytes().first() {
                    Some(b'+') if language == "diff" => Color::Green,
                    Some(b'-') if language == "diff" => Color::Red,
                    _ => CODE,
                };
                rows.extend(wrap(&start, &styled(&code, style.fg(color)), width, false));
                i += 1;
            }
            i += 1;
        } else if let Some((level, text)) = heading(line) {
            let mut style = style.add_modifier(Modifier::BOLD);
            if level == 1 {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            rows.extend(wrap(&none, &inline(text, style), width, false));
        } else if is_rule(line) {
            rows.push(Line::styled("─".repeat(width.min(40)), gray));
        } else if let Some((table, count)) = table(&lines[i - 1..], width, style) {
            rows.extend(table);
            i += count - 1;
        } else if let Some((start, text)) = list_item(line) {
            let text = inline(text, style);
            rows.extend(wrap(&styled(&start, style), &text, width, false));
        } else if let Some(text) = line.trim_start().strip_prefix('>') {
            let text = inline(text.trim_start(), style.add_modifier(Modifier::ITALIC));
            rows.extend(wrap(&styled("│ ", gray), &text, width, true));
        } else {
            let text = line.trim_start();
            let start = styled(&line[..line.len() - text.len()], style);
            rows.extend(wrap(&start, &inline(text, style), width, false));
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &str, width: usize) -> Vec<String> {
        let rows = rows(text, width, Style::default());
        rows.iter().map(|row| row.to_string()).collect()
    }

    /// The parts of a line that have this style.
    fn with(text: &str, fits: impl Fn(Style) -> bool) -> Vec<String> {
        let rows = rows(text, 200, Style::default());
        let spans = rows.into_iter().flat_map(|row| row.spans);
        spans
            .filter(|span| fits(span.style))
            .map(|span| span.content.into_owned())
            .collect()
    }

    fn bold(text: &str) -> Vec<String> {
        with(text, |s| s.add_modifier.contains(Modifier::BOLD))
    }

    fn code(text: &str) -> Vec<String> {
        with(text, |s| s.fg == Some(CODE))
    }

    #[test]
    fn common_markdown_is_laid_out() {
        let text = "# Plan\nRun `make **x**` and **wait `now`**, *really*.\n\n- one\n  * two\n10. ten\n---\n> said\n```rust\nlet a = **b;\n\tx\n```\nend";
        let shown = [
            "Plan",
            "Run make **x** and wait now, really.",
            "",
            "• one",
            "  • two",
            "10. ten",
            &"─".repeat(40),
            "│ said",
            "  let a = **b;",
            "      x",
            "end",
        ];
        assert_eq!(plain(text, 80), shown);
        assert_eq!(bold(text), ["Plan", "wait ", "now"]);
        assert_eq!(code(text), ["make **x**", "now", "let a = **b;", "    x"]);
        let italic = with(text, |s| s.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(italic, ["really", "said"]);
        assert_eq!(bold("***both***"), ["both"]);
    }

    #[test]
    fn what_is_not_markdown_stays_as_it_is() {
        for text in [
            "__init__.py and snake_case_name and _private",
            "src/**/*.rs, **/*.toml and *.md",
            "2 * 3 * 4, a*b*c, 5*6",
            "an open `tick and **stars",
            "#!/bin/sh and #42",
            "#hashtag",
            "-x and --flag",
            "[x] done, a[i](j k), f[0]()",
            "C:\\dir\\file",
            "a | b | c",
            "    indented",
            "1.5 seconds",
            "2026. was a year",
        ] {
            assert_eq!(plain(text, 80), [text]);
            assert!(bold(text).is_empty() && code(text).is_empty(), "{text}");
        }
        assert_eq!(plain("\\*as is\\* C#", 80), ["*as is* C#"]);
        assert_eq!(plain("## About C#", 80), ["About C#"]);
        assert_eq!(plain("``a ` b``", 80), ["a ` b"]);
    }

    #[test]
    fn links_show_where_they_lead() {
        let text = "See [the *docs*](https://a.b/c) or [x.rs](x.rs).";
        assert_eq!(plain(text, 80), ["See the docs (https://a.b/c) or x.rs."]);
    }

    #[test]
    fn long_lines_keep_their_indent() {
        let shown = plain("- one **two three** four\n> five six seven", 12);
        assert_eq!(
            shown,
            ["• one two ", "  three four", "│ five six ", "│ seven"]
        );
        // Everything is there, also in a very narrow window.
        for width in 1..30 {
            let text =
                "- a long `piece of code` with wide 世界 letters\n```\nabcdefghijklmnop\n```";
            let rows = rows(text, width, Style::default());
            let all: String = rows.iter().map(|row| row.to_string()).collect();
            let letters = |t: &str| t.replace([' ', '•', '-', '`', '\n'], "");
            assert_eq!(letters(&all), letters(text), "{width}");
            // A wide letter cannot get narrower.
            assert!(
                rows.iter().all(|row| row.width() <= width.max(2)),
                "{width}"
            );
        }
    }

    #[test]
    fn tables_are_aligned_if_they_fit() {
        let text = "| Name | Size |\n|:---|---:|\n| `a|b` | 1 |\n| longer |\n| 世 | 22 |\nafter";
        let shown = [
            "Name    Size",
            "────────────",
            "a|b        1",
            "longer",
            "世        22",
            "after",
        ];
        assert_eq!(plain(text, 40), shown);
        assert_eq!(plain("| a | b |\n|---|---|", 40), ["a  b", "────"]);
        assert!(plain(text, 10)[0].starts_with("| Name"));
        assert_eq!(plain("| not a table", 40), ["| not a table"]);
    }

    /// A reply is shown while it comes in, so it can end anywhere.
    #[test]
    fn a_part_of_a_reply_can_be_shown() {
        let text = "# A\n- **b** `c` [d](e) \\*\n\n| x | y |\n|---|---|\n| 1 | `2` |\n```sh\nf\n```\n***g*** 世";
        for (end, _) in text.char_indices() {
            rows(&text[..end], 20, Style::default());
            last_code(&text[..end]);
        }
        assert_eq!(code("```sh\nmake"), ["make"]);
    }
}
