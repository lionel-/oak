# VS Code host

`oak.mjs start vscode [--oak PATH] [--workspace DIR] [-- ARGS...]` launches a second VS Code with Oak's extension from `editors/code`.

What `start` does:

1. Checks for `/Applications/Visual Studio Code.app` (or the app in `OAK_VSCODE_APP`), the `oak` binary (`--oak`, default `target/debug/oak`) and the extension bundle `editors/code/dist/extension.js`, and fails with the fix if one is missing.
2. Writes `~/.cache/oak-automation/vscode-profile/User/settings.json`: workspace trust off (the extension runs only in trusted workspaces), no window restore, startup editor or tips, quick suggestions off, AI features off, `oak.executablePath` set to the binary and `oak.logLevel` set to `info`.
3. Runs `Contents/MacOS/Code` directly with `--user-data-dir`, `--extensions-dir=~/.cache/oak-automation/vscode-extensions`, `--remote-debugging-port`, `--logsPath=~/.cache/oak-automation/logs`, `--extensionDevelopmentPath=editors/code` and the workspace. `open -n -a` would hand the launch to the user's running instance, and so would `VSCODE_IPC_HOOK*` in the environment, so `ELECTRON_*` and `VSCODE_*` variables are removed first. A shell inside VS Code or Positron also inherits `ELECTRON_RUN_AS_NODE=1`, which makes the app fail with "bad option".
4. Connects the agent-browser session to the workbench page (`vscode-file:` URL) and waits for the status bar.

The window title starts with "[Extension Development Host]". VS Code's built-in R grammar gives `.R` files the `r` language id, which activates the extension; no R extension is needed.

## Which oak

`oak language-server` on `main` is a stub that advertises no capabilities, so completions and hover need a binary built from a branch with the server, for example the top of the current stack. Build it in a checkout or worktree of that branch and pass it with `--oak`.

To pick up a rebuilt `oak`, run `command "Oak: Restart Server"`, or `stop` and `start`.

## Logs

- Oak's output channel: `~/.cache/oak-automation/logs/window1/exthost/Posit.oak-vscode/Oak Language Server.log`. The server's stderr shows up there with an `[error]` prefix, whatever its level.
- Extension host: `logs/window1/exthost/exthost.log`. App stdout: `~/.cache/oak-automation/vscode.log`.

The logs folder is cleared on every `start`.

## Quirks

- **Go to Line.** `--at` and `--eol` move the cursor with Control+G. Keys sent straight after the box closes can be dropped (Control+Space was, every time), so `oak.mjs` waits for editor focus and 500 ms before going on.
- **Status bar lag.** The cursor position in the status bar (`#status.editor.selection`) updates a moment after the cursor moves, so a read right after a move can show the old position.
- **Focus.** The editor's focused element is `.native-edit-context` (VS Code's EditContext input), not a `textarea`.
