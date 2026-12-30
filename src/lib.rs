use std::env;
use std::fs;
use std::path::PathBuf;

use serde_json::Value;
use zed_extension_api::{self as zed, settings::LspSettings, LanguageServerId, Worktree};

const GITHUB_REPO: &str = "selcuksarikoz/blood-lsp";
const BLOOD_REPO: &str = "anomalyco/blood";
const VERSION_DIR_PREFIX: &str = "blood-lsp-";
const BLOOD_DIR_PREFIX: &str = "blood-toolchain-";

struct Blood {
    cached_binary_path: Option<String>,
    cached_blood_path: Option<String>,
}

fn initialization(settings: &LspSettings) -> Option<Value> {
    settings
        .initialization_options
        .clone()
        .or_else(|| settings.settings.clone())
}

fn asset_name_for_platform(os: zed::Os, arch: zed::Architecture) -> zed::Result<&'static str> {
    match (os, arch) {
        (zed::Os::Mac, zed::Architecture::Aarch64) => Ok("blood-lsp-aarch64-apple-darwin.tar.gz"),
        (zed::Os::Mac, zed::Architecture::X8664) => Ok("blood-lsp-x86_64-apple-darwin.tar.gz"),
        (zed::Os::Linux, zed::Architecture::X8664) => Ok("blood-lsp-x86_64-unknown-linux-musl.tar.gz"),
        _ => Err(format!(
            "no prebuilt blood-lsp archive for {os:?}/{arch:?}; install blood-lsp on PATH or set lsp.blood-lsp.binary.path"
        )),
    }
}

fn blood_asset_for_platform(
    os: zed::Os,
    arch: zed::Architecture,
    version: &str,
) -> Option<(String, zed::DownloadedFileType, &'static str)> {
    let ver = version.trim_start_matches('v');
    match (os, arch) {
        (zed::Os::Mac, zed::Architecture::Aarch64) => Some((
            format!("blood-{ver}-macos-arm64.tar.gz"),
            zed::DownloadedFileType::GzipTar,
            "blood",
        )),
        (zed::Os::Linux, zed::Architecture::X8664) => Some((
            format!("blood-{ver}-linux-x86_64.tar.gz"),
            zed::DownloadedFileType::GzipTar,
            "blood",
        )),
        (zed::Os::Linux, zed::Architecture::Aarch64) => Some((
            format!("blood-{ver}-linux-arm64.tar.gz"),
            zed::DownloadedFileType::GzipTar,
            "blood",
        )),
        (zed::Os::Windows, zed::Architecture::X8664) => Some((
            format!("blood-{ver}-windows-x86_64.zip"),
            zed::DownloadedFileType::Zip,
            "blood.exe",
        )),
        _ => None,
    }
}

fn normalize_host_path(os: zed::Os, path: PathBuf) -> String {
    let raw = path.to_string_lossy().into_owned();
    if os == zed::Os::Windows {
        let bytes = raw.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            return raw[1..].to_string();
        }
    }
    raw
}

fn extract_manifest_toolchain(manifest: &str) -> Option<String> {
    for line in manifest.lines() {
        let trimmed = line.split("//").next().unwrap_or("").trim();
        let Some(rest) = trimmed.strip_prefix("toolchain") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let rest = rest.trim();
        let Some(after_quote) = rest.strip_prefix('"') else {
            continue;
        };
        let end = after_quote.find('"')?;
        let ver = after_quote[..end].trim();
        if !ver.is_empty()
            && ver
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        {
            return Some(ver.to_string());
        }
    }
    None
}

fn blood_download_allowed(opts: Option<&Value>) -> bool {
    let Some(obj) = opts.and_then(Value::as_object) else {
        return true;
    };
    if obj
        .get("bloodPath")
        .or_else(|| obj.get("blood_path"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return false;
    }
    if obj
        .get("downloadBlood")
        .or_else(|| obj.get("download_blood"))
        .or_else(|| obj.get("download"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return false;
    }
    true
}

fn is_file(path: &str) -> bool {
    fs::metadata(path).is_ok_and(|stat| stat.is_file())
}

fn find_cached_in_prefix(prefix: &str, exe_name: &str) -> Option<String> {
    let entries = fs::read_dir(".").ok()?;
    let mut versions: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.starts_with(prefix) {
                return None;
            }
            let candidate = format!("{name}/{exe_name}");
            if is_file(&candidate) {
                Some(candidate)
            } else {
                None
            }
        })
        .collect();
    versions.sort();
    versions.pop()
}

fn cleanup_old_dirs(prefix: &str, keep_dir: &str) {
    let Ok(entries) = fs::read_dir(".") else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with(prefix) && name != keep_dir {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

impl Blood {
    fn language_server_binary_path(
        &mut self,
        id: &LanguageServerId,
        worktree: &Worktree,
        explicit_path: Option<String>,
    ) -> zed::Result<String> {
        if let Some(path) = explicit_path {
            return Ok(path);
        }
        if let Some(path) = worktree.which("blood-lsp") {
            return Ok(path);
        }
        if let Some(path) = self.cached_binary_path.as_deref().filter(|p| is_file(p)) {
            return Ok(path.to_string());
        }

        let (os, arch) = zed::current_platform();
        let asset_name = asset_name_for_platform(os, arch)?;

        zed::set_language_server_installation_status(
            id,
            &zed::LanguageServerInstallationStatus::CheckingForUpdate,
        );
        let release = match zed::latest_github_release(
            GITHUB_REPO,
            zed::GithubReleaseOptions {
                require_assets: true,
                pre_release: false,
            },
        ) {
            Ok(release) => release,
            Err(err) => {
                if let Some(existing) = find_cached_in_prefix(VERSION_DIR_PREFIX, "blood-lsp") {
                    self.cached_binary_path = Some(existing.clone());
                    return Ok(existing);
                }
                return Err(format!(
                    "failed to fetch latest blood-lsp release ({err}); install blood-lsp on PATH or set lsp.blood-lsp.binary.path"
                ));
            }
        };

        let asset = release
            .assets
            .iter()
            .find(|asset| asset.name == asset_name)
            .ok_or_else(|| format!("release {} has no asset `{asset_name}`", release.version))?;

        let version_dir = format!("{VERSION_DIR_PREFIX}{}", release.version);
        let binary_path = format!("{version_dir}/blood-lsp");

        if !is_file(&binary_path) {
            zed::set_language_server_installation_status(
                id,
                &zed::LanguageServerInstallationStatus::Downloading,
            );
            zed::download_file(
                &asset.download_url,
                &version_dir,
                zed::DownloadedFileType::GzipTar,
            )
            .map_err(|e| format!("failed to download `{asset_name}`: {e}"))?;
            zed::make_file_executable(&binary_path)?;
            cleanup_old_dirs(VERSION_DIR_PREFIX, &version_dir);
        }

        self.cached_binary_path = Some(binary_path.clone());
        Ok(binary_path)
    }

    /// Downloads the official Blood toolchain (`blood` + `std-store`) into Zed's
    /// extension work directory when `blood` is not already on `PATH`.
    /// Returns an absolute host path for `BLOOD_FALLBACK_BIN`, or `None` on skip/failure.
    fn fallback_blood_binary_path(
        &mut self,
        id: &LanguageServerId,
        worktree: &Worktree,
        opts: Option<&Value>,
    ) -> Option<String> {
        if !blood_download_allowed(opts) || worktree.which("blood").is_some() {
            return None;
        }
        let (os, arch) = zed::current_platform();
        let exe_name = if os == zed::Os::Windows {
            "blood.exe"
        } else {
            "blood"
        };

        if let Some(rel) = self.cached_blood_path.as_deref().filter(|p| is_file(p)) {
            let abs = env::current_dir().ok()?.join(rel);
            return Some(normalize_host_path(os, abs));
        }

        let pinned = worktree
            .read_text_file("workspace.blood")
            .ok()
            .and_then(|s| extract_manifest_toolchain(&s))
            .or_else(|| {
                worktree
                    .read_text_file("package.blood")
                    .ok()
                    .and_then(|s| extract_manifest_toolchain(&s))
            });

        // Fast path: pinned toolchain already cached on disk.
        if let Some(ref ver) = pinned {
            let tag = if ver.starts_with('v') {
                ver.clone()
            } else {
                format!("v{ver}")
            };
            let rel = format!("{BLOOD_DIR_PREFIX}{tag}/{exe_name}");
            if is_file(&rel) {
                self.cached_blood_path = Some(rel.clone());
                let abs = env::current_dir().ok()?.join(rel);
                return Some(normalize_host_path(os, abs));
            }
        }

        zed::set_language_server_installation_status(
            id,
            &zed::LanguageServerInstallationStatus::CheckingForUpdate,
        );
        let release = match pinned {
            Some(ref ver) => {
                let tag = if ver.starts_with('v') {
                    ver.clone()
                } else {
                    format!("v{ver}")
                };
                zed::github_release_by_tag_name(BLOOD_REPO, &tag)
            }
            None => zed::latest_github_release(
                BLOOD_REPO,
                zed::GithubReleaseOptions {
                    require_assets: true,
                    pre_release: false,
                },
            ),
        };

        let release = match release {
            Ok(r) => r,
            Err(_) => {
                let existing = find_cached_in_prefix(BLOOD_DIR_PREFIX, exe_name)?;
                self.cached_blood_path = Some(existing.clone());
                let abs = env::current_dir().ok()?.join(existing);
                return Some(normalize_host_path(os, abs));
            }
        };

        let (asset_name, file_type, exe) = blood_asset_for_platform(os, arch, &release.version)?;
        let asset = release.assets.iter().find(|a| a.name == asset_name)?;
        let version_dir = format!("{BLOOD_DIR_PREFIX}{}", release.version);
        let rel_path = format!("{version_dir}/{exe}");

        if !is_file(&rel_path) {
            zed::set_language_server_installation_status(
                id,
                &zed::LanguageServerInstallationStatus::Downloading,
            );
            if zed::download_file(&asset.download_url, &version_dir, file_type).is_err() {
                return None;
            }
            if os != zed::Os::Windows {
                let _ = zed::make_file_executable(&rel_path);
            }
            cleanup_old_dirs(BLOOD_DIR_PREFIX, &version_dir);
        }

        self.cached_blood_path = Some(rel_path.clone());
        let abs = env::current_dir().ok()?.join(rel_path);
        Some(normalize_host_path(os, abs))
    }
}

impl zed::Extension for Blood {
    fn new() -> Self {
        Self {
            cached_binary_path: None,
            cached_blood_path: None,
        }
    }

    fn language_server_command(
        &mut self,
        id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<zed::Command> {
        let settings = LspSettings::for_worktree(id.as_ref(), worktree)?;
        let init_opts = initialization(&settings);
        let binary = settings.binary.unwrap_or(zed::settings::CommandSettings {
            path: None,
            arguments: None,
            env: None,
        });
        let command = self.language_server_binary_path(id, worktree, binary.path)?;
        let args = binary.arguments.unwrap_or_else(|| vec!["--stdio".into()]);
        let mut env: Vec<(String, String)> = binary.env.unwrap_or_default().into_iter().collect();

        let explicit_blood_arg = args
            .iter()
            .any(|a| a == "--blood" || a.starts_with("--blood="));
        let explicit_blood_env = env.iter().any(|(k, _)| k == "BLOOD_BIN");
        if !explicit_blood_arg && !explicit_blood_env {
            if let Some(fallback_blood) =
                self.fallback_blood_binary_path(id, worktree, init_opts.as_ref())
            {
                env.push(("BLOOD_FALLBACK_BIN".into(), fallback_blood));
            }
        }

        Ok(zed::Command { command, args, env })
    }

    fn language_server_initialization_options(
        &mut self,
        id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<Option<Value>> {
        Ok(initialization(&LspSettings::for_worktree(
            id.as_ref(),
            worktree,
        )?))
    }

    fn language_server_workspace_configuration(
        &mut self,
        id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<Option<Value>> {
        Ok(LspSettings::for_worktree(id.as_ref(), worktree)?.settings)
    }

    fn label_for_completion(
        &self,
        _language_server_id: &LanguageServerId,
        completion: zed::lsp::Completion,
    ) -> Option<zed::CodeLabel> {
        format_completion_label(&completion)
    }

    fn label_for_symbol(
        &self,
        _language_server_id: &LanguageServerId,
        symbol: zed::lsp::Symbol,
    ) -> Option<zed::CodeLabel> {
        format_symbol_label(&symbol)
    }
}

fn format_completion_label(completion: &zed::lsp::Completion) -> Option<zed::CodeLabel> {
    let label = &completion.label;
    let detail = completion.detail.as_deref().unwrap_or("").trim();
    let kind = completion.kind?;

    match kind {
        zed::lsp::CompletionKind::Function | zed::lsp::CompletionKind::Method => {
            if let Some(paren) = detail.find('(') {
                let sig_tail = &detail[paren..];
                let code = format!("fn {label}{sig_tail} {{}}");
                let start = "fn ".len();
                let end = start + label.len() + sig_tail.len();
                return Some(zed::CodeLabel {
                    spans: vec![zed::CodeLabelSpan::code_range(start..end)],
                    filter_range: (0..label.len()).into(),
                    code,
                });
            }
            let code = format!("fn {label}() {{}}");
            let start = "fn ".len();
            Some(zed::CodeLabel {
                spans: vec![zed::CodeLabelSpan::code_range(start..start + label.len())],
                filter_range: (0..label.len()).into(),
                code,
            })
        }
        zed::lsp::CompletionKind::Field => {
            if let Some((_, ty)) = detail.split_once(':') {
                let ty = ty.trim();
                let code = format!("struct _ {{ {label}: {ty} }}");
                let start = "struct _ { ".len();
                let end = start + label.len() + 2 + ty.len();
                return Some(zed::CodeLabel {
                    spans: vec![zed::CodeLabelSpan::code_range(start..end)],
                    filter_range: (0..label.len()).into(),
                    code,
                });
            }
            None
        }
        zed::lsp::CompletionKind::Struct
        | zed::lsp::CompletionKind::Enum
        | zed::lsp::CompletionKind::Interface
        | zed::lsp::CompletionKind::Class => {
            let code = format!("struct {label} {{}}");
            let start = "struct ".len();
            let mut spans = vec![zed::CodeLabelSpan::code_range(start..start + label.len())];
            if !detail.is_empty() && detail != label {
                spans.push(zed::CodeLabelSpan::literal("  ", None));
                spans.push(zed::CodeLabelSpan::literal(
                    detail,
                    Some("comment".to_string()),
                ));
            }
            Some(zed::CodeLabel {
                spans,
                filter_range: (0..label.len()).into(),
                code,
            })
        }
        zed::lsp::CompletionKind::Module => {
            let mut spans = vec![zed::CodeLabelSpan::literal(
                label,
                Some("namespace".to_string()),
            )];
            if !detail.is_empty() {
                spans.push(zed::CodeLabelSpan::literal("  ", None));
                spans.push(zed::CodeLabelSpan::literal(
                    detail,
                    Some("comment".to_string()),
                ));
            }
            Some(zed::CodeLabel {
                spans,
                filter_range: (0..label.len()).into(),
                code: String::new(),
            })
        }
        zed::lsp::CompletionKind::EnumMember => {
            let code = format!("enum _ {{ {label} }}");
            let start = "enum _ { ".len();
            let mut spans = vec![zed::CodeLabelSpan::code_range(start..start + label.len())];
            if !detail.is_empty() && detail != label {
                spans.push(zed::CodeLabelSpan::literal("  ", None));
                spans.push(zed::CodeLabelSpan::literal(
                    detail,
                    Some("comment".to_string()),
                ));
            }
            Some(zed::CodeLabel {
                spans,
                filter_range: (0..label.len()).into(),
                code,
            })
        }
        zed::lsp::CompletionKind::Keyword => Some(zed::CodeLabel {
            spans: vec![zed::CodeLabelSpan::literal(
                label,
                Some("keyword".to_string()),
            )],
            filter_range: (0..label.len()).into(),
            code: String::new(),
        }),
        zed::lsp::CompletionKind::Constant => Some(zed::CodeLabel {
            spans: vec![zed::CodeLabelSpan::literal(
                label,
                Some("constant".to_string()),
            )],
            filter_range: (0..label.len()).into(),
            code: String::new(),
        }),
        _ => None,
    }
}

fn format_symbol_label(symbol: &zed::lsp::Symbol) -> Option<zed::CodeLabel> {
    let name = &symbol.name;
    let (prefix, suffix) = match symbol.kind {
        zed::lsp::SymbolKind::Function | zed::lsp::SymbolKind::Method => ("fn ", "() {}"),
        zed::lsp::SymbolKind::Struct | zed::lsp::SymbolKind::Class => ("struct ", " {}"),
        zed::lsp::SymbolKind::Enum => ("enum ", " {}"),
        zed::lsp::SymbolKind::Interface => ("service ", " {}"),
        zed::lsp::SymbolKind::Constant => ("const ", ": () = ()"),
        zed::lsp::SymbolKind::Module | zed::lsp::SymbolKind::Namespace => ("namespace ", ""),
        _ => return None,
    };
    let code = format!("{prefix}{name}{suffix}");
    let end = prefix.len() + name.len();
    Some(zed::CodeLabel {
        spans: vec![zed::CodeLabelSpan::code_range(0..end)],
        filter_range: (prefix.len()..end).into(),
        code,
    })
}

zed::register_extension!(Blood);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn initialization_options_take_precedence() {
        let mut settings = LspSettings::default();
        assert_eq!(initialization(&settings), None);
        settings.settings = Some(json!({"lint": {"enable": false}, "bloodPath": "/bin/blood"}));
        assert_eq!(initialization(&settings), settings.settings);
        settings.initialization_options = Some(json!({"completion": {"enable": false}}));
        assert_eq!(initialization(&settings), settings.initialization_options);
    }

    #[test]
    fn selects_expected_release_asset_per_platform() {
        assert_eq!(
            asset_name_for_platform(zed::Os::Mac, zed::Architecture::Aarch64).unwrap(),
            "blood-lsp-aarch64-apple-darwin.tar.gz"
        );
        assert_eq!(
            asset_name_for_platform(zed::Os::Mac, zed::Architecture::X8664).unwrap(),
            "blood-lsp-x86_64-apple-darwin.tar.gz"
        );
        assert_eq!(
            asset_name_for_platform(zed::Os::Linux, zed::Architecture::X8664).unwrap(),
            "blood-lsp-x86_64-unknown-linux-musl.tar.gz"
        );
        assert!(asset_name_for_platform(zed::Os::Windows, zed::Architecture::X8664).is_err());
    }

    #[test]
    fn formats_completion_and_symbol_labels() {
        let comp = zed::lsp::Completion {
            label: "read_text".into(),
            label_details: None,
            detail: Some("fn read_text(path: str) -> str fails { IoError }".into()),
            kind: Some(zed::lsp::CompletionKind::Method),
            insert_text_format: None,
        };
        let label = format_completion_label(&comp).unwrap();
        assert!(label.code.contains("fn read_text(path: str) -> str"));
        assert_eq!(
            (label.filter_range.start, label.filter_range.end),
            (0, "read_text".len() as u32)
        );

        let sym = zed::lsp::Symbol {
            kind: zed::lsp::SymbolKind::Enum,
            name: "Status".into(),
        };
        let sym_label = format_symbol_label(&sym).unwrap();
        assert_eq!(sym_label.code, "enum Status {}");
        assert_eq!(
            (sym_label.filter_range.start, sym_label.filter_range.end),
            (5, 11)
        );
    }

    #[test]
    fn resolves_blood_toolchain_assets_manifest_pins_and_opt_out() {
        let (mac_name, _, mac_exe) =
            blood_asset_for_platform(zed::Os::Mac, zed::Architecture::Aarch64, "v0.0.27").unwrap();
        assert_eq!(mac_name, "blood-0.0.27-macos-arm64.tar.gz");
        assert_eq!(mac_exe, "blood");

        let (lin_name, _, _) =
            blood_asset_for_platform(zed::Os::Linux, zed::Architecture::X8664, "0.0.26").unwrap();
        assert_eq!(lin_name, "blood-0.0.26-linux-x86_64.tar.gz");

        let (win_name, _, win_exe) =
            blood_asset_for_platform(zed::Os::Windows, zed::Architecture::X8664, "v0.0.27")
                .unwrap();
        assert_eq!(win_name, "blood-0.0.27-windows-x86_64.zip");
        assert_eq!(win_exe, "blood.exe");

        assert!(
            blood_asset_for_platform(zed::Os::Mac, zed::Architecture::X8664, "v0.0.27").is_none()
        );

        let manifest = "Package {\n    name: \"demo\"\n    toolchain: \"0.0.26\"\n}\n";
        assert_eq!(
            extract_manifest_toolchain(manifest).as_deref(),
            Some("0.0.26")
        );
        assert_eq!(extract_manifest_toolchain("Package { name: \"x\" }"), None);

        assert!(blood_download_allowed(None));
        assert!(!blood_download_allowed(Some(
            &json!({"downloadBlood": false})
        )));
        assert!(!blood_download_allowed(Some(
            &json!({"bloodPath": "/opt/blood"})
        )));
        assert_eq!(
            normalize_host_path(zed::Os::Windows, PathBuf::from("/C:/Users/test/blood.exe")),
            "C:/Users/test/blood.exe"
        );
    }
}
