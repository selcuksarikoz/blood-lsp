//! Lossless-enough Blood lexer for formatting and editor features.
//!
//! It understands every literal form the compiler accepts (plain strings with
//! `${...}` interpolation, raw strings `r#"..."#`, block strings `"""..."""`,
//! byte/C strings `b"..."`/`c"..."`, char literals), raw identifiers, comments
//! (`//`, `///`), numbers with suffixes and all multi-character operators.
//! Whitespace is dropped except for newlines and a `space_before` flag; every
//! token carries its byte span in the source text.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Ident,
    Number,
    Str,
    Comment,
    Newline,
    Punct,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub kind: TokenKind,
    pub text: String,
    /// True when spaces/tabs (but not a newline) immediately precede the token.
    pub space_before: bool,
    /// Byte offset of the first byte of the token in the source.
    pub start: usize,
    /// Byte offset one past the last byte of the token in the source.
    pub end: usize,
}

impl Token {
    pub fn new(kind: TokenKind, text: impl Into<String>, space_before: bool) -> Self {
        Self {
            kind,
            text: text.into(),
            space_before,
            start: 0,
            end: 0,
        }
    }

    pub fn is_punct(&self, s: &str) -> bool {
        self.kind == TokenKind::Punct && self.text == s
    }
}

/// Multi-character operators, longest first.
const OPERATORS: &[&str] = &[
    "<<=", ">>=", "...", "..=", "..", "::", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "??",
    "->", "=>", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=",
];

pub fn lex(src: &str) -> Vec<Token> {
    let b = src.as_bytes();
    let len = b.len();
    let mut out: Vec<Token> = Vec::new();
    let mut i = 0usize;
    let mut pending_space = false;

    while i < len {
        let c = b[i];
        match c {
            b' ' | b'\t' => {
                pending_space = true;
                i += 1;
            }
            b'\r' => {
                if i + 1 < len && b[i + 1] == b'\n' {
                    out.push(Token {
                        kind: TokenKind::Newline,
                        text: "\n".into(),
                        space_before: false,
                        start: i,
                        end: i + 2,
                    });
                    pending_space = false;
                    i += 2;
                } else {
                    pending_space = true;
                    i += 1;
                }
            }
            b'\n' => {
                out.push(Token {
                    kind: TokenKind::Newline,
                    text: "\n".into(),
                    space_before: false,
                    start: i,
                    end: i + 1,
                });
                pending_space = false;
                i += 1;
            }
            b'/' if i + 1 < len && b[i + 1] == b'/' => {
                let start = i;
                while i < len && b[i] != b'\n' && b[i] != b'\r' {
                    i += 1;
                }
                let text = src[start..i].trim_end();
                let end = start + text.len();
                out.push(Token {
                    kind: TokenKind::Comment,
                    text: text.into(),
                    space_before: pending_space,
                    start,
                    end,
                });
                pending_space = false;
            }
            b'"' => {
                let end = if b[i..].starts_with(b"\"\"\"") {
                    scan_block_string(b, i)
                } else {
                    scan_plain_string(b, i)
                };
                out.push(Token {
                    kind: TokenKind::Str,
                    text: src[i..end].into(),
                    space_before: pending_space,
                    start: i,
                    end,
                });
                pending_space = false;
                i = end;
            }
            b'b' | b'c' if i + 1 < len && b[i + 1] == b'"' => {
                let end = scan_escaped_string(b, i + 1);
                out.push(Token {
                    kind: TokenKind::Str,
                    text: src[i..end].into(),
                    space_before: pending_space,
                    start: i,
                    end,
                });
                pending_space = false;
                i = end;
            }
            b'r' => {
                let mut j = i + 1;
                while j < len && b[j] == b'#' {
                    j += 1;
                }
                if j < len && b[j] == b'"' {
                    // Raw string r"..." / r#"..."# / r##"..."##.
                    let hashes = j - (i + 1);
                    let end = scan_raw_string(b, j, hashes);
                    out.push(Token {
                        kind: TokenKind::Str,
                        text: src[i..end].into(),
                        space_before: pending_space,
                        start: i,
                        end,
                    });
                    pending_space = false;
                    i = end;
                } else if i + 2 < len && b[i + 1] == b'#' && is_ident_start(b[i + 2]) {
                    // Raw identifier r#name.
                    let mut k = i + 3;
                    while k < len && is_ident_continue(b[k]) {
                        k += 1;
                    }
                    out.push(Token {
                        kind: TokenKind::Ident,
                        text: src[i..k].into(),
                        space_before: pending_space,
                        start: i,
                        end: k,
                    });
                    pending_space = false;
                    i = k;
                } else {
                    let mut k = i + 1;
                    while k < len && is_ident_continue(b[k]) {
                        k += 1;
                    }
                    out.push(Token {
                        kind: TokenKind::Ident,
                        text: src[i..k].into(),
                        space_before: pending_space,
                        start: i,
                        end: k,
                    });
                    pending_space = false;
                    i = k;
                }
            }
            b'\'' => {
                if let Some(end) = scan_char(b, i) {
                    out.push(Token {
                        kind: TokenKind::Str,
                        text: src[i..end].into(),
                        space_before: pending_space,
                        start: i,
                        end,
                    });
                    pending_space = false;
                    i = end;
                } else {
                    out.push(Token {
                        kind: TokenKind::Punct,
                        text: "'".into(),
                        space_before: pending_space,
                        start: i,
                        end: i + 1,
                    });
                    pending_space = false;
                    i += 1;
                }
            }
            b'0'..=b'9' => {
                let end = scan_number(b, i);
                out.push(Token {
                    kind: TokenKind::Number,
                    text: src[i..end].into(),
                    space_before: pending_space,
                    start: i,
                    end,
                });
                pending_space = false;
                i = end;
            }
            _ if is_ident_start(c) || c >= 0x80 => {
                let mut k = i;
                while k < len && (is_ident_continue(b[k]) || b[k] >= 0x80) {
                    k += 1;
                }
                out.push(Token {
                    kind: TokenKind::Ident,
                    text: src[i..k].into(),
                    space_before: pending_space,
                    start: i,
                    end: k,
                });
                pending_space = false;
                i = k;
            }
            _ => {
                let mut matched = None;
                for op in OPERATORS {
                    if src[i..].starts_with(op) {
                        matched = Some(*op);
                        break;
                    }
                }
                let text = match matched {
                    Some(op) => op,
                    None => {
                        // Single ASCII punctuation byte; keep UTF-8 intact for anything else.
                        let ch_len = utf8_len(c);
                        &src[i..(i + ch_len).min(len)]
                    }
                };
                out.push(Token {
                    kind: TokenKind::Punct,
                    text: text.into(),
                    space_before: pending_space,
                    start: i,
                    end: i + text.len(),
                });
                pending_space = false;
                i += text.len();
            }
        }
    }
    out
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

fn is_ident_start(c: u8) -> bool {
    c == b'_' || c.is_ascii_alphabetic()
}

fn is_ident_continue(c: u8) -> bool {
    c == b'_' || c.is_ascii_alphanumeric()
}

fn scan_escaped_string(b: &[u8], quote: usize) -> usize {
    let len = b.len();
    let mut i = quote + 1;
    while i < len {
        match b[i] {
            b'\\' => i = (i + 2).min(len),
            b'"' => return i + 1,
            _ => i += 1,
        }
    }
    len
}

fn scan_plain_string(b: &[u8], quote: usize) -> usize {
    let len = b.len();
    let mut i = quote + 1;
    while i < len {
        match b[i] {
            b'\\' => i = (i + 2).min(len),
            b'"' => return i + 1,
            b'$' if i + 1 < len && b[i + 1] == b'{' => {
                i = skip_interpolation(b, i + 2);
            }
            _ => i += 1,
        }
    }
    len
}

/// Scans the inside of `${ ... }` starting right after `${`; returns the index
/// just past the matching `}` (or EOF). Handles nested braces, strings,
/// comments and char literals in the interpolated expression.
fn skip_interpolation(b: &[u8], mut i: usize) -> usize {
    let len = b.len();
    let mut depth = 1usize;
    while i < len {
        let c = b[i];
        match c {
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return i;
                }
            }
            b'"' => {
                i = if b[i..].starts_with(b"\"\"\"") {
                    scan_block_string(b, i)
                } else {
                    scan_plain_string(b, i)
                };
            }
            b'b' | b'c' if i + 1 < len && b[i + 1] == b'"' => {
                i = scan_escaped_string(b, i + 1);
            }
            b'r' => {
                let mut j = i + 1;
                while j < len && b[j] == b'#' {
                    j += 1;
                }
                if j < len && b[j] == b'"' {
                    i = scan_raw_string(b, j, j - (i + 1));
                } else {
                    i += 1;
                }
            }
            b'\'' => {
                if let Some(end) = scan_char(b, i) {
                    i = end;
                } else {
                    i += 1;
                }
            }
            b'/' if i + 1 < len && b[i + 1] == b'/' => {
                while i < len && b[i] != b'\n' {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    len
}

fn scan_block_string(b: &[u8], start: usize) -> usize {
    let len = b.len();
    let mut i = start + 3;
    while i + 2 < len {
        if &b[i..i + 3] == b"\"\"\"" {
            return i + 3;
        }
        i += 1;
    }
    len
}

fn scan_raw_string(b: &[u8], quote: usize, hashes: usize) -> usize {
    let len = b.len();
    let mut i = quote + 1;
    while i < len {
        if b[i] == b'"' {
            let mut k = 0usize;
            while k < hashes && i + 1 + k < len && b[i + 1 + k] == b'#' {
                k += 1;
            }
            if k == hashes {
                return i + 1 + hashes;
            }
        }
        i += 1;
    }
    len
}

fn scan_char(b: &[u8], quote: usize) -> Option<usize> {
    let len = b.len();
    let mut i = quote + 1;
    if i >= len || b[i] == b'\n' || b[i] == b'\r' {
        return None;
    }
    if b[i] == b'\\' {
        i += 2;
        if i < len && b[i - 1] == b'u' && b[i] == b'{' {
            while i < len && b[i] != b'}' && b[i] != b'\n' {
                i += 1;
            }
            if i < len && b[i] == b'}' {
                i += 1;
            }
        }
    } else {
        i += utf8_len(b[i]);
    }
    if i < len && b[i] == b'\'' {
        Some(i + 1)
    } else if i < len && (b[i] == b'\n' || b[i] == b'\r') {
        None
    } else {
        // Tolerate multi-character char literals (`'ab'`) the grammar accepts.
        let mut k = i;
        while k < len && b[k] != b'\'' && b[k] != b'\n' && b[k] != b'\r' {
            k += 1;
        }
        if k < len && b[k] == b'\'' {
            Some(k + 1)
        } else {
            None
        }
    }
}

fn scan_number(b: &[u8], start: usize) -> usize {
    let len = b.len();
    let mut i = start;
    if b[i] == b'0' && i + 1 < len && matches!(b[i + 1], b'x' | b'X' | b'o' | b'O' | b'b' | b'B') {
        i += 2;
        while i < len && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
        }
        return i;
    }
    while i < len && (b[i].is_ascii_digit() || b[i] == b'_') {
        i += 1;
    }
    // Fractional part only when the dot is followed by a digit (`0..n` is a range).
    if i + 1 < len && b[i] == b'.' && b[i + 1].is_ascii_digit() {
        i += 1;
        while i < len && (b[i].is_ascii_digit() || b[i] == b'_') {
            i += 1;
        }
    }
    // Exponent.
    if i < len && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < len && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        if j < len && b[j].is_ascii_digit() {
            i = j;
            while i < len && (b[i].is_ascii_digit() || b[i] == b'_') {
                i += 1;
            }
        }
    }
    // Type suffix (u64, i32, f64, ...).
    while i < len && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(src: &str) -> Vec<(TokenKind, String)> {
        lex(src)
            .into_iter()
            .filter(|t| t.kind != TokenKind::Newline)
            .map(|t| (t.kind, t.text))
            .collect()
    }

    #[test]
    fn lexes_operators_and_ranges() {
        let got: Vec<String> = texts("for i in 0..n { x >>= 1; a <= b && c != d }")
            .into_iter()
            .map(|(_, t)| t)
            .collect();
        assert_eq!(
            got,
            [
                "for", "i", "in", "0", "..", "n", "{", "x", ">>=", "1", ";", "a", "<=", "b", "&&",
                "c", "!=", "d", "}"
            ]
        );
    }

    #[test]
    fn spans_cover_exact_source_bytes() {
        let src = "let  r#x = b\"hi\" // tail\r\nlet y = 1.5e-3_f64\n";
        for t in lex(src) {
            if t.kind == TokenKind::Newline {
                continue;
            }
            assert_eq!(
                &src[t.start..t.end],
                t.text.as_str(),
                "span mismatch for {t:?}"
            );
            assert!(t.start < t.end);
        }
    }

    #[test]
    fn lexes_strings_with_nested_interpolation() {
        let src = r##"let s = "hi ${name} (${format("x", 1)}) $$ done" + r#"raw "q""# + """block
text""" + b"bytes" + c"cstr" + 'a' + '\n'"##;
        let toks = texts(src);
        let strs: Vec<&String> = toks
            .iter()
            .filter(|(k, _)| *k == TokenKind::Str)
            .map(|(_, t)| t)
            .collect();
        assert_eq!(strs.len(), 7, "{strs:?}");
        assert_eq!(strs[0], r#""hi ${name} (${format("x", 1)}) $$ done""#);
        assert_eq!(strs[1], r##"r#"raw "q""#"##);
        assert_eq!(strs[2], "\"\"\"block\ntext\"\"\"");
        assert_eq!(strs[3], "b\"bytes\"");
        assert_eq!(strs[4], "c\"cstr\"");
        assert_eq!(strs[5], "'a'");
        assert_eq!(strs[6], "'\\n'");
    }

    #[test]
    fn lexes_raw_identifiers_and_comments() {
        let src = "let r#fn = 1 // r\"not a string\"\n/// doc\n0b1010_u8";
        let toks = texts(src);
        assert_eq!(toks[0], (TokenKind::Ident, "let".into()));
        assert_eq!(toks[1], (TokenKind::Ident, "r#fn".into()));
        assert_eq!(toks[3], (TokenKind::Number, "1".into()));
        assert_eq!(toks[4], (TokenKind::Comment, "// r\"not a string\"".into()));
        assert_eq!(toks[5], (TokenKind::Comment, "/// doc".into()));
        assert_eq!(toks[6], (TokenKind::Number, "0b1010_u8".into()));
    }

    #[test]
    fn lexes_floats_and_tuple_index() {
        let got: Vec<String> = texts("1.5e-3_f64 0..n t.0 1.0")
            .into_iter()
            .map(|(_, t)| t)
            .collect();
        assert_eq!(got, ["1.5e-3_f64", "0", "..", "n", "t", ".", "0", "1.0"]);
    }
}
