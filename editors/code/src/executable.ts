import * as fs from "node:fs";
import * as path from "node:path";

import * as vscode from "vscode";
import which from "which";

/**
 * A configured executable overrides the bundled one. Development builds
 * without a bundle use the PATH.
 */
export async function resolveExecutable(
	executablePath: string | null | undefined,
	binDir: string,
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

	const bundled = path.join(
		binDir,
		process.platform === "win32" ? "oak.exe" : "oak",
	);
	if (fs.existsSync(bundled)) {
		channel.info(`Using bundled Oak: ${bundled}`);
		return bundled;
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
