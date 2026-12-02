---
name: oak-automation
description: Launch and drive a scratch VS Code or Positron with the oak.mjs script (built on agent-browser) to check LSP behaviour live, such as completions, hover, diagnostics, and Positron console interaction. Covers Oak's VS Code extension (in VS Code or Positron) and the Ark LSP (Positron with a dev ark and ARK_LSP_HOST=oak). Use when asked to try a change in a real editor, check what the suggest widget or a hover shows, compare behaviour while R is busy and idle, or take screenshots of LSP features.
allowed-tools: Bash(node:*), Bash(agent-browser:*)
---

# Oak LSP automation

`scripts/oak.mjs` launches a second, scratch VS Code or Positron, attaches agent-browser to it, and drives the editor. Run it from the repo root:

```bash
OAK=.agents/skills/oak-automation/scripts/oak.mjs
node $OAK --help
```

It needs agent-browser 0.39 or newer and Node 22 or newer. All browser work happens in one agent-browser session named `oak`. **Always finish with `node $OAK stop`.** It stops only the app that `start` launched: the process listening on the instance's CDP port with the scratch profile in its command line.

The user's own VS Code and Positron are never touched. Don't connect agent-browser to them, and don't kill editor processes by name. Settings go into a scratch profile under `~/.cache/oak-automation`, rewritten on every start, and extensions into a scratch `--extensions-dir`, so the user's settings and extension folders stay as they are.

**Concurrent runs.** Another agent may be using the default session, port 9200 and `~/.cache/oak-automation`. Export `OAK_INSTANCE=<short-unique-name>` before every `oak.mjs` command to get your own session (`oak-<name>`, so write `agent-browser --session oak-<name>` for native commands), state directory (`~/.cache/oak-automation/instances/<name>`) and port (9201-9299, from a hash of the name; `--help` prints it). Never `stop` without your own `OAK_INSTANCE` while another run is live. Posit Assistant's `pa.mjs` uses 9333, 9334 and 9400-9999, so the two skills can run side by side.

This is a living skill. When something here turns out to be wrong or missing, update it (see "Keeping this skill current").

## Pick a host

| Host and LSP | Start | Details |
| --- | --- | --- |
| VS Code, Oak's extension | `start vscode [--oak PATH]` | `references/vscode.md` |
| Positron, Oak's extension | `start positron [--oak PATH]` | `references/positron.md` |
| Positron, Ark LSP | `start positron --ark PATH` | `references/positron.md` |

Oak's extension loads from `editors/code` with `--extensionDevelopmentPath`, so build it first (`npm ci && npm run compile` in `editors/code`). `--oak` defaults to `target/debug/oak`. `--ark` takes a dev `ark` binary; Positron runs it as the R kernel with `ARK_LSP_HOST=oak`. `--workspace DIR` opens another folder than the default `~/.cache/oak-automation/workspace`. Arguments after `--` go to the app unchanged. Read the host's reference before the first `start` on it.

## Core loop

```bash
node $OAK start vscode --oak target/debug/oak
node $OAK open check.R              # path relative to the workspace; --at L:C places the cursor
node $OAK type 'mea' --eol 4        # type at the end of line 4 (or --at L:C, or at the cursor)
node $OAK complete                  # rows as label<TAB>detail<TAB>[kind], with timing
node $OAK hover --at 2:2            # hover text at line 2, column 2
node $OAK diagnostics               # Problems view rows
node $OAK shot tmp/complete.png
node $OAK stop
```

Lines and columns are 1-based, as in the editor's status bar. `complete` closes an open suggest widget, presses Control+Space, and waits until the widget leaves "Loading...". It prints the item count (the rows' `aria-setsize`), the rendered rows (about 12, since the list is virtual), and the time from the key press to the finished widget. Timings include agent-browser's process start, so compare them with each other rather than reading them as server latency; the server's own timings are in its log. `complete` and `hover` take `--at L:C` or `--eol L` to move first; leave the suggest widget or hover open for a `shot`, and close it with `agent-browser --session oak press Escape`.

`console <code>` (Positron) types into the console and waits until R is idle again, then prints the input and output. With `--no-wait` it returns once R is busy, so editor commands run while R works.

`command "<title>"` runs a command palette command by its title (prefix match on the first row). `eval <js | ->` evaluates JS in the workbench page, where the editors, widgets, panels and Positron's console all live.

## Recipe: Ark LSP while R is busy

```bash
node $OAK start positron --ark ../ark/target/debug/ark
node $OAK open check.R                    # with `mea` on line 4
node $OAK console 'measure_session_only <- 1'
node $OAK complete --eol 4                # idle: static items plus measure_session_only
node $OAK console 'Sys.sleep(10)' --no-wait
node $OAK complete --eol 4                # busy: static items only
node $OAK shot tmp/busy.png
agent-browser --session oak press Escape
node $OAK hover --at 2:2                  # busy: signature only
```

Each command takes about a second, so a 10 s sleep leaves room for three or four checks. Check that R is still busy with `node $OAK eval '!!document.querySelector(".console-resource-monitor.busy")'`.

## Native agent-browser commands

Use `agent-browser --session oak <command>` for what oak.mjs doesn't wrap: `press Escape`, `press Enter`, `keyboard type`, `screenshot`. Run them only after `oak.mjs start`: without a live session, agent-browser quietly launches a fresh headless Chrome. In zsh, `AB="agent-browser --session oak"; $AB ...` fails because zsh doesn't split the variable; use a function (`ab() { agent-browser --session oak "$@"; }`).

- Keys go to whatever has focus. oak.mjs commands focus the editor or console themselves; after native commands, check `document.activeElement` with `eval`.
- `keyboard type` sends real key events, which Monaco handles like typing. `keyboard inserttext` inserts the whole string at once.
- Save screenshots under the repo's `tmp/` or a scratch directory, not `/tmp/`.

## Gotchas

- **Settings changes need a restart.** The scratch `settings.json` is rewritten on every `start`. To try another setting, edit `SCRATCH_SETTINGS` or `hostSettings()` in `oak.mjs`, or set it in the running window, which lasts until the next start.
- **Unsaved edits are dropped on start.** `start` clears the profile's hot-exit backups. An editor with unsaved changes ignores changes to the file on disk; run `command "File: Revert File"` before rewriting a file the editor has open.
- **Quick suggestions are off.** The scratch profile turns off suggestions while typing and on trigger characters, so `type` never leaves a stale widget open. `complete` is the only way the widget opens.
- **`innerText` can be empty** for elements of a window in the background, such as suggest rows. oak.mjs reads `textContent` where that happened; do the same in your `eval`s.

## Keeping this skill current

The agents that use this skill maintain it. VS Code, Positron and agent-browser all change, so each session doubles as a check. Update the skill when a selector stops matching, a recipe needs an extra step, `oak.mjs` misreports or hangs, or you work around a quirk the next agent would hit too.

1. Don't derail the task. Note the finding and raise it at a natural pause or at the end.
2. Confirm it live before writing it down, and record what you saw work.
3. Tell the user what you found and the change you propose, and make it once they agree.
4. Put it where it belongs: selectors in `references/selectors.md`, host launch details and quirks in `references/<host>.md`, recipes and warnings most tasks need in this file, behaviour in `scripts/oak.mjs` (rerun the affected commands on every host they touch).
5. Correct or delete stale text instead of adding exceptions next to it.
6. Format `oak.mjs` with Biome from `editors/code`, through stdin because its config covers only that folder: `cd editors/code && npx biome check --write --unsafe --stdin-file-path=oak.mjs < ../../.agents/skills/oak-automation/scripts/oak.mjs > /path/to/out.mjs`, then copy the output back. Without `--write`, stdin mode exits 1 even when there is nothing to change.
