# Positron host

`oak.mjs start positron [--oak PATH | --ark PATH] [--workspace DIR] [-- ARGS...]` launches a second Positron from `/Applications/Positron.app` (or the app in `OAK_POSITRON_APP`). The launch works as for VS Code (see `vscode.md`): the binary `Contents/MacOS/Positron` directly, a scratch profile at `~/.cache/oak-automation/positron-profile`, `--extensions-dir=~/.cache/oak-automation/positron-extensions`, and a cleaned environment. The extensions folder starts empty; Positron's bundled extensions, `positron-r` included, load from the app itself.

There are two modes.

## Oak's extension (default)

Like VS Code: `--extensionDevelopmentPath=editors/code` and `oak.executablePath` in the scratch settings. The settings also set `interpreters.startupBehavior` to `disabled`, because an R session would start Ark's LSP for the same files. There is no console in this mode, so `console` fails with "no console is visible".

## Ark LSP (`--ark PATH`)

No extension is loaded. The scratch settings point Positron's R kernel at the dev binary and select the Ark LSP:

```json
"positron.r.kernel.path": "<PATH>",
"positron.r.kernel.env": { "ARK_LSP_HOST": "oak" },
"positron.r.kernel.logLevel": "info",
"positron.r.kernel.warnOnVersionMismatch": false,
"[r]": { "interpreters.startupBehavior": "always" },
"[python]": { "interpreters.startupBehavior": "disabled" }
```

`positron.r.kernel.env` is merged into the kernel's environment by `createJupyterKernelSpec()` in `extensions/positron-r/src/kernel-spec.ts`, after Positron's own variables, so it reaches ark through the kernel supervisor. Ark reads `ARK_LSP_HOST` once per kernel in `crates/ark/src/lsp.rs`: `oak` selects the Ark LSP, an empty or unset value the legacy LSP.

`start` waits until the console shows the "R x.y.z started." banner, an input line, and no busy state. To confirm the mode:

- `node $OAK console 'Sys.getenv("ARK_LSP_HOST")'` prints `[1] "oak"`.
- The kernel log has `INFO  Using the Ark LSP (ARK_LSP_HOST=oak)`: `grep 'Ark LSP' "$HOME/.cache/oak-automation/logs/window1/exthost/positron.positron-supervisor/R Kernel.log"`.

To test the legacy LSP for comparison, remove the `positron.r.kernel.env` entry in `hostSettings()` and restart.

The R session is the user's default R installation, with their `~/.Rprofile` and library. The workspace folder is the session's working directory, so an `.Rprofile` there also runs.

## Console

`console <code>` runs "Console: Focus Console" from the palette, checks that focus is in `.console-input`, inserts the code and presses Enter. It counts the input as accepted once a new `.runtime-activity` appears, and R as busy while `.console-resource-monitor` has the `busy` class. The input line stays visible while R is busy, so it says nothing about the state. Without `--no-wait`, it prints the new activities' text once R is idle again.

## Logs

Under `~/.cache/oak-automation/logs/window1/exthost/` (cleared on every `start`):

- `positron.positron-supervisor/R Kernel.log`: ark's own log, at the level of `positron.r.kernel.logLevel`.
- `positron.positron-r/R Language Server.log`: the language client's side of the Ark LSP.
- `Posit.oak-vscode/Oak Language Server.log`: Oak's extension mode.

## Quirks

- **Toasts.** The settings turn off the "Import your settings from Visual Studio Code" toast. Others, such as "Positron can let Claude Code run code in this window's Python and R sessions", can still show in the bottom right and cover the console's last lines in screenshots. Posit Assistant's skill closes them with `eval 'document.querySelectorAll(".notifications-toasts .codicon-notifications-clear, .notifications-toasts .action-label.codicon-close").forEach(e=>e.click())'` (unverified here: no toast was showing when it was tried).
- **Panel layout persists.** The profile keeps the panel's last tab, so Positron can come back with Problems in front of the console. `start` and `console` run "Console: Focus Console" when no console is visible.
- **Focus theft.** The console takes focus while it starts, which can close an open command palette. `runCommand()` retries once.
- **Problems title.** The palette command is "View: Focus Problems (Errors, Warnings, Infos)" here and "View: Focus Problems" in VS Code; `runCommand()` matches titles by prefix.
- **Stop.** Positron takes several seconds to exit after SIGTERM; `stop` waits for the port to close.
