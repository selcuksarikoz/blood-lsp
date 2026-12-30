//! Cached Blood symbol index backed by `blood map --read-only-store --json --sig --docs`
//! and on-demand `blood show --read-only-store --json --docs`.
//!
//! Provides fast in-memory path completion (`std.`, `std.sys.`, `std.sys.Fs.`,
//! workspace namespaces, and prelude types), per-segment hover documentation,
//! and generated read-only stdlib reference stubs for go-to-definition.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::features::is_keyword_word;
use crate::lexer::{Token, TokenKind};
use crate::text::{path_to_uri, LineIndex};

const MAP_TIMEOUT: Duration = Duration::from_secs(10);
const SHOW_TIMEOUT: Duration = Duration::from_millis(2_500);
const MAX_HOVER_LIST_ITEMS: usize = 24;

/// Prelude identifiers that resolve bare in Blood and map to `std.<Name>`.
const PRELUDE_TYPES: &[&str] = &[
    "Vec",
    "Option",
    "Result",
    "Map",
    "Set",
    "Ordering",
    "NotFound",
    "Malformed",
    "Overflow",
    "Box",
    "Shared",
    "Channel",
    "Sink",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolEntry {
    pub name: String,
    pub file: String,
    pub kind: String,
    pub visibility: String,
    pub sig: String,
    pub doc: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberEntry {
    pub name: String,
    pub ty: String,
    pub doc: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShowDetail {
    pub name: String,
    pub file: String,
    pub sig: String,
    pub doc: String,
    pub members: Vec<MemberEntry>,
}

/// Dotted identifier segment under the editor cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathSegmentAtCursor {
    /// Path up to and including the hovered segment (e.g. `std.sys` on `sys` in `std.sys.Fs.read_text`).
    pub target_path: String,
    /// Full dotted chain (e.g. `std.sys.Fs.read_text`).
    pub full_path: String,
    /// Number of segments in the full dotted chain.
    pub total_segments: usize,
    /// 0-based index of the segment under the cursor.
    pub segment_index: usize,
    /// Byte start offset of the segment under the cursor.
    pub start: usize,
    /// Byte end offset of the segment under the cursor.
    pub end: usize,
}

#[derive(Deserialize)]
struct MapResponse {
    #[serde(default)]
    sigs: Vec<RawMapSig>,
}

#[derive(Deserialize)]
struct RawMapSig {
    #[serde(default)]
    name: String,
    #[serde(default)]
    file: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    visibility: String,
    #[serde(default)]
    sig: String,
    #[serde(default)]
    doc: String,
}

#[derive(Deserialize)]
struct RawShowMember {
    #[serde(default)]
    name: String,
    #[serde(default)]
    ty: String,
    #[serde(default)]
    doc: String,
}

#[derive(Deserialize)]
struct RawShowItem {
    #[serde(default)]
    name: String,
    #[serde(default)]
    file: String,
    #[serde(default)]
    sig: String,
    #[serde(default)]
    doc: String,
    #[serde(default)]
    member_docs: Vec<RawShowMember>,
}

#[derive(Deserialize)]
struct RawShowResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    name: String,
    #[serde(default)]
    file: String,
    #[serde(default)]
    sig: String,
    #[serde(default)]
    doc: String,
    #[serde(default)]
    member_docs: Vec<RawShowMember>,
    #[serde(default)]
    items: Vec<RawShowItem>,
}

#[derive(Default)]
pub struct SymbolIndex {
    std_loaded: bool,
    std_symbols: HashMap<String, SymbolEntry>,
    ws_root: Option<PathBuf>,
    ws_symbols: HashMap<String, SymbolEntry>,
    /// Merged direct children for every dotted prefix (`""`, `"std"`, `"std.sys"`, `"std.sys.Fs"`, ...).
    children: HashMap<String, BTreeSet<String>>,
    /// Cached `blood show --json --docs` responses (`None` = negative cache).
    show_cache: HashMap<String, Option<ShowDetail>>,
    /// Lazily created temp directory for generated read-only stdlib reference stubs.
    stub_dir: Option<tempfile::TempDir>,
    /// Cached stub file paths for generated virtual files (relative key -> absolute path).
    stub_files: HashMap<String, PathBuf>,
}

impl SymbolIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn std_loaded(&self) -> bool {
        self.std_loaded
    }

    pub fn ws_root(&self) -> Option<&Path> {
        self.ws_root.as_deref()
    }

    pub fn set_std_symbols(&mut self, entries: Vec<SymbolEntry>) {
        self.std_symbols.clear();
        for entry in entries {
            if !entry.name.is_empty() {
                self.std_symbols.insert(entry.name.clone(), entry);
            }
        }
        self.std_loaded = true;
        self.rebuild_children();
    }

    pub fn set_workspace_symbols(&mut self, root: PathBuf, entries: Vec<SymbolEntry>) {
        self.ws_root = Some(root);
        self.ws_symbols.clear();
        for entry in entries {
            if !entry.name.is_empty() {
                self.ws_symbols.insert(entry.name.clone(), entry);
            }
        }
        self.rebuild_children();
    }

    /// Inserts a `blood show` result (or negative cache entry) and updates child links.
    pub fn insert_show(&mut self, symbol: String, detail: Option<ShowDetail>) {
        if let Some(ref d) = detail {
            for m in &d.members {
                if !m.name.is_empty() && !is_private_member(&m.ty) {
                    self.children
                        .entry(d.name.clone())
                        .or_default()
                        .insert(m.name.clone());
                }
            }
        }
        self.show_cache.insert(symbol, detail);
    }

    pub fn has_show_cached(&self, symbol: &str) -> bool {
        self.show_cache.contains_key(symbol)
    }

    fn rebuild_children(&mut self) {
        self.children.clear();
        for entry in self.std_symbols.values().chain(self.ws_symbols.values()) {
            if should_index_in_tree(entry) {
                insert_path_into_tree(&mut self.children, &entry.name);
            }
        }
        for detail in self.show_cache.values().flatten() {
            for m in &detail.members {
                if !m.name.is_empty() && !is_private_member(&m.ty) {
                    self.children
                        .entry(detail.name.clone())
                        .or_default()
                        .insert(m.name.clone());
                }
            }
        }
    }

    pub fn get_symbol(&self, name: &str) -> Option<&SymbolEntry> {
        self.ws_symbols
            .get(name)
            .or_else(|| self.std_symbols.get(name))
    }

    pub fn get_show(&self, name: &str) -> Option<&ShowDetail> {
        self.show_cache.get(name).and_then(Option::as_ref)
    }

    pub fn has_children(&self, prefix: &str) -> bool {
        self.children.get(prefix).is_some_and(|set| !set.is_empty())
    }

    /// Resolves a dotted path (supporting bare prelude types like `Vec` -> `std.Vec`
    /// and current-file `namespace` qualification when needed).
    pub fn resolve_container_path(&self, path: &str, doc_ns: Option<&str>) -> Option<String> {
        if self.has_children(path) || self.get_symbol(path).is_some() {
            return Some(path.to_string());
        }
        if !path.contains('.') {
            if let Some(ns) = doc_ns {
                let qualified = format!("{ns}.{path}");
                if self.has_children(&qualified) || self.get_symbol(&qualified).is_some() {
                    return Some(qualified);
                }
            }
            if PRELUDE_TYPES.contains(&path) {
                let std_path = format!("std.{path}");
                if self.has_children(&std_path) || self.get_symbol(&std_path).is_some() {
                    return Some(std_path);
                }
            }
        }
        None
    }

    /// Returns the symbol name that should be fetched via `blood show` to populate
    /// members or member docs for `path`, if it is not yet cached.
    pub fn missing_show_target(&self, path: &str, doc_ns: Option<&str>) -> Option<String> {
        let resolved = self
            .resolve_container_path(path, doc_ns)
            .unwrap_or_else(|| path.to_string());
        if let Some(sym) = self.get_symbol(&resolved) {
            if is_member_container_kind(&sym.kind) && !self.show_cache.contains_key(&sym.name) {
                return Some(sym.name.clone());
            }
        }
        if let Some((parent, _leaf)) = resolved.rsplit_once('.') {
            if let Some(parent_sym) = self.get_symbol(parent) {
                if is_member_container_kind(&parent_sym.kind)
                    && !self.show_cache.contains_key(&parent_sym.name)
                {
                    return Some(parent_sym.name.clone());
                }
            }
        }
        None
    }

    /// Looks up a member inside a cached `ShowDetail` (e.g. `std.sys.Fs.read_text` -> `(Fs detail, read_text member)`).
    pub fn find_member<'a>(&'a self, full_path: &str) -> Option<(&'a ShowDetail, &'a MemberEntry)> {
        let (parent, leaf) = full_path.rsplit_once('.')?;
        let detail = self.get_show(parent)?;
        let member = detail.members.iter().find(|m| m.name == leaf)?;
        Some((detail, member))
    }

    /// True when `path` resolves to a namespace, symbol, or cached member in this index.
    pub fn knows_path(&self, path: &str, doc_ns: Option<&str>) -> bool {
        if self.resolve_container_path(path, doc_ns).is_some() {
            return true;
        }
        if self.find_member(path).is_some() {
            return true;
        }
        if let Some((parent, _)) = path.rsplit_once('.') {
            if let Some(sym) = self.get_symbol(parent) {
                if is_member_container_kind(&sym.kind) {
                    return true;
                }
            }
        }
        false
    }

    /// Completes direct children under `dotted_prefix` (e.g. `std`, `std.sys`, `std.sys.Fs`,
    /// `blood_demo`, `Vec`, `Option`).
    pub fn complete_path(
        &self,
        dotted_prefix: &str,
        item_prefix: &str,
        doc_ns: Option<&str>,
        edit_range: &Value,
    ) -> Vec<Value> {
        let Some(resolved) = self.resolve_container_path(dotted_prefix, doc_ns) else {
            return Vec::new();
        };
        let Some(child_names) = self.children.get(&resolved) else {
            return Vec::new();
        };
        let owner_kind = self.get_symbol(&resolved).map(|s| s.kind.as_str());
        let owner_detail = self.get_show(&resolved);
        let prefix_lower = item_prefix.to_lowercase();

        let mut entries: Vec<(bool, u8, String, Value)> = Vec::new();
        for name in child_names {
            if !name.to_lowercase().starts_with(&prefix_lower) {
                continue;
            }
            let full = format!("{resolved}.{name}");
            let sym = self.get_symbol(&full);
            let member = owner_detail.and_then(|d| d.members.iter().find(|m| m.name == *name));
            let is_ns = self.has_children(&full);

            let (kind, sort_group, detail, doc) = if let Some(m) = member {
                let k = member_completion_kind(owner_kind, &m.ty);
                let det = if m.ty.is_empty() {
                    format!("{resolved}.{name}")
                } else {
                    m.ty.clone()
                };
                let doc = if m.doc.is_empty() {
                    None
                } else {
                    Some(m.doc.clone())
                };
                (k, 0u8, det, doc)
            } else if let Some(s) = sym {
                let k = symbol_completion_kind(&s.kind);
                let group = match s.kind.as_str() {
                    "service" | "trait" => 1,
                    "struct" | "enum" | "layer" | "type" => 2,
                    "fn" => 3,
                    "const" => 4,
                    _ => 5,
                };
                let det = if s.sig.is_empty() {
                    s.kind.clone()
                } else {
                    s.sig.clone()
                };
                let doc = if s.doc.is_empty() {
                    None
                } else {
                    Some(s.doc.clone())
                };
                (k, group, det, doc)
            } else if is_ns {
                let count = self.children.get(&full).map(BTreeSet::len).unwrap_or(0);
                let det = format!("namespace {full} ({count} items)");
                let doc = self.namespace_preview_markdown(&full);
                (9u8, 0u8, det, Some(doc))
            } else {
                continue;
            };

            let exact_case = name.starts_with(item_prefix);
            let sort_text = format!("{}_{}_{}", if exact_case { 0 } else { 1 }, sort_group, name);
            let mut item = json!({
                "label": name,
                "kind": kind,
                "detail": detail,
                "sortText": sort_text,
                "textEdit": {"range": edit_range, "newText": name},
            });
            if let Some(doc_md) = doc {
                item["documentation"] = json!({"kind": "markdown", "value": doc_md});
            }
            entries.push((!exact_case, sort_group, name.clone(), item));
        }

        entries.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        entries
            .into_iter()
            .take(1000)
            .map(|(_, _, _, item)| item)
            .collect()
    }

    /// Builds an LSP `Hover` value for the exact segment `seg`.
    pub fn hover_for_segment(
        &self,
        seg: &PathSegmentAtCursor,
        doc_ns: Option<&str>,
        text: &str,
        idx: &LineIndex,
    ) -> Option<Value> {
        let resolved = self
            .resolve_container_path(&seg.target_path, doc_ns)
            .unwrap_or_else(|| seg.target_path.clone());

        let md = if let Some((detail, member)) = self.find_member(&resolved) {
            format_member_hover(detail, member)
        } else if let Some(sym) = self.get_symbol(&resolved) {
            let show = self.get_show(&sym.name);
            let child_names = self.children.get(&sym.name);
            format_symbol_hover(sym, show, child_names)
        } else if self.has_children(&resolved) {
            self.format_namespace_hover(&resolved)
        } else {
            return None;
        };

        let (sl, sc) = idx.position(text, seg.start);
        let (el, ec) = idx.position(text, seg.end);
        Some(json!({
            "contents": {"kind": "markdown", "value": md},
            "range": {
                "start": {"line": sl, "character": sc},
                "end": {"line": el, "character": ec},
            }
        }))
    }

    fn namespace_preview_markdown(&self, ns: &str) -> String {
        let Some(children) = self.children.get(ns) else {
            return String::new();
        };
        let mut submodules = Vec::new();
        let mut items = Vec::new();
        for name in children {
            let full = format!("{ns}.{name}");
            if self.get_symbol(&full).is_none() && self.has_children(&full) {
                submodules.push(name.as_str());
            } else {
                items.push(name.as_str());
            }
        }
        let mut parts = Vec::new();
        if !submodules.is_empty() {
            parts.push(format!("**Submodules:** {}", format_code_list(&submodules)));
        }
        if !items.is_empty() {
            parts.push(format!("**Items:** {}", format_code_list(&items)));
        }
        parts.join("\n\n")
    }

    fn format_namespace_hover(&self, ns: &str) -> String {
        let count = self.children.get(ns).map(BTreeSet::len).unwrap_or(0);
        let mut md = format!("```blood\nnamespace {ns}\n```\n\n");
        if ns == "std" {
            md.push_str(&format!(
                "Blood standard library root namespace ({count} items)."
            ));
        } else if ns.starts_with("std.") {
            md.push_str(&format!(
                "Blood standard library namespace ({count} items)."
            ));
        } else {
            md.push_str(&format!("Workspace namespace ({count} items)."));
        }
        let preview = self.namespace_preview_markdown(ns);
        if !preview.is_empty() {
            md.push_str("\n\n---\n\n");
            md.push_str(&preview);
        }
        md
    }

    /// True if `uri` points inside our generated stdlib stub cache directory.
    pub fn is_stub_uri(&self, uri: &str) -> bool {
        let Some(dir) = self.stub_dir.as_ref() else {
            return false;
        };
        let prefix = path_to_uri(dir.path());
        uri.starts_with(&prefix)
    }

    /// Resolves go-to-definition for `seg`:
    /// - Workspace symbols jump to the real source file on disk.
    /// - `std` / `std.*` namespaces, symbols, and service/type members jump to
    ///   a generated read-only `.blood` reference stub positioned on the exact declaration.
    pub fn definition_for_segment(
        &mut self,
        seg: &PathSegmentAtCursor,
        doc_ns: Option<&str>,
    ) -> Option<Value> {
        let resolved = self
            .resolve_container_path(&seg.target_path, doc_ns)
            .unwrap_or_else(|| seg.target_path.clone());

        // 1. Workspace symbol with a real file on disk.
        if let Some(sym) = self.ws_symbols.get(&resolved).cloned() {
            if let Some(root) = self.ws_root.as_ref() {
                let candidate = root.join(&sym.file);
                if candidate.is_file() {
                    let leaf = sym.name.rsplit('.').next().unwrap_or(&sym.name);
                    let (line, col, end_col) =
                        find_declaration_in_file(&candidate, leaf).unwrap_or((0, 0, 0));
                    return Some(json!({
                        "uri": path_to_uri(&candidate),
                        "range": {
                            "start": {"line": line, "character": col},
                            "end": {"line": line, "character": end_col},
                        }
                    }));
                }
            }
        }

        // 2. Member of a std symbol (e.g. `std.sys.Fs.read_text`).
        if let Some((detail, member)) = self
            .find_member(&resolved)
            .map(|(d, m)| (d.clone(), m.clone()))
        {
            if detail.name.starts_with("std.") || detail.file.starts_with("std/") {
                return self.materialize_symbol_stub(
                    &detail.file,
                    &detail.name,
                    Some(&member.name),
                );
            }
        }

        // 3. Std symbol (e.g. `std.sys.Fs`, `std.num.parse_u64`, `std.sys.MemFs`).
        if let Some(sym) = self.std_symbols.get(&resolved).cloned() {
            let file_key = if sym.file.is_empty() {
                format!("{}.blood", sym.name.replace('.', "/"))
            } else {
                sym.file.clone()
            };
            return self.materialize_symbol_stub(&file_key, &sym.name, None);
        }

        // 4. Std namespace (e.g. `std`, `std.sys`, `std.num`).
        if (resolved == "std" || resolved.starts_with("std.")) && self.has_children(&resolved) {
            return self.materialize_namespace_stub(&resolved);
        }

        None
    }

    fn ensure_stub_dir(&mut self) -> Option<PathBuf> {
        if self.stub_dir.is_none() {
            let dir = tempfile::Builder::new()
                .prefix("blood-lsp-std-")
                .tempdir()
                .ok()?;
            self.stub_dir = Some(dir);
        }
        self.stub_dir.as_ref().map(|d| d.path().to_path_buf())
    }

    fn materialize_namespace_stub(&mut self, ns: &str) -> Option<Value> {
        let base = self.ensure_stub_dir()?;
        let rel = format!("{}/index.blood", ns.replace('.', "/"));
        let path = base.join(&rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).ok()?;
        }

        let children: Vec<String> = self
            .children
            .get(ns)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();

        let mut content = String::new();
        content.push_str("// Read-only Blood standard library reference generated by blood-lsp\n");
        let header_line = 1u32;
        content.push_str(&format!("namespace {ns}\n\n"));

        let mut submodules = Vec::new();
        let mut syms = Vec::new();
        for name in children {
            let full = format!("{ns}.{name}");
            if let Some(sym) = self.std_symbols.get(&full) {
                syms.push(sym.clone());
            } else if self.has_children(&full) {
                submodules.push(name);
            }
        }

        if !submodules.is_empty() {
            content.push_str("// Submodules\n");
            for sub in &submodules {
                let full = format!("{ns}.{sub}");
                let count = self.children.get(&full).map(BTreeSet::len).unwrap_or(0);
                content.push_str(&format!("// - {full} ({count} items)\n"));
            }
            content.push('\n');
        }

        for sym in syms {
            append_doc_comments(&mut content, &sym.doc, "");
            if !sym.file.is_empty() {
                content.push_str(&format!("// Source: {}\n", sym.file));
            }
            content.push_str(&sym.sig);
            content.push_str("\n\n");
        }

        fs::write(&path, &content).ok()?;
        self.stub_files.insert(rel, path.clone());
        let start_col = "namespace ".encode_utf16().count() as u32;
        let end_col = start_col + ns.encode_utf16().count() as u32;
        Some(json!({
            "uri": path_to_uri(&path),
            "range": {
                "start": {"line": header_line, "character": start_col},
                "end": {"line": header_line, "character": end_col},
            }
        }))
    }

    fn materialize_symbol_stub(
        &mut self,
        file_key: &str,
        target_symbol: &str,
        target_member: Option<&str>,
    ) -> Option<Value> {
        let base = self.ensure_stub_dir()?;
        let safe_rel = sanitize_stub_rel(file_key);
        let path = base.join(&safe_rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).ok()?;
        }

        // Gather all std symbols belonging to the same source file (sorted by name for determinism).
        let mut file_syms: BTreeMap<String, SymbolEntry> = BTreeMap::new();
        for sym in self.std_symbols.values() {
            if sym.file == file_key && sym.kind != "impl" {
                file_syms.insert(sym.name.clone(), sym.clone());
            }
        }
        if !file_syms.contains_key(target_symbol) {
            if let Some(detail) = self.get_show(target_symbol) {
                file_syms.insert(
                    detail.name.clone(),
                    SymbolEntry {
                        name: detail.name.clone(),
                        file: detail.file.clone(),
                        kind: String::new(),
                        visibility: "pub".into(),
                        sig: detail.sig.clone(),
                        doc: detail.doc.clone(),
                    },
                );
            }
        }

        let mut content = String::new();
        content.push_str("// Read-only Blood standard library reference generated by blood-lsp\n");
        content.push_str(&format!("// Source: {file_key}\n\n"));

        let mut target_loc: Option<(u32, u32, u32)> = None;

        for (name, sym) in &file_syms {
            let show = self.get_show(name).cloned();
            let doc = show
                .as_ref()
                .map(|d| d.doc.as_str())
                .filter(|d| !d.is_empty())
                .unwrap_or(sym.doc.as_str());
            let sig = show
                .as_ref()
                .map(|d| d.sig.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(sym.sig.as_str());

            append_doc_comments(&mut content, doc, "");
            let sig_line = content.bytes().filter(|&b| b == b'\n').count() as u32;
            let highlight_token = name.rsplit('.').next().unwrap_or(name);
            let (col, end_col) = token_utf16_span(sig, name)
                .or_else(|| token_utf16_span(sig, highlight_token))
                .unwrap_or((0, sig.encode_utf16().count() as u32));

            if name == target_symbol && target_member.is_none() {
                target_loc = Some((sig_line, col, end_col));
            }

            let members: Vec<&MemberEntry> = show
                .as_ref()
                .map(|d| {
                    d.members
                        .iter()
                        .filter(|m| !is_private_member(&m.ty))
                        .collect()
                })
                .unwrap_or_default();

            if members.is_empty() {
                content.push_str(sig);
                content.push_str("\n\n");
            } else {
                content.push_str(sig);
                content.push_str(" {\n");
                for m in &members {
                    append_doc_comments(&mut content, &m.doc, "    ");
                    let m_line = content.bytes().filter(|&b| b == b'\n').count() as u32;
                    let rendered = render_member_line(m);
                    content.push_str("    ");
                    content.push_str(&rendered);
                    content.push('\n');
                    if name == target_symbol && target_member == Some(m.name.as_str()) {
                        let (mc, me) = token_utf16_span(&rendered, &m.name)
                            .map(|(c, e)| (c + 4, e + 4))
                            .unwrap_or((4, 4 + m.name.encode_utf16().count() as u32));
                        target_loc = Some((m_line, mc, me));
                    }
                }
                content.push_str("}\n\n");
            }
        }

        fs::write(&path, &content).ok()?;
        self.stub_files.insert(safe_rel, path.clone());
        let (line, sc, ec) = target_loc.unwrap_or((0, 0, 0));
        Some(json!({
            "uri": path_to_uri(&path),
            "range": {
                "start": {"line": line, "character": sc},
                "end": {"line": line, "character": ec},
            }
        }))
    }
}

// ---------------------------------------------------------------------------
// External CLI runners (`blood map` / `blood show`)
// ---------------------------------------------------------------------------

pub fn fetch_map_symbols(
    blood: &str,
    root: &Path,
    glob: Option<&str>,
    cancelled: &AtomicBool,
) -> Result<Vec<SymbolEntry>, String> {
    let mut cmd = Command::new(blood);
    cmd.args(["map", "--read-only-store", "--json", "--sig", "--docs"]);
    if let Some(g) = glob {
        cmd.arg(g);
    }
    cmd.current_dir(root);
    let out = crate::process::output(&mut cmd, Instant::now() + MAP_TIMEOUT, cancelled)
        .map_err(|e| format!("failed to run `{blood} map`: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_map_json(&stdout)
}

pub fn fetch_show_detail(
    blood: &str,
    root: &Path,
    symbol: &str,
    cancelled: &AtomicBool,
) -> Result<Option<ShowDetail>, String> {
    let mut cmd = Command::new(blood);
    cmd.args(["show", "--read-only-store", "--json", "--docs", symbol]);
    cmd.current_dir(root);
    let out = crate::process::output(&mut cmd, Instant::now() + SHOW_TIMEOUT, cancelled)
        .map_err(|e| format!("failed to run `{blood} show {symbol}`: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_show_json(&stdout, symbol)
}

pub fn parse_map_json(stdout: &str) -> Result<Vec<SymbolEntry>, String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err("blood map produced no output".into());
    }
    let resp: MapResponse =
        serde_json::from_str(trimmed).map_err(|e| format!("invalid blood map JSON: {e}"))?;
    Ok(resp
        .sigs
        .into_iter()
        .filter(|s| !s.name.is_empty())
        .map(|s| SymbolEntry {
            name: s.name,
            file: s.file,
            kind: s.kind,
            visibility: s.visibility,
            sig: s.sig,
            doc: s.doc,
        })
        .collect())
}

pub fn parse_show_json(stdout: &str, requested: &str) -> Result<Option<ShowDetail>, String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let resp: RawShowResponse =
        serde_json::from_str(trimmed).map_err(|e| format!("invalid blood show JSON: {e}"))?;
    if !resp.items.is_empty() {
        let item = resp
            .items
            .into_iter()
            .find(|i| i.name == requested)
            .or(None);
        return Ok(item.map(|i| ShowDetail {
            name: i.name,
            file: i.file,
            sig: i.sig,
            doc: i.doc,
            members: i
                .member_docs
                .into_iter()
                .filter(|m| !m.name.is_empty())
                .map(|m| MemberEntry {
                    name: m.name,
                    ty: m.ty,
                    doc: m.doc,
                })
                .collect(),
        }));
    }
    if !resp.ok || resp.name.is_empty() {
        return Ok(None);
    }
    Ok(Some(ShowDetail {
        name: resp.name,
        file: resp.file,
        sig: resp.sig,
        doc: resp.doc,
        members: resp
            .member_docs
            .into_iter()
            .filter(|m| !m.name.is_empty())
            .map(|m| MemberEntry {
                name: m.name,
                ty: m.ty,
                doc: m.doc,
            })
            .collect(),
    }))
}

// ---------------------------------------------------------------------------
// Token & Path extraction helpers
// ---------------------------------------------------------------------------

/// Extracts the `namespace foo.bar` declaration at the top of a document.
pub fn document_namespace(tokens: &[Token]) -> Option<String> {
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Newline))
        .collect();
    let idx = ts
        .iter()
        .position(|t| t.kind == TokenKind::Ident && t.text == "namespace")?;
    let mut parts = Vec::new();
    let mut i = idx + 1;
    while let Some(tok) = ts.get(i) {
        if tok.kind != TokenKind::Ident {
            break;
        }
        parts.push(tok.text.as_str());
        i += 1;
        if ts.get(i).is_some_and(|t| t.is_punct(".")) {
            i += 1;
        } else {
            break;
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("."))
    }
}

/// Extracts a dotted identifier chain immediately before the `.` ending at
/// `prefix_start` (e.g. `std.sys.Fs.|` -> `Some("std.sys.Fs")`).
pub fn dotted_path_before_dot(tokens: &[Token], prefix_start: usize) -> Option<String> {
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| t.kind != TokenKind::Comment)
        .collect();
    let dot = ts
        .iter()
        .position(|t| t.end == prefix_start && t.is_punct("."))?;
    let mut segments: Vec<&str> = Vec::new();
    let mut cursor = dot;
    loop {
        let ident_idx = cursor.checked_sub(1)?;
        let tok = ts[ident_idx];
        if tok.kind != TokenKind::Ident || is_keyword_word(&tok.text) {
            return None;
        }
        segments.push(tok.text.as_str());
        if ident_idx > 0 && ts[ident_idx - 1].is_punct(".") {
            cursor = ident_idx - 1;
        } else {
            break;
        }
    }
    segments.reverse();
    Some(segments.join("."))
}

/// Finds the identifier segment at `offset` and expands it across adjacent `.`
/// separators (within the same expression) into a `PathSegmentAtCursor`.
pub fn qualified_segment_at_offset(tokens: &[Token], offset: usize) -> Option<PathSegmentAtCursor> {
    // Keep newlines out of chains so a newline breaks adjacent identifiers, but
    // ignore comments.
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| t.kind != TokenKind::Comment)
        .collect();

    let mut inside_idx: Option<usize> = None;
    let mut edge_idx: Option<usize> = None;
    for (i, tok) in ts.iter().enumerate() {
        if tok.kind != TokenKind::Ident || is_keyword_word(&tok.text) {
            continue;
        }
        if tok.start <= offset && offset < tok.end {
            inside_idx = Some(i);
            break;
        }
        if edge_idx.is_none() && offset == tok.end {
            edge_idx = Some(i);
        }
    }
    let idx = inside_idx.or(edge_idx)?;

    // Walk left over `. Ident` pairs.
    let mut left_indices = vec![idx];
    let mut cur = idx;
    while cur >= 2 && ts[cur - 1].is_punct(".") {
        let prev = ts[cur - 2];
        if prev.kind == TokenKind::Ident && !is_keyword_word(&prev.text) {
            left_indices.push(cur - 2);
            cur -= 2;
        } else {
            break;
        }
    }
    left_indices.reverse();
    let segment_index = left_indices.len() - 1;

    // Walk right over `. Ident` pairs.
    let mut all_indices = left_indices;
    let mut cur = idx;
    while cur + 2 < ts.len() && ts[cur + 1].is_punct(".") {
        let next = ts[cur + 2];
        if next.kind == TokenKind::Ident && !is_keyword_word(&next.text) {
            all_indices.push(cur + 2);
            cur += 2;
        } else {
            break;
        }
    }

    let target_path: String = all_indices[..=segment_index]
        .iter()
        .map(|&i| ts[i].text.as_str())
        .collect::<Vec<_>>()
        .join(".");
    let full_path: String = all_indices
        .iter()
        .map(|&i| ts[i].text.as_str())
        .collect::<Vec<_>>()
        .join(".");

    let tok = ts[idx];
    Some(PathSegmentAtCursor {
        target_path,
        full_path,
        total_segments: all_indices.len(),
        segment_index,
        start: tok.start,
        end: tok.end,
    })
}

// ---------------------------------------------------------------------------
// Formatting & utility helpers
// ---------------------------------------------------------------------------

fn should_index_in_tree(entry: &SymbolEntry) -> bool {
    if entry.kind == "impl" {
        return false;
    }
    if entry.name.starts_with("std.") && entry.visibility == "priv" {
        return false;
    }
    true
}

fn is_member_container_kind(kind: &str) -> bool {
    matches!(kind, "service" | "struct" | "enum" | "trait" | "layer")
}

fn is_private_member(ty: &str) -> bool {
    ty.trim_start().starts_with("priv ")
}

fn insert_path_into_tree(children: &mut HashMap<String, BTreeSet<String>>, full_name: &str) {
    let parts: Vec<&str> = full_name.split('.').collect();
    if parts.is_empty() {
        return;
    }
    children
        .entry(String::new())
        .or_default()
        .insert(parts[0].to_string());
    let mut prefix = parts[0].to_string();
    for seg in &parts[1..] {
        children
            .entry(prefix.clone())
            .or_default()
            .insert((*seg).to_string());
        prefix.push('.');
        prefix.push_str(seg);
    }
}

fn symbol_completion_kind(kind: &str) -> u8 {
    match kind {
        "fn" => 3,
        "service" | "trait" => 8,
        "struct" | "layer" => 22,
        "enum" => 13,
        "const" => 21,
        "type" => 7,
        _ => 9,
    }
}

fn member_completion_kind(owner_kind: Option<&str>, ty: &str) -> u8 {
    if ty.trim_start().starts_with("fn ") || ty.trim_start().starts_with("priv fn ") {
        2 // Method
    } else if owner_kind == Some("enum") {
        20 // EnumMember
    } else {
        5 // Field
    }
}

fn format_code_list(items: &[&str]) -> String {
    let shown: Vec<String> = items
        .iter()
        .take(MAX_HOVER_LIST_ITEMS)
        .map(|s| format!("`{s}`"))
        .collect();
    if items.len() > MAX_HOVER_LIST_ITEMS {
        format!(
            "{}, *+{} more*",
            shown.join(", "),
            items.len() - MAX_HOVER_LIST_ITEMS
        )
    } else {
        shown.join(", ")
    }
}

fn format_symbol_hover(
    sym: &SymbolEntry,
    show: Option<&ShowDetail>,
    child_names: Option<&BTreeSet<String>>,
) -> String {
    let sig = show
        .map(|d| d.sig.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(sym.sig.as_str());
    let doc = show
        .map(|d| d.doc.as_str())
        .filter(|d| !d.is_empty())
        .unwrap_or(sym.doc.as_str());
    let file = show
        .map(|d| d.file.as_str())
        .filter(|f| !f.is_empty())
        .unwrap_or(sym.file.as_str());

    let mut md = format!("```blood\n{sig}\n```");
    if !file.is_empty() {
        md.push_str(&format!("\n\n*Defined in `{file}`*"));
    }
    if !doc.is_empty() {
        md.push_str("\n\n---\n\n");
        md.push_str(doc.trim());
    }
    if let Some(d) = show {
        let member_names: Vec<&str> = d
            .members
            .iter()
            .filter(|m| !is_private_member(&m.ty))
            .map(|m| m.name.as_str())
            .collect();
        if !member_names.is_empty() {
            let label = match sym.kind.as_str() {
                "service" | "trait" => "Operations",
                "enum" => "Variants",
                "struct" => "Fields",
                _ => "Members",
            };
            md.push_str(&format!(
                "\n\n**{label}:** {}",
                format_code_list(&member_names)
            ));
        }
    } else if let Some(children) = child_names.filter(|c| !c.is_empty()) {
        let names: Vec<&str> = children.iter().map(String::as_str).collect();
        md.push_str(&format!("\n\n**Members:** {}", format_code_list(&names)));
    }
    md
}

fn format_member_hover(detail: &ShowDetail, member: &MemberEntry) -> String {
    let header = qualify_member_sig(&detail.name, member);
    let mut md = format!("```blood\n{header}\n```");
    if detail.file.is_empty() {
        md.push_str(&format!("\n\n*Member of `{}`*", detail.name));
    } else {
        md.push_str(&format!(
            "\n\n*Member of `{}` (`{}`)*",
            detail.name, detail.file
        ));
    }
    if !member.doc.is_empty() {
        md.push_str("\n\n---\n\n");
        md.push_str(member.doc.trim());
    }
    md
}

fn qualify_member_sig(owner: &str, member: &MemberEntry) -> String {
    let ty = member.ty.trim();
    if let Some(rest) = ty.strip_prefix("fn ") {
        format!("fn {owner}.{rest}")
    } else if ty.is_empty() {
        format!("{owner}.{}", member.name)
    } else if ty.starts_with('{') {
        format!("{owner}.{} {ty}", member.name)
    } else {
        format!("{owner}.{}: {ty}", member.name)
    }
}

fn render_member_line(member: &MemberEntry) -> String {
    let ty = member.ty.trim();
    if ty.is_empty() {
        member.name.clone()
    } else if ty.starts_with("fn ") || ty.starts_with("priv fn ") {
        ty.to_string()
    } else if ty.starts_with('{') {
        format!("{} {ty}", member.name)
    } else {
        format!("{}: {ty}", member.name)
    }
}

fn append_doc_comments(out: &mut String, doc: &str, indent: &str) {
    let trimmed = doc.trim();
    if trimmed.is_empty() {
        return;
    }
    for line in trimmed.lines() {
        out.push_str(indent);
        if line.is_empty() {
            out.push_str("///\n");
        } else {
            out.push_str("/// ");
            out.push_str(line);
            out.push('\n');
        }
    }
}

fn sanitize_stub_rel(file_key: &str) -> String {
    let parts: Vec<&str> = file_key
        .split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .collect();
    if parts.is_empty() {
        "std/symbol.blood".to_string()
    } else {
        parts.join("/")
    }
}

fn token_utf16_span(line: &str, needle: &str) -> Option<(u32, u32)> {
    let pos = line.find(needle)?;
    let start = line[..pos].encode_utf16().count() as u32;
    let end = start + needle.encode_utf16().count() as u32;
    Some((start, end))
}

fn find_declaration_in_file(path: &Path, name: &str) -> Option<(u32, u32, u32)> {
    let text = fs::read_to_string(path).ok()?;
    let tokens = crate::lexer::lex(&text);
    let ts: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Newline))
        .collect();
    let idx = LineIndex::new(&text);
    for (i, tok) in ts.iter().enumerate() {
        if tok.kind == TokenKind::Ident && tok.text == name {
            if let Some(prev) = i.checked_sub(1).and_then(|p| ts.get(p)) {
                if matches!(
                    prev.text.as_str(),
                    "fn" | "struct" | "enum" | "service" | "layer" | "trait" | "const" | "type"
                ) {
                    let (sl, sc) = idx.position(&text, tok.start);
                    let (_, ec) = idx.position(&text, tok.end);
                    return Some((sl, sc, ec));
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::lex;

    fn sample_index() -> SymbolIndex {
        let mut idx = SymbolIndex::new();
        idx.set_std_symbols(vec![
            SymbolEntry {
                name: "std.sys.Fs".into(),
                file: "std/sys/fs.blood".into(),
                kind: "service".into(),
                visibility: "pub".into(),
                sig: "shareable service std.sys.Fs default SystemFs".into(),
                doc: "Host filesystem access.".into(),
            },
            SymbolEntry {
                name: "std.sys.MemFs".into(),
                file: "std/sys/memfs.blood".into(),
                kind: "layer".into(),
                visibility: "pub".into(),
                sig: "layer std.sys.MemFs: Fs".into(),
                doc: "In-memory filesystem.".into(),
            },
            SymbolEntry {
                name: "std.sys.Fs.copy_file".into(),
                file: "std/sys/fs.blood".into(),
                kind: "fn".into(),
                visibility: "pub".into(),
                sig: "fn std.sys.Fs.copy_file(r#from: str, to: str) -> u64".into(),
                doc: "Copies a file.".into(),
            },
            SymbolEntry {
                name: "std.sys.Fs.Eq_for_Lock".into(),
                file: "std/sys/fs.blood".into(),
                kind: "impl".into(),
                visibility: "pub".into(),
                sig: "impl std.Eq for Lock".into(),
                doc: String::new(),
            },
            SymbolEntry {
                name: "std.num.parse_u64".into(),
                file: "std/num.blood".into(),
                kind: "fn".into(),
                visibility: "pub".into(),
                sig: "fn std.num.parse_u64(s: str) -> u64 fails { std.Overflow, std.Malformed }"
                    .into(),
                doc: "Parses an unsigned 64-bit integer.".into(),
            },
            SymbolEntry {
                name: "std.Vec".into(),
                file: "std/vec.blood".into(),
                kind: "struct".into(),
                visibility: "pub".into(),
                sig: "struct std.Vec<T>".into(),
                doc: "Growable array.".into(),
            },
            SymbolEntry {
                name: "std.Vec.new".into(),
                file: "std/vec.blood".into(),
                kind: "fn".into(),
                visibility: "pub".into(),
                sig: "fn std.Vec.new<T>() -> std.Vec<T>".into(),
                doc: "Creates an empty vector.".into(),
            },
        ]);
        idx.insert_show(
            "std.sys.Fs".into(),
            Some(ShowDetail {
                name: "std.sys.Fs".into(),
                file: "std/sys/fs.blood".into(),
                sig: "shareable service std.sys.Fs default SystemFs".into(),
                doc: "Host filesystem access.".into(),
                members: vec![
                    MemberEntry {
                        name: "read_text".into(),
                        ty: "fn read_text(path: str) -> str fails { IoError, std.Malformed }"
                            .into(),
                        doc: "Reads a UTF-8 file.".into(),
                    },
                    MemberEntry {
                        name: "read_prealloc_fd".into(),
                        ty: "priv fn read_prealloc_fd(_fd: std.os.Fd) -> u64".into(),
                        doc: "Internal.".into(),
                    },
                ],
            }),
        );
        idx
    }

    #[test]
    fn extracts_dotted_prefix_and_segments_under_cursor() {
        let src = "namespace blood_demo\n\npub fn read_limit() -> u64 needs { std.sys.Fs } {\n    let text = std.sys.Fs.read_text(\"limit.txt\") ?? \"10\"\n}\n";
        let toks = lex(src);
        assert_eq!(document_namespace(&toks).as_deref(), Some("blood_demo"));

        let call = src.find("std.sys.Fs.read_text").unwrap();
        let on_std = qualified_segment_at_offset(&toks, call + 1).unwrap();
        assert_eq!(on_std.target_path, "std");
        assert_eq!(on_std.full_path, "std.sys.Fs.read_text");
        assert_eq!(on_std.total_segments, 4);
        assert_eq!(on_std.segment_index, 0);

        let on_sys = qualified_segment_at_offset(&toks, call + 5).unwrap();
        assert_eq!(on_sys.target_path, "std.sys");
        assert_eq!(on_sys.segment_index, 1);

        let on_fs = qualified_segment_at_offset(&toks, call + 9).unwrap();
        assert_eq!(on_fs.target_path, "std.sys.Fs");
        assert_eq!(on_fs.segment_index, 2);

        let on_read = qualified_segment_at_offset(&toks, call + 13).unwrap();
        assert_eq!(on_read.target_path, "std.sys.Fs.read_text");
        assert_eq!(on_read.segment_index, 3);

        let dot_src = "fn f() {\n    std.sys.Fs.rea\n}\n";
        let dot_toks = lex(dot_src);
        let prefix_start = dot_src.find("rea").unwrap();
        assert_eq!(
            dotted_path_before_dot(&dot_toks, prefix_start).as_deref(),
            Some("std.sys.Fs")
        );
    }

    #[test]
    fn completes_std_namespaces_services_and_prelude_types() {
        let idx = sample_index();
        let range =
            json!({"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 4}});

        let std_items = idx.complete_path("std", "", None, &range);
        let std_labels: Vec<&str> = std_items
            .iter()
            .map(|v| v["label"].as_str().unwrap())
            .collect();
        assert!(std_labels.contains(&"sys"), "{std_labels:?}");
        assert!(std_labels.contains(&"num"), "{std_labels:?}");
        assert!(std_labels.contains(&"Vec"), "{std_labels:?}");

        let sys_items = idx.complete_path("std.sys", "", None, &range);
        let sys_labels: Vec<&str> = sys_items
            .iter()
            .map(|v| v["label"].as_str().unwrap())
            .collect();
        assert_eq!(sys_labels, vec!["Fs", "MemFs"]);

        let fs_items = idx.complete_path("std.sys.Fs", "", None, &range);
        let fs_labels: Vec<&str> = fs_items
            .iter()
            .map(|v| v["label"].as_str().unwrap())
            .collect();
        assert!(fs_labels.contains(&"read_text"), "{fs_labels:?}");
        assert!(fs_labels.contains(&"copy_file"), "{fs_labels:?}");
        assert!(
            !fs_labels.contains(&"read_prealloc_fd"),
            "priv members hidden"
        );
        assert!(!fs_labels.contains(&"Eq_for_Lock"), "impls hidden");

        // Bare prelude type `Vec.` resolves to `std.Vec.*`.
        let vec_items = idx.complete_path("Vec", "", None, &range);
        assert_eq!(vec_items.len(), 1);
        assert_eq!(vec_items[0]["label"], "new");
    }

    #[test]
    fn hovers_each_segment_independently() {
        let idx = sample_index();
        let src = "let text = std.sys.Fs.read_text(\"limit.txt\")\n";
        let toks = lex(src);
        let line_idx = LineIndex::new(src);
        let base = src.find("std.sys.Fs.read_text").unwrap();

        let h_std = idx
            .hover_for_segment(
                &qualified_segment_at_offset(&toks, base + 1).unwrap(),
                None,
                src,
                &line_idx,
            )
            .unwrap();
        assert!(h_std["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("namespace std"));

        let h_sys = idx
            .hover_for_segment(
                &qualified_segment_at_offset(&toks, base + 5).unwrap(),
                None,
                src,
                &line_idx,
            )
            .unwrap();
        assert!(h_sys["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("namespace std.sys"));
        assert!(h_sys["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("`Fs`"));

        let h_fs = idx
            .hover_for_segment(
                &qualified_segment_at_offset(&toks, base + 9).unwrap(),
                None,
                src,
                &line_idx,
            )
            .unwrap();
        assert!(h_fs["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("shareable service std.sys.Fs"));

        let h_read = idx
            .hover_for_segment(
                &qualified_segment_at_offset(&toks, base + 14).unwrap(),
                None,
                src,
                &line_idx,
            )
            .unwrap();
        assert!(h_read["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("fn std.sys.Fs.read_text(path: str) -> str"));
        assert!(h_read["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("Reads a UTF-8 file."));
    }

    #[test]
    fn definition_materializes_stdlib_stubs_at_exact_lines() {
        let mut idx = sample_index();
        let src = "let text = std.sys.Fs.read_text(\"limit.txt\")\n";
        let toks = lex(src);
        let base = src.find("std.sys.Fs.read_text").unwrap();

        let def_sys = idx
            .definition_for_segment(&qualified_segment_at_offset(&toks, base + 5).unwrap(), None)
            .unwrap();
        let sys_uri = def_sys["uri"].as_str().unwrap();
        assert!(sys_uri.ends_with("std/sys/index.blood"), "{sys_uri}");
        assert!(idx.is_stub_uri(sys_uri));

        let def_read = idx
            .definition_for_segment(
                &qualified_segment_at_offset(&toks, base + 14).unwrap(),
                None,
            )
            .unwrap();
        let fs_uri = def_read["uri"].as_str().unwrap();
        assert!(fs_uri.ends_with("std/sys/fs.blood"), "{fs_uri}");
        let fs_path = crate::text::uri_to_path(fs_uri).unwrap();
        let stub = fs::read_to_string(fs_path).unwrap();
        let line = def_read["range"]["start"]["line"].as_u64().unwrap() as usize;
        let target_line = stub.lines().nth(line).unwrap();
        assert!(
            target_line.contains("fn read_text(path: str)"),
            "line {line}: {target_line}\n{stub}"
        );
    }

    #[test]
    fn parses_real_map_and_show_json_shapes() {
        let map_json = r#"{"sigs":[{"name":"std.sys.Fs","file":"std/sys/fs.blood","kind":"service","visibility":"pub","sig":"shareable service std.sys.Fs","doc":"Host FS"}]}"#;
        let syms = parse_map_json(map_json).unwrap();
        assert_eq!(syms.len(), 1);
        assert_eq!(syms[0].name, "std.sys.Fs");

        let show_single = r#"{"ok":true,"name":"std.sys.Fs","file":"std/sys/fs.blood","sig":"shareable service std.sys.Fs","doc":"Host FS","member_docs":[{"name":"read_text","ty":"fn read_text(path: str) -> str","doc":"Reads text."}]}"#;
        let detail = parse_show_json(show_single, "std.sys.Fs").unwrap().unwrap();
        assert_eq!(detail.members.len(), 1);
        assert_eq!(detail.members[0].name, "read_text");

        let show_multi = r#"{"ok":false,"count":1,"items":[{"name":"std.Option","file":"std/option.blood","sig":"enum std.Option<T>","doc":"Opt","member_docs":[{"name":"None","doc":""},{"name":"Some","ty":"{ value: T }","doc":""}]}]}"#;
        let opt = parse_show_json(show_multi, "std.Option").unwrap().unwrap();
        assert_eq!(opt.members.len(), 2);
        assert_eq!(opt.members[0].name, "None");
    }
}
