//! The language server: an LSP proxy in front of `blood lsp --stdio` that adds
//! formatting, lint diagnostics, code actions, completion and document
//! highlights, and merges diagnostics from both sources.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::Config;
use crate::features;
use crate::formatter::{format_range, format_text};
use crate::lint::{self, LintDiagnostic};
use crate::rpc;
use crate::text::{uri_to_path, LineIndex};
use crate::types::{parse_position, parse_range, Position, Range, TextEdit};

const SERVER_NAME: &str = "blood-lsp";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
const SRV_REQUEST_PREFIX: &str = "blood-lsp-srv-";

#[derive(Clone, Debug)]
pub struct ServerOptions {
    /// Explicit path to the `blood` executable (beats settings and `$BLOOD_BIN`).
    pub blood_override: Option<String>,
    /// When false, `blood lsp --stdio` is never spawned (standalone mode).
    pub spawn_child: bool,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            blood_override: None,
            spawn_child: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested below)
// ---------------------------------------------------------------------------

/// Stable string key for a JSON-RPC id (numbers and strings live in separate
/// namespaces, as in JSON-RPC).
pub fn id_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => format!("n:{n}"),
        Value::Null => "null".to_string(),
        other => format!("o:{other}"),
    }
}

pub fn our_capabilities() -> Value {
    json!({
        "documentFormattingProvider": true,
        "documentRangeFormattingProvider": true,
        "codeActionProvider": { "codeActionKinds": ["quickfix", "source.fixAll"] },
        "completionProvider": { "triggerCharacters": ["@", "."] },
        "documentHighlightProvider": true,
    })
}

pub fn default_capabilities() -> Value {
    let mut caps = json!({
        "positionEncoding": "utf-16",
        "textDocumentSync": { "openClose": true, "change": 1, "save": { "includeText": false } },
    });
    merge_into(&mut caps, &our_capabilities());
    caps
}

fn merge_into(dst: &mut Value, src: &Value) {
    if let (Some(d), Some(s)) = (dst.as_object_mut(), src.as_object()) {
        for (k, v) in s {
            d.insert(k.clone(), v.clone());
        }
    }
}

/// Adds our capabilities to an `initialize` result coming from `blood lsp`.
pub fn merge_capabilities(mut result: Value) -> Value {
    if !result.is_object() {
        result = json!({});
    }
    let obj = result.as_object_mut().unwrap();
    let caps = obj.entry("capabilities").or_insert_with(|| json!({}));
    if !caps.is_object() {
        *caps = json!({});
    }
    let caps_obj = caps.as_object_mut().unwrap();
    if !caps_obj.contains_key("textDocumentSync") {
        caps_obj.insert(
            "textDocumentSync".into(),
            json!({ "openClose": true, "change": 1, "save": { "includeText": false } }),
        );
    }
    if !caps_obj.contains_key("positionEncoding") {
        caps_obj.insert("positionEncoding".into(), json!("utf-16"));
    }
    merge_into(caps, &our_capabilities());
    result
}

pub fn init_result_without_child() -> Value {
    json!({
        "capabilities": default_capabilities(),
        "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
    })
}

/// Splits `text` into logical lines, returning `(content_start, content_end)`
/// byte offsets without the line terminator. A trailing newline does not
/// produce an extra empty line.
pub fn line_content_bounds(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let mut start = 0usize;
    for (i, &c) in b.iter().enumerate() {
        if c == b'\n' {
            let mut end = i;
            if end > start && b[end - 1] == b'\r' {
                end -= 1;
            }
            out.push((start, end));
            start = i + 1;
        }
    }
    if start < b.len() {
        out.push((start, b.len()));
    }
    out
}

/// Converts an LSP selection into inclusive logical line numbers for
/// `format_range`.
pub fn selection_lines(text: &str, range: Range) -> Option<(usize, usize)> {
    let total = line_content_bounds(text).len();
    if total == 0 {
        return None;
    }
    let start = range.start.line as usize;
    if start >= total {
        return None;
    }
    let mut end = range.end.line as usize;
    if range.end.character == 0 && end > start {
        end -= 1;
    }
    let end = end.min(total - 1);
    if end < start {
        return None;
    }
    Some((start, end))
}

fn uri_of(params: &Value) -> Option<&str> {
    params.get("textDocument")?.get("uri")?.as_str()
}

fn version_of(params: &Value) -> Option<i64> {
    params
        .get("textDocument")?
        .get("version")
        .and_then(Value::as_i64)
}

/// Text of the last full-document `contentChanges` entry.
fn full_change_text(params: &Value) -> Option<&str> {
    let changes = params.get("contentChanges")?.as_array()?;
    changes
        .iter()
        .rev()
        .find_map(|c| c.get("text").and_then(Value::as_str))
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

struct Document {
    text: String,
    version: Option<i64>,
    path: Option<PathBuf>,
    gen: u64,
    dirty: bool,
    lint_findings: Vec<LintDiagnostic>,
    fix_cache: Option<(u64, Option<Vec<TextEdit>>)>,
}

struct ChildProc {
    stdin: Option<ChildStdin>,
}

impl ChildProc {
    fn close(&mut self) {
        self.stdin.take();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PendingKind {
    Init,
    Forwarded,
}

struct PendingEntry {
    id: Value,
    kind: PendingKind,
}

#[derive(Default)]
struct Pending {
    entries: HashMap<String, PendingEntry>,
}

struct LintJob {
    uri: String,
    gen: u64,
    delay_ms: u64,
}

struct CodeActionJob {
    id: Value,
    params: Value,
    uri: String,
    gen: u64,
    cancelled: Arc<AtomicBool>,
}

pub struct Inner {
    opts: ServerOptions,
    out: Mutex<Box<dyn Write + Send>>,
    publish_lock: Mutex<()>,
    config: Mutex<Config>,
    root: Mutex<Option<PathBuf>>,
    docs: Mutex<HashMap<String, Document>>,
    child_diags: Mutex<HashMap<String, Vec<Value>>>,
    pending: Mutex<Pending>,
    child: Mutex<Option<ChildProc>>,
    child_alive: AtomicBool,
    next_srv_req: AtomicU64,
    srv_requests: Mutex<HashMap<String, Value>>,
    initialized: AtomicBool,
    startup_warning: Mutex<Option<String>>,
    shutdown_requested: AtomicBool,
    lint_tx: Sender<LintJob>,
    action_tx: SyncSender<CodeActionJob>,
    actions: Mutex<HashMap<String, Arc<AtomicBool>>>,
    next_doc_gen: AtomicU64,
    versioned_edits: AtomicBool,
}

impl Inner {
    // ----- low level output ------------------------------------------------

    fn send(&self, msg: &Value) {
        let mut w = self.out.lock().unwrap();
        let _ = rpc::write_message(&mut *w, msg);
    }

    fn send_response(&self, id: &Value, result: Value) {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn send_error(&self, id: &Value, code: i64, message: &str) {
        self.send(
            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
        );
    }

    fn send_notification(&self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    // ----- configuration ---------------------------------------------------

    fn resolve_blood(&self) -> String {
        if let Some(p) = self
            .opts
            .blood_override
            .as_ref()
            .filter(|p| !p.trim().is_empty())
        {
            return p.clone();
        }
        if let Some(p) = self
            .config
            .lock()
            .unwrap()
            .blood_path
            .clone()
            .filter(|p| !p.trim().is_empty())
        {
            return p;
        }
        if let Ok(p) = std::env::var("BLOOD_BIN") {
            if !p.trim().is_empty() {
                return p;
            }
        }
        "blood".to_string()
    }

    // ----- child process ---------------------------------------------------

    fn write_child(&self, msg: &Value) -> bool {
        if !self.child_alive.load(Ordering::SeqCst) {
            return false;
        }
        let body = match serde_json::to_vec(msg) {
            Ok(b) => b,
            Err(_) => return false,
        };
        let mut guard = self.child.lock().unwrap();
        let Some(child) = guard.as_mut() else {
            return false;
        };
        let Some(stdin) = child.stdin.as_mut() else {
            return false;
        };
        let frame = format!("Content-Length: {}\r\n\r\n", body.len());
        let ok = stdin
            .write_all(frame.as_bytes())
            .and_then(|_| stdin.write_all(&body))
            .and_then(|_| stdin.flush())
            .is_ok();
        ok
    }

    fn forward_request(self: &Arc<Self>, msg: &Value, id: &Value, kind: PendingKind) {
        let ok = self.write_child(msg);
        if ok {
            self.pending.lock().unwrap().entries.insert(
                id_key(id),
                PendingEntry {
                    id: id.clone(),
                    kind,
                },
            );
            return;
        }
        // Writing failed: treat the child as gone and answer locally.
        self.on_child_exit();
        match kind {
            PendingKind::Init => self.finish_initialize_without_child(id),
            PendingKind::Forwarded => {
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                self.respond_without_child(id, method);
            }
        }
    }

    fn forward_raw(&self, msg: &Value) {
        let _ = self.write_child(msg);
    }

    fn spawn_child(self: &Arc<Self>, cwd: Option<PathBuf>) -> bool {
        if !self.opts.spawn_child {
            return false;
        }
        let blood = self.resolve_blood();
        let mut cmd = Command::new(&blood);
        cmd.arg("lsp").arg("--stdio");
        if let Some(dir) = cwd.as_ref().filter(|d| d.is_dir()) {
            cmd.current_dir(dir);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(error) => {
                let message = if error.kind() == std::io::ErrorKind::NotFound {
                    format!("Blood executable '{blood}' was not found. Install Blood from https://github.com/anomalyco/blood#get-started. Add ~/.blood/bin to PATH and restart Zed, or set lsp.blood-lsp.initialization_options.bloodPath to the executable's absolute path. Formatting and local completion remain available; compiler navigation and lint require Blood.")
                } else {
                    format!("Could not start Blood executable '{blood}': {error}. Check executable permissions and lsp.blood-lsp.initialization_options.bloodPath, then restart the language server.")
                };
                *self.startup_warning.lock().unwrap() = Some(message);
                return false;
            }
        };
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        };
        *self.child.lock().unwrap() = Some(ChildProc { stdin: Some(stdin) });
        self.child_alive.store(true, Ordering::SeqCst);

        let inner = self.clone();
        let _ = thread::Builder::new()
            .name("blood-lsp-child-stdout".into())
            .spawn(move || child_reader_loop(inner, stdout, child));
        let _ = thread::Builder::new()
            .name("blood-lsp-child-stderr".into())
            .spawn(move || drain_stderr(stderr));
        true
    }

    fn on_child_exit(&self) {
        self.child_alive.store(false, Ordering::SeqCst);
        if let Some(mut c) = self.child.lock().unwrap().take() {
            c.close();
        }
        let drained: Vec<PendingEntry> = {
            let mut p = self.pending.lock().unwrap();
            p.entries.drain().map(|(_, v)| v).collect()
        };
        for entry in drained {
            match entry.kind {
                PendingKind::Init => {
                    if !self.initialized.swap(true, Ordering::SeqCst) {
                        self.send_response(&entry.id, init_result_without_child());
                    }
                }
                PendingKind::Forwarded => {
                    self.send_error(&entry.id, -32603, "blood lsp exited unexpectedly");
                }
            }
        }
    }

    fn finish_initialize_without_child(&self, id: &Value) {
        self.initialized.store(true, Ordering::SeqCst);
        self.send_response(id, init_result_without_child());
    }

    fn handle_child_message(self: &Arc<Self>, msg: Value) {
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_string);
        let id = msg.get("id").cloned();
        match (method, id) {
            // Server -> client request: remap the id so it cannot collide with client ids.
            (Some(method), Some(id)) => {
                let _ = method;
                let n = self.next_srv_req.fetch_add(1, Ordering::SeqCst);
                let sid = format!("{SRV_REQUEST_PREFIX}{n}");
                self.srv_requests.lock().unwrap().insert(sid.clone(), id);
                let mut forward = msg.clone();
                forward["id"] = json!(sid);
                self.send(&forward);
            }
            // Notification.
            (Some(method), None) => {
                if method == "textDocument/publishDiagnostics" {
                    if let Some(params) = msg.get("params") {
                        self.on_child_diagnostics(params);
                    }
                } else {
                    self.send(&msg);
                }
            }
            // Response to a forwarded request (or to a request we don't know).
            (None, Some(id)) => {
                let key = id_key(&id);
                let entry = self.pending.lock().unwrap().entries.remove(&key);
                match entry {
                    Some(e) if e.kind == PendingKind::Init => {
                        let result = if msg.get("error").is_some() {
                            init_result_without_child()
                        } else {
                            let mut r = merge_capabilities(
                                msg.get("result").cloned().unwrap_or_else(|| json!({})),
                            );
                            if r.get("serverInfo").map(Value::is_null).unwrap_or(true) {
                                r["serverInfo"] =
                                    json!({ "name": SERVER_NAME, "version": SERVER_VERSION });
                            }
                            r
                        };
                        self.initialized.store(true, Ordering::SeqCst);
                        self.send_response(&e.id, result);
                    }
                    Some(_) => self.send(&msg),
                    // A response nobody is waiting for (e.g. after the child
                    // died and pending requests were already failed) is dropped.
                    None => {}
                }
            }
            (None, None) => {}
        }
    }

    fn respond_without_child(&self, id: &Value, method: &str) {
        let null_result = matches!(
            method,
            "textDocument/hover"
                | "textDocument/definition"
                | "textDocument/declaration"
                | "textDocument/typeDefinition"
                | "textDocument/implementation"
                | "textDocument/documentSymbol"
                | "textDocument/foldingRange"
                | "textDocument/prepareRename"
                | "textDocument/semanticTokens/full"
                | "textDocument/inlayHint"
        );
        let empty_list = matches!(
            method,
            "workspace/symbol" | "textDocument/references" | "textDocument/codeLens"
        );
        if null_result {
            self.send_response(id, Value::Null);
        } else if empty_list {
            self.send_response(id, json!([]));
        } else {
            self.send_error(
                id,
                -32601,
                &format!("{method} is not supported (blood lsp is not running)"),
            );
        }
    }

    // ----- initialize ------------------------------------------------------

    fn on_initialize(self: &Arc<Self>, msg: &Value, id: &Value) {
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        self.versioned_edits.store(
            params
                .pointer("/capabilities/workspace/workspaceEdit/documentChanges")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            Ordering::Relaxed,
        );
        let cfg = Config::from_init_options(params.get("initializationOptions"));
        *self.config.lock().unwrap() = cfg;
        let root = params
            .get("rootUri")
            .and_then(Value::as_str)
            .and_then(uri_to_path)
            .or_else(|| {
                params
                    .get("rootPath")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
            })
            .or_else(|| {
                params
                    .get("workspaceFolders")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(|f| f.get("uri"))
                    .and_then(Value::as_str)
                    .and_then(uri_to_path)
            });
        *self.root.lock().unwrap() = root.clone();

        if self.spawn_child(root) {
            self.forward_request(msg, id, PendingKind::Init);
        } else {
            self.finish_initialize_without_child(id);
        }
    }

    // ----- diagnostics -----------------------------------------------------

    /// Recomputes and publishes the merged diagnostics for `uri`. Caller must
    /// hold `publish_lock`.
    fn publish_merged_locked(&self, uri: &str) {
        let (lint, version) = {
            let docs = self.docs.lock().unwrap();
            match docs.get(uri) {
                Some(d) => (
                    d.lint_findings
                        .iter()
                        .map(|f| f.diagnostic.clone())
                        .collect::<Vec<_>>(),
                    d.version,
                ),
                None => (Vec::new(), None),
            }
        };
        let child = self
            .child_diags
            .lock()
            .unwrap()
            .get(uri)
            .cloned()
            .unwrap_or_default();
        let mut all = child;
        all.extend(lint);
        let mut params = json!({ "uri": uri, "diagnostics": all });
        if let Some(v) = version {
            params["version"] = json!(v);
        }
        self.send_notification("textDocument/publishDiagnostics", params);
    }

    fn publish_current(&self, uri: &str) {
        let _guard = self.publish_lock.lock().unwrap();
        self.publish_merged_locked(uri);
    }

    fn on_child_diagnostics(&self, params: &Value) {
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return;
        };
        let diags: Vec<Value> = params
            .get("diagnostics")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let _guard = self.publish_lock.lock().unwrap();
        if diags.is_empty() {
            self.child_diags.lock().unwrap().remove(uri);
        } else {
            self.child_diags
                .lock()
                .unwrap()
                .insert(uri.to_string(), diags);
        }
        self.publish_merged_locked(uri);
    }

    fn set_lint_findings(&self, uri: &str, gen: u64, findings: Vec<LintDiagnostic>) {
        let _guard = self.publish_lock.lock().unwrap();
        let applied = {
            let mut docs = self.docs.lock().unwrap();
            match docs.get_mut(uri) {
                Some(d) if d.gen == gen && !d.dirty => {
                    d.lint_findings = findings;
                    true
                }
                _ => false,
            }
        };
        if applied {
            self.publish_merged_locked(uri);
        }
    }

    // ----- document sync ---------------------------------------------------

    fn on_did_open(self: &Arc<Self>, msg: &Value) {
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let Some(uri) = uri_of(&params).map(str::to_string) else {
            return;
        };
        let text = params
            .get("textDocument")
            .and_then(|t| t.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let version = version_of(&params);
        let path = uri_to_path(&uri);
        let dirty = match path.as_ref().map(fs::read_to_string) {
            Some(Ok(disk)) => disk != text,
            _ => true,
        };
        let gen = {
            let mut docs = self.docs.lock().unwrap();
            let gen = self.next_doc_gen.fetch_add(1, Ordering::Relaxed) + 1;
            docs.insert(
                uri.clone(),
                Document {
                    text,
                    version,
                    path,
                    gen,
                    dirty,
                    lint_findings: Vec::new(),
                    fix_cache: None,
                },
            );
            gen
        };
        // Drop stale child diagnostics for a previous open before the child can
        // publish fresh ones for this `didOpen` (avoids a clear-after-publish race).
        {
            let _guard = self.publish_lock.lock().unwrap();
            self.child_diags.lock().unwrap().remove(&uri);
        }
        self.forward_raw(msg);
        let cfg = self.config.lock().unwrap().clone();
        if cfg.lint.enable && !dirty {
            self.schedule_lint(&uri, gen, 0);
        }
    }

    fn on_did_change(self: &Arc<Self>, msg: &Value) {
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let Some(uri) = uri_of(&params).map(str::to_string) else {
            return;
        };
        let Some(text) = full_change_text(&params).map(str::to_string) else {
            return;
        };
        let version = version_of(&params);
        let mut cleared_lint = false;
        {
            let mut docs = self.docs.lock().unwrap();
            if let Some(doc) = docs.get_mut(&uri) {
                if doc.text != text {
                    doc.text = text;
                    doc.version = version;
                    doc.gen = self.next_doc_gen.fetch_add(1, Ordering::Relaxed) + 1;
                    doc.dirty = true;
                    doc.fix_cache = None;
                    cleared_lint = !doc.lint_findings.is_empty();
                    doc.lint_findings.clear();
                } else if doc.version != version {
                    doc.version = version;
                }
            }
        }
        self.forward_raw(msg);
        if cleared_lint {
            self.publish_current(&uri);
        }
        let cfg = self.config.lock().unwrap().clone();
        if cfg.lint.enable && cfg.lint.run_on_change {
            // `blood lint` reads files from disk, so a debounced lint can only
            // run when the buffer matches the saved file again (e.g. after an
            // undo back to the saved state or an external format).
            let clean = {
                let docs = self.docs.lock().unwrap();
                docs.get(&uri)
                    .and_then(|d| Some((d.path.clone()?, d.text.clone())))
                    .map(|(path, text)| {
                        fs::read_to_string(path)
                            .map(|disk| disk == text)
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
            };
            let mut gen_opt = None;
            if clean {
                if let Some(doc) = self.docs.lock().unwrap().get_mut(&uri) {
                    if doc.dirty {
                        doc.dirty = false;
                        doc.gen = self.next_doc_gen.fetch_add(1, Ordering::Relaxed) + 1;
                    }
                    gen_opt = Some(doc.gen);
                }
            }
            if let Some(gen) = gen_opt {
                self.schedule_lint(&uri, gen, cfg.lint.debounce_ms);
            }
        }
    }

    fn on_did_save(self: &Arc<Self>, msg: &Value) {
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let Some(uri) = uri_of(&params).map(str::to_string) else {
            return;
        };
        let gen = {
            let mut docs = self.docs.lock().unwrap();
            match docs.get_mut(&uri) {
                Some(doc) => {
                    doc.gen = self.next_doc_gen.fetch_add(1, Ordering::Relaxed) + 1;
                    doc.dirty = false;
                    doc.fix_cache = None;
                    if let Some(text) = params.get("text").and_then(Value::as_str) {
                        doc.text = text.to_string();
                    }
                    doc.gen
                }
                None => 0,
            }
        };
        self.forward_raw(msg);
        let cfg = self.config.lock().unwrap().clone();
        if gen > 0 && cfg.lint.enable {
            self.schedule_lint(&uri, gen, 0);
        }
    }

    fn on_did_close(self: &Arc<Self>, msg: &Value) {
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let Some(uri) = uri_of(&params).map(str::to_string) else {
            return;
        };
        {
            let _guard = self.publish_lock.lock().unwrap();
            self.docs.lock().unwrap().remove(&uri);
            self.child_diags.lock().unwrap().remove(&uri);
            self.send_notification(
                "textDocument/publishDiagnostics",
                json!({ "uri": uri, "diagnostics": [] }),
            );
        }
        self.forward_raw(msg);
    }

    fn schedule_lint(&self, uri: &str, gen: u64, delay_ms: u64) {
        let _ = self.lint_tx.send(LintJob {
            uri: uri.to_string(),
            gen,
            delay_ms,
        });
    }

    // ----- feature handlers ------------------------------------------------

    fn formatting(&self, params: &Value) -> Value {
        let Some(uri) = uri_of(params) else {
            return json!([]);
        };
        let docs = self.docs.lock().unwrap();
        let Some(doc) = docs.get(uri) else {
            return json!([]);
        };
        let opts = self.config.lock().unwrap().formatter.to_format_options();
        let formatted = format_text(&doc.text, &opts);
        if formatted == doc.text {
            return json!([]);
        }
        let idx = LineIndex::new(&doc.text);
        let (el, ec) = idx.position(&doc.text, doc.text.len());
        let edit = TextEdit {
            range: Range {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: el,
                    character: ec,
                },
            },
            new_text: formatted,
        };
        json!([edit.to_value()])
    }

    fn range_formatting(&self, params: &Value) -> Value {
        let Some(uri) = uri_of(params) else {
            return json!([]);
        };
        let Some(range) = params.get("range").and_then(parse_range) else {
            return json!([]);
        };
        let docs = self.docs.lock().unwrap();
        let Some(doc) = docs.get(uri) else {
            return json!([]);
        };
        let bounds = line_content_bounds(&doc.text);
        let Some((start_line, end_line)) = selection_lines(&doc.text, range) else {
            return json!([]);
        };
        let opts = self.config.lock().unwrap().formatter.to_format_options();
        let Some(rep) = format_range(&doc.text, start_line, end_line, &opts) else {
            return json!([]);
        };
        let lo = bounds[start_line].0;
        let hi = bounds[end_line].1;
        if doc.text[lo..hi] == rep.text {
            return json!([]);
        }
        let idx = LineIndex::new(&doc.text);
        let (sl, sc) = idx.position(&doc.text, lo);
        let (el, ec) = idx.position(&doc.text, hi);
        let edit = TextEdit {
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
            new_text: rep.text,
        };
        json!([edit.to_value()])
    }

    fn completion(&self, params: &Value) -> Value {
        let empty = json!({ "isIncomplete": false, "items": [] });
        let Some(uri) = uri_of(params) else {
            return empty;
        };
        let Some(pos) = params.get("position").and_then(parse_position) else {
            return empty;
        };
        let enabled = self.config.lock().unwrap().completion.enable;
        let docs = self.docs.lock().unwrap();
        let Some(doc) = docs.get(uri) else {
            return empty;
        };
        let idx = LineIndex::new(&doc.text);
        let offset = idx.offset(&doc.text, pos.line, pos.character);
        features::completion(&doc.text, offset, enabled)
    }

    fn document_highlight(&self, params: &Value) -> Value {
        let Some(uri) = uri_of(params) else {
            return json!([]);
        };
        let Some(pos) = params.get("position").and_then(parse_position) else {
            return json!([]);
        };
        let enabled = self.config.lock().unwrap().document_highlight.enable;
        let docs = self.docs.lock().unwrap();
        let Some(doc) = docs.get(uri) else {
            return json!([]);
        };
        let idx = LineIndex::new(&doc.text);
        let offset = idx.offset(&doc.text, pos.line, pos.character);
        json!(features::document_highlights(&doc.text, offset, enabled))
    }

    /// Returns cached fix edits for the document version, running
    /// `blood lint --fix` when needed. `None` means no edits (or not possible).
    fn fix_edits_for(&self, uri: &str, cancelled: &AtomicBool) -> Option<Vec<TextEdit>> {
        let (text, gen, path, cache, dirty) = {
            let docs = self.docs.lock().unwrap();
            let doc = docs.get(uri)?;
            (
                doc.text.clone(),
                doc.gen,
                doc.path.clone(),
                doc.fix_cache.clone(),
                doc.dirty,
            )
        };
        if let Some((cached_gen, cached)) = cache {
            if cached_gen == gen {
                return cached;
            }
        }
        let computed = if dirty {
            None
        } else if let Some(path) = path.as_deref() {
            match lint::find_project_root(path) {
                Some(root) => {
                    let blood = self.resolve_blood();
                    let timeout =
                        Duration::from_millis(self.config.lock().unwrap().lint.timeout_ms);
                    lint::run_lint_fix(&blood, &root, path, &text, timeout, cancelled)
                }
                None => None,
            }
        } else {
            None
        };
        {
            let mut docs = self.docs.lock().unwrap();
            if let Some(doc) = docs.get_mut(uri) {
                if doc.gen == gen && computed.is_some() && !cancelled.load(Ordering::Relaxed) {
                    doc.fix_cache = Some((gen, computed.clone()));
                }
            }
        }
        computed
    }

    fn code_action(&self, params: &Value, cancelled: &AtomicBool) -> Value {
        let Some(uri) = uri_of(params) else {
            return json!([]);
        };
        if !self.config.lock().unwrap().lint.enable {
            return json!([]);
        }
        let range = params
            .get("range")
            .and_then(parse_range)
            .unwrap_or(Range::new(0, 0, 0));
        let context = params.get("context").cloned().unwrap_or(Value::Null);
        let only: Option<Vec<String>> = context
            .get("only")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .filter(|v: &Vec<String>| !v.is_empty());
        let context_codes: Vec<String> = context
            .get("diagnostics")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|d| d.get("code").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();

        let (findings, text, version) = {
            let docs = self.docs.lock().unwrap();
            let Some(doc) = docs.get(uri) else {
                return json!([]);
            };
            (doc.lint_findings.clone(), doc.text.clone(), doc.version)
        };
        if !findings.iter().any(|f| f.fixable) {
            return json!([]);
        }
        let allow_quickfix = features::kind_allowed(only.as_deref(), "quickfix");
        let allow_fix_all = features::kind_allowed(only.as_deref(), "source.fixAll");
        if !allow_quickfix && !allow_fix_all {
            return json!([]);
        }
        if !allow_fix_all {
            // Quick-fix only: compute the (more expensive) fix lazily, and
            // only when a fixable finding is actually relevant here.
            let relevant = findings.iter().any(|f| {
                f.fixable
                    && (context_codes.iter().any(|c| c == &f.rule)
                        || features::ranges_overlap_in_text(f.range, range, &text))
            });
            if !relevant {
                return json!([]);
            }
        }
        let edits = self.fix_edits_for(uri, cancelled);
        let mut actions = features::code_actions(
            uri,
            &findings,
            range,
            &context_codes,
            only.as_deref(),
            edits.as_deref(),
        );
        if self.versioned_edits.load(Ordering::Relaxed) {
            for action in &mut actions {
                if let Some(edits) = action
                    .pointer("/edit/changes")
                    .and_then(|v| v.get(uri))
                    .cloned()
                {
                    action["edit"] = json!({"documentChanges": [{
                        "textDocument": {"uri": uri, "version": version}, "edits": edits
                    }]});
                }
            }
        }
        json!(actions)
    }

    // ----- shutdown --------------------------------------------------------

    fn shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::Relaxed);
        for cancelled in self.actions.lock().unwrap().values() {
            cancelled.store(true, Ordering::Relaxed);
        }
        if let Some(mut c) = self.child.lock().unwrap().take() {
            c.close();
        }
        self.child_alive.store(false, Ordering::SeqCst);
    }
}

fn drain_stderr(stderr: impl Read) {
    let mut r = BufReader::new(stderr);
    let mut buf = [0u8; 4096];
    loop {
        match r.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

fn child_reader_loop(inner: Arc<Inner>, stdout: impl Read, mut child: Child) {
    let mut reader = BufReader::new(stdout);
    while let Ok(Some(msg)) = rpc::read_message(&mut reader) {
        inner.handle_child_message(msg);
    }
    let _ = child.kill();
    let _ = child.wait();
    inner.on_child_exit();
}

fn run_lint_job(inner: &Arc<Inner>, job: &LintJob) {
    let (text, path, gen) = {
        let docs = inner.docs.lock().unwrap();
        let Some(doc) = docs.get(&job.uri) else {
            return;
        };
        if doc.gen != job.gen || doc.dirty {
            return;
        }
        let Some(path) = doc.path.clone() else {
            return;
        };
        (doc.text.clone(), path, doc.gen)
    };
    let Some(root) = lint::find_project_root(&path) else {
        return;
    };
    // Lint always reads from disk: only report positions when the buffer and
    // the file agree.
    match fs::read_to_string(&path) {
        Ok(disk) if disk == text => {}
        _ => return,
    }
    let blood = inner.resolve_blood();
    let timeout = Duration::from_millis(inner.config.lock().unwrap().lint.timeout_ms);
    let findings = match lint::run_lint(&blood, &root, &path, timeout, &inner.shutdown_requested) {
        Ok(f) => f,
        Err(_) => return,
    };
    let idx = LineIndex::new(&text);
    let diags: Vec<LintDiagnostic> = findings
        .iter()
        .map(|f| lint::finding_to_diagnostic(f, &text, &idx))
        .collect();
    inner.set_lint_findings(&job.uri, gen, diags);
}

fn lint_loop(inner: Arc<Inner>, rx: Receiver<LintJob>) {
    let mut pending: Vec<LintJob> = Vec::new();
    loop {
        if inner.shutdown_requested.load(Ordering::Relaxed) {
            return;
        }
        let first = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(j) => j,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let wait = Duration::from_millis(first.delay_ms);
        pending.push(first);
        let deadline = Instant::now() + wait;
        loop {
            if inner.shutdown_requested.load(Ordering::Relaxed) {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            match rx.recv_timeout((deadline - now).min(Duration::from_millis(100))) {
                Ok(j) => pending.push(j),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        // Debounce: only the newest job per URI survives.
        let mut order: Vec<String> = Vec::new();
        let mut latest: HashMap<String, LintJob> = HashMap::new();
        for job in pending.drain(..) {
            if !latest.contains_key(&job.uri) {
                order.push(job.uri.clone());
            }
            latest.insert(job.uri.clone(), job);
        }
        for uri in order {
            if let Some(job) = latest.remove(&uri) {
                run_lint_job(&inner, &job);
            }
        }
    }
}

fn code_action_loop(inner: Arc<Inner>, rx: Receiver<CodeActionJob>) {
    while !inner.shutdown_requested.load(Ordering::Relaxed) {
        let job = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(job) => job,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let current = || inner.docs.lock().unwrap().get(&job.uri).map(|d| d.gen) == Some(job.gen);
        let result = if current() && !job.cancelled.load(Ordering::Relaxed) {
            inner.code_action(&job.params, &job.cancelled)
        } else {
            json!([])
        };
        let key = id_key(&job.id);
        let mut actions = inner.actions.lock().unwrap();
        // A reused id belongs to its new request, never to this old response.
        if actions
            .get(&key)
            .is_some_and(|flag| Arc::ptr_eq(flag, &job.cancelled))
        {
            actions.remove(&key);
            if job.cancelled.load(Ordering::Relaxed) {
                inner.send_error(&job.id, -32800, "Request cancelled");
            } else if !current() {
                inner.send_error(
                    &job.id,
                    -32801,
                    "Document changed during code action computation",
                );
            } else {
                inner.send_response(&job.id, result);
            }
        }
    }
}

fn handle_client_message(inner: &Arc<Inner>, msg: Value) {
    let id = msg.get("id").cloned();
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string);
    match (method, id) {
        (Some(method), Some(id)) => match method.as_str() {
            "initialize" => inner.on_initialize(&msg, &id),
            "shutdown" => {
                inner.shutdown_requested.store(true, Ordering::SeqCst);
                for cancelled in inner.actions.lock().unwrap().values() {
                    cancelled.store(true, Ordering::Relaxed);
                }
                if inner.child_alive.load(Ordering::SeqCst) {
                    inner.forward_request(&msg, &id, PendingKind::Forwarded);
                } else {
                    inner.send_response(&id, Value::Null);
                }
            }
            "textDocument/formatting" => {
                let r = inner.formatting(msg.get("params").unwrap_or(&Value::Null));
                inner.send_response(&id, r);
            }
            "textDocument/rangeFormatting" => {
                let r = inner.range_formatting(msg.get("params").unwrap_or(&Value::Null));
                inner.send_response(&id, r);
            }
            "textDocument/codeAction" => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let uri = uri_of(&params).unwrap_or("").to_string();
                let gen = inner
                    .docs
                    .lock()
                    .unwrap()
                    .get(&uri)
                    .map(|d| d.gen)
                    .unwrap_or(0);
                if gen == 0 {
                    inner.send_response(&id, json!([]));
                    return;
                }
                let cancelled = Arc::new(AtomicBool::new(false));
                let key = id_key(&id);
                if let Some(old) = inner
                    .actions
                    .lock()
                    .unwrap()
                    .insert(key.clone(), cancelled.clone())
                {
                    old.store(true, Ordering::Relaxed);
                }
                let job = CodeActionJob {
                    id: id.clone(),
                    params,
                    uri,
                    gen,
                    cancelled,
                };
                if inner.action_tx.try_send(job).is_err() {
                    inner.actions.lock().unwrap().remove(&key);
                    inner.send_error(&id, -32802, "Code action queue is full; retry the request");
                }
            }
            "textDocument/completion" => {
                let r = inner.completion(msg.get("params").unwrap_or(&Value::Null));
                inner.send_response(&id, r);
            }
            "textDocument/documentHighlight" => {
                let r = inner.document_highlight(msg.get("params").unwrap_or(&Value::Null));
                inner.send_response(&id, r);
            }
            _ => {
                if inner.child_alive.load(Ordering::SeqCst) {
                    inner.forward_request(&msg, &id, PendingKind::Forwarded);
                } else {
                    inner.respond_without_child(&id, &method);
                }
            }
        },
        (Some(method), None) => match method.as_str() {
            "exit" => {
                inner.shutdown();
            }
            "$/cancelRequest" => {
                if let Some(id) = msg.pointer("/params/id") {
                    if let Some(cancelled) = inner.actions.lock().unwrap().get(&id_key(id)) {
                        cancelled.store(true, Ordering::Relaxed);
                    }
                }
                inner.forward_raw(&msg);
            }
            "initialized" => {
                inner.forward_raw(&msg);
                if let Some(message) = inner.startup_warning.lock().unwrap().take() {
                    inner.send_notification(
                        "window/showMessage",
                        json!({"type": 2, "message": message}),
                    );
                }
            }
            "textDocument/didOpen" => inner.on_did_open(&msg),
            "textDocument/didChange" => inner.on_did_change(&msg),
            "textDocument/didSave" => inner.on_did_save(&msg),
            "textDocument/didClose" => inner.on_did_close(&msg),
            _ => inner.forward_raw(&msg),
        },
        // Response from the client to a server -> client request we relayed.
        (None, Some(id)) => {
            let key = id.as_str().unwrap_or("").to_string();
            if let Some(orig) = inner.srv_requests.lock().unwrap().remove(&key) {
                if inner.child_alive.load(Ordering::SeqCst) {
                    let mut forwarded = msg.clone();
                    forwarded["id"] = orig;
                    let _ = inner.write_child(&forwarded);
                }
            }
        }
        (None, None) => {}
    }
}

/// Runs the server on stdin/stdout until the client closes the stream.
pub fn run(opts: ServerOptions) {
    let (tx, rx) = mpsc::channel::<LintJob>();
    let (action_tx, action_rx) = mpsc::sync_channel(16);
    let inner = Arc::new(Inner {
        opts,
        out: Mutex::new(Box::new(io::stdout())),
        publish_lock: Mutex::new(()),
        config: Mutex::new(Config::default()),
        root: Mutex::new(None),
        docs: Mutex::new(HashMap::new()),
        child_diags: Mutex::new(HashMap::new()),
        pending: Mutex::new(Pending::default()),
        child: Mutex::new(None),
        child_alive: AtomicBool::new(false),
        next_srv_req: AtomicU64::new(0),
        srv_requests: Mutex::new(HashMap::new()),
        initialized: AtomicBool::new(false),
        startup_warning: Mutex::new(None),
        shutdown_requested: AtomicBool::new(false),
        lint_tx: tx,
        action_tx,
        actions: Mutex::new(HashMap::new()),
        next_doc_gen: AtomicU64::new(0),
        versioned_edits: AtomicBool::new(false),
    });
    let lint_inner = inner.clone();
    let lint_worker = thread::Builder::new()
        .name("blood-lsp-lint".into())
        .spawn(move || lint_loop(lint_inner, rx))
        .expect("start lint worker");
    let action_inner = inner.clone();
    let action_worker = thread::Builder::new()
        .name("blood-lsp-actions".into())
        .spawn(move || code_action_loop(action_inner, action_rx))
        .expect("start code action worker");

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    loop {
        match rpc::read_message(&mut reader) {
            Ok(Some(msg)) => {
                let exit = msg.get("method").and_then(Value::as_str) == Some("exit");
                handle_client_message(&inner, msg);
                if exit {
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
    inner.shutdown();
    let _ = action_worker.join();
    let _ = lint_worker.join();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_keys_separate_strings_and_numbers() {
        assert_ne!(id_key(&json!(1)), id_key(&json!("1")));
        assert_eq!(id_key(&json!(1)), id_key(&json!(1)));
        assert_eq!(id_key(&json!("abc")), "s:abc");
        assert_eq!(id_key(&json!(null)), "null");
        assert_eq!(id_key(&json!(1.5)), "n:1.5");
    }

    #[test]
    fn default_capabilities_advertise_every_feature() {
        let caps = default_capabilities();
        assert_eq!(caps["positionEncoding"], "utf-16");
        assert_eq!(caps["textDocumentSync"]["change"], 1);
        assert_eq!(caps["textDocumentSync"]["openClose"], true);
        assert_eq!(caps["documentFormattingProvider"], true);
        assert_eq!(caps["documentRangeFormattingProvider"], true);
        assert_eq!(caps["documentHighlightProvider"], true);
        assert_eq!(
            caps["codeActionProvider"]["codeActionKinds"],
            json!(["quickfix", "source.fixAll"])
        );
        assert_eq!(
            caps["completionProvider"]["triggerCharacters"],
            json!(["@", "."])
        );
    }

    #[test]
    fn merge_capabilities_preserves_child_extras_and_overrides_ours() {
        let child = json!({
            "capabilities": {
                "positionEncoding": "utf-16",
                "textDocumentSync": {"openClose": true, "change": 1, "save": {"includeText": false}},
                "hoverProvider": true,
                "definitionProvider": true,
                "documentSymbolProvider": true,
                "workspaceSymbolProvider": true,
                "foldingRangeProvider": true,
                "completionProvider": {"triggerCharacters": ["."]}
            },
            "serverInfo": {"name": "blood lsp", "version": "0.0.26"}
        });
        let merged = merge_capabilities(child);
        assert_eq!(merged["serverInfo"]["name"], "blood lsp");
        let c = &merged["capabilities"];
        assert_eq!(c["hoverProvider"], true);
        assert_eq!(c["definitionProvider"], true);
        assert_eq!(c["workspaceSymbolProvider"], true);
        assert_eq!(c["foldingRangeProvider"], true);
        assert_eq!(c["documentFormattingProvider"], true);
        assert_eq!(
            c["completionProvider"]["triggerCharacters"],
            json!(["@", "."])
        );
        // Child diagnostics capability untouched.
        assert!(c.get("textDocumentSync").is_some());
    }

    #[test]
    fn merge_capabilities_survives_malformed_results() {
        let merged = merge_capabilities(json!(null));
        assert_eq!(merged["capabilities"]["documentFormattingProvider"], true);
        assert_eq!(merged["capabilities"]["positionEncoding"], "utf-16");
        let merged = merge_capabilities(json!({"capabilities": "oops"}));
        assert_eq!(
            merged["capabilities"]["documentRangeFormattingProvider"],
            true
        );
        assert_eq!(merged["capabilities"]["textDocumentSync"]["change"], 1);
        let without_sync = merge_capabilities(json!({"capabilities": {}}));
        assert_eq!(without_sync["capabilities"]["positionEncoding"], "utf-16");
        assert_eq!(
            without_sync["capabilities"]["textDocumentSync"]["openClose"],
            true
        );
    }

    #[test]
    fn init_result_without_child_is_complete() {
        let r = init_result_without_child();
        assert_eq!(r["serverInfo"]["name"], "blood-lsp");
        assert_eq!(r["capabilities"]["documentFormattingProvider"], true);
        assert_eq!(r["capabilities"]["hoverProvider"], Value::Null);
    }

    #[test]
    fn line_bounds_and_selection_lines() {
        let text = "fn f() {\n    let a=1\n}\n";
        assert_eq!(line_content_bounds(text), vec![(0, 8), (9, 20), (21, 22)]);
        assert_eq!(line_content_bounds("a\r\nb\r\n"), vec![(0, 1), (3, 4)]);
        assert_eq!(line_content_bounds(""), Vec::<(usize, usize)>::new());
        assert_eq!(line_content_bounds("no newline"), vec![(0, 10)]);
        assert_eq!(line_content_bounds("a\n\nb"), vec![(0, 1), (2, 2), (3, 4)]);

        let r = |l1, c1, l2, c2| Range {
            start: Position {
                line: l1,
                character: c1,
            },
            end: Position {
                line: l2,
                character: c2,
            },
        };
        assert_eq!(selection_lines(text, r(1, 4, 1, 9)), Some((1, 1)));
        // Selecting from the middle of line 0 to column 0 of line 2 covers lines 0..=1.
        assert_eq!(selection_lines(text, r(0, 4, 2, 0)), Some((0, 1)));
        // Selecting the whole of line 2 only.
        assert_eq!(selection_lines(text, r(2, 0, 2, 1)), Some((2, 2)));
        // End past the last line clamps.
        assert_eq!(selection_lines(text, r(2, 0, 9, 0)), Some((2, 2)));
        assert_eq!(selection_lines(text, r(0, 0, 9, 5)), Some((0, 2)));
        // Single line range ending at column 0 still covers that line.
        assert_eq!(selection_lines(text, r(1, 0, 1, 0)), Some((1, 1)));
        assert_eq!(selection_lines(text, r(3, 0, 3, 0)), None);
        assert_eq!(selection_lines("", r(0, 0, 0, 0)), None);
        // Trailing empty line is not a selectable logical line.
        assert_eq!(selection_lines("a\n", r(1, 0, 1, 0)), None);
    }

    #[test]
    fn full_change_text_uses_the_last_full_entry() {
        let params =
            json!({"contentChanges": [{"range": {}, "text": "partial"}, {"text": "whole"}]});
        assert_eq!(full_change_text(&params), Some("whole"));
        assert_eq!(full_change_text(&json!({"contentChanges": []})), None);
        assert_eq!(full_change_text(&json!({})), None);
    }

    #[test]
    fn uri_and_version_extraction() {
        let params = json!({"textDocument": {"uri": "file:///a.blood", "version": 4}});
        assert_eq!(uri_of(&params), Some("file:///a.blood"));
        assert_eq!(version_of(&params), Some(4));
        assert_eq!(uri_of(&json!({})), None);
        assert_eq!(version_of(&json!({"textDocument": {"uri": "x"}})), None);
    }
}
