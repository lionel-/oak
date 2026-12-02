#!/usr/bin/env node

// Drive a scratch VS Code or Positron to check LSP behaviour live. Run without arguments for
// usage. agent-browser (session "oak") owns the browser connection, real input, and screenshots.
// Polling reads go over raw CDP into the workbench page, because spawning agent-browser for each
// poll is slow. Editors, the suggest widget, hovers, the Problems view and Positron's console are
// all in the workbench page, so no webview handling is needed.

import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

// OAK_INSTANCE isolates concurrent runs: its own agent-browser session, state directory and CDP
// port. Without it, everything below is the shared default.
const INSTANCE = process.env.OAK_INSTANCE ?? "";
if (INSTANCE && !/^[a-z0-9][a-z0-9-]{0,30}$/i.test(INSTANCE)) {
	console.error(
		"oak: OAK_INSTANCE must be 1-31 letters, digits, or dashes, starting with a letter or digit",
	);
	process.exit(1);
}
const SESSION = INSTANCE ? `oak-${INSTANCE}` : "oak";
const MIN_AGENT_BROWSER = [0, 39];
const REPO_ROOT = path.resolve(
	path.dirname(fileURLToPath(import.meta.url)),
	"../../../..",
);
// Not os.tmpdir(): agent shells may get a per-conversation TMPDIR, and `stop` must find what an
// earlier conversation started. The scratch profiles also persist here.
const DEFAULT_STATE_DIR = path.join(os.homedir(), ".cache", "oak-automation");
const STATE_DIR = INSTANCE
	? path.join(DEFAULT_STATE_DIR, "instances", INSTANCE)
	: DEFAULT_STATE_DIR;
// Posit Assistant's pa.mjs uses 9333, 9334 and 9400-9999. Only one app runs per instance, so an
// instance needs one port: a name hash in 9201-9299.
const PORT_SLOT = [...INSTANCE].reduce(
	(h, c) => (h * 31 + c.charCodeAt(0)) % 99,
	0,
);
const PORT = INSTANCE ? 9201 + PORT_SLOT : 9200;
const HOSTS = {
	vscode: {
		name: "VS Code",
		app:
			process.env.OAK_VSCODE_APP ??
			"/Applications/Visual Studio Code.app",
		binary: "Contents/MacOS/Code",
	},
	positron: {
		name: "Positron",
		app: process.env.OAK_POSITRON_APP ?? "/Applications/Positron.app",
		binary: "Contents/MacOS/Positron",
	},
};
const CLI = "Contents/Resources/app/bin/code";
const DEFAULT_OAK = path.join(REPO_ROOT, "target/debug/oak");
const EXTENSION_PATH = path.join(REPO_ROOT, "editors/code");
const HOST_FILE = path.join(STATE_DIR, "host.json");
const LOGS_DIR = path.join(STATE_DIR, "logs");
const DEFAULT_TIMEOUT_S = 30;

const USAGE = `Usage: oak.mjs <command> [options]

  start vscode [--oak PATH] [--workspace DIR] [-- ARGS...]
                             VS Code with Oak's extension from editors/code, using the oak
                             binary at --oak (default target/debug/oak)
  start positron [--oak PATH | --ark PATH] [--workspace DIR] [-- ARGS...]
                             Positron with Oak's extension (R sessions disabled), or with
                             --ark: an R session on that ark binary with ARK_LSP_HOST=oak
  stop                       Stop what start launched and close the session

  open <file> [--at L:C]     Open a file (relative to the workspace) in the editor
  goto <L:C | L>             Move the cursor; a bare line number goes to the end of the line
  type <text> [--at L:C | --eol L]
                             Type into the focused editor, optionally moving the cursor first
  complete [--at L:C | --eol L]
                             Trigger suggest, print the rows as label<TAB>detail with timing
  hover [--at L:C]           Show the hover at the cursor and print its text
  diagnostics                Print the Problems view rows (all open files)
  console <code> [--no-wait] Run R code in Positron's console and print its output
  command <title>            Run a command palette command by its title
  eval <js | ->              Evaluate JS in the workbench page (- reads stdin)
  shot <file.png>            Screenshot the window

  Options: --timeout <seconds> for complete, hover and console (default ${DEFAULT_TIMEOUT_S})
  Native agent-browser commands: agent-browser --session ${SESSION} <command>
  CDP port ${PORT}; profiles, logs and the default workspace live in ${STATE_DIR}
  OAK_INSTANCE=<name> isolates a concurrent run: own session, state directory and port.`;

class OakError extends Error {}

function fail(message) {
	throw new OakError(message);
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// ---------------------------------------------------------------------------------------------
// Processes

/**
 * The env without ELECTRON_* / VSCODE_* vars. A shell inside VS Code or Positron inherits
 * `ELECTRON_RUN_AS_NODE=1` ("bad option") and `VSCODE_IPC_HOOK*`, which would route the launch,
 * or a CLI call, to the user's running instance.
 */
function cleanEnv() {
	return Object.fromEntries(
		Object.entries(process.env).filter(
			([key]) => !/^(ELECTRON|VSCODE)_/.test(key),
		),
	);
}

function run(command, args) {
	return spawnSync(command, args, { encoding: "utf8", env: cleanEnv() });
}

function listenerPid(port) {
	const pid = run("lsof", [
		"-nP",
		`-iTCP:${port}`,
		"-sTCP:LISTEN",
		"-t",
	]).stdout.split("\n")[0];
	return pid ? Number(pid) : null;
}

function psCommand(pid) {
	return run("ps", ["-o", "command=", "-p", String(pid)]).stdout.trim();
}

async function waitUntil(check, timeoutMs, intervalMs = 200) {
	const deadline = Date.now() + timeoutMs;
	for (;;) {
		const value = await check();
		if (value) {
			return value;
		}
		if (Date.now() > deadline) {
			return null;
		}
		await sleep(intervalMs);
	}
}

function readHost() {
	if (!fs.existsSync(HOST_FILE)) {
		fail("no host recorded; run oak.mjs start <host> first");
	}
	return JSON.parse(fs.readFileSync(HOST_FILE, "utf8"));
}

// ---------------------------------------------------------------------------------------------
// agent-browser

function ab(args, { allowFail = false } = {}) {
	const result = spawnSync("agent-browser", ["--session", SESSION, ...args], {
		encoding: "utf8",
	});
	if (result.error) {
		fail(
			"agent-browser not found on PATH; run: npm i -g agent-browser@latest",
		);
	}
	if (result.status !== 0 && !allowFail) {
		fail(
			`agent-browser ${args.join(" ")} failed: ${(result.stderr || result.stdout).trim()}`,
		);
	}
	return result.stdout.trim();
}

function abJson(args) {
	return JSON.parse(ab([...args, "--json"])).data;
}

function checkAgentBrowserVersion() {
	const result = spawnSync("agent-browser", ["--version"], {
		encoding: "utf8",
	});
	if (result.error) {
		fail(
			"agent-browser not found on PATH; run: npm i -g agent-browser@latest",
		);
	}
	const [major, minor] = (result.stdout.match(/(\d+)\.(\d+)/) ?? [])
		.slice(1)
		.map(Number);
	const [minMajor, minMinor] = MIN_AGENT_BROWSER;
	if (major < minMajor || (major === minMajor && minor < minMinor)) {
		fail(
			`agent-browser ${result.stdout.trim()} is too old (need >= ${MIN_AGENT_BROWSER.join(".")}); ` +
				"run: npm i -g agent-browser@latest",
		);
	}
}

function sessionActive() {
	return abJson(["session", "list"]).sessions.some(
		(s) => (s.name ?? s) === SESSION,
	);
}

// Without a live session, agent-browser commands silently launch a fresh headless Chrome.
function requireSession() {
	if (!sessionActive()) {
		fail(`no "${SESSION}" session; run oak.mjs start <host> first`);
	}
}

function press(key) {
	ab(["press", key]);
}

// ---------------------------------------------------------------------------------------------
// Raw CDP

async function listTargets(port) {
	const response = await fetch(`http://127.0.0.1:${port}/json/list`).catch(
		() => null,
	);
	return response?.ok ? response.json() : [];
}

const isWorkbench = (t) =>
	t.type === "page" && t.url.startsWith("vscode-file:");

class Cdp {
	#ws;
	#nextId = 0;
	#pending = new Map();

	static async open(wsUrl) {
		const ws = new WebSocket(wsUrl);
		await new Promise((resolve, reject) => {
			ws.onopen = resolve;
			ws.onerror = () =>
				reject(new OakError(`CDP connection failed: ${wsUrl}`));
		});
		return new Cdp(ws);
	}

	constructor(ws) {
		this.#ws = ws;
		ws.onmessage = (event) => {
			const message = JSON.parse(event.data);
			const pending = this.#pending.get(message.id);
			if (!pending) {
				return;
			}
			this.#pending.delete(message.id);
			if (message.error) {
				pending.reject(new OakError(message.error.message));
			} else {
				pending.resolve(message.result);
			}
		};
	}

	send(method, params) {
		const id = ++this.#nextId;
		return new Promise((resolve, reject) => {
			this.#pending.set(id, { resolve, reject });
			this.#ws.send(JSON.stringify({ id, method, params }));
		});
	}

	async evaluate(expression) {
		const result = await this.send("Runtime.evaluate", {
			expression,
			awaitPromise: true,
			returnByValue: true,
		});
		if (result.exceptionDetails) {
			const details = result.exceptionDetails;
			fail(
				details.exception?.description?.split("\n")[0] ?? details.text,
			);
		}
		return result.result.value;
	}

	/** Evaluate `fn(arg)` in the page; `fn` must be self-contained. */
	run(fn, arg = null) {
		return this.evaluate(`(${fn})(${JSON.stringify(arg)})`);
	}

	close() {
		this.#ws.close();
	}
}

async function workbenchTarget() {
	const targets = await listTargets(PORT);
	return (
		targets.find(isWorkbench) ??
		fail(`no workbench page on port ${PORT}; is the app up?`)
	);
}

async function withPage(fn) {
	requireSession();
	const cdp = await Cdp.open((await workbenchTarget()).webSocketDebuggerUrl);
	try {
		return await fn(cdp);
	} finally {
		cdp.close();
	}
}

// ---------------------------------------------------------------------------------------------
// Browser-side snippets: (arg) => JSON-serializable result. Each runs in the workbench page.

function snapVisible(selector) {
	const el = [...document.querySelectorAll(selector)].find((e) => {
		const r = e.getBoundingClientRect();
		return (
			r.width > 0 &&
			r.height > 0 &&
			e.checkVisibility({ visibilityProperty: true })
		);
	});
	return Boolean(el);
}

function snapActiveEditor() {
	const tab = document.querySelector(
		".editor-group-container.active .tab.active",
	);
	const focused = document.activeElement?.closest(".monaco-editor");
	return {
		tab: tab?.getAttribute("aria-label") ?? null,
		editorFocused: Boolean(focused?.closest(".editor-instance")),
		cursor:
			document
				.getElementById("status.editor.selection")
				?.textContent.trim() ?? null,
	};
}

// The suggest widget renders only the rows in view (about 12), so `total` comes from the rows'
// `aria-setsize`. While the provider is pending, the widget shows a "Loading..." message instead.
// Rows are read with `textContent`: `innerText` came back empty for them in a background window.
function snapSuggest() {
	const widget = document.querySelector(
		".editor-widget.suggest-widget.visible",
	);
	if (!widget) {
		return { visible: false };
	}
	const message = widget.querySelector(".message");
	const loading =
		message && message.checkVisibility()
			? message.textContent.trim()
			: null;
	const text = (row, selector) =>
		row.querySelector(selector)?.textContent.trim() ?? "";
	const rows = [...widget.querySelectorAll(".monaco-list-row")]
		.sort((a, b) => Number(a.dataset.index) - Number(b.dataset.index))
		.map((row) => ({
			label: text(row, ".label-name") + text(row, ".signature-label"),
			detail: [text(row, ".qualifier-label"), text(row, ".details-label")]
				.filter(Boolean)
				.join(" "),
			kind: [...(row.querySelector(".suggest-icon")?.classList ?? [])]
				.find((c) => c.startsWith("codicon-symbol-"))
				?.replace("codicon-symbol-", ""),
		}));
	const total = Number(
		widget
			.querySelector(".monaco-list-row")
			?.getAttribute("aria-setsize") ?? 0,
	);
	return { visible: true, loading, rows, total };
}

function snapHover() {
	const hover = [
		...document.querySelectorAll(
			".monaco-hover:not(.hidden) .monaco-hover-content",
		),
	].find((h) => h.checkVisibility());
	return hover ? hover.innerText.trim() : null;
}

function snapProblems() {
	const rows = [
		...document.querySelectorAll(".markers-panel .monaco-list-row"),
	];
	return rows.map(
		(r) =>
			r.getAttribute("aria-label") ??
			r.innerText.replace(/\s+/g, " ").trim(),
	);
}

function snapQuickInput() {
	const widget = document.querySelector(".quick-input-widget");
	return Boolean(
		widget && widget.style.display !== "none" && widget.checkVisibility(),
	);
}

// The command palette's focused input and first row, whose aria-label is "<title>, <keybinding
// and group notes>". Null while the palette is closed or its input lacks focus.
function snapPalette() {
	const widget = document.querySelector(".quick-input-widget");
	const input = widget?.querySelector("input");
	if (
		!input ||
		widget.style.display === "none" ||
		document.activeElement !== input
	) {
		return null;
	}
	const first =
		widget.querySelector(".monaco-list-row")?.getAttribute("aria-label") ??
		null;
	return { input: input.value, first };
}

// Positron's console. The input line stays visible while R is busy; the busy state shows as the
// `busy` class on the console's resource monitor. Each submitted input and its output is one
// `.runtime-activity`. `started` is the "R x.y.z started." banner of a session that has booted.
function snapConsole() {
	const instance = [...document.querySelectorAll(".console-instance")].find(
		(e) => e.checkVisibility(),
	);
	if (!instance) {
		return null;
	}
	const container = instance.querySelector(".console-instance-container");
	const activities = [
		...(container?.querySelectorAll(":scope > .runtime-activity") ?? []),
	];
	return {
		started: / started\.\n/.test(container?.innerText ?? ""),
		busy: Boolean(document.querySelector(".console-resource-monitor.busy")),
		hasInput: Boolean(
			instance.querySelector(".console-input")?.checkVisibility(),
		),
		activities: activities.map((a) => a.innerText || a.textContent),
	};
}

// ---------------------------------------------------------------------------------------------
// Commands

const SCRATCH_SETTINGS = {
	// Restricted Mode disables extensions, Oak's included.
	"security.workspace.trust.enabled": false,
	// A restored window would sit beside the --extensionDevelopmentPath window.
	"window.restoreWindows": "none",
	"workbench.startupEditor": "none",
	"workbench.tips.enabled": false,
	"workbench.enableExperiments": false,
	"extensions.autoUpdate": false,
	"extensions.ignoreRecommendations": true,
	"update.mode": "none",
	"telemetry.telemetryLevel": "off",
	"chat.disableAIFeatures": true,
	"workbench.secondarySideBar.defaultVisibility": "hidden",
	// `complete` opens the suggest widget itself. Suggestions popping up while `type` runs would
	// leave the widget open with a stale filter.
	"editor.quickSuggestions": {
		other: "off",
		comments: "off",
		strings: "off",
	},
	"editor.suggestOnTriggerCharacters": false,
	"files.autoSave": "off",
	// Positron's "Import your settings from Visual Studio Code" toast; the second key is the
	// deprecated name older builds read.
	"workbench.settings.importFromVSCode.enabled": false,
	"positron.importSettings.enable": false,
};

function hostSettings(host, { oak, ark }) {
	if (ark) {
		return {
			"positron.r.kernel.path": ark,
			// Merged into the kernel's environment by positron-r's `createJupyterKernelSpec()`.
			"positron.r.kernel.env": { ARK_LSP_HOST: "oak" },
			"positron.r.kernel.logLevel": "info",
			"positron.r.kernel.warnOnVersionMismatch": false,
			"[r]": { "interpreters.startupBehavior": "always" },
			"[python]": { "interpreters.startupBehavior": "disabled" },
		};
	}
	return {
		"oak.executablePath": oak,
		"oak.logLevel": "info",
		// In Positron an R session would start Ark's LSP next to Oak's extension.
		...(host === "positron"
			? { "interpreters.startupBehavior": "disabled" }
			: {}),
	};
}

async function start(host, { oak, ark, workspace }, extraArgs) {
	const spec =
		HOSTS[host] ?? fail(`unknown host "${host}" (vscode, positron)`);
	if (sessionActive()) {
		fail(
			`a "${SESSION}" session is already active; run oak.mjs stop first`,
		);
	}
	const binary = path.join(spec.app, spec.binary);
	if (!fs.existsSync(binary)) {
		fail(`${spec.name} not found at ${spec.app}`);
	}
	if (listenerPid(PORT)) {
		fail(`port ${PORT} is in use; run oak.mjs stop or set OAK_INSTANCE`);
	}
	if (ark && host !== "positron") {
		fail("--ark is only for start positron");
	}
	if (ark && oak) {
		fail(
			"--ark and --oak are exclusive: --ark uses the Ark LSP, not the extension",
		);
	}
	if (ark) {
		ark = path.resolve(ark);
		if (!fs.existsSync(ark)) {
			fail(`no ark binary at ${ark}`);
		}
	} else {
		oak = path.resolve(oak ?? DEFAULT_OAK);
		if (!fs.existsSync(oak)) {
			fail(`no oak binary at ${oak}; run cargo build -p oak`);
		}
		if (!fs.existsSync(path.join(EXTENSION_PATH, "dist/extension.js"))) {
			fail(
				"no extension build in editors/code/dist; run: npm ci && npm run compile there",
			);
		}
	}

	const profile = path.join(STATE_DIR, `${host}-profile`);
	const settingsDir = path.join(profile, "User");
	fs.mkdirSync(settingsDir, { recursive: true });
	const settings = {
		...SCRATCH_SETTINGS,
		...hostSettings(host, { oak, ark }),
	};
	fs.writeFileSync(
		path.join(settingsDir, "settings.json"),
		JSON.stringify(settings, null, "\t"),
	);
	const folder = path.resolve(workspace ?? path.join(STATE_DIR, "workspace"));
	fs.mkdirSync(folder, { recursive: true });
	fs.rmSync(LOGS_DIR, { recursive: true, force: true });
	// Hot exit keeps unsaved buffers across `stop`; they would reopen dirty on the next start.
	fs.rmSync(path.join(profile, "Backups"), { recursive: true, force: true });

	const args = [
		`--user-data-dir=${profile}`,
		`--extensions-dir=${path.join(STATE_DIR, `${host}-extensions`)}`,
		`--remote-debugging-port=${PORT}`,
		`--logsPath=${LOGS_DIR}`,
		...(ark ? [] : [`--extensionDevelopmentPath=${EXTENSION_PATH}`]),
		...extraArgs,
		folder,
	];
	const log = fs.openSync(path.join(STATE_DIR, `${host}.log`), "w");
	// The app binary directly: `open -n -a` would hand the launch to a running instance.
	const child = spawn(binary, args, {
		detached: true,
		stdio: ["ignore", log, log],
		env: cleanEnv(),
	});
	child.unref();
	fs.writeFileSync(
		HOST_FILE,
		JSON.stringify({ host, profile, folder, oak, ark }, null, "\t"),
	);

	const up = await waitUntil(
		async () => (await listTargets(PORT)).some(isWorkbench),
		60_000,
	);
	if (!up) {
		fail(
			`${spec.name} did not start; see ${path.join(STATE_DIR, `${host}.log`)}`,
		);
	}
	ab(["connect", String(PORT)]);
	const settled = await waitUntil(() => {
		const tab = abJson(["tab", "list"]).tabs.find((t) =>
			t.url.startsWith("vscode-file:"),
		);
		if (tab && !tab.active) {
			ab(["tab", tab.targetId]);
		}
		return ab(["get", "url"]).startsWith("vscode-file:");
	}, 15_000);
	if (!settled) {
		fail(`could not attach to the ${spec.name} workbench page`);
	}
	await withPage((cdp) =>
		waitUntil(
			() => cdp.run(snapVisible, ".monaco-workbench .part.statusbar"),
			30_000,
		),
	);

	let lsp = `Oak's extension (oak: ${oak})`;
	if (ark) {
		// The profile keeps the panel layout, so the panel may come back on another tab, such as
		// Problems, with the console hidden.
		const ready = await withPage(async (cdp) => {
			if (!(await waitUntil(() => cdp.run(snapConsole), 10_000))) {
				await runCommand(cdp, "Console: Focus Console");
			}
			return waitUntil(async () => {
				const state = await cdp.run(snapConsole);
				return state?.started && state.hasInput && !state.busy;
			}, 90_000);
		});
		if (!ready) {
			fail("the R console did not become ready; take a screenshot");
		}
		lsp = `Ark LSP (ark: ${ark}, ARK_LSP_HOST=oak)`;
	}
	console.log(
		`${host} ready: ${ab(["get", "title"])}\n  lsp: ${lsp}\n  workspace: ${folder}` +
			`\n  logs: ${LOGS_DIR}\n  cdp: ${PORT}, session ${SESSION}` +
			(extraArgs.length ? `\n  extra args: ${extraArgs.join(" ")}` : ""),
	);
}

async function stop() {
	const stopped = [];
	const pid = listenerPid(PORT);
	// SIGTERM only the main process (the CDP listener), and only if it runs one of our scratch
	// profiles. Killing Electron's helpers too makes it respawn them instead of exiting.
	// Exact profile paths: the default STATE_DIR is a prefix of every instance's.
	const ours = (command) =>
		Object.keys(HOSTS).some((host) =>
			command.includes(
				`--user-data-dir=${path.join(STATE_DIR, `${host}-profile`)} `,
			),
		);
	if (pid && ours(psCommand(pid))) {
		process.kill(pid, "SIGTERM");
		stopped.push(`app (pid ${pid})`);
	} else if (pid) {
		console.error(
			`oak: port ${PORT} belongs to pid ${pid}, which is not ours; left it running`,
		);
	}
	if (sessionActive()) {
		ab(["close"], { allowFail: true });
		stopped.push(`agent-browser session "${SESSION}"`);
	}
	const released = await waitUntil(
		() => !(pid && listenerPid(PORT) === pid) && !sessionActive(),
		30_000,
		500,
	);
	console.log(
		stopped.length ? `stopped: ${stopped.join(", ")}` : "nothing to stop",
	);
	if (!released) {
		console.error("oak: some processes are still shutting down");
	}
}

/** Run a command palette command by its title, e.g. "View: Focus Active Editor Group". */
async function runCommand(cdp, title) {
	// A console that starts up takes focus, which closes the palette before its rows render.
	try {
		await runCommandOnce(cdp, title);
	} catch (error) {
		if (!(error instanceof OakError)) {
			throw error;
		}
		await sleep(500);
		await runCommandOnce(cdp, title);
	}
}

async function runCommandOnce(cdp, title) {
	press("Meta+Shift+p");
	// The widget shows before its input holds the ">" prefix and has focus. Text typed earlier
	// replaces the prefix, which turns the palette into file search; Enter then runs nothing and
	// the next keystrokes go to whatever had focus.
	const ready = await waitUntil(
		async () => (await cdp.run(snapPalette))?.input === ">",
		5_000,
		50,
	);
	if (!ready) {
		fail("the command palette did not open");
	}
	ab(["keyboard", "inserttext", title]);
	// A prefix: hosts word some titles differently ("View: Focus Problems (Errors, Warnings,
	// Infos)" in Positron).
	const isTitle = (label) => label?.startsWith(title);
	const matched = await waitUntil(
		async () => isTitle((await cdp.run(snapPalette))?.first),
		3_000,
		50,
	);
	if (!matched) {
		const state = await cdp.run(snapPalette);
		if (state) {
			press("Escape");
		}
		fail(
			`no command titled "${title}" (first row: ${JSON.stringify(state?.first)})`,
		);
	}
	press("Enter");
	await waitUntil(async () => !(await cdp.run(snapQuickInput)), 5_000);
}

/** Move the cursor in the active editor: `L:C`, or `L` for the end of line L. */
async function gotoPosition(cdp, position) {
	const match = String(position).match(/^(\d+)(?::(\d+))?$/);
	if (!match) {
		fail(`bad position "${position}" (L:C or L)`);
	}
	await focusEditor(cdp);
	press("Control+g");
	if (!(await waitUntil(() => cdp.run(snapQuickInput), 5_000))) {
		fail("Go to Line did not open");
	}
	ab([
		"keyboard",
		"inserttext",
		match[2] ? `${match[1]}:${match[2]}` : match[1],
	]);
	await sleep(100);
	press("Enter");
	await waitUntil(async () => !(await cdp.run(snapQuickInput)), 5_000);
	await waitUntil(
		async () => (await cdp.run(snapActiveEditor)).editorFocused,
		3_000,
		50,
	);
	if (!match[2]) {
		press("End");
	}
	// A Control+Space sent straight after the move never opened the suggest widget; the same key
	// a second later did.
	await sleep(500);
}

async function focusEditor(cdp) {
	if ((await cdp.run(snapActiveEditor)).editorFocused) {
		return;
	}
	await runCommand(cdp, "View: Focus Active Editor Group");
	if (
		!(await waitUntil(
			async () => (await cdp.run(snapActiveEditor)).editorFocused,
			3_000,
		))
	) {
		fail("no editor has focus; open a file first");
	}
}

async function open(file, { at }) {
	const { host, profile, folder } = readHost();
	const target = path.resolve(folder, file);
	if (!fs.existsSync(target)) {
		fail(`no such file: ${target}`);
	}
	// The app's CLI finds the running instance through the IPC socket of its --user-data-dir.
	const cli = path.join(HOSTS[host].app, CLI);
	const result = run(cli, [
		`--user-data-dir=${profile}`,
		"--reuse-window",
		...(at ? ["--goto", `${target}:${at}`] : [target]),
	]);
	if (result.status !== 0) {
		fail(`${cli} failed: ${result.stderr || result.stdout}`);
	}
	const name = path.basename(target);
	await withPage(async (cdp) => {
		const opened = await waitUntil(async () => {
			const state = await cdp.run(snapActiveEditor);
			return state.tab?.startsWith(name) && state.editorFocused && state;
		}, 10_000);
		if (!opened) {
			fail(`${name} did not open in the active editor`);
		}
		console.log(
			`opened ${opened.tab}${opened.cursor ? ` (${opened.cursor})` : ""}`,
		);
	});
}

async function moveIfAsked(cdp, { at, eol }) {
	if (at) {
		await gotoPosition(cdp, at);
	} else if (eol) {
		await gotoPosition(cdp, eol);
	} else {
		await focusEditor(cdp);
	}
}

async function typeText(text, options) {
	await withPage(async (cdp) => {
		await moveIfAsked(cdp, options);
		ab(["keyboard", "type", text]);
		// The status bar's cursor position updates after a short delay.
		await sleep(300);
		console.log(
			`typed ${JSON.stringify(text)} (${(await cdp.run(snapActiveEditor)).cursor})`,
		);
	});
}

async function complete(options, timeoutMs) {
	await withPage(async (cdp) => {
		await moveIfAsked(cdp, options);
		if ((await cdp.run(snapSuggest)).visible) {
			press("Escape");
		}
		const started = Date.now();
		press("Control+Space");
		let firstShown = null;
		const result = await waitUntil(
			async () => {
				const s = await cdp.run(snapSuggest);
				if (s.visible && firstShown === null) {
					firstShown = Date.now() - started;
				}
				return s.visible && !s.loading && s;
			},
			timeoutMs,
			50,
		);
		const elapsed = Date.now() - started;
		if (!result) {
			const s = await cdp.run(snapSuggest);
			fail(
				s.visible
					? `suggest still shows "${s.loading}" after ${elapsed} ms`
					: `no suggest widget after ${elapsed} ms (no completions, or the editor lost focus)`,
			);
		}
		console.log(
			`${result.total} items in ${elapsed} ms (widget shown at ${firstShown} ms); first ${result.rows.length}:`,
		);
		for (const row of result.rows) {
			console.log(
				[row.label, row.detail, row.kind ? `[${row.kind}]` : ""]
					.join("\t")
					.trimEnd(),
			);
		}
	});
}

async function hover({ at }, timeoutMs) {
	await withPage(async (cdp) => {
		await moveIfAsked(cdp, { at });
		const started = Date.now();
		await runCommand(cdp, "Show or Focus Hover");
		const text = await waitUntil(
			async () => {
				const t = await cdp.run(snapHover);
				return t && !/^Loading\.*$/.test(t) && t;
			},
			timeoutMs,
			100,
		);
		if (!text) {
			fail(`no hover after ${Date.now() - started} ms`);
		}
		console.log(`(${Date.now() - started} ms)\n${text}`);
	});
}

async function diagnostics() {
	await withPage(async (cdp) => {
		await runCommand(cdp, "View: Focus Problems");
		await waitUntil(() => cdp.run(snapVisible, ".markers-panel"), 5_000);
		await sleep(300);
		const rows = await cdp.run(snapProblems);
		console.log(rows.length ? rows.join("\n") : "no problems");
	});
}

async function consoleRun(code, { wait, timeoutMs }) {
	if (readHost().host !== "positron") {
		fail("console is only for Positron");
	}
	await withPage(async (cdp) => {
		// Also brings the console into view when the panel shows another tab.
		await runCommand(cdp, "Console: Focus Console");
		const before = await waitUntil(() => cdp.run(snapConsole), 3_000);
		if (!before) {
			fail("no console is visible (no R session?)");
		}
		if (before.busy) {
			fail("R is busy; wait and retry");
		}
		const focused = await waitUntil(
			() =>
				cdp.evaluate(
					`Boolean(document.activeElement?.closest(".console-input"))`,
				),
			3_000,
			50,
		);
		if (!focused) {
			fail("could not focus the console input");
		}
		ab(["keyboard", "inserttext", code]);
		press("Enter");
		const started = Date.now();
		const accepted = await waitUntil(
			async () =>
				(await cdp.run(snapConsole)).activities.length >
				before.activities.length,
			5_000,
			20,
		);
		if (!accepted) {
			fail("the console did not accept the input (focus elsewhere?)");
		}
		if (!wait) {
			const { busy } = await cdp.run(snapConsole);
			console.log(
				busy
					? "submitted; R is busy"
					: "submitted; R is already idle again",
			);
			return;
		}
		// The busy class can lag the new activity, so idle counts only once R was seen busy or
		// after a grace period for inputs that finish faster than one poll.
		let sawBusy = false;
		const done = await waitUntil(
			async () => {
				const { busy } = await cdp.run(snapConsole);
				sawBusy ||= busy;
				return !busy && (sawBusy || Date.now() - started > 500);
			},
			timeoutMs,
			50,
		);
		if (!done) {
			fail(`R still busy after ${timeoutMs / 1000}s`);
		}
		const after = await cdp.run(snapConsole);
		const output = after.activities
			.slice(before.activities.length)
			.join("\n")
			.trim();
		console.log(`(${Date.now() - started} ms)\n${output}`);
	});
}

async function shot(file) {
	await withPage(async (cdp) => {
		const { data } = await cdp.send("Page.captureScreenshot", {
			format: "png",
		});
		const out = path.resolve(file);
		fs.mkdirSync(path.dirname(out), { recursive: true });
		fs.writeFileSync(out, Buffer.from(data, "base64"));
		console.log(`saved ${out}`);
	});
}

function evalSnippet(js) {
	const source = js === "-" ? fs.readFileSync(0, "utf8") : js;
	const AsyncFunction = (async () => {}).constructor;
	let body = `return (${source});`;
	try {
		new AsyncFunction(body);
	} catch {
		body = source; // Statements: the caller must `return` a value.
	}
	return `(async () => { ${body} })()`;
}

function print(value) {
	if (value === undefined || value === null) {
		return;
	}
	console.log(
		typeof value === "string" ? value : JSON.stringify(value, null, 2),
	);
}

// ---------------------------------------------------------------------------------------------
// Main

async function main() {
	const { values, positionals, tokens } = parseArgs({
		allowPositionals: true,
		tokens: true,
		options: {
			oak: { type: "string" },
			ark: { type: "string" },
			workspace: { type: "string" },
			at: { type: "string" },
			eol: { type: "string" },
			"no-wait": { type: "boolean", default: false },
			timeout: { type: "string", default: String(DEFAULT_TIMEOUT_S) },
			help: { type: "boolean", short: "h", default: false },
		},
	});
	// `start ... -- ARGS` passes ARGS to the app. Other commands keep `--` as parseArgs does, so
	// `type -- "--x"` types "--x".
	const terminator = tokens.find((t) => t.kind === "option-terminator");
	const afterTerminator = terminator
		? process.argv.slice(2 + terminator.index + 1)
		: [];
	const extraArgs = positionals[0] === "start" ? afterTerminator : [];
	const [command, ...rest] = positionals.slice(
		0,
		positionals.length - extraArgs.length,
	);
	if (!command || values.help) {
		console.log(USAGE);
		return;
	}
	checkAgentBrowserVersion();
	const timeoutMs = Number(values.timeout) * 1000;
	const arg = () =>
		rest[0] ?? fail(`${command} needs an argument; see oak.mjs --help`);

	switch (command) {
		case "start":
			return start(arg(), values, extraArgs);
		case "stop":
			return stop();
		case "open":
			return open(arg(), values);
		case "goto":
			return withPage(async (cdp) => {
				await gotoPosition(cdp, arg());
				console.log((await cdp.run(snapActiveEditor)).cursor);
			});
		case "type":
			return typeText(arg(), values);
		case "complete":
			return complete(values, timeoutMs);
		case "hover":
			return hover(values, timeoutMs);
		case "diagnostics":
			return diagnostics();
		case "console":
			return consoleRun(arg(), { wait: !values["no-wait"], timeoutMs });
		case "command":
			return withPage((cdp) => runCommand(cdp, arg()));
		case "eval":
			return withPage(async (cdp) =>
				print(await cdp.evaluate(evalSnippet(arg()))),
			);
		case "shot":
			return shot(arg());
		default:
			return fail(`unknown command "${command}"; see oak.mjs --help`);
	}
}

main().catch((error) => {
	console.error(
		`oak: ${error instanceof OakError ? error.message : error.stack}`,
	);
	process.exit(1);
});
