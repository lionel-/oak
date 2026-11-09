const esbuild = require("esbuild");

const production = process.argv.includes("--production");
const watch = process.argv.includes("--watch");

async function main() {
	const entryPoints = [{ in: "src/extension.ts", out: "dist/extension" }];
	if (!production) {
		entryPoints.push({
			in: "src/test/extension.test.ts",
			out: "out/test/extension.test",
		});
	}

	const ctx = await esbuild.context({
		entryPoints,
		outdir: ".",
		bundle: true,
		format: "cjs",
		minify: production,
		sourcemap: !production,
		sourcesContent: false,
		platform: "node",
		// Keep `mocha` external so tests use the runner's instance, whose
		// globals and exports are initialized for the test suite.
		external: ["vscode", "mocha"],
		logLevel: "warning",
	});
	if (watch) {
		await ctx.watch();
	} else {
		await ctx.rebuild();
		await ctx.dispose();
	}
}

main().catch((e) => {
	console.error(e);
	process.exit(1);
});
