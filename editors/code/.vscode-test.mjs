import path from "node:path";

import { defineConfig } from "@vscode/test-cli";

// `npm test` runs `pretest` to build `oak` here. The test host needs this
// directory on its `PATH` because no executable path is configured.
const binDir = path.resolve(import.meta.dirname, "../../target/debug");

export default defineConfig({
	files: "out/test/**/*.test.js",
	// On macOS and Linux, VS Code otherwise replaces `env.PATH` with the
	// login shell's, where an installed `oak` can shadow the one built here.
	launchArgs: ["--disable-extensions", "--force-disable-user-env"],
	env: {
		PATH: `${binDir}${path.delimiter}${process.env.PATH}`,
	},
	mocha: {
		timeout: 30000,
	},
});
