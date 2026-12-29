//! Line-oriented Blood formatter.
//!
//! The formatter is deliberately conservative: it never reflows code across
//! lines, it only
//!   * re-indents each line from delimiter nesting (`{`, `(`, `[`),
//!   * normalises spacing between tokens on a line,
//!   * trims trailing whitespace and collapses runs of blank lines,
//!   * guarantees a single trailing newline.
//!
//! Every literal (including multi-line block/raw strings), comment and
//! identifier is preserved byte-for-byte, so formatting cannot change what a
//! program means. The transform is deterministic and idempotent.

use crate::lexer::{lex, Token, TokenKind};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatOptions {
    pub indent_width: usize,
    pub use_tabs: bool,
    pub max_blank_lines: usize,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            indent_width: 4,
            use_tabs: false,
            max_blank_lines: 1,
        }
    }
}

/// Replacement for whole physical lines `start_line..=end_line` (0-based).
/// `text` never contains the final line terminator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineReplacement {
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
}

const KEYWORDS: &[&str] = &[
    "namespace",
    "struct",
    "enum",
    "const",
    "test",
    "prop",
    "trait",
    "impl",
    "type",
    "service",
    "shareable",
    "extern",
    "default",
    "layer",
    "bundle",
    "linear",
    "dyn",
    "requires",
    "ensures",
    "needs",
    "fails",
    "where",
    "let",
    "mut",
    "move",
    "view",
    "is",
    "in",
    "from",
    "catch",
    "provide",
    "defer",
    "errdefer",
    "fn",
    "if",
    "else",
    "match",
    "loop",
    "while",
    "for",
    "continue",
    "return",
    "break",
    "try",
    "assert",
    "fail",
    "scope",
    "fork",
    "all",
    "race",
    "race_ok",
    "with_timeout",
    "quote",
    "pub",
    "priv",
    "as",
];

const BINARY_OPS: &[&str] = &[
    "+", "-", "*", "/", "%", "==", "!=", "<", ">", "<=", ">=", "&&", "||", "&", "|", "^", "<<",
    ">>", "=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<=", ">>=", "??", "->", "=>",
];

const RANGES: &[&str] = &["..", "..=", "..."];

const CONTINUATION_START_OPS: &[&str] = &[
    "+", "-", "*", "/", "%", "==", "!=", "<", ">", "<=", ">=", "&&", "||", "??", "&", "|", "^",
    "<<", ">>", "=>", "->",
];

const PREV_CONTINUATION_OPS: &[&str] = &[
    "=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<=", ">>=", "+", "-", "*", "/", "%",
    "==", "!=", "<", ">", "<=", ">=", "&&", "||", "&", "|", "^", "<<", ">>", "??", "=>", "->",
];

fn is_keyword(s: &str) -> bool {
    KEYWORDS.contains(&s)
}

fn is_ident_value(t: &Token) -> bool {
    t.kind == TokenKind::Ident && !is_keyword(&t.text)
}

fn is_binary(s: &str) -> bool {
    BINARY_OPS.contains(&s)
}

fn is_range(s: &str) -> bool {
    RANGES.contains(&s)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ann {
    Normal,
    GenericOpen,
    GenericClose,
    UnaryPrefix,
    PipeOpen,
    PipeClose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delim {
    Brace,
    Paren,
    Bracket,
}

fn closer_delim(s: &str) -> Option<Delim> {
    match s {
        "}" => Some(Delim::Brace),
        ")" => Some(Delim::Paren),
        "]" => Some(Delim::Bracket),
        _ => None,
    }
}

struct LogicalLine {
    tokens: Vec<Token>,
    start_phys: usize,
    end_phys: usize,
}

fn split_lines(tokens: Vec<Token>) -> Vec<LogicalLine> {
    let mut lines = Vec::new();
    let mut cur: Vec<Token> = Vec::new();
    let mut phys = 0usize;
    let mut cur_start = 0usize;
    for t in tokens {
        if t.kind == TokenKind::Newline {
            lines.push(LogicalLine {
                tokens: std::mem::take(&mut cur),
                start_phys: cur_start,
                end_phys: phys,
            });
            phys += 1;
            cur_start = phys;
        } else {
            if t.kind == TokenKind::Str {
                phys += t.text.bytes().filter(|b| *b == b'\n').count();
            }
            cur.push(t);
        }
    }
    if !cur.is_empty() {
        lines.push(LogicalLine {
            tokens: cur,
            start_phys: cur_start,
            end_phys: phys,
        });
    }
    lines
}

fn detect_eol(src: &str) -> &'static str {
    match src.find('\n') {
        Some(i) if i > 0 && src.as_bytes()[i - 1] == b'\r' => "\r\n",
        _ => "\n",
    }
}

// ---------------------------------------------------------------------------
// Annotations: generics, unary prefixes, pipe closures
// ---------------------------------------------------------------------------

fn follow_ok(tokens: &[Token], idx: usize, allow_ident: bool) -> bool {
    let Some(tok) = tokens.get(idx) else {
        return true;
    };
    match tok.kind {
        TokenKind::Comment => true,
        TokenKind::Ident => {
            allow_ident
                || matches!(
                    tok.text.as_str(),
                    "where" | "needs" | "fails" | "requires" | "ensures"
                )
        }
        TokenKind::Punct => matches!(
            tok.text.as_str(),
            "(" | ")"
                | ","
                | "{"
                | "}"
                | "["
                | "]"
                | ":"
                | ";"
                | "."
                | "::"
                | "?"
                | ">"
                | ">>"
                | ">="
                | ">>="
                | "="
                | "->"
                | "=>"
                | "+"
                | "|"
        ),
        _ => false,
    }
}

/// Like [`follow_ok`] but for tokens that close the outermost generic and
/// leave an `=` behind (`>=`, `>>=`), so an assignment expression follows.
fn follow_ok_assign(tokens: &[Token], idx: usize, allow_ident: bool) -> bool {
    let Some(tok) = tokens.get(idx) else {
        return true;
    };
    match tok.kind {
        TokenKind::Comment | TokenKind::Number | TokenKind::Str => true,
        TokenKind::Ident => {
            if allow_ident {
                return true;
            }
            // `let x: Foo<T>=Bar.new()` / `=value`: constructors are upper-case,
            // and keyword-led expressions are unambiguous. A lower-case bare
            // identifier after `>` without a space is almost always a
            // comparison (`a<b>=c`), so it is rejected.
            tok.text
                .chars()
                .next()
                .map(|c| c.is_ascii_uppercase())
                .unwrap_or(false)
                || matches!(
                    tok.text.as_str(),
                    "if" | "match" | "true" | "false" | "self" | "move" | "quote" | "fn" | "not"
                )
        }
        TokenKind::Punct => matches!(
            tok.text.as_str(),
            "(" | "[" | "{" | "." | "&" | "*" | "-" | "!" | "|" | "<" | "@"
        ),
        _ => false,
    }
}

fn is_generic_open(tokens: &[Token], i: usize) -> bool {
    if i == 0 || tokens[i].kind != TokenKind::Punct || tokens[i].text != "<" {
        return false;
    }
    let prev = &tokens[i - 1];
    if prev.kind != TokenKind::Ident {
        return false;
    }
    let allow_ident_follow = prev.text == "impl";
    if !allow_ident_follow && !is_ident_value(prev) {
        return false;
    }
    let mut depth: i32 = 1;
    let mut j = i + 1;
    while j < tokens.len() {
        let tok = &tokens[j];
        match tok.kind {
            TokenKind::Comment | TokenKind::Newline | TokenKind::Str => return false,
            TokenKind::Number => {}
            TokenKind::Punct => match tok.text.as_str() {
                "<" => depth += 1,
                ">" => {
                    depth -= 1;
                    if depth == 0 {
                        return follow_ok(tokens, j + 1, allow_ident_follow);
                    }
                }
                ">>" => {
                    if depth <= 2 {
                        return follow_ok(tokens, j + 1, allow_ident_follow);
                    }
                    depth -= 2;
                }
                ">>=" => {
                    if depth <= 2 {
                        return follow_ok_assign(tokens, j + 1, allow_ident_follow);
                    }
                    return false;
                }
                ">=" => {
                    if depth <= 1 {
                        return follow_ok_assign(tokens, j + 1, allow_ident_follow);
                    }
                    return false;
                }
                "{" | "}" | ";" | "=>" | "=" | "&&" | "||" | "==" | "!=" | "<=" | "??" | ".."
                | "..=" | "..." | "+=" | "-=" | "*=" | "/=" | "%=" | "&=" | "|=" | "^=" | "<<="
                | "|" => return false,
                _ => {}
            },
            TokenKind::Ident => {
                if matches!(
                    tok.text.as_str(),
                    "let"
                        | "if"
                        | "else"
                        | "match"
                        | "while"
                        | "for"
                        | "return"
                        | "break"
                        | "continue"
                        | "in"
                        | "is"
                        | "fail"
                        | "assert"
                        | "try"
                        | "catch"
                        | "mut"
                        | "move"
                        | "provide"
                        | "defer"
                        | "errdefer"
                ) {
                    return false;
                }
            }
        }
        j += 1;
    }
    false
}

fn expr_start(tokens: &[Token], anns: &[Ann], i: usize) -> bool {
    if i == 0 {
        return true;
    }
    let p = i - 1;
    match anns[p] {
        Ann::UnaryPrefix | Ann::PipeOpen | Ann::GenericOpen | Ann::PipeClose => return true,
        Ann::GenericClose => return false,
        Ann::Normal => {}
    }
    let pt = &tokens[p];
    match pt.kind {
        TokenKind::Punct => matches!(
            pt.text.as_str(),
            "(" | "["
                | "{"
                | ","
                | ";"
                | ":"
                | "=>"
                | "->"
                | ".."
                | "..="
                | "..."
                | "@"
                | "#"
                | "+"
                | "-"
                | "*"
                | "/"
                | "%"
                | "=="
                | "!="
                | "<"
                | ">"
                | "<="
                | ">="
                | "&&"
                | "||"
                | "&"
                | "|"
                | "^"
                | "<<"
                | ">>"
                | "="
                | "+="
                | "-="
                | "*="
                | "/="
                | "%="
                | "&="
                | "|="
                | "^="
                | "<<="
                | ">>="
                | "??"
        ),
        TokenKind::Ident => {
            is_keyword(&pt.text) && !matches!(pt.text.as_str(), "true" | "false" | "self")
        }
        _ => false,
    }
}

/// Splits `>>` / `>>=` / `>=` into individual generic closers where the
/// generic stack says they close type-argument lists, then annotates unary
/// operators and pipe closures.
fn parse_line(raw: &[Token]) -> (Vec<Token>, Vec<Ann>) {
    let mut tokens: Vec<Token> = Vec::with_capacity(raw.len());
    let mut anns: Vec<Ann> = Vec::with_capacity(raw.len());
    let mut gen_depth: usize = 0;

    let mut i = 0usize;
    while i < raw.len() {
        let t = &raw[i];
        if t.kind == TokenKind::Punct {
            match t.text.as_str() {
                "<" if is_generic_open(raw, i) => {
                    tokens.push(t.clone());
                    anns.push(Ann::GenericOpen);
                    gen_depth += 1;
                    i += 1;
                    continue;
                }
                ">" if gen_depth > 0 => {
                    tokens.push(t.clone());
                    anns.push(Ann::GenericClose);
                    gen_depth -= 1;
                    i += 1;
                    continue;
                }
                ">>" if gen_depth >= 2 => {
                    for _ in 0..2 {
                        tokens.push(Token::new(TokenKind::Punct, ">", t.space_before));
                        anns.push(Ann::GenericClose);
                    }
                    gen_depth -= 2;
                    i += 1;
                    continue;
                }
                ">>=" if gen_depth >= 2 => {
                    for _ in 0..2 {
                        tokens.push(Token::new(TokenKind::Punct, ">", t.space_before));
                        anns.push(Ann::GenericClose);
                    }
                    tokens.push(Token::new(TokenKind::Punct, "=", false));
                    anns.push(Ann::Normal);
                    gen_depth -= 2;
                    i += 1;
                    continue;
                }
                ">=" if gen_depth >= 1 => {
                    tokens.push(Token::new(TokenKind::Punct, ">", t.space_before));
                    anns.push(Ann::GenericClose);
                    tokens.push(Token::new(TokenKind::Punct, "=", false));
                    anns.push(Ann::Normal);
                    gen_depth -= 1;
                    i += 1;
                    continue;
                }
                _ => {}
            }
        }
        tokens.push(t.clone());
        anns.push(Ann::Normal);
        i += 1;
    }

    // Unary prefixes.
    let mut in_pipe = false;
    for i in 0..tokens.len() {
        if tokens[i].kind != TokenKind::Punct || anns[i] != Ann::Normal {
            continue;
        }
        let text = tokens[i].text.clone();
        match text.as_str() {
            "!" | "~" => anns[i] = Ann::UnaryPrefix,
            "-" | "+" | "*" | "&" => {
                if expr_start(&tokens, &anns, i) {
                    anns[i] = Ann::UnaryPrefix;
                }
            }
            "|" => {
                if !in_pipe && expr_start(&tokens, &anns, i) {
                    anns[i] = Ann::PipeOpen;
                    in_pipe = true;
                } else if in_pipe {
                    anns[i] = Ann::PipeClose;
                    in_pipe = false;
                }
            }
            _ => {}
        }
    }

    (tokens, anns)
}

// ---------------------------------------------------------------------------
// Spacing
// ---------------------------------------------------------------------------

fn would_merge(p: &str, c: &str, pa: Ann, ca: Ann) -> bool {
    if p.is_empty() || c.is_empty() {
        return false;
    }
    if pa == Ann::GenericClose && ca == Ann::GenericClose {
        // `Vec<Vec<u64>>` keeps its two closers adjacent.
        return false;
    }
    if p == "/" && c.starts_with('/') {
        return true;
    }
    let boundary = p.len();
    for op in [
        "<<=", ">>=", "...", "..=", "..", "::", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||",
        "??", "->", "=>", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=",
    ] {
        if op.len() > boundary && p.len() + c.len() >= op.len() {
            let mut combined = String::with_capacity(p.len() + c.len());
            combined.push_str(p);
            combined.push_str(c);
            if combined.starts_with(op) {
                return true;
            }
        }
    }
    false
}

fn needs_space(tokens: &[Token], anns: &[Ann], i: usize) -> bool {
    if i == 0 {
        return false;
    }
    let a = &tokens[i];
    let b = &tokens[i - 1];
    let pa = anns[i - 1];
    let ca = anns[i];

    // Safety: never glue two tokens into a different operator or comment.
    if would_merge(&b.text, &a.text, pa, ca) {
        return true;
    }
    let a_punct = a.kind == TokenKind::Punct;
    let b_punct = b.kind == TokenKind::Punct;

    // Attributes / pins: `@derive`, `@#abc`.
    if b_punct && (b.text == "@" || b.text == "#") {
        return false;
    }
    if b.kind == TokenKind::Comment {
        return false;
    }
    // After prefix operators and openings: tight.
    if matches!(pa, Ann::UnaryPrefix | Ann::PipeOpen | Ann::GenericOpen) {
        return false;
    }
    if ca == Ann::GenericClose || ca == Ann::PipeClose || ca == Ann::GenericOpen {
        return false;
    }
    // No space before closers, commas, semicolons and postfix `?`.
    if a_punct && matches!(a.text.as_str(), ")" | "]" | "," | ";" | "?") {
        return false;
    }
    if a_punct && a.text == "}" {
        return !(b_punct && b.text == "{");
    }
    // Open parens/brackets hug their contents; `{` hugs only `}`.
    if b_punct && (b.text == "(" || b.text == "[") {
        return false;
    }
    if b_punct && b.text == "{" {
        return !(a_punct && a.text == "}");
    }
    if b_punct && (b.text == "," || b.text == ";") {
        return true;
    }
    // Colons (`name: T`, `key: value`).
    if a_punct && a.text == ":" {
        return false;
    }
    if b_punct && b.text == ":" {
        return true;
    }
    if (a_punct && a.text == "::") || (b_punct && b.text == "::") {
        return false;
    }
    // Member access and tuple index.
    if b_punct && b.text == "." {
        return false;
    }
    if a_punct && a.text == "." {
        let tight = matches!(b.kind, TokenKind::Number)
            || pa == Ann::GenericClose
            || (b.kind == TokenKind::Ident && !is_keyword(&b.text))
            || (b_punct && matches!(b.text.as_str(), ")" | "]" | "}" | "?"));
        if tight {
            return false;
        }
        // e.g. `is .Some(x)`, `return .None`, `let .Some(v)` -> fall through to space.
        return true;
    }
    // Calls and indexing hug the callee; control keywords keep a space.
    if a_punct && a.text == "(" {
        if b.kind == TokenKind::Ident {
            return is_keyword(&b.text) && b.text != "fn";
        }
        if pa == Ann::GenericClose || b_punct && matches!(b.text.as_str(), ")" | "]") {
            return false;
        }
        return true;
    }
    if a_punct && a.text == "[" {
        if is_ident_value(b)
            || pa == Ann::GenericClose
            || (b_punct && matches!(b.text.as_str(), ")" | "]" | "?"))
        {
            return false;
        }
        return true;
    }
    // Ranges (`0..n`, `1..=n`, `[a, ..]`, `S { ..base }`).
    if a_punct && is_range(&a.text) {
        let tight_before = matches!(
            b.kind,
            TokenKind::Ident | TokenKind::Number | TokenKind::Str
        ) && !(b.kind == TokenKind::Ident && is_keyword(&b.text))
            || pa == Ann::GenericClose
            || (b_punct && matches!(b.text.as_str(), ")" | "]" | "}"));
        return !tight_before;
    }
    if b_punct && is_range(&b.text) {
        return !(matches!(
            a.kind,
            TokenKind::Ident | TokenKind::Number | TokenKind::Str
        ) && !(a.kind == TokenKind::Ident && is_keyword(&a.text))
            || a_punct && matches!(a.text.as_str(), ")" | "]" | "?"));
    }
    // Pipe closures: `|x| x + 1`.
    if ca == Ann::PipeOpen {
        return true;
    }
    // Binary operators get a space on both sides.
    if a_punct && is_binary(&a.text) {
        return true;
    }
    if b_punct && pa == Ann::Normal && is_binary(&b.text) {
        return true;
    }
    // Tagged strings written adjacent (`sql"..."`) stay adjacent.
    if a.kind == TokenKind::Str
        && b.kind == TokenKind::Ident
        && !a.space_before
        && !is_keyword(&b.text)
    {
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// State machine
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct PrevInfo {
    last_text: String,
    last_kind: TokenKind,
    last_ann: Ann,
}

struct FmtState {
    stack: Vec<Delim>,
    prev: Option<PrevInfo>,
}

impl FmtState {
    fn new() -> Self {
        Self {
            stack: Vec::new(),
            prev: None,
        }
    }
}

fn prev_ends_value(p: &PrevInfo) -> bool {
    match p.last_kind {
        TokenKind::Ident => !is_keyword(&p.last_text),
        TokenKind::Number | TokenKind::Str => true,
        TokenKind::Punct => {
            p.last_ann == Ann::GenericClose || matches!(p.last_text.as_str(), ")" | "]" | "}" | "?")
        }
        _ => false,
    }
}

fn continuation_extra(tokens: &[Token], anns: &[Ann], prev: Option<&PrevInfo>) -> usize {
    let Some(prev) = prev else {
        return 0;
    };
    let first = &tokens[0];
    if first.is_punct(".") {
        let next_lower = tokens
            .get(1)
            .map(|t| {
                t.kind == TokenKind::Ident
                    && t.text
                        .chars()
                        .next()
                        .map(|c| c.is_ascii_lowercase() || c == '_')
                        .unwrap_or(false)
            })
            .unwrap_or(false);
        if next_lower && prev_ends_value(prev) {
            return 1;
        }
        return 0;
    }
    if first.kind == TokenKind::Punct
        && anns[0] == Ann::Normal
        && CONTINUATION_START_OPS.contains(&first.text.as_str())
    {
        return 1;
    }
    if prev.last_kind == TokenKind::Punct
        && prev.last_ann == Ann::Normal
        && PREV_CONTINUATION_OPS.contains(&prev.last_text.as_str())
    {
        return 1;
    }
    0
}

fn line_indent(tokens: &[Token], anns: &[Ann], state: &FmtState) -> usize {
    let base = state.stack.len();
    let mut virt = state.stack.clone();
    let mut k = 0usize;
    for t in tokens {
        if t.kind == TokenKind::Punct {
            if let Some(d) = closer_delim(&t.text) {
                if virt.last() == Some(&d) {
                    virt.pop();
                    k += 1;
                    continue;
                }
            }
        }
        break;
    }
    let level = base.saturating_sub(k);
    if k == 0 {
        level + continuation_extra(tokens, anns, state.prev.as_ref())
    } else {
        level
    }
}

fn apply_delims(stack: &mut Vec<Delim>, tokens: &[Token]) {
    for t in tokens {
        if t.kind != TokenKind::Punct {
            continue;
        }
        match t.text.as_str() {
            "{" => stack.push(Delim::Brace),
            "(" => stack.push(Delim::Paren),
            "[" => stack.push(Delim::Bracket),
            "}" => pop_to(stack, Delim::Brace),
            ")" => pop_to(stack, Delim::Paren),
            "]" => pop_to(stack, Delim::Bracket),
            _ => {}
        }
    }
}

fn pop_to(stack: &mut Vec<Delim>, d: Delim) {
    if let Some(pos) = stack.iter().rposition(|x| *x == d) {
        stack.truncate(pos);
    }
}

fn prev_info(tokens: &[Token], anns: &[Ann]) -> PrevInfo {
    let i = tokens.len() - 1;
    PrevInfo {
        last_text: tokens[i].text.clone(),
        last_kind: tokens[i].kind,
        last_ann: anns[i],
    }
}

fn indent_string(level: usize, opts: &FormatOptions) -> String {
    if opts.use_tabs {
        "\t".repeat(level)
    } else {
        " ".repeat(level * opts.indent_width)
    }
}

fn emit_line(tokens: &[Token], anns: &[Ann], level: usize, opts: &FormatOptions) -> String {
    let mut out = indent_string(level, opts);
    for (i, t) in tokens.iter().enumerate() {
        if i > 0 && needs_space(tokens, anns, i) {
            out.push(' ');
        }
        out.push_str(&t.text);
    }
    out
}

fn is_comment_only(tokens: &[Token]) -> bool {
    !tokens.is_empty() && tokens.iter().all(|t| t.kind == TokenKind::Comment)
}

/// Formats `lines`, mutating `state`. When `keep_outer_blanks` is true (range
/// formatting) leading/trailing blank lines inside the slice are preserved up
/// to `max_blank_lines`.
fn format_block(
    lines: &[LogicalLine],
    state: &mut FmtState,
    opts: &FormatOptions,
    keep_outer_blanks: bool,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut pending_blank = 0usize;
    let mut last_ends_open = false;

    for line in lines {
        if line.tokens.is_empty() {
            pending_blank += 1;
            continue;
        }
        let (tokens, anns) = parse_line(&line.tokens);
        let comment_only = is_comment_only(&tokens);
        let first_is_close = tokens
            .first()
            .map(|t| matches!(t.text.as_str(), "}" | ")" | "]"))
            .unwrap_or(false);

        let mut allowed = pending_blank.min(opts.max_blank_lines);
        if out.is_empty() && !keep_outer_blanks {
            allowed = 0;
        }
        if last_ends_open || first_is_close {
            allowed = 0;
        }
        for _ in 0..allowed {
            out.push(String::new());
        }
        pending_blank = 0;

        let level = line_indent(&tokens, &anns, state);
        out.push(emit_line(&tokens, &anns, level, opts));
        apply_delims(&mut state.stack, &tokens);
        last_ends_open = tokens.last().map(|t| t.is_punct("{")).unwrap_or(false);
        if !comment_only {
            state.prev = Some(prev_info(&tokens, &anns));
        }
    }

    if keep_outer_blanks && !out.is_empty() && !last_ends_open {
        let allowed = pending_blank.min(opts.max_blank_lines);
        for _ in 0..allowed {
            out.push(String::new());
        }
    }
    out
}

/// Formats a whole document.
pub fn format_text(src: &str, opts: &FormatOptions) -> String {
    let eol = detect_eol(src);
    let lines = split_lines(lex(src));
    if lines.is_empty() {
        return String::new();
    }
    let mut state = FmtState::new();
    let out_lines = format_block(&lines, &mut state, opts, false);
    if out_lines.is_empty() {
        return String::new();
    }
    let mut out = out_lines.join(eol);
    out.push_str(eol);
    out
}

/// Formats whole physical lines `start_line..=end_line` (0-based, inclusive)
/// and returns the replacement text for them. Returns `None` when the range
/// slices through a multi-line literal.
pub fn format_range(
    src: &str,
    start_line: usize,
    end_line: usize,
    opts: &FormatOptions,
) -> Option<LineReplacement> {
    if end_line < start_line {
        return None;
    }
    let eol = detect_eol(src);
    let lines = split_lines(lex(src));
    if lines.is_empty() {
        return None;
    }
    // Reject ranges that cut through a logical line (multi-line literal).
    if lines
        .iter()
        .any(|l| l.start_phys < start_line && l.end_phys >= start_line)
    {
        return None;
    }
    if lines
        .iter()
        .any(|l| l.start_phys <= end_line && l.end_phys > end_line)
    {
        return None;
    }
    let first = lines.iter().position(|l| l.start_phys == start_line)?;
    let last = lines
        .iter()
        .rposition(|l| l.end_phys == end_line && l.start_phys >= start_line)?;
    if first > last {
        return None;
    }

    let mut state = FmtState::new();
    for l in &lines[..first] {
        if l.tokens.is_empty() {
            continue;
        }
        let (tokens, anns) = parse_line(&l.tokens);
        apply_delims(&mut state.stack, &tokens);
        if !is_comment_only(&tokens) {
            state.prev = Some(prev_info(&tokens, &anns));
        }
    }
    let out = format_block(&lines[first..=last], &mut state, opts, true);
    Some(LineReplacement {
        start_line,
        end_line,
        text: out.join(eol),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(src: &str) -> String {
        format_text(src, &FormatOptions::default())
    }

    #[test]
    fn formats_function_and_spacing() {
        let src = "fn  greet( name:str)->str{\n\"hello, $name\"\n}\n";
        assert_eq!(
            fmt(src),
            "fn greet(name: str) -> str {\n    \"hello, $name\"\n}\n"
        );
    }

    #[test]
    fn handles_generics_and_ranges() {
        let src =
            "pub fn sum<T:Show+Eq>(xs:Vec<T>)->u64{\nlet t=0\nfor i in 0..xs.len(){t+=i}\nt\n}\n";
        // Line-oriented: a block written on one line stays on one line.
        assert_eq!(
            fmt(src),
            "pub fn sum<T: Show + Eq>(xs: Vec<T>) -> u64 {\n    let t = 0\n    for i in 0..xs.len() { t += i }\n    t\n}\n"
        );
        // The same block spread over lines is indented structurally.
        let multi = "pub fn sum<T:Show+Eq>(xs:Vec<T>)->u64{\nlet t=0\nfor i in 0..xs.len(){\nt+=i\n}\nt\n}\n";
        assert_eq!(
            fmt(multi),
            "pub fn sum<T: Show + Eq>(xs: Vec<T>) -> u64 {\n    let t = 0\n    for i in 0..xs.len() {\n        t += i\n    }\n    t\n}\n"
        );
        assert_eq!(fmt(&fmt(multi)), fmt(multi));
    }

    #[test]
    fn nested_generics_keep_closers_together() {
        let src =
            "let m:Map<str,Vec<Vec<u64>>>=Map.new<str,Vec<Vec<u64>>>()\nlet x=foo<Bar<Baz>>(a)\n";
        let out = fmt(src);
        assert!(
            out.contains("Map<str, Vec<Vec<u64>>> = Map.new<str, Vec<Vec<u64>>>()"),
            "{out}"
        );
        assert!(out.contains("foo<Bar<Baz>>(a)"), "{out}");
        // No space between the generic callee and its arguments / field access.
        let src2 =
            "let v:Vec<Vec<u64>>=Vec.new<Vec<u64>>()\nlet n=v.len()\nlet p=Box<Foo<Bar>>.new(1)\n";
        let out2 = fmt(src2);
        assert!(
            out2.contains("let v: Vec<Vec<u64>> = Vec.new<Vec<u64>>()"),
            "{out2}"
        );
        assert!(out2.contains("let n = v.len()"), "{out2}");
        assert!(out2.contains("Box<Foo<Bar>>.new(1)"), "{out2}");
        assert_eq!(fmt(&out2), out2, "idempotent: {out2}");
        // Two levels closed by `>>=` followed by an upper-case constructor.
        let src3 = "let m:Map<str,Vec<u64>>=Map.new<str,Vec<u64>>()\n";
        let out3 = fmt(src3);
        assert_eq!(
            out3,
            "let m: Map<str, Vec<u64>> = Map.new<str, Vec<u64>>()\n"
        );
        // Still not a generic: plain comparisons with `>=` / `>>` shift.
        let src4 = "let cmp=a<b>=c\nlet sh=x>>2\n";
        let out4 = fmt(src4);
        assert!(
            out4.contains("a<b >= c") || out4.contains("a < b >= c"),
            "{out4}"
        );
        assert_eq!(fmt(&out4), out4, "idempotent: {out4}");
    }

    #[test]
    fn comparisons_are_not_generics() {
        let src = "if a<b && c>d {\nfoo()\n}\nif count<limit{\nbar()\n}\n";
        let out = fmt(src);
        assert!(out.contains("if a < b && c > d {"), "{out}");
        assert!(out.contains("if count < limit {"), "{out}");
    }

    #[test]
    fn unary_and_binary_operators() {
        let src = "let a=-1\nlet b=x*-y\nlet c=!flag&&y!=0\nlet d=&mut xs\nlet e=*p+1\n";
        let out = fmt(src);
        assert!(out.contains("let a = -1"), "{out}");
        assert!(out.contains("let b = x * -y"), "{out}");
        assert!(out.contains("let c = !flag && y != 0"), "{out}");
        assert!(out.contains("let d = &mut xs"), "{out}");
        assert!(out.contains("let e = *p + 1"), "{out}");
    }

    #[test]
    fn match_arms_and_closures() {
        let src = "fn f(x:Option<u64>)->u64{\nmatch x{\n.Some(v)=>v,\n.None=>0,\n}\n}\nlet g=xs.filter{x=>x.ok}.len()\nlet h=|x:u64|->u64{x+1}\n";
        let out = fmt(src);
        let expected = "fn f(x: Option<u64>) -> u64 {\n    match x {\n        .Some(v) => v,\n        .None => 0,\n    }\n}\nlet g = xs.filter { x => x.ok }.len()\nlet h = |x: u64| -> u64 { x + 1 }\n";
        assert_eq!(out, expected);
    }

    #[test]
    fn member_chains_and_continuations() {
        let src = "let n=xs\n.filter{x=>x.ok}\n.len()\nlet total=base+\ntax+\nfee\n";
        let out = fmt(src);
        assert_eq!(
            out,
            "let n = xs\n    .filter { x => x.ok }\n    .len()\nlet total = base +\n    tax +\n    fee\n"
        );
    }

    #[test]
    fn multiline_calls_and_lists() {
        let src = "foo(\na,\nb,\n)\nlet xs=[\n1,\n2,\n]\n";
        let out = fmt(src);
        assert_eq!(
            out,
            "foo(\n    a,\n    b,\n)\nlet xs = [\n    1,\n    2,\n]\n"
        );
    }

    #[test]
    fn blank_lines_are_collapsed_and_trimmed() {
        let src = "\n\nfn f() {\n\n\n    let a = 1\n\n\n    a\n\n}\n\n\n";
        assert_eq!(fmt(src), "fn f() {\n    let a = 1\n\n    a\n}\n");
    }

    #[test]
    fn comments_stay_attached() {
        let src = "/// doc\nfn f(){// trailing\n// own line\nlet x=1//tail\nx}\n";
        let out = fmt(src);
        // Line-oriented: the trailing `}` of `x}` stays on its line.
        assert_eq!(
            out,
            "/// doc\nfn f() { // trailing\n    // own line\n    let x = 1 //tail\n    x }\n"
        );
        // Comment-only lines do not change the indentation state for the next line.
        let src2 = "fn g() {\n    foo() // note\n    // standalone\n    bar()\n}\n";
        assert_eq!(fmt(src2), src2);
        assert_eq!(fmt(&out), out);
    }

    #[test]
    fn strings_and_interpolation_untouched() {
        let src = "let s=\"hi ${name} (${format(\\\"x\\\", 1)}) $$\"\nlet r=r#\"raw \\\"q\\\"\"#\nlet b=\"\"\"line1\n  line2\"\"\"\n";
        let out = fmt(src);
        assert!(
            out.contains("\"hi ${name} (${format(\\\"x\\\", 1)}) $$\""),
            "{out}"
        );
        assert!(out.contains("r#\"raw \\\"q\\\"\"#"), "{out}");
        assert!(out.contains("\"\"\"line1\n  line2\"\"\""), "{out}");
    }

    #[test]
    fn crlf_is_preserved() {
        let src = "fn f(){\r\nlet x=1\r\n}\r\n";
        assert_eq!(fmt(src), "fn f() {\r\n    let x = 1\r\n}\r\n");
    }

    #[test]
    fn idempotent_and_token_preserving() {
        let samples = [
            "fn f(x:u64)->u64{x+1}\n",
            "pub struct S{a:u64,b:str}\nlet s=S{a:1,b:\"x\"}\n",
            "match x{.Some(v)=>v,.None=>0}\n",
            "@derive(Eq,Copy)\npub struct P{x:u64}\n",
            "let m:Map<str,Vec<u64>>=Map.new<str,Vec<u64>>()\n",
            "if a<b&&c>d{foo()}\n",
            "let s=\"hi ${user.name} (${u.age + 1})\"\n",
            "test \"greets\"{\nassert greet(\"x\")==\"hello, x\\n\"\n}\n",
        ];
        for s in samples {
            let once = fmt(s);
            let twice = fmt(&once);
            assert_eq!(once, twice, "not idempotent:\n{s}\n---\n{once}");
        }
    }

    #[test]
    fn range_formatting_only_touches_selection() {
        let src = "fn f() {\nlet a=1\nlet b   =   2\n}\n";
        let rep = format_range(src, 1, 1, &FormatOptions::default()).unwrap();
        assert_eq!(rep.start_line, 1);
        assert_eq!(rep.end_line, 1);
        assert_eq!(rep.text, "    let a = 1");

        // Ranges that cut a multi-line string are refused.
        let s = "let s=\"\"\"a\nb\"\"\"\n";
        assert!(format_range(s, 0, 0, &FormatOptions::default()).is_none());
    }
}

#[cfg(test)]
mod corpus_tests {
    use super::*;
    #[test]
    #[ignore = "set BLOOD_EXAMPLES to a directory of Blood examples"]
    fn examples_are_idempotent() {
        fn visit(path: &std::path::Path, count: &mut usize) {
            for entry in std::fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, count);
                } else if path.extension().is_some_and(|ext| ext == "blood") {
                    let source = std::fs::read_to_string(&path).unwrap();
                    let once = format_text(&source, &FormatOptions::default());
                    assert_eq!(
                        format_text(&once, &FormatOptions::default()),
                        once,
                        "{}",
                        path.display()
                    );
                    *count += 1;
                }
            }
        }
        let root = std::env::var("BLOOD_EXAMPLES").expect("BLOOD_EXAMPLES");
        let mut count = 0;
        visit(std::path::Path::new(&root), &mut count);
        assert!(count > 0);
        eprintln!("Verified {count} Blood examples");
    }
}
