use std::fs;

use serde_json::Value;
use zed_extension_api::{self as zed, settings::LspSettings, LanguageServerId, Worktree};

const GITHUB_REPO: &str = "selcuksarikoz/blood-lsp";
const VERSION_DIR_PREFIX: &str = "blood-lsp-";

struct Blood {
    cached_binary_path: Option<String>,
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

fn is_file(path: &str) -> bool {
    fs::metadata(path).is_ok_and(|stat| stat.is_file())
}

fn find_cached_binary() -> Option<String> {
    let entries = fs::read_dir(".").ok()?;
    let mut versions: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.starts_with(VERSION_DIR_PREFIX) {
                return None;
            }
            let candidate = format!("{name}/blood-lsp");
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

fn cleanup_old_versions(keep_dir: &str) {
    let Ok(entries) = fs::read_dir(".") else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with(VERSION_DIR_PREFIX) && name != keep_dir {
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
                if let Some(existing) = find_cached_binary() {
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
            cleanup_old_versions(&version_dir);
        }

        self.cached_binary_path = Some(binary_path.clone());
        Ok(binary_path)
    }
}

impl zed::Extension for Blood {
    fn new() -> Self {
        Self {
            cached_binary_path: None,
        }
    }

    fn language_server_command(
        &mut self,
        id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<zed::Command> {
        let settings = LspSettings::for_worktree(id.as_ref(), worktree)?;
        let binary = settings.binary.unwrap_or(zed::settings::CommandSettings {
            path: None,
            arguments: None,
            env: None,
        });
        let command = self.language_server_binary_path(id, worktree, binary.path)?;
        Ok(zed::Command {
            command,
            args: binary.arguments.unwrap_or_else(|| vec!["--stdio".into()]),
            env: binary.env.unwrap_or_default().into_iter().collect(),
        })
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
}
