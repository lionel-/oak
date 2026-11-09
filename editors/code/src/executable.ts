import * as fs from "node:fs";

import * as vscode from "vscode";
import which from "which";

/**
 * Uses `oak.executablePath` when set, or looks for `oak` on the `PATH` when
 * unset. The extension does not bundle an executable.
 */
export async function resolveExecutable(
	executablePath: string | null | undefined,
	channel: vscode.LogOutputChannel,
): Promise<string> {
	if (executablePath) {
		if (!fs.existsSync(executablePath)) {
			throw new Error(
				`\`oak.executablePath\` does not exist: ${executablePath}`,
			);
		}
		channel.info(`Using \`oak.executablePath\`: ${executablePath}`);
		return executablePath;
	}

	const found = await which("oak", { nothrow: true });
	if (!found) {
		throw new Error(
			"Can't find `oak` on the `PATH`. Set `oak.executablePath`, or add the directory holding `oak` (for example `target/debug` after `cargo build`) to the `PATH`.",
		);
	}
	channel.info(`Using \`oak\` from the \`PATH\`: ${found}`);
	return found;
}
