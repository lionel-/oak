# Oak for VS Code

This extension starts the [Oak](https://github.com/lionel-/oak) language server for R files in VS Code. Oak provides navigation, static completions, diagnostics and help for installed packages and workspace packages. The extension is an unpublished development build for trying the server.

The extension is not intended for Positron, a VS Code fork. Ark, Positron's R kernel, already provides its R language server.

## Trying it

Build the server from the repository root with `cargo build`. The extension uses `oak.executablePath` when set. Otherwise it uses the binary bundled with the platform-specific VSIX, or searches `PATH` in a development build. The extension only runs in trusted workspaces because library resolution can run R startup files.

- To try the extension from source, open `editors/code` in VS Code, run `npm ci`, then start the "Run Extension" launch configuration. In the window that opens, set `oak.executablePath` to `<repo>/target/debug/oak` and open an R file.

- To install a development package, run `npm ci && npm run vsix` in `editors/code`, then install the `.vsix` with "Extensions: Install from VSIX...".

The server logs to stderr, which the language client shows in the "Oak Language Server" output channel. Set `oak.logLevel` to `trace` for more detail. When `oak.logLevel` is set, it overrides the server's `OAK_LOG` filter. When the setting is unset, the server uses the inherited `OAK_LOG` filter, or `info` if that variable is unset.

Set `oak.helpRendering.enabled` to `false` to read existing cached help without starting new renders. Workspace pages are cached in memory, so workspace help requires rendering after a restart. Reading installed help still requires Oak to identify the build, normally through R library discovery. The `OAK_HELP_RENDERING_ENABLED` environment variable overrides the setting. Changing this setting restarts the server.

Run "Oak: Restart Server" after rebuilding `oak`. If the server hangs before answering `initialize`, the restart command can't stop it; run "Developer: Reload Window" instead.

## Development

Run these commands from `editors/code`.

```sh
npm ci
npm run compile   # type check and bundle
npm run lint
npm test          # builds `oak` and runs the extension tests in a VS Code instance
```

To build a VSIX with the server included, see [Local release builds](../../README.md#local-release-builds).
