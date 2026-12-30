//! Conservative field completion from explicit, same-file type annotations.
//! This is not a type checker: unsupported bindings and types yield no guesses.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::lexer::{Token, TokenKind};

fn closing(tokens: &[&Token], start: usize, open: &str, close: &str) -> Option<usize> {
    let mut depth = 0;
    for (i, token) in tokens.iter().enumerate().skip(start) {
        if token.text == open {
            depth += 1;
        }
        if token.text == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn annotation(tokens: &[&Token], name: usize) -> Option<String> {
    if tokens.get(name + 1)?.text != ":" {
        return None;
    }
    let ty = tokens.get(name + 2)?;
    if ty.kind != TokenKind::Ident {
        return None;
    }
    // Generic, qualified, optional and function types need semantic resolution.
    if !matches!(
        tokens.get(name + 3).map(|t| t.text.as_str()),
        Some("," | ")" | "=" | "\n" | "}")
    ) {
        return None;
    }
    Some(ty.text.clone())
}

pub fn complete(
    tokens: &[Token],
    prefix_start: usize,
    prefix: &str,
    edit_range: &Value,
) -> Vec<Value> {
    // Keep newlines for field and let declaration boundaries; discard comments.
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| t.kind != TokenKind::Comment)
        .collect();
    let Some(dot) = ts
        .iter()
        .position(|t| t.end == prefix_start && t.text == ".")
    else {
        return vec![];
    };
    let Some(receiver_index) = dot.checked_sub(1) else {
        return vec![];
    };
    let receiver = ts[receiver_index];
    if receiver.kind != TokenKind::Ident {
        return vec![];
    }
    if receiver_index > 0 && ts[receiver_index - 1].text == "." {
        return vec![];
    }

    // Find a simple top-level function enclosing this request. Skip complete
    // struct/function bodies so a nested declaration is never mistaken for one.
    let mut cursor = 0;
    let mut function = None;
    while cursor < ts.len() {
        if ts[cursor].text == "fn" && ts.get(cursor + 2).is_some_and(|t| t.text == "(") {
            let args_start = cursor + 2;
            let Some(args_end) = closing(&ts, args_start, "(", ")") else {
                return vec![];
            };
            let mut body = args_end + 1;
            while body < ts.len() {
                match ts[body].text.as_str() {
                    "needs" | "fails" | "from" | "ensures" | "requires" => {
                        body += 1;
                        while ts.get(body).is_some_and(|t| t.kind == TokenKind::Newline) {
                            body += 1;
                        }
                        if ts.get(body).is_some_and(|t| t.text == "{") {
                            let Some(end) = closing(&ts, body, "{", "}") else {
                                return vec![];
                            };
                            body = end + 1;
                        }
                    }
                    "{" => break,
                    "fn" | "struct" | "enum" | "service" | "trait" | "impl" | "test" => break,
                    _ => body += 1,
                }
            }
            if ts.get(body).is_some_and(|t| t.text == "{") {
                let end = closing(&ts, body, "{", "}").unwrap_or(ts.len());
                if body < dot && dot < end {
                    function = Some((args_start, args_end, body));
                    break;
                }
                cursor = end;
            }
        } else if ts[cursor].text == "{" {
            cursor = closing(&ts, cursor, "{", "}").unwrap_or(ts.len());
        }
        cursor += 1;
    }
    let Some((args_start, args_end, body)) = function else {
        return vec![];
    };
    if ts[args_start + 1..args_end].iter().any(|t| {
        t.kind != TokenKind::Ident
            && t.kind != TokenKind::Newline
            && !matches!(t.text.as_str(), ":" | ",")
    }) {
        return vec![];
    }
    let mut scopes: Vec<HashMap<String, Option<String>>> = vec![HashMap::new()];
    for i in args_start + 1..args_end {
        if ts[i].text == receiver.text && ts.get(i + 1).is_some_and(|t| t.text == ":") {
            scopes[0].insert(receiver.text.clone(), annotation(&ts, i));
        }
    }
    let mut i = body + 1;
    while i < dot {
        match ts[i].text.as_str() {
            // These constructs can introduce pattern/generic/closure bindings.
            // Defer them until we have the compiler's semantic model.
            "for" | "match" | "is" | "=>" | "fn" => return vec![],
            "{" => scopes.push(HashMap::new()),
            "}" => {
                if scopes.len() > 1 {
                    scopes.pop();
                }
            }
            "let" => {
                let Some(name) = ts.get(i + 1) else {
                    return vec![];
                };
                if name.kind != TokenKind::Ident {
                    return vec![];
                }
                if name.text == receiver.text {
                    // A binding is not in scope within its own initializer.
                    if !ts[i + 1..dot].iter().any(|t| t.kind == TokenKind::Newline) {
                        return vec![];
                    }
                    scopes
                        .last_mut()
                        .unwrap()
                        .insert(name.text.clone(), annotation(&ts, i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    let Some(Some(ty)) = scopes.iter().rev().find_map(|s| s.get(&receiver.text)) else {
        return vec![];
    };

    let mut definitions = Vec::new();
    let mut i = 0;
    while i + 2 < ts.len() {
        if ts[i].text == "struct" && ts[i + 1].text == *ty && ts[i + 2].text == "{" {
            let Some(end) = closing(&ts, i + 2, "{", "}") else {
                return vec![];
            };
            definitions.push((i + 3, end));
            i = end;
        } else if ts[i].text == "{" {
            i = closing(&ts, i, "{", "}").unwrap_or(ts.len());
        }
        i += 1;
    }
    if definitions.len() != 1 {
        return vec![];
    }
    let (start, end) = definitions[0];
    let mut items = Vec::new();
    let mut i = start;
    while i + 3 < end {
        if ts[i].text == "pub" && ts[i + 1].kind == TokenKind::Ident && ts[i + 2].text == ":" {
            let name = &ts[i + 1].text;
            if name.starts_with(prefix) {
                if let Some(field_type) = annotation(&ts, i + 1) {
                    items.push(json!({
                        "label": name, "kind": 5,
                        "detail": format!("{ty}.{name}: {field_type}"),
                        "textEdit": {"range": edit_range, "newText": name}
                    }));
                }
            }
        }
        // Do not mistake members in default-value expressions for fields.
        if ts[i].text == "{" {
            i = closing(&ts, i, "{", "}").unwrap_or(end);
        }
        i += 1;
    }
    items
}

/// Completes methods on local variables whose type is known from explicit
/// annotations (`s: str`, `xs: Vec<str>`, `b: std.bytes.Bytes`) or conservative
/// initializer inference (`let text = std.sys.Fs.read_text(...)`).
pub fn complete_builtin_methods(
    text: &str,
    tokens: &[Token],
    prefix_start: usize,
    prefix: &str,
    edit_range: &Value,
    symbols: &crate::symbols::SymbolIndex,
) -> Vec<Value> {
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| t.kind != TokenKind::Comment)
        .collect();
    let Some(dot) = ts
        .iter()
        .position(|t| t.end == prefix_start && t.text == ".")
    else {
        return Vec::new();
    };
    let Some(receiver_index) = dot.checked_sub(1) else {
        return Vec::new();
    };
    let receiver = ts[receiver_index];
    if receiver.kind != TokenKind::Ident {
        return Vec::new();
    }
    if receiver_index > 0 && ts[receiver_index - 1].text == "." {
        return Vec::new();
    }

    let Some(ty) = resolve_local_type(text, tokens, &ts, dot, &receiver.text, symbols) else {
        return Vec::new();
    };
    let methods = methods_for_builtin_type(&ty);
    if methods.is_empty() {
        return Vec::new();
    }
    let prefix_lower = prefix.to_lowercase();
    let mut items = Vec::new();
    for (name, sig, doc) in methods {
        if !name.to_lowercase().starts_with(&prefix_lower) {
            continue;
        }
        items.push(json!({
            "label": name,
            "kind": 2,
            "detail": sig,
            "documentation": {"kind": "markdown", "value": doc},
            "sortText": format!("0_{name}"),
            "textEdit": {"range": edit_range, "newText": name},
        }));
    }
    items
}

/// Completes shorthand enum variants after a leading `.` (e.g. `match status { .|`
/// or `if x is .|`) using same-file `enum` definitions and `Option`/`Result`.
pub fn complete_shorthand_variants(
    tokens: &[Token],
    prefix_start: usize,
    prefix: &str,
    edit_range: &Value,
) -> Vec<Value> {
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| t.kind != TokenKind::Comment)
        .collect();
    let Some(dot) = ts
        .iter()
        .position(|t| t.end == prefix_start && t.text == ".")
    else {
        return Vec::new();
    };
    // Must be a leading dot (not `obj.`), i.e. preceded by `{`, `(`, `,`, `is`, `=`, newline, etc.
    if let Some(prev) = dot.checked_sub(1).and_then(|i| ts.get(i)) {
        if prev.kind == TokenKind::Ident
            && !matches!(prev.text.as_str(), "is" | "return" | "fail" | "else")
        {
            return Vec::new();
        }
        if matches!(prev.text.as_str(), ")" | "]" | "}") {
            return Vec::new();
        }
    }

    let prefix_lower = prefix.to_lowercase();
    let mut variants: Vec<(String, String)> = Vec::new();

    // Collect variants from all same-file `enum` declarations.
    let mut i = 0usize;
    while i + 2 < ts.len() {
        if ts[i].text == "enum" && ts[i + 1].kind == TokenKind::Ident {
            let enum_name = ts[i + 1].text.clone();
            let mut open = i + 2;
            while open < ts.len() && ts[open].text != "{" && ts[open].kind != TokenKind::Newline {
                open += 1;
            }
            if ts.get(open).is_some_and(|t| t.text == "{") {
                if let Some(end) = closing(&ts, open, "{", "}") {
                    let mut j = open + 1;
                    while j < end {
                        if ts[j].kind == TokenKind::Ident
                            && ts[j]
                                .text
                                .chars()
                                .next()
                                .is_some_and(|c| c.is_ascii_uppercase())
                        {
                            let vname = ts[j].text.clone();
                            variants.push((vname, format!("{enum_name} variant")));
                            if ts.get(j + 1).is_some_and(|t| t.text == "{") {
                                j = closing(&ts, j + 1, "{", "}").unwrap_or(end);
                            } else if ts.get(j + 1).is_some_and(|t| t.text == "(") {
                                j = closing(&ts, j + 1, "(", ")").unwrap_or(end);
                            }
                        }
                        j += 1;
                    }
                    i = end;
                }
            }
        }
        i += 1;
    }

    // Add prelude Option/Result variants.
    for (v, d) in [
        ("Some", "Option.Some(value)"),
        ("None", "Option.None"),
        ("Ok", "Result.Ok(value)"),
        ("Err", "Result.Err(error)"),
    ] {
        variants.push((v.to_string(), d.to_string()));
    }

    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::new();
    for (name, detail) in variants {
        if !name.to_lowercase().starts_with(&prefix_lower) || !seen.insert(name.clone()) {
            continue;
        }
        items.push(json!({
            "label": name,
            "kind": 20,
            "detail": detail,
            "sortText": format!("0_{name}"),
            "textEdit": {"range": edit_range, "newText": name},
        }));
    }
    items
}

/// Completes struct literal fields inside `StructName { | }` for same-file structs,
/// skipping fields already initialized in the literal.
pub fn complete_struct_literal_fields(
    tokens: &[Token],
    offset: usize,
    prefix: &str,
    edit_range: &Value,
) -> Vec<Value> {
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Newline))
        .collect();
    let before_count = ts.partition_point(|t| t.start < offset);
    let mut depth = 0usize;
    let mut open_idx = None;
    for i in (0..before_count).rev() {
        match ts[i].text.as_str() {
            "}" => depth += 1,
            "{" => {
                if depth == 0 {
                    open_idx = Some(i);
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    let Some(open) = open_idx else {
        return Vec::new();
    };
    let Some(ty_idx) = open.checked_sub(1) else {
        return Vec::new();
    };
    let ty_tok = ts[ty_idx];
    if ty_tok.kind != TokenKind::Ident
        || !ty_tok
            .text
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase())
    {
        return Vec::new();
    }
    // Exclude `struct Point { ... }` declarations themselves.
    if ty_idx > 0
        && matches!(
            ts[ty_idx - 1].text.as_str(),
            "struct" | "enum" | "service" | "trait"
        )
    {
        return Vec::new();
    }

    // Collect fields already initialized inside this literal.
    let close = closing(&ts, open, "{", "}").unwrap_or(ts.len());
    let mut present = std::collections::HashSet::new();
    for j in open + 1..close.saturating_sub(1) {
        if ts[j].kind == TokenKind::Ident && ts.get(j + 1).is_some_and(|t| t.text == ":") {
            present.insert(ts[j].text.as_str());
        }
    }

    // Find same-file `struct <ty> { ... }` fields.
    let ty = &ty_tok.text;
    let prefix_lower = prefix.to_lowercase();
    let mut items = Vec::new();
    let mut i = 0usize;
    while i + 2 < ts.len() {
        if ts[i].text == "struct" && ts[i + 1].text == *ty {
            let mut s_open = i + 2;
            while s_open < ts.len() && ts[s_open].text != "{" {
                s_open += 1;
            }
            if ts.get(s_open).is_some_and(|t| t.text == "{") {
                if let Some(s_end) = closing(&ts, s_open, "{", "}") {
                    let mut j = s_open + 1;
                    while j + 2 < s_end {
                        if ts[j].kind == TokenKind::Ident
                            && !matches!(ts[j].text.as_str(), "pub" | "priv")
                            && ts[j + 1].text == ":"
                        {
                            let fname = &ts[j].text;
                            let ftype = &ts[j + 2].text;
                            if !present.contains(fname.as_str())
                                && fname.to_lowercase().starts_with(&prefix_lower)
                            {
                                items.push(json!({
                                    "label": fname,
                                    "kind": 5,
                                    "detail": format!("{ty}.{fname}: {ftype}"),
                                    "sortText": format!("0_{fname}"),
                                    "textEdit": {"range": edit_range, "newText": format!("{fname}: ")},
                                }));
                            }
                        }
                        j += 1;
                    }
                    break;
                }
            }
        }
        i += 1;
    }
    items
}

fn resolve_local_type(
    text: &str,
    all_tokens: &[Token],
    ts: &[&Token],
    dot: usize,
    name: &str,
    symbols: &crate::symbols::SymbolIndex,
) -> Option<String> {
    let doc_ns = crate::symbols::document_namespace(all_tokens);
    let local_fns = crate::hints::collect_local_fn_signatures(text, all_tokens);

    // Find enclosing `fn` or `test`/`prop`.
    let mut fn_span: Option<(Option<(usize, usize)>, usize)> = None;
    let mut i = 0usize;
    while i < ts.len() {
        let kw = ts[i].text.as_str();
        if matches!(kw, "fn" | "test" | "prop") {
            let mut args = None;
            let mut k = i + 1;
            if kw == "fn" {
                while k < ts.len() && ts[k].text != "(" && ts[k].text != "{" {
                    k += 1;
                }
                if ts.get(k).is_some_and(|t| t.text == "(") {
                    if let Some(a_end) = closing(ts, k, "(", ")") {
                        args = Some((k, a_end));
                        k = a_end + 1;
                    }
                }
            }
            while k < ts.len() {
                match ts[k].text.as_str() {
                    "needs" | "fails" | "from" | "ensures" | "requires" | "provide" => {
                        k += 1;
                        while ts.get(k).is_some_and(|t| t.kind == TokenKind::Newline) {
                            k += 1;
                        }
                        if ts.get(k).is_some_and(|t| t.text == "{") {
                            if let Some(end) = closing(ts, k, "{", "}") {
                                k = end + 1;
                                continue;
                            }
                        }
                    }
                    "{" => break,
                    "fn" | "struct" | "enum" | "service" | "trait" | "impl" | "test" | "prop" => {
                        break
                    }
                    _ => k += 1,
                }
            }
            if ts.get(k).is_some_and(|t| t.text == "{") {
                let end = closing(ts, k, "{", "}").unwrap_or(ts.len());
                if k < dot && dot < end {
                    fn_span = Some((args, k));
                }
                i = end;
            }
        }
        i += 1;
    }

    let (args, body) = fn_span?;
    let mut found: Option<String> = None;
    if let Some((a_start, a_end)) = args {
        for j in a_start + 1..a_end {
            if ts[j].text == name && ts.get(j + 1).is_some_and(|t| t.text == ":") {
                found = read_type_head(ts, j + 2);
            }
        }
    }
    let mut j = body + 1;
    while j < dot {
        if ts[j].text == "let" && ts.get(j + 1).is_some_and(|t| t.text == name) {
            if ts.get(j + 2).is_some_and(|t| t.text == ":") {
                found = read_type_head(ts, j + 3);
            } else if ts.get(j + 2).is_some_and(|t| t.text == "=") {
                found = crate::hints::infer_expr_type(
                    ts,
                    j + 3,
                    doc_ns.as_deref(),
                    &local_fns,
                    Some(symbols),
                );
            }
        }
        j += 1;
    }
    found
}

fn read_type_head(ts: &[&Token], mut i: usize) -> Option<String> {
    if ts.get(i).is_some_and(|t| t.text == "view") {
        i += 1;
    }
    let first = ts.get(i)?;
    if first.kind != TokenKind::Ident {
        return None;
    }
    let mut parts = vec![first.text.as_str()];
    while ts.get(i + 1).is_some_and(|t| t.text == ".")
        && ts.get(i + 2).is_some_and(|t| t.kind == TokenKind::Ident)
    {
        parts.push(ts[i + 2].text.as_str());
        i += 2;
    }
    Some(parts.join("."))
}

fn methods_for_builtin_type(ty: &str) -> &'static [(&'static str, &'static str, &'static str)] {
    let base = ty.split('<').next().unwrap_or(ty).trim();
    match base {
        "str" => &[
            ("len", "fn len() -> u64", "Byte length of the UTF-8 string."),
            (
                "is_empty",
                "fn is_empty() -> bool",
                "True when length is 0.",
            ),
            (
                "trim",
                "fn trim() -> str",
                "Returns a copy without leading or trailing ASCII whitespace.",
            ),
            (
                "split",
                "fn split(sep: str) -> Vec<str>",
                "Splits the string on every occurrence of `sep`.",
            ),
            (
                "lines",
                "fn lines() -> Vec<str>",
                "Splits the string into lines.",
            ),
            (
                "replace",
                "fn replace(from: str, to: str) -> str",
                "Replaces every occurrence of `from` with `to`.",
            ),
            (
                "starts_with",
                "fn starts_with(prefix: str) -> bool",
                "True when the string begins with `prefix`.",
            ),
            (
                "ends_with",
                "fn ends_with(suffix: str) -> bool",
                "True when the string ends with `suffix`.",
            ),
            (
                "contains",
                "fn contains(needle: str) -> bool",
                "True when `needle` occurs inside the string.",
            ),
            (
                "find",
                "fn find(needle: str) -> u64 fails { NotFound }",
                "Byte index of the first occurrence of `needle`.",
            ),
            (
                "find_from",
                "fn find_from(needle: str, start: u64) -> u64 fails { NotFound }",
                "Byte index of `needle` starting at `start`.",
            ),
            (
                "byte",
                "fn byte(index: u64) -> u8",
                "Returns the UTF-8 byte at `index`.",
            ),
            (
                "chars",
                "fn chars() -> std.text.Chars",
                "Iterates over Unicode scalar values (`u32`).",
            ),
            (
                "push",
                "mut fn push(other: str)",
                "Appends `other` to this string.",
            ),
            (
                "clone",
                "fn clone() -> str",
                "Returns an owned copy of the string.",
            ),
        ],
        "Vec" | "std.Vec" => &[
            ("len", "fn len() -> u64", "Number of elements."),
            (
                "is_empty",
                "fn is_empty() -> bool",
                "True when the vector has 0 elements.",
            ),
            (
                "get_view",
                "fn get_view(index: u64) -> Option<view T>",
                "Borrows the element at `index` without cloning.",
            ),
            (
                "get_cloned",
                "fn get_cloned(index: u64) -> Option<T>",
                "Clones the element at `index`, if present.",
            ),
            (
                "get",
                "fn get(index: u64) -> T fails { NotFound }",
                "Gets element at `index` or fails `NotFound`.",
            ),
            (
                "push",
                "mut fn push(move x: T)",
                "Appends an element to the back.",
            ),
            (
                "pop",
                "mut fn pop() -> T fails { NotFound }",
                "Removes and returns the last element.",
            ),
            (
                "clear",
                "mut fn clear()",
                "Removes all elements, keeping capacity.",
            ),
            (
                "contains",
                "fn contains(value: T) -> bool",
                "True when `value` is in the vector.",
            ),
            ("sort", "mut fn sort()", "Sorts the elements in place."),
            (
                "sort_by",
                "mut fn sort_by(cmp: (T, T) -> Ordering fails E) fails E",
                "Sorts in place using a comparator.",
            ),
            (
                "slice",
                "fn slice(start: u64, end: u64) -> Vec<T>",
                "Copies elements in `start..end`.",
            ),
            (
                "view_of",
                "fn view_of() -> [T]",
                "Borrows the vector as a slice.",
            ),
            (
                "filter",
                "fn filter(pred: (T) -> bool) -> Vec<T>",
                "Keeps elements matching `pred`.",
            ),
        ],
        "Map" | "std.Map" | "OrderedMap" | "std.OrderedMap" => &[
            ("len", "fn len() -> u64", "Number of entries."),
            (
                "contains",
                "fn contains(key: K) -> bool",
                "True when `key` is present.",
            ),
            (
                "get",
                "fn get(key: K) -> V fails { NotFound }",
                "Returns the value for `key` or fails `NotFound`.",
            ),
            (
                "get_view",
                "fn get_view(key: K) -> Option<view V>",
                "Borrows the value for `key` without cloning.",
            ),
            (
                "lookup",
                "fn lookup(key: K) -> Option<V>",
                "Looks up `key` returning an `Option`.",
            ),
            (
                "insert",
                "mut fn insert(move k: K, move v: V)",
                "Inserts or replaces an entry.",
            ),
            (
                "remove",
                "mut fn remove(key: K) -> Option<V>",
                "Removes `key` and returns its value.",
            ),
            (
                "shift_remove",
                "mut fn shift_remove(key: K) -> Option<V>",
                "Removes `key` while preserving insertion order.",
            ),
            (
                "keys_view",
                "fn keys_view() -> [K]",
                "Borrows the keys slice.",
            ),
            (
                "for_each",
                "fn for_each(f: (K, V) -> () fails E) fails E",
                "Visits every key-value pair.",
            ),
        ],
        "Set" | "std.Set" => &[
            ("len", "fn len() -> u64", "Number of elements."),
            (
                "contains",
                "fn contains(x: T) -> bool",
                "True when `x` is in the set.",
            ),
            (
                "insert",
                "mut fn insert(move x: T) -> bool",
                "Inserts `x`; returns true if newly added.",
            ),
            (
                "remove",
                "mut fn remove(x: T) -> bool",
                "Removes `x`; returns true if present.",
            ),
            (
                "items_view",
                "fn items_view() -> [T]",
                "Borrows the elements slice.",
            ),
        ],
        "Option" | "std.Option" => &[
            (
                "is_some",
                "fn is_some() -> bool",
                "True when holding `.Some(v)`.",
            ),
            (
                "is_none",
                "fn is_none() -> bool",
                "True when holding `.None`.",
            ),
            (
                "unwrap_or",
                "fn unwrap_or(move fallback: T) -> T",
                "Returns the held value or `fallback`.",
            ),
            (
                "map",
                "fn map(f: (move T) -> U fails E) -> Option<U> fails E",
                "Transforms the held value if `.Some`.",
            ),
        ],
        "Result" | "std.Result" => &[
            ("is_ok", "fn is_ok() -> bool", "True when holding `.Ok(v)`."),
            (
                "is_err",
                "fn is_err() -> bool",
                "True when holding `.Err(e)`.",
            ),
            (
                "ok",
                "fn ok() -> Option<T>",
                "Converts `.Ok(v)` to `.Some(v)`.",
            ),
            (
                "err",
                "fn err() -> Option<E>",
                "Converts `.Err(e)` to `.Some(e)`.",
            ),
        ],
        "Bytes" | "std.bytes.Bytes" => &[
            ("len", "fn len() -> u64", "Byte count."),
            ("is_empty", "fn is_empty() -> bool", "True when empty."),
            (
                "view_of",
                "fn view_of() -> [u8]",
                "Borrows bytes as a slice.",
            ),
            (
                "push_byte",
                "mut fn push_byte(b: u8)",
                "Appends a single byte.",
            ),
            (
                "push_str",
                "mut fn push_str(s: str)",
                "Appends UTF-8 bytes of `s`.",
            ),
            (
                "push_bytes",
                "mut fn push_bytes(bs: [u8])",
                "Appends a byte slice.",
            ),
            (
                "push_u64",
                "mut fn push_u64(n: u64)",
                "Appends decimal text of `n`.",
            ),
            (
                "push_i64",
                "mut fn push_i64(n: i64)",
                "Appends decimal text of `n`.",
            ),
            (
                "clear",
                "mut fn clear()",
                "Clears contents while keeping capacity.",
            ),
            (
                "to_str",
                "fn to_str() -> str fails { Malformed }",
                "Validates UTF-8 and returns an owned `str`.",
            ),
        ],
        "u8" | "u16" | "u32" | "u64" | "i8" | "i16" | "i32" | "i64" | "f16" | "f32" | "f64" => &[
            ("to_u64", "fn to_u64() -> u64", "Converts to `u64`."),
            ("to_i64", "fn to_i64() -> i64", "Converts to `i64`."),
            ("to_f64", "fn to_f64() -> f64", "Converts to `f64`."),
            ("to_u8", "fn to_u8() -> u8", "Converts to `u8`."),
        ],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use crate::features;

    fn labels(body: &str) -> Vec<String> {
        let text =
            format!("pub struct Point {{\n pub x: i64\n pub y: i64\n priv hidden: i64\n}}\n{body}");
        let offset = text.find('|').unwrap();
        let text = text.replace('|', "");
        features::completion(&text, offset, true)["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["label"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn fields_follow_explicit_parameter_and_local_types() {
        assert_eq!(labels("pub fn f(p: Point) { p.| }"), ["x", "y"]);
        assert_eq!(
            labels(
                "pub fn f(p: Point) -> u64 needs { std.sys.Fs } fails { std.sys.IoError } { p.| }"
            ),
            ["x", "y"]
        );
        assert_eq!(
            labels("pub fn f() { let p: Point = Point { x: 1, y: 2 }\n p.x| }"),
            ["x"]
        );
        assert_eq!(
            labels("pub fn f(p: Point) { { let p = 1 }\n p.| }"),
            ["x", "y"]
        );
    }

    #[test]
    fn unknown_shadowed_and_out_of_scope_types_are_not_guessed() {
        for body in [
            "pub fn f(p: Point) { let p = 1\n p.| }",
            "pub fn f(p: Point) { { let p = 1\n p.| } }",
            "pub fn f(p: Point) {}\npub fn g() { p.| }",
            "pub fn f(p: Vec<Point>) { p.| }",
            "pub fn f<Point>(p: Point) { p.| }",
            "pub fn f(p: Point) { p.child.| }",
            "pub fn f(p: Point) { let p: Point = p.| }",
            "pub fn f(p: Point) { for p in items { p.| } }",
            "pub fn f(p: Point) { let s = \"p.|\" }",
        ] {
            assert!(labels(body).is_empty(), "{body}");
        }
    }
}
