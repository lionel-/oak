use zed_extension_api as zed;
use zed_extension_api::LanguageServerId;
use zed_extension_api::Worktree;
use zed_extension_api::serde_json::Value;
use zed_extension_api::serde_json::json;
use zed_extension_api::settings::LspSettings;

struct OakExtension;

impl zed::Extension for OakExtension {
    fn new() -> Self {
        Self
    }

    /// Returns the command `oak language-server`, with `oak` found on the
    /// worktree's `PATH`. There is no download fallback because Oak has no
    /// published releases.
    ///
    /// Zed applies `lsp.oak.binary` settings outside this method. A configured
    /// `path` bypasses `language_server_command()`, so its `arguments` must
    /// include `language-server`. Without `path`, configured `arguments`
    /// replace the returned `args`, and Zed adds configured `env` on top of
    /// the shell environment and the returned `env`. Setting
    /// `OAK_HELP_RENDERING_ENABLED=0` there disables new help renders but
    /// leaves cache reads and package discovery enabled.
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
        let settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree)
            .ok()
            .and_then(|settings| settings.settings);
        Ok(workspace_configuration(settings))
    }
}

zed::register_extension!(OakExtension);

/// Zed answers each `workspace/configuration` item by looking up its section
/// as a literal key in this object. Oak requests section `oak`, so the user's
/// `lsp.oak.settings` must be nested under `oak`. Users supply the section's
/// contents, for example `{ "diagnostics": { "enabled": false } }`.
fn workspace_configuration(settings: Option<Value>) -> Option<Value> {
    settings.map(|settings| json!({ "oak": settings }))
}

#[cfg(test)]
mod tests {
    use zed_extension_api::serde_json::json;

    use super::workspace_configuration;

    #[test]
    fn test_workspace_configuration_nests_settings_under_oak() {
        // Keep this fixture consistent with the example in `docs/editor-zed.qmd`.
        let settings = json!({
            "sourceFetching": { "enabled": false },
            "diagnostics": { "enabled": false },
        });
        assert_eq!(
            workspace_configuration(Some(settings)),
            Some(json!({
                "oak": {
                    "sourceFetching": { "enabled": false },
                    "diagnostics": { "enabled": false },
                },
            }))
        );
    }

    #[test]
    fn test_workspace_configuration_without_settings() {
        assert_eq!(workspace_configuration(None), None);
    }
}
