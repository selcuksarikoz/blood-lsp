//! Editor features implemented locally: completion, document highlight and
//! code actions built from lint findings.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::lexer::{lex, Token, TokenKind};
use crate::lint::LintDiagnostic;
use crate::text::LineIndex;
use crate::types::{Range, TextEdit};

pub const KEYWORD_COMPLETIONS: &[&str] = &[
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
    "pub",
    "priv",
    "as",
    "true",
    "false",
    "self",
    "quote",
];

pub const PRIMITIVE_COMPLETIONS: &[&str] = &[
    "bool", "str", "u8", "u16", "u32", "u64", "i8", "i16", "i32", "i64", "f16", "f32", "f64",
    "std", "Vec", "Option", "Result", "Map",
];

pub const ATTRIBUTE_COMPLETIONS: &[(&str, &str)] = &[
    ("derive", "derive($1)"),
    ("inline", "inline"),
    ("overflow", "overflow(${1:wrap})"),
    ("target", "target(${1:os: \"macos\"})"),
    ("export", "export(${1:name})"),
    ("c_fn", "c_fn"),
    ("indirect", "indirect"),
    ("repr", "repr(${1:C})"),
    ("interior_mut", "interior_mut"),
    ("budget", "budget(${1:max_heap_allocs: 0})"),
    ("sealed", "sealed"),
    ("prelude", "prelude"),
];

pub fn is_keyword_word(s: &str) -> bool {
    KEYWORD_COMPLETIONS.contains(&s)
}

/// Byte ranges (relative to the start of `tok.text`) of the code inside
/// `${...}` interpolations of a plain `"..."` string literal.
pub fn interpolation_spans(tok: &Token) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    if tok.kind != TokenKind::Str {
        return spans;
    }
    let t = &tok.text;
    if !t.starts_with('"') || t.starts_with("\"\"\"") {
        return spans;
    }
    let b = t.as_bytes();
    let mut i = 1usize;
    while i < b.len() {
        match b[i] {
            b'\\' => i = (i + 2).min(b.len()),
            b'$' if i + 1 < b.len() && b[i + 1] == b'{' => {
                let start = i + 2;
                let mut j = start;
                let mut depth = 1usize;
                while j < b.len() && depth > 0 {
                    match b[j] {
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        b'"' => {
                            // Skip a nested string literal.
                            j += 1;
                            while j < b.len() {
                                if b[j] == b'\\' {
                                    j += 2;
                                    continue;
                                }
                                if b[j] == b'"' {
                                    break;
                                }
                                j += 1;
                            }
                        }
                        _ => {}
                    }
                    if depth == 0 {
                        break;
                    }
                    j += 1;
                }
                spans.push((start, j.min(b.len())));
                i = j.max(start);
            }
            b'"' => break,
            _ => i += 1,
        }
    }
    spans
}

/// True when `offset` falls inside a comment or inside the literal text of a
/// string (not inside `${...}` interpolation code).
pub fn in_comment_or_string(tokens: &[Token], offset: usize) -> bool {
    for tok in tokens {
        if tok.kind == TokenKind::Comment {
            // A cursor at the end of a comment is still on the comment (the
            // newline, if any, is a separate token).
            if offset >= tok.start && offset <= tok.end {
                return true;
            }
            continue;
        }
        if offset < tok.start || offset >= tok.end {
            continue;
        }
        match tok.kind {
            TokenKind::Comment => return true,
            TokenKind::Str => {
                let rel = offset - tok.start;
                let code = interpolation_spans(tok)
                    .into_iter()
                    .any(|(lo, hi)| rel >= lo && rel <= hi);
                return !code;
            }
            _ => return false,
        }
    }
    false
}

/// Identifier-ish prefix ending at `offset`.
fn completion_prefix(text: &str, offset: usize) -> (usize, &str) {
    let b = text.as_bytes();
    let mut start = offset.min(b.len());
    while start > 0 {
        let c = b[start - 1];
        if c == b'_' || c.is_ascii_alphanumeric() || c >= 0x80 {
            start -= 1;
        } else {
            break;
        }
    }
    (start, &text[start..offset.min(text.len())])
}

fn position_of(text: &str, idx: &LineIndex, offset: usize) -> Value {
    let (l, c) = idx.position(text, offset);
    json!({"line": l, "character": c})
}

/// Local, syntax-aware completion: attributes after `@`, plus keywords,
/// primitive types and identifiers from the current document. Member
/// completion after `.` uses explicit same-file struct types and, when
/// available, the cached symbol index (`std.`, `std.sys.`, `std.sys.Fs.`, etc.).
#[cfg(test)]
pub fn completion(text: &str, offset: usize, enabled: bool) -> Value {
    completion_with_symbols(text, offset, enabled, None)
}

pub fn completion_with_symbols(
    text: &str,
    offset: usize,
    enabled: bool,
    symbols: Option<&crate::symbols::SymbolIndex>,
) -> Value {
    let empty = json!({"isIncomplete": false, "items": []});
    if !enabled {
        return empty;
    }
    let offset = offset.min(text.len());
    let tokens = lex(text);
    if in_comment_or_string(&tokens, offset) {
        return empty;
    }
    let idx = LineIndex::new(text);
    let (prefix_start, prefix) = completion_prefix(text, offset);
    let prefix_lower = prefix.to_lowercase();
    let before = if prefix_start > 0 {
        text.as_bytes()[prefix_start - 1]
    } else {
        0
    };

    let mut items: Vec<Value> = Vec::new();
    let edit_range = json!({"start": position_of(text, &idx, prefix_start), "end": position_of(text, &idx, offset)});

    if before == b'@' {
        for (name, insert) in ATTRIBUTE_COMPLETIONS {
            if !name.to_lowercase().starts_with(&prefix_lower) || name.eq_ignore_ascii_case(prefix)
            {
                continue;
            }
            let mut item = json!({
                "label": name,
                "kind": 14,
                "detail": "attribute",
                "sortText": format!("0_{name}"),
                "insertTextFormat": 2,
                "textEdit": {"range": edit_range, "newText": insert},
            });
            if name == &"derive" {
                if let Some(o) = item.as_object_mut() {
                    o.insert("filterText".into(), json!(name));
                }
            }
            items.push(item);
        }
        return json!({"isIncomplete": false, "items": items});
    }

    if before == b'.' {
        let mut dot_items =
            crate::member_completion::complete(&tokens, prefix_start, prefix, &edit_range);
        if dot_items.is_empty() {
            if let Some(sym_idx) = symbols {
                if let Some(dotted) = crate::symbols::dotted_path_before_dot(&tokens, prefix_start)
                {
                    let doc_ns = crate::symbols::document_namespace(&tokens);
                    dot_items =
                        sym_idx.complete_path(&dotted, prefix, doc_ns.as_deref(), &edit_range);
                }
                if dot_items.is_empty() {
                    dot_items = crate::member_completion::complete_builtin_methods(
                        text,
                        &tokens,
                        prefix_start,
                        prefix,
                        &edit_range,
                        sym_idx,
                    );
                }
                if dot_items.is_empty() {
                    dot_items = crate::member_completion::complete_shorthand_variants(
                        &tokens,
                        prefix_start,
                        prefix,
                        &edit_range,
                    );
                }
            }
        }
        return json!({"isIncomplete": false, "items": dot_items});
    }

    // Struct literal field completion inside `Point { | }`.
    if symbols.is_some() {
        let struct_fields = crate::member_completion::complete_struct_literal_fields(
            &tokens,
            prefix_start,
            prefix,
            &edit_range,
        );
        if !struct_fields.is_empty() {
            return json!({"isIncomplete": false, "items": struct_fields});
        }
    }

    // Collect document identifiers with their use sites.
    let mut idents: BTreeMap<String, (u8, u32)> = BTreeMap::new(); // name -> (kind, count)
    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind != TokenKind::Ident || is_keyword_word(&tok.text) {
            continue;
        }
        let next = tokens.get(i + 1).filter(|t| t.kind != TokenKind::Newline);
        let is_call = next.map(|t| t.is_punct("(")).unwrap_or(false);
        let all_caps = tok.text.len() > 1
            && tok.text.chars().any(|c| c.is_ascii_uppercase())
            && tok
                .text
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        let kind: u8 = if is_call {
            3
        } else if all_caps {
            21
        } else if tok
            .text
            .chars()
            .next()
            .map(|c| c.is_ascii_uppercase())
            .unwrap_or(false)
        {
            22
        } else {
            6
        };
        let entry = idents.entry(tok.text.clone()).or_insert((kind, 0));
        entry.1 += 1;
    }
    // Most-used identifiers first, then alphabetical via the BTreeMap order.
    let prefix_lower = prefix.to_lowercase();
    let mut names: Vec<(String, u8, u32)> = idents
        .into_iter()
        .filter(|(name, _)| {
            !name.eq_ignore_ascii_case(prefix) && name.to_lowercase().starts_with(&prefix_lower)
        })
        .map(|(name, (kind, count))| (name, kind, count))
        .collect();
    // Exact-case prefix matches first, then by usage count, then alphabetically.
    names.sort_by(|a, b| {
        let a_exact = a.0.starts_with(prefix);
        let b_exact = b.0.starts_with(prefix);
        b_exact
            .cmp(&a_exact)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (name, kind, _) in names.iter().take(200) {
        seen.insert(name.clone());
        items.push(json!({
            "label": name,
            "kind": kind,
            "sortText": format!("0_{name}"),
            "textEdit": {"range": edit_range, "newText": name},
        }));
    }
    for kw in KEYWORD_COMPLETIONS {
        if *kw == prefix || !kw.starts_with(prefix_lower.as_str()) || !seen.insert(kw.to_string()) {
            continue;
        }
        items.push(json!({
            "label": kw,
            "kind": 14,
            "detail": "keyword",
            "sortText": format!("1_{kw}"),
            "textEdit": {"range": edit_range, "newText": kw},
        }));
    }
    for ty in PRIMITIVE_COMPLETIONS {
        if *ty == prefix || !ty.to_lowercase().starts_with(&prefix_lower) {
            continue;
        }
        if KEYWORD_COMPLETIONS.contains(ty) || !seen.insert(ty.to_string()) {
            continue;
        }
        items.push(json!({
            "label": ty,
            "kind": 14,
            "detail": "type",
            "sortText": format!("2_{ty}"),
            "textEdit": {"range": edit_range, "newText": ty},
        }));
    }
    if prefix.is_empty() {
        // Unfiltered request (e.g. manual trigger): keep the list focused.
        items.truncate(200);
    }
    json!({"isIncomplete": false, "items": items})
}

/// Highlights every occurrence of the identifier under `offset`.
pub fn document_highlights(text: &str, offset: usize, enabled: bool) -> Vec<Value> {
    if !enabled {
        return Vec::new();
    }
    let offset = offset.min(text.len());
    let tokens = lex(text);
    let mut inside_target: Option<&str> = None;
    let mut edge_target: Option<&str> = None;
    for tok in &tokens {
        if tok.kind != TokenKind::Ident || is_keyword_word(&tok.text) {
            continue;
        }
        if tok.start <= offset && offset < tok.end {
            inside_target = Some(tok.text.as_str());
            break;
        }
        if edge_target.is_none() && offset == tok.end {
            edge_target = Some(tok.text.as_str());
        }
    }
    let target = inside_target.or(edge_target);
    let Some(word) = target else {
        return Vec::new();
    };
    let idx = LineIndex::new(text);
    let mut out = Vec::new();
    for tok in &tokens {
        if tok.kind == TokenKind::Ident && tok.text == word {
            let (sl, sc) = idx.position(text, tok.start);
            let (el, ec) = idx.position(text, tok.end);
            out.push(json!({
                "range": {"start": {"line": sl, "character": sc}, "end": {"line": el, "character": ec}},
                "kind": 1,
            }));
            if out.len() >= 1000 {
                break;
            }
        }
    }
    out
}

/// LSP kind matching: a requested kind `source` covers `source.fixAll`.
pub fn kind_allowed(only: Option<&[String]>, kind: &str) -> bool {
    match only {
        None => true,
        Some([]) => true,
        Some(list) => list
            .iter()
            .any(|req| kind == req || kind.starts_with(&format!("{req}."))),
    }
}

/// Builds `textDocument/codeAction` results. `fix_edits` are the edits returned
/// by `blood lint --fix` for the whole document (computed lazily, only when a
/// fixable finding could apply); `context_codes` are the diagnostic codes the
/// client sent along with the request.
pub fn code_actions(
    uri: &str,
    findings: &[LintDiagnostic],
    request_range: Range,
    context_codes: &[String],
    only: Option<&[String]>,
    fix_edits: Option<&[TextEdit]>,
) -> Vec<Value> {
    let Some(edits) = fix_edits.filter(|e| !e.is_empty()) else {
        return Vec::new();
    };
    if findings.iter().all(|f| !f.fixable) {
        return Vec::new();
    }
    // Relevant findings: reported in the request context or overlapping the range.
    let relevant: Vec<&LintDiagnostic> = findings
        .iter()
        .filter(|f| f.fixable)
        .filter(|f| {
            context_codes.iter().any(|c| c == &f.rule) || ranges_overlap(f.range, request_range)
        })
        .collect();
    let edits_json: Vec<Value> = edits.iter().map(TextEdit::to_value).collect();
    let mut out = Vec::new();
    if kind_allowed(only, "quickfix") {
        for f in relevant {
            let title = match f
                .suggestion
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(s) => format!("Fix {}: {}", f.rule, first_line(s)),
                None => format!("Fix {}: {}", f.rule, first_line(&f.message)),
            };
            out.push(json!({
                "title": title,
                "kind": "quickfix",
                "diagnostics": [f.diagnostic.clone()],
                "isPreferred": true,
                "edit": {"changes": {uri: edits_json.clone()}},
            }));
        }
    }
    if kind_allowed(only, "source.fixAll") {
        let count = findings.iter().filter(|f| f.fixable).count();
        out.push(json!({
            "title": match count {
                1 => "Fix 1 auto-fixable Blood lint finding".to_string(),
                n => format!("Fix {n} auto-fixable Blood lint findings"),
            },
            "kind": "source.fixAll",
            "edit": {"changes": {uri: edits_json}},
        }));
    }
    out
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("").trim()
}

/// Whether two LSP ranges share at least one byte position (using the given
/// document text for offset conversion).
pub fn ranges_overlap_in_text(a: Range, b: Range, text: &str) -> bool {
    let idx = LineIndex::new(text);
    let (a0, a1) = a.byte_span(text, &idx);
    let (b0, b1) = b.byte_span(text, &idx);
    let a_empty = a0 == a1;
    let b_empty = b0 == b1;
    if a_empty && b_empty {
        return a0 == b0;
    }
    if a_empty {
        return b0 <= a0 && a0 < b1;
    }
    if b_empty {
        return a0 <= b0 && b0 < a1;
    }
    a0 < b1 && b0 < a1
}

/// Range overlap on a single line without document text (fallback used when
/// positions are on one line; multi-line ranges compare line spans).
fn ranges_overlap(a: Range, b: Range) -> bool {
    // Conservative line/character overlap: enough for lint findings (single
    // line) and cursor ranges.
    if a.start.line == a.end.line && b.start.line == b.end.line {
        if a.start.line != b.start.line {
            return false;
        }
        if a.start == a.end {
            return b.start.character <= a.start.character && a.start.character <= b.end.character;
        }
        if b.start == b.end {
            return a.start.character <= b.start.character && b.start.character <= a.end.character;
        }
        return a.start.character < b.end.character && b.start.character < a.end.character;
    }
    a.start.line <= b.end.line && b.start.line <= a.end.line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::LineIndex as LI;

    fn items(v: &Value) -> &Vec<Value> {
        v["items"].as_array().unwrap()
    }

    fn labels(v: &Value) -> Vec<String> {
        items(v)
            .iter()
            .map(|i| i["label"].as_str().unwrap().to_string())
            .collect()
    }

    const DOC: &str = r#"namespace demo

pub struct Point {
    x: u64
    y: u64
}

@derive(Eq, Copy)
pub struct Pair {
    a: Point
    b: Point
}

pub fn distance(p: Point, q: Point) -> u64 {
    let dx: u64 = p.x - q.x
    let dy: u64 = p.y - q.y
    dx * dx + dy * dy
}

pub fn use_pair(pair: Pair) -> u64 {
    let total: u64 = distance(pair.a, pair.b)
    // comment mention of distance
    let text = "distance in string"
    total
}
"#;

    fn lint_diag(rule: &str, fixable: bool, line: u32, sc: u32, ec: u32) -> LintDiagnostic {
        let range = Range::new(line, sc, ec);
        LintDiagnostic {
            rule: rule.into(),
            fixable,
            message: format!("message for {rule}"),
            suggestion: if fixable {
                Some(format!("apply {rule} fix"))
            } else {
                None
            },
            range,
            byte_lo: 0,
            byte_hi: 0,
            diagnostic: json!({"range": range.to_value(), "code": rule, "source": "blood-lint", "message": "m"}),
        }
    }

    // ---------------- lexer helpers / string awareness ----------------

    #[test]
    fn detects_comments_and_strings() {
        let text = "let x = 1 // a comment\nlet s = \"a ${y + 1} b\"\n";
        let toks = lex(text);
        assert!(in_comment_or_string(&toks, text.find("comment").unwrap()));
        let interp = text.find("y + 1").unwrap();
        assert!(
            !in_comment_or_string(&toks, interp),
            "interpolation is code"
        );
        let literal = text.find("\"a ").unwrap() + 1;
        assert!(in_comment_or_string(&toks, literal));
        let code = text.find("let x").unwrap();
        assert!(!in_comment_or_string(&toks, code));
    }

    #[test]
    fn interpolation_spans_handle_nested_braces_and_strings() {
        let toks = lex(r#""v=${f("}", {a: 1})} end""#);
        let spans = interpolation_spans(&toks[0]);
        assert_eq!(spans.len(), 1);
        let code = &toks[0].text[spans[0].0..spans[0].1];
        assert_eq!(code, r#"f("}", {a: 1})"#);
        // Raw / block / byte strings have no interpolation code.
        for src in [
            r##"r#"${x}"#"##,
            "\"\"\"${x}\"\"\"",
            "b\"${x}\"",
            "c\"${x}\"",
        ] {
            let t = lex(src);
            assert!(interpolation_spans(&t[0]).is_empty(), "{src}");
        }
    }

    // ---------------- completion ----------------

    #[test]
    fn completion_offers_document_identifiers_keywords_and_types() {
        // Identifier prefix `dis` inside a function body.
        let doc2 = format!("{DOC}fn z() -> u64 {{\n    dis\n}}\n");
        let off = doc2.find("    dis\n").unwrap() + "    dis".len();
        let v = completion(&doc2, off, true);
        assert_eq!(labels(&v), vec!["distance"]);
        let item = &items(&v)[0];
        assert_eq!(item["kind"], 3, "call target is a function");
        let line = doc2[..off].matches('\n').count() as u64;
        assert_eq!(
            item["textEdit"]["range"]["start"],
            json!({"line": line, "character": 4})
        );
        assert_eq!(
            item["textEdit"]["range"]["end"],
            json!({"line": line, "character": 7})
        );
        assert_eq!(item["textEdit"]["newText"], "distance");

        // Keyword prefixes.
        let doc3 = format!("{DOC}fn z() {{\n    re\n}}\n");
        let off3 = doc3.find("    re\n").unwrap() + "    re".len();
        let ls = labels(&completion(&doc3, off3, true));
        assert!(ls.contains(&"return".to_string()));
        assert!(ls.contains(&"requires".to_string()));
        assert!(!ls.contains(&"let".to_string()));

        // Type prefix.
        let doc4 = format!("{DOC}fn z(v: u6) {{}}\n");
        let off4 = doc4.find("u6)").unwrap() + 2;
        assert_eq!(labels(&completion(&doc4, off4, true)), vec!["u64"]);

        // Struct-typed identifiers are sorted by usage (Point is used more than Pair).
        let doc5 = format!("{DOC}fn z() {{\n    Poi\n}}\n");
        let off5 = doc5.find("    Poi\n").unwrap() + "    Poi".len();
        let v5 = completion(&doc5, off5, true);
        assert_eq!(labels(&v5), vec!["Point"]);
        assert_eq!(items(&v5)[0]["kind"], 22);
        let doc5b = format!("{DOC}fn z() {{\n    P\n}}\n");
        let off5b = doc5b.find("    P\n").unwrap() + "    P".len();
        let v5b = completion(&doc5b, off5b, true);
        let ls5b = labels(&v5b);
        // Exact-case matches come first (sorted by usage), then case-insensitive ones.
        assert_eq!(
            &ls5b[..2],
            &["Point".to_string(), "Pair".to_string()],
            "{ls5b:?}"
        );
        assert!(ls5b.contains(&"pair".to_string()));
        assert!(ls5b.contains(&"pub".to_string()));
        assert!(ls5b.iter().position(|l| l == "pair").unwrap() > 1);
        assert_eq!(items(&v5b)[1]["kind"], 22);

        // Exact matches are not suggested again.
        let doc6 = format!("{DOC}fn z() {{\n    distance\n}}\n");
        let off6 = doc6.find("    distance\n").unwrap() + "    distance".len();
        assert!(labels(&completion(&doc6, off6, true)).is_empty());
    }

    #[test]
    fn completion_suggests_attributes_after_at() {
        let src = "@der\nfn f() {}\n";
        let off = src.find("@der").unwrap() + 4;
        let v = completion(src, off, true);
        assert_eq!(labels(&v), vec!["derive"]);
        let item = &items(&v)[0];
        assert_eq!(item["insertTextFormat"], 2);
        assert_eq!(
            item["textEdit"]["range"]["start"],
            json!({"line": 0, "character": 1})
        );
        assert_eq!(item["textEdit"]["newText"], "derive($1)");
        // All attributes on a bare `@`.
        let src2 = "@\n";
        let v2 = completion(src2, 1, true);
        assert_eq!(labels(&v2).len(), ATTRIBUTE_COMPLETIONS.len());
        // Exact attribute name is not re-suggested.
        let src3 = "@derive\n";
        assert!(labels(&completion(src3, 7, true)).is_empty());
    }

    #[test]
    fn completion_stays_silent_in_comments_strings_and_member_access() {
        let src =
            "// dist\nlet s = \"dist\"\nlet m = obj.dis\nlet e = obj.\nlet distance: u64 = 1\n";
        let at = |needle: &str| src.find(needle).unwrap() + needle.len();
        assert!(items(&completion(src, at("// dist"), true)).is_empty());
        assert!(items(&completion(src, at("\"dist"), true)).is_empty());
        assert!(items(&completion(src, at("obj.dis"), true)).is_empty());
        assert!(items(&completion(src, at("obj."), true)).is_empty());
        // Interpolation code is code again: `${dis|}` completes `distance`.
        let s3 = "let distance: u64 = 1\nlet s = \"v=${dis}\"\n";
        let off3 = s3.find("dis}").unwrap() + 3;
        assert_eq!(labels(&completion(s3, off3, true)), vec!["distance"]);
        // Cursor right after the closing brace is back in literal text.
        let off4 = s3.find("dis}").unwrap() + 4;
        assert!(items(&completion(s3, off4, true)).is_empty());
        // A string without interpolation never completes.
        let s4 = "let distance: u64 = 1\nlet s = \"dis\"\n";
        let off5 = s4.find("\"dis").unwrap() + 4;
        assert!(items(&completion(s4, off5, true)).is_empty());
        // Unfinished interpolation at the end of the file still offers completion.
        let s5 = "let distance: u64 = 1\nlet s = \"v=${dis";
        assert_eq!(labels(&completion(s5, s5.len(), true)), vec!["distance"]);
    }

    #[test]
    fn completion_respects_disable_switch_and_utf16_columns() {
        let src = "let distance: u64 = 1\n// ğ😀 dist\nlet dis";
        let off = src.len();
        assert!(items(&completion(src, off, false)).is_empty());
        let v = completion(src, off, true);
        assert_eq!(labels(&v), vec!["distance"]);
        let item = &items(&v)[0];
        assert_eq!(
            item["textEdit"]["range"]["start"],
            json!({"line": 2, "character": 4})
        );
        assert_eq!(
            item["textEdit"]["range"]["end"],
            json!({"line": 2, "character": 7})
        );

        // Prefix range start after a multi-byte identifier on the same line.
        let src2 = "let distance: u64 = 1\n    ğğ dis";
        let off2 = src2.len();
        let v2 = completion(src2, off2, true);
        assert_eq!(labels(&v2), vec!["distance"]);
        // `    ğğ ` is 4 + 1 + 1 + 1 = 7 UTF-16 code units.
        assert_eq!(
            items(&v2)[0]["textEdit"]["range"]["start"],
            json!({"line": 1, "character": 7})
        );
        assert_eq!(
            items(&v2)[0]["textEdit"]["range"]["end"],
            json!({"line": 1, "character": 10})
        );
    }

    #[test]
    fn completion_marks_constants_and_caps_identifiers() {
        let src =
            "pub const MAX_SIZE: u64 = 10\nfn f() {\n    MAX_\n}\nlet xs: Vec<u64> = Vec.new()\n";
        let off = src.find("    MAX_").unwrap() + "    MAX_".len();
        let v = completion(src, off, true);
        let item = items(&v).iter().find(|i| i["label"] == "MAX_SIZE").unwrap();
        assert_eq!(item["kind"], 21);
        // Empty prefix returns a bounded list that still includes the identifier.
        let off2 = src.find("    MAX_").unwrap() + 4;
        let v2 = completion(src, off2, true);
        assert!(items(&v2).len() <= 200);
        assert!(labels(&v2).contains(&"MAX_SIZE".to_string()));
        // `Vec` is already documented as a type several times; it stays a type (22),
        // `Vec.new` is member access after a dot is complete (no item), and `new` is rare.
        let off3 = src.find("Vec<u64>").unwrap() + 3;
        let v3 = completion(src, off3, true);
        assert!(
            labels(&v3).iter().all(|l| l != "Vec"),
            "exact prefix match is suppressed: {:?}",
            labels(&v3)
        );
        let _ = v3;
    }

    // ---------------- document highlight ----------------

    #[test]
    fn highlights_all_identifier_occurrences() {
        let off = DOC.find("dx * dx").unwrap() + 1;
        let hs = document_highlights(DOC, off, true);
        // `dx` appears 3 times as code, never inside the comment/string (which mention `distance`).
        assert_eq!(hs.len(), 3, "{hs:?}");
        for h in &hs {
            assert_eq!(h["kind"], 1);
            assert_eq!(h["range"]["start"]["line"], h["range"]["end"]["line"]);
        }
        let dist = DOC.find("distance(p: Point").unwrap() + 2;
        let hs = document_highlights(DOC, dist, true);
        // Definition + call in use_pair; comment and string are ignored.
        assert_eq!(hs.len(), 2, "{hs:?}");
        assert_eq!(hs[0]["range"]["start"]["line"], 13);
        assert_eq!(hs[1]["range"]["start"]["line"], 20);
    }

    #[test]
    fn highlight_handles_cursor_edges_keywords_and_utf16() {
        let src = "let total = 1\ntotal += 1\n";
        // Cursor at the very end of the first `total` (exclusive end boundary).
        assert_eq!(document_highlights(src, 9, true).len(), 2);
        // Cursor at the start.
        assert_eq!(document_highlights(src, 4, true).len(), 2);
        // Keywords and whitespace highlight nothing.
        assert!(document_highlights(src, 1, true).is_empty());
        assert!(document_highlights(src, 3, true).is_empty());
        assert!(document_highlights(src, src.len(), true).is_empty());
        // Disabled switch.
        assert!(document_highlights(src, 4, false).is_empty());
        // UTF-16 column of the second occurrence after a multi-byte char.
        let s2 = "let x = \"ğ\"; x\n";
        let hs = document_highlights(s2, s2.rfind('x').unwrap() + 1, true);
        assert_eq!(hs.len(), 2);
        assert_eq!(hs[1]["range"]["start"], json!({"line": 0, "character": 13}));
    }

    #[test]
    fn highlight_ignores_raw_identifiers_and_short_tokens() {
        let src = "let r#type = 1\nlet t = r#type\n";
        let off = src.find("r#type").unwrap() + 3;
        let hs = document_highlights(src, off, true);
        assert_eq!(hs.len(), 2);
        let hs2 = document_highlights(src, src.find("let t").unwrap() + 4, true);
        assert_eq!(hs2.len(), 1);
    }

    // ---------------- code actions ----------------

    fn only(kinds: &[&str]) -> Vec<String> {
        kinds.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn code_actions_offer_quickfix_and_fixall() {
        let findings = vec![
            lint_diag("needless_get_cloned", true, 4, 10, 18),
            lint_diag("unused_local", false, 8, 4, 20),
        ];
        let edits = vec![TextEdit {
            range: Range::new(4, 10, 18),
            new_text: "xs.get_view(0)".into(),
        }];
        let uri = "file:///tmp/a.blood";
        let cursor = Range {
            start: crate::types::Position {
                line: 4,
                character: 13,
            },
            end: crate::types::Position {
                line: 4,
                character: 13,
            },
        };
        let actions = code_actions(uri, &findings, cursor, &[], None, Some(&edits));
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0]["kind"], "quickfix");
        assert_eq!(
            actions[0]["title"],
            "Fix needless_get_cloned: apply needless_get_cloned fix"
        );
        assert_eq!(actions[0]["isPreferred"], true);
        assert_eq!(actions[0]["diagnostics"][0]["code"], "needless_get_cloned");
        assert_eq!(
            actions[0]["edit"]["changes"][uri][0]["newText"],
            "xs.get_view(0)"
        );
        assert_eq!(actions[1]["kind"], "source.fixAll");
        assert_eq!(actions[1]["title"], "Fix 1 auto-fixable Blood lint finding");
        assert!(actions[1].get("diagnostics").is_none());
    }

    #[test]
    fn code_actions_respect_range_context_and_only_filters() {
        let findings = vec![
            lint_diag("needless_get_cloned", true, 4, 10, 18),
            lint_diag("dead_provide_arena", true, 12, 4, 30),
        ];
        let edits = vec![TextEdit {
            range: Range::new(4, 10, 18),
            new_text: "x".into(),
        }];
        let uri = "file:///a.blood";
        let cursor_line_4 = Range::new(4, 12, 12);
        // Only the finding at line 4 is relevant for the cursor.
        let actions = code_actions(uri, &findings, cursor_line_4, &[], None, Some(&edits));
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0]["diagnostics"][0]["code"], "needless_get_cloned");
        assert_eq!(
            actions[1]["title"],
            "Fix 2 auto-fixable Blood lint findings"
        );
        // Context diagnostics bring in a finding the range does not touch.
        let actions = code_actions(
            uri,
            &findings,
            Range::new(30, 0, 0),
            &["dead_provide_arena".into()],
            None,
            Some(&edits),
        );
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0]["diagnostics"][0]["code"], "dead_provide_arena");
        // `only` filters.
        let actions = code_actions(
            uri,
            &findings,
            cursor_line_4,
            &[],
            Some(&only(&["quickfix"])),
            Some(&edits),
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["kind"], "quickfix");
        let actions = code_actions(
            uri,
            &findings,
            cursor_line_4,
            &[],
            Some(&only(&["source.fixAll"])),
            Some(&edits),
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["kind"], "source.fixAll");
        let actions = code_actions(
            uri,
            &findings,
            cursor_line_4,
            &[],
            Some(&only(&["source"])),
            Some(&edits),
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["kind"], "source.fixAll");
        let actions = code_actions(
            uri,
            &findings,
            cursor_line_4,
            &[],
            Some(&only(&["refactor"])),
            Some(&edits),
        );
        assert!(actions.is_empty());
        // Nothing fixable / no edits -> nothing offered.
        let non_fixable = vec![lint_diag("unused_local", false, 1, 0, 5)];
        assert!(code_actions(uri, &non_fixable, cursor_line_4, &[], None, Some(&edits)).is_empty());
        assert!(code_actions(uri, &findings, cursor_line_4, &[], None, None).is_empty());
        assert!(code_actions(uri, &findings, cursor_line_4, &[], None, Some(&[])).is_empty());
    }

    #[test]
    fn code_actions_use_message_when_no_suggestion() {
        let mut f = lint_diag("dead_provide_arena", true, 2, 0, 5);
        f.suggestion = None;
        let edits = vec![TextEdit {
            range: Range::new(2, 0, 5),
            new_text: "body".into(),
        }];
        let actions = code_actions(
            "file:///a.blood",
            &[f],
            Range::new(2, 1, 1),
            &[],
            None,
            Some(&edits),
        );
        assert_eq!(
            actions[0]["title"],
            "Fix dead_provide_arena: message for dead_provide_arena"
        );
    }

    #[test]
    fn kind_filtering_and_range_overlap() {
        assert!(kind_allowed(None, "quickfix"));
        assert!(kind_allowed(Some(&[]), "quickfix"));
        assert!(kind_allowed(
            Some(&only(&["source.fixAll"])),
            "source.fixAll"
        ));
        assert!(!kind_allowed(Some(&only(&["source.fixAll"])), "quickfix"));
        assert!(!kind_allowed(Some(&only(&["quickfix"])), "source.fixAll"));
        assert!(!kind_allowed(
            Some(&only(&["source.fixAll.blood"])),
            "source.fixAll"
        ));

        let a = Range::new(2, 4, 10);
        assert!(ranges_overlap(a, Range::new(2, 6, 6)));
        assert!(ranges_overlap(a, Range::new(2, 4, 4)));
        assert!(ranges_overlap(a, Range::new(2, 10, 10)));
        assert!(ranges_overlap(a, Range::new(2, 0, 5)));
        assert!(!ranges_overlap(a, Range::new(2, 11, 11)));
        assert!(!ranges_overlap(a, Range::new(3, 0, 0)));
        let multi = Range {
            start: crate::types::Position {
                line: 2,
                character: 0,
            },
            end: crate::types::Position {
                line: 4,
                character: 0,
            },
        };
        assert!(ranges_overlap(multi, Range::new(3, 5, 5)));
        assert!(!ranges_overlap(multi, Range::new(5, 0, 0)));

        let text = "0123456789\nabcdef\n";
        let idx = LI::new(text);
        assert_eq!(idx.line_count(), 3);
        assert!(ranges_overlap_in_text(
            Range::new(0, 2, 5),
            Range::new(0, 4, 4),
            text
        ));
        assert!(!ranges_overlap_in_text(
            Range::new(0, 2, 5),
            Range::new(0, 6, 6),
            text
        ));
        assert!(!ranges_overlap_in_text(
            Range::new(0, 2, 5),
            Range::new(1, 0, 2),
            text
        ));
        // A multi-line range reaching into line 1 contains a cursor there.
        let spanning = Range {
            start: crate::types::Position {
                line: 0,
                character: 8,
            },
            end: crate::types::Position {
                line: 1,
                character: 1,
            },
        };
        assert!(ranges_overlap_in_text(spanning, Range::new(1, 0, 0), text));
        // A cursor right after that range ends is outside it.
        assert!(!ranges_overlap_in_text(spanning, Range::new(1, 1, 1), text));
        // A range ending at the start of line 1 does not contain line 1 text.
        let to_line_start = Range {
            start: crate::types::Position {
                line: 0,
                character: 2,
            },
            end: crate::types::Position {
                line: 1,
                character: 0,
            },
        };
        assert!(!ranges_overlap_in_text(
            to_line_start,
            Range::new(1, 1, 1),
            text
        ));
        // Empty ranges only match the exact position.
        assert!(ranges_overlap_in_text(
            Range::new(0, 3, 3),
            Range::new(0, 3, 3),
            text
        ));
        assert!(!ranges_overlap_in_text(
            Range::new(0, 3, 3),
            Range::new(0, 4, 4),
            text
        ));
    }
}
