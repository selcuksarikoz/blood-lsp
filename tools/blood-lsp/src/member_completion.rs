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
