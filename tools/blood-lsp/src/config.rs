//! Settings passed by the Zed extension through `initializationOptions`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::formatter::FormatOptions;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct FormatterConfig {
    #[serde(alias = "indent_width")]
    pub indent_width: usize,
    #[serde(alias = "use_tabs")]
    pub use_tabs: bool,
    #[serde(alias = "max_blank_lines")]
    pub max_blank_lines: usize,
}

impl Default for FormatterConfig {
    fn default() -> Self {
        Self {
            indent_width: 4,
            use_tabs: false,
            max_blank_lines: 1,
        }
    }
}

impl FormatterConfig {
    pub fn sanitized(&self) -> Self {
        Self {
            indent_width: self.indent_width.clamp(1, 16),
            use_tabs: self.use_tabs,
            max_blank_lines: self.max_blank_lines.min(10),
        }
    }

    pub fn to_format_options(&self) -> FormatOptions {
        let s = self.sanitized();
        FormatOptions {
            indent_width: s.indent_width,
            use_tabs: s.use_tabs,
            max_blank_lines: s.max_blank_lines,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct LintConfig {
    pub enable: bool,
    #[serde(alias = "run_on_change")]
    pub run_on_change: bool,
    #[serde(alias = "debounce_ms")]
    pub debounce_ms: u64,
    #[serde(alias = "timeout_ms")]
    pub timeout_ms: u64,
}

impl Default for LintConfig {
    fn default() -> Self {
        Self {
            enable: true,
            run_on_change: false,
            debounce_ms: 300,
            timeout_ms: 10_000,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct ToggleConfig {
    pub enable: bool,
}

impl Default for ToggleConfig {
    fn default() -> Self {
        Self { enable: true }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct InlayHintsConfig {
    pub enable: bool,
    #[serde(alias = "type_hints")]
    pub type_hints: bool,
    #[serde(alias = "parameter_names")]
    pub parameter_names: bool,
}

impl Default for InlayHintsConfig {
    fn default() -> Self {
        Self {
            enable: true,
            type_hints: true,
            parameter_names: true,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    /// Path to the `blood` executable. `None` means `$BLOOD_BIN` or `blood` on `PATH`.
    #[serde(alias = "blood_path", alias = "blood")]
    pub blood_path: Option<String>,
    pub formatter: FormatterConfig,
    pub lint: LintConfig,
    pub completion: ToggleConfig,
    #[serde(alias = "document_highlight")]
    pub document_highlight: ToggleConfig,
    #[serde(alias = "inlay_hints")]
    pub inlay_hints: InlayHintsConfig,
}

impl Config {
    /// Parses `initializationOptions`; unknown or malformed values fall back to
    /// defaults field by field so one bad setting never disables the server.
    pub fn from_init_options(value: Option<&Value>) -> Self {
        let Some(value) = value else {
            return Self::default();
        };
        if value.is_null() {
            return Self::default();
        }
        let mut cfg = Self::default();
        if let Some(s) = value
            .get("bloodPath")
            .or_else(|| value.get("blood_path"))
            .and_then(Value::as_str)
        {
            if !s.trim().is_empty() {
                cfg.blood_path = Some(s.to_string());
            }
        }
        if let Some(f) = value.get("formatter").and_then(Value::as_object) {
            if let Some(v) = num(f.get("indentWidth").or_else(|| f.get("indent_width"))) {
                cfg.formatter.indent_width = v;
            }
            if let Some(v) = f
                .get("useTabs")
                .or_else(|| f.get("use_tabs"))
                .and_then(Value::as_bool)
            {
                cfg.formatter.use_tabs = v;
            }
            if let Some(v) = num(f.get("maxBlankLines").or_else(|| f.get("max_blank_lines"))) {
                cfg.formatter.max_blank_lines = v;
            }
        }
        if let Some(l) = value.get("lint").and_then(Value::as_object) {
            if let Some(v) = l.get("enable").and_then(Value::as_bool) {
                cfg.lint.enable = v;
            }
            if let Some(v) = l
                .get("runOnChange")
                .or_else(|| l.get("run_on_change"))
                .and_then(Value::as_bool)
            {
                cfg.lint.run_on_change = v;
            }
            if let Some(v) = num(l.get("debounceMs").or_else(|| l.get("debounce_ms"))) {
                cfg.lint.debounce_ms = (v as u64).min(10_000);
            }
            if let Some(v) = num(l.get("timeoutMs").or_else(|| l.get("timeout_ms"))) {
                cfg.lint.timeout_ms = (v as u64).clamp(100, 120_000);
            }
        }
        if let Some(c) = value.get("completion").and_then(Value::as_object) {
            if let Some(v) = c.get("enable").and_then(Value::as_bool) {
                cfg.completion.enable = v;
            }
        }
        if let Some(d) = value
            .get("documentHighlight")
            .or_else(|| value.get("document_highlight"))
            .and_then(Value::as_object)
        {
            if let Some(v) = d.get("enable").and_then(Value::as_bool) {
                cfg.document_highlight.enable = v;
            }
        }
        if let Some(h) = value
            .get("inlayHints")
            .or_else(|| value.get("inlay_hints"))
            .and_then(Value::as_object)
        {
            if let Some(v) = h.get("enable").and_then(Value::as_bool) {
                cfg.inlay_hints.enable = v;
            }
            if let Some(v) = h
                .get("typeHints")
                .or_else(|| h.get("type_hints"))
                .or_else(|| h.get("types"))
                .and_then(Value::as_bool)
            {
                cfg.inlay_hints.type_hints = v;
            }
            if let Some(v) = h
                .get("parameterNames")
                .or_else(|| h.get("parameter_names"))
                .or_else(|| h.get("arguments"))
                .and_then(Value::as_bool)
            {
                cfg.inlay_hints.parameter_names = v;
            }
        }
        cfg.formatter = cfg.formatter.sanitized();
        cfg
    }
}

fn num(v: Option<&Value>) -> Option<usize> {
    let v = v?;
    if let Some(u) = v.as_u64() {
        return Some(u as usize);
    }
    v.as_f64().filter(|f| *f >= 0.0).map(|f| f as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_when_missing_or_null() {
        assert_eq!(Config::from_init_options(None), Config::default());
        assert_eq!(
            Config::from_init_options(Some(&Value::Null)),
            Config::default()
        );
        let d = Config::default();
        assert_eq!(d.formatter.indent_width, 4);
        assert!(!d.formatter.use_tabs);
        assert_eq!(d.formatter.max_blank_lines, 1);
        assert!(d.lint.enable);
        assert!(!d.lint.run_on_change);
        assert_eq!(d.lint.debounce_ms, 300);
        assert_eq!(d.lint.timeout_ms, 10_000);
        assert!(d.completion.enable);
        assert!(d.document_highlight.enable);
    }

    #[test]
    fn parses_camel_case_settings() {
        let v = json!({
            "bloodPath": "/opt/blood/bin/blood",
            "formatter": {"indentWidth": 2, "useTabs": true, "maxBlankLines": 3},
            "lint": {"enable": false, "runOnChange": true, "debounceMs": 750},
            "completion": {"enable": false},
            "documentHighlight": {"enable": false}
        });
        let c = Config::from_init_options(Some(&v));
        assert_eq!(c.blood_path.as_deref(), Some("/opt/blood/bin/blood"));
        assert_eq!(
            c.formatter.to_format_options(),
            FormatOptions {
                indent_width: 2,
                use_tabs: true,
                max_blank_lines: 3
            }
        );
        assert!(!c.lint.enable);
        assert!(c.lint.run_on_change);
        assert_eq!(c.lint.debounce_ms, 750);
        assert!(!c.completion.enable);
        assert!(!c.document_highlight.enable);
    }

    #[test]
    fn parses_snake_case_and_ignores_garbage() {
        let v = json!({
            "blood_path": "/x/blood",
            "formatter": {"indent_width": 8, "max_blank_lines": "lots"},
            "lint": {"debounce_ms": -5},
            "completion": "yes"
        });
        let c = Config::from_init_options(Some(&v));
        assert_eq!(c.blood_path.as_deref(), Some("/x/blood"));
        assert_eq!(c.formatter.indent_width, 8);
        assert_eq!(c.formatter.max_blank_lines, 1);
        assert_eq!(c.lint.debounce_ms, 300);
        assert!(c.completion.enable);
    }

    #[test]
    fn clamps_extreme_values() {
        for (value, expected) in [(0, 100), (500, 500), (999999, 120000)] {
            assert_eq!(
                Config::from_init_options(Some(&json!({"lint": {"timeoutMs": value}})))
                    .lint
                    .timeout_ms,
                expected
            );
        }
        assert_eq!(
            Config::from_init_options(Some(&json!({"lint": {"timeout_ms": 700}})))
                .lint
                .timeout_ms,
            700
        );
        let v = json!({"formatter": {"indentWidth": 0, "maxBlankLines": 99}, "lint": {"debounceMs": 999999}});
        let c = Config::from_init_options(Some(&v));
        assert_eq!(c.formatter.indent_width, 1);
        assert_eq!(c.formatter.max_blank_lines, 10);
        assert_eq!(c.lint.debounce_ms, 10_000);
        let v = json!({"formatter": {"indentWidth": 100}});
        assert_eq!(
            Config::from_init_options(Some(&v)).formatter.indent_width,
            16
        );
    }

    #[test]
    fn round_trips_through_serde() {
        let c = Config::from_init_options(Some(&json!({"formatter": {"useTabs": true}})));
        let text = serde_json::to_string(&c).unwrap();
        let back: Config = serde_json::from_str(&text).unwrap();
        assert_eq!(back, c);
        // camelCase is what we emit.
        assert!(text.contains("useTabs"));
    }
}
