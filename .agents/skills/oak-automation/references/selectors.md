# Workbench selectors

Confirmed live in VS Code and Positron (December 2026). Everything below is in the workbench page itself, so `oak.mjs eval` and agent-browser's native commands reach it; there are no webviews involved.

| What | Selector or method | Notes |
| --- | --- | --- |
| Workbench ready | `.monaco-workbench .part.statusbar` | |
| Active editor tab | `.editor-group-container.active .tab.active` | `aria-label` starts with the file name |
| Editor focus | `document.activeElement.closest(".editor-instance .monaco-editor")` | The focused element is `.native-edit-context` |
| Cursor position | `document.getElementById("status.editor.selection")` | "Ln 4, Col 4"; lags a moment behind moves |
| Editor lines | `.editor-instance .view-line` | Only rendered lines |
| Suggest widget | `.editor-widget.suggest-widget.visible` | |
| Suggest pending | `.suggest-widget .message` while visible | "Loading..." text; `display: none` once items arrive |
| Suggest rows | `.suggest-widget .monaco-list-row` | Virtual list: about 12 rendered. Order by `data-index`; total in `aria-setsize`; `aria-label` is "label, Kind" |
| Row parts | `.label-name`, `.signature-label`, `.qualifier-label`, `.details-label` | Read with `textContent`; `innerText` was empty in a background window |
| Row kind | `.suggest-icon` class `codicon-symbol-<kind>` | `function`, `struct` (session variable), `module` (`pkg::`), `text` (word-based) |
| Hover | `.monaco-hover:not(.hidden) .monaco-hover-content` | Opened with "Show or Focus Hover" |
| Quick input | `.quick-input-widget` with `style.display !== "none"` | Palette input value starts as `>`; Go to Line (Control+G) starts as `:` |
| Palette rows | `.quick-input-widget .monaco-list-row` | `aria-label` is "Title, keybinding, group" |
| Problems rows | `.markers-panel .monaco-list-row` | `aria-label` such as "Warning: No symbol named 'mea' in scope. at line 4 and character 1." The first row is the file |

## Positron console

| What | Selector | Notes |
| --- | --- | --- |
| Console | `.console-instance` (the visible one) | |
| Input line | `.console-instance .console-input` | Visible while R is busy too |
| Activities | `.console-instance-container > .runtime-activity` | One per submitted input, with its output; `.activity-input` holds the prompt and code |
| Busy | `.console-resource-monitor.busy` | The resource monitor in the console's action bar |
| Booted | "R x.y.z started." in the container's text | |

## Keys

| Action | Key |
| --- | --- |
| Trigger suggest | Control+Space (also on macOS) |
| Go to Line/Column | Control+G |
| Command palette | Meta+Shift+P |
| Close widget or hover | Escape |
