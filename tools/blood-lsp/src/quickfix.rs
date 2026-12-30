//! Instant, zero-subprocess LSP quick fixes derived from Blood compiler
//! diagnostics (`blood lsp`) and non-`--fix` lint findings (`blood lint`).
//!
//! Because these edits operate purely on the in-memory buffer and diagnostic
//! metadata, they work live on unsaved files with sub-millisecond latency.

use serde_json::{json, Value};

use crate::features::{kind_allowed, ranges_overlap_in_text};
use crate::lexer::{lex, Token, TokenKind};
use crate::lint::LintDiagnostic;
use crate::text::LineIndex;
use crate::types::{parse_range, Position, Range, TextEdit};

/// Enclosing function signature insertion points found in token stream.
#[derive(Debug, Clone)]
struct FnHeader {
    body_open_byte: usize,
    body_close_byte: usize,
    needs_close_byte: Option<usize>,
    needs_text: String,
    fails_kw_byte: Option<usize>,
    fails_close_byte: Option<usize>,
    fails_text: String,
}

/// Computes instant `quickfix` code actions for the given document state.
pub fn quick_fixes(
    uri: &str,
    text: &str,
    child_diags: &[Value],
    lint_findings: &[LintDiagnostic],
    request_range: Range,
    context_codes: &[String],
    only: Option<&[String]>,
) -> Vec<Value> {
    if !kind_allowed(only, "quickfix") {
        return Vec::new();
    }
    let idx = LineIndex::new(text);
    let tokens = lex(text);
    let mut actions = Vec::new();

    for diag in child_diags {
        let Some(code) = diag.get("code").and_then(Value::as_str) else {
            continue;
        };
        let Some(range) = diag.get("range").and_then(parse_range) else {
            continue;
        };
        if !diagnostic_relevant(code, range, request_range, context_codes, text) {
            continue;
        }
        let message = diag.get("message").and_then(Value::as_str).unwrap_or("");
        match code {
            "service_wiring" => {
                if let Some(service) = extract_service_name(message) {
                    if let Some(edit) = build_add_needs_edit(text, &tokens, &idx, range, &service) {
                        actions.push(make_quickfix(
                            format!("Add `needs {{ {service} }}` to function signature"),
                            uri,
                            diag,
                            vec![edit],
                        ));
                    }
                }
            }
            "unhandled_failure" => {
                if let Some(err_ty) = extract_failure_name(message) {
                    if let Some(edit) = build_add_fails_edit(text, &tokens, &idx, range, &err_ty) {
                        actions.push(make_quickfix(
                            format!("Add `fails {{ {err_ty} }}` to function signature"),
                            uri,
                            diag,
                            vec![edit],
                        ));
                    }
                }
            }
            "convention_mismatch" => {
                if let Some(mode) = extract_convention_mode(message) {
                    if let Some(edit) = build_prefix_mode_edit(text, &idx, range, mode) {
                        actions.push(make_quickfix(
                            format!("Pass argument with `{mode}`"),
                            uri,
                            diag,
                            vec![edit],
                        ));
                    }
                }
            }
            "old_syntax" if message.contains("`let mut`") => {
                if let Some(edit) = build_remove_let_mut_edit(text, &idx, range) {
                    actions.push(make_quickfix(
                        "Remove `mut` (locals are mutable by default)".to_string(),
                        uri,
                        diag,
                        vec![edit],
                    ));
                }
            }
            _ => {
                if let Some(suggested) = extract_did_you_mean(message) {
                    let edit = TextEdit {
                        range,
                        new_text: suggested.clone(),
                    };
                    actions.push(make_quickfix(
                        format!("Change to `{suggested}`"),
                        uri,
                        diag,
                        vec![edit],
                    ));
                } else if let Some(field) = extract_missing_field(message) {
                    if let Some(edit) = build_add_missing_field_edit(text, &idx, range, &field) {
                        actions.push(make_quickfix(
                            format!("Add missing field `{field}`"),
                            uri,
                            diag,
                            vec![edit],
                        ));
                    }
                }
            }
        }
    }

    for finding in lint_findings {
        if finding.rule != "unused_local" || finding.fixable {
            continue;
        }
        if !diagnostic_relevant(
            &finding.rule,
            finding.range,
            request_range,
            context_codes,
            text,
        ) {
            continue;
        }
        if let Some(name) = extract_unused_binding(&finding.message) {
            if !name.starts_with('_') {
                if let Some(edit) =
                    build_prefix_underscore_edit(text, &tokens, &idx, finding.range, &name)
                {
                    actions.push(make_quickfix(
                        format!("Prefix `{name}` with `_`"),
                        uri,
                        &finding.diagnostic,
                        vec![edit],
                    ));
                }
            }
        }
    }

    actions
}

fn diagnostic_relevant(
    code: &str,
    diag_range: Range,
    request_range: Range,
    context_codes: &[String],
    text: &str,
) -> bool {
    context_codes.iter().any(|c| c == code)
        || ranges_overlap_in_text(diag_range, request_range, text)
}

fn make_quickfix(title: String, uri: &str, diag: &Value, edits: Vec<TextEdit>) -> Value {
    let edits_json: Vec<Value> = edits.iter().map(TextEdit::to_value).collect();
    json!({
        "title": title,
        "kind": "quickfix",
        "diagnostics": [diag.clone()],
        "isPreferred": true,
        "edit": {"changes": {uri: edits_json}},
    })
}

// ---------------------------------------------------------------------------
// Diagnostic message parsers
// ---------------------------------------------------------------------------

fn backtick_after(message: &str, marker: &str) -> Option<String> {
    let idx = message.find(marker)?;
    let rest = &message[idx + marker.len()..];
    let end = rest.find('`')?;
    let val = rest[..end].trim();
    if is_valid_type_path(val) {
        Some(val.to_string())
    } else {
        None
    }
}

fn is_valid_type_path(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'#'))
}

fn extract_service_name(message: &str) -> Option<String> {
    backtick_after(message, "this call needs `").or_else(|| {
        let idx = message.find("write `needs { ")?;
        let rest = &message[idx + "write `needs { ".len()..];
        let end = rest.find(" }`")?;
        let val = rest[..end].trim();
        is_valid_type_path(val).then(|| val.to_string())
    })
}

fn extract_failure_name(message: &str) -> Option<String> {
    backtick_after(message, "unhandled_failure: `").or_else(|| backtick_after(message, "add `"))
}

fn extract_convention_mode(message: &str) -> Option<&'static str> {
    if message.contains("by `mut`") {
        Some("mut")
    } else if message.contains("by `move`") {
        Some("move")
    } else {
        None
    }
}

fn extract_did_you_mean(message: &str) -> Option<String> {
    backtick_after(message, "did you mean `").or_else(|| backtick_after(message, "Did you mean `"))
}

fn extract_missing_field(message: &str) -> Option<String> {
    let raw = backtick_after(message, "missing field `")?;
    if !raw.contains('.') {
        Some(raw)
    } else {
        None
    }
}

fn build_add_missing_field_edit(
    text: &str,
    idx: &LineIndex,
    diag_range: Range,
    field: &str,
) -> Option<TextEdit> {
    let (lo, hi) = diag_range.byte_span(text, idx);
    let slice = text.get(lo..hi)?;
    let rel_close = slice.rfind('}')?;
    let close_byte = lo + rel_close;
    let rel_open = slice[..rel_close].find('{')?;
    let inner = slice[rel_open + 1..rel_close].trim();
    let insert_byte = trim_ws_before(text, close_byte);
    let new_text = if inner.is_empty() {
        format!(" {field}: todo ")
    } else if inner.ends_with(',') {
        format!(" {field}: todo")
    } else {
        format!(", {field}: todo")
    };
    let (line, ch) = idx.position(text, insert_byte);
    Some(TextEdit {
        range: Range {
            start: Position {
                line,
                character: ch,
            },
            end: Position {
                line,
                character: ch,
            },
        },
        new_text,
    })
}

fn extract_unused_binding(message: &str) -> Option<String> {
    let idx = message.find("local binding `")?;
    let rest = &message[idx + "local binding `".len()..];
    let end = rest.find('`')?;
    let val = rest[..end].trim();
    if !val.is_empty()
        && val
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80)
    {
        Some(val.to_string())
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Edit builders
// ---------------------------------------------------------------------------

fn build_add_needs_edit(
    text: &str,
    tokens: &[Token],
    idx: &LineIndex,
    diag_range: Range,
    service: &str,
) -> Option<TextEdit> {
    let (diag_lo, _) = diag_range.byte_span(text, idx);
    let header = find_enclosing_fn(text, tokens, diag_lo)?;

    if let Some(close_byte) = header.needs_close_byte {
        if clause_contains(&header.needs_text, service) {
            return None;
        }
        let insert_byte = trim_ws_before(text, close_byte);
        let prefix = if header.needs_text.trim().is_empty() {
            " "
        } else {
            ", "
        };
        let (line, ch) = idx.position(text, insert_byte);
        return Some(TextEdit {
            range: Range {
                start: Position {
                    line,
                    character: ch,
                },
                end: Position {
                    line,
                    character: ch,
                },
            },
            new_text: format!("{prefix}{service}"),
        });
    }

    // No `needs` clause yet: insert right before `fails` (if present) or before `{`.
    let anchor = header.fails_kw_byte.unwrap_or(header.body_open_byte);
    let insert_byte = trim_ws_before(text, anchor);
    let (line, ch) = idx.position(text, insert_byte);
    Some(TextEdit {
        range: Range {
            start: Position {
                line,
                character: ch,
            },
            end: Position {
                line,
                character: ch,
            },
        },
        new_text: format!(" needs {{ {service} }}"),
    })
}

fn build_add_fails_edit(
    text: &str,
    tokens: &[Token],
    idx: &LineIndex,
    diag_range: Range,
    err_ty: &str,
) -> Option<TextEdit> {
    let (diag_lo, _) = diag_range.byte_span(text, idx);
    let header = find_enclosing_fn(text, tokens, diag_lo)?;

    if let Some(close_byte) = header.fails_close_byte {
        if clause_contains(&header.fails_text, err_ty) {
            return None;
        }
        let insert_byte = trim_ws_before(text, close_byte);
        let prefix = if header.fails_text.trim().is_empty() {
            " "
        } else {
            ", "
        };
        let (line, ch) = idx.position(text, insert_byte);
        return Some(TextEdit {
            range: Range {
                start: Position {
                    line,
                    character: ch,
                },
                end: Position {
                    line,
                    character: ch,
                },
            },
            new_text: format!("{prefix}{err_ty}"),
        });
    }

    let insert_byte = trim_ws_before(text, header.body_open_byte);
    let (line, ch) = idx.position(text, insert_byte);
    Some(TextEdit {
        range: Range {
            start: Position {
                line,
                character: ch,
            },
            end: Position {
                line,
                character: ch,
            },
        },
        new_text: format!(" fails {{ {err_ty} }}"),
    })
}

fn build_prefix_mode_edit(
    text: &str,
    idx: &LineIndex,
    diag_range: Range,
    mode: &str,
) -> Option<TextEdit> {
    let (lo, _) = diag_range.byte_span(text, idx);
    let before = text[..lo].trim_end();
    if before.ends_with(mode)
        && before[..before.len() - mode.len()]
            .bytes()
            .last()
            .is_none_or(|b| !(b.is_ascii_alphanumeric() || b == b'_'))
    {
        return None;
    }
    let (line, ch) = idx.position(text, lo);
    Some(TextEdit {
        range: Range {
            start: Position {
                line,
                character: ch,
            },
            end: Position {
                line,
                character: ch,
            },
        },
        new_text: format!("{mode} "),
    })
}

fn build_remove_let_mut_edit(text: &str, idx: &LineIndex, diag_range: Range) -> Option<TextEdit> {
    let (lo, mut hi) = diag_range.byte_span(text, idx);
    let slice = text.get(lo..hi)?;
    if slice.trim() != "mut" {
        return None;
    }
    if text.as_bytes().get(hi) == Some(&b' ') {
        hi += 1;
    }
    let (sl, sc) = idx.position(text, lo);
    let (el, ec) = idx.position(text, hi);
    Some(TextEdit {
        range: Range {
            start: Position {
                line: sl,
                character: sc,
            },
            end: Position {
                line: el,
                character: ec,
            },
        },
        new_text: String::new(),
    })
}

fn build_prefix_underscore_edit(
    text: &str,
    tokens: &[Token],
    idx: &LineIndex,
    diag_range: Range,
    name: &str,
) -> Option<TextEdit> {
    let (lo, hi) = diag_range.byte_span(text, idx);
    let tok = tokens
        .iter()
        .find(|t| t.kind == TokenKind::Ident && t.text == name && t.start >= lo && t.end <= hi)?;
    let (line, ch) = idx.position(text, tok.start);
    Some(TextEdit {
        range: Range {
            start: Position {
                line,
                character: ch,
            },
            end: Position {
                line,
                character: ch,
            },
        },
        new_text: "_".to_string(),
    })
}

// ---------------------------------------------------------------------------
// Function header scanner
// ---------------------------------------------------------------------------

fn closing(tokens: &[&Token], start: usize, open: &str, close: &str) -> Option<usize> {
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

fn find_enclosing_fn(text: &str, tokens: &[Token], offset: usize) -> Option<FnHeader> {
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Newline))
        .collect();
    let mut best: Option<FnHeader> = None;
    let mut i = 0usize;
    while i < ts.len() {
        if ts[i].kind == TokenKind::Ident && ts[i].text == "fn" {
            // Find parameter list `(...)` (skipping name and optional `<...>`).
            let mut j = i + 1;
            if ts.get(j).is_some_and(|t| t.kind == TokenKind::Ident) {
                j += 1;
            }
            if ts.get(j).is_some_and(|t| t.is_punct("<")) {
                if let Some(end) = closing(&ts, j, "<", ">") {
                    j = end + 1;
                }
            }
            if !ts.get(j).is_some_and(|t| t.is_punct("(")) {
                i += 1;
                continue;
            }
            let Some(args_end) = closing(&ts, j, "(", ")") else {
                i += 1;
                continue;
            };
            let mut k = args_end + 1;
            let mut needs_close_byte = None;
            let mut needs_text = String::new();
            let mut fails_kw_byte = None;
            let mut fails_close_byte = None;
            let mut fails_text = String::new();
            let mut body_open = None;

            while k < ts.len() {
                match ts[k].text.as_str() {
                    "needs" => {
                        if ts.get(k + 1).is_some_and(|t| t.is_punct("{")) {
                            if let Some(end) = closing(&ts, k + 1, "{", "}") {
                                let open_b = ts[k + 1].end;
                                let close_b = ts[end].start;
                                needs_close_byte = Some(close_b);
                                needs_text = text.get(open_b..close_b).unwrap_or("").to_string();
                                k = end + 1;
                                continue;
                            }
                        }
                        k += 1;
                    }
                    "fails" => {
                        fails_kw_byte = Some(ts[k].start);
                        if ts.get(k + 1).is_some_and(|t| t.is_punct("{")) {
                            if let Some(end) = closing(&ts, k + 1, "{", "}") {
                                let open_b = ts[k + 1].end;
                                let close_b = ts[end].start;
                                fails_close_byte = Some(close_b);
                                fails_text = text.get(open_b..close_b).unwrap_or("").to_string();
                                k = end + 1;
                                continue;
                            }
                        }
                        k += 1;
                    }
                    "from" | "ensures" | "requires" => {
                        if ts.get(k + 1).is_some_and(|t| t.is_punct("{")) {
                            if let Some(end) = closing(&ts, k + 1, "{", "}") {
                                k = end + 1;
                                continue;
                            }
                        }
                        k += 1;
                    }
                    "{" => {
                        body_open = Some(k);
                        break;
                    }
                    "fn" | "struct" | "enum" | "service" | "trait" | "impl" | "test" => break,
                    _ => k += 1,
                }
            }

            if let Some(open_idx) = body_open {
                let open_byte = ts[open_idx].start;
                let close_byte = closing(&ts, open_idx, "{", "}")
                    .map(|end| ts[end].end)
                    .unwrap_or(text.len());
                if open_byte < offset && offset <= close_byte {
                    let candidate = FnHeader {
                        body_open_byte: open_byte,
                        body_close_byte: close_byte,
                        needs_close_byte,
                        needs_text,
                        fails_kw_byte,
                        fails_close_byte,
                        fails_text,
                    };
                    // Pick the innermost enclosing `fn` when nested.
                    if best.as_ref().is_none_or(|b| {
                        candidate.body_close_byte - candidate.body_open_byte
                            <= b.body_close_byte - b.body_open_byte
                    }) {
                        best = Some(candidate);
                    }
                }
            }
        }
        i += 1;
    }
    best
}

fn trim_ws_before(text: &str, mut byte: usize) -> usize {
    let b = text.as_bytes();
    while byte > 0 && matches!(b[byte - 1], b' ' | b'\t') {
        byte -= 1;
    }
    byte
}

fn clause_contains(clause: &str, item: &str) -> bool {
    clause.split(',').any(|part| part.trim() == item)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lint::apply_edits;

    fn apply_first(text: &str, actions: &[Value], uri: &str) -> String {
        assert!(!actions.is_empty(), "expected at least one quick fix");
        let edits: Vec<TextEdit> = actions[0]["edit"]["changes"][uri]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| TextEdit {
                range: parse_range(&e["range"]).unwrap(),
                new_text: e["newText"].as_str().unwrap().to_string(),
            })
            .collect();
        apply_edits(text, &edits)
    }

    #[test]
    fn adds_missing_needs_and_appends_to_existing_needs() {
        let uri = "file:///demo/src/services.blood";
        let src = "pub fn read_limit() -> u64 {\n    std.sys.Fs.read_text(\"limit.txt\") ?? \"10\"\n    10\n}\n";
        let diag = json!({
            "range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 38}},
            "code": "service_wiring",
            "source": "blood",
            "message": "rejected service_wiring: this call needs `std.sys.Fs`, which the enclosing definition does not hold"
        });
        let actions = quick_fixes(
            uri,
            src,
            std::slice::from_ref(&diag),
            &[],
            Range::new(1, 10, 10),
            &[],
            None,
        );
        assert_eq!(
            actions[0]["title"],
            "Add `needs { std.sys.Fs }` to function signature"
        );
        let fixed = apply_first(src, &actions, uri);
        assert!(
            fixed.starts_with("pub fn read_limit() -> u64 needs { std.sys.Fs } {"),
            "{fixed}"
        );

        // Inserts `needs` BEFORE existing `fails`.
        let src_with_fails =
            "pub fn f() -> str fails { std.sys.IoError } {\n    std.sys.Fs.read_text(\"a\")?\n}\n";
        let actions2 = quick_fixes(
            uri,
            src_with_fails,
            std::slice::from_ref(&diag),
            &[],
            Range::new(1, 10, 10),
            &[],
            None,
        );
        let fixed2 = apply_first(src_with_fails, &actions2, uri);
        assert!(
            fixed2
                .starts_with("pub fn f() -> str needs { std.sys.Fs } fails { std.sys.IoError } {"),
            "{fixed2}"
        );

        // Appends to an existing `needs { std.sys.Env }`.
        let src_with_needs =
            "pub fn f() -> str needs { std.sys.Env } {\n    std.sys.Fs.read_text(\"a\")?\n}\n";
        let actions3 = quick_fixes(
            uri,
            src_with_needs,
            &[diag],
            &[],
            Range::new(1, 10, 10),
            &[],
            None,
        );
        let fixed3 = apply_first(src_with_needs, &actions3, uri);
        assert!(
            fixed3.starts_with("pub fn f() -> str needs { std.sys.Env, std.sys.Fs } {"),
            "{fixed3}"
        );
    }

    #[test]
    fn adds_missing_fails_and_appends_to_existing_fails() {
        let uri = "file:///demo/src/services.blood";
        let src = "pub fn f() -> str needs { std.sys.Fs } {\n    std.sys.Fs.read_text(\"a\")?\n}\n";
        let diag = json!({
            "range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 30}},
            "code": "unhandled_failure",
            "source": "blood",
            "message": "rejected unhandled_failure: `std.sys.IoError` is not handled here — add `std.sys.IoError` to this function's `fails { ... }` clause"
        });
        let actions = quick_fixes(
            uri,
            src,
            std::slice::from_ref(&diag),
            &[],
            Range::new(1, 8, 8),
            &[],
            None,
        );
        let fixed = apply_first(src, &actions, uri);
        assert!(
            fixed.starts_with("pub fn f() -> str needs { std.sys.Fs } fails { std.sys.IoError } {"),
            "{fixed}"
        );

        let src2 =
            "pub fn f() -> str fails { std.Malformed } {\n    std.sys.Fs.read_text(\"a\")?\n}\n";
        let actions2 = quick_fixes(uri, src2, &[diag], &[], Range::new(1, 8, 8), &[], None);
        let fixed2 = apply_first(src2, &actions2, uri);
        assert!(
            fixed2.starts_with("pub fn f() -> str fails { std.Malformed, std.sys.IoError } {"),
            "{fixed2}"
        );
    }

    #[test]
    fn fixes_convention_mismatch_let_mut_and_unused_local() {
        let uri = "file:///demo/src/main.blood";

        // `convention_mismatch` -> `mut v`
        let src1 = "pub fn caller() {\n    bump(v)\n}\n";
        let diag1 = json!({
            "range": {"start": {"line": 1, "character": 9}, "end": {"line": 1, "character": 10}},
            "code": "convention_mismatch",
            "source": "blood",
            "message": "rejected convention_mismatch: `bump` takes argument 1 by `mut`, but this argument is `view`"
        });
        let a1 = quick_fixes(uri, src1, &[diag1], &[], Range::new(1, 9, 9), &[], None);
        assert_eq!(
            apply_first(src1, &a1, uri),
            "pub fn caller() {\n    bump(mut v)\n}\n"
        );

        // `old_syntax` -> remove `mut `
        let src2 = "pub fn f() -> u64 {\n    let mut x: u64 = 1\n    x\n}\n";
        let diag2 = json!({
            "range": {"start": {"line": 1, "character": 8}, "end": {"line": 1, "character": 11}},
            "code": "old_syntax",
            "source": "blood",
            "message": "rejected old_syntax: `let mut` was removed; write `let` instead"
        });
        let a2 = quick_fixes(uri, src2, &[diag2], &[], Range::new(1, 9, 9), &[], None);
        assert_eq!(
            apply_first(src2, &a2, uri),
            "pub fn f() -> u64 {\n    let x: u64 = 1\n    x\n}\n"
        );

        // `unused_local` -> prefix with `_`
        let src3 = "pub fn f() -> u64 {\n    let unused: u64 = 1\n    0\n}\n";
        let finding = LintDiagnostic {
            rule: "unused_local".into(),
            fixable: false,
            message: "local binding `unused` is never read".into(),
            suggestion: Some("prefix it with `_`".into()),
            range: Range::new(1, 4, 23),
            byte_lo: 24,
            byte_hi: 43,
            diagnostic: json!({"code": "unused_local", "source": "blood-lint", "range": Range::new(1, 4, 23).to_value(), "message": "m"}),
        };
        let a3 = quick_fixes(uri, src3, &[], &[finding], Range::new(1, 8, 8), &[], None);
        assert_eq!(
            apply_first(src3, &a3, uri),
            "pub fn f() -> u64 {\n    let _unused: u64 = 1\n    0\n}\n"
        );
    }
}
