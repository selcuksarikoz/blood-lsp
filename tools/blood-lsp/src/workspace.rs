//! Scope-aware `textDocument/references`, `textDocument/prepareRename`, and
//! `textDocument/rename` across open buffers and Blood package source files.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::features::{in_comment_or_string, is_keyword_word};
use crate::lexer::{lex, Token, TokenKind};
use crate::symbols::{document_namespace, qualified_segment_at_offset};
use crate::text::{path_to_uri, LineIndex};
use crate::types::{Position, Range, TextEdit};

const MAX_WORKSPACE_FILES: usize = 2_000;

/// Snapshot of an open editor document for workspace-wide queries.
pub struct OpenDocSnapshot {
    pub uri: String,
    pub path: Option<PathBuf>,
    pub version: Option<i64>,
    pub text: String,
}

#[derive(Clone, Debug)]
struct TargetSymbol {
    name: String,
    start: usize,
    end: usize,
    /// If `Some((lo, hi))`, the target is a local parameter/binding scoped to `[lo, hi]`
    /// in the current document; otherwise it is a package-level symbol.
    local_scope: Option<(usize, usize)>,
    is_external_std: bool,
}

pub fn is_valid_identifier(name: &str) -> bool {
    if name.is_empty() || is_keyword_word(name) {
        return false;
    }
    let trimmed = name.strip_prefix("r#").unwrap_or(name);
    if trimmed.is_empty() {
        return false;
    }
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first == '_' || first.is_ascii_alphabetic()) {
        return false;
    }
    chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Validates and returns the LSP `prepareRename` range + placeholder for `offset`.
pub fn prepare_rename(text: &str, offset: usize) -> Value {
    let Some(target) = resolve_target(text, offset) else {
        return Value::Null;
    };
    if target.is_external_std {
        return Value::Null;
    }
    let idx = LineIndex::new(text);
    let (sl, sc) = idx.position(text, target.start);
    let (el, ec) = idx.position(text, target.end);
    json!({
        "range": {
            "start": {"line": sl, "character": sc},
            "end": {"line": el, "character": ec},
        },
        "placeholder": target.name,
    })
}

/// Finds all references (locations) to the symbol under `offset`.
pub fn references(
    current_uri: &str,
    text: &str,
    offset: usize,
    include_declaration: bool,
    project_root: Option<&Path>,
    open_docs: &[OpenDocSnapshot],
) -> Vec<Value> {
    let Some(target) = resolve_target(text, offset) else {
        return Vec::new();
    };
    let mut out = Vec::new();

    if let Some((scope_lo, scope_hi)) = target.local_scope {
        let idx = LineIndex::new(text);
        let tokens = lex(text);
        for span in find_local_occurrences(
            &tokens,
            &target.name,
            scope_lo,
            scope_hi,
            include_declaration,
        ) {
            out.push(make_location(current_uri, text, &idx, span.0, span.1));
        }
        return out;
    }

    let current_ns = document_namespace(&lex(text));
    let docs = collect_package_documents(current_uri, text, project_root, open_docs);
    for (uri, doc_text, _) in docs {
        let idx = LineIndex::new(&doc_text);
        let tokens = lex(&doc_text);
        for (lo, hi) in find_package_occurrences(
            &tokens,
            &target.name,
            current_ns.as_deref(),
            include_declaration,
        ) {
            out.push(make_location(&uri, &doc_text, &idx, lo, hi));
        }
    }
    out
}

/// Computes a safe workspace-wide (or function-local) rename `WorkspaceEdit`.
pub fn rename(
    current_uri: &str,
    text: &str,
    offset: usize,
    new_name: &str,
    project_root: Option<&Path>,
    open_docs: &[OpenDocSnapshot],
    versioned_edits: bool,
) -> Result<Value, String> {
    let new_name = new_name.trim();
    if !is_valid_identifier(new_name) {
        return Err(format!("`{new_name}` is not a valid Blood identifier"));
    }
    let Some(target) = resolve_target(text, offset) else {
        return Err("cannot rename this element".into());
    };
    if target.is_external_std {
        return Err("cannot rename standard library symbols".into());
    }
    if target.name == new_name {
        return Ok(json!({"changes": {}}));
    }

    if let Some((scope_lo, scope_hi)) = target.local_scope {
        let tokens = lex(text);
        if local_scope_declares(&tokens, new_name, scope_lo, scope_hi) {
            return Err(format!(
                "`{new_name}` is already declared in this function scope"
            ));
        }
        let idx = LineIndex::new(text);
        let edits: Vec<TextEdit> =
            find_local_occurrences(&tokens, &target.name, scope_lo, scope_hi, true)
                .into_iter()
                .map(|(lo, hi)| make_text_edit(text, &idx, lo, hi, new_name))
                .collect();
        let version = open_docs
            .iter()
            .find(|d| d.uri == current_uri)
            .and_then(|d| d.version);
        let mut by_uri = BTreeMap::new();
        if !edits.is_empty() {
            by_uri.insert(current_uri.to_string(), (version, edits));
        }
        return Ok(build_workspace_edit(by_uri, versioned_edits));
    }

    let current_ns = document_namespace(&lex(text));
    let docs = collect_package_documents(current_uri, text, project_root, open_docs);

    // Check for top-level declaration collision in the package.
    for (_, doc_text, _) in &docs {
        let tokens = lex(doc_text);
        if has_top_level_declaration(&tokens, new_name) {
            return Err(format!(
                "cannot rename to `{new_name}`: a top-level item named `{new_name}` already exists"
            ));
        }
    }

    let mut by_uri: BTreeMap<String, (Option<i64>, Vec<TextEdit>)> = BTreeMap::new();
    for (uri, doc_text, version) in docs {
        let idx = LineIndex::new(&doc_text);
        let tokens = lex(&doc_text);
        let edits: Vec<TextEdit> =
            find_package_occurrences(&tokens, &target.name, current_ns.as_deref(), true)
                .into_iter()
                .map(|(lo, hi)| make_text_edit(&doc_text, &idx, lo, hi, new_name))
                .collect();
        if !edits.is_empty() {
            by_uri.insert(uri, (version, edits));
        }
    }
    Ok(build_workspace_edit(by_uri, versioned_edits))
}

fn build_workspace_edit(
    by_uri: BTreeMap<String, (Option<i64>, Vec<TextEdit>)>,
    versioned_edits: bool,
) -> Value {
    if versioned_edits {
        let doc_changes: Vec<Value> = by_uri
            .into_iter()
            .map(|(uri, (version, edits))| {
                let edits_json: Vec<Value> = edits.iter().map(TextEdit::to_value).collect();
                json!({
                    "textDocument": {"uri": uri, "version": version},
                    "edits": edits_json,
                })
            })
            .collect();
        json!({"documentChanges": doc_changes})
    } else {
        let mut changes = serde_json::Map::new();
        for (uri, (_, edits)) in by_uri {
            let edits_json: Vec<Value> = edits.iter().map(TextEdit::to_value).collect();
            changes.insert(uri, Value::Array(edits_json));
        }
        json!({"changes": changes})
    }
}

fn make_location(uri: &str, text: &str, idx: &LineIndex, lo: usize, hi: usize) -> Value {
    let (sl, sc) = idx.position(text, lo);
    let (el, ec) = idx.position(text, hi);
    json!({
        "uri": uri,
        "range": {
            "start": {"line": sl, "character": sc},
            "end": {"line": el, "character": ec},
        }
    })
}

fn make_text_edit(text: &str, idx: &LineIndex, lo: usize, hi: usize, new_text: &str) -> TextEdit {
    let (sl, sc) = idx.position(text, lo);
    let (el, ec) = idx.position(text, hi);
    TextEdit {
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
        new_text: new_text.to_string(),
    }
}

fn resolve_target(text: &str, offset: usize) -> Option<TargetSymbol> {
    let offset = offset.min(text.len());
    let tokens = lex(text);
    if in_comment_or_string(&tokens, offset) {
        return None;
    }
    let seg = qualified_segment_at_offset(&tokens, offset)?;
    let name = text[seg.start..seg.end].to_string();
    if is_keyword_word(&name) {
        return None;
    }
    let is_external_std = seg.target_path == "std" || seg.target_path.starts_with("std.");
    let local_scope = if seg.total_segments == 1 && !is_external_std {
        find_enclosing_callable_scope(&tokens, seg.start)
            .filter(|&(lo, hi)| local_scope_declares(&tokens, &name, lo, hi))
    } else {
        None
    };

    Some(TargetSymbol {
        name,
        start: seg.start,
        end: seg.end,
        local_scope,
        is_external_std,
    })
}

/// Finds the byte span `[header_start, body_end]` of the enclosing `fn` or `test`/`prop`.
fn find_enclosing_callable_scope(tokens: &[Token], offset: usize) -> Option<(usize, usize)> {
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Newline))
        .collect();
    let mut best: Option<(usize, usize)> = None;
    let mut i = 0usize;
    while i < ts.len() {
        let kw = ts[i].text.as_str();
        if ts[i].kind == TokenKind::Ident && matches!(kw, "fn" | "test" | "prop") {
            let start_byte = ts[i].start;
            let mut k = i + 1;
            while k < ts.len() {
                match ts[k].text.as_str() {
                    "needs" | "fails" | "from" | "ensures" | "requires" | "provide" => {
                        if ts.get(k + 1).is_some_and(|t| t.is_punct("{")) {
                            if let Some(end) = closing_tok(&ts, k + 1, "{", "}") {
                                k = end + 1;
                                continue;
                            }
                        }
                        k += 1;
                    }
                    "{" => break,
                    "fn" | "struct" | "enum" | "service" | "trait" | "impl" | "test" | "prop" => {
                        break
                    }
                    _ => k += 1,
                }
            }
            if ts.get(k).is_some_and(|t| t.is_punct("{")) {
                let end_byte = closing_tok(&ts, k, "{", "}")
                    .map(|end| ts[end].end)
                    .unwrap_or_else(|| ts.last().map(|t| t.end).unwrap_or(start_byte));
                if start_byte <= offset
                    && offset <= end_byte
                    && best.is_none_or(|(b_lo, b_hi)| end_byte - start_byte <= b_hi - b_lo)
                {
                    best = Some((start_byte, end_byte));
                }
            }
        }
        i += 1;
    }
    best
}

fn local_scope_declares(tokens: &[Token], name: &str, scope_lo: usize, scope_hi: usize) -> bool {
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| {
            !matches!(t.kind, TokenKind::Comment | TokenKind::Newline)
                && t.start >= scope_lo
                && t.end <= scope_hi
        })
        .collect();
    if ts.is_empty() {
        return false;
    }
    // Check parameter list of `fn foo(a: T, mut b: U)`
    if ts[0].text == "fn" {
        if let Some(open) = ts.iter().position(|t| t.is_punct("(")) {
            if let Some(close) = closing_tok(&ts, open, "(", ")") {
                for j in open + 1..close {
                    if ts[j].kind == TokenKind::Ident
                        && ts[j].text == name
                        && ts.get(j + 1).is_some_and(|t| t.is_punct(":"))
                    {
                        return true;
                    }
                }
            }
        }
    }
    // Check `let name`, `for name in`, `loop (name:` bindings inside the body.
    for (j, tok) in ts.iter().enumerate() {
        if tok.kind != TokenKind::Ident || tok.text != name {
            continue;
        }
        if let Some(prev) = j.checked_sub(1).and_then(|p| ts.get(p)) {
            if matches!(prev.text.as_str(), "let" | "for") {
                return true;
            }
        }
    }
    false
}

fn find_local_occurrences(
    tokens: &[Token],
    name: &str,
    scope_lo: usize,
    scope_hi: usize,
    include_declaration: bool,
) -> Vec<(usize, usize)> {
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Newline))
        .collect();
    let mut out = Vec::new();
    for (i, tok) in ts.iter().enumerate() {
        if tok.start < scope_lo || tok.end > scope_hi {
            continue;
        }
        if tok.kind != TokenKind::Ident || tok.text != name {
            continue;
        }
        // Skip `.field` member access.
        if i > 0 && ts[i - 1].is_punct(".") {
            continue;
        }
        // Skip `fn <name>` function name itself when a local happens to share a name.
        if i > 0 && ts[i - 1].text == "fn" {
            continue;
        }
        // Skip struct literal field initializer `Point { x: 1 }` unless it's a param `x: T` or `let x: T`.
        let is_param_or_let = i > 0
            && matches!(
                ts[i - 1].text.as_str(),
                "let" | "for" | "(" | "," | "mut" | "move"
            );
        let is_decl = (i > 0 && matches!(ts[i - 1].text.as_str(), "let" | "for"))
            || (is_param_or_let && ts.get(i + 1).is_some_and(|t| t.is_punct(":")));
        if !include_declaration && is_decl {
            continue;
        }
        if !is_param_or_let && ts.get(i + 1).is_some_and(|t| t.is_punct(":")) {
            continue;
        }
        out.push((tok.start, tok.end));
    }
    out
}

fn find_package_occurrences(
    tokens: &[Token],
    name: &str,
    target_ns: Option<&str>,
    include_declaration: bool,
) -> Vec<(usize, usize)> {
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Newline))
        .collect();
    let mut out = Vec::new();
    for (i, tok) in ts.iter().enumerate() {
        if tok.kind != TokenKind::Ident || tok.text != name {
            continue;
        }
        let is_decl = i > 0
            && matches!(
                ts[i - 1].text.as_str(),
                "fn" | "struct" | "enum" | "service" | "trait" | "layer" | "const" | "type"
            );
        if !include_declaration && is_decl {
            continue;
        }
        // If preceded by `.`, only match when qualified with `target_ns` (e.g. `blood_demo.Status`),
        // not unrelated field/method access like `std.sys.Status` or `obj.name`.
        if i > 0 && ts[i - 1].is_punct(".") {
            let prefix_matches_ns = target_ns.is_some_and(|ns| {
                let ns_parts: Vec<&str> = ns.split('.').collect();
                if i < ns_parts.len() * 2 {
                    return false;
                }
                let mut cur = i - 1;
                for expected in ns_parts.iter().rev() {
                    if !ts[cur].is_punct(".") {
                        return false;
                    }
                    if cur == 0 || ts[cur - 1].text != *expected {
                        return false;
                    }
                    cur = cur.saturating_sub(2);
                }
                true
            });
            if !prefix_matches_ns {
                continue;
            }
        }
        out.push((tok.start, tok.end));
    }
    out
}

fn has_top_level_declaration(tokens: &[Token], name: &str) -> bool {
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Newline))
        .collect();
    let mut depth = 0usize;
    for (i, tok) in ts.iter().enumerate() {
        match tok.text.as_str() {
            "{" => depth += 1,
            "}" => depth = depth.saturating_sub(1),
            _ if depth == 0
                && tok.kind == TokenKind::Ident
                && tok.text == name
                && i > 0
                && matches!(
                    ts[i - 1].text.as_str(),
                    "fn" | "struct" | "enum" | "service" | "trait" | "layer" | "const" | "type"
                ) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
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

/// Collects `(uri, text, optional_version)` for all `.blood` files in `project_root`,
/// preferring in-memory buffers from `open_docs`.
fn collect_package_documents(
    current_uri: &str,
    current_text: &str,
    project_root: Option<&Path>,
    open_docs: &[OpenDocSnapshot],
) -> Vec<(String, String, Option<i64>)> {
    let mut by_uri: HashMap<String, (String, Option<i64>)> = HashMap::new();
    let mut open_by_canon: HashMap<PathBuf, String> = HashMap::new();

    for doc in open_docs {
        by_uri.insert(doc.uri.clone(), (doc.text.clone(), doc.version));
        if let Some(p) = doc.path.as_deref() {
            let canon = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            open_by_canon.insert(canon, doc.uri.clone());
        }
    }
    by_uri
        .entry(current_uri.to_string())
        .or_insert_with(|| (current_text.to_string(), None));

    if let Some(root) = project_root {
        let mut files = Vec::new();
        walk_blood_files(root, &mut files);
        for path in files {
            let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
            if open_by_canon.contains_key(&canon) {
                continue;
            }
            let uri = path_to_uri(&path);
            if by_uri.contains_key(&uri) {
                continue;
            }
            if let Ok(disk_text) = fs::read_to_string(&path) {
                by_uri.insert(uri, (disk_text, None));
            }
        }
    }

    let mut out: Vec<(String, String, Option<i64>)> = by_uri
        .into_iter()
        .map(|(uri, (text, ver))| (uri, text, ver))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn walk_blood_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if out.len() >= MAX_WORKSPACE_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_WORKSPACE_FILES {
            return;
        }
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some(".git" | "target" | ".blood" | "node_modules" | "dist")
        ) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() {
            walk_blood_files(&path, out);
        } else if ft.is_file() && path.extension().and_then(|s| s.to_str()) == Some("blood") {
            let fname = name.to_str().unwrap_or("");
            if !matches!(fname, "package.blood" | "workspace.blood") {
                out.push(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renames_local_parameter_only_within_enclosing_function() {
        let uri = "file:///demo/src/models.blood";
        let src = "pub fn a(status: Status) -> str {\n    match status { .Done => \"ok\" }\n}\npub fn b(status: Status) -> str {\n    match status { .Done => \"no\" }\n}\n";
        let off = src.find("status: Status").unwrap() + 1;
        let prep = prepare_rename(src, off);
        assert_eq!(prep["placeholder"], "status");

        let edit = rename(uri, src, off, "state", None, &[], false).unwrap();
        let changes = edit["changes"][uri].as_array().unwrap();
        assert_eq!(
            changes.len(),
            2,
            "only function `a` occurrences: {changes:?}"
        );
        assert_eq!(changes[0]["range"]["start"]["line"], 0);
        assert_eq!(changes[1]["range"]["start"]["line"], 1);
    }

    #[test]
    fn finds_and_renames_package_symbol_across_files_and_rejects_collisions() {
        let a_uri = "file:///demo/src/models.blood";
        let b_uri = "file:///demo/src/main.blood";
        let a_src =
            "namespace blood_demo\n\npub enum Status {\n    Done\n}\npub fn show(s: Status) {}\n";
        let b_src = "namespace blood_demo\n\npub fn use_it(x: Status) {\n    show(x)\n}\n";
        let open = vec![
            OpenDocSnapshot {
                uri: a_uri.into(),
                path: None,
                version: Some(1),
                text: a_src.into(),
            },
            OpenDocSnapshot {
                uri: b_uri.into(),
                path: None,
                version: Some(1),
                text: b_src.into(),
            },
        ];

        let off = a_src.find("Status {").unwrap() + 1;
        let refs_all = references(a_uri, a_src, off, true, None, &open);
        assert_eq!(refs_all.len(), 3, "{refs_all:?}");
        let refs_no_decl = references(a_uri, a_src, off, false, None, &open);
        assert_eq!(refs_no_decl.len(), 2, "{refs_no_decl:?}");

        let renamed = rename(a_uri, a_src, off, "State", None, &open, false).unwrap();
        assert_eq!(renamed["changes"][a_uri].as_array().unwrap().len(), 2);
        assert_eq!(renamed["changes"][b_uri].as_array().unwrap().len(), 1);

        // Collision with existing top-level `show` is rejected.
        assert!(rename(a_uri, a_src, off, "show", None, &open, false).is_err());
        // Invalid keyword rename is rejected.
        assert!(rename(a_uri, a_src, off, "fn", None, &open, false).is_err());
    }

    #[test]
    fn refuses_to_rename_stdlib_symbols() {
        let src = "pub fn f() { std.sys.Fs.read_text(\"a\") }\n";
        let off = src.find("read_text").unwrap() + 2;
        assert_eq!(prepare_rename(src, off), Value::Null);
        assert!(rename("file:///a.blood", src, off, "foo", None, &[], false).is_err());
    }
}
