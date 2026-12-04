import * as assert from "node:assert";
import * as path from "node:path";

import * as vscode from "vscode";

import type { Lsp } from "../lsp";

interface ExtensionApi {
	__private: { lsp: Lsp };
}

interface OakSection {
	diagnostics: { enabled: boolean };
	symbols: { includeAssignmentsInBlocks: boolean };
	workspaceSymbols: { includeCommentSections: boolean };
}

// The tests share one extension host and its settings. Each leaves
// `oak.executablePath` unset so the next test uses the `PATH`.
suite("Oak extension", () => {
	let lsp: Lsp;

	suiteSetup(async () => {
		const document = await vscode.workspace.openTextDocument({
			language: "r",
			content: "1 + 1\n",
		});
		await vscode.window.showTextDocument(document);

		const extension =
			vscode.extensions.getExtension<ExtensionApi>("Posit.oak-vscode");
		assert.ok(extension);
		lsp = (await extension.activate()).__private.lsp;
	});

	test("starts `oak language-server` from the `PATH`", async () => {
		// `start()` queues behind the activation's start, so awaiting it
		// waits for that start attempt to finish.
		await lsp.start();

		assert.strictEqual(serverName(), "oak");
	});

	test("answers workspace/configuration with the open document's R settings", async () => {
		const document = vscode.window.activeTextEditor?.document;
		assert.ok(document);
		const config = vscode.workspace.getConfiguration("editor", document);
		const section = "tabSize";
		const previous = config.inspect<number>(section)?.globalLanguageValue;
		const global = vscode.workspace
			.getConfiguration("editor", document.uri)
			.get<number>(section);
		const tabSize = global === 7 ? 8 : 7;
		try {
			await config.update(
				section,
				tabSize,
				vscode.ConfigurationTarget.Global,
				true,
			);
			await setExecutablePath(fixture("fixture-server"));
			const values = await lsp
				.getClient()
				?.sendRequest("test/configuration", {
					items: [
						{
							section: "editor.tabSize",
							scopeUri: document.uri.toString(),
						},
						{ section: "editor.tabSize" },
					],
				});
			assert.deepStrictEqual(values, [tabSize, global]);
		} finally {
			await config.update(
				section,
				previous,
				vscode.ConfigurationTarget.Global,
				true,
			);
			await setExecutablePath(undefined);
		}
	});

	test("answers the `oak` section with renamed settings at their defaults until set", async () => {
		const config = vscode.workspace.getConfiguration("oak");
		const sections = [
			"diagnostics.enabled",
			"symbols.includeAssignmentsInBlocks",
			"workspaceSymbols.includeCommentSections",
		];
		// The runner reuses its user data directory, so an interrupted run can
		// leave values that override the defaults.
		const previous = sections.map(
			(section) => config.inspect<boolean>(section)?.globalValue,
		);
		try {
			for (const section of sections) {
				await config.update(
					section,
					undefined,
					vscode.ConfigurationTarget.Global,
				);
			}
			await setExecutablePath(fixture("fixture-server"));
			assert.deepStrictEqual(await renamedSettings(), [
				true,
				false,
				false,
			]);

			await config.update(
				"diagnostics.enabled",
				false,
				vscode.ConfigurationTarget.Global,
			);
			assert.deepStrictEqual(await renamedSettings(), [
				false,
				false,
				false,
			]);
		} finally {
			for (const [i, section] of sections.entries()) {
				await config.update(
					section,
					previous[i],
					vscode.ConfigurationTarget.Global,
				);
			}
			await setExecutablePath(undefined);
		}

		async function renamedSettings() {
			const values = await lsp
				.getClient()
				?.sendRequest<[OakSection]>("test/configuration", {
					items: [{ section: "oak" }],
				});
			assert.ok(values);
			const [oak] = values;
			return [
				oak.diagnostics.enabled,
				oak.symbols.includeAssignmentsInBlocks,
				oak.workspaceSymbols.includeCommentSections,
			];
		}
	});

	test("restarts with `oak.executablePath` when it changes", async () => {
		await setExecutablePath(fixture("fixture-server"));
		assert.strictEqual(serverName(), "fixture-server");

		await setExecutablePath(undefined);
		assert.strictEqual(serverName(), "oak");
	});

	test("restarts when the old server doesn't answer `shutdown`", async () => {
		await setExecutablePath(fixture("fixture-ignore-shutdown"));
		assert.strictEqual(serverName(), "fixture-ignore-shutdown");

		// Without `setExecutablePath()`, whose trailing `start()` would start a
		// server even if the restart had given up after the failed stop
		await lsp.restart();
		assert.strictEqual(serverName(), "fixture-ignore-shutdown");

		await setExecutablePath(undefined);
	});

	test("doesn't start when `oak.executablePath` doesn't exist", async () => {
		await setExecutablePath("/nonexistent/oak");
		assert.strictEqual(lsp.getClient(), undefined);

		await setExecutablePath(undefined);
		assert.ok(lsp.getClient());
	});

	/**
	 * Waits for the settings-triggered restart by queuing `start()` behind it.
	 * If the restart succeeds, the queued `start()` is a no-op.
	 */
	async function setExecutablePath(path: string | undefined) {
		await vscode.workspace
			.getConfiguration("oak")
			.update("executablePath", path, vscode.ConfigurationTarget.Global);
		await lsp.start();
	}

	function serverName(): string | undefined {
		return lsp.getClient()?.initializeResult?.serverInfo?.name;
	}

	// `__dirname` is `out/test/`, where the test bundle lives
	function fixture(name: string): string {
		return path.resolve(__dirname, "../../src/test/fixtures", name);
	}
});
