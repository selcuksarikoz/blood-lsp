//! Test double for the `blood` executable.
//!
//! Implements just enough of `blood lsp --stdio`, `blood lint --json [--fix]`
//! for the integration tests, with a few environment switches for fault
//! injection. It is only built for tests (`--features fake-blood`, enabled by
//! default) and is never part of release artifacts.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::process::ExitCode;

use serde_json::{json, Value};

fn log(line: &str) {
    if let Ok(path) = env::var("FAKE_BLOOD_LOG") {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{line}");
        }
    }
}

fn flag(name: &str) -> bool {
    env::var(name)
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    log(&format!("args: {}", args.join(" ")));
    match args.first().map(String::as_str) {
        Some("lsp") => {
            if flag("FAKE_BLOOD_STDERR") {
                eprintln!("fake-blood: noisy stderr that must not break framing");
            }
            lsp();
            ExitCode::SUCCESS
        }
        Some("lint") => lint(&args[1..]),
        Some("map") => map_cmd(&args[1..]),
        Some("show") => show_cmd(&args[1..]),
        _ => {
            eprintln!("fake-blood: unsupported args {args:?}");
            ExitCode::from(2)
        }
    }
}

// ---------------------------------------------------------------------------
// LSP mode
// ---------------------------------------------------------------------------

fn read_message<R: BufRead>(r: &mut R) -> Option<Value> {
    let mut len: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = r.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let t = line.trim_end_matches(['\r', '\n']);
        if t.is_empty() {
            break;
        }
        if let Some((k, v)) = t.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().ok();
            }
        }
    }
    let mut buf = vec![0u8; len?];
    r.read_exact(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

fn send(msg: &Value) {
    let body = serde_json::to_vec(msg).unwrap();
    let mut out = io::stdout();
    let _ = write!(out, "Content-Length: {}\r\n\r\n", body.len());
    let _ = out.write_all(&body);
    let _ = out.flush();
}

fn lsp() {
    if let Ok(cwd) = env::current_dir() {
        log(&format!("lsp cwd: {}", cwd.display()));
    }
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    while let Some(msg) = read_message(&mut reader) {
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let id = msg.get("id").cloned();
        log(&format!("child recv: {msg}"));
        match (method.as_str(), id) {
            ("initialize", Some(id)) => {
                if flag("FAKE_BLOOD_FAIL_INIT") {
                    send(
                        &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": "init exploded"}}),
                    );
                    continue;
                }
                send(&json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "capabilities": {
                            "positionEncoding": "utf-16",
                            "textDocumentSync": {"openClose": true, "change": 1, "save": {"includeText": false}},
                            "hoverProvider": true,
                            "definitionProvider": true,
                            "documentSymbolProvider": true,
                            "workspaceSymbolProvider": true,
                            "foldingRangeProvider": true
                        },
                        "serverInfo": {"name": "fake blood lsp", "version": "0.0.0"}
                    }
                }));
                if flag("FAKE_BLOOD_SERVER_REQUEST") {
                    // Ask the client something using our own id space.
                    send(
                        &json!({"jsonrpc": "2.0", "id": 99, "method": "window/workDoneProgress/create", "params": {"token": "t"}}),
                    );
                }
            }
            ("initialized", None) => {
                if flag("FAKE_BLOOD_NOTIFY") {
                    send(
                        &json!({"jsonrpc": "2.0", "method": "window/showMessage", "params": {"type": 3, "message": "fake hello"}}),
                    );
                }
            }
            ("shutdown", Some(id)) => {
                send(&json!({"jsonrpc": "2.0", "id": id, "result": null}));
            }
            ("exit", None) => return,
            ("textDocument/didOpen", None) => {
                let p = &msg["params"];
                let uri = p["textDocument"]["uri"].as_str().unwrap_or("").to_string();
                let text = p["textDocument"]["text"].as_str().unwrap_or("");
                let version = p["textDocument"]["version"].as_i64();
                publish(&uri, version, text);
            }
            ("textDocument/didChange", None) => {
                let p = &msg["params"];
                let uri = p["textDocument"]["uri"].as_str().unwrap_or("").to_string();
                let text = p["contentChanges"]
                    .as_array()
                    .and_then(|a| a.last())
                    .and_then(|c| c["text"].as_str())
                    .unwrap_or("");
                let version = p["textDocument"]["version"].as_i64();
                publish(&uri, version, text);
            }
            ("textDocument/didSave", None) => {}
            ("textDocument/didClose", None) => {
                let uri = msg["params"]["textDocument"]["uri"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                send(
                    &json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": uri, "diagnostics": []}}),
                );
            }
            ("textDocument/hover", Some(id)) => {
                if flag("FAKE_BLOOD_EXIT_ON_HOVER") {
                    log("child exiting on hover");
                    std::process::exit(0);
                }
                send(
                    &json!({"jsonrpc": "2.0", "id": id, "result": {"contents": {"kind": "markdown", "value": "```blood\nfake hover\n```"}}}),
                );
            }
            ("textDocument/definition", Some(id)) => {
                if flag("FAKE_BLOOD_NULL_DEF") {
                    send(&json!({"jsonrpc": "2.0", "id": id, "result": null}));
                } else {
                    let uri = msg["params"]["textDocument"]["uri"].clone();
                    send(
                        &json!({"jsonrpc": "2.0", "id": id, "result": {"uri": uri, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}}}),
                    );
                }
            }
            ("textDocument/documentSymbol", Some(id)) => {
                send(
                    &json!({"jsonrpc": "2.0", "id": id, "result": [{"name": "main", "kind": 12, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}, "selectionRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}}]}),
                );
            }
            ("textDocument/foldingRange", Some(id)) => {
                send(&json!({"jsonrpc": "2.0", "id": id, "result": []}));
            }
            ("workspace/symbol", Some(id)) => {
                send(&json!({"jsonrpc": "2.0", "id": id, "result": []}));
            }
            // A response from the client to a server -> client request: log it
            // (already done above) and keep serving.
            ("", _) => {}
            (_, Some(id)) => {
                send(
                    &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found"}}),
                );
            }
            _ => {}
        }
    }
}

fn publish(uri: &str, version: Option<i64>, text: &str) {
    let mut diags = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if let Some(col) = line.find("TYPE_ERROR") {
            diags.push(json!({
                "range": {"start": {"line": i as u32, "character": col as u32}, "end": {"line": i as u32, "character": (col + 10) as u32}},
                "severity": 1,
                "code": "type_mismatch",
                "source": "blood",
                "message": "type mismatch: expected u64, found str"
            }));
        }
    }
    let mut params = json!({"uri": uri, "diagnostics": diags});
    if let Some(v) = version {
        params["version"] = json!(v);
    }
    send(&json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": params}));
}

// ---------------------------------------------------------------------------
// Lint mode
// ---------------------------------------------------------------------------

fn lint(args: &[String]) -> ExitCode {
    let mut fix = false;
    let mut dry = false;
    let mut file: Option<String> = None;
    for a in args {
        match a.as_str() {
            "--json" => {}
            "--fix" => fix = true,
            "--dry-run" => dry = true,
            other => file = Some(other.to_string()),
        }
    }
    let Some(file) = file else {
        eprintln!("fake-blood: lint needs a file");
        return ExitCode::from(2);
    };
    if fix {
        log("fix started");
        if let Ok(gate) = env::var("FAKE_BLOOD_FIX_GATE") {
            while !std::path::Path::new(&gate).exists() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
    if let Ok(ms) = env::var("FAKE_BLOOD_LINT_DELAY_MS")
        .and_then(|v| v.parse::<u64>().map_err(|_| env::VarError::NotPresent))
    {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    if flag("FAKE_BLOOD_LINT_FAIL") {
        println!("this is not json");
        return ExitCode::from(3);
    }
    let text = match fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) => {
            println!("{{\"ok\":false,\"error\":\"io\",\"message\":\"{e}\"}}");
            return ExitCode::from(2);
        }
    };
    if text.contains("CHECK_FAIL") {
        println!("{{\"route\":\"query-v2\",\"stage\":\"check\",\"ok\":false,\"diagnostics\":[\"[check] rejected something\"]}}");
        return ExitCode::from(1);
    }
    let findings = lint_findings(&text);
    if fix {
        let mut new_text = text.clone();
        let mut sites = 0u32;
        if let Some(pos) = new_text.find("get_cloned(") {
            new_text = new_text.replacen("get_cloned(", "get_view(", 1);
            sites = 1;
            let _ = pos;
        }
        let wrote = !dry && sites > 0;
        if wrote && fs::write(&file, &new_text).is_err() {
            return ExitCode::from(2);
        }
        let output = json!({
            "ok": true,
            "lint": {"schema_version": 1, "count": findings.len(), "errors": 0, "warnings": 0, "advice": findings.len(), "findings": findings},
            "sites": sites,
            "written": wrote,
            "remaining": 0,
            "unported": 0
        });
        println!("{output}");
        return ExitCode::SUCCESS;
    }
    let warnings = findings
        .iter()
        .filter(|f| f["severity"] == "warning")
        .count();
    let advice = findings
        .iter()
        .filter(|f| f["severity"] == "advice")
        .count();
    let out = json!({
        "schema_version": 1,
        "count": findings.len(),
        "errors": 0,
        "warnings": warnings,
        "advice": advice,
        "findings": findings
    });
    println!("{out}");
    if warnings > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn lint_findings(text: &str) -> Vec<Value> {
    let mut findings = Vec::new();
    if let Some(lo) = text.find("get_cloned(") {
        let hi = lo + "get_cloned(0)".len().min(text.len() - lo);
        let (line, col) = line_col(text, lo);
        findings.push(json!({
            "rule": "needless_get_cloned",
            "tier": "perf",
            "severity": "advice",
            "def_name": "demo.show",
            "site": {"kind": "expr", "id": 1},
            "span": {"file": "src/main.blood", "byte_lo": lo, "byte_hi": hi, "line": line, "col": col, "snippet": &text[lo..hi]},
            "message": "get_cloned clones the value only to match or borrow it",
            "suggestion": "use get_view(k) to borrow the value without cloning",
            "fixable": true
        }));
    }
    for (i, line_text) in text.lines().enumerate() {
        if let Some(col) = line_text.find("UNUSED") {
            let lo = text.lines().take(i).map(|l| l.len() + 1).sum::<usize>() + col;
            findings.push(json!({
                "rule": "unused_local",
                "tier": "correctness",
                "severity": "warning",
                "def_name": "demo.main",
                "site": {"kind": "expr", "id": 0},
                "span": {"file": "src/main.blood", "byte_lo": lo, "byte_hi": lo + 6, "line": i + 1, "col": col + 1, "snippet": "UNUSED"},
                "message": "local binding `UNUSED` is never read",
                "suggestion": "remove the binding or prefix it with `_`",
                "fixable": false
            }));
        }
    }
    findings
}

/// 1-based line and column (bytes), matching `blood lint --json`.
fn line_col(text: &str, offset: usize) -> (usize, usize) {
    let before = &text[..offset.min(text.len())];
    let line = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    (line, offset - line_start + 1)
}

fn map_cmd(args: &[String]) -> ExitCode {
    if !flag("FAKE_BLOOD_SYMBOLS") {
        return ExitCode::from(2);
    }
    let is_std = args.iter().any(|a| a == "std.*");
    let sigs = if is_std {
        json!([
            {
                "name": "std.sys.Fs",
                "file": "std/sys/fs.blood",
                "kind": "service",
                "visibility": "pub",
                "sig": "shareable service std.sys.Fs default SystemFs",
                "doc": "Host filesystem access."
            },
            {
                "name": "std.sys.MemFs",
                "file": "std/sys/memfs.blood",
                "kind": "layer",
                "visibility": "pub",
                "sig": "layer std.sys.MemFs: Fs",
                "doc": "In-memory filesystem."
            },
            {
                "name": "std.sys.Fs.copy_file",
                "file": "std/sys/fs.blood",
                "kind": "fn",
                "visibility": "pub",
                "sig": "fn std.sys.Fs.copy_file(r#from: str, to: str) -> u64",
                "doc": "Copies a file."
            },
            {
                "name": "std.num.parse_u64",
                "file": "std/num.blood",
                "kind": "fn",
                "visibility": "pub",
                "sig": "fn std.num.parse_u64(s: str) -> u64 fails { std.Overflow, std.Malformed }",
                "doc": "Parses decimal u64."
            }
        ])
    } else {
        json!([
            {
                "name": "blood_demo.read_limit",
                "file": "src/services.blood",
                "kind": "fn",
                "visibility": "pub",
                "sig": "fn blood_demo.read_limit() -> u64 needs { std.sys.Fs }",
                "doc": ""
            }
        ])
    };
    println!("{}", json!({"sigs": sigs}));
    ExitCode::SUCCESS
}

fn show_cmd(args: &[String]) -> ExitCode {
    if !flag("FAKE_BLOOD_SYMBOLS") {
        return ExitCode::from(2);
    }
    let sym = args
        .iter()
        .rev()
        .find(|a| !a.starts_with('-'))
        .map(String::as_str)
        .unwrap_or("");
    if sym == "std.sys.Fs" {
        println!(
            "{}",
            json!({
                "ok": true,
                "name": "std.sys.Fs",
                "file": "std/sys/fs.blood",
                "sig": "shareable service std.sys.Fs default SystemFs",
                "doc": "Host filesystem access.",
                "member_docs": [
                    {
                        "name": "read_text",
                        "ty": "fn read_text(path: str) -> str fails { IoError, std.Malformed }",
                        "doc": "Reads a UTF-8 file."
                    },
                    {
                        "name": "read_prealloc_fd",
                        "ty": "priv fn read_prealloc_fd(_fd: std.os.Fd) -> u64",
                        "doc": "Internal."
                    }
                ]
            })
        );
        return ExitCode::SUCCESS;
    }
    println!("{}", json!({"ok": false}));
    ExitCode::from(1)
}
