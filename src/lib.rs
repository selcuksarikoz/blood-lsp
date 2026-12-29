use serde_json::Value;
use zed_extension_api::{self as zed, settings::LspSettings, LanguageServerId, Worktree};

struct Blood;

fn initialization(settings: &LspSettings) -> Option<Value> {
    settings
        .initialization_options
        .clone()
        .or_else(|| settings.settings.clone())
}

impl zed::Extension for Blood {
    fn new() -> Self {
        Self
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
        let command = binary
            .path
            .or_else(|| worktree.which("blood-lsp"))
            .ok_or("Install blood-lsp on PATH or set lsp.blood-lsp.binary.path in Zed settings")?;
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
}
