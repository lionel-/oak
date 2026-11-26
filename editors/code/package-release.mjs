// Package a native binary from a release archive. Stage only the files needed
// at runtime, so packaging doesn't change how a development checkout starts.
import { execFileSync } from "node:child_process";
import fs from "node:fs/promises";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";

// VS Code targets for the triples in `dist-workspace.toml`.
const targets = {
	"aarch64-apple-darwin": "darwin-arm64",
	"x86_64-apple-darwin": "darwin-x64",
	"aarch64-unknown-linux-gnu": "linux-arm64",
	"x86_64-unknown-linux-gnu": "linux-x64",
	"aarch64-pc-windows-msvc": "win32-arm64",
	"x86_64-pc-windows-msvc": "win32-x64",
};

const require = createRequire(import.meta.url);
if (!process.argv[2]) {
	throw new Error(
		"Usage: npm run vsix:release -- <extracted archive>/oak-<target triple>/oak",
	);
}
const binary = path.resolve(process.argv[2]);

// Take the target from the archive's `oak-<triple>` directory rather than from
// Node's platform: the `--version` check below only proves the binary runs
// here, and Rosetta runs an x86-64 binary on Apple Silicon.
const triple = path.basename(path.dirname(binary)).replace(/^oak-/, "");
const target = targets[triple];
if (!target) {
	throw new Error(
		`Expected the binary inside an extracted \`oak-<target triple>\` directory, got ${binary}`,
	);
}
const manifest = JSON.parse(await fs.readFile("package.json", "utf8"));
const version = execFileSync(binary, ["--version"], {
	encoding: "utf8",
}).trim();
if (version !== `oak ${manifest.version}`) {
	throw new Error(`Unexpected server version: ${version}`);
}
const output = path.resolve(
	`${manifest.name}-${target}-${manifest.version}.vsix`,
);
const stage = await fs.mkdtemp(path.join(os.tmpdir(), "oak-vsix-"));
try {
	delete manifest.scripts;
	delete manifest.devDependencies;
	delete manifest.dependencies;
	await fs.writeFile(
		path.join(stage, "package.json"),
		JSON.stringify(manifest, null, 2),
	);
	for (const file of ["LICENSE", "README.md", "dist/extension.js"]) {
		const dest = path.join(stage, file);
		await fs.mkdir(path.dirname(dest), { recursive: true });
		await fs.copyFile(file, dest);
	}
	await fs.mkdir(path.join(stage, "bin"));
	await fs.copyFile(
		binary,
		path.join(
			stage,
			"bin",
			target.startsWith("win32-") ? "oak.exe" : "oak",
		),
	);
	execFileSync(
		process.execPath,
		[
			require.resolve("@vscode/vsce/vsce"),
			"package",
			"--no-dependencies",
			"--target",
			target,
			"--out",
			output,
		],
		{ cwd: stage, stdio: "inherit" },
	);
} finally {
	await fs.rm(stage, { recursive: true });
}
