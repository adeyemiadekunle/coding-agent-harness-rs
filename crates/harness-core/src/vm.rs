use anyhow::{bail, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmToolOutput {
    pub is_error: bool,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
pub struct VmExecutionReport {
    pub return_value: Value,
    pub logs: Vec<String>,
    pub tool_calls_executed: usize,
    pub steps_executed: usize,
    pub elapsed_us: u128,
}

#[derive(Debug, Clone, PartialEq)]
enum TokKind {
    Ident(String),
    Number(f64),
    Str(String),
    Template(String),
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
            let quote = b;
            let start_line = line;
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < bytes.len() {
                let ch = src[i..].chars().next().unwrap();
                if ch == '\n' {
                    line += 1;
                }
                if ch as u32 == quote as u32 {
                    i += 1;
                    closed = true;
                    break;
                }
                if ch == '\\' {
                    i += 1;
                    if i >= bytes.len() {
                        break;
                    }
                    let esc = src[i..].chars().next().unwrap();
                    i += esc.len_utf8();
                    match esc {
                        'n' => s.push('\n'),
                        'r' => s.push('\r'),
                        't' => s.push('\t'),
                        '\\' => s.push('\\'),
                        '"' => s.push('"'),
                        '\'' => s.push('\''),
                        '`' => s.push('`'),
                        other => s.push(other),
                    }
                } else {
                    i += ch.len_utf8();
                    s.push(ch);
                }
            }
            if !closed {
                bail!("line {start_line}: unterminated string literal");
            }
            toks.push(Tok {
                kind: if quote == b'`' {
                    TokKind::Template(s)
                } else {
                    TokKind::Str(s)
                },
                line: start_line,
            });
            continue;
        }

        if b.is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            let num: f64 = src[start..i]
                .parse()
                .map_err(|_| anyhow::anyhow!("line {line}: invalid number '{}'", &src[start..i]))?;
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
                "interface" => TokKind::KwInterface,
                "type" => TokKind::KwType,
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

#[derive(Debug, Clone)]
enum Pattern {
    Ident(String),
    Obj(Vec<(String, String)>),
    Arr(Vec<String>),
}

#[derive(Debug, Clone)]
enum Stmt {
    Block(Vec<Stmt>),
    Let(Pattern, Expr),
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
        err_var: String,
        catch_block: Box<Stmt>,
    },
    FnDecl {
        name: String,
        params: Vec<String>,
        body: Vec<Stmt>,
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
        params: Vec<String>,
        body: Vec<Stmt>,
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
}

impl Parser {
    fn new(toks: Vec<Tok>) -> Self {
        Self { toks, pos: 0 }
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

    fn parse_stmt(&mut self) -> Result<Stmt> {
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
                let pat = self.parse_let_pattern()?;
                if self.eat(&TokKind::Colon) {
                    self.skip_ts_type();
                }
                let init = if self.eat(&TokKind::Eq) {
                    self.parse_expr()?
                } else {
                    Expr::Null
                };
                self.eat(&TokKind::Semi);
                Ok(Stmt::Let(pat, init))
            }
            TokKind::KwIf => {
                self.bump();
                let has_paren = self.eat(&TokKind::LParen);
                let cond = self.parse_expr()?;
                if has_paren {
                    self.expect(&TokKind::RParen, "`)`")?;
                }
                let then_br = Box::new(if self.peek().kind == TokKind::LBrace {
                    self.parse_block()?
                } else {
                    self.parse_stmt()?
                });
                let else_br = if self.eat(&TokKind::KwElse) {
                    Some(Box::new(if self.peek().kind == TokKind::LBrace {
                        self.parse_block()?
                    } else {
                        self.parse_stmt()?
                    }))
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
                let body = Box::new(self.parse_block()?);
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
                self.expect(&TokKind::KwCatch, "`catch`")?;
                let err_var = if self.eat(&TokKind::LParen) {
                    let v = self.expect_ident("catch variable")?;
                    self.expect(&TokKind::RParen, "`)`")?;
                    v
                } else {
                    "_err".to_string()
                };
                let catch_block = Box::new(self.parse_block()?);
                Ok(Stmt::TryCatch {
                    try_block,
                    err_var,
                    catch_block,
                })
            }
            TokKind::KwFunction => {
                self.bump();
                let name = self.expect_ident("function name")?;
                self.expect(&TokKind::LParen, "`(`")?;
                let mut params = Vec::new();
                while self.peek().kind != TokKind::RParen && self.peek().kind != TokKind::Eof {
                    params.push(self.expect_ident("parameter")?);
                    let _ = self.eat(&TokKind::Question);
                    if self.eat(&TokKind::Colon) {
                        self.skip_ts_type();
                    }
                    if !self.eat(&TokKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokKind::RParen, "`)`")?;
                if self.eat(&TokKind::Colon) {
                    self.skip_ts_type();
                }
                let Stmt::Block(body) = self.parse_block()? else {
                    unreachable!();
                };
                Ok(Stmt::FnDecl { name, params, body })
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
        let _ = self.eat(&TokKind::KwLet);
        if matches!(
            self.peek().kind,
            TokKind::Ident(_) | TokKind::LBrace | TokKind::LBracket
        ) {
            if let Ok(pat) = self.parse_let_pattern() {
                if self.eat(&TokKind::KwOf) || self.eat(&TokKind::KwIn) {
                    let iter = self.parse_expr()?;
                    if has_paren {
                        self.expect(&TokKind::RParen, "`)`")?;
                    }
                    let body = Box::new(self.parse_block()?);
                    return Ok(Stmt::ForOf { pat, iter, body });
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
        let body = Box::new(self.parse_block()?);
        Ok(Stmt::ForC {
            init,
            cond,
            step,
            body,
        })
    }

    fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_assign()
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
            let rhs = self.parse_assign()?;
            return Ok(Expr::Assign(Box::new(lhs), op, Box::new(rhs)));
        }
        Ok(lhs)
    }

    fn parse_ternary(&mut self) -> Result<Expr> {
        let cond = self.parse_nullish()?;
        if self.eat(&TokKind::Question) {
            let t = self.parse_expr()?;
            self.expect(&TokKind::Colon, "`:`")?;
            let f = self.parse_ternary()?;
            return Ok(Expr::Ternary(Box::new(cond), Box::new(t), Box::new(f)));
        }
        Ok(cond)
    }

    fn parse_nullish(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_or()?;
        while self.eat(&TokKind::Nullish) {
            let rhs = self.parse_or()?;
            lhs = Expr::Binary(Box::new(lhs), TokKind::Nullish, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_and()?;
        while self.eat(&TokKind::OrOr) {
            let rhs = self.parse_and()?;
            lhs = Expr::Binary(Box::new(lhs), TokKind::OrOr, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_eq()?;
        while self.eat(&TokKind::AndAnd) {
            let rhs = self.parse_eq()?;
            lhs = Expr::Binary(Box::new(lhs), TokKind::AndAnd, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_eq(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_cmp()?;
        while matches!(self.peek().kind, TokKind::EqEq | TokKind::NotEq) {
            let op = self.bump().kind;
            let rhs = self.parse_cmp()?;
            lhs = Expr::Binary(Box::new(lhs), op, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_cmp(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_add()?;
        while matches!(
            self.peek().kind,
            TokKind::Lt | TokKind::LtEq | TokKind::Gt | TokKind::GtEq
        ) {
            let op = self.bump().kind;
            let rhs = self.parse_add()?;
            lhs = Expr::Binary(Box::new(lhs), op, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_mul()?;
        while matches!(self.peek().kind, TokKind::Plus | TokKind::Minus) {
            let op = self.bump().kind;
            let rhs = self.parse_mul()?;
            lhs = Expr::Binary(Box::new(lhs), op, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<Expr> {
        let mut lhs = self.parse_unary()?;
        while matches!(
            self.peek().kind,
            TokKind::Star | TokKind::Slash | TokKind::Percent
        ) {
            let op = self.bump().kind;
            let rhs = self.parse_unary()?;
            lhs = Expr::Binary(Box::new(lhs), op, Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        if self.eat(&TokKind::KwAwait) {
            return self.parse_unary();
        }
        if matches!(
            self.peek().kind,
            TokKind::Bang | TokKind::Minus | TokKind::KwTypeof
        ) {
            let op = self.bump().kind;
            let rhs = self.parse_unary()?;
            return Ok(Expr::Unary(op, Box::new(rhs)));
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<Expr> {
        let mut expr = self.parse_primary()?;
        loop {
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
        // Single-param arrow function `x => ...`
        if let (TokKind::Ident(_), TokKind::Arrow) = (&self.peek().kind, &self.peek_next().kind) {
            let param = self.expect_ident("lambda param")?;
            self.bump(); // `=>`
            return self.parse_lambda_body(vec![param]);
        }

        // Multi-param arrow function `(a, b) => ...`
        if self.peek().kind == TokKind::LParen {
            if let Some(params) = self.try_parse_arrow_params() {
                return self.parse_lambda_body(params);
            }
        }

        let t = self.bump();
        match t.kind {
            TokKind::Null => Ok(Expr::Null),
            TokKind::Bool(b) => Ok(Expr::Bool(b)),
            TokKind::Number(n) => Ok(Expr::Number(n)),
            TokKind::Str(s) => Ok(Expr::Str(s)),
            TokKind::Template(raw) => self.parse_template(&raw, t.line),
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
                self.expect(&TokKind::LParen, "`(`")?;
                let mut params = Vec::new();
                while self.peek().kind != TokKind::RParen && self.peek().kind != TokKind::Eof {
                    params.push(self.expect_ident("parameter")?);
                    let _ = self.eat(&TokKind::Question);
                    if self.eat(&TokKind::Colon) {
                        self.skip_ts_type();
                    }
                    if !self.eat(&TokKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokKind::RParen, "`)`")?;
                if self.eat(&TokKind::Colon) {
                    self.skip_ts_type();
                }
                let Stmt::Block(body) = self.parse_block()? else {
                    unreachable!();
                };
                Ok(Expr::Lambda { params, body })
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
                    let key_tok = self.bump();
                    let key = match key_tok.kind {
                        TokKind::Ident(s) | TokKind::Str(s) => s,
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
        if self.eat(&TokKind::LBrace) {
            let mut fields = Vec::new();
            while self.peek().kind != TokKind::RBrace && self.peek().kind != TokKind::Eof {
                let key = self.expect_ident("destructured key")?;
                let alias = if self.eat(&TokKind::Colon) {
                    self.expect_ident("destructured alias")?
                } else {
                    key.clone()
                };
                fields.push((key, alias));
                if !self.eat(&TokKind::Comma) {
                    break;
                }
            }
            self.expect(&TokKind::RBrace, "`}`")?;
            Ok(Pattern::Obj(fields))
        } else if self.eat(&TokKind::LBracket) {
            let mut names = Vec::new();
            while self.peek().kind != TokKind::RBracket && self.peek().kind != TokKind::Eof {
                names.push(self.expect_ident("destructured array binding")?);
                if !self.eat(&TokKind::Comma) {
                    break;
                }
            }
            self.expect(&TokKind::RBracket, "`]`")?;
            Ok(Pattern::Arr(names))
        } else {
            Ok(Pattern::Ident(self.expect_ident("variable name")?))
        }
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

    fn try_parse_arrow_params(&mut self) -> Option<Vec<String>> {
        let saved = self.pos;
        self.bump(); // `(`
        let mut params = Vec::new();
        while self.peek().kind != TokKind::RParen {
            match &self.peek().kind {
                TokKind::Ident(s) => {
                    params.push(s.clone());
                    self.bump();
                    let _ = self.eat(&TokKind::Question);
                    if self.eat(&TokKind::Colon) {
                        self.skip_ts_type();
                    }
                }
                _ => {
                    self.pos = saved;
                    return None;
                }
            }
            if !self.eat(&TokKind::Comma) {
                break;
            }
        }
        if !self.eat(&TokKind::RParen) {
            self.pos = saved;
            return None;
        }
        if self.eat(&TokKind::Colon) {
            self.skip_ts_type();
        }
        if !self.eat(&TokKind::Arrow) {
            self.pos = saved;
            return None;
        }
        Some(params)
    }

    fn parse_lambda_body(&mut self, params: Vec<String>) -> Result<Expr> {
        let body = if self.peek().kind == TokKind::LBrace {
            let Stmt::Block(stmts) = self.parse_block()? else {
                unreachable!();
            };
            stmts
        } else {
            let expr = self.parse_expr()?;
            vec![Stmt::Return(Some(expr))]
        };
        Ok(Expr::Lambda { params, body })
    }

    fn parse_template(&self, raw: &str, line: usize) -> Result<Expr> {
        let mut chunks = Vec::new();
        let mut rest = raw;
        while let Some(idx) = rest.find("${") {
            if idx > 0 {
                chunks.push(TemplateChunk::Lit(rest[..idx].to_string()));
            }
            let after = &rest[idx + 2..];
            let mut depth = 1usize;
            let mut end_pos = None;
            for (pos, ch) in after.char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end_pos = Some(pos);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(end) = end_pos else {
                bail!("line {line}: unclosed template interpolation `${{...}}`");
            };
            let inner_src = &after[..end];
            let inner_toks = lex(inner_src)?;
            let mut sub = Parser::new(inner_toks);
            let expr = sub.parse_expr()?;
            chunks.push(TemplateChunk::Interp(expr));
            rest = &after[end + 1..];
        }
        if !rest.is_empty() {
            chunks.push(TemplateChunk::Lit(rest.to_string()));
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
        params: Vec<String>,
        body: Vec<Stmt>,
        env: Env,
    },
    Builtin(String),
    ToolsNamespace,
    JsonNamespace,
    ObjectNamespace,
    MathNamespace,
    ArrayNamespace,
    ConsoleNamespace,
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
    let borrow = env.borrow();
    if let Some(v) = borrow.vars.get(name) {
        return Some(v.clone());
    }
    borrow.parent.as_ref().and_then(|p| env_get(p, name))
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
    logs: Vec<String>,
}

impl<'a, H: VmHost> CodeModeVm<'a, H> {
    pub fn execute(src: &str, host: &'a mut H, limits: VmLimits) -> Result<VmExecutionReport> {
        let toks = lex(src)?;
        let mut parser = Parser::new(toks);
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
            logs: Vec::new(),
        };

        let mut last = VmVal::Null;
        for st in &stmts {
            match vm.exec_stmt(st, &global)? {
                Flow::Return(v) => {
                    last = v;
                    break;
                }
                Flow::None(v) => last = v,
                Flow::Break | Flow::Continue => {}
            }
        }

        // Persist updated `state` back to host VM state on successful execution.
        {
            let mut out_state = BTreeMap::new();
            for (k, v) in state_map.borrow().iter() {
                out_state.insert(k.clone(), vm_to_json(v));
            }
            vm.host.save_state(out_state);
        }

        let elapsed_us = vm.host.elapsed_us();
        Ok(VmExecutionReport {
            return_value: vm_to_json(&last),
            logs: vm.logs,
            tool_calls_executed: vm.tool_calls,
            steps_executed: vm.steps,
            elapsed_us,
        })
    }

    fn tick(&mut self) -> Result<()> {
        self.steps += 1;
        if self.steps > self.limits.max_steps {
            bail!(
                "CodeMode VM fuel exhausted (exceeded {} AST steps)",
                self.limits.max_steps
            );
        }
        if self.steps.is_multiple_of(256) && self.host.is_timed_out(self.limits.timeout) {
            bail!("CodeMode VM timed out after {:?}", self.limits.timeout);
        }
        Ok(())
    }

    fn exec_stmt(&mut self, stmt: &Stmt, env: &Env) -> Result<Flow> {
        self.tick()?;
        match stmt {
            Stmt::Block(stmts) => {
                let inner = new_env(Some(env.clone()));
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
            Stmt::Let(pat, expr) => {
                let val = self.eval_expr(expr, env)?;
                bind_pattern(pat, val, env);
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
            Stmt::ForOf { pat, iter, body } => {
                let iter_val = self.eval_expr(iter, env)?;
                let items: Vec<VmVal> = match iter_val {
                    VmVal::Arr(arr) => arr.borrow().clone(),
                    VmVal::Obj(obj) => obj.borrow().keys().cloned().map(VmVal::Str).collect(),
                    VmVal::Str(s) => s.chars().map(|c| VmVal::Str(c.to_string())).collect(),
                    _ => Vec::new(),
                };
                for item in items {
                    let loop_env = new_env(Some(env.clone()));
                    bind_pattern(pat, item, &loop_env);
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
                err_var,
                catch_block,
            } => match self.exec_stmt(try_block, env) {
                Ok(flow) => Ok(flow),
                Err(e) => {
                    let catch_env = new_env(Some(env.clone()));
                    catch_env
                        .borrow_mut()
                        .vars
                        .insert(err_var.clone(), VmVal::Str(e.to_string()));
                    self.exec_stmt(catch_block, &catch_env)
                }
            },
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
        self.tick()?;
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
            Expr::Ident(name) => Ok(env_get(env, name).unwrap_or(VmVal::Null)),
            Expr::Array(items) => {
                let mut vec = Vec::with_capacity(items.len());
                for it in items {
                    match it {
                        ArrayElem::Single(e) => vec.push(self.eval_expr(e, env)?),
                        ArrayElem::Spread(e) => match self.eval_expr(e, env)? {
                            VmVal::Arr(a) => vec.extend(a.borrow().iter().cloned()),
                            other => vec.push(other),
                        },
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
                let v = self.eval_expr(inner, env)?;
                match op {
                    TokKind::Bang => Ok(VmVal::Bool(!is_truthy(&v))),
                    TokKind::Minus => Ok(VmVal::Num(-as_num(&v))),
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
                match target.as_ref() {
                    Expr::Ident(name) => {
                        let cur = env_get(env, name).unwrap_or(VmVal::Null);
                        let new_val = apply_assign_op(*op, cur, rval);
                        env_set(env, name, new_val.clone());
                        Ok(new_val)
                    }
                    Expr::Member(obj_expr, prop) => {
                        let obj_val = self.eval_expr(obj_expr, env)?;
                        if let VmVal::Obj(map) = obj_val {
                            let cur = map.borrow().get(prop).cloned().unwrap_or(VmVal::Null);
                            let new_val = apply_assign_op(*op, cur, rval);
                            map.borrow_mut().insert(prop.clone(), new_val.clone());
                            Ok(new_val)
                        } else {
                            bail!("cannot assign property '{prop}' on non-object");
                        }
                    }
                    Expr::Index(arr_expr, idx_expr) => {
                        let target_val = self.eval_expr(arr_expr, env)?;
                        let idx_val = self.eval_expr(idx_expr, env)?;
                        match target_val {
                            VmVal::Arr(arr) => {
                                let idx = as_num(&idx_val) as usize;
                                let mut b = arr.borrow_mut();
                                if idx < b.len() {
                                    b[idx] = rval.clone();
                                }
                                Ok(rval)
                            }
                            VmVal::Obj(map) => {
                                let k = val_to_display(&idx_val);
                                map.borrow_mut().insert(k, rval.clone());
                                Ok(rval)
                            }
                            _ => bail!("cannot index-assign non-array/object"),
                        }
                    }
                    _ => bail!("invalid assignment target"),
                }
            }
            Expr::Update { target, inc } => {
                if let Expr::Ident(name) = target.as_ref() {
                    let cur = env_get(env, name).unwrap_or(VmVal::Num(0.0));
                    let n = as_num(&cur);
                    let next = VmVal::Num(if *inc { n + 1.0 } else { n - 1.0 });
                    env_set(env, name, next);
                    Ok(VmVal::Num(n))
                } else {
                    bail!("invalid increment/decrement target");
                }
            }
            Expr::Member(obj_expr, prop) => {
                let obj = self.eval_expr(obj_expr, env)?;
                Ok(eval_member(&obj, prop))
            }
            Expr::OptionalMember(obj_expr, prop) => {
                let obj = self.eval_expr(obj_expr, env)?;
                if matches!(obj, VmVal::Null) {
                    Ok(VmVal::Null)
                } else {
                    Ok(eval_member(&obj, prop))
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
            TokKind::Slash => {
                let d = as_num(&r);
                if d == 0.0 {
                    VmVal::Num(0.0)
                } else {
                    VmVal::Num(as_num(&l) / d)
                }
            }
            TokKind::Percent => {
                let d = as_num(&r);
                if d == 0.0 {
                    VmVal::Num(0.0)
                } else {
                    VmVal::Num(as_num(&l) % d)
                }
            }
            TokKind::EqEq => VmVal::Bool(vals_equal(&l, &r)),
            TokKind::NotEq => VmVal::Bool(!vals_equal(&l, &r)),
            TokKind::Lt => VmVal::Bool(cmp_vals(&l, &r) < 0),
            TokKind::LtEq => VmVal::Bool(cmp_vals(&l, &r) <= 0),
            TokKind::Gt => VmVal::Bool(cmp_vals(&l, &r) > 0),
            TokKind::GtEq => VmVal::Bool(cmp_vals(&l, &r) >= 0),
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
                for (i, p) in params.iter().enumerate() {
                    let v = args.get(i).cloned().unwrap_or(VmVal::Null);
                    fn_env.borrow_mut().vars.insert(p.clone(), v);
                }
                let mut result = Ok(VmVal::Null);
                for st in &body {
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
                result
            }
            VmVal::Builtin(name) => self.call_builtin(&name, args),
            _ => bail!("value is not callable"),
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
                if self.logs.len() < 200 {
                    self.logs.push(line);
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
                let radix = args.get(1).map(as_num).unwrap_or(10.0) as u32;
                let trimmed = s.trim();
                let parsed = if (2..=36).contains(&radix) {
                    i64::from_str_radix(trimmed, radix)
                        .map(|n| n as f64)
                        .unwrap_or(f64::NAN)
                } else {
                    f64::NAN
                };
                Ok(VmVal::Num(parsed))
            }
            "parseFloat" => {
                let s = args.first().map(val_to_display).unwrap_or_default();
                let parsed = s.trim().parse::<f64>().unwrap_or(f64::NAN);
                Ok(VmVal::Num(parsed))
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
                let tool_args = args.get(1).map(vm_to_json).unwrap_or_else(|| json!({}));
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
                            let j = vm_to_json(item);
                            let t = j
                                .get("tool")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let a = j.get("args").cloned().unwrap_or_else(|| json!({}));
                            (t, a)
                        })
                        .collect()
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
        let outputs = self.host.call_tools_parallel(specs);
        let vals = outputs.iter().map(tool_output_to_vm).collect();
        Ok(VmVal::Arr(Rc::new(RefCell::new(vals))))
    }

    fn eval_method_call(&mut self, recv: VmVal, method: &str, args: Vec<VmVal>) -> Result<VmVal> {
        match recv {
            VmVal::ToolsNamespace => {
                let tool_args = args.first().map(vm_to_json).unwrap_or_else(|| json!({}));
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
                    let v = args.first().map(vm_to_json).unwrap_or(Value::Null);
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
                "keys" => {
                    let mut keys = Vec::new();
                    if let Some(VmVal::Obj(m)) = args.first() {
                        for k in m.borrow().keys() {
                            keys.push(VmVal::Str(k.clone()));
                        }
                    }
                    Ok(VmVal::Arr(Rc::new(RefCell::new(keys))))
                }
                "values" => {
                    let mut vals = Vec::new();
                    if let Some(VmVal::Obj(m)) = args.first() {
                        for v in m.borrow().values() {
                            vals.push(v.clone());
                        }
                    }
                    Ok(VmVal::Arr(Rc::new(RefCell::new(vals))))
                }
                "entries" => {
                    let mut ents = Vec::new();
                    if let Some(VmVal::Obj(m)) = args.first() {
                        for (k, v) in m.borrow().iter() {
                            ents.push(VmVal::Arr(Rc::new(RefCell::new(vec![
                                VmVal::Str(k.clone()),
                                v.clone(),
                            ]))));
                        }
                    }
                    Ok(VmVal::Arr(Rc::new(RefCell::new(ents))))
                }
                "assign" => {
                    let target = args.first().cloned().unwrap_or(VmVal::Null);
                    if let VmVal::Obj(ref t_map) = target {
                        let mut b = t_map.borrow_mut();
                        for src in args.iter().skip(1) {
                            if let VmVal::Obj(s_map) = src {
                                for (k, v) in s_map.borrow().iter() {
                                    b.insert(k.clone(), v.clone());
                                }
                            }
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
                _ => bail!("unknown Math method: {method}"),
            },
            VmVal::ArrayNamespace => match method {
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
                            let items: Vec<VmVal> = caps
                                .iter()
                                .map(|m| match m {
                                    Some(mm) => VmVal::Str(mm.as_str().to_string()),
                                    None => VmVal::Null,
                                })
                                .collect();
                            Ok(VmVal::Arr(Rc::new(RefCell::new(items))))
                        } else {
                            Ok(VmVal::Null)
                        }
                    }
                    _ => bail!("regex has no method '{method}'"),
                }
            }
            VmVal::Str(s) => eval_string_method(&s, method, &args),
            VmVal::Obj(ref map) => {
                // If object has a callable property, invoke it.
                if let Some(prop_val) = map.borrow().get(method).cloned() {
                    return self.invoke_value(prop_val, args);
                }
                // Auto-forward string methods to `.content` on ToolResult objects (`{ ok, is_error, content }`).
                if let Some(VmVal::Str(content)) = map.borrow().get("content").cloned() {
                    return eval_string_method(&content, method, &args);
                }
                bail!("object has no method '{method}'")
            }
            VmVal::Arr(arr) => match method {
                "push" => {
                    let mut b = arr.borrow_mut();
                    for a in args {
                        b.push(a);
                    }
                    Ok(VmVal::Num(b.len() as f64))
                }
                "pop" => Ok(arr.borrow_mut().pop().unwrap_or(VmVal::Null)),
                "join" => {
                    let sep = args
                        .first()
                        .map(val_to_display)
                        .unwrap_or_else(|| ",".into());
                    let joined = arr
                        .borrow()
                        .iter()
                        .map(val_to_display)
                        .collect::<Vec<_>>()
                        .join(&sep);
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
                            VmVal::Arr(inner) => out.extend(inner.borrow().iter().cloned()),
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
                "find" => {
                    let func = args.first().cloned().unwrap_or(VmVal::Null);
                    let items = arr.borrow().clone();
                    for (i, item) in items.into_iter().enumerate() {
                        let keep = self
                            .invoke_value(func.clone(), vec![item.clone(), VmVal::Num(i as f64)])?;
                        if is_truthy(&keep) {
                            return Ok(item);
                        }
                    }
                    Ok(VmVal::Null)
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
            _ => bail!("cannot call method '{method}' on this value"),
        }
    }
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
        "replace" => {
            let to = args.get(1).map(val_to_display).unwrap_or_default();
            if let Some(VmVal::Regex {
                pattern,
                case_insensitive,
                global,
                multiline,
            }) = args.first()
            {
                let re = compile_regex(pattern, *case_insensitive, *multiline)?;
                if *global {
                    Ok(VmVal::Str(re.replace_all(s, to.as_str()).to_string()))
                } else {
                    Ok(VmVal::Str(re.replace(s, to.as_str()).to_string()))
                }
            } else {
                let from = args.first().map(val_to_display).unwrap_or_default();
                Ok(VmVal::Str(s.replacen(&from, &to, 1)))
            }
        }
        "replaceAll" => {
            let to = args.get(1).map(val_to_display).unwrap_or_default();
            if let Some(VmVal::Regex {
                pattern,
                case_insensitive,
                multiline,
                ..
            }) = args.first()
            {
                let re = compile_regex(pattern, *case_insensitive, *multiline)?;
                Ok(VmVal::Str(re.replace_all(s, to.as_str()).to_string()))
            } else {
                let from = args.first().map(val_to_display).unwrap_or_default();
                Ok(VmVal::Str(s.replace(&from, &to)))
            }
        }
        "toLowerCase" => Ok(VmVal::Str(s.to_ascii_lowercase())),
        "toUpperCase" => Ok(VmVal::Str(s.to_ascii_uppercase())),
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
                        let items: Vec<VmVal> = caps
                            .iter()
                            .map(|m| match m {
                                Some(mm) => VmVal::Str(mm.as_str().to_string()),
                                None => VmVal::Null,
                            })
                            .collect();
                        Ok(VmVal::Arr(Rc::new(RefCell::new(items))))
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
                let items: Vec<VmVal> = caps
                    .iter()
                    .map(|m| match m {
                        Some(mm) => VmVal::Str(mm.as_str().to_string()),
                        None => VmVal::Null,
                    })
                    .collect();
                Ok(VmVal::Arr(Rc::new(RefCell::new(items))))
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

fn bind_pattern(pat: &Pattern, val: VmVal, env: &Env) {
    match pat {
        Pattern::Ident(name) => {
            env.borrow_mut().vars.insert(name.clone(), val);
        }
        Pattern::Obj(fields) => {
            let map_opt = match val {
                VmVal::Obj(m) => Some(m),
                _ => None,
            };
            for (key, alias) in fields {
                let v = map_opt
                    .as_ref()
                    .and_then(|m| m.borrow().get(key).cloned())
                    .unwrap_or(VmVal::Null);
                env.borrow_mut().vars.insert(alias.clone(), v);
            }
        }
        Pattern::Arr(names) => {
            let arr_opt = match val {
                VmVal::Arr(a) => Some(a),
                _ => None,
            };
            for (idx, name) in names.iter().enumerate() {
                let v = arr_opt
                    .as_ref()
                    .and_then(|a| a.borrow().get(idx).cloned())
                    .unwrap_or(VmVal::Null);
                env.borrow_mut().vars.insert(name.clone(), v);
            }
        }
    }
}

fn apply_assign_op(op: AssignOp, cur: VmVal, rval: VmVal) -> VmVal {
    match op {
        AssignOp::Set => rval,
        AssignOp::Add => add_vals(&cur, &rval),
        AssignOp::Sub => VmVal::Num(as_num(&cur) - as_num(&rval)),
        AssignOp::Mul => VmVal::Num(as_num(&cur) * as_num(&rval)),
        AssignOp::Div => {
            let d = as_num(&rval);
            if d == 0.0 {
                VmVal::Num(0.0)
            } else {
                VmVal::Num(as_num(&cur) / d)
            }
        }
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
            let i = as_num(idx) as isize;
            let b = arr.borrow();
            if i >= 0 && (i as usize) < b.len() {
                Ok(b[i as usize].clone())
            } else {
                Ok(VmVal::Null)
            }
        }
        VmVal::Obj(map) => {
            let k = val_to_display(idx);
            Ok(map.borrow().get(&k).cloned().unwrap_or(VmVal::Null))
        }
        VmVal::Str(s) => {
            let i = as_num(idx) as isize;
            if i >= 0 {
                Ok(s.chars()
                    .nth(i as usize)
                    .map(|c| VmVal::Str(c.to_string()))
                    .unwrap_or(VmVal::Null))
            } else {
                Ok(VmVal::Null)
            }
        }
        _ => Ok(VmVal::Null),
    }
}

fn eval_member(obj: &VmVal, prop: &str) -> VmVal {
    match obj {
        VmVal::Arr(arr) if prop == "length" => VmVal::Num(arr.borrow().len() as f64),
        VmVal::Str(s) if prop == "length" => VmVal::Num(s.chars().count() as f64),
        VmVal::Obj(map) => {
            if let Some(v) = map.borrow().get(prop) {
                return v.clone();
            }
            if prop == "length" {
                if let Some(VmVal::Str(c)) = map.borrow().get("content") {
                    return VmVal::Num(c.chars().count() as f64);
                }
            }
            VmVal::Null
        }
        _ => VmVal::Null,
    }
}

fn tool_output_to_vm(out: &VmToolOutput) -> VmVal {
    let mut map = BTreeMap::new();
    map.insert("ok".into(), VmVal::Bool(!out.is_error));
    map.insert("is_error".into(), VmVal::Bool(out.is_error));
    map.insert("content".into(), VmVal::Str(out.content.clone()));
    VmVal::Obj(Rc::new(RefCell::new(map)))
}

fn vm_to_json(v: &VmVal) -> Value {
    match v {
        VmVal::Null => Value::Null,
        VmVal::Bool(b) => json!(b),
        VmVal::Num(n) => {
            if n.is_finite()
                && n.fract() == 0.0
                && *n >= (i64::MIN as f64)
                && *n <= (i64::MAX as f64)
            {
                json!(*n as i64)
            } else {
                json!(n)
            }
        }
        VmVal::Str(s) => json!(s),
        VmVal::Arr(arr) => Value::Array(arr.borrow().iter().map(vm_to_json).collect()),
        VmVal::Obj(map) => {
            let mut obj = serde_json::Map::new();
            for (k, val) in map.borrow().iter() {
                obj.insert(k.clone(), vm_to_json(val));
            }
            Value::Object(obj)
        }
        _ => Value::Null,
    }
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
        VmVal::Str(s) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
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
            } else {
                n.to_string()
            }
        }
        VmVal::Str(s) => s.clone(),
        other => serde_json::to_string(&vm_to_json(other)).unwrap_or_else(|_| "null".into()),
    }
}

fn add_vals(l: &VmVal, r: &VmVal) -> VmVal {
    match (l, r) {
        (VmVal::Str(a), _) | (_, VmVal::Str(a)) => {
            let _ = a;
            VmVal::Str(format!("{}{}", val_to_display(l), val_to_display(r)))
        }
        _ => VmVal::Num(as_num(l) + as_num(r)),
    }
}

fn vals_equal(l: &VmVal, r: &VmVal) -> bool {
    match (l, r) {
        (VmVal::Null, VmVal::Null) => true,
        (VmVal::Bool(a), VmVal::Bool(b)) => a == b,
        (VmVal::Num(a), VmVal::Num(b)) => (a - b).abs() < f64::EPSILON,
        (VmVal::Str(a), VmVal::Str(b)) => a == b,
        _ => false,
    }
}

fn cmp_vals(l: &VmVal, r: &VmVal) -> i8 {
    match (l, r) {
        (VmVal::Str(a), VmVal::Str(b)) => a.cmp(b) as i8,
        _ => {
            let na = as_num(l);
            let nb = as_num(r);
            if na < nb {
                -1
            } else if na > nb {
                1
            } else {
                0
            }
        }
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
