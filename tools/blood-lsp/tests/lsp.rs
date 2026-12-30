//! End-to-end LSP tests: spawn the real `blood-lsp` binary and talk JSON-RPC
//! over stdin/stdout, using `fake-blood` (see `tests/support/fake_blood.rs`)
//! as the child `blood` executable.

#![cfg(feature = "fake-blood")]

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const TIMEOUT: Duration = Duration::from_secs(15);

/// Measures local protocol round trips, excluding the compiler and disk lint.
/// Run with --release --ignored --nocapture; timings are not CI assertions.
#[test]
#[ignore = "manual latency benchmark"]
fn local_request_latency() {
    let project = TempProject::new("latency");
    let mut c = Client::spawn(&["--no-child"], &[]);
    c.initialize(&project.root_uri(), json!({"lint": {"enable": false}}));
    let uri = project.uri("src/main.blood");
    for declarations in [100, 1000, 10000] {
        let mut source = String::new();
        for i in 0..declarations {
            source.push_str(&format!("pub fn value_{i}() -> u64 {{\n    {i}\n}}\n"));
        }
        source.push_str("pub fn main() {\n    val\n}\n");
        c.did_open(&uri, 1, &source);
        for method in [
            "textDocument/completion",
            "textDocument/documentHighlight",
            "textDocument/formatting",
        ] {
            let params = json!({
                "textDocument": {"uri": uri},
                "position": {"line": declarations * 3 + 1, "character": 7},
                "options": {"tabSize": 4, "insertSpaces": true}
            });
            let mut times = Vec::new();
            for sample in 0..55 {
                let start = Instant::now();
                let response = c.request(method, params.clone());
                let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                assert!(response.get("error").is_none(), "{response}");
                if sample >= 5 {
                    times.push(elapsed);
                }
            }
            times.sort_by(f64::total_cmp);
            eprintln!(
                "{method}: {} bytes, median={:.3}ms p95={:.3}ms",
                source.len(),
                times[25],
                times[47]
            );
        }
        c.notify(
            "textDocument/didClose",
            json!({"textDocument": {"uri": uri}}),
        );
    }
    c.shutdown_and_exit();
}

fn blood_lsp_bin() -> &'static str {
    env!("CARGO_BIN_EXE_blood-lsp")
}

fn fake_blood_bin() -> &'static str {
    env!("CARGO_BIN_EXE_fake-blood")
}

// ---------------------------------------------------------------------------
// Minimal LSP client
// ---------------------------------------------------------------------------

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    backlog: VecDeque<Value>,
    next_id: i64,
}

impl Client {
    fn spawn(args: &[&str], envs: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(blood_lsp_bin());
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn blood-lsp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel::<Value>();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(msg)) = read_frame(&mut reader) {
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            rx,
            backlog: VecDeque::new(),
            next_id: 1,
        }
    }

    /// Spawns a client that uses the fake `blood` executable as its child.
    fn with_fake(extra_args: &[&str], envs: &[(&str, &str)]) -> Self {
        let mut args: Vec<&str> = vec!["--blood", fake_blood_bin()];
        args.extend_from_slice(extra_args);
        Self::spawn(&args, envs)
    }

    fn send(&mut self, msg: Value) {
        let body = serde_json::to_vec(&msg).unwrap();
        let stdin = self.stdin.as_mut().expect("stdin open");
        write!(stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        stdin.write_all(&body).unwrap();
        stdin.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn start_request(&mut self, method: &str, params: Value) -> Value {
        let id = json!(self.next_id);
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn request_with_id(&mut self, id: Value, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
    }

    fn response(&mut self, id: &Value) -> Value {
        self.wait_for(|m| {
            m.get("id") == Some(id) && (m.get("result").is_some() || m.get("error").is_some())
        })
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.start_request(method, params);
        self.response(&id)
    }

    /// Waits for a message matching `pred`, keeping all other messages queued.
    fn wait_for<P: Fn(&Value) -> bool>(&mut self, pred: P) -> Value {
        if let Some(pos) = self.backlog.iter().position(&pred) {
            return self.backlog.remove(pos).unwrap();
        }
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(remaining) {
                Ok(msg) => {
                    if pred(&msg) {
                        return msg;
                    }
                    self.backlog.push_back(msg);
                }
                Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                    panic!("timed out waiting for message; queued: {:?}", self.backlog)
                }
            }
        }
    }

    /// Like `wait_for`, but returns `None` if no matching message arrives in time.
    fn try_wait_for<P: Fn(&Value) -> bool>(&mut self, timeout: Duration, pred: P) -> Option<Value> {
        if let Some(pos) = self.backlog.iter().position(&pred) {
            return self.backlog.remove(pos);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(remaining) {
                Ok(msg) => {
                    if pred(&msg) {
                        return Some(msg);
                    }
                    self.backlog.push_back(msg);
                }
                Err(_) => return None,
            }
        }
    }

    fn wait_method(&mut self, method: &str) -> Value {
        self.wait_for(|m| m.get("method").and_then(Value::as_str) == Some(method))
    }

    fn wait_diagnostics<P: Fn(&[Value]) -> bool>(&mut self, uri: &str, pred: P) -> Value {
        self.wait_for(|m| {
            m.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
                && m["params"]["uri"].as_str() == Some(uri)
                && pred(
                    m["params"]["diagnostics"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                )
        })
    }

    fn wait_publish_version<P: Fn(&[Value]) -> bool>(
        &mut self,
        uri: &str,
        version: i64,
        pred: P,
    ) -> Value {
        self.wait_for(|m| {
            m.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
                && m["params"]["uri"].as_str() == Some(uri)
                && m["params"]["version"].as_i64() == Some(version)
                && pred(
                    m["params"]["diagnostics"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                )
        })
    }

    fn initialize(&mut self, root_uri: &str, options: Value) -> Value {
        let resp = self.request(
            "initialize",
            json!({
                "processId": null,
                "rootUri": root_uri,
                "capabilities": {},
                "initializationOptions": options,
            }),
        );
        self.notify("initialized", json!({}));
        resp
    }

    fn did_open(&mut self, uri: &str, version: i64, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri, "languageId": "blood", "version": version, "text": text}}),
        );
    }

    fn did_change(&mut self, uri: &str, version: i64, text: &str) {
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri, "version": version},
                "contentChanges": [{"text": text}],
            }),
        );
    }

    fn did_save(&mut self, uri: &str) {
        self.notify(
            "textDocument/didSave",
            json!({"textDocument": {"uri": uri}}),
        );
    }

    fn did_close(&mut self, uri: &str) {
        self.notify(
            "textDocument/didClose",
            json!({"textDocument": {"uri": uri}}),
        );
    }

    fn shutdown_and_exit(mut self) {
        let resp = self.request("shutdown", Value::Null);
        assert_eq!(
            resp.get("result"),
            Some(&Value::Null),
            "shutdown response: {resp:?}"
        );
        self.notify("exit", Value::Null);
        self.stdin.take();
        let status = wait_child(&mut self.child, TIMEOUT);
        assert!(status.success(), "server exit status: {status:?}");
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_child(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("blood-lsp did not exit in time");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn read_frame<R: BufRead>(reader: &mut R) -> std::io::Result<Option<Value>> {
    let mut len: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().ok();
            }
        }
    }
    let Some(len) = len else {
        return Ok(None);
    };
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    Ok(serde_json::from_slice(&buf).ok())
}

// ---------------------------------------------------------------------------
// Temp project helpers
// ---------------------------------------------------------------------------

struct TempProject {
    dir: PathBuf,
    log: PathBuf,
}

impl TempProject {
    fn new(name: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("blood-lsp-it-{}-{name}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("package.blood"),
            format!("Package {{\n    name: \"{name}\"\n    src: \"src\"\n}}\n"),
        )
        .unwrap();
        let log = dir.join("fake-blood.log");
        Self { dir, log }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.path(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, content).unwrap();
        p
    }

    fn uri(&self, rel: &str) -> String {
        format!("file://{}", self.path(rel).display())
    }

    fn root_uri(&self) -> String {
        format!("file://{}", self.dir.display())
    }

    fn log_env(&self) -> String {
        self.log.to_string_lossy().to_string()
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn wait_log(&self, needle: &str) -> String {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let text = self.log_text();
            if text.contains(needle) {
                return text;
            }
            if Instant::now() >= deadline {
                panic!("fake-blood log never contained {needle:?}:\n{text}");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn log_lines(project: &TempProject, prefix: &str) -> Vec<String> {
    project
        .log_text()
        .lines()
        .filter(|l| l.starts_with(prefix))
        .map(str::to_string)
        .collect()
}

fn codes(diags: &[Value]) -> Vec<String> {
    let mut v: Vec<String> = diags
        .iter()
        .filter_map(|d| d.get("code").and_then(Value::as_str).map(str::to_string))
        .collect();
    v.sort();
    v
}

fn diag<'a>(diags: &'a [Value], code: &str) -> &'a Value {
    diags
        .iter()
        .find(|d| d.get("code").and_then(Value::as_str) == Some(code))
        .unwrap_or_else(|| panic!("no diagnostic with code {code} in {diags:?}"))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn initialize_merges_child_capabilities_and_forwards_requests() {
    let project = TempProject::new("init");
    let main = "pub fn main() {}\n";
    project.write("src/main.blood", main);
    let uri = project.uri("src/main.blood");
    let log = project.log_env();

    let mut c = Client::with_fake(
        &[],
        &[
            ("FAKE_BLOOD_LOG", &log),
            ("FAKE_BLOOD_NOTIFY", "1"),
            ("FAKE_BLOOD_STDERR", "1"),
        ],
    );
    let resp = c.initialize(&project.root_uri(), Value::Null);
    let r = &resp["result"];
    assert!(resp.get("error").is_none(), "{resp}");
    let caps = &r["capabilities"];
    // From the child:
    assert_eq!(r["serverInfo"]["name"], "fake blood lsp");
    assert_eq!(caps["hoverProvider"], true);
    assert_eq!(caps["definitionProvider"], true);
    assert_eq!(caps["documentSymbolProvider"], true);
    assert_eq!(caps["workspaceSymbolProvider"], true);
    assert_eq!(caps["foldingRangeProvider"], true);
    assert_eq!(caps["positionEncoding"], "utf-16");
    assert_eq!(caps["textDocumentSync"]["openClose"], true);
    assert_eq!(caps["textDocumentSync"]["change"], 1);
    // Added by the proxy:
    assert_eq!(caps["documentFormattingProvider"], true);
    assert_eq!(caps["documentRangeFormattingProvider"], true);
    assert_eq!(caps["documentHighlightProvider"], true);
    assert_eq!(
        caps["completionProvider"]["triggerCharacters"],
        json!(["@", "."])
    );
    assert_eq!(
        caps["codeActionProvider"]["codeActionKinds"],
        json!(["quickfix", "source.fixAll"])
    );

    // A notification emitted by the child (other than diagnostics) is forwarded.
    let note = c.wait_method("window/showMessage");
    assert_eq!(note["params"]["message"], "fake hello");
    assert_eq!(note["params"]["type"], 3);

    // The child was started with the workspace root as its cwd.
    let text = project.wait_log("lsp cwd:");
    let expected_cwd = fs::canonicalize(&project.dir).unwrap();
    let logged_cwd = text
        .lines()
        .find_map(|l| l.strip_prefix("lsp cwd: "))
        .expect("cwd line");
    assert_eq!(fs::canonicalize(logged_cwd).unwrap(), expected_cwd);
    assert!(text.contains("args: lsp --stdio"), "{text}");

    // didOpen is forwarded; the child's (empty) diagnostics are published merged.
    c.did_open(&uri, 1, main);
    let publish = c.wait_diagnostics(&uri, |d| d.is_empty());
    assert_eq!(publish["params"]["version"], 1);
    project.wait_log("textDocument/didOpen");

    // Forwarded requests.
    let hover = c.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 9}}),
    );
    assert_eq!(
        hover["result"]["contents"]["value"],
        "```blood\nfake hover\n```"
    );
    let def = c.request(
        "textDocument/definition",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 9}}),
    );
    assert_eq!(def["result"]["uri"], uri.as_str());
    assert_eq!(
        def["result"]["range"]["start"],
        json!({"line": 0, "character": 0})
    );
    let syms = c.request(
        "textDocument/documentSymbol",
        json!({"textDocument": {"uri": uri}}),
    );
    assert_eq!(syms["result"][0]["name"], "main");
    let folds = c.request(
        "textDocument/foldingRange",
        json!({"textDocument": {"uri": uri}}),
    );
    assert_eq!(folds["result"], json!([]));
    let ws = c.request("workspace/symbol", json!({"query": "ma"}));
    assert_eq!(ws["result"], json!([]));

    // Unknown requests surface the child's error unchanged.
    let unknown = c.request(
        "textDocument/moniker",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 9}}),
    );
    assert_eq!(unknown["error"]["code"], -32601);
    // A cancellation notification must not disturb the connection.
    c.notify("$/cancelRequest", json!({"id": 999}));
    let hover2 = c.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 9}}),
    );
    assert!(hover2["result"]["contents"]["value"]
        .as_str()
        .unwrap()
        .contains("fake hover"));

    // Shutdown is forwarded to the child; its `null` result reaches the client.
    let resp = c.request("shutdown", Value::Null);
    assert_eq!(resp["result"], Value::Null);
    c.notify("exit", Value::Null);
    c.stdin.take();
    let status = wait_child(&mut c.child, TIMEOUT);
    assert!(status.success(), "{status:?}");
}

#[test]
fn initialize_without_child_serves_local_features_and_fallbacks() {
    let project = TempProject::new("nochild");
    let mut c = Client::spawn(&["--no-child", "--stdio"], &[]);
    let resp = c.initialize(
        &project.root_uri(),
        json!({"formatter": {"indentWidth": 2}}),
    );
    let r = &resp["result"];
    assert_eq!(r["serverInfo"]["name"], "blood-lsp");
    assert_eq!(r["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
    let caps = &r["capabilities"];
    assert_eq!(caps["positionEncoding"], "utf-16");
    assert_eq!(caps["textDocumentSync"]["openClose"], true);
    assert_eq!(caps["textDocumentSync"]["change"], 1);
    assert_eq!(caps["textDocumentSync"]["save"]["includeText"], false);
    assert_eq!(caps["documentFormattingProvider"], true);
    assert_eq!(caps["documentRangeFormattingProvider"], true);
    assert_eq!(caps["documentHighlightProvider"], true);
    assert_eq!(
        caps["completionProvider"]["triggerCharacters"],
        json!(["@", "."])
    );
    assert_eq!(
        caps["codeActionProvider"]["codeActionKinds"],
        json!(["quickfix", "source.fixAll"])
    );
    // No child -> no child-provided capabilities.
    assert!(caps.get("hoverProvider").is_none(), "{caps}");

    // Local features still work.
    let uri = project.uri("src/main.blood");
    let raw = "fn f(){\nlet x=1\n}\n";
    c.did_open(&uri, 1, raw);
    let fmt = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri}, "options": {"tabSize": 4, "insertSpaces": true}}),
    );
    let edits = fmt["result"].as_array().unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0]["newText"], "fn f() {\n  let x = 1\n}\n");
    assert_eq!(
        edits[0]["range"]["start"],
        json!({"line": 0, "character": 0})
    );
    assert_eq!(edits[0]["range"]["end"], json!({"line": 3, "character": 0}));

    // Formatting of an already formatted buffer is a no-op.
    c.did_change(&uri, 2, "fn f() {\n  let x = 1\n}\n");
    let fmt2 = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri}, "options": {"tabSize": 4, "insertSpaces": true}}),
    );
    assert_eq!(fmt2["result"], json!([]));

    // Unknown document -> no edits.
    let fmt3 = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": "file:///nope.blood"}, "options": {}}),
    );
    assert_eq!(fmt3["result"], json!([]));

    // Fallbacks for child-provided features.
    let pos = json!({"line": 0, "character": 4});
    assert_eq!(
        c.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": uri}, "position": pos})
        )["result"],
        Value::Null
    );
    assert_eq!(
        c.request(
            "textDocument/definition",
            json!({"textDocument": {"uri": uri}, "position": pos})
        )["result"],
        Value::Null
    );
    assert_eq!(
        c.request(
            "textDocument/documentSymbol",
            json!({"textDocument": {"uri": uri}})
        )["result"],
        Value::Null
    );
    assert_eq!(
        c.request(
            "textDocument/foldingRange",
            json!({"textDocument": {"uri": uri}})
        )["result"],
        Value::Null
    );
    assert_eq!(
        c.request("workspace/symbol", json!({"query": ""}))["result"],
        json!([])
    );
    assert_eq!(
        c.request(
            "textDocument/codeLens",
            json!({"textDocument": {"uri": uri}})
        )["result"],
        json!([])
    );
    let unknown = c.request(
        "textDocument/moniker",
        json!({"textDocument": {"uri": uri}, "position": pos}),
    );
    assert_eq!(unknown["error"]["code"], -32601);
    assert!(unknown["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not supported"));
    assert!(unknown["error"]["message"]
        .as_str()
        .unwrap()
        .contains("blood lsp is not running"));

    c.shutdown_and_exit();
}

#[test]
fn initialize_with_missing_binary_and_child_init_failure_fall_back() {
    let project = TempProject::new("fallback");

    // 1. The `blood` executable does not exist.
    let mut c = Client::spawn(&["--blood", "/definitely/not/here/blood"], &[]);
    let resp = c.initialize(&project.root_uri(), Value::Null);
    let r = &resp["result"];
    assert_eq!(r["serverInfo"]["name"], "blood-lsp");
    assert_eq!(r["capabilities"]["documentFormattingProvider"], true);
    assert!(r["capabilities"].get("hoverProvider").is_none());
    assert_eq!(c.request("textDocument/hover", json!({"textDocument": {"uri": project.uri("src/main.blood")}, "position": {"line": 0, "character": 0}}))["result"], Value::Null);
    c.shutdown_and_exit();

    // 2. The child rejects `initialize`.
    let log = project.log_env();
    let mut c = Client::with_fake(
        &[],
        &[("FAKE_BLOOD_LOG", &log), ("FAKE_BLOOD_FAIL_INIT", "1")],
    );
    let resp = c.initialize(&project.root_uri(), Value::Null);
    let r = &resp["result"];
    assert_eq!(r["serverInfo"]["name"], "blood-lsp");
    assert_eq!(
        r["capabilities"]["completionProvider"]["triggerCharacters"],
        json!(["@", "."])
    );
    assert!(r["capabilities"].get("hoverProvider").is_none());
    // The child is still alive and serves forwarded requests.
    let hover = c.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": project.uri("src/main.blood")}, "position": {"line": 0, "character": 0}}),
    );
    assert!(hover["result"]["contents"]["value"]
        .as_str()
        .unwrap()
        .contains("fake hover"));
    c.shutdown_and_exit();
}

#[test]
fn child_server_requests_keep_ids_separate_from_client_ids() {
    let project = TempProject::new("srvreq");
    let log = project.log_env();
    let mut c = Client::with_fake(
        &[],
        &[("FAKE_BLOOD_LOG", &log), ("FAKE_BLOOD_SERVER_REQUEST", "1")],
    );
    let resp = c.initialize(&project.root_uri(), Value::Null);
    assert!(resp.get("result").is_some());

    // The child asked `window/workDoneProgress/create` with numeric id 99.
    let req = c.wait_method("window/workDoneProgress/create");
    let sid = req["id"]
        .as_str()
        .expect("remapped to a string id")
        .to_string();
    assert!(sid.starts_with("blood-lsp-srv-"), "{sid}");
    assert_eq!(req["params"]["token"], "t");

    // Answering it relays the response back with the child's original id.
    c.send(json!({"jsonrpc": "2.0", "id": sid, "result": null}));
    let text = project.wait_log("\"result\":null");
    assert!(
        text.lines().any(|l| l.contains("child recv:")
            && l.contains("\"id\":99")
            && l.contains("\"result\":null")),
        "{text}"
    );

    // The client can use id 99 itself without colliding with the remapped id.
    c.request_with_id(json!(99), "textDocument/hover", json!({"textDocument": {"uri": project.uri("src/main.blood")}, "position": {"line": 0, "character": 0}}));
    let hover = c.response(&json!(99));
    assert!(
        hover["result"]["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("fake hover"),
        "{hover}"
    );

    // Responses to ids we never issued are ignored.
    c.send(json!({"jsonrpc": "2.0", "id": "blood-lsp-srv-4242", "result": null}));
    c.send(json!({"jsonrpc": "2.0", "id": 424242, "result": null}));
    let resp = c.request("shutdown", Value::Null);
    assert_eq!(resp["result"], Value::Null);
    c.notify("exit", Value::Null);
    c.stdin.take();
    assert!(wait_child(&mut c.child, TIMEOUT).success());
}

#[test]
fn child_death_errors_pending_requests_and_falls_back() {
    let project = TempProject::new("death");
    let log = project.log_env();
    let mut c = Client::with_fake(
        &[],
        &[("FAKE_BLOOD_LOG", &log), ("FAKE_BLOOD_EXIT_ON_HOVER", "1")],
    );
    let resp = c.initialize(&project.root_uri(), Value::Null);
    assert_eq!(resp["result"]["capabilities"]["hoverProvider"], true);

    let uri = project.uri("src/main.blood");
    let hover = c.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 0}}),
    );
    assert_eq!(hover["error"]["code"], -32603);
    assert!(
        hover["error"]["message"]
            .as_str()
            .unwrap()
            .contains("blood lsp exited"),
        "{hover}"
    );
    assert!(hover.get("result").is_none());

    // Wait until the proxy has noticed the exit, then child-backed requests
    // degrade to their local fallbacks.
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let def = c.request(
            "textDocument/definition",
            json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 0}}),
        );
        if def.get("result") == Some(&Value::Null) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "child death never fell back: {def}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let unknown = c.request(
        "textDocument/moniker",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 0}}),
    );
    assert_eq!(unknown["error"]["code"], -32601);

    // Local features keep working after the child is gone.
    let raw = "fn f(){\nlet x=1\n}\n";
    c.did_open(&uri, 1, raw);
    let fmt = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri}, "options": {}}),
    );
    assert_eq!(fmt["result"][0]["newText"], "fn f() {\n    let x = 1\n}\n");
    let comp = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 2}}),
    );
    assert!(comp["result"]["items"].is_array());

    // Shutdown no longer needs the child.
    let resp = c.request("shutdown", Value::Null);
    assert_eq!(resp["result"], Value::Null);
    c.notify("exit", Value::Null);
    c.stdin.take();
    assert!(wait_child(&mut c.child, TIMEOUT).success());
}

#[test]
fn formatting_and_range_formatting_via_protocol() {
    let project = TempProject::new("fmt");
    let raw = "fn  f( )->u64{\nlet x=1\nlet y   =  2\nx+y\n}\n";
    project.write("src/main.blood", raw);
    let uri = project.uri("src/main.blood");
    let log = project.log_env();
    let mut c = Client::with_fake(&[], &[("FAKE_BLOOD_LOG", &log)]);
    let resp = c.initialize(
        &project.root_uri(),
        json!({"formatter": {"indentWidth": 2, "maxBlankLines": 0, "useTabs": false}}),
    );
    assert!(resp.get("result").is_some());
    c.did_open(&uri, 1, raw);

    // Whole-document formatting.
    let fmt = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri}, "options": {"tabSize": 8, "insertSpaces": false}}),
    );
    let edits = fmt["result"].as_array().unwrap();
    assert_eq!(edits.len(), 1);
    let expected = "fn f() -> u64 {\n  let x = 1\n  let y = 2\n  x + y\n}\n";
    assert_eq!(edits[0]["newText"], expected);
    assert_eq!(
        edits[0]["range"]["start"],
        json!({"line": 0, "character": 0})
    );
    // The document ends with a newline: its end position is the start of line 5.
    assert_eq!(edits[0]["range"]["end"], json!({"line": 5, "character": 0}));

    // Range formatting touches only the selected lines.
    let range = json!({"start": {"line": 1, "character": 0}, "end": {"line": 2, "character": 12}});
    let rf = c.request(
        "textDocument/rangeFormatting",
        json!({"textDocument": {"uri": uri}, "range": range, "options": {}}),
    );
    let redits = rf["result"].as_array().unwrap();
    assert_eq!(redits.len(), 1);
    assert_eq!(redits[0]["newText"], "  let x = 1\n  let y = 2");
    assert_eq!(
        redits[0]["range"]["start"],
        json!({"line": 1, "character": 0})
    );
    assert_eq!(
        redits[0]["range"]["end"],
        json!({"line": 2, "character": 12})
    );

    // A single-line selection only rewrites that line (even if the rest is raw).
    let raw_line0 = "fn  f( )->u64{";
    assert_eq!(raw_line0.len(), 14);
    let r0 = json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 14}});
    let rf0 = c.request(
        "textDocument/rangeFormatting",
        json!({"textDocument": {"uri": uri}, "range": r0, "options": {}}),
    );
    let e0 = rf0["result"].as_array().unwrap();
    assert_eq!(e0.len(), 1);
    assert_eq!(e0[0]["newText"], "fn f() -> u64 {");
    assert_eq!(
        e0[0]["range"],
        json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 14}})
    );

    // Ranges are clamped to the document.
    let beyond = json!({"start": {"line": 9, "character": 0}, "end": {"line": 12, "character": 0}});
    let rfb = c.request(
        "textDocument/rangeFormatting",
        json!({"textDocument": {"uri": uri}, "range": beyond, "options": {}}),
    );
    assert_eq!(rfb["result"], json!([]));
    let malformed = c.request(
        "textDocument/rangeFormatting",
        json!({"textDocument": {"uri": uri}, "range": {"start": 1}, "options": {}}),
    );
    assert_eq!(malformed["result"], json!([]));

    // Once formatted, formatting is a no-op and single-line selection changes nothing.
    c.did_change(&uri, 2, expected);
    let fmt2 = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri}, "options": {}}),
    );
    assert_eq!(fmt2["result"], json!([]));
    let r1 = json!({"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 11}});
    let rf1 = c.request(
        "textDocument/rangeFormatting",
        json!({"textDocument": {"uri": uri}, "range": r1, "options": {}}),
    );
    assert_eq!(rf1["result"], json!([]));

    // A selection starting inside a multi-line string literal is refused.
    let with_block = "let s = \"\"\"a\n  b\"\"\"\nlet z=1\n";
    c.did_change(&uri, 3, with_block);
    let rbad = json!({"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 6}});
    let rf_bad = c.request(
        "textDocument/rangeFormatting",
        json!({"textDocument": {"uri": uri}, "range": rbad, "options": {}}),
    );
    assert_eq!(rf_bad["result"], json!([]));
    // The line after the literal can still be formatted on its own.
    let rgood = json!({"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 8}});
    let rf_good = c.request(
        "textDocument/rangeFormatting",
        json!({"textDocument": {"uri": uri}, "range": rgood, "options": {}}),
    );
    assert_eq!(rf_good["result"][0]["newText"], "let z = 1");
    // Whole-document formatting preserves the block string.
    let fmt3 = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri}, "options": {}}),
    );
    assert_eq!(
        fmt3["result"][0]["newText"],
        "let s = \"\"\"a\n  b\"\"\"\nlet z = 1\n"
    );

    // Empty document.
    c.did_change(&uri, 4, "");
    let fmt4 = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri}, "options": {}}),
    );
    assert_eq!(fmt4["result"], json!([]));

    // CRLF documents keep CRLF.
    project.write("src/crlf.blood", "fn g(){\r\nlet a=1\r\n}\r\n");
    let crlf_uri = project.uri("src/crlf.blood");
    c.did_open(&crlf_uri, 1, "fn g(){\r\nlet a=1\r\n}\r\n");
    let fmt5 = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": crlf_uri}, "options": {}}),
    );
    assert_eq!(
        fmt5["result"][0]["newText"],
        "fn g() {\r\n  let a = 1\r\n}\r\n"
    );

    c.shutdown_and_exit();
}

#[test]
fn completion_and_document_highlight_via_protocol() {
    let project = TempProject::new("comp");
    let mut c = Client::spawn(&["--no-child"], &[]);
    let resp = c.initialize(&project.root_uri(), Value::Null);
    assert_eq!(
        resp["result"]["capabilities"]["completionProvider"]["triggerCharacters"],
        json!(["@", "."])
    );
    let uri = project.uri("src/main.blood");

    let doc = "pub fn distance(a: Point, b: Point) -> u64 {\n    a.x\n}\n\n@der";
    c.did_open(&uri, 1, doc);

    // Attribute completion after `@`.
    let comp = c.request("textDocument/completion", json!({"textDocument": {"uri": uri}, "position": {"line": 4, "character": 4}, "context": {"triggerKind": 2, "triggerCharacter": "@"}}));
    let items = comp["result"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["label"], "derive");
    assert_eq!(items[0]["insertTextFormat"], 2);
    assert_eq!(items[0]["textEdit"]["newText"], "derive($1)");
    assert_eq!(
        items[0]["textEdit"]["range"],
        json!({"start": {"line": 4, "character": 1}, "end": {"line": 4, "character": 4}})
    );

    // Identifier completion.
    let doc2 = "fn distance() {}\nfn z() {\n    dis\n}\n";
    c.did_change(&uri, 2, doc2);
    let comp = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": {"line": 2, "character": 7}}),
    );
    let items = comp["result"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["label"], "distance");
    assert_eq!(items[0]["kind"], 3);
    assert_eq!(
        items[0]["textEdit"]["range"],
        json!({"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 7}})
    );
    // Keywords and types.
    let comp = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": {"line": 2, "character": 6}}),
    );
    assert!(comp["result"]["items"].is_array());

    // Comments, strings and member access stay silent.
    let doc3 = "fn distance() {}\n// dist\nlet s = \"dist\"\nlet m = obj.dis\nlet e = obj.\n";
    c.did_change(&uri, 3, doc3);
    for (line, ch) in [(1u32, 8u32), (2, 13), (3, 15), (4, 12)] {
        let comp = c.request(
            "textDocument/completion",
            json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": ch}}),
        );
        assert_eq!(comp["result"]["items"], json!([]), "line {line} char {ch}");
    }
    // Unknown document.
    let comp = c.request("textDocument/completion", json!({"textDocument": {"uri": "file:///x.blood"}, "position": {"line": 0, "character": 0}}));
    assert_eq!(comp["result"]["items"], json!([]));

    // Document highlights.
    let doc4 = "fn distance() {}\nfn z() {\n    distance()\n}\n";
    c.did_change(&uri, 4, doc4);
    let hl = c.request(
        "textDocument/documentHighlight",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 5}}),
    );
    let hs = hl["result"].as_array().unwrap();
    assert_eq!(hs.len(), 2);
    assert_eq!(hs[0]["kind"], 1);
    assert_eq!(
        hs[0]["range"],
        json!({"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 11}})
    );
    assert_eq!(
        hs[1]["range"],
        json!({"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 12}})
    );
    // Keywords / whitespace highlight nothing.
    let hl = c.request(
        "textDocument/documentHighlight",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 1}}),
    );
    assert_eq!(hl["result"], json!([]));
    let hl = c.request("textDocument/documentHighlight", json!({"textDocument": {"uri": "file:///x.blood"}, "position": {"line": 0, "character": 3}}));
    assert_eq!(hl["result"], json!([]));
    // UTF-16 column after a non-BMP character.
    let doc5 = "let x = \"😀\"; x\n";
    c.did_change(&uri, 5, doc5);
    // Columns: `let x = "` is 9 units, the emoji is 2 units, `"; ` is 3 -> the
    // second `x` sits at UTF-16 column 14.
    let hl = c.request(
        "textDocument/documentHighlight",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 14}}),
    );
    let hs = hl["result"].as_array().unwrap();
    assert_eq!(hs.len(), 2);
    assert_eq!(hs[0]["range"]["start"], json!({"line": 0, "character": 4}));
    assert_eq!(hs[0]["range"]["end"], json!({"line": 0, "character": 5}));
    assert_eq!(hs[1]["range"]["start"], json!({"line": 0, "character": 14}));
    assert_eq!(hs[1]["range"]["end"], json!({"line": 0, "character": 15}));
    // Column 13 is the space before it.
    let hl = c.request(
        "textDocument/documentHighlight",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 13}}),
    );
    assert_eq!(hl["result"], json!([]));

    c.shutdown_and_exit();
}

#[test]
fn config_can_disable_lint_completion_and_highlight() {
    let project = TempProject::new("config");
    let raw = "fn f(xs: Vec<str>) {\n    let _a: u64 = 1\n    xs.get_cloned(0)\n}\n";
    project.write("src/main.blood", raw);
    let uri = project.uri("src/main.blood");
    let log = project.log_env();
    let mut c = Client::with_fake(&[], &[("FAKE_BLOOD_LOG", &log)]);
    let resp = c.initialize(
        &project.root_uri(),
        json!({
            "lint": {"enable": false},
            "completion": {"enable": false},
            "document_highlight": {"enable": false},
            "formatter": {"indent_width": 8, "use_tabs": true, "max_blank_lines": 2}
        }),
    );
    assert!(resp.get("result").is_some());
    c.did_open(&uri, 1, raw);

    // No lint command is ever spawned, and no diagnostics (not even the child's,
    // since the fake child reports none here) are published for the document.
    // The fake child still publishes its own (empty) diagnostics.
    c.wait_publish_version(&uri, 1, |d| d.is_empty());
    thread::sleep(Duration::from_millis(250));
    assert!(
        log_lines(&project, "args: lint").is_empty(),
        "lint should be disabled: {}",
        project.log_text()
    );
    assert!(
        c.try_wait_for(Duration::from_millis(100), |m| {
            m["method"] == "textDocument/publishDiagnostics"
                && m["params"]["diagnostics"]
                    .as_array()
                    .map(|d| !d.is_empty())
                    .unwrap_or(false)
        })
        .is_none(),
        "no diagnostics expected with lint disabled"
    );

    // Completion and highlight are disabled.
    let comp = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": {"line": 1, "character": 7}}),
    );
    assert_eq!(comp["result"]["items"], json!([]));
    let hl = c.request(
        "textDocument/documentHighlight",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 3}}),
    );
    assert_eq!(hl["result"], json!([]));
    // Code actions are disabled together with lint.
    let ca = c.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 4}},
            "context": {"diagnostics": []}
        }),
    );
    assert_eq!(ca["result"], json!([]));

    // Formatter switches (snake_case aliases) are honoured: 8-wide tabs.
    let fmt = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri}, "options": {}}),
    );
    assert_eq!(
        fmt["result"][0]["newText"],
        "fn f(xs: Vec<str>) {\n\tlet _a: u64 = 1\n\txs.get_cloned(0)\n}\n"
    );

    c.shutdown_and_exit();
}

const LINT_DOC: &str = "fn show(xs: Vec<str>) -> u64 {\n    TYPE_ERROR\n    let UNUSED: u64 = 1\n    match xs.get_cloned(0) {\n        .Some(v) => v\n        .None => 0\n    }\n}\n";

#[test]
fn lint_diagnostics_full_lifecycle() {
    let project = TempProject::new("lintfull");
    project.write("src/main.blood", LINT_DOC);
    let uri = project.uri("src/main.blood");
    let log = project.log_env();
    let mut c = Client::with_fake(&[], &[("FAKE_BLOOD_LOG", &log)]);
    c.initialize(&project.root_uri(), Value::Null);

    // didOpen -> child diagnostic + lint findings are merged.
    c.did_open(&uri, 1, LINT_DOC);
    let pub3 = c.wait_diagnostics(&uri, |d| {
        codes(d) == vec!["needless_get_cloned", "type_mismatch", "unused_local"]
    });
    assert_eq!(pub3["params"]["version"], 1, "{pub3}");
    let opened: Vec<Value> = pub3["params"]["diagnostics"].as_array().unwrap().clone();

    let child = diag(&opened, "type_mismatch");
    assert_eq!(child["source"], "blood");
    assert_eq!(child["severity"], 1);
    assert_eq!(child["message"], "type mismatch: expected u64, found str");
    assert_eq!(
        child["range"],
        json!({"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 14}})
    );

    let cloned = diag(&opened, "needless_get_cloned");
    assert_eq!(cloned["source"], "blood-lint");
    assert_eq!(cloned["severity"], 4, "advice -> LSP Hint");
    assert_eq!(
        cloned["range"],
        json!({"start": {"line": 3, "character": 13}, "end": {"line": 3, "character": 26}})
    );
    assert_eq!(
        cloned["message"],
        "get_cloned clones the value only to match or borrow it\n\nSuggestion: use get_view(k) to borrow the value without cloning"
    );
    assert_eq!(
        cloned["data"],
        json!({"rule": "needless_get_cloned", "tier": "perf", "fixable": true, "defName": "demo.show"})
    );

    let unused = diag(&opened, "unused_local");
    assert_eq!(unused["source"], "blood-lint");
    assert_eq!(unused["severity"], 2);
    assert_eq!(
        unused["range"],
        json!({"start": {"line": 2, "character": 8}, "end": {"line": 2, "character": 14}})
    );
    assert_eq!(
        unused["message"],
        "local binding `UNUSED` is never read\n\nSuggestion: remove the binding or prefix it with `_`"
    );
    assert_eq!(unused["data"]["fixable"], false);
    assert_eq!(unused["data"]["tier"], "correctness");

    // It ran in the project root with the absolute file path.
    let text = project.wait_log("args: lint --json");
    let lint_lines = log_lines(&project, "args: lint");
    assert_eq!(lint_lines.len(), 1, "{text}");
    assert_eq!(
        lint_lines[0],
        format!(
            "args: lint --json {}",
            project
                .path("src/main.blood")
                .canonicalize()
                .unwrap()
                .display()
        )
    );

    // didChange to a dirty buffer: lint findings vanish, child diagnostics stay.
    let v2 = LINT_DOC.replace("get_cloned", "get_view");
    c.did_change(&uri, 2, &v2);
    let pub2 = c.wait_publish_version(&uri, 2, |d| {
        d.len() == 1 && codes(d) == vec!["type_mismatch"]
    });
    assert_eq!(pub2["params"]["version"], 2, "{pub2}");
    assert_eq!(pub2["params"]["diagnostics"][0]["source"], "blood");
    // No stale lint findings may come back while the buffer is dirty.
    let stale = c.try_wait_for(Duration::from_millis(250), |m| {
        m["method"] == "textDocument/publishDiagnostics"
            && m["params"]["uri"] == uri.as_str()
            && m["params"]["diagnostics"]
                .as_array()
                .map(|d| codes(d).iter().any(|x| x != "type_mismatch"))
                .unwrap_or(false)
    });
    assert!(
        stale.is_none(),
        "stale lint diagnostics on dirty buffer: {stale:?}"
    );
    // Only the didOpen lint invocation happened so far.
    assert_eq!(log_lines(&project, "args: lint").len(), 1);

    // No code actions while the buffer is dirty (there are no lint findings).
    let ca_dirty = c.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 3, "character": 13}, "end": {"line": 3, "character": 13}},
            "context": {"diagnostics": []}
        }),
    );
    assert_eq!(ca_dirty["result"], json!([]));

    // didChange to a new clean-able buffer, write it to disk, then didSave.
    let v3 = LINT_DOC.replace("UNUSED", "used_val");
    c.did_change(&uri, 3, &v3);
    c.wait_publish_version(&uri, 3, |d| {
        d.len() == 1 && codes(d) == vec!["type_mismatch"]
    });
    project.write("src/main.blood", &v3);
    c.did_save(&uri);
    let pub3 = c.wait_publish_version(&uri, 3, |d| {
        codes(d) == vec!["needless_get_cloned", "type_mismatch"]
    });
    assert_eq!(pub3["params"]["version"], 3);
    let diags3 = pub3["params"]["diagnostics"].as_array().unwrap().clone();
    assert_eq!(
        diag(&diags3, "needless_get_cloned")["range"],
        json!({"start": {"line": 3, "character": 13}, "end": {"line": 3, "character": 26}})
    );

    let lines = log_lines(&project, "args: lint --json ");
    assert_eq!(lines.len(), 2, "{:?}", project.log_text());
    assert!(lines.iter().all(|l| !l.contains("--fix")));

    // --- Code actions on the clean document. ----------------------------------
    let ctx = json!({
        "textDocument": {"uri": uri},
        "range": {"start": {"line": 3, "character": 15}, "end": {"line": 3, "character": 15}},
        "context": {"diagnostics": []}
    });
    let ca = c.request("textDocument/codeAction", ctx.clone());
    let actions = ca["result"].as_array().unwrap();
    assert_eq!(actions.len(), 2, "{ca}");
    let quick = &actions[0];
    assert_eq!(quick["kind"], "quickfix");
    assert_eq!(
        quick["title"],
        "Fix needless_get_cloned: use get_view(k) to borrow the value without cloning"
    );
    assert_eq!(quick["isPreferred"], true);
    assert_eq!(quick["diagnostics"][0]["code"], "needless_get_cloned");
    let edits = quick["edit"]["changes"][&uri].as_array().unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0]["newText"], "view");
    assert_eq!(
        edits[0]["range"],
        json!({"start": {"line": 3, "character": 17}, "end": {"line": 3, "character": 23}})
    );
    let fix_all = &actions[1];
    assert_eq!(fix_all["kind"], "source.fixAll");
    assert_eq!(fix_all["title"], "Fix 1 auto-fixable Blood lint finding");
    assert_eq!(
        fix_all["edit"]["changes"][&uri],
        quick["edit"]["changes"][&uri]
    );
    assert!(fix_all.get("diagnostics").is_none());

    // The fixer ran on its snapshot, leaving the original file untouched.
    assert_eq!(
        fs::read_to_string(project.path("src/main.blood")).unwrap(),
        v3
    );
    let fix_lines: Vec<String> = log_lines(&project, "args: lint --json --fix");
    assert_eq!(fix_lines.len(), 1, "{}", project.log_text());
    assert!(fix_lines[0].contains("blood-lsp-fix-"));
    assert!(fix_lines[0].ends_with("/src/main.blood"));
    assert!(!fix_lines[0].contains(&project.path("src/main.blood").display().to_string()));

    // Second request for the same generation is served from the cache.
    let ca2 = c.request("textDocument/codeAction", ctx.clone());
    assert_eq!(ca2["result"].as_array().unwrap().len(), 2);
    thread::sleep(Duration::from_millis(80));
    assert_eq!(
        log_lines(&project, "args: lint --json --fix").len(),
        1,
        "fix result was not cached"
    );

    // `only` filters.
    let mut only_quick = ctx.clone();
    only_quick["context"]["only"] = json!(["quickfix"]);
    let ca = c.request("textDocument/codeAction", only_quick.clone());
    let actions = ca["result"].as_array().unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["kind"], "quickfix");
    let mut only_all = ctx.clone();
    only_all["context"]["only"] = json!(["source.fixAll"]);
    let ca = c.request("textDocument/codeAction", only_all);
    let actions = ca["result"].as_array().unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["kind"], "source.fixAll");
    let mut only_other = ctx.clone();
    only_other["context"]["only"] = json!(["refactor.extract"]);
    assert_eq!(
        c.request("textDocument/codeAction", only_other)["result"],
        json!([])
    );

    // Range far from the finding: only the document-wide fix-all is offered...
    let far = json!({
        "textDocument": {"uri": uri},
        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
        "context": {"diagnostics": []}
    });
    let actions = c.request("textDocument/codeAction", far.clone())["result"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["kind"], "source.fixAll");
    // ...and `only: quickfix` there offers nothing...
    let mut far_quick = far.clone();
    far_quick["context"]["only"] = json!(["quickfix"]);
    assert_eq!(
        c.request("textDocument/codeAction", far_quick)["result"],
        json!([])
    );
    // ...but a matching diagnostic in the request context makes it relevant.
    let mut far_ctx = far;
    far_ctx["context"]["diagnostics"] = json!([{"code": "needless_get_cloned", "message": "m", "range": {"start": {"line": 3, "character": 13}, "end": {"line": 3, "character": 26}}}]);
    let actions = c.request("textDocument/codeAction", far_ctx)["result"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0]["kind"], "quickfix");

    // Malformed / unknown document code action requests.
    let bad = c.request("textDocument/codeAction", json!({"textDocument": {"uri": "file:///nope.blood"}, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}, "context": {"diagnostics": []}}));
    assert_eq!(bad["result"], json!([]));
    let empty = c.request(
        "textDocument/codeAction",
        json!({"textDocument": {"uri": uri}}),
    );
    assert!(empty["result"].is_array());

    // --- didClose clears diagnostics and drops state. -------------------------
    // Drop stale publishes queued during the earlier lifecycle steps first.
    while c
        .try_wait_for(Duration::from_millis(120), |m| {
            m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == uri.as_str()
        })
        .is_some()
    {}
    c.did_close(&uri);
    let closed = c.wait_diagnostics(&uri, |d| d.is_empty());
    assert_eq!(closed["params"]["diagnostics"], json!([]));
    let after = c.request("textDocument/codeAction", ctx);
    assert_eq!(after["result"], json!([]));
    let fmt = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri}, "options": {}}),
    );
    assert_eq!(fmt["result"], json!([]));
    // Anything still queued for this doc (e.g. the child's own clear) stays empty.
    let lingering = c.try_wait_for(Duration::from_millis(150), |m| {
        m["method"] == "textDocument/publishDiagnostics"
            && m["params"]["uri"] == uri.as_str()
            && !m["params"]["diagnostics"]
                .as_array()
                .map(|d| d.is_empty())
                .unwrap_or(false)
    });
    assert!(
        lingering.is_none(),
        "diagnostics after close: {lingering:?}"
    );

    // The whole lifecycle was forwarded to the child in order.
    let text = project.log_text();
    let order = [
        "textDocument/didOpen",
        "textDocument/didChange",
        "textDocument/didSave",
        "textDocument/didClose",
    ];
    let mut last = 0usize;
    for needle in order {
        let pos = text[last..]
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle} in order:\n{text}"))
            + last;
        last = pos;
    }

    c.shutdown_and_exit();
}

#[test]
fn open_buffer_differing_from_disk_is_not_linted_until_saved() {
    let project = TempProject::new("dirtyopen");
    let disk = "fn f() {\n    xs.get_cloned(0)\n}\n";
    project.write("src/main.blood", disk);
    let uri = project.uri("src/main.blood");
    let log = project.log_env();
    let mut c = Client::with_fake(&[], &[("FAKE_BLOOD_LOG", &log)]);
    c.initialize(&project.root_uri(), Value::Null);

    let buffer = "fn f() {\n    TYPE_ERROR\n}\n";
    c.did_open(&uri, 1, buffer);
    let pub1 = c.wait_diagnostics(&uri, |d| codes(d) == vec!["type_mismatch"]);
    assert_eq!(pub1["params"]["version"], 1);
    // Nothing else arrives: no lint finding from the stale disk content.
    let extra = c.try_wait_for(Duration::from_millis(300), |m| {
        m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == uri.as_str()
    });
    assert!(extra.is_none(), "unexpected publish: {extra:?}");
    assert!(
        log_lines(&project, "args: lint").is_empty(),
        "{}",
        project.log_text()
    );

    // Saving the buffer makes it eligible again.
    project.write("src/main.blood", buffer);
    c.did_save(&uri);
    let saved = c.wait_diagnostics(&uri, |d| d.len() == 1);
    assert_eq!(
        codes(saved["params"]["diagnostics"].as_array().unwrap()),
        vec!["type_mismatch"]
    );
    assert_eq!(log_lines(&project, "args: lint").len(), 1);
    c.shutdown_and_exit();
}

#[test]
fn run_on_change_relints_after_debounce_when_buffer_matches_disk() {
    let project = TempProject::new("onchange");
    let disk = "fn f() {\n    xs.get_cloned(0)\n}\n";
    project.write("src/main.blood", disk);
    let uri = project.uri("src/main.blood");
    let log = project.log_env();
    let mut c = Client::with_fake(&[], &[("FAKE_BLOOD_LOG", &log)]);
    c.initialize(
        &project.root_uri(),
        json!({"lint": {"runOnChange": true, "debounceMs": 60}}),
    );

    c.did_open(&uri, 1, disk);
    c.wait_diagnostics(&uri, |d| codes(d) == vec!["needless_get_cloned"]);
    assert_eq!(log_lines(&project, "args: lint").len(), 1);

    // Dirty edits never trigger lint (the file on disk is stale).
    let dirty_a = disk.replace("get_cloned", "get_view");
    let dirty_b = disk.replace("get_cloned", "get_cloned(1); x");
    c.did_change(&uri, 2, &dirty_a);
    c.did_change(&uri, 3, &dirty_b);
    c.wait_publish_version(&uri, 3, |d| d.is_empty());
    thread::sleep(Duration::from_millis(200));
    assert_eq!(
        log_lines(&project, "args: lint").len(),
        1,
        "dirty buffers must not be linted: {}",
        project.log_text()
    );

    // Undo back to the saved content: after the debounce, lint runs again and
    // the diagnostics carry the latest version.
    c.did_change(&uri, 4, disk);
    let pub4 = c.wait_publish_version(&uri, 4, |d| codes(d) == vec!["needless_get_cloned"]);
    assert_eq!(pub4["params"]["version"], 4, "{pub4}");
    assert_eq!(log_lines(&project, "args: lint").len(), 2);
    // Debounced: no further runs pile up.
    thread::sleep(Duration::from_millis(200));
    assert_eq!(log_lines(&project, "args: lint").len(), 2);

    c.shutdown_and_exit();
}

#[test]
fn two_documents_have_independent_diagnostics_and_utf16_ranges() {
    let project = TempProject::new("two");
    let a_text = "// ğüş😀\nlet UNUSED: u64 = 1\n";
    let b_text = "fn g(xs: Vec<str>) {\n    xs.get_cloned(0)\n}\n";
    project.write("src/a.blood", a_text);
    project.write("src/b.blood", b_text);
    let a = project.uri("src/a.blood");
    let b = project.uri("src/b.blood");
    let log = project.log_env();
    let mut c = Client::with_fake(&[], &[("FAKE_BLOOD_LOG", &log)]);
    c.initialize(&project.root_uri(), Value::Null);

    c.did_open(&a, 1, a_text);
    c.did_open(&b, 1, b_text);
    let pa = c.wait_diagnostics(&a, |d| codes(d) == vec!["unused_local"]);
    let pb = c.wait_diagnostics(&b, |d| codes(d) == vec!["needless_get_cloned"]);
    // UTF-16: the emoji comment is on line 0; line 1 is plain ASCII.
    assert_eq!(
        diag(
            pa["params"]["diagnostics"].as_array().unwrap(),
            "unused_local"
        )["range"],
        json!({"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 10}})
    );
    assert_eq!(
        diag(
            pb["params"]["diagnostics"].as_array().unwrap(),
            "needless_get_cloned"
        )["range"],
        json!({"start": {"line": 1, "character": 7}, "end": {"line": 1, "character": 20}})
    );

    // Drain the earlier publish of `a` (the child's empty diagnostics that
    // preceded the lint result) so the post-close assertion is meaningful.
    while c
        .try_wait_for(Duration::from_millis(120), |m| {
            m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == a.as_str()
        })
        .is_some()
    {}

    // Closing `a` clears only `a`; `b` keeps its findings (and code actions).
    c.did_close(&a);
    let cleared = c.wait_diagnostics(&a, |d| d.is_empty());
    assert_eq!(cleared["params"]["diagnostics"], json!([]));
    let ca = c.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": b},
            "range": {"start": {"line": 1, "character": 7}, "end": {"line": 1, "character": 7}},
            "context": {"diagnostics": []}
        }),
    );
    let actions = ca["result"].as_array().unwrap();
    assert_eq!(actions.len(), 2, "{ca}");
    assert_eq!(actions[0]["edit"]["changes"][&b][0]["newText"], "view");

    // Reopening `a` with different content (same as disk -> clean) lints again.
    c.did_open(&a, 2, a_text);
    let pa2 = c.wait_diagnostics(&a, |d| codes(d) == vec!["unused_local"]);
    assert_eq!(pa2["params"]["version"], 2);

    c.shutdown_and_exit();
}

#[test]
fn settings_and_workspace_folders_select_child_binary_and_cwd() {
    let project = TempProject::new("settings");
    project.write("src/main.blood", "fn f(){\nlet x=1\n}\n");
    let uri = project.uri("src/main.blood");
    let log = project.log_env();

    // No --blood flag: the path comes from initializationOptions.bloodPath,
    // and the root from workspaceFolders (rootUri is null).
    let mut c = Client::spawn(&[], &[("FAKE_BLOOD_LOG", &log), ("BLOOD_BIN", "")]);
    let resp = c.request(
        "initialize",
        json!({
            "processId": null,
            "rootUri": null,
            "workspaceFolders": [{"uri": project.root_uri(), "name": "settings"}],
            "capabilities": {},
            "initializationOptions": {"bloodPath": fake_blood_bin(), "formatter": {"indentWidth": 3}}
        }),
    );
    let caps = &resp["result"]["capabilities"];
    assert_eq!(
        caps["hoverProvider"], true,
        "child should be started from bloodPath: {resp}"
    );
    c.notify("initialized", json!({}));
    let text = project.wait_log("lsp cwd:");
    let logged_cwd = text
        .lines()
        .find_map(|l| l.strip_prefix("lsp cwd: "))
        .unwrap();
    assert_eq!(
        fs::canonicalize(logged_cwd).unwrap(),
        fs::canonicalize(&project.dir).unwrap()
    );

    c.did_open(&uri, 1, "fn f(){\nlet x=1\n}\n");
    let fmt = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": uri}, "options": {"tabSize": 8, "insertSpaces": true}}),
    );
    assert_eq!(fmt["result"][0]["newText"], "fn f() {\n   let x = 1\n}\n");
    c.shutdown_and_exit();

    // The `--blood` flag beats initializationOptions.bloodPath.
    let mut c = Client::with_fake(
        &[],
        &[
            ("FAKE_BLOOD_LOG", &log),
            ("BLOOD_BIN", "/nonexistent/from-env"),
        ],
    );
    let resp = c.initialize(
        &project.root_uri(),
        json!({"bloodPath": "/nonexistent/from-settings"}),
    );
    assert_eq!(
        resp["result"]["capabilities"]["hoverProvider"], true,
        "{resp}"
    );
    let hover = c.request(
        "textDocument/hover",
        json!({"textDocument": {"uri": uri}, "position": {"line": 0, "character": 0}}),
    );
    assert!(hover["result"]["contents"]["value"]
        .as_str()
        .unwrap()
        .contains("fake hover"));
    c.shutdown_and_exit();
}

#[test]
fn lint_command_failures_and_check_failures_are_tolerated() {
    let project = TempProject::new("lintfail");
    let text = "fn f() {\n    xs.get_cloned(0)\n}\n";
    project.write("src/main.blood", text);
    let uri = project.uri("src/main.blood");
    let log = project.log_env();
    let mut c = Client::with_fake(
        &[],
        &[("FAKE_BLOOD_LOG", &log), ("FAKE_BLOOD_LINT_FAIL", "1")],
    );
    c.initialize(&project.root_uri(), Value::Null);
    c.did_open(&uri, 1, text);
    // Child diagnostics (empty) still arrive; the lint failure publishes nothing bad.
    let pub1 = c.wait_diagnostics(&uri, |d| d.is_empty());
    assert_eq!(pub1["params"]["version"], 1);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(log_lines(&project, "args: lint").len(), 1);
    // Formatting and completion still work.
    let comp = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": {"line": 1, "character": 9}}),
    );
    assert!(comp["result"]["items"].is_array());
    c.shutdown_and_exit();

    // `blood lint --json` printing a query-v2 check object (no `findings`) is
    // treated as zero findings rather than an error.
    let project = TempProject::new("lintcheck");
    let text = "fn f() {\n    CHECK_FAIL\n}\n";
    project.write("src/main.blood", text);
    let uri = project.uri("src/main.blood");
    let log = project.log_env();
    let mut c = Client::with_fake(&[], &[("FAKE_BLOOD_LOG", &log)]);
    c.initialize(&project.root_uri(), Value::Null);
    c.did_open(&uri, 1, text);
    let pub1 = c.wait_diagnostics(&uri, |d| d.is_empty());
    assert_eq!(pub1["params"]["version"], 1);
    thread::sleep(Duration::from_millis(150));
    assert_eq!(log_lines(&project, "args: lint").len(), 1);
    // No lint diagnostic was published (an empty merged list is fine too).
    let bad = c.try_wait_for(Duration::from_millis(100), |m| {
        m["method"] == "textDocument/publishDiagnostics"
            && m["params"]["diagnostics"]
                .as_array()
                .map(|d| !d.is_empty())
                .unwrap_or(false)
    });
    assert!(bad.is_none(), "{bad:?}");
    c.shutdown_and_exit();
}

#[test]
fn slow_lint_results_are_discarded_when_a_newer_edit_or_save_arrives() {
    let project = TempProject::new("slowlint");
    let disk = "fn f() {\n    xs.get_cloned(0)\n}\n";
    project.write("src/main.blood", disk);
    let uri = project.uri("src/main.blood");
    let log = project.log_env();
    let mut c = Client::with_fake(
        &[],
        &[
            ("FAKE_BLOOD_LOG", &log),
            ("FAKE_BLOOD_LINT_DELAY_MS", "250"),
        ],
    );
    c.initialize(&project.root_uri(), Value::Null);
    c.did_open(&uri, 1, disk);
    // Edit + save before the didOpen lint job finishes.
    thread::sleep(Duration::from_millis(60));
    let v2 = disk.replace("get_cloned", "get_view");
    project.write("src/main.blood", &v2);
    c.did_change(&uri, 2, &v2);
    c.did_save(&uri);
    // Only the fresh save result may be published: lint-free, version 2.
    let mut seen_bad = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(900);
    while let Some(m) = c.try_wait_for(deadline.saturating_duration_since(Instant::now()), |m| {
        m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == uri.as_str()
    }) {
        let has_lint = m["params"]["diagnostics"]
            .as_array()
            .map(|d| d.iter().any(|x| x["source"] == "blood-lint"))
            .unwrap_or(false);
        if has_lint {
            seen_bad.push(m);
        }
    }
    assert!(
        seen_bad.is_empty(),
        "stale lint findings were published: {seen_bad:?}"
    );
    // Two lint runs happened (didOpen + didSave); the older one was discarded.
    assert_eq!(log_lines(&project, "args: lint").len(), 2);
    c.shutdown_and_exit();
}

// ---------------------------------------------------------------------------
// CLI behaviour
// ---------------------------------------------------------------------------

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(blood_lsp_bin())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run blood-lsp")
}

#[test]
fn cli_flags_and_exit_behaviour() {
    let v = run_cli(&["--version"]);
    assert!(v.status.success());
    assert_eq!(
        String::from_utf8_lossy(&v.stdout),
        format!("blood-lsp {}\n", env!("CARGO_PKG_VERSION"))
    );
    let v = run_cli(&["-V"]);
    assert_eq!(
        String::from_utf8_lossy(&v.stdout),
        format!("blood-lsp {}\n", env!("CARGO_PKG_VERSION"))
    );

    for flag in ["--help", "-h"] {
        let h = run_cli(&[flag]);
        assert!(h.status.success());
        let out = String::from_utf8_lossy(&h.stdout);
        for needle in [
            "USAGE",
            "--blood",
            "--no-child",
            "--stdio",
            "--version",
            "--help",
            "BLOOD_BIN",
            "blood-lsp",
        ] {
            assert!(out.contains(needle), "help missing {needle}: {out}");
        }
    }

    let bad = run_cli(&["--nope"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unknown argument `--nope`"));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("USAGE"));

    let missing = run_cli(&["--blood"]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--blood requires a path"));

    // `--blood=PATH` form is accepted (version short-circuits before spawning).
    let eq = run_cli(&["--blood=/nonexistent/blood", "--version"]);
    assert!(eq.status.success());

    // With stdin closed, the server exits cleanly with or without flags.
    for args in [
        &[][..],
        &["--stdio", "--no-child"][..],
        &["--blood=/nonexistent/blood"][..],
    ] {
        let out = run_cli(args);
        assert!(out.status.success(), "{args:?} -> {:?}", out.status);
    }

    // Spawning with an open stdin and closing it also exits 0 without `exit`.
    let mut child = Command::new(blood_lsp_bin())
        .args(["--no-child"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    drop(child.stdin.take());
    let status = wait_child(&mut child, TIMEOUT);
    assert!(status.success(), "{status:?}");
}

#[test]
fn shutdown_without_exit_keeps_running_until_stdin_closes() {
    let project = TempProject::new("shutdown");
    project.write("src/main.blood", "fn f() {}\n");
    let mut c = Client::with_fake(&[], &[]);
    c.initialize(&project.root_uri(), Value::Null);
    let resp = c.request("shutdown", Value::Null);
    assert_eq!(resp["result"], Value::Null);
    // After shutdown but before exit the process is still alive and responsive.
    let fmt = c.request(
        "textDocument/formatting",
        json!({"textDocument": {"uri": project.uri("src/main.blood")}, "options": {}}),
    );
    assert_eq!(fmt["result"], json!([]));
    assert!(c.child.try_wait().unwrap().is_none());
    c.notify("exit", Value::Null);
    c.stdin.take();
    assert!(wait_child(&mut c.child, TIMEOUT).success());
}

/// Opt-in integration gate: requires an installed Blood toolchain on PATH.
#[test]
#[ignore = "requires real blood toolchain"]
fn real_blood_hover_and_definition() {
    let project = TempProject::new("real_probe");
    let source = "pub fn answer() -> u64 {\n    42\n}\npub fn main() -> u8 {\n    let n = answer()\n    0\n}\n";
    project.write("src/main.blood", source);
    let mut c = Client::spawn(&["--blood", "blood"], &[]);
    let init = c.initialize(&project.root_uri(), json!({"lint": {"enabled": false}}));
    assert!(init.get("error").is_none(), "{init}");
    let uri = project.uri("src/main.blood");
    c.did_open(&uri, 1, source);
    let params = json!({"textDocument": {"uri": uri}, "position": {"line": 4, "character": 14}});
    let hover = c.request("textDocument/hover", params.clone());
    assert!(!hover["result"].is_null(), "{hover}");
    let definition = c.request("textDocument/definition", params);
    assert!(!definition["result"].is_null(), "{definition}");
    if let Some(locations) = definition["result"].as_array() {
        assert!(!locations.is_empty(), "{definition}");
    }
    c.shutdown_and_exit();
}

#[test]
#[ignore = "requires real blood toolchain"]
fn real_blood_lint_fix_round_trip() {
    let project = TempProject::new("real_lint_probe");
    let source = "namespace real_lint_probe\n\npub fn first_length(values: Vec<str>) -> u64 {\n    match values.get_cloned(0) {\n        .Some(value) => value.len()\n        .None => 0\n    }\n}\n";
    let file = project.write("src/main.blood", source);
    let mut c = Client::spawn(&["--blood", "blood"], &[]);
    c.initialize(
        &project.root_uri(),
        json!({"lint": {"enable": true, "debounceMs": 0}}),
    );
    let uri = project.uri("src/main.blood");
    c.did_open(&uri, 1, source);
    let diagnostics = c.wait_diagnostics(&uri, |ds| {
        codes(ds).contains(&"needless_get_cloned".to_string())
    });
    let response = c.request("textDocument/codeAction", json!({
        "textDocument": {"uri": uri},
        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 6, "character": 0}},
        "context": {"diagnostics": diagnostics["params"]["diagnostics"], "only": ["source.fixAll"]}
    }));
    let actions = response["result"].as_array().expect("code actions");
    assert!(!actions.is_empty(), "{response}");
    assert!(
        actions[0]["edit"].to_string().contains("view"),
        "{response}"
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        source,
        "fix must leave original bytes untouched"
    );
    c.shutdown_and_exit();
}

#[test]
fn missing_blood_shows_install_guidance_after_initialize() {
    let project = TempProject::new("missing_blood_warning");
    let missing = project.path("missing-blood");
    let mut c = Client::spawn(&["--blood", missing.to_str().unwrap()], &[]);
    let init = c.initialize(&project.root_uri(), json!({}));
    assert_eq!(
        init["result"]["capabilities"]["documentFormattingProvider"],
        true
    );
    let warning = c.wait_method("window/showMessage");
    assert_eq!(warning["params"]["type"], 2);
    let message = warning["params"]["message"].as_str().unwrap();
    assert!(message.contains("https://github.com/anomalyco/blood#get-started"));
    assert!(message.contains("bloodPath"));
    assert!(message.contains("PATH"));
    c.shutdown_and_exit();
}

#[test]
fn slow_fixes_do_not_block_requests_or_overwrite_saves() {
    for scenario in ["cancel", "save", "reopen", "timeout", "shutdown"] {
        let project = TempProject::new(scenario);
        let text = "pub fn f() {\n    xs.get_cloned(0)\n}\n";
        let file = project.write("src/main.blood", text);
        let uri = project.uri("src/main.blood");
        let gate = project.path("release-fix");
        let log = project.log_env();
        let mut c = Client::with_fake(
            &[],
            &[
                ("FAKE_BLOOD_LOG", &log),
                ("FAKE_BLOOD_FIX_GATE", gate.to_str().unwrap()),
            ],
        );
        c.initialize(
            &project.root_uri(),
            json!({"lint": {"timeoutMs": if scenario == "timeout" { 500 } else { 10000 }}}),
        );
        c.did_open(&uri, 1, text);
        c.wait_diagnostics(&uri, |d| codes(d).contains(&"needless_get_cloned".into()));
        let params = json!({"textDocument": {"uri": uri}, "range": {
            "start": {"line": 1, "character": 5}, "end": {"line": 1, "character": 5}
        }, "context": {"diagnostics": [], "only": ["source.fixAll"]}});
        let fix_id = c.start_request("textDocument/codeAction", params.clone());
        project.wait_log("fix started");
        let completion = c.request(
            "textDocument/completion",
            json!({
                "textDocument": {"uri": uri}, "position": {"line": 1, "character": 6}
            }),
        );
        assert!(completion["result"]["items"].is_array());
        assert!(
            !c.backlog.iter().any(|m| m.get("id") == Some(&fix_id)),
            "completion must respond while the fixer is still blocked"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
        match scenario {
            "cancel" => {
                c.notify("$/cancelRequest", json!({"id": fix_id}));
                assert_eq!(c.response(&fix_id)["error"]["code"], -32800);
                assert!(!gate.exists());
                fs::write(&gate, "release").unwrap();
                assert!(!c.request("textDocument/codeAction", params)["result"]
                    .as_array()
                    .unwrap()
                    .is_empty());
            }
            "save" => {
                let saved = "pub fn f() {\n    // saved while fixer was running\n}\n";
                fs::write(&file, saved).unwrap();
                c.did_change(&uri, 2, saved);
                c.did_save(&uri);
                fs::write(&gate, "release").unwrap();
                assert_eq!(c.response(&fix_id)["error"]["code"], -32801);
                assert_eq!(fs::read_to_string(&file).unwrap(), saved);
            }
            "reopen" => {
                c.notify(
                    "textDocument/didClose",
                    json!({"textDocument": {"uri": uri}}),
                );
                c.did_open(&uri, 1, text);
                fs::write(&gate, "release").unwrap();
                assert_eq!(c.response(&fix_id)["error"]["code"], -32801);
            }
            "timeout" => {
                let response = c.response(&fix_id);
                assert_eq!(response["result"], json!([]));
                assert!(!gate.exists());
                assert_eq!(fs::read_to_string(&file).unwrap(), text);
                fs::write(&gate, "release").unwrap();
                assert!(!c.request("textDocument/codeAction", params)["result"]
                    .as_array()
                    .unwrap()
                    .is_empty());
            }
            "shutdown" => {
                let start = Instant::now();
                c.shutdown_and_exit();
                assert!(start.elapsed() < Duration::from_secs(3));
                assert_eq!(fs::read_to_string(&file).unwrap(), text);
                continue;
            }
            _ => unreachable!(),
        }
        c.shutdown_and_exit();
    }
}

#[test]
fn typed_member_completion_uses_current_buffer_and_utf16_ranges() {
    let project = TempProject::new("members");
    let uri = project.uri("src/main.blood");
    let mut c = Client::spawn(&["--no-child"], &[]);
    c.initialize(&project.root_uri(), json!({"lint": {"enable": false}}));
    let source = "pub struct Point {\n pub x: i64\n pub y: i64\n}\npub fn f(p: Point) {\n consume(\"😀\", p.x)\n}\n";
    c.did_open(&uri, 1, source);
    let params = json!({"textDocument": {"uri": uri}, "position": {"line": 5, "character": 18}});
    let reply = c.request("textDocument/completion", params.clone());
    let items = reply["result"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{reply}");
    assert_eq!(items[0]["label"], "x");
    assert_eq!(items[0]["detail"], "Point.x: i64");
    assert_eq!(
        items[0]["textEdit"]["range"],
        json!({"start": {"line": 5, "character": 17}, "end": {"line": 5, "character": 18}})
    );
    c.did_change(&uri, 2, &source.replace("p: Point", "p: Unknown"));
    assert_eq!(
        c.request("textDocument/completion", params)["result"]["items"],
        json!([])
    );
    c.shutdown_and_exit();
}

#[test]
fn fix_queue_is_bounded_and_versioned_edits_are_negotiated() {
    let project = TempProject::new("fixqueue");
    let text = "pub fn f() {\n    xs.get_cloned(0)\n}\n";
    project.write("src/main.blood", text);
    let uri = project.uri("src/main.blood");
    let gate = project.path("release-fix");
    let log = project.log_env();
    let mut c = Client::with_fake(
        &[],
        &[
            ("FAKE_BLOOD_LOG", &log),
            ("FAKE_BLOOD_FIX_GATE", gate.to_str().unwrap()),
        ],
    );
    c.request(
        "initialize",
        json!({
            "rootUri": project.root_uri(),
            "capabilities": {"workspace": {"workspaceEdit": {"documentChanges": true}}}
        }),
    );
    c.notify("initialized", json!({}));
    c.did_open(&uri, 7, text);
    c.wait_diagnostics(&uri, |d| codes(d).contains(&"needless_get_cloned".into()));
    let params = json!({"textDocument": {"uri": uri}, "context": {"only": ["source.fixAll"]}});
    let first = c.start_request("textDocument/codeAction", params.clone());
    project.wait_log("fix started");
    let ids: Vec<Value> = (0..20)
        .map(|_| c.start_request("textDocument/codeAction", params.clone()))
        .collect();
    // The active worker is blocked at the gate: exactly 16 requests can queue.
    for id in &ids[16..] {
        assert_eq!(c.response(id)["error"]["code"], -32802);
    }
    fs::write(&gate, "release").unwrap();
    for id in std::iter::once(&first).chain(ids[..16].iter()) {
        let response = c.response(id);
        let edit = &response["result"][0]["edit"];
        assert!(edit.get("changes").is_none(), "{response}");
        assert_eq!(
            edit["documentChanges"][0]["textDocument"],
            json!({"uri": uri, "version": 7})
        );
        assert_eq!(edit["documentChanges"][0]["edits"][0]["newText"], "view");
    }
    assert_eq!(log_lines(&project, "args: lint --json --fix").len(), 1);
    c.shutdown_and_exit();
}

#[test]
fn timed_out_lint_releases_worker_for_next_document() {
    let project = TempProject::new("linttimeout");
    let text = "pub fn f() { xs.get_cloned(0) }\n";
    project.write("src/a.blood", text);
    project.write("src/b.blood", text);
    let a = project.uri("src/a.blood");
    let b = project.uri("src/b.blood");
    let log = project.log_env();
    let mut c = Client::with_fake(
        &[],
        &[
            ("FAKE_BLOOD_LOG", &log),
            ("FAKE_BLOOD_LINT_DELAY_MS", "30000"),
        ],
    );
    c.initialize(&project.root_uri(), json!({"lint": {"timeoutMs": 100}}));
    c.did_open(&a, 1, text);
    project.wait_log("args: lint --json");
    c.did_open(&b, 1, text);
    // Seeing b's invocation proves a's 30-second command was stopped.
    let deadline = Instant::now() + Duration::from_secs(3);
    while log_lines(&project, "args: lint --json").len() < 2 {
        assert!(Instant::now() < deadline, "lint worker remained stuck");
        thread::sleep(Duration::from_millis(10));
    }
    c.shutdown_and_exit();
}

#[test]
fn std_path_completion_segment_hover_and_stub_definition() {
    let project = TempProject::new("stdsym");
    let source = concat!(
        "namespace blood_demo\n\n",
        "pub fn read_limit() -> u64 needs { std.sys.Fs } {\n",
        "    let text = std.sys.Fs.read_text(\"limit.txt\") ?? \"10\"\n",
        "    std.\n",
        "    std.sys.\n",
        "    std.sys.Fs.\n",
        "}\n"
    );
    project.write("src/services.blood", source);
    let uri = project.uri("src/services.blood");
    let log = project.log_env();

    let mut c = Client::with_fake(
        &[],
        &[
            ("FAKE_BLOOD_LOG", &log),
            ("FAKE_BLOOD_SYMBOLS", "1"),
            ("FAKE_BLOOD_NULL_DEF", "1"),
        ],
    );
    c.initialize(&project.root_uri(), json!({"lint": {"enable": false}}));
    c.did_open(&uri, 1, source);
    // Wait for background `blood map` indexing to populate the stdlib index.
    project.wait_log("args: map --read-only-store --json --sig --docs std.*");
    let deadline = Instant::now() + Duration::from_secs(5);
    let std_labels = loop {
        let resp = c.request(
            "textDocument/completion",
            json!({"textDocument": {"uri": uri}, "position": {"line": 4, "character": 8}}),
        );
        let labels: Vec<String> = resp["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["label"].as_str().map(str::to_string))
            .collect();
        if !labels.is_empty() {
            break labels;
        }
        assert!(Instant::now() < deadline, "std completion stayed empty");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(std_labels.contains(&"sys".to_string()), "{std_labels:?}");
    assert!(std_labels.contains(&"num".to_string()), "{std_labels:?}");

    // `std.sys.` completes `Fs` and `MemFs`.
    let sys_resp = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": {"line": 5, "character": 12}}),
    );
    let sys_labels: Vec<&str> = sys_resp["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert_eq!(sys_labels, vec!["Fs", "MemFs"]);

    // `std.sys.Fs.` triggers on-demand `blood show` once and returns service operations + fns.
    let fs_resp = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": {"line": 6, "character": 15}}),
    );
    let fs_labels: Vec<&str> = fs_resp["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert!(fs_labels.contains(&"read_text"), "{fs_labels:?}");
    assert!(fs_labels.contains(&"copy_file"), "{fs_labels:?}");
    assert!(!fs_labels.contains(&"read_prealloc_fd"), "{fs_labels:?}");

    // Hover resolves `std`, `sys`, `Fs`, and `read_text` separately with exact ranges.
    let hover_at = |c: &mut Client, ch: u32| -> Value {
        c.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": uri}, "position": {"line": 3, "character": ch}}),
        )["result"]
            .clone()
    };
    let h_std = hover_at(&mut c, 16);
    assert!(
        h_std["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("namespace std"),
        "{h_std}"
    );
    assert_eq!(h_std["range"]["start"]["character"], 15);
    assert_eq!(h_std["range"]["end"]["character"], 18);

    let h_sys = hover_at(&mut c, 20);
    assert!(
        h_sys["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("namespace std.sys"),
        "{h_sys}"
    );
    assert_eq!(h_sys["range"]["start"]["character"], 19);
    assert_eq!(h_sys["range"]["end"]["character"], 22);

    let h_fs = hover_at(&mut c, 24);
    assert!(
        h_fs["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("shareable service std.sys.Fs"),
        "{h_fs}"
    );
    assert_eq!(h_fs["range"]["start"]["character"], 23);
    assert_eq!(h_fs["range"]["end"]["character"], 25);

    let h_read = hover_at(&mut c, 28);
    assert!(
        h_read["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("fn std.sys.Fs.read_text"),
        "{h_read}"
    );
    assert_eq!(h_read["range"]["start"]["character"], 26);
    assert_eq!(h_read["range"]["end"]["character"], 35);

    // Go-to-definition falls back to generated read-only stdlib stubs when child returns null.
    let def_read = c.request(
        "textDocument/definition",
        json!({"textDocument": {"uri": uri}, "position": {"line": 3, "character": 28}}),
    )["result"]
        .clone();
    let stub_uri = def_read["uri"].as_str().expect("stub uri");
    assert!(stub_uri.ends_with("std/sys/fs.blood"), "{def_read}");
    let stub_path = stub_uri.strip_prefix("file://").unwrap();
    let stub_text = fs::read_to_string(stub_path).unwrap();
    let target_line = def_read["range"]["start"]["line"].as_u64().unwrap() as usize;
    assert!(
        stub_text
            .lines()
            .nth(target_line)
            .unwrap()
            .contains("fn read_text"),
        "{stub_text}"
    );

    // Opening the generated stub file does not forward didOpen to the child compiler.
    c.did_open(stub_uri, 1, &stub_text);
    // `blood show` for `std.sys.Fs` was cached and only executed once across completion/hover/def.
    assert_eq!(
        log_lines(
            &project,
            "args: show --read-only-store --json --docs std.sys.Fs"
        )
        .len(),
        1
    );
    assert!(
        !project.log_text().contains(stub_uri),
        "stub URI must not be forwarded to child blood lsp"
    );

    c.shutdown_and_exit();
}

#[test]
#[ignore = "requires real blood toolchain"]
fn real_blood_std_completion_segment_hover_and_definition() {
    let demo_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../demo")
        .canonicalize()
        .expect("demo dir");
    let services = demo_dir.join("src/services.blood");
    let disk_source = fs::read_to_string(&services).unwrap();
    let uri = format!("file://{}", services.display());
    let root_uri = format!("file://{}", demo_dir.display());

    let mut c = Client::spawn(&["--blood", "blood"], &[]);
    c.initialize(&root_uri, json!({"lint": {"enable": false}}));
    c.did_open(&uri, 1, &disk_source);

    // Wait for background std index to load, then check `std.`, `std.sys.`, `std.sys.Fs.` completions.
    let edited =
        format!("{disk_source}\nfn probe() {{\n    std.\n    std.sys.\n    std.sys.Fs.\n}}\n");
    c.did_change(&uri, 2, &edited);
    let base_line = disk_source.lines().count() as u32 + 1;
    let deadline = Instant::now() + Duration::from_secs(10);
    let std_labels = loop {
        let resp = c.request(
            "textDocument/completion",
            json!({"textDocument": {"uri": uri}, "position": {"line": base_line + 1, "character": 8}}),
        );
        let labels: Vec<String> = resp["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["label"].as_str().map(str::to_string))
            .collect();
        if !labels.is_empty() {
            break labels;
        }
        assert!(
            Instant::now() < deadline,
            "real std completion stayed empty"
        );
        thread::sleep(Duration::from_millis(50));
    };
    assert!(std_labels.contains(&"sys".to_string()), "{std_labels:?}");
    assert!(std_labels.contains(&"num".to_string()), "{std_labels:?}");

    let sys_resp = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": {"line": base_line + 2, "character": 12}}),
    );
    let sys_labels: Vec<&str> = sys_resp["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert!(sys_labels.contains(&"Fs"), "{sys_labels:?}");
    assert!(sys_labels.contains(&"MemFs"), "{sys_labels:?}");

    let fs_resp = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": uri}, "position": {"line": base_line + 3, "character": 15}}),
    );
    let fs_labels: Vec<&str> = fs_resp["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert!(fs_labels.contains(&"read_text"), "{fs_labels:?}");

    // Restore original clean document and test per-segment hover + definition on line 3.
    c.did_change(&uri, 3, &disk_source);
    for (col, needle) in [
        (16, "namespace std"),
        (20, "namespace std.sys"),
        (24, "shareable service std.sys.Fs"),
        (28, "fn std.sys.Fs.read_text"),
    ] {
        let hover = c.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": uri}, "position": {"line": 3, "character": col}}),
        );
        let value = hover["result"]["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("empty hover at col {col}: {hover}"));
        assert!(
            value.contains(needle),
            "col {col}: expected {needle:?} in:\n{value}"
        );

        let def = c.request(
            "textDocument/definition",
            json!({"textDocument": {"uri": uri}, "position": {"line": 3, "character": col}}),
        );
        assert!(
            def["result"]["uri"].as_str().is_some(),
            "col {col}: expected definition location, got {def}"
        );
    }

    c.shutdown_and_exit();
}

#[test]
#[ignore = "requires real blood toolchain"]
fn real_blood_compiler_quick_fixes_work_on_unsaved_buffers() {
    let demo_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../demo")
        .canonicalize()
        .expect("demo dir");
    let services = demo_dir.join("src/services.blood");
    let uri = format!("file://{}", services.display());
    let root_uri = format!("file://{}", demo_dir.display());

    let mut c = Client::spawn(&["--blood", "blood"], &[]);
    c.initialize(&root_uri, json!({"lint": {"enable": false}}));

    // 1. Missing `needs { std.sys.Fs }` -> instant quick fix inserts it.
    let s1 = "namespace blood_demo\n\npub fn read_limit() -> u64 {\n    let text = std.sys.Fs.read_text(\"limit.txt\") ?? \"10\"\n    std.num.parse_u64(text.trim()) ?? 10\n}\n";
    c.did_open(&uri, 1, s1);
    let d1 = c.wait_diagnostics(&uri, |ds| codes(ds).contains(&"service_wiring".into()));
    let a1 = c.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 3, "character": 20}, "end": {"line": 3, "character": 20}},
            "context": {"diagnostics": d1["params"]["diagnostics"]}
        }),
    );
    let list1 = a1["result"].as_array().unwrap();
    assert!(!list1.is_empty(), "{a1}");
    assert!(
        list1[0]["title"]
            .as_str()
            .unwrap()
            .contains("needs { std.sys.Fs }"),
        "{a1}"
    );
    assert_eq!(
        list1[0]["edit"]["changes"][&uri][0]["newText"],
        " needs { std.sys.Fs }"
    );

    // 2. Missing `fails { std.sys.IoError }` -> instant quick fix inserts it.
    let s2 = "namespace blood_demo\n\npub fn read_limit() -> str needs { std.sys.Fs } {\n    std.sys.Fs.read_text(\"limit.txt\")?\n}\n";
    c.did_change(&uri, 2, s2);
    let d2 = c.wait_publish_version(&uri, 2, |ds| {
        codes(ds).contains(&"unhandled_failure".into())
    });
    let a2 = c.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 3, "character": 10}, "end": {"line": 3, "character": 10}},
            "context": {"diagnostics": d2["params"]["diagnostics"]}
        }),
    );
    let list2 = a2["result"].as_array().unwrap();
    assert!(!list2.is_empty(), "{a2}");
    assert!(
        list2[0]["title"]
            .as_str()
            .unwrap()
            .contains("fails { std.sys.IoError }"),
        "{a2}"
    );

    // 3. `let mut` -> instant quick fix removes `mut `.
    let s3 = "namespace blood_demo\n\npub fn read_limit() -> u64 {\n    let mut x: u64 = 1\n    x += 1\n    x\n}\n";
    c.did_change(&uri, 3, s3);
    let d3 = c.wait_publish_version(&uri, 3, |ds| codes(ds).contains(&"old_syntax".into()));
    let a3 = c.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 3, "character": 9}, "end": {"line": 3, "character": 9}},
            "context": {"diagnostics": d3["params"]["diagnostics"]}
        }),
    );
    let list3 = a3["result"].as_array().unwrap();
    assert!(!list3.is_empty(), "{a3}");
    assert_eq!(list3[0]["edit"]["changes"][&uri][0]["newText"], "");

    // 4. `convention_mismatch` -> instant quick fix inserts `mut `.
    let s4 = "namespace blood_demo\n\npub fn bump(mut x: u64) { x += 1 }\npub fn read_limit() -> u64 {\n    let v: u64 = 1\n    bump(v)\n    v\n}\n";
    c.did_change(&uri, 4, s4);
    let d4 = c.wait_publish_version(&uri, 4, |ds| {
        codes(ds).contains(&"convention_mismatch".into())
    });
    let a4 = c.request(
        "textDocument/codeAction",
        json!({
            "textDocument": {"uri": uri},
            "range": {"start": {"line": 5, "character": 9}, "end": {"line": 5, "character": 9}},
            "context": {"diagnostics": d4["params"]["diagnostics"]}
        }),
    );
    let list4 = a4["result"].as_array().unwrap();
    assert!(!list4.is_empty(), "{a4}");
    assert_eq!(list4[0]["edit"]["changes"][&uri][0]["newText"], "mut ");

    c.shutdown_and_exit();
}

#[test]
fn signature_help_inlay_hints_references_rename_and_method_completion() {
    let project = TempProject::new("full_ide");
    let models = concat!(
        "namespace demo\n\n",
        "pub struct Point {\n",
        "    pub x: i64\n",
        "    pub y: i64\n",
        "}\n\n",
        "pub enum Status {\n",
        "    Waiting\n",
        "    Done\n",
        "}\n\n",
        "pub fn make_point(x_val: i64, y_val: i64) -> Point {\n",
        "    Point { x: x_val, y: y_val }\n",
        "}\n"
    );
    let main = concat!(
        "namespace demo\n\n",
        "pub fn use_all(values: Vec<str>, status: Status) {\n",
        "    let pt = make_point(1, 2)\n",
        "    let text = \"hello\"\n",
        "    let _a = text.\n",
        "    let _b = values.\n",
        "    let _c = Point { x: 1, }\n",
        "    match status {\n",
        "        .\n",
        "    }\n",
        "}\n"
    );
    project.write("src/models.blood", models);
    project.write("src/main.blood", main);
    let models_uri = project.uri("src/models.blood");
    let main_uri = project.uri("src/main.blood");

    let mut c = Client::spawn(&["--no-child"], &[]);
    let init = c.initialize(&project.root_uri(), json!({"lint": {"enable": false}}));
    let caps = &init["result"]["capabilities"];
    assert_eq!(caps["inlayHintProvider"], true);
    assert_eq!(caps["referencesProvider"], true);
    assert_eq!(caps["renameProvider"]["prepareProvider"], true);
    assert_eq!(
        caps["signatureHelpProvider"]["triggerCharacters"],
        json!(["(", ","])
    );

    c.did_open(&models_uri, 1, models);
    c.did_open(&main_uri, 1, main);

    // 1. Signature help on `make_point(1, |2)` (in models.blood local call test).
    let sig_src = format!("{models}\npub fn caller() {{ make_point(1, 2) }}\n");
    c.did_change(&models_uri, 2, &sig_src);
    let sig_line = models.lines().count() as u32 + 1;
    let sig_col = "pub fn caller() { make_point(1, ".len() as u32;
    let sh = c.request(
        "textDocument/signatureHelp",
        json!({"textDocument": {"uri": models_uri}, "position": {"line": sig_line, "character": sig_col}}),
    );
    assert_eq!(sh["result"]["activeParameter"], 1, "{sh}");
    assert!(sh["result"]["signatures"][0]["label"]
        .as_str()
        .unwrap()
        .contains("x_val: i64, y_val: i64"));

    // 2. Inlay hints on `models_uri` show parameter names (`x_val: `, `y_val: `) and type hints.
    let ih = c.request(
        "textDocument/inlayHint",
        json!({
            "textDocument": {"uri": models_uri},
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": sig_line + 1, "character": 0}}
        }),
    );
    let hint_labels: Vec<&str> = ih["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["label"].as_str().unwrap())
        .collect();
    assert!(hint_labels.contains(&"x_val: "), "{hint_labels:?}");
    assert!(hint_labels.contains(&"y_val: "), "{hint_labels:?}");

    // 3. Cross-file references & rename of `Status`.
    let refs = c.request(
        "textDocument/references",
        json!({
            "textDocument": {"uri": models_uri},
            "position": {"line": 7, "character": 10},
            "context": {"includeDeclaration": true}
        }),
    );
    assert_eq!(refs["result"].as_array().unwrap().len(), 2, "{refs}");

    let prep = c.request(
        "textDocument/prepareRename",
        json!({"textDocument": {"uri": models_uri}, "position": {"line": 7, "character": 10}}),
    );
    assert_eq!(prep["result"]["placeholder"], "Status");

    let ren = c.request(
        "textDocument/rename",
        json!({"textDocument": {"uri": models_uri}, "position": {"line": 7, "character": 10}, "newName": "State"}),
    );
    assert_eq!(
        ren["result"]["changes"][&models_uri]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        ren["result"]["changes"][&main_uri]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 4. Built-in method completion on inferred `str` (`text.`) and typed `Vec<str>` (`values.`).
    let text_comp = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": main_uri}, "position": {"line": 5, "character": 18}}),
    );
    let text_labels: Vec<&str> = text_comp["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert!(text_labels.contains(&"trim"), "{text_labels:?}");
    assert!(text_labels.contains(&"split"), "{text_labels:?}");

    let vec_comp = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": main_uri}, "position": {"line": 6, "character": 20}}),
    );
    let vec_labels: Vec<&str> = vec_comp["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert!(vec_labels.contains(&"get_view"), "{vec_labels:?}");
    assert!(vec_labels.contains(&"push"), "{vec_labels:?}");

    // 5. Shorthand `.Variant` completion in `match` (`models_uri` + `Some`/`None`).
    let match_comp = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": main_uri}, "position": {"line": 9, "character": 9}}),
    );
    let match_labels: Vec<&str> = match_comp["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert!(match_labels.contains(&"Some"), "{match_labels:?}");

    // 6. Struct literal field completion inside `Point { x: 1, | }` in same file.
    let struct_src = format!("{models}\npub fn mk() -> Point {{ Point {{ x: 1, }} }}\n");
    c.did_change(&models_uri, 3, &struct_src);
    let st_col = "pub fn mk() -> Point { Point { x: 1, ".len() as u32;
    let st_comp = c.request(
        "textDocument/completion",
        json!({"textDocument": {"uri": models_uri}, "position": {"line": sig_line, "character": st_col}}),
    );
    let st_labels: Vec<&str> = st_comp["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["label"].as_str().unwrap())
        .collect();
    assert_eq!(
        st_labels,
        vec!["y"],
        "already-initialized `x` skipped: {st_labels:?}"
    );

    c.shutdown_and_exit();
}
