use zed_extension_api as zed;
use zed_extension_api::LanguageServerId;
use zed_extension_api::Worktree;
use zed_extension_api::serde_json::Value;
use zed_extension_api::settings::LspSettings;

struct OakExtension;

impl zed::Extension for OakExtension {
    fn new() -> Self {
        Self
    }

    /// Finds `oak` on the `PATH`. Zed handles the `lsp.oak.binary` settings
    /// itself: a configured `path` bypasses this method entirely (so its
    /// `arguments` must include `language-server`), and `arguments` and `env`
    /// replace or extend what this returns. There is no download fallback
    /// because Oak has no published releases.
    fn language_server_command(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<zed::Command> {
        let Some(command) = worktree.which("oak") else {
            return Err(String::from(
                "Can't find `oak` on the `PATH`. Add the directory holding `oak` (for example \
                 `target/debug` after `cargo build`) to the `PATH`, or set `lsp.oak.binary` in \
                 Zed's settings to `{ \"path\": \"<path to oak>\", \"arguments\": \
                 [\"language-server\"] }`.",
            ));
        };

        Ok(zed::Command {
            command,
            args: vec![String::from("language-server")],
            env: Vec::new(),
        })
    }

    fn language_server_workspace_configuration(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<Option<Value>> {
        Ok(
            LspSettings::for_worktree(language_server_id.as_ref(), worktree)
                .ok()
                .and_then(|settings| settings.settings),
        )
    }
}

zed::register_extension!(OakExtension);
