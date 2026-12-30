//! Signature help (`textDocument/signatureHelp`) and inlay hints
//! (`textDocument/inlayHint`) powered by the in-memory `SymbolIndex`,
//! same-file declarations, and Blood stdlib type knowledge.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::features::{in_comment_or_string, is_keyword_word};
use crate::lexer::{lex, Token, TokenKind};
use crate::symbols::{document_namespace, SymbolIndex};
use crate::text::LineIndex;
use crate::types::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedParam {
    pub name: String,
    pub label: String,
    pub start_utf16: u32,
    pub end_utf16: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSignature {
    pub label: String,
    pub params: Vec<ParsedParam>,
    pub return_type: Option<String>,
    pub doc: String,
}

#[derive(Clone, Debug)]
struct CallContext {
    callee: String,
    is_method: bool,
    active_param: usize,
}

/// Parses a Blood function signature string (either from `blood map`/`blood show`
/// or from a same-file `fn` header) into structured parameters and return type.
pub fn parse_signature(sig: &str, doc: &str) -> Option<ParsedSignature> {
    let sig = sig.trim();
    let open = find_param_list_open(sig)?;
    let close = find_matching_delim(sig, open, b'(', b')')?;

    let mut params = Vec::new();
    let inner = &sig[open + 1..close];
    for (rel_start, rel_end) in split_top_level_commas(inner) {
        let raw = &inner[rel_start..rel_end];
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let leading_ws = raw.len() - raw.trim_start().len();
        let abs_start = open + 1 + rel_start + leading_ws;
        let abs_end = abs_start + trimmed.len();
        let start_utf16 = sig[..abs_start].encode_utf16().count() as u32;
        let end_utf16 = sig[..abs_end].encode_utf16().count() as u32;
        let name = extract_param_name(trimmed);
        params.push(ParsedParam {
            name,
            label: trimmed.to_string(),
            start_utf16,
            end_utf16,
        });
    }

    let return_type = extract_return_type(&sig[close + 1..]);
    Some(ParsedSignature {
        label: sig.to_string(),
        params,
        return_type,
        doc: doc.trim().to_string(),
    })
}

fn find_param_list_open(sig: &str) -> Option<usize> {
    let bytes = sig.as_bytes();
    let mut angle = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            b'(' if angle == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

fn find_matching_delim(s: &str, open: usize, open_b: u8, close_b: u8) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate().skip(open) {
        if b == open_b {
            depth += 1;
        } else if b == close_b {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn split_top_level_commas(s: &str) -> Vec<(usize, usize)> {
    let mut parts = Vec::new();
    let mut paren = 0usize;
    let mut angle = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut start = 0usize;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b',' if paren == 0 && angle == 0 && bracket == 0 && brace == 0 => {
                parts.push((start, i));
                start = i + 1;
            }
            _ => {}
        }
    }
    if start <= s.len() {
        parts.push((start, s.len()));
    }
    parts
}

fn extract_param_name(param: &str) -> String {
    let before_colon = param.split(':').next().unwrap_or(param).trim();
    let token = before_colon
        .split_whitespace()
        .last()
        .unwrap_or("")
        .trim_start_matches("r#");
    token.to_string()
}

fn extract_return_type(after_parens: &str) -> Option<String> {
    let rest = after_parens.trim_start();
    let rest = rest.strip_prefix("->")?.trim_start();
    if rest.is_empty() {
        return None;
    }
    // Stop at `needs`, `fails`, `from`, `where`, `requires`, `ensures`, or `{`.
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let bytes = rest.as_bytes();
    let mut end = rest.len();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' if angle == 0 && paren == 0 && bracket == 0 => {
                end = i;
                break;
            }
            b' ' | b'\t' if angle == 0 && paren == 0 && bracket == 0 => {
                let tail = rest[i..].trim_start();
                if [
                    "needs ",
                    "needs{",
                    "fails ",
                    "fails{",
                    "from ",
                    "from{",
                    "where ",
                    "requires ",
                    "ensures ",
                ]
                .iter()
                .any(|kw| tail.starts_with(kw))
                {
                    end = i;
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let ty = rest[..end].trim();
    if ty.is_empty() || ty == "()" {
        None
    } else {
        Some(ty.to_string())
    }
}

/// Collects same-file function signatures (`fn foo(...) -> T`) for instant lookup.
pub fn collect_local_fn_signatures(
    text: &str,
    tokens: &[Token],
) -> HashMap<String, ParsedSignature> {
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Newline))
        .collect();
    let mut map = HashMap::new();
    let mut i = 0usize;
    while i + 2 < ts.len() {
        if ts[i].kind == TokenKind::Ident && ts[i].text == "fn" {
            let fn_start = ts[i].start;
            let mut j = i + 1;
            let mut name_parts = Vec::new();
            while let Some(tok) = ts.get(j) {
                if tok.kind != TokenKind::Ident {
                    break;
                }
                name_parts.push(tok.text.as_str());
                j += 1;
                if ts.get(j).is_some_and(|t| t.is_punct(".")) {
                    j += 1;
                } else {
                    break;
                }
            }
            if name_parts.is_empty() {
                i += 1;
                continue;
            }
            if ts.get(j).is_some_and(|t| t.is_punct("<")) {
                if let Some(end) = closing_tok(&ts, j, "<", ">") {
                    j = end + 1;
                }
            }
            if !ts.get(j).is_some_and(|t| t.is_punct("(")) {
                i += 1;
                continue;
            }
            let Some(args_end) = closing_tok(&ts, j, "(", ")") else {
                i += 1;
                continue;
            };
            let mut k = args_end + 1;
            while k < ts.len() {
                match ts[k].text.as_str() {
                    "needs" | "fails" | "from" | "ensures" | "requires" => {
                        if ts.get(k + 1).is_some_and(|t| t.is_punct("{")) {
                            if let Some(end) = closing_tok(&ts, k + 1, "{", "}") {
                                k = end + 1;
                                continue;
                            }
                        }
                        k += 1;
                    }
                    "{" => break,
                    "fn" | "struct" | "enum" | "service" | "trait" | "impl" | "test" => break,
                    _ => k += 1,
                }
            }
            let header_end = ts.get(k).map(|t| t.start).unwrap_or(text.len());
            if header_end > fn_start {
                let header = text[fn_start..header_end].trim();
                let doc = doc_comments_above(tokens, fn_start);
                if let Some(parsed) = parse_signature(header, &doc) {
                    let full_name = name_parts.join(".");
                    map.insert(full_name, parsed);
                }
            }
            i = k;
        }
        i += 1;
    }
    map
}

fn doc_comments_above(tokens: &[Token], fn_start: usize) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let idx = tokens
        .iter()
        .position(|t| t.start >= fn_start)
        .unwrap_or(tokens.len());
    let mut cur = idx;
    while cur > 0 {
        cur -= 1;
        let tok = &tokens[cur];
        match tok.kind {
            TokenKind::Newline => continue,
            TokenKind::Ident if matches!(tok.text.as_str(), "pub" | "priv" | "extern") => continue,
            TokenKind::Comment if tok.text.starts_with("///") => {
                lines.push(tok.text.trim_start_matches("///").trim());
            }
            _ => break,
        }
    }
    lines.reverse();
    lines.join("\n")
}

fn closing_tok(tokens: &[&Token], start: usize, open: &str, close: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (i, tok) in tokens.iter().enumerate().skip(start) {
        if tok.text == open {
            depth += 1;
        } else if tok.text == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Signature Help
// ---------------------------------------------------------------------------

/// If the cursor is inside a call like `std.sys.Fs.read_text(|` and `std.sys.Fs`
/// has not yet been fetched via `blood show`, returns `"std.sys.Fs"`.
pub fn missing_show_target_for_signature(
    text: &str,
    offset: usize,
    symbols: &SymbolIndex,
) -> Option<String> {
    let tokens = lex(text);
    if in_comment_or_string(&tokens, offset) {
        return None;
    }
    let ctx = find_enclosing_call(&tokens, offset)?;
    let doc_ns = document_namespace(&tokens);
    symbols.missing_show_target(&ctx.callee, doc_ns.as_deref())
}

/// Computes an LSP `SignatureHelp` response for the call enclosing `offset`.
pub fn signature_help(text: &str, offset: usize, symbols: Option<&SymbolIndex>) -> Value {
    let offset = offset.min(text.len());
    let tokens = lex(text);
    if in_comment_or_string(&tokens, offset) {
        return Value::Null;
    }
    let Some(ctx) = find_enclosing_call(&tokens, offset) else {
        return Value::Null;
    };
    let doc_ns = document_namespace(&tokens);
    let local_fns = collect_local_fn_signatures(text, &tokens);
    let Some(parsed) = resolve_callee_signature(
        &ctx.callee,
        ctx.is_method,
        doc_ns.as_deref(),
        &local_fns,
        symbols,
    ) else {
        return Value::Null;
    };

    let params_json: Vec<Value> = parsed
        .params
        .iter()
        .map(|p| json!({"label": [p.start_utf16, p.end_utf16]}))
        .collect();
    let active_param = if parsed.params.is_empty() {
        0
    } else {
        ctx.active_param.min(parsed.params.len() - 1)
    };
    let mut sig_obj = json!({
        "label": parsed.label,
        "parameters": params_json,
    });
    if !parsed.doc.is_empty() {
        sig_obj["documentation"] = json!({"kind": "markdown", "value": parsed.doc});
    }
    json!({
        "signatures": [sig_obj],
        "activeSignature": 0,
        "activeParameter": active_param,
    })
}

fn find_enclosing_call(tokens: &[Token], offset: usize) -> Option<CallContext> {
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Newline))
        .collect();
    // Index of the last token ending at or before `offset`.
    let before_count = ts.partition_point(|t| t.start < offset);
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut commas = 0usize;
    let mut open_idx = None;

    for i in (0..before_count).rev() {
        let tok = ts[i];
        match tok.text.as_str() {
            ")" => paren_depth += 1,
            "]" => bracket_depth += 1,
            "}" => brace_depth += 1,
            "(" => {
                if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 {
                    open_idx = Some(i);
                    break;
                }
                paren_depth = paren_depth.saturating_sub(1);
            }
            "[" => bracket_depth = bracket_depth.saturating_sub(1),
            "{" => {
                if brace_depth == 0 {
                    // Crossed out of a block without finding a call paren.
                    return None;
                }
                brace_depth -= 1;
            }
            "," if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                commas += 1;
            }
            _ => {}
        }
    }

    let open = open_idx?;
    let mut callee_end = open.checked_sub(1)?;
    // Skip optional generic type arguments `<...>`.
    if ts[callee_end].is_punct(">") {
        let mut depth = 1usize;
        let mut k = callee_end;
        while k > 0 && depth > 0 {
            k -= 1;
            if ts[k].is_punct(">") {
                depth += 1;
            } else if ts[k].is_punct("<") {
                depth -= 1;
            }
        }
        if depth != 0 {
            return None;
        }
        callee_end = k.checked_sub(1)?;
    }

    if ts[callee_end].kind != TokenKind::Ident || is_keyword_word(&ts[callee_end].text) {
        return None;
    }

    // Reject `fn foo(` declarations.
    let mut parts = vec![ts[callee_end].text.as_str()];
    let mut cur = callee_end;
    while cur >= 2 && ts[cur - 1].is_punct(".") {
        let prev = ts[cur - 2];
        if prev.kind == TokenKind::Ident && !is_keyword_word(&prev.text) {
            parts.push(prev.text.as_str());
            cur -= 2;
        } else {
            break;
        }
    }
    if cur > 0 && ts[cur - 1].text == "fn" {
        return None;
    }
    parts.reverse();
    let is_method = parts.len() >= 2 && cur > 0 && ts[cur - 1].is_punct(".")
        || (parts.len() == 2 && is_likely_local_name(parts[0]));

    Some(CallContext {
        callee: parts.join("."),
        is_method,
        active_param: commas,
    })
}

fn is_likely_local_name(name: &str) -> bool {
    name != "std" && name.chars().next().is_some_and(|c| c.is_ascii_lowercase())
}

pub fn resolve_callee_signature(
    callee: &str,
    is_method: bool,
    doc_ns: Option<&str>,
    local_fns: &HashMap<String, ParsedSignature>,
    symbols: Option<&SymbolIndex>,
) -> Option<ParsedSignature> {
    if let Some(sig) = local_fns.get(callee) {
        return Some(sig.clone());
    }
    if let Some(sym_idx) = symbols {
        // 1. Cached service/trait/struct member (e.g. `std.sys.Fs.read_text`).
        if let Some((detail, member)) = sym_idx.find_member(callee) {
            let full_sig = if let Some(rest) = member.ty.trim().strip_prefix("fn ") {
                format!("fn {}.{}", detail.name, rest)
            } else {
                member.ty.clone()
            };
            if let Some(parsed) = parse_signature(&full_sig, &member.doc) {
                return Some(parsed);
            }
        }
        // 2. Direct symbol or namespace/prelude-qualified symbol.
        let resolved = sym_idx
            .resolve_container_path(callee, doc_ns)
            .unwrap_or_else(|| callee.to_string());
        if let Some(sym) = sym_idx.get_symbol(&resolved) {
            if let Some(parsed) = parse_signature(&sym.sig, &sym.doc) {
                return Some(parsed);
            }
        }
        // 3. Prelude static call like `Vec.with_capacity` -> `std.Vec.with_capacity`.
        if let Some((head, tail)) = callee.split_once('.') {
            if let Some(resolved_head) = sym_idx.resolve_container_path(head, doc_ns) {
                let candidate = format!("{resolved_head}.{tail}");
                if let Some(sym) = sym_idx.get_symbol(&candidate) {
                    if let Some(parsed) = parse_signature(&sym.sig, &sym.doc) {
                        return Some(parsed);
                    }
                }
                if let Some((detail, member)) = sym_idx.find_member(&candidate) {
                    let full_sig = if let Some(rest) = member.ty.trim().strip_prefix("fn ") {
                        format!("fn {}.{}", detail.name, rest)
                    } else {
                        member.ty.clone()
                    };
                    if let Some(parsed) = parse_signature(&full_sig, &member.doc) {
                        return Some(parsed);
                    }
                }
            }
        }
    }
    if is_method {
        if let Some(method_name) = callee.rsplit('.').next() {
            if let Some((sig, doc)) = builtin_method_signature(method_name) {
                return parse_signature(sig, doc);
            }
        }
    }
    None
}

fn builtin_method_signature(method: &str) -> Option<(&'static str, &'static str)> {
    match method {
        "starts_with" => Some((
            "fn starts_with(prefix: str) -> bool",
            "True when the string starts with `prefix`.",
        )),
        "ends_with" => Some((
            "fn ends_with(suffix: str) -> bool",
            "True when the string ends with `suffix`.",
        )),
        "contains" => Some((
            "fn contains(needle: T) -> bool",
            "True when `needle` is present.",
        )),
        "find" => Some((
            "fn find(needle: str) -> u64 fails { NotFound }",
            "Byte index of the first occurrence of `needle`.",
        )),
        "find_from" => Some((
            "fn find_from(needle: str, start: u64) -> u64 fails { NotFound }",
            "Byte index of `needle` at or after `start`.",
        )),
        "split" => Some((
            "fn split(sep: str) -> Vec<str>",
            "Splits the string on every occurrence of `sep`.",
        )),
        "replace" => Some((
            "fn replace(from: str, to: str) -> str",
            "Replaces every occurrence of `from` with `to`.",
        )),
        "get_view" => Some((
            "fn get_view(index: u64) -> Option<view T>",
            "Borrows an element without cloning.",
        )),
        "get_cloned" => Some((
            "fn get_cloned(index: u64) -> Option<T>",
            "Clones the element at `index`, if present.",
        )),
        "push" => Some(("fn push(move value: T)", "Appends `value` to the end.")),
        "insert" => Some((
            "fn insert(move key: K, move value: V)",
            "Inserts or replaces a key-value entry.",
        )),
        "unwrap_or" => Some((
            "fn unwrap_or(move fallback: T) -> T",
            "Returns the held value or `fallback`.",
        )),
        "slice" => Some((
            "fn slice(start: u64, end: u64) -> Vec<T>",
            "Copies elements in `start..end`.",
        )),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Inlay Hints (parameter names + inferred `let` types)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct InlayHintOptions {
    pub enable: bool,
    pub type_hints: bool,
    pub parameter_names: bool,
}

impl Default for InlayHintOptions {
    fn default() -> Self {
        Self {
            enable: true,
            type_hints: true,
            parameter_names: true,
        }
    }
}

/// Computes LSP `InlayHint` entries within `range`.
pub fn inlay_hints(
    text: &str,
    range: Range,
    symbols: Option<&SymbolIndex>,
    opts: InlayHintOptions,
) -> Vec<Value> {
    if !opts.enable || (!opts.type_hints && !opts.parameter_names) {
        return Vec::new();
    }
    let idx = LineIndex::new(text);
    let (range_lo, range_hi) = range.byte_span(text, &idx);
    let tokens = lex(text);
    let doc_ns = document_namespace(&tokens);
    let local_fns = collect_local_fn_signatures(text, &tokens);

    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| t.kind != TokenKind::Comment)
        .collect();

    let mut hints = Vec::new();

    // 1. Inferred `let <name> = <expr>` type hints.
    if opts.type_hints {
        let mut i = 0usize;
        while i + 3 < ts.len() {
            if ts[i].kind == TokenKind::Ident && ts[i].text == "let" {
                let name_tok = ts[i + 1];
                if name_tok.kind == TokenKind::Ident
                    && !name_tok.text.starts_with('_')
                    && !is_keyword_word(&name_tok.text)
                    && ts[i + 2].is_punct("=")
                    && name_tok.end >= range_lo
                    && name_tok.start <= range_hi
                {
                    if let Some(inferred) =
                        infer_expr_type(&ts, i + 3, doc_ns.as_deref(), &local_fns, symbols)
                    {
                        let (line, ch) = idx.position(text, name_tok.end);
                        hints.push(json!({
                            "position": {"line": line, "character": ch},
                            "label": format!(": {inferred}"),
                            "kind": 1,
                            "paddingLeft": false,
                            "paddingRight": false,
                        }));
                    }
                }
            }
            i += 1;
        }
    }

    // 2. Call-site parameter name hints.
    if opts.parameter_names {
        let mut i = 0usize;
        while i < ts.len() {
            if ts[i].is_punct("(") && ts[i].start >= range_lo && ts[i].start <= range_hi {
                if let Some((callee, is_method)) = callee_before_open_paren(&ts, i) {
                    if let Some(close) = closing_tok(&ts, i, "(", ")") {
                        if let Some(sig) = resolve_callee_signature(
                            &callee,
                            is_method,
                            doc_ns.as_deref(),
                            &local_fns,
                            symbols,
                        ) {
                            let args = split_call_arg_tokens(&ts, i + 1, close);
                            for (arg_idx, (arg_start_idx, arg_end_idx)) in args.iter().enumerate() {
                                let Some(param) = sig.params.get(arg_idx) else {
                                    break;
                                };
                                if should_skip_param_hint(
                                    &param.name,
                                    sig.params.len(),
                                    &ts[*arg_start_idx..*arg_end_idx],
                                ) {
                                    continue;
                                }
                                let pos_byte = ts[*arg_start_idx].start;
                                if pos_byte < range_lo || pos_byte > range_hi {
                                    continue;
                                }
                                let (line, ch) = idx.position(text, pos_byte);
                                hints.push(json!({
                                    "position": {"line": line, "character": ch},
                                    "label": format!("{}: ", param.name),
                                    "kind": 2,
                                    "paddingLeft": false,
                                    "paddingRight": false,
                                }));
                            }
                        }
                    }
                }
            }
            i += 1;
        }
    }

    hints
}

fn callee_before_open_paren(ts: &[&Token], open: usize) -> Option<(String, bool)> {
    let mut end = open.checked_sub(1)?;
    if ts[end].is_punct(">") {
        let mut depth = 1usize;
        let mut k = end;
        while k > 0 && depth > 0 {
            k -= 1;
            if ts[k].is_punct(">") {
                depth += 1;
            } else if ts[k].is_punct("<") {
                depth -= 1;
            }
        }
        if depth != 0 {
            return None;
        }
        end = k.checked_sub(1)?;
    }
    if ts[end].kind != TokenKind::Ident || is_keyword_word(&ts[end].text) {
        return None;
    }
    let mut parts = vec![ts[end].text.as_str()];
    let mut cur = end;
    while cur >= 2 && ts[cur - 1].is_punct(".") {
        let prev = ts[cur - 2];
        if prev.kind == TokenKind::Ident && !is_keyword_word(&prev.text) {
            parts.push(prev.text.as_str());
            cur -= 2;
        } else {
            break;
        }
    }
    // Skip `fn foo(` declarations and enum variant patterns like `.Running(50)`.
    if cur > 0 && (ts[cur - 1].text == "fn" || ts[cur - 1].is_punct(".")) {
        return None;
    }
    parts.reverse();
    let is_method = parts.len() == 2 && is_likely_local_name(parts[0]);
    Some((parts.join("."), is_method))
}

fn split_call_arg_tokens(ts: &[&Token], start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut args = Vec::new();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut arg_start: Option<usize> = None;
    for (i, t) in ts.iter().enumerate().take(end).skip(start) {
        if t.kind == TokenKind::Newline {
            continue;
        }
        if t.is_punct(",") && paren == 0 && bracket == 0 && brace == 0 {
            if let Some(s) = arg_start.take() {
                args.push((s, i));
            }
            continue;
        }
        if arg_start.is_none() {
            arg_start = Some(i);
        }
        match t.text.as_str() {
            "(" => paren += 1,
            ")" => paren = paren.saturating_sub(1),
            "[" => bracket += 1,
            "]" => bracket = bracket.saturating_sub(1),
            "{" => brace += 1,
            "}" => brace = brace.saturating_sub(1),
            _ => {}
        }
    }
    if let Some(s) = arg_start {
        args.push((s, end));
    }
    args
}

fn should_skip_param_hint(param_name: &str, total_params: usize, arg_tokens: &[&Token]) -> bool {
    if param_name.is_empty() || param_name.starts_with('_') {
        return true;
    }
    if total_params == 1 && param_name.len() <= 2 {
        return true;
    }
    let meaningful: Vec<&Token> = arg_tokens
        .iter()
        .copied()
        .filter(|t| t.kind != TokenKind::Newline)
        .collect();
    if meaningful.is_empty() {
        return true;
    }
    // Strip leading `mut` / `move` when comparing identifier name with parameter name.
    let effective = if matches!(meaningful[0].text.as_str(), "mut" | "move") {
        &meaningful[1..]
    } else {
        &meaningful[..]
    };
    if effective.len() == 1
        && effective[0].kind == TokenKind::Ident
        && effective[0].text == param_name
    {
        return true;
    }
    if effective.len() >= 2
        && effective
            .last()
            .is_some_and(|t| t.kind == TokenKind::Ident && t.text == param_name)
        && effective[effective.len() - 2].is_punct(".")
    {
        return true;
    }
    false
}

/// Conservatively infers the Blood type of an expression starting at `ts[expr_start]`.
pub fn infer_expr_type(
    ts: &[&Token],
    expr_start: usize,
    doc_ns: Option<&str>,
    local_fns: &HashMap<String, ParsedSignature>,
    symbols: Option<&SymbolIndex>,
) -> Option<String> {
    let first = *ts.get(expr_start)?;
    // 1. Literals.
    if first.kind == TokenKind::Str {
        if first.text.starts_with("b\"") {
            return Some("[u8]".into());
        }
        if !first.text.starts_with('\'') {
            return Some("str".into());
        }
        return Some("u8".into());
    }
    if first.kind == TokenKind::Ident && matches!(first.text.as_str(), "true" | "false") {
        return Some("bool".into());
    }
    if first.kind == TokenKind::Number {
        return infer_number_literal_type(&first.text);
    }

    // 2. Collect dotted identifier head (`std.sys.Fs.read_text` or `Point` or `greet`).
    if first.kind != TokenKind::Ident || is_keyword_word(&first.text) {
        return None;
    }
    let mut parts = vec![first.text.as_str()];
    let mut cur = expr_start;
    while cur + 2 < ts.len() && ts[cur + 1].is_punct(".") && ts[cur + 2].kind == TokenKind::Ident {
        parts.push(ts[cur + 2].text.as_str());
        cur += 2;
    }
    let after = ts.get(cur + 1);
    let head = parts.join(".");

    // 3. Struct literal `Point { ... }` or `std.path.Options { ... }`.
    if after.is_some_and(|t| t.is_punct("{"))
        && parts
            .last()
            .is_some_and(|last| last.chars().next().is_some_and(|c| c.is_ascii_uppercase()))
    {
        return Some(head);
    }

    // 4. Function or static call `foo(...)` or `std.sys.Fs.read_text(...)`.
    let mut call_open = cur + 1;
    if ts.get(call_open).is_some_and(|t| t.is_punct("<")) {
        if let Some(end) = closing_tok(ts, call_open, "<", ">") {
            call_open = end + 1;
        }
    }
    if ts.get(call_open).is_some_and(|t| t.is_punct("(")) {
        let is_method = parts.len() == 2 && is_likely_local_name(parts[0]);
        let mut base_ty = resolve_callee_signature(&head, is_method, doc_ns, local_fns, symbols)
            .and_then(|s| s.return_type);

        // Follow simple chained method calls on the same line (e.g. `.trim()`, `.len()`, `.to_str()?`).
        if let Some(mut after_call) = closing_tok(ts, call_open, "(", ")").map(|c| c + 1) {
            while let Some(tok) = ts.get(after_call) {
                if tok.is_punct("?") {
                    after_call += 1;
                    continue;
                }
                if tok.is_punct(".") {
                    if let Some(m) = ts
                        .get(after_call + 1)
                        .filter(|t| t.kind == TokenKind::Ident)
                    {
                        if ts.get(after_call + 2).is_some_and(|t| t.is_punct("(")) {
                            let ret = known_method_return_type(&m.text)?;
                            base_ty = Some(ret.to_string());
                            if let Some(end) = closing_tok(ts, after_call + 2, "(", ")") {
                                after_call = end + 1;
                                continue;
                            }
                        }
                    }
                }
                break;
            }
        }
        return base_ty.map(shorten_std_type);
    }

    None
}

fn infer_number_literal_type(lit: &str) -> Option<String> {
    for suffix in [
        "u8", "u16", "u32", "u64", "i8", "i16", "i32", "i64", "f16", "f32", "f64",
    ] {
        if lit.ends_with(suffix) {
            return Some(suffix.to_string());
        }
    }
    if lit.contains('.') {
        return Some("f64".into());
    }
    None
}

fn known_method_return_type(method: &str) -> Option<&'static str> {
    match method {
        "trim" | "replace" | "to_str" | "clone" => Some("str"),
        "len" | "find" | "find_from" | "to_u64" => Some("u64"),
        "to_i64" => Some("i64"),
        "to_f64" => Some("f64"),
        "to_u8" | "byte" => Some("u8"),
        "is_empty" | "starts_with" | "ends_with" | "contains" | "is_some" | "is_none" | "is_ok"
        | "is_err" => Some("bool"),
        "split" | "lines" => Some("Vec<str>"),
        _ => None,
    }
}

fn shorten_std_type(ty: String) -> String {
    for prefix in [
        ("std.Vec<", "Vec<"),
        ("std.Option<", "Option<"),
        ("std.Result<", "Result<"),
        ("std.Map<", "Map<"),
        ("std.Set<", "Set<"),
    ] {
        if let Some(rest) = ty.strip_prefix(prefix.0) {
            return format!("{}{}", prefix.1, rest);
        }
    }
    ty
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbols::{MemberEntry, ShowDetail, SymbolEntry};

    fn test_index() -> SymbolIndex {
        let mut idx = SymbolIndex::new();
        idx.set_std_symbols(vec![
            SymbolEntry {
                name: "std.sys.Fs".into(),
                file: "std/sys/fs.blood".into(),
                kind: "service".into(),
                visibility: "pub".into(),
                sig: "shareable service std.sys.Fs default SystemFs".into(),
                doc: "Host FS".into(),
            },
            SymbolEntry {
                name: "std.num.parse_u64".into(),
                file: "std/num.blood".into(),
                kind: "fn".into(),
                visibility: "pub".into(),
                sig: "fn std.num.parse_u64(s: str) -> u64 fails { std.Overflow, std.Malformed }"
                    .into(),
                doc: "Parses decimal u64.".into(),
            },
        ]);
        idx.insert_show(
            "std.sys.Fs".into(),
            Some(ShowDetail {
                name: "std.sys.Fs".into(),
                file: "std/sys/fs.blood".into(),
                sig: "shareable service std.sys.Fs default SystemFs".into(),
                doc: "Host FS".into(),
                members: vec![
                    MemberEntry {
                        name: "read_text".into(),
                        ty: "fn read_text(path: str) -> str fails { IoError, std.Malformed }"
                            .into(),
                        doc: "Reads UTF-8 text.".into(),
                    },
                    MemberEntry {
                        name: "write".into(),
                        ty: "fn write(path: str, bytes: std.Vec<u8>) fails { IoError }".into(),
                        doc: "Writes bytes.".into(),
                    },
                ],
            }),
        );
        idx
    }

    #[test]
    fn signature_help_resolves_std_and_local_calls_with_active_param() {
        let idx = test_index();
        let src = "pub fn add(left: u64, right: u64) -> u64 { left + right }\npub fn main() {\n    std.sys.Fs.write(\"a.txt\", buf)\n    add(1, 2)\n}\n";

        // Second parameter of `std.sys.Fs.write("a.txt", |buf)`
        let off1 = src.find("buf)").unwrap();
        let sh1 = signature_help(src, off1, Some(&idx));
        assert_eq!(sh1["activeParameter"], 1, "{sh1}");
        assert!(sh1["signatures"][0]["label"]
            .as_str()
            .unwrap()
            .contains("fn std.sys.Fs.write(path: str, bytes: std.Vec<u8>)"));

        // First parameter of `add(1|, 2)`
        let off2 = src.find("1, 2").unwrap();
        let sh2 = signature_help(src, off2, Some(&idx));
        assert_eq!(sh2["activeParameter"], 0, "{sh2}");
        assert_eq!(
            sh2["signatures"][0]["parameters"].as_array().unwrap().len(),
            2
        );
    }

    #[test]
    fn inlay_hints_show_inferred_let_types_and_parameter_names() {
        let idx = test_index();
        let src = "pub fn first_or(values: Vec<u64>, fallback: u64) -> u64 { fallback }\npub fn read_limit() -> u64 needs { std.sys.Fs } {\n    let text = std.sys.Fs.read_text(\"limit.txt\") ?? \"10\"\n    let count = first_or(xs, 10)\n    count\n}\n";
        let hints = inlay_hints(
            src,
            Range {
                start: crate::types::Position {
                    line: 0,
                    character: 0,
                },
                end: crate::types::Position {
                    line: 6,
                    character: 0,
                },
            },
            Some(&idx),
            InlayHintOptions::default(),
        );
        let labels: Vec<&str> = hints.iter().map(|h| h["label"].as_str().unwrap()).collect();
        assert!(labels.contains(&": str"), "{labels:?}");
        assert!(labels.contains(&": u64"), "{labels:?}");
        assert!(labels.contains(&"path: "), "{labels:?}");
        assert!(labels.contains(&"values: "), "{labels:?}");
        assert!(labels.contains(&"fallback: "), "{labels:?}");
    }
}
