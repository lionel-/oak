import * as vscode from "vscode";
import * as lc from "vscode-languageclient/node";

import { resolveExecutable } from "./executable";

/**
 * Owns the language client for the `oak language-server` process.
 *
 * `start()`, `stop()`, and `restart()` run one at a time, in call order, so a
 * settings change cannot restart the server while a start is in progress.
 * Their promises resolve even on failure. Errors are logged and shown to the
 * user because event handlers call these methods without awaiting them.
 *
 * A start waits for the server's `initialize` response with no deadline, and
 * the language client refuses to stop a client that is still starting. A
 * server that hangs there therefore holds the queue until the window reloads.
 * Recovering in place would mean spawning and killing the server process here
 * rather than letting the language client own it.
 */
export class Lsp {
	private client: lc.LanguageClient | undefined;
	private queue: Promise<void> = Promise.resolve();

	constructor(
		private readonly channel: vscode.LogOutputChannel,
		private readonly binDir: string,
	) {}

	/**
	 * The client from the last successful start, until `stop()` or
	 * `restart()`. Its server may have exited since.
	 */
	public getClient(): lc.LanguageClient | undefined {
		return this.client;
	}

	public start(): Promise<void> {
		return this.enqueue(() => this.startImpl());
	}

	public stop(): Promise<void> {
		return this.enqueue(() => this.stopImpl());
	}

	public restart(): Promise<void> {
		return this.enqueue(async () => {
			await this.stopImpl();
			await this.startImpl();
		});
	}

	private enqueue(task: () => Promise<void>): Promise<void> {
		this.queue = this.queue.then(async () => {
			try {
				await task();
			} catch (err) {
				const message =
					err instanceof Error ? err.message : String(err);
				this.channel.error(message);
				vscode.window.showErrorMessage(`Oak: ${message}`);
			}
		});
		return this.queue;
	}

	private async startImpl() {
		if (this.client) {
			return;
		}

		const config = vscode.workspace.getConfiguration("oak");
		const executable = await resolveExecutable(
			config.get<string | null>("executablePath"),
			this.binDir,
			this.channel,
		);

		const env = { ...process.env };
		const logLevel = config.get<string | null>("logLevel");
		if (logLevel) {
			env.OAK_LOG = logLevel;
		}

		// The server renders help by default, so only a `false` setting needs
		// to be passed on. Read inherited overrides from `process.env`, which
		// matches names case-insensitively on Windows, unlike the copied `env`.
		// Otherwise, we could miss a valid mixed-case override and add an
		// uppercase duplicate, which Node's Windows spawn would keep as the
		// first name in sort order.
		const renderHelp = config.get<boolean | null>("helpRendering.enabled");
		const helpOverride =
			process.env.OAK_HELP_RENDERING_ENABLED?.trim().toLowerCase();
		if (
			renderHelp === false &&
			!["1", "true", "0", "false"].includes(helpOverride ?? "")
		) {
			env.OAK_HELP_RENDERING_ENABLED = "0";
		}

		const serverOptions: lc.ServerOptions = {
			command: executable,
			args: ["language-server"],
			options: { env },
		};
		const clientOptions: lc.LanguageClientOptions = {
			documentSelector: [
				{ language: "r", scheme: "file" },
				{ language: "r", scheme: "untitled" },
			],
			outputChannel: this.channel,
			middleware: {
				workspace: {
					// The default handler scopes settings by `scopeUri` only, so it
					// misses language overrides such as `"[r]": { "editor.tabSize": 4 }`.
					// Reading `editor.*` through the open R document applies them.
					configuration: async (params, token, next) => {
						const values = await next(params, token);
						if (!Array.isArray(values)) {
							return values;
						}
						for (const [
							index,
							{ scopeUri, section },
						] of params.items.entries()) {
							if (!scopeUri || !section?.startsWith("editor.")) {
								continue;
							}
							const document =
								vscode.workspace.textDocuments.find(
									(doc) =>
										doc.uri.toString() ===
										vscode.Uri.parse(scopeUri).toString(),
								);
							if (document?.languageId === "r") {
								values[index] =
									vscode.workspace
										.getConfiguration(undefined, document)
										.get(section) ?? null;
							}
						}
						return values;
					},
				},
			},
		};

		const client = new lc.LanguageClient(
			"oak",
			"Oak Language Server",
			serverOptions,
			clientOptions,
		);
		await client.start();
		this.client = client;
	}

	private async stopImpl() {
		const client = this.client;
		this.client = undefined;

		// `dispose()` rejects when the server doesn't answer `shutdown` within
		// two seconds, after scheduling the process's termination. Log it and
		// carry on, so that `restart()` still starts a replacement.
		try {
			await client?.dispose();
		} catch (err) {
			const message = err instanceof Error ? err.message : String(err);
			this.channel.error(`Stopping the server failed: ${message}`);
		}
	}
}
