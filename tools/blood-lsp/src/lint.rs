//! Runs `blood lint --json` / `blood lint --fix --json`, turns findings into
//! LSP diagnostics and computes minimal text edits for `--fix`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use crate::text::LineIndex;
use crate::types::{Position, Range, TextEdit};

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct LintSpan {
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub byte_lo: Option<u64>,
    #[serde(default)]
    pub byte_hi: Option<u64>,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub col: Option<u32>,
    #[serde(default)]
    pub snippet: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct LintFinding {
    #[serde(default)]
    pub rule: String,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub def_name: Option<String>,
    #[serde(default)]
    pub span: LintSpan,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub suggestion: Option<String>,
    #[serde(default)]
    pub fixable: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct LintReport {
    #[serde(default)]
    #[allow(dead_code)] // sanity-checked in tests; kept for completeness
    pub schema_version: Option<u32>,
    #[serde(default)]
    pub findings: Vec<LintFinding>,
}

/// A lint finding projected onto the current document plus its LSP diagnostic.
#[derive(Clone, Debug)]
pub struct LintDiagnostic {
    pub rule: String,
    pub fixable: bool,
    pub message: String,
    pub suggestion: Option<String>,
    pub range: Range,
    /// Raw byte span in the linted document (kept for tests and future use).
    #[allow(dead_code)]
    pub byte_lo: usize,
    #[allow(dead_code)]
    pub byte_hi: usize,
    pub diagnostic: Value,
}

/// LSP `DiagnosticSeverity` for a Blood lint severity string; `advice` maps to
/// `Hint` so it stays visually distinct from correctness warnings.
pub fn severity_code(severity: Option<&str>) -> u8 {
    match severity.unwrap_or("warning").to_ascii_lowercase().as_str() {
        "error" => 1,
        "warning" => 2,
        "info" | "information" => 3,
        "advice" | "hint" => 4,
        _ => 2,
    }
}

/// Parses the stdout of `blood lint --json`. Check failures print a query-v2
/// object without `findings`, which parses as an empty report.
pub fn parse_lint_json(stdout: &str) -> Result<LintReport, String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err("blood lint produced no output".into());
    }
    let v: Value = serde_json::from_str(trimmed).map_err(|e| format!("invalid lint JSON: {e}"))?;
    if v.get("findings").is_none() {
        // Either a clean query-v2 check failure or an `{"ok":false,"error":...}` object.
        return Ok(LintReport::default());
    }
    serde_json::from_value::<LintReport>(v).map_err(|e| format!("unexpected lint JSON shape: {e}"))
}

/// Projects a finding onto `text` (the document content lint ran against).
pub fn finding_to_diagnostic(f: &LintFinding, text: &str, idx: &LineIndex) -> LintDiagnostic {
    let len = text.len();
    let span_range = match (f.span.byte_lo, f.span.byte_hi) {
        (Some(lo), Some(hi)) => {
            let lo = (lo as usize).min(len);
            let hi = (hi as usize).min(len).max(lo);
            Some((lo, hi))
        }
        _ => None,
    };
    let (byte_lo, byte_hi) = match span_range {
        Some(r) => r,
        None => {
            // Fall back to the 1-based `line` / `col` fields.
            let line = f.span.line.unwrap_or(1).saturating_sub(1);
            let col = f.span.col.unwrap_or(1).saturating_sub(1);
            let start = idx.offset(text, line, col);
            let line_end = {
                let s = idx.line_start(line as usize);
                let mut e = if (line as usize) + 1 < idx.line_count() {
                    idx.line_start(line as usize + 1)
                } else {
                    len
                };
                while e > s && matches!(text.as_bytes()[e - 1], b'\n' | b'\r') {
                    e -= 1;
                }
                e
            };
            let mut end = start;
            if end < line_end {
                if let Some(ch) = text[end..line_end].chars().next() {
                    end += ch.len_utf8();
                }
            }
            (start, end.max(start))
        }
    };
    let (sl, sc) = idx.position(text, byte_lo);
    let (el, ec) = idx.position(text, byte_hi);
    let range = Range {
        start: Position {
            line: sl,
            character: sc,
        },
        end: Position {
            line: el,
            character: ec,
        },
    };
    let mut message = if f.message.trim().is_empty() {
        format!("lint finding {}", f.rule)
    } else {
        f.message.trim().to_string()
    };
    if let Some(s) = f
        .suggestion
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        message.push_str("\n\nSuggestion: ");
        message.push_str(s);
    }
    let diagnostic = serde_json::json!({
        "range": range.to_value(),
        "severity": severity_code(f.severity.as_deref()),
        "code": f.rule,
        "source": "blood-lint",
        "message": message,
        "data": {
            "rule": f.rule,
            "tier": f.tier,
            "fixable": f.fixable,
            "defName": f.def_name,
        },
    });
    LintDiagnostic {
        rule: f.rule.clone(),
        fixable: f.fixable,
        message: f.message.trim().to_string(),
        suggestion: f.suggestion.clone(),
        range,
        byte_lo,
        byte_hi,
        diagnostic,
    }
}

/// Walks up from `path` looking for a directory with `package.blood` or
/// `workspace.blood`. `blood lint` resolves its project from the current
/// directory, so this directory becomes the command's cwd.
pub fn find_project_root(start: &Path) -> Option<PathBuf> {
    let mut dir = if start.is_dir() {
        Some(start)
    } else {
        start.parent()
    };
    while let Some(d) = dir {
        if d.join("package.blood").is_file() || d.join("workspace.blood").is_file() {
            return Some(d.to_path_buf());
        }
        dir = d.parent();
    }
    None
}

/// Invokes `<blood> lint --json <file>` with `cwd = root`.
pub fn run_lint(
    blood: &str,
    root: &Path,
    file: &Path,
    timeout: Duration,
    cancelled: &AtomicBool,
) -> Result<Vec<LintFinding>, String> {
    let out = crate::process::output(
        Command::new(blood)
            .arg("lint")
            .arg("--json")
            .arg(file.canonicalize().unwrap_or_else(|_| file.to_path_buf()))
            .current_dir(root),
        Instant::now() + timeout,
        cancelled,
    )
    .map_err(|e| format!("failed to run {blood}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if stdout.trim().is_empty() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("blood lint produced no output: {}", stderr.trim()));
    }
    Ok(parse_lint_json(&stdout)?.findings)
}

/// Copy only source/configuration files; never follow links out of the snapshot.
/// Limits also bound traversal work for accidentally selected large roots.
fn copy_sources(
    src: &Path,
    dst: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
    budget: &mut (usize, u64),
) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return Err(std::io::Error::other("snapshot cancelled or timed out"));
        }
        let entry = entry?;
        budget.0 += 1;
        if budget.0 > 10000 {
            return Err(std::io::Error::other("snapshot exceeds 10000 entries"));
        }
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some(".git" | "target" | ".blood" | "node_modules")
        ) {
            continue;
        }
        let kind = entry.file_type()?;
        let path = entry.path();
        let relevant = matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("blood" | "json" | "lock")
        );
        if kind.is_symlink() {
            // Linked source trees cannot be isolated without changing their meaning.
            if relevant || path.is_dir() {
                return Err(std::io::Error::other("linked source tree"));
            }
        } else if kind.is_dir() {
            copy_sources(&path, &dst.join(name), deadline, cancelled, budget)?;
        } else if kind.is_file() && relevant {
            budget.1 += entry.metadata()?.len();
            if budget.1 > 64 * 1024 * 1024 {
                return Err(std::io::Error::other("snapshot exceeds 64 MiB"));
            }
            fs::copy(path, dst.join(name))?;
        }
    }
    Ok(())
}

/// Run the fixer on an isolated source snapshot. The user's files are never
/// written, including on timeout, cancellation, or a concurrent editor save.
pub fn run_lint_fix(
    blood: &str,
    root: &Path,
    file: &Path,
    original: &str,
    timeout: Duration,
    cancelled: &AtomicBool,
) -> Option<Vec<TextEdit>> {
    let deadline = Instant::now() + timeout;
    if fs::read(file).ok()? != original.as_bytes() {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let file = file.canonicalize().ok()?;
    let relative = file.strip_prefix(&root).ok()?;
    let snapshot = tempfile::Builder::new()
        .prefix("blood-lsp-fix-")
        .tempdir()
        .ok()?;
    copy_sources(&root, snapshot.path(), deadline, cancelled, &mut (0, 0)).ok()?;
    let target = snapshot.path().join(relative);
    // Freeze the exact buffer used to derive edit ranges.
    fs::write(&target, original).ok()?;
    let target = target.canonicalize().ok()?;
    let out = crate::process::output(
        Command::new(blood)
            .arg("lint")
            .arg("--json")
            .arg("--fix")
            .arg(&target)
            .current_dir(snapshot.path()),
        deadline,
        cancelled,
    )
    .ok()?;
    let report: Value = serde_json::from_slice(&out.stdout).ok()?;
    if report.get("written").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let fixed = fs::read_to_string(&target).ok()?;
    // Edits based on an externally changed file are no longer applicable.
    if fs::read(&file).ok()? != original.as_bytes() {
        return None;
    }
    let edits = compute_edits(original, &fixed);
    if edits.is_empty() {
        None
    } else {
        Some(edits)
    }
}

/// One contiguous change between two line slices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: usize,
    pub old_end: usize,
    pub new_start: usize,
    pub new_end: usize,
}

/// Line-level diff hunks (`old_start..old_end` replaced by `new_start..new_end`).
pub fn line_hunks(a: &[&str], b: &[&str]) -> Vec<Hunk> {
    let mut pre = 0usize;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0usize;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf]
    {
        suf += 1;
    }
    let am = &a[pre..a.len() - suf];
    let bm = &b[pre..b.len() - suf];
    if am.is_empty() && bm.is_empty() {
        return Vec::new();
    }
    let tail = Hunk {
        old_start: pre,
        old_end: a.len() - suf,
        new_start: pre,
        new_end: b.len() - suf,
    };
    let (n, m) = (am.len(), bm.len());
    if n == 0 || m == 0 || n.saturating_mul(m) > 4_000_000 {
        return vec![tail];
    }
    // lcs[i][j] = LCS length of am[i..] and bm[j..].
    let width = m + 1;
    let mut lcs = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * width + j] = if am[i] == bm[j] {
                lcs[(i + 1) * width + j + 1] + 1
            } else {
                lcs[(i + 1) * width + j].max(lcs[i * width + j + 1])
            };
        }
    }
    let mut hunks = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n || j < m {
        if i < n && j < m && am[i] == bm[j] {
            i += 1;
            j += 1;
            continue;
        }
        let (si, sj) = (i, j);
        while i < n || j < m {
            if i < n && j < m && am[i] == bm[j] {
                break;
            }
            if j >= m {
                i += 1;
            } else if i >= n {
                j += 1;
            } else if lcs[(i + 1) * width + j] >= lcs[i * width + j + 1] {
                i += 1;
            } else {
                j += 1;
            }
        }
        hunks.push(Hunk {
            old_start: pre + si,
            old_end: pre + i,
            new_start: pre + sj,
            new_end: pre + j,
        });
    }
    hunks
}

/// Computes minimal LSP edits that turn `old` into `new`. Single-line
/// replacements are shrunk to the changed characters; multi-line replacements
/// replace whole lines.
pub fn compute_edits(old: &str, new: &str) -> Vec<TextEdit> {
    if old == new {
        return Vec::new();
    }
    let a: Vec<&str> = old.split_inclusive('\n').collect();
    let b: Vec<&str> = new.split_inclusive('\n').collect();
    let idx = LineIndex::new(old);
    let mut offsets = Vec::with_capacity(a.len() + 1);
    let mut pos = 0usize;
    for line in &a {
        offsets.push(pos);
        pos += line.len();
    }
    offsets.push(old.len());
    let line_off = |k: usize| offsets[k.min(a.len())];

    let mut edits = Vec::new();
    for h in line_hunks(&a, &b) {
        let old_count = h.old_end - h.old_start;
        let new_count = h.new_end - h.new_start;
        if old_count == 1 && new_count == 1 {
            let old_line = a[h.old_start];
            let new_line = b[h.new_start];
            let oc: Vec<(usize, char)> = old_line.char_indices().collect();
            let nc: Vec<(usize, char)> = new_line.char_indices().collect();
            let mut pre = 0usize;
            while pre < oc.len() && pre < nc.len() && oc[pre].1 == nc[pre].1 {
                pre += 1;
            }
            let mut suf = 0usize;
            while suf < oc.len() - pre
                && suf < nc.len() - pre
                && oc[oc.len() - 1 - suf].1 == nc[nc.len() - 1 - suf].1
            {
                suf += 1;
            }
            let old_pre = if pre == oc.len() {
                old_line.len()
            } else {
                oc[pre].0
            };
            let new_pre = if pre == nc.len() {
                new_line.len()
            } else {
                nc[pre].0
            };
            let old_mid_end = oc
                .get(oc.len() - suf)
                .map(|(i, _)| *i)
                .unwrap_or(old_line.len());
            let new_mid_end = nc
                .get(nc.len() - suf)
                .map(|(i, _)| *i)
                .unwrap_or(new_line.len());
            let base = line_off(h.old_start);
            let lo = base + old_pre;
            let hi = base + old_mid_end;
            let text = &new_line[new_pre..new_mid_end];
            if lo == hi && text.is_empty() {
                continue;
            }
            let (sl, sc) = idx.position(old, lo);
            let (el, ec) = idx.position(old, hi);
            edits.push(TextEdit {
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
                new_text: text.to_string(),
            });
        } else {
            let lo = line_off(h.old_start);
            let hi = line_off(h.old_end);
            let text: String = b[h.new_start..h.new_end].concat();
            if lo == hi && text.is_empty() {
                continue;
            }
            let (sl, sc) = idx.position(old, lo);
            let (el, ec) = idx.position(old, hi);
            edits.push(TextEdit {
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
                new_text: text,
            });
        }
    }
    edits
}

/// Applies `edits` to `text`; used by tests to verify diffs round-trip.
#[allow(dead_code)]
pub fn apply_edits(text: &str, edits: &[TextEdit]) -> String {
    let mut spans: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            let idx = LineIndex::new(text);
            let (lo, hi) = e.range.byte_span(text, &idx);
            (lo, hi, e.new_text.as_str())
        })
        .collect();
    spans.sort_by_key(|s| (s.0, s.1));
    let mut out = String::new();
    let mut cursor = 0usize;
    for (lo, hi, new_text) in spans {
        let lo = lo.max(cursor).min(text.len());
        out.push_str(&text[cursor..lo]);
        out.push_str(new_text);
        cursor = hi.max(lo);
    }
    out.push_str(&text[cursor.min(text.len())..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_VEC: &str = r#"{"schema_version":1,"count":2,"errors":0,"warnings":1,"advice":1,"findings":[{"rule":"needless_get_cloned","tier":"perf","severity":"advice","def_name":"lint_probe2.show","site":{"kind":"expr","id":1},"span":{"file":"src/main.blood","byte_lo":111,"byte_hi":127,"line":4,"col":11,"snippet":"xs.get_cloned(0)"},"message":"get_cloned clones the value only to match or borrow it","suggestion":"use get_view(k) to borrow the value without cloning","fixable":true},{"rule":"unused_local","tier":"correctness","severity":"warning","def_name":"lint_probe2.main","site":{"kind":"expr","id":0},"span":{"file":"src/main.blood","byte_lo":165,"byte_hi":223,"line":8,"col":5,"snippet":"let unused: u64 = 41\n"},"message":"local binding `unused` is never read","suggestion":null,"fixable":false}]}"#;

    #[test]
    fn parses_lint_schema() {
        let report = parse_lint_json(SAMPLE_VEC).unwrap();
        assert_eq!(report.schema_version, Some(1));
        assert_eq!(report.findings.len(), 2);
        let f = &report.findings[0];
        assert_eq!(f.rule, "needless_get_cloned");
        assert_eq!(f.severity.as_deref(), Some("advice"));
        assert!(f.fixable);
        assert_eq!(f.span.byte_lo, Some(111));
        assert_eq!(f.span.byte_hi, Some(127));
        assert_eq!(report.findings[1].rule, "unused_local");
        assert!(!report.findings[1].fixable);
        assert_eq!(report.findings[1].suggestion, None);
    }

    #[test]
    fn clean_report_has_no_findings() {
        let report = parse_lint_json(
            r#"{"schema_version":1,"count":0,"errors":0,"warnings":0,"advice":0,"findings":[]}"#,
        )
        .unwrap();
        assert!(report.findings.is_empty());
    }

    #[test]
    fn check_failure_output_is_tolerated() {
        let v = r#"{"route":"query-v2","stage":"check","ok":false,"diagnostics":["[check] rejected ..."]}"#;
        assert!(parse_lint_json(v).unwrap().findings.is_empty());
        let err =
            r#"{"ok":false,"error":"no_project","message":"no Blood workspace or package found"}"#;
        assert!(parse_lint_json(err).unwrap().findings.is_empty());
        assert!(parse_lint_json("").is_err());
        assert!(parse_lint_json("not json").is_err());
        assert!(parse_lint_json(r#"{"findings": 5}"#).is_err());
    }

    #[test]
    fn maps_byte_spans_to_utf16_ranges() {
        let text = "// ğüş😀\npub fn show(xs: Vec<str>) {\n    match xs.get_cloned(0) {\n        .Some(v) => v\n    }\n}\n";
        let start = text.find("xs.get_cloned(0)").unwrap();
        let idx = LineIndex::new(text);
        let f: LintFinding = serde_json::from_str(&format!(
            r#"{{"rule":"needless_get_cloned","severity":"advice","span":{{"byte_lo":{},"byte_hi":{}}},"message":"m","suggestion":"use get_view(k)","fixable":true}}"#,
            start,
            start + "xs.get_cloned(0)".len()
        ))
        .unwrap();
        let d = finding_to_diagnostic(&f, text, &idx);
        // Line 2 is `    match xs.get_cloned(0) {`: `xs...` starts at column 10.
        assert_eq!(d.range, Range::new(2, 10, 26));
        assert_eq!((d.byte_lo, d.byte_hi), (start, start + 16));
        assert_eq!(d.diagnostic["severity"], 4);
        assert_eq!(d.diagnostic["code"], "needless_get_cloned");
        assert_eq!(d.diagnostic["source"], "blood-lint");
        assert_eq!(d.diagnostic["data"]["fixable"], true);
        let msg = d.diagnostic["message"].as_str().unwrap();
        assert!(msg.contains("Suggestion: use get_view(k)"), "{msg}");
    }

    #[test]
    fn falls_back_to_line_and_column() {
        let text = "fn f() {\n    let x: u64 = 1\n}\n";
        let idx = LineIndex::new(text);
        let f: LintFinding = serde_json::from_str(
            r#"{"rule":"unused_local","severity":"warning","span":{"byte_lo":null,"byte_hi":null,"line":2,"col":5},"message":"never read"}"#,
        )
        .unwrap();
        let d = finding_to_diagnostic(&f, text, &idx);
        assert_eq!(d.range, Range::new(1, 4, 5));
        assert_eq!(d.diagnostic["severity"], 2);
        // Fallback also works when the offset points at the very end of a line.
        let f: LintFinding = serde_json::from_str(
            r#"{"rule":"unused_local","severity":"warning","span":{"line":2,"col":18},"message":"never read"}"#,
        )
        .unwrap();
        let d = finding_to_diagnostic(&f, text, &idx);
        assert_eq!(
            d.range.start,
            Position {
                line: 1,
                character: 17
            }
        );
        assert_eq!(
            d.range.end,
            Position {
                line: 1,
                character: 18
            }
        );
        // A column past the end of the line clamps to a zero-width range at EOL.
        let f: LintFinding = serde_json::from_str(
            r#"{"rule":"unused_local","severity":"warning","span":{"line":2,"col":99},"message":"never read"}"#,
        )
        .unwrap();
        let d = finding_to_diagnostic(&f, text, &idx);
        assert_eq!(
            d.range.start,
            Position {
                line: 1,
                character: 18
            }
        );
        assert_eq!(
            d.range.end,
            Position {
                line: 1,
                character: 18
            }
        );
    }

    #[test]
    fn severity_mapping() {
        assert_eq!(severity_code(Some("error")), 1);
        assert_eq!(severity_code(Some("warning")), 2);
        assert_eq!(severity_code(Some("info")), 3);
        assert_eq!(severity_code(Some("advice")), 4);
        assert_eq!(severity_code(Some("hint")), 4);
        assert_eq!(severity_code(None), 2);
        assert_eq!(severity_code(Some("weird")), 2);
    }

    #[test]
    fn out_of_range_offsets_are_clamped() {
        let text = "fn f() {}\n";
        let idx = LineIndex::new(text);
        let f: LintFinding = serde_json::from_str(
            r#"{"rule":"r","severity":"warning","span":{"byte_lo":1000,"byte_hi":2000},"message":"m"}"#,
        )
        .unwrap();
        let d = finding_to_diagnostic(&f, text, &idx);
        // Clamped to the end of the document (which is line 1, column 0 here).
        assert_eq!(
            d.range.start,
            Position {
                line: 1,
                character: 0
            }
        );
        assert_eq!(
            d.range.end,
            Position {
                line: 1,
                character: 0
            }
        );
        // Reversed byte offsets are normalised instead of panicking.
        let f: LintFinding = serde_json::from_str(
            r#"{"rule":"r","severity":"warning","span":{"byte_lo":5,"byte_hi":2},"message":"m"}"#,
        )
        .unwrap();
        let d = finding_to_diagnostic(&f, text, &idx);
        assert_eq!((d.byte_lo, d.byte_hi), (5, 5));
        assert_eq!(d.range.start, d.range.end);
    }

    #[test]
    fn finds_project_root() {
        let tmp = std::env::temp_dir().join(format!("blood-lsp-root-test-{}", std::process::id()));
        let pkg = tmp.join("pkg");
        let src = pkg.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(pkg.join("package.blood"), "Package { name: \"x\" }\n").unwrap();
        let file = src.join("main.blood");
        fs::write(&file, "namespace x\n").unwrap();
        assert_eq!(find_project_root(&file), Some(pkg.clone()));
        assert_eq!(find_project_root(&src), Some(pkg.clone()));
        let lone = tmp.join("lone");
        fs::create_dir_all(&lone).unwrap();
        let lone_file = lone.join("a.blood");
        fs::write(&lone_file, "").unwrap();
        assert_eq!(find_project_root(&lone_file), None);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn line_hunks_detect_single_and_multiple_changes() {
        let a = ["one\n", "two\n", "three\n", "four\n"];
        let b = ["one\n", "TWO\n", "three\n", "four\n"];
        assert_eq!(
            line_hunks(&a, &b),
            vec![Hunk {
                old_start: 1,
                old_end: 2,
                new_start: 1,
                new_end: 2
            }]
        );

        // Deleting two non-adjacent lines yields two hunks ("two" and "four").
        let c = ["one\n", "three\n"];
        assert_eq!(
            line_hunks(&a, &c),
            vec![
                Hunk {
                    old_start: 1,
                    old_end: 2,
                    new_start: 1,
                    new_end: 1
                },
                Hunk {
                    old_start: 3,
                    old_end: 4,
                    new_start: 2,
                    new_end: 2
                }
            ]
        );
        // A wholly different file is a single whole-file hunk.
        assert_eq!(
            line_hunks(&a, &["x\n"]),
            vec![Hunk {
                old_start: 0,
                old_end: 4,
                new_start: 0,
                new_end: 1
            }]
        );

        let d = ["zero\n", "one\n", "two\n", "three\n", "four\n", "five\n"];
        let hunks = line_hunks(&a, &d);
        assert_eq!(
            hunks,
            vec![
                Hunk {
                    old_start: 0,
                    old_end: 0,
                    new_start: 0,
                    new_end: 1
                },
                Hunk {
                    old_start: 4,
                    old_end: 4,
                    new_start: 5,
                    new_end: 6
                }
            ]
        );
        assert!(line_hunks(&a, &a).is_empty());
    }

    #[test]
    fn compute_edits_refines_single_line_changes() {
        let old = "fn f() {\n    match xs.get_cloned(0) {\n        .Some(v) => v\n    }\n}\n";
        let new = "fn f() {\n    match xs.get_view(0) {\n        .Some(v) => v\n    }\n}\n";
        let edits = compute_edits(old, new);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "view");
        // `    match xs.get_` is 17 characters; `cloned` spans columns 17..23.
        assert_eq!(edits[0].range, Range::new(1, 17, 23));
        assert_eq!(apply_edits(old, &edits), new);
    }

    #[test]
    fn compute_edits_handles_multiline_insert_delete_and_replace() {
        let old = "a\nb\nc\nd\n";
        let new = "a\nB1\nB2\nd\n";
        let edits = compute_edits(old, new);
        assert_eq!(apply_edits(old, &edits), new);
        assert_eq!(edits.len(), 1);
        assert_eq!(
            edits[0].range,
            Range {
                start: Position {
                    line: 1,
                    character: 0
                },
                end: Position {
                    line: 3,
                    character: 0
                }
            }
        );
        assert_eq!(edits[0].new_text, "B1\nB2\n");

        // Pure insertion of a trailing line.
        let old = "a\nb\n";
        let new = "a\nb\nc\n";
        let edits = compute_edits(old, new);
        assert_eq!(apply_edits(old, &edits), new);
        assert_eq!(edits.len(), 1);
        assert!(edits[0].range.is_empty());

        // Pure deletion.
        let edits = compute_edits(new, old);
        assert_eq!(apply_edits(new, &edits), old);

        // Added line at the top.
        let edits = compute_edits("a\nb\n", "x\na\nb\n");
        assert_eq!(apply_edits("a\nb\n", &edits), "x\na\nb\n");
        assert_eq!(
            edits[0].range,
            Range {
                start: Position {
                    line: 0,
                    character: 0
                },
                end: Position {
                    line: 0,
                    character: 0
                }
            }
        );
    }

    #[test]
    fn compute_edits_respects_utf8_boundaries() {
        let old = "let s = \"ğüş\" + x\n";
        let new = "let s = \"ğüş\" + yy\n";
        let edits = compute_edits(old, new);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "yy");
        // "x" is at UTF-16 index 16 on the line (after `let s = "ğüş" + `).
        assert_eq!(
            edits[0].range.start,
            Position {
                line: 0,
                character: 16
            }
        );
        assert_eq!(
            edits[0].range.end,
            Position {
                line: 0,
                character: 17
            }
        );
        assert_eq!(apply_edits(old, &edits), new);
    }

    #[test]
    fn compute_edits_noop_and_whole_file() {
        assert!(compute_edits("same\n", "same\n").is_empty());
        let old = "only line\n";
        let new = "only line";
        let edits = compute_edits(old, new);
        assert_eq!(apply_edits(old, &edits), new);
    }

    #[test]
    fn apply_edits_handles_multiple_sorted_and_unsorted() {
        let old = "one\ntwo\nthree\n";
        let edits = vec![
            TextEdit {
                range: Range::new(2, 0, 5),
                new_text: "3".into(),
            },
            TextEdit {
                range: Range::new(0, 0, 3),
                new_text: "1".into(),
            },
        ];
        assert_eq!(apply_edits(old, &edits), "1\ntwo\n3\n");
    }

    #[test]
    fn run_lint_executes_a_command() {
        // Use `/bin/sh` as a fake `blood` so the test does not need the real toolchain.
        let tmp = std::env::temp_dir().join(format!("blood-lsp-lint-run-{}", std::process::id()));
        let pkg = tmp.join("pkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("package.blood"), "").unwrap();
        let file = pkg.join("a.blood");
        fs::write(&file, "x\n").unwrap();
        let script = tmp.join("fake-blood.sh");
        fs::write(
            &script,
            format!("#!/bin/sh\ncat <<'EOF'\n{SAMPLE_VEC}\nEOF\n"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let findings = run_lint(
            script.to_str().unwrap(),
            &pkg,
            &file,
            Duration::from_secs(10),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].rule, "needless_get_cloned");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn run_lint_fix_leaves_original_untouched_and_returns_edits() {
        let tmp = std::env::temp_dir().join(format!("blood-lsp-lint-fix-{}", std::process::id()));
        let pkg = tmp.join("pkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("package.blood"), "").unwrap();
        let file = pkg.join("a.blood");
        let original = "fn f() {\n    let v = xs.get_cloned(0)\n}\n";
        let fixed = original.replace("get_cloned", "get_view");
        fs::write(&file, original).unwrap();
        // Fake `blood`: rewrite the file with sed and print the --fix envelope.
        let script = tmp.join("fake-blood.sh");
        fs::write(
            &script,
            "#!/bin/sh\nfor a in \"$@\"; do last=\"$a\"; done\nsed -i '' 's/get_cloned/get_view/' \"$last\" 2>/dev/null || sed -i 's/get_cloned/get_view/' \"$last\"\necho '{\"ok\":true,\"lint\":{\"schema_version\":1,\"findings\":[]},\"sites\":1,\"written\":true,\"remaining\":0,\"unported\":0}'\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let edits = run_lint_fix(
            script.to_str().unwrap(),
            &pkg,
            &file,
            original,
            Duration::from_secs(10),
            &AtomicBool::new(false),
        )
        .expect("edits");
        assert_eq!(apply_edits(original, &edits), fixed);
        // The on-disk file must remain untouched.
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
        // A buffer that differs from disk is refused.
        assert!(run_lint_fix(
            script.to_str().unwrap(),
            &pkg,
            &file,
            "different\n",
            Duration::from_secs(10),
            &AtomicBool::new(false)
        )
        .is_none());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn run_lint_fix_returns_none_when_nothing_written() {
        let tmp = std::env::temp_dir().join(format!("blood-lsp-lint-nofix-{}", std::process::id()));
        let pkg = tmp.join("pkg");
        fs::create_dir_all(&pkg).unwrap();
        let file = pkg.join("a.blood");
        fs::write(&file, "fn f() {}\n").unwrap();
        let script = tmp.join("fake-blood.sh");
        fs::write(
            &script,
            "#!/bin/sh\necho '{\"route\":\"query-v2\",\"stage\":\"check\",\"ok\":false}'\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(run_lint_fix(
            script.to_str().unwrap(),
            &pkg,
            &file,
            "fn f() {}\n",
            Duration::from_secs(10),
            &AtomicBool::new(false)
        )
        .is_none());
        assert!(run_lint(
            "missing-binary-xyz",
            &pkg,
            &file,
            Duration::from_secs(10),
            &AtomicBool::new(false)
        )
        .is_err());
        let _ = fs::remove_dir_all(&tmp);
    }
}
