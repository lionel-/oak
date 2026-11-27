import * as vscode from "vscode";

import { Lsp } from "./lsp";

let lsp: Lsp | undefined;

export function activate(context: vscode.ExtensionContext) {
	const channel = vscode.window.createOutputChannel("Oak Language Server", {
		log: true,
	});
	lsp = new Lsp(channel, context.asAbsolutePath("bin"));

	context.subscriptions.push(
		channel,
		vscode.commands.registerCommand("oak.restart", () => lsp?.restart()),
		vscode.workspace.onDidChangeConfiguration((event) => {
			// These settings are read when the server starts.
			if (
				event.affectsConfiguration("oak.executablePath") ||
				event.affectsConfiguration("oak.helpRendering.enabled") ||
				event.affectsConfiguration("oak.logLevel")
			) {
				lsp?.restart();
			}
		}),
	);

	lsp.start();

	// For the extension tests. Their bundle has its own copy of `src/`, so
	// they can't reach this `lsp` by importing a module, only through the
	// activation result.
	return { __private: { lsp } };
}

export async function deactivate() {
	await lsp?.stop();
}
