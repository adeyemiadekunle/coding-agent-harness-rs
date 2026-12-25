use anyhow::{bail, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::time::Duration;

/// What a tool answered to a script.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VmToolOutput {
    pub is_error: bool,
    pub content: String,
}

/// A tool that a script found with `search_tools`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VmToolSearchHit {
    pub name: String,
    pub score: f64,
    pub signature: String,
    pub description: String,
    pub parameters: Value,
}

/// Host bridge trait allowing `CodeModeVm` to run identically on native OS
/// (with `std::thread::scope` and `Instant`) and browser WebAssembly (`wasm32`).
pub trait VmHost {
    fn call_tool(&mut self, name: &str, args: Value) -> Result<VmToolOutput>;

    fn call_tools_parallel(&mut self, specs: Vec<(String, Value)>) -> Vec<VmToolOutput> {
        specs
            .into_iter()
            .map(|(n, a)| match self.call_tool(&n, a) {
                Ok(out) => out,
                Err(e) => VmToolOutput {
                    is_error: true,
                    content: e.to_string(),
                },
            })
            .collect()
    }

    fn search_tools(&self, query: &str, limit: usize) -> Vec<VmToolSearchHit>;

    fn load_state(&self) -> BTreeMap<String, Value> {
        BTreeMap::new()
    }

    fn save_state(&mut self, _state: BTreeMap<String, Value>) {}

    fn elapsed_us(&self) -> u128 {
        0
    }

    fn is_timed_out(&self, _timeout: Duration) -> bool {
        false
    }
}

#[derive(Debug, Clone)]
pub struct VmLimits {
    pub max_steps: usize,
    pub max_tool_calls: usize,
    pub max_output_bytes: usize,
    pub timeout: Duration,
}

impl Default for VmLimits {
    fn default() -> Self {
        Self {
            max_steps: 50_000,
            max_tool_calls: 64,
            max_output_bytes: 16_384,
            timeout: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct VmExecutionReport {
    pub return_value: Value,
    pub logs: Vec<String>,
    /// Tool calls that returned an error, which the script may have ignored.
    #[serde(default)]
    pub failed_calls: Vec<String>,
    pub tool_calls_executed: usize,
    pub steps_executed: usize,
    pub elapsed_us: u128,
}

/// A note for the model about tool calls that failed, whether or not the script looked.
pub fn describe_failed_calls(failed: &[String]) -> Option<String> {
    const SHOWN: usize = 8;
    if failed.is_empty() {
        return None;
    }
    let mut text = format!("[{} tool call(s) failed]", failed.len());
    for call in failed.iter().take(SHOWN) {
        text.push_str(&format!("\n- {call}"));
    }
    if failed.len() > SHOWN {
        text.push_str(&format!("\n- and {} more", failed.len() - SHOWN));
    }
    Some(text)
}

/// Script-wide limits that `try/catch` must not be able to swallow: otherwise a script could keep
/// running after its fuel, time or memory budget is gone.
#[derive(Debug)]
struct VmAbort(String);

impl std::fmt::Display for VmAbort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for VmAbort {}

fn abort(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(VmAbort(msg.into()))
}

/// Syntactic nesting accepted by the recursive-descent parser, and evaluation depth accepted by
/// the tree walker. Both recurse on the host stack, so exceeding it would abort the process.
#[cfg(target_arch = "wasm32")]
const MAX_NESTING: usize = 64;
#[cfg(not(target_arch = "wasm32"))]
const MAX_NESTING: usize = 256;
#[cfg(target_arch = "wasm32")]
const MAX_EVAL_DEPTH: usize = 400;
#[cfg(not(target_arch = "wasm32"))]
const MAX_EVAL_DEPTH: usize = 4_000;
/// Longest run of same-level operators or postfix accesses (`a + b + c ...`), which also nests.
const MAX_CHAIN: usize = if MAX_EVAL_DEPTH < 1_000 { 300 } else { 2_000 };

/// Stack the host should provide when running scripts on a thread of its own.
pub const RECOMMENDED_STACK_BYTES: usize = 256 * 1024 * 1024;

/// Longest string a script can hold.
pub const MAX_STRING_BYTES: usize = 8 * 1024 * 1024;
const MAX_ARRAY_LEN: usize = 1_000_000;
/// Copying this many bytes costs one unit of fuel.
const BYTES_PER_STEP: usize = 32 * 1024;
const MAX_JSON_DEPTH: usize = 100;
const MAX_LOG_LINES: usize = 200;
const MAX_LOG_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
enum TemplatePart {
    Lit(String),
    Code(String),
}

#[derive(Debug, Clone, PartialEq)]
enum TokKind {
    Ident(String),
    Number(f64),
    Str(String),
    Template(Vec<TemplatePart>),
    Bool(bool),
    Null,
    KwLet,
    KwIf,
    KwElse,
    KwFor,
    KwOf,
    KwIn,
    KwWhile,
    KwBreak,
    KwContinue,
    KwReturn,
    KwFunction,
    KwTry,
    KwCatch,
    KwThrow,
    KwAwait,
    KwTypeof,
    KwInterface,
    KwType,
    KwAs,
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    DotDotDot,
    Dot,
    Comma,
    Colon,
    Semi,
    Question,
    Arrow,
    PlusPlus,
    MinusMinus,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    QuestionDot,
    Eq,
    EqEq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    AndAnd,
    OrOr,
    Nullish,
    Pipe,
    Amp,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Bang,
    RegexLit { pattern: String, flags: String },
    Eof,
}

#[derive(Debug, Clone)]
struct Tok {
    kind: TokKind,
    line: usize,
}

fn lex(src: &str) -> Result<Vec<Tok>> {
    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut toks = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'#' || (b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    line += 1;
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }

        if b == b'/'
            && i + 1 < bytes.len()
            && bytes[i + 1] != b'/'
            && bytes[i + 1] != b'*'
            && bytes[i + 1] != b'='
        {
            let can_be_regex = toks.last().is_none_or(|prev: &Tok| {
                matches!(
                    prev.kind,
                    TokKind::LParen
                        | TokKind::LBracket
                        | TokKind::LBrace
                        | TokKind::Comma
                        | TokKind::Colon
                        | TokKind::Semi
                        | TokKind::Question
                        | TokKind::Arrow
                        | TokKind::Eq
                        | TokKind::EqEq
                        | TokKind::NotEq
                        | TokKind::Lt
                        | TokKind::LtEq
                        | TokKind::Gt
                        | TokKind::GtEq
                        | TokKind::AndAnd
                        | TokKind::OrOr
                        | TokKind::Nullish
                        | TokKind::Plus
                        | TokKind::Minus
                        | TokKind::Star
                        | TokKind::Slash
                        | TokKind::Percent
                        | TokKind::Bang
                        | TokKind::KwReturn
                        | TokKind::KwThrow
                        | TokKind::KwAwait
                        | TokKind::KwTypeof
                )
            });
            if can_be_regex {
                let start_line = line;
                i += 1;
                let mut pattern = String::new();
                let mut in_class = false;
                let mut closed = false;
                while i < bytes.len() {
                    let ch = src[i..].chars().next().unwrap();
                    if ch == '\n' {
                        break;
                    }
                    if ch == '\\' {
                        i += 1;
                        if i < bytes.len() {
                            let esc = src[i..].chars().next().unwrap();
                            i += esc.len_utf8();
                            pattern.push('\\');
                            pattern.push(esc);
                        }
                        continue;
                    }
                    if ch == '[' {
                        in_class = true;
                    } else if ch == ']' {
                        in_class = false;
                    } else if ch == '/' && !in_class {
                        i += 1;
                        closed = true;
                        break;
                    }
                    i += ch.len_utf8();
                    pattern.push(ch);
                }
                if !closed {
                    bail!("line {start_line}: unterminated regex literal");
                }
                let mut flags = String::new();
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    flags.push(bytes[i] as char);
                    i += 1;
                }
                toks.push(Tok {
                    kind: TokKind::RegexLit { pattern, flags },
                    line: start_line,
                });
                continue;
            }
        }

        if b == b'"' || b == b'\'' || b == b'`' {
            let quote = b as char;
            let start_line = line;
            i += 1;
            let mut s = String::new();
            let mut parts = Vec::new();
            let mut closed = false;
            while i < bytes.len() {
                let ch = src[i..].chars().next().unwrap();
                if ch == '\n' {
                    line += 1;
                }
                if ch == quote {
                    i += 1;
                    closed = true;
                    break;
                }
                if ch == '\\' {
                    i = lex_escape(src, i + 1, &mut s, &mut line)?;
                } else if quote == '`' && src[i..].starts_with("${") {
                    let code_start = i + 2;
                    let Some(end) = find_interpolation_end(src, code_start, 0) else {
                        bail!("line {start_line}: unclosed template interpolation `${{...}}`");
                    };
                    if !s.is_empty() {
                        parts.push(TemplatePart::Lit(std::mem::take(&mut s)));
                    }
                    let code = &src[code_start..end];
                    line += code.matches('\n').count();
                    parts.push(TemplatePart::Code(code.to_string()));
                    i = end + 1;
                } else {
                    i += ch.len_utf8();
                    s.push(ch);
                }
            }
            if !closed {
                bail!("line {start_line}: unterminated string literal");
            }
            toks.push(Tok {
                kind: if quote == '`' {
                    if !s.is_empty() {
                        parts.push(TemplatePart::Lit(s));
                    }
                    TokKind::Template(parts)
                } else {
                    TokKind::Str(s)
                },
                line: start_line,
            });
            continue;
        }

        if b.is_ascii_digit() || (b == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let (num, end) = lex_number(src, i)
                .ok_or_else(|| anyhow::anyhow!("line {line}: invalid number literal"))?;
            i = end;
            toks.push(Tok {
                kind: TokKind::Number(num),
                line,
            });
            continue;
        }

        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            let ident = &src[start..i];
            // Reserved words are ordinary names after `.` and as object keys (`m.type`, `{ in: 1 }`).
            let after_dot = matches!(
                toks.last().map(|t| &t.kind),
                Some(TokKind::Dot | TokKind::QuestionDot)
            );
            let is_key = matches!(
                toks.last().map(|t| &t.kind),
                Some(TokKind::LBrace | TokKind::Comma)
            ) && src[i..].trim_start().starts_with(':');
            if after_dot || is_key {
                toks.push(Tok {
                    kind: TokKind::Ident(ident.to_string()),
                    line,
                });
                continue;
            }
            let kind = match ident {
                "let" | "const" | "var" => TokKind::KwLet,
                "if" => TokKind::KwIf,
                "else" => TokKind::KwElse,
                "for" => TokKind::KwFor,
                "of" => TokKind::KwOf,
                "in" => TokKind::KwIn,
                "while" => TokKind::KwWhile,
                "break" => TokKind::KwBreak,
                "continue" => TokKind::KwContinue,
                "return" => TokKind::KwReturn,
                "function" => TokKind::KwFunction,
                "try" => TokKind::KwTry,
                "catch" => TokKind::KwCatch,
                "throw" => TokKind::KwThrow,
                "await" => TokKind::KwAwait,
                "typeof" => TokKind::KwTypeof,
                "interface" if declares_ts_name(&src[i..]) => TokKind::KwInterface,
                "type" if declares_ts_name(&src[i..]) => TokKind::KwType,
                "as" => TokKind::KwAs,
                "true" => TokKind::Bool(true),
                "false" => TokKind::Bool(false),
                "null" | "undefined" => TokKind::Null,
                _ => TokKind::Ident(ident.to_string()),
            };
            toks.push(Tok { kind, line });
            continue;
        }

        let rem = &src[i..];
        let (kind, adv) = if rem.starts_with("===") {
            (TokKind::EqEq, 3)
        } else if rem.starts_with("!==") {
            (TokKind::NotEq, 3)
        } else if rem.starts_with("==") {
            (TokKind::EqEq, 2)
        } else if rem.starts_with("!=") {
            (TokKind::NotEq, 2)
        } else if rem.starts_with("<=") {
            (TokKind::LtEq, 2)
        } else if rem.starts_with(">=") {
            (TokKind::GtEq, 2)
        } else if rem.starts_with("&&") {
            (TokKind::AndAnd, 2)
        } else if rem.starts_with("||") {
            (TokKind::OrOr, 2)
        } else if rem.starts_with("??") {
            (TokKind::Nullish, 2)
        } else if rem.starts_with("=>") {
            (TokKind::Arrow, 2)
        } else if rem.starts_with("++") {
            (TokKind::PlusPlus, 2)
        } else if rem.starts_with("--") {
            (TokKind::MinusMinus, 2)
        } else if rem.starts_with("+=") {
            (TokKind::PlusEq, 2)
        } else if rem.starts_with("?.") {
            (TokKind::QuestionDot, 2)
        } else if rem.starts_with("...") {
            (TokKind::DotDotDot, 3)
        } else if rem.starts_with("-=") {
            (TokKind::MinusEq, 2)
        } else if rem.starts_with("*=") {
            (TokKind::StarEq, 2)
        } else if rem.starts_with("/=") {
            (TokKind::SlashEq, 2)
        } else {
            let k = match b {
                b'(' => TokKind::LParen,
                b')' => TokKind::RParen,
                b'{' => TokKind::LBrace,
                b'}' => TokKind::RBrace,
                b'[' => TokKind::LBracket,
                b']' => TokKind::RBracket,
                b'.' => TokKind::Dot,
                b',' => TokKind::Comma,
                b':' => TokKind::Colon,
                b';' => TokKind::Semi,
                b'?' => TokKind::Question,
                b'=' => TokKind::Eq,
                b'<' => TokKind::Lt,
                b'>' => TokKind::Gt,
                b'|' => TokKind::Pipe,
                b'&' => TokKind::Amp,
                b'+' => TokKind::Plus,
                b'-' => TokKind::Minus,
                b'*' => TokKind::Star,
                b'/' => TokKind::Slash,
                b'%' => TokKind::Percent,
                b'!' => TokKind::Bang,
                _ => bail!("line {line}: unexpected character '{}'", b as char),
            };
            (k, 1)
        };
        toks.push(Tok { kind, line });
        i += adv;
    }

    toks.push(Tok {
        kind: TokKind::Eof,
        line,
    });
    Ok(toks)
}

/// `type`/`interface` start a declaration only when a name follows; otherwise they are variables.
fn declares_ts_name(rest: &str) -> bool {
    let word: String = rest
        .trim_start_matches([' ', '\t'])
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$')
        .collect();
    word.starts_with(|c: char| !c.is_ascii_digit()) && !matches!(word.as_str(), "of" | "in" | "as")
}

/// Decodes the escape whose first character (after the backslash) is at `i`; returns the index
/// just past it.
fn lex_escape(src: &str, i: usize, out: &mut String, line: &mut usize) -> Result<usize> {
    let Some(esc) = src[i..].chars().next() else {
        return Ok(i);
    };
    let next = i + esc.len_utf8();
    let hex = |from: usize, len: usize| -> Option<u32> {
        let digits = src.get(from..from + len)?;
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(digits, 16).ok()
    };
    match esc {
        'n' => out.push('\n'),
        'r' => out.push('\r'),
        't' => out.push('\t'),
        'b' => out.push('\u{8}'),
        'f' => out.push('\u{c}'),
        'v' => out.push('\u{b}'),
        '0' => out.push('\0'),
        '\n' => *line += 1, // line continuation
        'x' => {
            let Some(code) = hex(next, 2) else {
                bail!("line {line}: invalid \\x escape in string");
            };
            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
            return Ok(next + 2);
        }
        'u' if src[next..].starts_with('{') => {
            let end = src[next..].find('}').map(|e| next + e);
            let code = end
                .and_then(|e| u32::from_str_radix(&src[next + 1..e], 16).ok())
                .and_then(char::from_u32);
            let (Some(end), Some(c)) = (end, code) else {
                bail!("line {line}: invalid \\u escape in string");
            };
            out.push(c);
            return Ok(end + 1);
        }
        'u' => {
            let Some(hi) = hex(next, 4) else {
                bail!("line {line}: invalid \\u escape in string");
            };
            let after = next + 4;
            if (0xD800..0xDC00).contains(&hi) && src[after..].starts_with("\\u") {
                if let Some(lo) = hex(after + 2, 4).filter(|lo| (0xDC00..0xE000).contains(lo)) {
                    let code = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                    out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                    return Ok(after + 6);
                }
            }
            out.push(char::from_u32(hi).unwrap_or('\u{fffd}'));
            return Ok(after);
        }
        other => out.push(other),
    }
    Ok(next)
}

fn lex_number(src: &str, start: usize) -> Option<(f64, usize)> {
    let bytes = src.as_bytes();
    let radix = match (bytes[start], bytes.get(start + 1)) {
        (b'0', Some(b'x' | b'X')) => 16,
        (b'0', Some(b'o' | b'O')) => 8,
        (b'0', Some(b'b' | b'B')) => 2,
        _ => 10,
    };
    let word_end = |mut i: usize| {
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        i
    };
    if radix != 10 {
        let end = word_end(start + 2);
        let digits = src[start + 2..end].replace('_', "");
        return Some((u64::from_str_radix(&digits, radix).ok()? as f64, end));
    }
    let digits = |mut i: usize| {
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
        i
    };
    let mut i = digits(start);
    if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_none_or(u8::is_ascii_digit) {
        i = digits(i + 1);
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(i + 1), Some(b'+' | b'-')));
        if bytes.get(i + 1 + sign).is_some_and(u8::is_ascii_digit) {
            i = digits(i + 1 + sign);
        }
    }
    if word_end(i) != i {
        return None; // e.g. `12px`
    }
    Some((src[start..i].replace('_', "").parse().ok()?, i))
}

/// Finds the `}` closing a `${` interpolation, skipping strings, regexes and nested templates.
fn find_interpolation_end(src: &str, start: usize, depth: usize) -> Option<usize> {
    if depth > 16 {
        return None;
    }
    let bytes = src.as_bytes();
    let mut i = start;
    let mut braces = 0usize;
    let mut prev = b'(';
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'"' | b'\'' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'`' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'`' {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
                        i = find_interpolation_end(src, i + 2, depth + 1)? + 1;
                    } else {
                        i += 1;
                    }
                }
            }
            b'/' if b"(,=:[!&|?{;+>".contains(&prev) => {
                let mut in_class = false;
                i += 1;
                while i < bytes.len() && (in_class || bytes[i] != b'/') {
                    match bytes[i] {
                        b'\\' => i += 1,
                        b'[' => in_class = true,
                        b']' => in_class = false,
                        _ => {}
                    }
                    i += 1;
                }
            }
            b'{' => braces += 1,
            b'}' if braces == 0 => return Some(i),
            b'}' => braces -= 1,
            _ => {}
        }
        if !b.is_ascii_whitespace() {
            prev = b;
        }
        i += 1;
    }
    None
}

#[derive(Debug, Clone)]
enum Pattern {
    Ident(String),
    Obj(Vec<(String, Param)>, Option<String>),
    /// `None` is a hole, as in `[, second]`.
    Arr(Vec<Option<Param>>, Option<String>),
}

/// A pattern with an optional default, as in parameters and destructuring.
#[derive(Debug, Clone)]
struct Param {
    pat: Pattern,
    default: Option<Expr>,
}

#[derive(Debug, Clone)]
struct Params {
    list: Vec<Param>,
    rest: Option<String>,
}

#[derive(Debug, Clone)]
enum Stmt {
    /// A statement and the line it starts on, for error messages.
    Line(usize, Box<Stmt>),
    Switch {
        value: Expr,
        /// `None` is `default`.
        cases: Vec<(Option<Expr>, Vec<Stmt>)>,
    },
    Block(Vec<Stmt>),
    Let(Vec<(Pattern, Expr)>),
    Noop,
    Expr(Expr),
    If {
        cond: Expr,
        then_br: Box<Stmt>,
        else_br: Option<Box<Stmt>>,
    },
    ForOf {
        pat: Pattern,
        iter: Expr,
        /// `for (const k in v)`: iterate keys/indices instead of values.
        keys_only: bool,
        body: Box<Stmt>,
    },
    ForC {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        step: Option<Expr>,
        body: Box<Stmt>,
    },
    While {
        cond: Expr,
        body: Box<Stmt>,
    },
    Return(Option<Expr>),
    Break,
    Continue,
    Throw(Expr),
    TryCatch {
        try_block: Box<Stmt>,
        catch: Option<(String, Box<Stmt>)>,
        finally_block: Option<Box<Stmt>>,
    },
    FnDecl {
        name: String,
        params: Rc<Params>,
        body: Rc<Vec<Stmt>>,
    },
}

#[derive(Debug, Clone)]
enum TemplateChunk {
    Lit(String),
    Interp(Expr),
}

#[derive(Debug, Clone)]
enum Expr {
    Null,
    Bool(bool),
    Number(f64),
    Str(String),
    Template(Vec<TemplateChunk>),
    Regex {
        pattern: String,
        case_insensitive: bool,
        global: bool,
        multiline: bool,
    },
    Ident(String),
    Array(Vec<ArrayElem>),
    Object(Vec<ObjEntry>),
    Lambda {
        params: Rc<Params>,
        body: Rc<Vec<Stmt>>,
    },
    Unary(TokKind, Box<Expr>),
    Binary(Box<Expr>, TokKind, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    Assign(Box<Expr>, AssignOp, Box<Expr>),
    Update {
        target: Box<Expr>,
        inc: bool,
    },
    Member(Box<Expr>, String),
    OptionalMember(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    OptionalIndex(Box<Expr>, Box<Expr>),
    New(String, Vec<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    OptionalCall(Box<Expr>, Vec<Expr>),
}

#[derive(Debug, Clone)]
enum ArrayElem {
    Single(Expr),
    Spread(Expr),
}

#[derive(Debug, Clone)]
enum ObjEntry {
    Kv(String, Expr),
    Computed(Expr, Expr),
    Spread(Expr),
}

#[derive(Debug, Clone, Copy)]
enum AssignOp {
    Set,
    Add,
    Sub,
    Mul,
    Div,
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn new(toks: Vec<Tok>, depth: usize) -> Self {
        Self {
            toks,
            pos: 0,
            depth,
        }
    }

    fn nested<T>(&mut self, parse: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.depth >= MAX_NESTING {
            bail!(
                "line {}: code is nested too deeply (limit {MAX_NESTING} levels)",
                self.peek().line
            );
        }
        self.depth += 1;
        let out = parse(self);
        self.depth -= 1;
        out
    }

    /// Counts one more link in a left-nested chain of operators or postfix accesses.
    fn link(&self, links: &mut usize) -> Result<()> {
        *links += 1;
        if *links > MAX_CHAIN {
            bail!(
                "line {}: expression is too long (limit {MAX_CHAIN} chained operators)",
                self.peek().line
            );
        }
        Ok(())
    }

    fn peek(&self) -> &Tok {
        self.toks
            .get(self.pos)
            .unwrap_or_else(|| self.toks.last().unwrap())
    }

    fn peek_next(&self) -> &Tok {
        self.toks
            .get(self.pos + 1)
            .unwrap_or_else(|| self.toks.last().unwrap())
    }

    fn bump(&mut self) -> Tok {
        let t = self.peek().clone();
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        t
    }

    fn eat(&mut self, kind: &TokKind) -> bool {
        if &self.peek().kind == kind {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, kind: &TokKind, msg: &str) -> Result<Tok> {
        if &self.peek().kind == kind {
            Ok(self.bump())
        } else {
            bail!(
                "line {}: expected {msg}, found {:?}",
                self.peek().line,
                self.peek().kind
            )
        }
    }

    fn expect_ident(&mut self, msg: &str) -> Result<String> {
        let t = self.bump();
        match t.kind {
            TokKind::Ident(s) => Ok(s),
            other => bail!("line {}: expected {msg}, found {other:?}", t.line),
        }
    }

    fn parse_program(&mut self) -> Result<Vec<Stmt>> {
        let mut stmts = Vec::new();
        while self.peek().kind != TokKind::Eof {
            if self.eat(&TokKind::Semi) {
                continue;
            }
            stmts.push(self.parse_stmt()?);
        }
        Ok(stmts)
    }

    fn parse_block(&mut self) -> Result<Stmt> {
        self.expect(&TokKind::LBrace, "`{`")?;
        let mut stmts = Vec::new();
        while self.peek().kind != TokKind::RBrace && self.peek().kind != TokKind::Eof {
            if self.eat(&TokKind::Semi) {
                continue;
            }
            stmts.push(self.parse_stmt()?);
        }
        self.expect(&TokKind::RBrace, "`}`")?;
        Ok(Stmt::Block(stmts))
    }

    /// What `if`, `for` and `while` run: a block, or one statement.
    fn parse_body(&mut self) -> Result<Stmt> {
        match self.peek().kind {
            TokKind::LBrace => self.parse_block(),
            TokKind::Semi => {
                self.bump();
                Ok(Stmt::Noop)
            }
            _ => self.parse_stmt(),
        }
    }

    fn parse_stmt(&mut self) -> Result<Stmt> {
        let line = self.peek().line;
        let stmt = self.nested(Self::parse_stmt_inner)?;
        Ok(match stmt {
            Stmt::Block(_) | Stmt::Noop | Stmt::FnDecl { .. } => stmt,
            other => Stmt::Line(line, Box::new(other)),
        })
    }

    fn at_ident(&self, name: &str) -> bool {
        matches!(&self.peek().kind, TokKind::Ident(s) if s == name)
    }

    fn parse_switch(&mut self) -> Result<Stmt> {
        self.bump(); // `switch`
        self.expect(&TokKind::LParen, "`(`")?;
        let value = self.parse_expr()?;
        self.expect(&TokKind::RParen, "`)`")?;
        self.expect(&TokKind::LBrace, "`{`")?;
        let mut cases: Vec<(Option<Expr>, Vec<Stmt>)> = Vec::new();
        while !self.eat(&TokKind::RBrace) {
            let is_default = self.at_ident("default") && self.peek_next().kind == TokKind::Colon;
            if is_default || self.at_ident("case") {
                self.bump();
                let test = if is_default {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                self.expect(&TokKind::Colon, "`:`")?;
                cases.push((test, Vec::new()));
            } else if let (Some((_, body)), false) =
                (cases.last_mut(), self.peek().kind == TokKind::Eof)
            {
                body.push(self.parse_stmt()?);
            } else {
                bail!(
                    "line {}: expected `case`, `default` or `}}` in `switch`",
                    self.peek().line
                );
            }
        }
        Ok(Stmt::Switch { value, cases })
    }

    /// Parses `(a, b = 1, { c }, ...rest)` and a return type.
    fn parse_params(&mut self) -> Result<Params> {
        self.expect(&TokKind::LParen, "`(`")?;
        let mut params = Params {
            list: Vec::new(),
            rest: None,
        };
        while self.peek().kind != TokKind::RParen && self.peek().kind != TokKind::Eof {
            if self.eat(&TokKind::DotDotDot) {
                params.rest = Some(self.expect_ident("rest parameter")?);
                if self.eat(&TokKind::Colon) {
                    self.skip_ts_type();
                }
            } else {
                params.list.push(self.parse_param()?);
            }
            if !self.eat(&TokKind::Comma) {
                break;
            }
        }
        self.expect(&TokKind::RParen, "`)`")?;
        if self.eat(&TokKind::Colon) {
            self.skip_ts_type();
        }
        Ok(params)
    }

    fn parse_param(&mut self) -> Result<Param> {
        let pat = self.nested(Self::parse_let_pattern)?;
        let _ = self.eat(&TokKind::Question);
        if self.eat(&TokKind::Colon) {
            self.skip_ts_type();
        }
        let default = if self.eat(&TokKind::Eq) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Param { pat, default })
    }

    fn parse_new(&mut self) -> Result<Expr> {
        self.bump(); // `new`
        let class = self.expect_ident("class name")?;
        if self.peek().kind == TokKind::Lt {
            let mut depth = 0usize;
            loop {
                match self.bump().kind {
                    TokKind::Lt => depth += 1,
                    TokKind::Gt => depth -= 1,
                    TokKind::Eof => break,
                    _ => {}
                }
                if depth == 0 {
                    break;
                }
            }
        }
        let mut args = Vec::new();
        if self.eat(&TokKind::LParen) {
            while self.peek().kind != TokKind::RParen && self.peek().kind != TokKind::Eof {
                args.push(self.parse_expr()?);
                if !self.eat(&TokKind::Comma) {
                    break;
                }
            }
            self.expect(&TokKind::RParen, "`)`")?;
        }
        Ok(Expr::New(class, args))
    }

    fn parse_stmt_inner(&mut self) -> Result<Stmt> {
        // Tools answer before the script goes on, so `async` changes nothing.
        if self.at_ident("async") && self.peek_next().kind == TokKind::KwFunction {
            self.bump();
        }
        if self.at_ident("switch") && self.peek_next().kind == TokKind::LParen {
            return self.parse_switch();
        }
        match &self.peek().kind {
            TokKind::LBrace => self.parse_block(),
            TokKind::KwInterface => {
                self.bump();
                let _ = self.expect_ident("interface name");
                if self.eat(&TokKind::Lt) {
                    let mut depth = 1usize;
                    while depth > 0 && self.peek().kind != TokKind::Eof {
                        match self.bump().kind {
                            TokKind::Lt => depth += 1,
                            TokKind::Gt => depth -= 1,
                            _ => {}
                        }
                    }
                }
                if self.eat(&TokKind::LBrace) {
                    let mut depth = 1usize;
                    while depth > 0 && self.peek().kind != TokKind::Eof {
                        match self.bump().kind {
                            TokKind::LBrace => depth += 1,
                            TokKind::RBrace => depth -= 1,
                            _ => {}
                        }
                    }
                }
                Ok(Stmt::Noop)
            }
            TokKind::KwType => {
                self.bump();
                let _ = self.expect_ident("type alias name");
                if self.eat(&TokKind::Eq) {
                    self.skip_ts_type();
                }
                self.eat(&TokKind::Semi);
                Ok(Stmt::Noop)
            }
            TokKind::KwLet => {
                self.bump();
                let mut declared = Vec::new();
                loop {
                    let pat = self.parse_let_pattern()?;
                    if self.eat(&TokKind::Colon) {
                        self.skip_ts_type();
                    }
                    let init = if self.eat(&TokKind::Eq) {
                        self.parse_expr()?
                    } else {
                        Expr::Null
                    };
                    declared.push((pat, init));
                    if !self.eat(&TokKind::Comma) {
                        break;
                    }
                }
                self.eat(&TokKind::Semi);
                Ok(Stmt::Let(declared))
            }
            TokKind::KwIf => {
                self.bump();
                let has_paren = self.eat(&TokKind::LParen);
                let cond = self.parse_expr()?;
                if has_paren {
                    self.expect(&TokKind::RParen, "`)`")?;
                }
                let then_br = Box::new(self.parse_body()?);
                let else_br = if self.eat(&TokKind::KwElse) {
                    Some(Box::new(self.parse_body()?))
                } else {
                    None
                };
                Ok(Stmt::If {
                    cond,
                    then_br,
                    else_br,
                })
            }
            TokKind::KwWhile => {
                self.bump();
                let has_paren = self.eat(&TokKind::LParen);
                let cond = self.parse_expr()?;
                if has_paren {
                    self.expect(&TokKind::RParen, "`)`")?;
                }
                let body = Box::new(self.parse_body()?);
                Ok(Stmt::While { cond, body })
            }
            TokKind::KwFor => self.parse_for(),
            TokKind::KwReturn => {
                self.bump();
                let val = if matches!(
                    self.peek().kind,
                    TokKind::Semi | TokKind::RBrace | TokKind::Eof
                ) {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                self.eat(&TokKind::Semi);
                Ok(Stmt::Return(val))
            }
            TokKind::KwBreak => {
                self.bump();
                self.eat(&TokKind::Semi);
                Ok(Stmt::Break)
            }
            TokKind::KwContinue => {
                self.bump();
                self.eat(&TokKind::Semi);
                Ok(Stmt::Continue)
            }
            TokKind::KwThrow => {
                self.bump();
                let expr = self.parse_expr()?;
                self.eat(&TokKind::Semi);
                Ok(Stmt::Throw(expr))
            }
            TokKind::KwTry => {
                self.bump();
                let try_block = Box::new(self.parse_block()?);
                let catch = if self.eat(&TokKind::KwCatch) {
                    let err_var = if self.eat(&TokKind::LParen) {
                        let v = self.expect_ident("catch variable")?;
                        if self.eat(&TokKind::Colon) {
                            self.skip_ts_type();
                        }
                        self.expect(&TokKind::RParen, "`)`")?;
                        v
                    } else {
                        "_err".to_string()
                    };
                    Some((err_var, Box::new(self.parse_block()?)))
                } else {
                    None
                };
                let finally_block = if self.eat(&TokKind::Ident("finally".into())) {
                    Some(Box::new(self.parse_block()?))
                } else {
                    None
                };
                if catch.is_none() && finally_block.is_none() {
                    bail!(
                        "line {}: expected `catch` or `finally` after `try` block",
                        self.peek().line
                    );
                }
                Ok(Stmt::TryCatch {
                    try_block,
                    catch,
                    finally_block,
                })
            }
            TokKind::KwFunction => {
                self.bump();
                let name = self.expect_ident("function name")?;
                let params = self.parse_params()?;
                let Stmt::Block(body) = self.parse_block()? else {
                    unreachable!();
                };
                Ok(Stmt::FnDecl {
                    name,
                    params: Rc::new(params),
                    body: Rc::new(body),
                })
            }
            _ => {
                let expr = self.parse_expr()?;
                self.eat(&TokKind::Semi);
                Ok(Stmt::Expr(expr))
            }
        }
    }

    fn parse_for(&mut self) -> Result<Stmt> {
        self.bump(); // `for`
        let has_paren = self.eat(&TokKind::LParen);

        // Check `for (let x of expr)` / `for (const [k, v] of expr)` / `for x in expr`
        let saved_pos = self.pos;
        let declares = self.eat(&TokKind::KwLet);
        if matches!(
            self.peek().kind,
            TokKind::Ident(_) | TokKind::LBrace | TokKind::LBracket
        ) {
            if let Ok(pat) = self.parse_let_pattern() {
                let is_in = self.peek().kind == TokKind::KwIn;
                if self.eat(&TokKind::KwOf) || self.eat(&TokKind::KwIn) {
                    let iter = self.parse_expr()?;
                    if has_paren {
                        self.expect(&TokKind::RParen, "`)`")?;
                    }
                    let body = Box::new(self.parse_body()?);
                    // `for (const k in v)` is JavaScript; the bare `for x in v` form walks values.
                    return Ok(Stmt::ForOf {
                        pat,
                        iter,
                        keys_only: is_in && declares && has_paren,
                        body,
                    });
                }
            }
        }
        self.pos = saved_pos;

        // C-style `for (init; cond; step) { ... }`
        let init = if self.eat(&TokKind::Semi) {
            None
        } else {
            let s = self.parse_stmt()?;
            Some(Box::new(s))
        };
        let cond = if self.eat(&TokKind::Semi) {
            None
        } else {
            let c = self.parse_expr()?;
            self.expect(&TokKind::Semi, "`;`")?;
            Some(c)
        };
        let step = if self.peek().kind == TokKind::RParen {
            None
        } else {
            Some(self.parse_expr()?)
        };
        if has_paren {
            self.expect(&TokKind::RParen, "`)`")?;
        }
        let body = Box::new(self.parse_body()?);
        Ok(Stmt::ForC {
            init,
            cond,
            step,
            body,
        })
    }

    fn parse_expr(&mut self) -> Result<Expr> {
        self.nested(Self::parse_assign)
    }

    fn parse_assign(&mut self) -> Result<Expr> {
        let lhs = self.parse_ternary()?;
        let op = match self.peek().kind {
            TokKind::Eq => Some(AssignOp::Set),
            TokKind::PlusEq => Some(AssignOp::Add),
            TokKind::MinusEq => Some(AssignOp::Sub),
            TokKind::StarEq => Some(AssignOp::Mul),
            TokKind::SlashEq => Some(AssignOp::Div),
            _ => None,
        };
        if let Some(op) = op {
            self.bump();
            let rhs = self.nested(Self::parse_assign)?;
            return Ok(Expr::Assign(Box::new(lhs), op, Box::new(rhs)));
        }
        Ok(lhs)
    }

    fn parse_ternary(&mut self) -> Result<Expr> {
        let cond = self.parse_nullish()?;
        if self.eat(&TokKind::Question) {
            let t = self.parse_expr()?;
            self.expect(&TokKind::Colon, "`:`")?;
            let f = self.nested(Self::parse_ternary)?;
            return Ok(Expr::Ternary(Box::new(cond), Box::new(t), Box::new(f)));
        }
        Ok(cond)
    }

    fn parse_nullish(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_or()?;
        let mut links = 0;
        while self.eat(&TokKind::Nullish) {
            let rhs = self.parse_or()?;
            self.link(&mut links)?;
            lhs = Expr::Binary(Box::new(lhs), TokKind::Nullish, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_and()?;
        let mut links = 0;
        while self.eat(&TokKind::OrOr) {
            let rhs = self.parse_and()?;
            self.link(&mut links)?;
            lhs = Expr::Binary(Box::new(lhs), TokKind::OrOr, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_eq()?;
        let mut links = 0;
        while self.eat(&TokKind::AndAnd) {
            let rhs = self.parse_eq()?;
            self.link(&mut links)?;
            lhs = Expr::Binary(Box::new(lhs), TokKind::AndAnd, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_eq(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_cmp()?;
        let mut links = 0;
        while matches!(self.peek().kind, TokKind::EqEq | TokKind::NotEq) {
            let op = self.bump().kind;
            let rhs = self.parse_cmp()?;
            self.link(&mut links)?;
            lhs = Expr::Binary(Box::new(lhs), op, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_cmp(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_add()?;
        let mut links = 0;
        while matches!(
            self.peek().kind,
            TokKind::Lt | TokKind::LtEq | TokKind::Gt | TokKind::GtEq
        ) {
            let op = self.bump().kind;
            let rhs = self.parse_add()?;
            self.link(&mut links)?;
            lhs = Expr::Binary(Box::new(lhs), op, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_mul()?;
        let mut links = 0;
        while matches!(self.peek().kind, TokKind::Plus | TokKind::Minus) {
            let op = self.bump().kind;
            let rhs = self.parse_mul()?;
            self.link(&mut links)?;
            lhs = Expr::Binary(Box::new(lhs), op, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_unary()?;
        let mut links = 0;
        while matches!(
            self.peek().kind,
            TokKind::Star | TokKind::Slash | TokKind::Percent
        ) {
            let op = self.bump().kind;
            let rhs = self.parse_unary()?;
            self.link(&mut links)?;
            lhs = Expr::Binary(Box::new(lhs), op, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        if self.eat(&TokKind::KwAwait) {
            return self.nested(Self::parse_unary);
        }
        if matches!(self.peek().kind, TokKind::PlusPlus | TokKind::MinusMinus) {
            let op = if self.bump().kind == TokKind::PlusPlus {
                AssignOp::Add
            } else {
                AssignOp::Sub
            };
            let target = self.nested(Self::parse_unary)?;
            return Ok(Expr::Assign(
                Box::new(target),
                op,
                Box::new(Expr::Number(1.0)),
            ));
        }
        if matches!(
            self.peek().kind,
            TokKind::Bang | TokKind::Minus | TokKind::Plus | TokKind::KwTypeof
        ) {
            let op = self.bump().kind;
            let rhs = self.nested(Self::parse_unary)?;
            return Ok(Expr::Unary(op, Box::new(rhs)));
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<Expr> {
        let mut expr = self.parse_primary()?;
        let mut links = 0;
        loop {
            self.link(&mut links)?;
            if self.eat(&TokKind::Dot) {
                let prop = self.expect_ident("property name")?;
                expr = Expr::Member(Box::new(expr), prop);
            } else if self.eat(&TokKind::QuestionDot) {
                if self.eat(&TokKind::LBracket) {
                    let idx = self.parse_expr()?;
                    self.expect(&TokKind::RBracket, "`]`")?;
                    expr = Expr::OptionalIndex(Box::new(expr), Box::new(idx));
                } else if self.eat(&TokKind::LParen) {
                    let mut args = Vec::new();
                    while self.peek().kind != TokKind::RParen && self.peek().kind != TokKind::Eof {
                        args.push(self.parse_expr()?);
                        if !self.eat(&TokKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&TokKind::RParen, "`)`")?;
                    expr = Expr::OptionalCall(Box::new(expr), args);
                } else {
                    let prop = self.expect_ident("property name")?;
                    expr = Expr::OptionalMember(Box::new(expr), prop);
                }
            } else if self.eat(&TokKind::LBracket) {
                let idx = self.parse_expr()?;
                self.expect(&TokKind::RBracket, "`]`")?;
                expr = Expr::Index(Box::new(expr), Box::new(idx));
            } else if self.eat(&TokKind::LParen) {
                let mut args = Vec::new();
                while self.peek().kind != TokKind::RParen && self.peek().kind != TokKind::Eof {
                    args.push(self.parse_expr()?);
                    if !self.eat(&TokKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokKind::RParen, "`)`")?;
                expr = Expr::Call(Box::new(expr), args);
            } else if self.eat(&TokKind::PlusPlus) {
                expr = Expr::Update {
                    target: Box::new(expr),
                    inc: true,
                };
            } else if self.eat(&TokKind::MinusMinus) {
                expr = Expr::Update {
                    target: Box::new(expr),
                    inc: false,
                };
            } else if self.eat(&TokKind::KwAs) {
                self.skip_ts_type();
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        if self.at_ident("async") {
            let starts_function = match &self.peek_next().kind {
                TokKind::KwFunction => true,
                TokKind::Ident(_) => {
                    self.toks.get(self.pos + 2).map(|t| &t.kind) == Some(&TokKind::Arrow)
                }
                TokKind::LParen => self.arrow_follows(self.pos + 1),
                _ => false,
            };
            if starts_function {
                self.bump();
            }
        }
        if self.at_ident("new") && matches!(self.peek_next().kind, TokKind::Ident(_)) {
            return self.parse_new();
        }

        // Single-param arrow function `x => ...`
        if let (TokKind::Ident(_), TokKind::Arrow) = (&self.peek().kind, &self.peek_next().kind) {
            let param = self.expect_ident("lambda param")?;
            self.bump(); // `=>`
            let param = Param {
                pat: Pattern::Ident(param),
                default: None,
            };
            return self.parse_lambda_body(Params {
                list: vec![param],
                rest: None,
            });
        }

        // Multi-param arrow function `(a, b) => ...`
        if self.peek().kind == TokKind::LParen {
            if let Some(params) = self.parse_arrow_params()? {
                return self.parse_lambda_body(params);
            }
        }

        let t = self.bump();
        match t.kind {
            TokKind::Null => Ok(Expr::Null),
            TokKind::Bool(b) => Ok(Expr::Bool(b)),
            TokKind::Number(n) => Ok(Expr::Number(n)),
            TokKind::Str(s) => Ok(Expr::Str(s)),
            TokKind::Template(parts) => self.parse_template(parts, t.line),
            TokKind::RegexLit { pattern, flags } => Ok(Expr::Regex {
                pattern,
                case_insensitive: flags.contains('i'),
                global: flags.contains('g'),
                multiline: flags.contains('m'),
            }),
            TokKind::KwFunction => {
                if matches!(self.peek().kind, TokKind::Ident(_)) {
                    self.bump();
                }
                let params = self.parse_params()?;
                let Stmt::Block(body) = self.parse_block()? else {
                    unreachable!();
                };
                Ok(Expr::Lambda {
                    params: Rc::new(params),
                    body: Rc::new(body),
                })
            }
            TokKind::Ident(s) => Ok(Expr::Ident(s)),
            TokKind::LParen => {
                let inner = self.parse_expr()?;
                self.expect(&TokKind::RParen, "`)`")?;
                Ok(inner)
            }
            TokKind::LBracket => {
                let mut items = Vec::new();
                while self.peek().kind != TokKind::RBracket && self.peek().kind != TokKind::Eof {
                    if self.eat(&TokKind::DotDotDot) {
                        items.push(ArrayElem::Spread(self.parse_expr()?));
                    } else {
                        items.push(ArrayElem::Single(self.parse_expr()?));
                    }
                    if !self.eat(&TokKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokKind::RBracket, "`]`")?;
                Ok(Expr::Array(items))
            }
            TokKind::LBrace => {
                let mut pairs = Vec::new();
                while self.peek().kind != TokKind::RBrace && self.peek().kind != TokKind::Eof {
                    if self.eat(&TokKind::DotDotDot) {
                        pairs.push(ObjEntry::Spread(self.parse_expr()?));
                        if !self.eat(&TokKind::Comma) {
                            break;
                        }
                        continue;
                    }
                    if self.eat(&TokKind::LBracket) {
                        let key = self.parse_expr()?;
                        self.expect(&TokKind::RBracket, "`]`")?;
                        self.expect(&TokKind::Colon, "`:`")?;
                        pairs.push(ObjEntry::Computed(key, self.parse_expr()?));
                        if !self.eat(&TokKind::Comma) {
                            break;
                        }
                        continue;
                    }
                    let key_tok = self.bump();
                    let key = match key_tok.kind {
                        TokKind::Ident(s) | TokKind::Str(s) => s,
                        TokKind::Number(n) => val_to_display(&VmVal::Num(n)),
                        other => bail!(
                            "line {}: expected object key, found {other:?}",
                            key_tok.line
                        ),
                    };
                    if self.eat(&TokKind::Colon) {
                        let val = self.parse_expr()?;
                        pairs.push(ObjEntry::Kv(key, val));
                    } else {
                        // Shorthand `{ a }`
                        pairs.push(ObjEntry::Kv(key.clone(), Expr::Ident(key)));
                    }
                    if !self.eat(&TokKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokKind::RBrace, "`}`")?;
                Ok(Expr::Object(pairs))
            }
            other => bail!("line {}: unexpected token in expression: {other:?}", t.line),
        }
    }

    fn parse_let_pattern(&mut self) -> Result<Pattern> {
        let mut rest = None;
        if self.eat(&TokKind::LBrace) {
            let mut fields = Vec::new();
            while self.peek().kind != TokKind::RBrace && self.peek().kind != TokKind::Eof {
                if self.eat(&TokKind::DotDotDot) {
                    rest = Some(self.expect_ident("rest binding")?);
                } else {
                    let key = self.expect_ident("destructured key")?;
                    let pat = if self.eat(&TokKind::Colon) {
                        self.nested(Self::parse_let_pattern)?
                    } else {
                        Pattern::Ident(key.clone())
                    };
                    let default = self.parse_default()?;
                    fields.push((key, Param { pat, default }));
                }
                if !self.eat(&TokKind::Comma) {
                    break;
                }
            }
            self.expect(&TokKind::RBrace, "`}`")?;
            Ok(Pattern::Obj(fields, rest))
        } else if self.eat(&TokKind::LBracket) {
            let mut items = Vec::new();
            while self.peek().kind != TokKind::RBracket && self.peek().kind != TokKind::Eof {
                if self.eat(&TokKind::Comma) {
                    items.push(None);
                    continue;
                }
                if self.eat(&TokKind::DotDotDot) {
                    rest = Some(self.expect_ident("rest binding")?);
                } else {
                    let pat = self.nested(Self::parse_let_pattern)?;
                    let default = self.parse_default()?;
                    items.push(Some(Param { pat, default }));
                }
                if !self.eat(&TokKind::Comma) {
                    break;
                }
            }
            self.expect(&TokKind::RBracket, "`]`")?;
            Ok(Pattern::Arr(items, rest))
        } else {
            Ok(Pattern::Ident(self.expect_ident("variable name")?))
        }
    }

    fn parse_default(&mut self) -> Result<Option<Expr>> {
        if self.eat(&TokKind::Eq) {
            return self.parse_expr().map(Some);
        }
        Ok(None)
    }

    fn skip_ts_type(&mut self) {
        let mut paren_depth = 0usize;
        let mut angle_depth = 0usize;
        let mut brace_depth = 0usize;
        let mut bracket_depth = 0usize;
        loop {
            match &self.peek().kind {
                TokKind::Eof => break,
                TokKind::Semi | TokKind::Eq | TokKind::Comma | TokKind::RBrace | TokKind::Arrow
                    if paren_depth == 0
                        && angle_depth == 0
                        && brace_depth == 0
                        && bracket_depth == 0 =>
                {
                    break;
                }
                TokKind::RParen
                    if paren_depth == 0
                        && angle_depth == 0
                        && brace_depth == 0
                        && bracket_depth == 0 =>
                {
                    break
                }
                TokKind::LParen => {
                    paren_depth += 1;
                    self.bump();
                }
                TokKind::RParen => {
                    paren_depth = paren_depth.saturating_sub(1);
                    self.bump();
                }
                TokKind::Lt => {
                    angle_depth += 1;
                    self.bump();
                }
                TokKind::Gt => {
                    if angle_depth > 0 {
                        angle_depth -= 1;
                        self.bump();
                    } else {
                        break;
                    }
                }
                TokKind::LBrace => {
                    brace_depth += 1;
                    self.bump();
                }
                TokKind::RBrace => {
                    brace_depth = brace_depth.saturating_sub(1);
                    self.bump();
                    if brace_depth == 0
                        && paren_depth == 0
                        && angle_depth == 0
                        && bracket_depth == 0
                        && !matches!(
                            self.peek().kind,
                            TokKind::Pipe | TokKind::Amp | TokKind::LBracket
                        )
                    {
                        break;
                    }
                }
                TokKind::LBracket => {
                    bracket_depth += 1;
                    self.bump();
                }
                TokKind::RBracket => {
                    bracket_depth = bracket_depth.saturating_sub(1);
                    self.bump();
                }
                _ => {
                    self.bump();
                }
            }
        }
    }

    /// Whether the parenthesis at `open` holds the parameters of an arrow function. Looking ahead
    /// instead of trying to parse keeps nested parentheses cheap.
    fn arrow_follows(&self, open: usize) -> bool {
        let mut depth = 0usize;
        for (i, tok) in self.toks.iter().enumerate().skip(open) {
            match tok.kind {
                TokKind::LParen => depth += 1,
                TokKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        return self.toks.get(i + 1).map(|t| &t.kind) == Some(&TokKind::Arrow);
                    }
                }
                _ => {}
            }
        }
        false
    }

    /// Parses the parameters and `=>` of an arrow function, if that is what comes next.
    fn parse_arrow_params(&mut self) -> Result<Option<Params>> {
        let saved = self.pos;
        if !self.arrow_follows(self.pos) {
            // `(a): number => a`, unless it is part of `b ? (a) : c`. A quick look at the tokens
            // decides whether these can be parameters with a return type.
            let mut depth = 0usize;
            let mut end = self.pos;
            loop {
                match self.toks.get(end).map(|t| &t.kind) {
                    Some(TokKind::LParen) => depth += 1,
                    Some(TokKind::RParen) => depth -= 1,
                    Some(TokKind::Eof) | None => return Ok(None),
                    _ => {}
                }
                end += 1;
                if depth == 0 {
                    break;
                }
            }
            if self.toks.get(end).map(|t| &t.kind) != Some(&TokKind::Colon) {
                return Ok(None);
            }
            self.pos = end + 1;
            self.skip_ts_type();
            let is_arrow = self.peek().kind == TokKind::Arrow;
            self.pos = saved;
            let next = &self.peek_next().kind;
            let can_be_params = matches!(
                next,
                TokKind::Ident(_)
                    | TokKind::RParen
                    | TokKind::LBrace
                    | TokKind::LBracket
                    | TokKind::DotDotDot
            );
            if !is_arrow || !can_be_params {
                return Ok(None);
            }
            // `a ? (b) : c => d` looks the same up to here; parameters win, as in TypeScript.
        }
        let params = self.parse_params()?;
        if !self.eat(&TokKind::Arrow) {
            self.pos = saved;
            return Ok(None);
        }
        Ok(Some(params))
    }

    fn parse_lambda_body(&mut self, params: Params) -> Result<Expr> {
        let body = if self.peek().kind == TokKind::LBrace {
            let Stmt::Block(stmts) = self.parse_block()? else {
                unreachable!();
            };
            stmts
        } else {
            let expr = self.parse_expr()?;
            vec![Stmt::Return(Some(expr))]
        };
        Ok(Expr::Lambda {
            params: Rc::new(params),
            body: Rc::new(body),
        })
    }

    fn parse_template(&self, parts: Vec<TemplatePart>, line: usize) -> Result<Expr> {
        let mut chunks = Vec::with_capacity(parts.len());
        for part in parts {
            chunks.push(match part {
                TemplatePart::Lit(s) => TemplateChunk::Lit(s),
                TemplatePart::Code(code) => {
                    let mut toks = lex(&code)?;
                    for t in &mut toks {
                        t.line += line - 1;
                    }
                    let mut sub = Parser::new(toks, self.depth);
                    let expr = sub.parse_expr()?;
                    if sub.peek().kind != TokKind::Eof {
                        bail!(
                            "line {}: unexpected token in template interpolation: {:?}",
                            sub.peek().line,
                            sub.peek().kind
                        );
                    }
                    TemplateChunk::Interp(expr)
                }
            });
        }
        Ok(Expr::Template(chunks))
    }
}

#[derive(Clone)]
enum VmVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Regex {
        pattern: String,
        case_insensitive: bool,
        global: bool,
        multiline: bool,
    },
    Arr(Rc<RefCell<Vec<VmVal>>>),
    Obj(Rc<RefCell<BTreeMap<String, VmVal>>>),
    Func {
        params: Rc<Params>,
        body: Rc<Vec<Stmt>>,
        env: Env,
    },
    Builtin(String),
    /// A thrown error. Behaves like its message, which it also has as `.message`.
    Error(String),
    Collection(Rc<RefCell<Collection>>),
    PromiseNamespace,
    ToolsNamespace,
    JsonNamespace,
    ObjectNamespace,
    MathNamespace,
    ArrayNamespace,
    ConsoleNamespace,
}

/// A `Map`, or a `Set`, whose keys are its values. Keeps insertion order.
#[derive(Default)]
struct Collection {
    is_set: bool,
    /// Removed entries leave a gap, so that `index` stays right.
    entries: Vec<Option<(VmVal, VmVal)>>,
    index: HashMap<String, usize>,
}

impl Collection {
    fn key(v: &VmVal) -> String {
        match v {
            VmVal::Arr(a) => format!("array {:p}", Rc::as_ptr(a)),
            VmVal::Obj(o) => format!("object {:p}", Rc::as_ptr(o)),
            VmVal::Collection(c) => format!("collection {:p}", Rc::as_ptr(c)),
            other => format!("{} {}", type_of(other), val_to_display(other)),
        }
    }

    fn get(&self, key: &VmVal) -> Option<&VmVal> {
        let at = *self.index.get(&Self::key(key))?;
        self.entries[at].as_ref().map(|(_, value)| value)
    }

    fn set(&mut self, key: VmVal, value: VmVal) -> Result<()> {
        let id = Self::key(&key);
        if let Some(at) = self.index.get(&id) {
            self.entries[*at] = Some((key, value));
            return Ok(());
        }
        check_array_len(self.entries.len() + 1)?;
        self.index.insert(id, self.entries.len());
        self.entries.push(Some((key, value)));
        Ok(())
    }

    fn remove(&mut self, key: &VmVal) -> bool {
        let Some(at) = self.index.remove(&Self::key(key)) else {
            return false;
        };
        self.entries[at] = None;
        true
    }

    /// What iterating yields: values of a set, `[key, value]` pairs of a map.
    fn items(&self) -> Vec<VmVal> {
        let entries = self.entries.iter().flatten().cloned();
        entries
            .map(|(k, v)| if self.is_set { v } else { array(vec![k, v]) })
            .collect()
    }
}

fn array(items: Vec<VmVal>) -> VmVal {
    VmVal::Arr(Rc::new(RefCell::new(items)))
}

/// The items `for...of`, spread, `Array.from`, `Set` and `Map` see, if `v` can be iterated.
fn iterate(v: &VmVal) -> Option<Vec<VmVal>> {
    match v {
        VmVal::Arr(a) => Some(a.borrow().clone()),
        VmVal::Collection(c) => Some(c.borrow().items()),
        VmVal::Str(s) => Some(s.chars().map(|c| VmVal::Str(c.to_string())).collect()),
        _ => None,
    }
}

#[derive(Clone)]
struct Scope {
    vars: BTreeMap<String, VmVal>,
    parent: Option<Env>,
}

type Env = Rc<RefCell<Scope>>;

fn new_env(parent: Option<Env>) -> Env {
    Rc::new(RefCell::new(Scope {
        vars: BTreeMap::new(),
        parent,
    }))
}

fn env_get(env: &Env, name: &str) -> Option<VmVal> {
    let mut cur = env.clone();
    loop {
        let next = {
            let scope = cur.borrow();
            if let Some(v) = scope.vars.get(name) {
                return Some(v.clone());
            }
            scope.parent.clone()?
        };
        cur = next;
    }
}

fn env_set(env: &Env, name: &str, val: VmVal) {
    let mut cur = Some(env.clone());
    while let Some(e) = cur {
        let contains = e.borrow().vars.contains_key(name);
        if contains {
            e.borrow_mut().vars.insert(name.to_string(), val);
            return;
        }
        let next = e.borrow().parent.clone();
        cur = next;
    }
    env.borrow_mut().vars.insert(name.to_string(), val);
}

enum Flow {
    None(VmVal),
    Return(VmVal),
    Break,
    Continue,
}

const MAX_CALL_DEPTH: usize = 64;

pub struct CodeModeVm<'a, H: VmHost> {
    host: &'a mut H,
    limits: VmLimits,
    steps: usize,
    tool_calls: usize,
    call_depth: usize,
    eval_depth: usize,
    logs: Vec<String>,
    log_bytes: usize,
    /// Where the script is, for error messages.
    line: usize,
    failed_calls: Vec<String>,
}

impl<'a, H: VmHost> CodeModeVm<'a, H> {
    pub fn execute(src: &str, host: &'a mut H, limits: VmLimits) -> Result<VmExecutionReport> {
        let toks = lex(src)?;
        let mut parser = Parser::new(toks, 0);
        let stmts = parser.parse_program()?;

        let global = new_env(None);
        let state_map = {
            let mut m = BTreeMap::new();
            for (k, v) in host.load_state() {
                m.insert(k, json_to_vm(&v));
            }
            Rc::new(RefCell::new(m))
        };
        {
            let mut g = global.borrow_mut();
            g.vars.insert("state".into(), VmVal::Obj(state_map.clone()));
            g.vars.insert("tools".into(), VmVal::ToolsNamespace);
            g.vars.insert("JSON".into(), VmVal::JsonNamespace);
            g.vars.insert("Object".into(), VmVal::ObjectNamespace);
            g.vars.insert("Math".into(), VmVal::MathNamespace);
            g.vars.insert("Array".into(), VmVal::ArrayNamespace);
            g.vars.insert("console".into(), VmVal::ConsoleNamespace);
            g.vars.insert("NaN".into(), VmVal::Num(f64::NAN));
            g.vars.insert("Infinity".into(), VmVal::Num(f64::INFINITY));
            g.vars.insert("Promise".into(), VmVal::PromiseNamespace);
            for b in [
                "call",
                "parallel",
                "search_tools",
                "print",
                "assert",
                "String",
                "Number",
                "parseInt",
                "parseFloat",
                "isNaN",
            ] {
                g.vars.insert(b.into(), VmVal::Builtin(b.into()));
            }
        }

        let mut vm = Self {
            host,
            limits,
            steps: 0,
            tool_calls: 0,
            call_depth: 0,
            eval_depth: 0,
            logs: Vec::new(),
            log_bytes: 0,
            line: 0,
            failed_calls: Vec::new(),
        };

        // What a script logged is often what explains its failure.
        let outcome = vm.run_program(&stmts, &global).map_err(|e| {
            let mut text = match vm.line {
                0 => e.to_string(),
                line => format!("line {line}: {e}"),
            };
            if !vm.logs.is_empty() {
                text.push_str(&format!("\n\nlogs:\n{}", vm.logs.join("\n")));
            }
            if let Some(failed) = describe_failed_calls(&vm.failed_calls) {
                text.push_str(&format!("\n\n{failed}"));
            }
            anyhow::anyhow!(text)
        });
        // Functions declared at the top level point back at this scope; break that cycle so the
        // script's values are freed.
        global.borrow_mut().vars.clear();
        let return_value =
            vm_to_json(&outcome?).map_err(|e| anyhow::anyhow!("cannot return this value: {e}"))?;

        // Persist updated `state` back to host VM state on successful execution.
        let mut out_state = BTreeMap::new();
        for (k, v) in state_map.borrow().iter() {
            let json = vm_to_json(v).map_err(|e| anyhow::anyhow!("cannot save state.{k}: {e}"))?;
            out_state.insert(k.clone(), json);
        }
        vm.host.save_state(out_state);

        let elapsed_us = vm.host.elapsed_us();
        Ok(VmExecutionReport {
            return_value,
            logs: vm.logs,
            failed_calls: vm.failed_calls,
            tool_calls_executed: vm.tool_calls,
            steps_executed: vm.steps,
            elapsed_us,
        })
    }

    fn run_program(&mut self, stmts: &[Stmt], global: &Env) -> Result<VmVal> {
        hoist_functions(stmts, global);
        let mut last = VmVal::Null;
        for st in stmts {
            match self.exec_stmt(st, global)? {
                Flow::Return(v) => return Ok(v),
                Flow::None(v) => last = v,
                Flow::Break | Flow::Continue => {}
            }
        }
        Ok(last)
    }

    /// Charges fuel for copying `v`, and rejects values too large to hold.
    fn charge(&mut self, v: &VmVal) -> Result<()> {
        let bytes = match v {
            VmVal::Str(s) => {
                if s.len() > MAX_STRING_BYTES {
                    return Err(abort(format!(
                        "CodeMode VM string exceeds {MAX_STRING_BYTES} bytes"
                    )));
                }
                s.len()
            }
            _ => 0,
        };
        self.steps = self.steps.saturating_add(bytes / BYTES_PER_STEP);
        Ok(())
    }

    /// Like `charge`, for a freshly built array whose elements were copied too.
    fn charge_new(&mut self, v: &VmVal) -> Result<()> {
        if let VmVal::Arr(arr) = v {
            let b = arr.borrow();
            check_array_len(b.len())?;
            let bytes: usize = b
                .iter()
                .map(|x| match x {
                    VmVal::Str(s) => 32 + s.len(),
                    _ => 32,
                })
                .sum();
            self.steps = self.steps.saturating_add(bytes / BYTES_PER_STEP);
            return Ok(());
        }
        self.charge(v)
    }

    fn tick(&mut self) -> Result<()> {
        self.steps += 1;
        if self.steps > self.limits.max_steps {
            return Err(abort(format!(
                "CodeMode VM fuel exhausted (exceeded {} AST steps)",
                self.limits.max_steps
            )));
        }
        if self.steps.is_multiple_of(256) && self.host.is_timed_out(self.limits.timeout) {
            return Err(abort(format!(
                "CodeMode VM timed out after {:?}",
                self.limits.timeout
            )));
        }
        Ok(())
    }

    fn enter(&mut self) -> Result<()> {
        self.tick()?;
        if self.eval_depth >= MAX_EVAL_DEPTH {
            bail!("CodeMode VM evaluation is nested too deeply");
        }
        self.eval_depth += 1;
        Ok(())
    }

    fn exec_stmt(&mut self, stmt: &Stmt, env: &Env) -> Result<Flow> {
        let stmt = match stmt {
            Stmt::Line(line, stmt) => {
                self.line = *line;
                stmt
            }
            stmt => stmt,
        };
        self.enter()?;
        let out = self.exec_stmt_inner(stmt, env);
        self.eval_depth -= 1;
        out
    }

    fn exec_stmt_inner(&mut self, stmt: &Stmt, env: &Env) -> Result<Flow> {
        match stmt {
            Stmt::Line(_, stmt) => self.exec_stmt(stmt, env),
            Stmt::Switch { value, cases } => {
                let value = self.eval_expr(value, env)?;
                let mut start = None;
                for (i, (test, _)) in cases.iter().enumerate() {
                    if let Some(test) = test {
                        if vals_equal(&value, &self.eval_expr(test, env)?) {
                            start = Some(i);
                            break;
                        }
                    }
                }
                let start = start.or_else(|| cases.iter().position(|(test, _)| test.is_none()));
                let inner = new_env(Some(env.clone()));
                for (_, body) in cases.iter().skip(start.unwrap_or(cases.len())) {
                    hoist_functions(body, &inner);
                    for stmt in body {
                        match self.exec_stmt(stmt, &inner)? {
                            Flow::None(_) => {}
                            Flow::Break => return Ok(Flow::None(VmVal::Null)),
                            other => return Ok(other),
                        }
                    }
                }
                Ok(Flow::None(VmVal::Null))
            }
            Stmt::Block(stmts) => {
                let inner = new_env(Some(env.clone()));
                hoist_functions(stmts, &inner);
                let mut last = VmVal::Null;
                for s in stmts {
                    match self.exec_stmt(s, &inner)? {
                        Flow::None(v) => last = v,
                        other => return Ok(other),
                    }
                }
                Ok(Flow::None(last))
            }
            Stmt::Noop => Ok(Flow::None(VmVal::Null)),
            Stmt::Let(declared) => {
                for (pat, expr) in declared {
                    let val = self.eval_expr(expr, env)?;
                    self.bind_pattern(pat, val, env)?;
                }
                Ok(Flow::None(VmVal::Null))
            }
            Stmt::Expr(expr) => {
                let v = self.eval_expr(expr, env)?;
                Ok(Flow::None(v))
            }
            Stmt::If {
                cond,
                then_br,
                else_br,
            } => {
                let c = self.eval_expr(cond, env)?;
                if is_truthy(&c) {
                    self.exec_stmt(then_br, env)
                } else if let Some(eb) = else_br {
                    self.exec_stmt(eb, env)
                } else {
                    Ok(Flow::None(VmVal::Null))
                }
            }
            Stmt::While { cond, body } => {
                loop {
                    let c = self.eval_expr(cond, env)?;
                    if !is_truthy(&c) {
                        break;
                    }
                    match self.exec_stmt(body, env)? {
                        Flow::Break => break,
                        Flow::Continue | Flow::None(_) => {}
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                    }
                }
                Ok(Flow::None(VmVal::Null))
            }
            Stmt::ForOf {
                pat,
                iter,
                keys_only,
                body,
            } => {
                let iter_val = self.eval_expr(iter, env)?;
                let items: Vec<VmVal> = match iter_val {
                    VmVal::Arr(arr) if *keys_only => (0..arr.borrow().len())
                        .map(|i| VmVal::Str(i.to_string()))
                        .collect(),
                    VmVal::Obj(obj) => obj.borrow().keys().cloned().map(VmVal::Str).collect(),
                    other => iterate(&other).unwrap_or_default(),
                };
                for item in items {
                    let loop_env = new_env(Some(env.clone()));
                    self.bind_pattern(pat, item, &loop_env)?;
                    match self.exec_stmt(body, &loop_env)? {
                        Flow::Break => break,
                        Flow::Continue | Flow::None(_) => {}
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                    }
                }
                Ok(Flow::None(VmVal::Null))
            }
            Stmt::ForC {
                init,
                cond,
                step,
                body,
            } => {
                let loop_env = new_env(Some(env.clone()));
                if let Some(i) = init {
                    self.exec_stmt(i, &loop_env)?;
                }
                loop {
                    if let Some(c) = cond {
                        let cv = self.eval_expr(c, &loop_env)?;
                        if !is_truthy(&cv) {
                            break;
                        }
                    }
                    match self.exec_stmt(body, &loop_env)? {
                        Flow::Break => break,
                        Flow::Continue | Flow::None(_) => {}
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                    }
                    if let Some(s) = step {
                        let _ = self.eval_expr(s, &loop_env)?;
                    }
                }
                Ok(Flow::None(VmVal::Null))
            }
            Stmt::Return(expr) => {
                let v = match expr {
                    Some(e) => self.eval_expr(e, env)?,
                    None => VmVal::Null,
                };
                Ok(Flow::Return(v))
            }
            Stmt::Break => Ok(Flow::Break),
            Stmt::Continue => Ok(Flow::Continue),
            Stmt::Throw(expr) => {
                let v = self.eval_expr(expr, env)?;
                bail!("{}", val_to_display(&v));
            }
            Stmt::TryCatch {
                try_block,
                catch,
                finally_block,
            } => {
                let mut result = self.exec_stmt(try_block, env);
                if let (Err(e), Some((err_var, catch_block))) = (&result, catch) {
                    if !e.is::<VmAbort>() {
                        let catch_env = new_env(Some(env.clone()));
                        catch_env
                            .borrow_mut()
                            .vars
                            .insert(err_var.clone(), VmVal::Error(e.to_string()));
                        result = self.exec_stmt(catch_block, &catch_env);
                    }
                }
                if let Some(fin) = finally_block {
                    let failed_at = self.line;
                    if !result.as_ref().is_err_and(|e| e.is::<VmAbort>()) {
                        match self.exec_stmt(fin, env)? {
                            Flow::None(_) => {}
                            other => return Ok(other),
                        }
                        self.line = failed_at;
                    }
                }
                result
            }
            Stmt::FnDecl { name, params, body } => {
                let func = VmVal::Func {
                    params: params.clone(),
                    body: body.clone(),
                    env: env.clone(),
                };
                env.borrow_mut().vars.insert(name.clone(), func);
                Ok(Flow::None(VmVal::Null))
            }
        }
    }

    fn eval_expr(&mut self, expr: &Expr, env: &Env) -> Result<VmVal> {
        self.enter()?;
        let out = self.eval_expr_inner(expr, env);
        self.eval_depth -= 1;
        let v = out?;
        match expr {
            Expr::Array(_) | Expr::Call(..) | Expr::OptionalCall(..) => self.charge_new(&v)?,
            _ => self.charge(&v)?,
        }
        Ok(v)
    }

    fn eval_expr_inner(&mut self, expr: &Expr, env: &Env) -> Result<VmVal> {
        match expr {
            Expr::Null => Ok(VmVal::Null),
            Expr::Bool(b) => Ok(VmVal::Bool(*b)),
            Expr::Number(n) => Ok(VmVal::Num(*n)),
            Expr::Str(s) => Ok(VmVal::Str(s.clone())),
            Expr::Template(chunks) => {
                let mut out = String::new();
                for ch in chunks {
                    match ch {
                        TemplateChunk::Lit(s) => out.push_str(s),
                        TemplateChunk::Interp(e) => {
                            let v = self.eval_expr(e, env)?;
                            out.push_str(&val_to_display(&v));
                            check_string_len(out.len())?;
                        }
                    }
                }
                Ok(VmVal::Str(out))
            }
            Expr::Regex {
                pattern,
                case_insensitive,
                global,
                multiline,
            } => Ok(VmVal::Regex {
                pattern: pattern.clone(),
                case_insensitive: *case_insensitive,
                global: *global,
                multiline: *multiline,
            }),
            Expr::Ident(name) => {
                env_get(env, name).ok_or_else(|| anyhow::anyhow!("{}", not_defined(name)))
            }
            Expr::Array(items) => {
                let mut vec = Vec::with_capacity(items.len());
                for it in items {
                    match it {
                        ArrayElem::Single(e) => vec.push(self.eval_expr(e, env)?),
                        ArrayElem::Spread(e) => {
                            let value = self.eval_expr(e, env)?;
                            match iterate(&value) {
                                Some(items) => {
                                    check_array_len(vec.len() + items.len())?;
                                    vec.extend(items);
                                }
                                None => vec.push(value),
                            }
                        }
                    }
                }
                Ok(VmVal::Arr(Rc::new(RefCell::new(vec))))
            }
            Expr::Object(pairs) => {
                let mut map = BTreeMap::new();
                for entry in pairs {
                    match entry {
                        ObjEntry::Kv(k, v) => {
                            map.insert(k.clone(), self.eval_expr(v, env)?);
                        }
                        ObjEntry::Computed(k, v) => {
                            let key = val_to_display(&self.eval_expr(k, env)?);
                            map.insert(key, self.eval_expr(v, env)?);
                        }
                        ObjEntry::Spread(e) => {
                            if let VmVal::Obj(src_map) = self.eval_expr(e, env)? {
                                for (k, v) in src_map.borrow().iter() {
                                    map.insert(k.clone(), v.clone());
                                }
                            }
                        }
                    }
                }
                Ok(VmVal::Obj(Rc::new(RefCell::new(map))))
            }
            Expr::Lambda { params, body } => Ok(VmVal::Func {
                params: params.clone(),
                body: body.clone(),
                env: env.clone(),
            }),
            Expr::Unary(op, inner) => {
                if let (TokKind::KwTypeof, Expr::Ident(name)) = (op, inner.as_ref()) {
                    if env_get(env, name).is_none() {
                        return Ok(VmVal::Str("undefined".into()));
                    }
                }
                let v = self.eval_expr(inner, env)?;
                match op {
                    TokKind::Bang => Ok(VmVal::Bool(!is_truthy(&v))),
                    TokKind::Minus => Ok(VmVal::Num(-as_num(&v))),
                    TokKind::Plus => Ok(VmVal::Num(as_num(&v))),
                    TokKind::KwTypeof => Ok(VmVal::Str(type_of(&v).into())),
                    _ => unreachable!(),
                }
            }
            Expr::Binary(lhs, op, rhs) => self.eval_binary(lhs, op, rhs, env),
            Expr::Ternary(cond, t, f) => {
                let c = self.eval_expr(cond, env)?;
                if is_truthy(&c) {
                    self.eval_expr(t, env)
                } else {
                    self.eval_expr(f, env)
                }
            }
            Expr::Assign(target, op, rhs) => {
                let rval = self.eval_expr(rhs, env)?;
                let (_, new_val) =
                    self.update_place(target, env, |cur| apply_assign_op(*op, cur, rval))?;
                Ok(new_val)
            }
            Expr::Update { target, inc } => {
                let delta = if *inc { 1.0 } else { -1.0 };
                let (old, _) =
                    self.update_place(target, env, |cur| VmVal::Num(as_num(&cur) + delta))?;
                Ok(VmVal::Num(as_num(&old)))
            }
            Expr::Member(obj_expr, prop) => {
                let obj = self.eval_expr(obj_expr, env)?;
                eval_member(&obj, prop)
            }
            Expr::OptionalMember(obj_expr, prop) => {
                let obj = self.eval_expr(obj_expr, env)?;
                if matches!(obj, VmVal::Null) {
                    Ok(VmVal::Null)
                } else {
                    eval_member(&obj, prop)
                }
            }
            Expr::OptionalIndex(obj_expr, idx_expr) => {
                let obj = self.eval_expr(obj_expr, env)?;
                if matches!(obj, VmVal::Null) {
                    return Ok(VmVal::Null);
                }
                let idx = self.eval_expr(idx_expr, env)?;
                eval_index(&obj, &idx)
            }
            Expr::Index(obj_expr, idx_expr) => {
                let obj = self.eval_expr(obj_expr, env)?;
                let idx = self.eval_expr(idx_expr, env)?;
                eval_index(&obj, &idx)
            }
            Expr::New(class, arg_exprs) => {
                let mut args = Vec::with_capacity(arg_exprs.len());
                for ae in arg_exprs {
                    args.push(self.eval_expr(ae, env)?);
                }
                self.construct(class, args)
            }
            Expr::Call(callee, arg_exprs) => self.eval_call(callee, arg_exprs, env),
            Expr::OptionalCall(callee, arg_exprs) => {
                let func_val = self.eval_expr(callee, env)?;
                if matches!(func_val, VmVal::Null) {
                    return Ok(VmVal::Null);
                }
                let mut args = Vec::with_capacity(arg_exprs.len());
                for ae in arg_exprs {
                    args.push(self.eval_expr(ae, env)?);
                }
                self.invoke_value(func_val, args)
            }
        }
    }

    /// Replaces the value stored at `target` with `f(current)`, returning `(old, new)`.
    fn update_place(
        &mut self,
        target: &Expr,
        env: &Env,
        f: impl FnOnce(VmVal) -> VmVal,
    ) -> Result<(VmVal, VmVal)> {
        let set_key = |map: &Rc<RefCell<BTreeMap<String, VmVal>>>, key: String, new: VmVal| {
            map.borrow_mut().insert(key, new);
        };
        match target {
            Expr::Ident(name) => {
                let old = env_get(env, name).unwrap_or(VmVal::Null);
                let new = f(old.clone());
                self.charge(&new)?;
                env_set(env, name, new.clone());
                Ok((old, new))
            }
            Expr::Member(obj_expr, prop) => {
                let VmVal::Obj(map) = self.eval_expr(obj_expr, env)? else {
                    bail!("cannot assign property '{prop}' on non-object");
                };
                let old = map.borrow().get(prop).cloned().unwrap_or(VmVal::Null);
                let new = f(old.clone());
                self.charge(&new)?;
                set_key(&map, prop.clone(), new.clone());
                Ok((old, new))
            }
            Expr::Index(arr_expr, idx_expr) => {
                let container = self.eval_expr(arr_expr, env)?;
                let idx = self.eval_expr(idx_expr, env)?;
                match container {
                    VmVal::Arr(arr) => {
                        let Some(i) = array_index(&idx) else {
                            bail!("invalid array index '{}'", val_to_display(&idx));
                        };
                        check_array_len(i.saturating_add(1))?;
                        let old = arr.borrow().get(i).cloned().unwrap_or(VmVal::Null);
                        let new = f(old.clone());
                        self.charge(&new)?;
                        let mut b = arr.borrow_mut();
                        if i >= b.len() {
                            b.resize(i + 1, VmVal::Null);
                        }
                        b[i] = new.clone();
                        Ok((old, new))
                    }
                    VmVal::Obj(map) => {
                        let key = val_to_display(&idx);
                        let old = map.borrow().get(&key).cloned().unwrap_or(VmVal::Null);
                        let new = f(old.clone());
                        self.charge(&new)?;
                        set_key(&map, key, new.clone());
                        Ok((old, new))
                    }
                    _ => bail!("cannot index-assign non-array/object"),
                }
            }
            _ => bail!("invalid assignment target"),
        }
    }

    fn eval_binary(
        &mut self,
        lhs_e: &Expr,
        op: &TokKind,
        rhs_e: &Expr,
        env: &Env,
    ) -> Result<VmVal> {
        if matches!(op, TokKind::AndAnd) {
            let l = self.eval_expr(lhs_e, env)?;
            return if is_truthy(&l) {
                self.eval_expr(rhs_e, env)
            } else {
                Ok(l)
            };
        }
        if matches!(op, TokKind::OrOr) {
            let l = self.eval_expr(lhs_e, env)?;
            return if is_truthy(&l) {
                Ok(l)
            } else {
                self.eval_expr(rhs_e, env)
            };
        }
        if matches!(op, TokKind::Nullish) {
            let l = self.eval_expr(lhs_e, env)?;
            return if matches!(l, VmVal::Null) {
                self.eval_expr(rhs_e, env)
            } else {
                Ok(l)
            };
        }

        let l = self.eval_expr(lhs_e, env)?;
        let r = self.eval_expr(rhs_e, env)?;
        Ok(match op {
            TokKind::Plus => add_vals(&l, &r),
            TokKind::Minus => VmVal::Num(as_num(&l) - as_num(&r)),
            TokKind::Star => VmVal::Num(as_num(&l) * as_num(&r)),
            TokKind::Slash => VmVal::Num(as_num(&l) / as_num(&r)),
            TokKind::Percent => VmVal::Num(as_num(&l) % as_num(&r)),
            TokKind::EqEq => VmVal::Bool(vals_equal(&l, &r)),
            TokKind::NotEq => VmVal::Bool(!vals_equal(&l, &r)),
            TokKind::Lt => VmVal::Bool(cmp_vals(&l, &r).is_some_and(|o| o.is_lt())),
            TokKind::LtEq => VmVal::Bool(cmp_vals(&l, &r).is_some_and(|o| o.is_le())),
            TokKind::Gt => VmVal::Bool(cmp_vals(&l, &r).is_some_and(|o| o.is_gt())),
            TokKind::GtEq => VmVal::Bool(cmp_vals(&l, &r).is_some_and(|o| o.is_ge())),
            _ => unreachable!(),
        })
    }

    fn eval_call(&mut self, callee: &Expr, arg_exprs: &[Expr], env: &Env) -> Result<VmVal> {
        if let Expr::OptionalMember(recv_expr, method) = callee {
            let recv = self.eval_expr(recv_expr, env)?;
            if matches!(recv, VmVal::Null) {
                return Ok(VmVal::Null);
            }
            let mut args = Vec::with_capacity(arg_exprs.len());
            for ae in arg_exprs {
                args.push(self.eval_expr(ae, env)?);
            }
            return self.eval_method_call(recv, method, args);
        }

        if let Expr::Member(recv_expr, method) = callee {
            // Models that think in Python write `tools.bash(command="ls")`. Tools take an object, so
            // this can only mean one thing.
            let named: Option<Vec<_>> = arg_exprs
                .iter()
                .map(|arg| match arg {
                    Expr::Assign(target, AssignOp::Set, value) => match &**target {
                        Expr::Ident(name) => Some((name, value)),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            if let Some(named) =
                named.filter(|n| !n.is_empty() && matches!(**recv_expr, Expr::Ident(_)))
            {
                if matches!(self.eval_expr(recv_expr, env)?, VmVal::ToolsNamespace) {
                    let mut fields = serde_json::Map::new();
                    for (name, value) in named {
                        fields.insert(name.clone(), vm_to_json(&self.eval_expr(value, env)?)?);
                    }
                    return self.invoke_host_tool(method, Value::Object(fields));
                }
            }
        }

        let mut args = Vec::with_capacity(arg_exprs.len());
        for ae in arg_exprs {
            args.push(self.eval_expr(ae, env)?);
        }

        if let Expr::Member(recv_expr, method) = callee {
            let recv = self.eval_expr(recv_expr, env)?;
            return self.eval_method_call(recv, method, args);
        }

        let func_val = self.eval_expr(callee, env)?;
        self.invoke_value(func_val, args)
    }

    fn invoke_value(&mut self, func_val: VmVal, args: Vec<VmVal>) -> Result<VmVal> {
        match func_val {
            VmVal::Func { params, body, env } => {
                if self.call_depth >= MAX_CALL_DEPTH {
                    bail!("CodeMode VM max call depth exceeded ({MAX_CALL_DEPTH})");
                }
                self.call_depth += 1;
                let fn_env = new_env(Some(env));
                hoist_functions(&body, &fn_env);
                let called_from = self.line;
                let mut result = self
                    .bind_params(&params, args, &fn_env)
                    .map(|()| VmVal::Null);
                for st in body.iter() {
                    if result.is_err() {
                        break;
                    }
                    match self.exec_stmt(st, &fn_env) {
                        Ok(Flow::Return(v)) => {
                            result = Ok(v);
                            break;
                        }
                        Ok(Flow::None(v)) => result = Ok(v),
                        Ok(Flow::Break | Flow::Continue) => {}
                        Err(e) => {
                            result = Err(e);
                            break;
                        }
                    }
                }
                self.call_depth -= 1;
                if result.is_ok() {
                    self.line = called_from;
                }
                result
            }
            VmVal::Builtin(name) => self.call_builtin(&name, args),
            _ => bail!("value is not callable"),
        }
    }

    fn bind_params(&mut self, params: &Params, args: Vec<VmVal>, env: &Env) -> Result<()> {
        let mut args = args.into_iter();
        for param in &params.list {
            self.bind_param(param, args.next().unwrap_or(VmVal::Null), env)?;
        }
        if let Some(rest) = &params.rest {
            env_declare(env, rest, array(args.collect()));
        }
        Ok(())
    }

    fn bind_param(&mut self, param: &Param, val: VmVal, env: &Env) -> Result<()> {
        let val = match (&param.default, val) {
            (Some(default), VmVal::Null) => self.eval_expr(default, env)?,
            (_, val) => val,
        };
        self.bind_pattern(&param.pat, val, env)
    }

    fn bind_pattern(&mut self, pat: &Pattern, val: VmVal, env: &Env) -> Result<()> {
        match pat {
            Pattern::Ident(name) => env_declare(env, name, val),
            Pattern::Obj(fields, rest) => {
                for (key, param) in fields {
                    let v = match &val {
                        VmVal::Null => VmVal::Null,
                        val => eval_member(val, key)?,
                    };
                    self.bind_param(param, v, env)?;
                }
                if let Some(rest) = rest {
                    let mut left: BTreeMap<_, _> = own_entries(&val).into_iter().collect();
                    left.retain(|key, _| !fields.iter().any(|(taken, _)| taken == key));
                    env_declare(env, rest, VmVal::Obj(Rc::new(RefCell::new(left))));
                }
            }
            Pattern::Arr(items, rest) => {
                let mut values = iterate(&val).unwrap_or_default().into_iter();
                for item in items {
                    let v = values.next().unwrap_or(VmVal::Null);
                    if let Some(param) = item {
                        self.bind_param(param, v, env)?;
                    }
                }
                if let Some(rest) = rest {
                    env_declare(env, rest, array(values.collect()));
                }
            }
        }
        Ok(())
    }

    fn construct(&mut self, class: &str, args: Vec<VmVal>) -> Result<VmVal> {
        let first = args.first();
        if class.ends_with("Error") {
            return Ok(VmVal::Error(first.map(val_to_display).unwrap_or_default()));
        }
        if class == "Array" {
            let len = first.map_or(Some(0), array_index);
            let len = len.ok_or_else(|| anyhow::anyhow!("invalid array length"))?;
            check_array_len(len)?;
            return Ok(array(vec![VmVal::Null; len]));
        }
        let is_set = class == "Set";
        if !is_set && class != "Map" {
            bail!("`new {class}()` is not available here; only Error, Set, Map and Array are");
        }
        let mut made = Collection {
            is_set,
            ..Default::default()
        };
        let items = match first {
            None | Some(VmVal::Null) => Vec::new(),
            Some(from) => iterate(from).ok_or_else(|| {
                anyhow::anyhow!("new {class}() needs an array or another {class}")
            })?,
        };
        for item in items {
            self.tick()?;
            if is_set {
                made.set(item.clone(), item)?;
            } else {
                let mut pair = iterate(&item).unwrap_or_default().into_iter();
                let key = pair.next().unwrap_or(VmVal::Null);
                made.set(key, pair.next().unwrap_or(VmVal::Null))?;
            }
        }
        Ok(VmVal::Collection(Rc::new(RefCell::new(made))))
    }

    fn call_collection_method(
        &mut self,
        coll: &Rc<RefCell<Collection>>,
        method: &str,
        args: Vec<VmVal>,
    ) -> Result<VmVal> {
        let is_set = coll.borrow().is_set;
        let mut args = args.into_iter();
        let first = args.next().unwrap_or(VmVal::Null);
        match method {
            "has" => Ok(VmVal::Bool(coll.borrow().get(&first).is_some())),
            "get" if !is_set => Ok(coll.borrow().get(&first).cloned().unwrap_or(VmVal::Null)),
            "add" if is_set => {
                coll.borrow_mut().set(first.clone(), first)?;
                Ok(VmVal::Collection(coll.clone()))
            }
            "set" if !is_set => {
                let value = args.next().unwrap_or(VmVal::Null);
                coll.borrow_mut().set(first, value)?;
                Ok(VmVal::Collection(coll.clone()))
            }
            "delete" => Ok(VmVal::Bool(coll.borrow_mut().remove(&first))),
            "clear" => {
                let mut c = coll.borrow_mut();
                c.entries.clear();
                c.index.clear();
                Ok(VmVal::Null)
            }
            "keys" | "values" | "entries" | "forEach" => {
                let entries: Vec<_> = coll.borrow().entries.iter().flatten().cloned().collect();
                if method == "forEach" {
                    for (k, v) in entries {
                        self.invoke_value(first.clone(), vec![v, k])?;
                    }
                    return Ok(VmVal::Null);
                }
                let items = entries.into_iter().map(|(k, v)| match method {
                    "keys" => k,
                    "values" => v,
                    _ => array(vec![k, v]),
                });
                Ok(array(items.collect()))
            }
            _ => bail!(
                "{} has no method '{method}'",
                if is_set { "Set" } else { "Map" }
            ),
        }
    }

    fn note_result(&mut self, name: &str, out: &VmToolOutput) {
        if out.is_error {
            let mut text: String = out.content.chars().take(300).collect();
            if text.len() < out.content.len() {
                text.push_str("...");
            }
            self.failed_calls
                .push(format!("{name}: {}", text.trim_end()));
        }
    }

    fn call_builtin(&mut self, name: &str, args: Vec<VmVal>) -> Result<VmVal> {
        match name {
            "print" | "console.log" => {
                let line = args
                    .iter()
                    .map(val_to_display)
                    .collect::<Vec<_>>()
                    .join(" ");
                if self.logs.len() < MAX_LOG_LINES && self.log_bytes + line.len() <= MAX_LOG_BYTES {
                    self.log_bytes += line.len();
                    self.logs.push(line);
                } else if self.log_bytes <= MAX_LOG_BYTES {
                    self.log_bytes = MAX_LOG_BYTES + 1;
                    self.logs.push("[further log output dropped]".into());
                }
                Ok(VmVal::Null)
            }
            "assert" => {
                let cond = args.first().map(is_truthy).unwrap_or(false);
                if !cond {
                    let msg = args
                        .get(1)
                        .map(val_to_display)
                        .unwrap_or_else(|| "assertion failed".into());
                    bail!("AssertionError: {msg}");
                }
                Ok(VmVal::Bool(true))
            }
            "String" => Ok(VmVal::Str(
                args.first().map(val_to_display).unwrap_or_default(),
            )),
            "Number" => Ok(VmVal::Num(args.first().map(as_num).unwrap_or(0.0))),
            "parseInt" => {
                let s = args.first().map(val_to_display).unwrap_or_default();
                let radix = args.get(1).map(as_num).unwrap_or(0.0) as u32;
                Ok(VmVal::Num(parse_int_prefix(&s, radix)))
            }
            "parseFloat" => {
                let s = args.first().map(val_to_display).unwrap_or_default();
                Ok(VmVal::Num(parse_float_prefix(&s)))
            }
            "isNaN" => {
                let n = args.first().map(as_num).unwrap_or(f64::NAN);
                Ok(VmVal::Bool(n.is_nan()))
            }
            "call" => {
                let tool_name = args
                    .first()
                    .map(val_to_display)
                    .ok_or_else(|| anyhow::anyhow!("call(tool_name, args) requires tool_name"))?;
                let tool_args = json_arg(args.get(1))?;
                self.invoke_host_tool(&tool_name, tool_args)
            }
            "search_tools" => {
                let query = args.first().map(val_to_display).unwrap_or_default();
                let limit = args.get(1).map(|v| as_num(v) as usize).unwrap_or(8);
                let hits = self.host.search_tools(&query, limit);
                let arr: Vec<VmVal> = hits
                    .into_iter()
                    .map(|h| {
                        let mut m = BTreeMap::new();
                        m.insert("name".into(), VmVal::Str(h.name));
                        m.insert("signature".into(), VmVal::Str(h.signature));
                        m.insert("description".into(), VmVal::Str(h.description));
                        VmVal::Obj(Rc::new(RefCell::new(m)))
                    })
                    .collect();
                Ok(VmVal::Arr(Rc::new(RefCell::new(arr))))
            }
            "parallel" => {
                let Some(VmVal::Arr(calls_arr)) = args.first() else {
                    bail!("parallel(calls) expects an array of {{ tool, args }} objects");
                };
                let specs: Vec<(String, Value)> = {
                    let b = calls_arr.borrow();
                    b.iter()
                        .map(|item| {
                            let j = vm_to_json(item)?;
                            let t = j
                                .get("tool")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let a = j.get("args").cloned().unwrap_or_else(|| json!({}));
                            Ok((t, a))
                        })
                        .collect::<Result<_>>()?
                };
                self.invoke_parallel_tools(specs)
            }
            _ => bail!("unknown builtin: {name}"),
        }
    }

    fn invoke_host_tool(&mut self, name: &str, args: Value) -> Result<VmVal> {
        self.tool_calls += 1;
        if self.tool_calls > self.limits.max_tool_calls {
            bail!(
                "CodeMode VM exceeded max tool calls ({})",
                self.limits.max_tool_calls
            );
        }
        let out = self.host.call_tool(name, args)?;
        self.note_result(name, &out);
        Ok(tool_output_to_vm(&out))
    }

    fn invoke_parallel_tools(&mut self, specs: Vec<(String, Value)>) -> Result<VmVal> {
        if self.tool_calls + specs.len() > self.limits.max_tool_calls {
            bail!(
                "CodeMode VM exceeded max tool calls ({})",
                self.limits.max_tool_calls
            );
        }
        self.tool_calls += specs.len();
        let names: Vec<String> = specs.iter().map(|(name, _)| name.clone()).collect();
        let outputs = self.host.call_tools_parallel(specs);
        for (name, out) in names.iter().zip(&outputs) {
            self.note_result(name, out);
        }
        let vals = outputs.iter().map(tool_output_to_vm).collect();
        Ok(VmVal::Arr(Rc::new(RefCell::new(vals))))
    }

    fn eval_method_call(&mut self, recv: VmVal, method: &str, args: Vec<VmVal>) -> Result<VmVal> {
        match recv {
            VmVal::ToolsNamespace => {
                let tool_args = json_arg(args.first())?;
                self.invoke_host_tool(method, tool_args)
            }
            VmVal::ConsoleNamespace => {
                if method == "log" || method == "warn" || method == "error" {
                    self.call_builtin("console.log", args)
                } else {
                    Ok(VmVal::Null)
                }
            }
            VmVal::JsonNamespace => match method {
                "parse" => {
                    let s = args.first().map(val_to_display).unwrap_or_default();
                    let v: Value = serde_json::from_str(&s)
                        .map_err(|e| anyhow::anyhow!("JSON.parse error: {e}"))?;
                    Ok(json_to_vm(&v))
                }
                "stringify" => {
                    let v = args.first().map_or(Ok(Value::Null), vm_to_json)?;
                    let pretty = args.get(2).is_some();
                    let s = if pretty {
                        serde_json::to_string_pretty(&v).unwrap_or_else(|_| "null".into())
                    } else {
                        serde_json::to_string(&v).unwrap_or_else(|_| "null".into())
                    };
                    Ok(VmVal::Str(s))
                }
                _ => bail!("unknown JSON method: {method}"),
            },
            VmVal::ObjectNamespace => match method {
                "keys" | "values" | "entries" => {
                    let entries = own_entries(args.first().unwrap_or(&VmVal::Null));
                    let items = entries
                        .into_iter()
                        .map(|(k, v)| match method {
                            "keys" => VmVal::Str(k),
                            "values" => v,
                            _ => VmVal::Arr(Rc::new(RefCell::new(vec![VmVal::Str(k), v]))),
                        })
                        .collect();
                    Ok(VmVal::Arr(Rc::new(RefCell::new(items))))
                }
                "assign" => {
                    let target = args.first().cloned().unwrap_or(VmVal::Null);
                    if let VmVal::Obj(ref t_map) = target {
                        for src in args.iter().skip(1) {
                            // Copied out first: the source may be the target itself.
                            let entries = own_entries(src);
                            t_map.borrow_mut().extend(entries);
                        }
                    }
                    Ok(target)
                }
                "fromEntries" => {
                    let mut map = BTreeMap::new();
                    if let Some(VmVal::Arr(pairs)) = args.first() {
                        for item in pairs.borrow().iter() {
                            if let VmVal::Arr(pair) = item {
                                let pb = pair.borrow();
                                if let Some(k) = pb.first() {
                                    let v = pb.get(1).cloned().unwrap_or(VmVal::Null);
                                    map.insert(val_to_display(k), v);
                                }
                            }
                        }
                    }
                    Ok(VmVal::Obj(Rc::new(RefCell::new(map))))
                }
                _ => bail!("unknown Object method: {method}"),
            },
            VmVal::MathNamespace => match method {
                "min" => Ok(VmVal::Num(
                    args.iter().map(as_num).fold(f64::INFINITY, f64::min),
                )),
                "max" => Ok(VmVal::Num(
                    args.iter().map(as_num).fold(f64::NEG_INFINITY, f64::max),
                )),
                "floor" => Ok(VmVal::Num(args.first().map(as_num).unwrap_or(0.0).floor())),
                "ceil" => Ok(VmVal::Num(args.first().map(as_num).unwrap_or(0.0).ceil())),
                "abs" => Ok(VmVal::Num(args.first().map(as_num).unwrap_or(0.0).abs())),
                "round" | "trunc" | "sqrt" | "sign" | "pow" => {
                    let n = args.first().map_or(f64::NAN, as_num);
                    Ok(VmVal::Num(match method {
                        // JavaScript rounds halves up, also below zero.
                        "round" => (n + 0.5).floor(),
                        "trunc" => n.trunc(),
                        "sqrt" => n.sqrt(),
                        "sign" if n == 0.0 || n.is_nan() => n,
                        "sign" => n.signum(),
                        _ => n.powf(args.get(1).map_or(f64::NAN, as_num)),
                    }))
                }
                _ => bail!("unknown Math method: {method}"),
            },
            VmVal::PromiseNamespace => {
                // Every call has already finished, so a promise is simply its value.
                let first = args.into_iter().next().unwrap_or(VmVal::Null);
                match method {
                    "resolve" => Ok(first),
                    "reject" => bail!("{}", val_to_display(&first)),
                    "all" => iterate(&first)
                        .map(array)
                        .ok_or_else(|| anyhow::anyhow!("Promise.all() needs an array")),
                    "allSettled" => {
                        let settled = iterate(&first).unwrap_or_default().into_iter().map(|v| {
                            let status = VmVal::Str("fulfilled".into());
                            let entry = [("status".to_string(), status), ("value".to_string(), v)];
                            VmVal::Obj(Rc::new(RefCell::new(entry.into_iter().collect())))
                        });
                        Ok(array(settled.collect()))
                    }
                    _ => bail!("Promise.{method} is not available; use Promise.all or parallel()"),
                }
            }
            VmVal::Error(message) => match method {
                "toString" => Ok(VmVal::Str(message)),
                _ => self.call_string_method(&message, method, args),
            },
            VmVal::Collection(coll) => self.call_collection_method(&coll, method, args),
            VmVal::ArrayNamespace => match method {
                "from" => {
                    let mut args = args.into_iter();
                    let source = args.next().unwrap_or(VmVal::Null);
                    let items = match iterate(&source) {
                        Some(items) => items,
                        None => {
                            // `{ length: n }`
                            let len = match &source {
                                VmVal::Obj(o) => o.borrow().get("length").and_then(array_index),
                                _ => None,
                            };
                            check_array_len(len.unwrap_or(0))?;
                            vec![VmVal::Null; len.unwrap_or(0)]
                        }
                    };
                    match args.next() {
                        Some(f) => self.eval_method_call(array(items), "map", vec![f]),
                        None => Ok(array(items)),
                    }
                }
                "of" => Ok(array(args)),
                "isArray" => Ok(VmVal::Bool(matches!(args.first(), Some(VmVal::Arr(_))))),
                _ => bail!("unknown Array method: {method}"),
            },
            VmVal::Regex {
                pattern,
                case_insensitive,
                multiline,
                ..
            } => {
                let re = compile_regex(&pattern, case_insensitive, multiline)?;
                let input = args.first().map(val_to_display).unwrap_or_default();
                match method {
                    "test" => Ok(VmVal::Bool(re.is_match(&input))),
                    "exec" => {
                        if let Some(caps) = re.captures(&input) {
                            Ok(regex_groups(&caps))
                        } else {
                            Ok(VmVal::Null)
                        }
                    }
                    _ => bail!("regex has no method '{method}'"),
                }
            }
            VmVal::Str(s) => self.call_string_method(&s, method, args),
            VmVal::Obj(ref map) => {
                // If object has a callable property, invoke it. The borrow must end first: the
                // function may modify the object it is stored on.
                let prop_val = map.borrow().get(method).cloned();
                if let Some(prop_val) = prop_val {
                    return self.invoke_value(prop_val, args);
                }
                // Auto-forward string methods to `.content` on ToolResult objects (`{ ok, is_error, content }`).
                let content = map.borrow().get("content").cloned();
                if let Some(VmVal::Str(content)) = content {
                    return self.call_string_method(&content, method, args);
                }
                bail!("object has no method '{method}'")
            }
            VmVal::Arr(arr) => match method {
                "push" => {
                    let mut b = arr.borrow_mut();
                    check_array_len(b.len() + args.len())?;
                    b.extend(args);
                    Ok(VmVal::Num(b.len() as f64))
                }
                "pop" => Ok(arr.borrow_mut().pop().unwrap_or(VmVal::Null)),
                "join" => {
                    let sep = args
                        .first()
                        .map(val_to_display)
                        .unwrap_or_else(|| ",".into());
                    let mut joined = String::new();
                    for (i, item) in arr.borrow().iter().enumerate() {
                        if i > 0 {
                            joined.push_str(&sep);
                        }
                        match item {
                            VmVal::Null => {}
                            VmVal::Str(s) => joined.push_str(s),
                            other => joined.push_str(&val_to_display(other)),
                        }
                        check_string_len(joined.len())?;
                    }
                    Ok(VmVal::Str(joined))
                }
                "slice" => {
                    let b = arr.borrow();
                    let len = b.len() as isize;
                    let s = norm_slice_idx(args.first().map(as_num).unwrap_or(0.0) as isize, len);
                    let e =
                        norm_slice_idx(args.get(1).map(as_num).unwrap_or(len as f64) as isize, len);
                    let sliced = if s < e { b[s..e].to_vec() } else { Vec::new() };
                    Ok(VmVal::Arr(Rc::new(RefCell::new(sliced))))
                }
                "includes" => {
                    let target = args.first().cloned().unwrap_or(VmVal::Null);
                    let found = arr.borrow().iter().any(|x| vals_equal(x, &target));
                    Ok(VmVal::Bool(found))
                }
                "indexOf" => {
                    let target = args.first().cloned().unwrap_or(VmVal::Null);
                    let pos = arr
                        .borrow()
                        .iter()
                        .position(|x| vals_equal(x, &target))
                        .map(|i| i as f64)
                        .unwrap_or(-1.0);
                    Ok(VmVal::Num(pos))
                }
                "flat" => {
                    let mut out = Vec::new();
                    for item in arr.borrow().iter() {
                        match item {
                            VmVal::Arr(inner) => {
                                check_array_len(out.len() + inner.borrow().len())?;
                                out.extend(inner.borrow().iter().cloned());
                            }
                            other => out.push(other.clone()),
                        }
                    }
                    Ok(VmVal::Arr(Rc::new(RefCell::new(out))))
                }
                "map" => {
                    let func = args.first().cloned().unwrap_or(VmVal::Null);
                    let items = arr.borrow().clone();
                    let mut out = Vec::with_capacity(items.len());
                    for (i, item) in items.into_iter().enumerate() {
                        out.push(
                            self.invoke_value(func.clone(), vec![item, VmVal::Num(i as f64)])?,
                        );
                    }
                    Ok(VmVal::Arr(Rc::new(RefCell::new(out))))
                }
                "filter" => {
                    let func = args.first().cloned().unwrap_or(VmVal::Null);
                    let items = arr.borrow().clone();
                    let mut out = Vec::new();
                    for (i, item) in items.into_iter().enumerate() {
                        let keep = self
                            .invoke_value(func.clone(), vec![item.clone(), VmVal::Num(i as f64)])?;
                        if is_truthy(&keep) {
                            out.push(item);
                        }
                    }
                    Ok(VmVal::Arr(Rc::new(RefCell::new(out))))
                }
                "find" | "findIndex" => {
                    let func = args.first().cloned().unwrap_or(VmVal::Null);
                    let items = arr.borrow().clone();
                    let index = method == "findIndex";
                    for (i, item) in items.into_iter().enumerate() {
                        let at = VmVal::Num(i as f64);
                        let keep =
                            self.invoke_value(func.clone(), vec![item.clone(), at.clone()])?;
                        if is_truthy(&keep) {
                            return Ok(if index { at } else { item });
                        }
                    }
                    Ok(if index { VmVal::Num(-1.0) } else { VmVal::Null })
                }
                "flatMap" => {
                    let mapped = self.eval_method_call(VmVal::Arr(arr), "map", args)?;
                    self.eval_method_call(mapped, "flat", Vec::new())
                }
                "entries" | "keys" | "values" => {
                    let items = arr.borrow().clone().into_iter().enumerate();
                    let items = items.map(|(i, v)| match method {
                        "keys" => VmVal::Num(i as f64),
                        "values" => v,
                        _ => array(vec![VmVal::Num(i as f64), v]),
                    });
                    Ok(array(items.collect()))
                }
                "at" => {
                    let b = arr.borrow();
                    let i = args.first().map_or(0.0, as_num);
                    let i = if i < 0.0 { i + b.len() as f64 } else { i };
                    let at = array_index(&VmVal::Num(i.trunc()));
                    Ok(at.and_then(|i| b.get(i).cloned()).unwrap_or(VmVal::Null))
                }
                "shift" => {
                    let mut b = arr.borrow_mut();
                    Ok(if b.is_empty() {
                        VmVal::Null
                    } else {
                        b.remove(0)
                    })
                }
                "unshift" => {
                    let mut b = arr.borrow_mut();
                    check_array_len(b.len() + args.len())?;
                    b.splice(0..0, args);
                    Ok(VmVal::Num(b.len() as f64))
                }
                "splice" => {
                    let mut b = arr.borrow_mut();
                    let len = b.len();
                    let start = args.first().map_or(0.0, as_num) as isize;
                    let start = norm_slice_idx(start, len as isize);
                    let count = args.get(1).map_or(f64::INFINITY, as_num).max(0.0) as usize;
                    let end = start.saturating_add(count).min(len);
                    check_array_len(len + args.len())?;
                    let removed = b.splice(start..end, args.into_iter().skip(2));
                    let removed = removed.collect();
                    drop(b);
                    Ok(array(removed))
                }
                "some" => {
                    let func = args.first().cloned().unwrap_or(VmVal::Null);
                    let items = arr.borrow().clone();
                    for (i, item) in items.into_iter().enumerate() {
                        let keep =
                            self.invoke_value(func.clone(), vec![item, VmVal::Num(i as f64)])?;
                        if is_truthy(&keep) {
                            return Ok(VmVal::Bool(true));
                        }
                    }
                    Ok(VmVal::Bool(false))
                }
                "every" => {
                    let func = args.first().cloned().unwrap_or(VmVal::Null);
                    let items = arr.borrow().clone();
                    for (i, item) in items.into_iter().enumerate() {
                        let keep =
                            self.invoke_value(func.clone(), vec![item, VmVal::Num(i as f64)])?;
                        if !is_truthy(&keep) {
                            return Ok(VmVal::Bool(false));
                        }
                    }
                    Ok(VmVal::Bool(true))
                }
                "reduce" => {
                    let func = args.first().cloned().unwrap_or(VmVal::Null);
                    let items = arr.borrow().clone();
                    let mut iter = items.into_iter().enumerate();
                    let mut acc = if args.len() > 1 {
                        args[1].clone()
                    } else if let Some((_, first)) = iter.next() {
                        first
                    } else {
                        bail!("reduce of empty array with no initial value");
                    };
                    for (i, item) in iter {
                        acc =
                            self.invoke_value(func.clone(), vec![acc, item, VmVal::Num(i as f64)])?;
                    }
                    Ok(acc)
                }
                "reverse" => {
                    arr.borrow_mut().reverse();
                    Ok(VmVal::Arr(arr.clone()))
                }
                "sort" => {
                    let mut items = arr.borrow().clone();
                    if let Some(cmp_fn) = args.first().cloned() {
                        // Insertion sort so comparator errors propagate cleanly.
                        for i in 1..items.len() {
                            let mut j = i;
                            while j > 0 {
                                let ord = self.invoke_value(
                                    cmp_fn.clone(),
                                    vec![items[j - 1].clone(), items[j].clone()],
                                )?;
                                if as_num(&ord) > 0.0 {
                                    items.swap(j - 1, j);
                                    j -= 1;
                                } else {
                                    break;
                                }
                            }
                        }
                    } else {
                        items.sort_by_key(val_to_display);
                    }
                    *arr.borrow_mut() = items;
                    Ok(VmVal::Arr(arr.clone()))
                }
                "forEach" => {
                    let cb = args
                        .first()
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("forEach() requires a callback"))?;
                    let items = arr.borrow().clone();
                    for (idx, item) in items.into_iter().enumerate() {
                        self.invoke_value(
                            cb.clone(),
                            vec![item, VmVal::Num(idx as f64), VmVal::Arr(arr.clone())],
                        )?;
                    }
                    Ok(VmVal::Null)
                }
                "concat" => {
                    let mut out = arr.borrow().clone();
                    for a in args {
                        match a {
                            VmVal::Arr(other) => out.extend(other.borrow().iter().cloned()),
                            other => out.push(other),
                        }
                    }
                    Ok(VmVal::Arr(Rc::new(RefCell::new(out))))
                }
                _ => bail!("array has no method '{method}'"),
            },
            other => bail!("cannot call method '{method}' on {}", type_of(&other)),
        }
    }

    /// String methods, plus `replace`/`replaceAll` with a callback, which has to run script code.
    fn call_string_method(&mut self, s: &str, method: &str, args: Vec<VmVal>) -> Result<VmVal> {
        let callback = matches!(args.get(1), Some(VmVal::Func { .. } | VmVal::Builtin(_)));
        if !(callback && matches!(method, "replace" | "replaceAll")) {
            return eval_string_method(s, method, &args);
        }
        let (re, all) = replace_pattern(args.first(), method == "replaceAll")?;
        let mut out = String::new();
        let mut last = 0;
        for caps in re.captures_iter(s).take(if all { usize::MAX } else { 1 }) {
            let m = caps.get(0).unwrap();
            let mut fn_args: Vec<VmVal> = caps
                .iter()
                .map(|g| g.map_or(VmVal::Null, |g| VmVal::Str(g.as_str().to_string())))
                .collect();
            fn_args.push(VmVal::Num(s[..m.start()].chars().count() as f64));
            let rep = self.invoke_value(args[1].clone(), fn_args)?;
            out.push_str(&s[last..m.start()]);
            out.push_str(&val_to_display(&rep));
            check_string_len(out.len())?;
            last = m.end();
        }
        out.push_str(&s[last..]);
        Ok(VmVal::Str(out))
    }
}

/// Function declarations are callable before the line that declares them, as in JavaScript.
fn hoist_functions(stmts: &[Stmt], env: &Env) {
    for st in stmts {
        if let Stmt::FnDecl { name, params, body } = st {
            let func = VmVal::Func {
                params: params.clone(),
                body: body.clone(),
                env: env.clone(),
            };
            env.borrow_mut().vars.insert(name.clone(), func);
        }
    }
}

fn check_string_len(len: usize) -> Result<()> {
    if len > MAX_STRING_BYTES {
        return Err(abort(format!(
            "CodeMode VM string exceeds {MAX_STRING_BYTES} bytes"
        )));
    }
    Ok(())
}

fn check_array_len(len: usize) -> Result<()> {
    if len > MAX_ARRAY_LEN {
        return Err(abort(format!(
            "CodeMode VM array exceeds {MAX_ARRAY_LEN} elements"
        )));
    }
    Ok(())
}

fn array_index(idx: &VmVal) -> Option<usize> {
    let n = as_num(idx);
    (n >= 0.0 && n.fract() == 0.0 && n.is_finite()).then_some(n as usize)
}

fn json_arg(v: Option<&VmVal>) -> Result<Value> {
    v.map_or_else(|| Ok(json!({})), vm_to_json)
}

fn own_entries(v: &VmVal) -> Vec<(String, VmVal)> {
    match v {
        VmVal::Obj(m) => m
            .borrow()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        VmVal::Arr(a) => a
            .borrow()
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_int_prefix(s: &str, radix: u32) -> f64 {
    let t = s.trim();
    let (neg, t) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let hex = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X"));
    let (radix, t) = match (radix, hex) {
        (0 | 16, Some(rest)) => (16, rest),
        (0, None) => (10, t),
        (r, _) => (r, t),
    };
    if !(2..=36).contains(&radix) {
        return f64::NAN;
    }
    let mut value = None;
    for d in t.chars().map_while(|c| c.to_digit(radix)) {
        value = Some(value.unwrap_or(0.0) * f64::from(radix) + f64::from(d));
    }
    value.map_or(f64::NAN, |v: f64| if neg { -v } else { v })
}

fn parse_float_prefix(s: &str) -> f64 {
    let t = s.trim_start();
    let end = t
        .bytes()
        .take_while(|b| b.is_ascii_digit() || b"+-.eE".contains(b))
        .count();
    (1..=end)
        .rev()
        .take(64)
        .find_map(|e| t[..e].parse::<f64>().ok())
        .unwrap_or(f64::NAN)
}

/// Regex for the first argument of `replace`/`replaceAll`, and whether to replace every match.
fn replace_pattern(pat: Option<&VmVal>, all: bool) -> Result<(Regex, bool)> {
    if let Some(VmVal::Regex {
        pattern,
        case_insensitive,
        global,
        multiline,
    }) = pat
    {
        let re = compile_regex(pattern, *case_insensitive, *multiline)?;
        return Ok((re, all || *global));
    }
    let literal = pat.map(val_to_display).unwrap_or_default();
    Ok((Regex::new(&regex::escape(&literal))?, all))
}

/// Expands JavaScript replacement patterns: `$$`, `$&`, `$1`..`$99` and `$<name>`.
fn expand_replacement(to: &str, caps: &regex::Captures, out: &mut String) {
    let mut rest = to;
    while let Some(pos) = rest.find('$') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let group = |n: usize| caps.get(n).map_or("", |m| m.as_str());
        let digits = after.bytes().take(2).take_while(u8::is_ascii_digit).count();
        let numbered = (1..=digits)
            .rev()
            .filter_map(|len| Some((len, after[..len].parse::<usize>().ok()?)))
            .find(|(_, n)| *n > 0 && *n < caps.len());
        let used = if after.starts_with('$') {
            out.push('$');
            1
        } else if after.starts_with('&') {
            out.push_str(group(0));
            1
        } else if let Some((len, n)) = numbered {
            out.push_str(group(n));
            len
        } else if let Some(end) = after.strip_prefix('<').and_then(|r| r.find('>')) {
            let name = &after[1..=end];
            out.push_str(caps.name(name).map_or("", |m| m.as_str()));
            end + 2
        } else {
            out.push('$');
            0
        };
        rest = &after[used..];
    }
    out.push_str(rest);
}

fn regex_groups(caps: &regex::Captures) -> VmVal {
    let items = caps
        .iter()
        .map(|m| m.map_or(VmVal::Null, |m| VmVal::Str(m.as_str().to_string())))
        .collect();
    VmVal::Arr(Rc::new(RefCell::new(items)))
}

fn eval_string_method(s: &str, method: &str, args: &[VmVal]) -> Result<VmVal> {
    match method {
        "lines" => {
            let lines = s
                .lines()
                .map(|l| VmVal::Str(l.to_string()))
                .collect::<Vec<_>>();
            Ok(VmVal::Arr(Rc::new(RefCell::new(lines))))
        }
        "split" => {
            if let Some(VmVal::Regex {
                pattern,
                case_insensitive,
                multiline,
                ..
            }) = args.first()
            {
                let re = compile_regex(pattern, *case_insensitive, *multiline)?;
                let parts = re.split(s).map(|p| VmVal::Str(p.to_string())).collect();
                return Ok(VmVal::Arr(Rc::new(RefCell::new(parts))));
            }
            if args.is_empty() {
                return Ok(VmVal::Arr(Rc::new(RefCell::new(vec![VmVal::Str(
                    s.to_string(),
                )]))));
            }
            let sep = args.first().map(val_to_display).unwrap_or_default();
            let parts = if sep.is_empty() {
                s.chars().map(|c| VmVal::Str(c.to_string())).collect()
            } else {
                s.split(&sep).map(|p| VmVal::Str(p.to_string())).collect()
            };
            Ok(VmVal::Arr(Rc::new(RefCell::new(parts))))
        }
        "trim" => Ok(VmVal::Str(s.trim().to_string())),
        "includes" | "contains" => {
            let sub = args.first().map(val_to_display).unwrap_or_default();
            Ok(VmVal::Bool(s.contains(&sub)))
        }
        "startsWith" => {
            let sub = args.first().map(val_to_display).unwrap_or_default();
            Ok(VmVal::Bool(s.starts_with(&sub)))
        }
        "endsWith" => {
            let sub = args.first().map(val_to_display).unwrap_or_default();
            Ok(VmVal::Bool(s.ends_with(&sub)))
        }
        "replace" | "replaceAll" => {
            let to = args.get(1).map(val_to_display).unwrap_or_default();
            let (re, all) = replace_pattern(args.first(), method == "replaceAll")?;
            let mut out = String::new();
            let mut last = 0;
            for caps in re.captures_iter(s).take(if all { usize::MAX } else { 1 }) {
                let m = caps.get(0).unwrap();
                out.push_str(&s[last..m.start()]);
                expand_replacement(&to, &caps, &mut out);
                check_string_len(out.len())?;
                last = m.end();
            }
            out.push_str(&s[last..]);
            Ok(VmVal::Str(out))
        }
        "toLowerCase" => Ok(VmVal::Str(s.to_lowercase())),
        "toUpperCase" => Ok(VmVal::Str(s.to_uppercase())),
        "slice" => {
            let chars: Vec<char> = s.chars().collect();
            let len = chars.len() as isize;
            let st = norm_slice_idx(args.first().map(as_num).unwrap_or(0.0) as isize, len);
            let en = norm_slice_idx(args.get(1).map(as_num).unwrap_or(len as f64) as isize, len);
            let out: String = if st < en {
                chars[st..en].iter().collect()
            } else {
                String::new()
            };
            Ok(VmVal::Str(out))
        }
        "match" => {
            let (pat, ci, global, ml) = match args.first() {
                Some(VmVal::Regex {
                    pattern,
                    case_insensitive,
                    global,
                    multiline,
                }) => (pattern.as_str(), *case_insensitive, *global, *multiline),
                other => {
                    let s_pat = other.map(val_to_display).unwrap_or_default();
                    let re = Regex::new(&s_pat)
                        .map_err(|e| anyhow::anyhow!("invalid regex '{s_pat}': {e}"))?;
                    return if let Some(caps) = re.captures(s) {
                        Ok(regex_groups(&caps))
                    } else {
                        Ok(VmVal::Null)
                    };
                }
            };
            let re = compile_regex(pat, ci, ml)?;
            if global {
                let matches: Vec<VmVal> = re
                    .find_iter(s)
                    .map(|m| VmVal::Str(m.as_str().to_string()))
                    .collect();
                if matches.is_empty() {
                    Ok(VmVal::Null)
                } else {
                    Ok(VmVal::Arr(Rc::new(RefCell::new(matches))))
                }
            } else if let Some(caps) = re.captures(s) {
                Ok(regex_groups(&caps))
            } else {
                Ok(VmVal::Null)
            }
        }
        _ => bail!("string has no method '{method}'"),
    }
}

fn norm_slice_idx(idx: isize, len: isize) -> usize {
    if idx < 0 {
        (len + idx).max(0) as usize
    } else {
        idx.min(len).max(0) as usize
    }
}

fn env_declare(env: &Env, name: &str, val: VmVal) {
    env.borrow_mut().vars.insert(name.to_string(), val);
}

/// Names from Node.js and browsers that scripts often reach for.
fn not_defined(name: &str) -> String {
    let hint = match name {
        "require" | "import" | "module" | "fs" | "process" | "Buffer" | "Deno" | "Bun" => {
            "; this is not Node.js, so use `tools.*`, such as `tools.read_file` or `tools.bash`"
        }
        "fetch" | "XMLHttpRequest" => {
            "; scripts have no network access of their own, only `tools.*`"
        }
        "setTimeout" | "setInterval" | "Date" => {
            "; scripts have no clock or timers, but `tools.bash` can run commands"
        }
        "class" => "; use functions and objects instead of classes",
        "read_file" | "write_file" | "edit_file" | "apply_patch" | "bash" | "list_dir"
        | "glob_files" | "grep_search" | "repo_map" => {
            return format!("{name} is not defined; call it as `tools.{name}({{ ... }})`");
        }
        _ => "",
    };
    format!("{name} is not defined{hint}")
}

fn apply_assign_op(op: AssignOp, cur: VmVal, rval: VmVal) -> VmVal {
    match op {
        AssignOp::Set => rval,
        AssignOp::Add => add_vals(&cur, &rval),
        AssignOp::Sub => VmVal::Num(as_num(&cur) - as_num(&rval)),
        AssignOp::Mul => VmVal::Num(as_num(&cur) * as_num(&rval)),
        AssignOp::Div => VmVal::Num(as_num(&cur) / as_num(&rval)),
    }
}

fn compile_regex(pattern: &str, case_insensitive: bool, multiline: bool) -> Result<Regex> {
    let mut prefix = String::new();
    if case_insensitive {
        prefix.push('i');
    }
    if multiline {
        prefix.push('m');
    }
    let pat = if prefix.is_empty() {
        pattern.to_string()
    } else {
        format!("(?{prefix}){pattern}")
    };
    Regex::new(&pat).map_err(|e| anyhow::anyhow!("invalid regex '{pat}': {e}"))
}

fn eval_index(obj: &VmVal, idx: &VmVal) -> Result<VmVal> {
    match obj {
        VmVal::Arr(arr) => {
            let b = arr.borrow();
            Ok(array_index(idx)
                .and_then(|i| b.get(i).cloned())
                .unwrap_or(VmVal::Null))
        }
        VmVal::Obj(map) => {
            let k = val_to_display(idx);
            Ok(map.borrow().get(&k).cloned().unwrap_or(VmVal::Null))
        }
        VmVal::Str(s) => Ok(array_index(idx)
            .and_then(|i| s.chars().nth(i))
            .map(|c| VmVal::Str(c.to_string()))
            .unwrap_or(VmVal::Null)),
        _ => Ok(VmVal::Null),
    }
}

fn eval_member(obj: &VmVal, prop: &str) -> Result<VmVal> {
    Ok(match obj {
        VmVal::Error(message) => match prop {
            "message" => VmVal::Str(message.clone()),
            "name" => VmVal::Str("Error".into()),
            _ => VmVal::Null,
        },
        VmVal::Collection(c) if prop == "size" => VmVal::Num(c.borrow().index.len() as f64),
        VmVal::Arr(arr) if prop == "length" => VmVal::Num(arr.borrow().len() as f64),
        VmVal::Str(s) if prop == "length" => VmVal::Num(s.chars().count() as f64),
        VmVal::Obj(map) => {
            if let Some(v) = map.borrow().get(prop) {
                return Ok(v.clone());
            }
            if prop == "length" {
                if let Some(VmVal::Str(c)) = map.borrow().get("content") {
                    return Ok(VmVal::Num(c.chars().count() as f64));
                }
            }
            let map = map.borrow();
            // A tool result. A missing field would look like empty output.
            if let (3, Some(VmVal::Bool(failed)), Some(content), true) = (
                map.len(),
                map.get("is_error"),
                map.get("content"),
                map.contains_key("ok"),
            ) {
                return match (prop, failed) {
                    ("error", true) => Ok(content.clone()),
                    ("error", false) => Ok(VmVal::Null),
                    _ => bail!("a tool result has no field '{prop}'; its text is in .content"),
                };
            }
            VmVal::Null
        }
        _ => VmVal::Null,
    })
}

fn tool_output_to_vm(out: &VmToolOutput) -> VmVal {
    let mut map = BTreeMap::new();
    map.insert("ok".into(), VmVal::Bool(!out.is_error));
    map.insert("is_error".into(), VmVal::Bool(out.is_error));
    map.insert("content".into(), VmVal::Str(out.content.clone()));
    VmVal::Obj(Rc::new(RefCell::new(map)))
}

/// Converts a script value to JSON. Fails on cyclic, very deep or oversized values rather than
/// overflowing the stack or silently truncating them.
fn vm_to_json(v: &VmVal) -> Result<Value> {
    fn walk(v: &VmVal, parents: &mut Vec<*const ()>, budget: &mut usize) -> Result<Value> {
        let cost = match v {
            VmVal::Str(s) => 16 + s.len(),
            _ => 16,
        };
        *budget = budget
            .checked_sub(cost)
            .ok_or_else(|| anyhow::anyhow!("value is too large to convert to JSON"))?;
        let id = match v {
            VmVal::Arr(a) => Rc::as_ptr(a) as *const (),
            VmVal::Obj(o) => Rc::as_ptr(o) as *const (),
            VmVal::Collection(c) => Rc::as_ptr(c) as *const (),
            VmVal::Null => return Ok(Value::Null),
            VmVal::Bool(b) => return Ok(json!(b)),
            VmVal::Str(s) | VmVal::Error(s) => return Ok(json!(s)),
            VmVal::Num(n) => {
                let integral = n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0;
                return Ok(if integral { json!(*n as i64) } else { json!(n) });
            }
            _ => return Ok(Value::Null),
        };
        if parents.contains(&id) {
            bail!("value contains a circular reference");
        }
        if parents.len() >= MAX_JSON_DEPTH {
            bail!("value is nested more than {MAX_JSON_DEPTH} levels deep");
        }
        parents.push(id);
        let out = match v {
            VmVal::Arr(a) => Value::Array(
                a.borrow()
                    .iter()
                    .map(|x| walk(x, parents, budget))
                    .collect::<Result<_>>()?,
            ),
            VmVal::Obj(o) => {
                let mut obj = serde_json::Map::new();
                for (k, x) in o.borrow().iter() {
                    *budget = budget.saturating_sub(k.len());
                    obj.insert(k.clone(), walk(x, parents, budget)?);
                }
                Value::Object(obj)
            }
            // JavaScript would write `{}`, which tells the model nothing.
            VmVal::Collection(c) => {
                let c = c.borrow();
                let entries = c.entries.iter().flatten();
                if c.is_set {
                    let items = entries.map(|(_, x)| walk(x, parents, budget));
                    Value::Array(items.collect::<Result<_>>()?)
                } else {
                    let mut obj = serde_json::Map::new();
                    for (k, x) in entries {
                        let key = match k {
                            VmVal::Str(s) => s.clone(),
                            k => walk(k, parents, budget)?.to_string(),
                        };
                        *budget = budget.saturating_sub(key.len());
                        obj.insert(key, walk(x, parents, budget)?);
                    }
                    Value::Object(obj)
                }
            }
            _ => Value::Null,
        };
        parents.pop();
        Ok(out)
    }
    walk(v, &mut Vec::new(), &mut (4 * MAX_STRING_BYTES))
}

fn json_to_vm(v: &Value) -> VmVal {
    match v {
        Value::Null => VmVal::Null,
        Value::Bool(b) => VmVal::Bool(*b),
        Value::Number(n) => VmVal::Num(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => VmVal::Str(s.clone()),
        Value::Array(arr) => {
            VmVal::Arr(Rc::new(RefCell::new(arr.iter().map(json_to_vm).collect())))
        }
        Value::Object(map) => {
            let mut m = BTreeMap::new();
            for (k, val) in map {
                m.insert(k.clone(), json_to_vm(val));
            }
            VmVal::Obj(Rc::new(RefCell::new(m)))
        }
    }
}

fn is_truthy(v: &VmVal) -> bool {
    match v {
        VmVal::Null => false,
        VmVal::Bool(b) => *b,
        VmVal::Num(n) => *n != 0.0 && !n.is_nan(),
        VmVal::Str(s) => !s.is_empty(),
        VmVal::Arr(_) | VmVal::Obj(_) | VmVal::Func { .. } | VmVal::Builtin(_) => true,
        _ => true,
    }
}

fn as_num(v: &VmVal) -> f64 {
    match v {
        VmVal::Num(n) => *n,
        VmVal::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        VmVal::Str(s) => {
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                u64::from_str_radix(hex, 16).map_or(f64::NAN, |n| n as f64)
            } else if t
                .bytes()
                .all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b))
            {
                t.parse().unwrap_or(f64::NAN)
            } else {
                f64::NAN
            }
        }
        VmVal::Null => 0.0,
        _ => f64::NAN,
    }
}

fn val_to_display(v: &VmVal) -> String {
    match v {
        VmVal::Null => "null".into(),
        VmVal::Bool(b) => b.to_string(),
        VmVal::Num(n) => {
            if n.is_finite()
                && n.fract() == 0.0
                && *n >= (i64::MIN as f64)
                && *n <= (i64::MAX as f64)
            {
                (*n as i64).to_string()
            } else if n.is_infinite() {
                if *n > 0.0 { "Infinity" } else { "-Infinity" }.into()
            } else {
                n.to_string()
            }
        }
        VmVal::Str(s) | VmVal::Error(s) => s.clone(),
        VmVal::Func { .. } | VmVal::Builtin(_) => "[function]".into(),
        VmVal::Regex { pattern, .. } => format!("/{pattern}/"),
        other => match vm_to_json(other) {
            Ok(json) => json.to_string(),
            Err(e) => format!("[{e}]"),
        },
    }
}

fn add_vals(l: &VmVal, r: &VmVal) -> VmVal {
    match (l, r) {
        (VmVal::Str(_) | VmVal::Error(_), _) | (_, VmVal::Str(_) | VmVal::Error(_)) => {
            VmVal::Str(format!("{}{}", val_to_display(l), val_to_display(r)))
        }
        _ => VmVal::Num(as_num(l) + as_num(r)),
    }
}

fn vals_equal(l: &VmVal, r: &VmVal) -> bool {
    match (l, r) {
        (VmVal::Null, VmVal::Null) => true,
        (VmVal::Bool(a), VmVal::Bool(b)) => a == b,
        (VmVal::Num(a), VmVal::Num(b)) => a == b,
        (VmVal::Str(a) | VmVal::Error(a), VmVal::Str(b) | VmVal::Error(b)) => a == b,
        (VmVal::Collection(a), VmVal::Collection(b)) => Rc::ptr_eq(a, b),
        (VmVal::Arr(a), VmVal::Arr(b)) => Rc::ptr_eq(a, b),
        (VmVal::Obj(a), VmVal::Obj(b)) => Rc::ptr_eq(a, b),
        _ => false,
    }
}

fn cmp_vals(l: &VmVal, r: &VmVal) -> Option<std::cmp::Ordering> {
    match (l, r) {
        (VmVal::Str(a), VmVal::Str(b)) => Some(a.cmp(b)),
        _ => as_num(l).partial_cmp(&as_num(r)),
    }
}

fn type_of(v: &VmVal) -> &'static str {
    match v {
        VmVal::Null => "null",
        VmVal::Bool(_) => "boolean",
        VmVal::Num(_) => "number",
        VmVal::Str(_) => "string",
        VmVal::Arr(_) => "array",
        VmVal::Obj(_) => "object",
        VmVal::Func { .. } | VmVal::Builtin(_) => "function",
        _ => "object",
    }
}
