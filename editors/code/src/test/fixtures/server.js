// A minimal LSP server over stdio for the extension tests, so they can check
// which executable the extension launched (through `serverInfo.name`) and how
// it copes with a server that misbehaves. The executables next to this file
// run it with `#!/usr/bin/env node`, so these tests need a Unix-like system.

module.exports = function serve({ name, answerShutdown = true }) {
	let configurationId;
	let buffer = Buffer.alloc(0);

	process.stdin.on("data", (chunk) => {
		buffer = Buffer.concat([buffer, chunk]);
		for (;;) {
			const headerEnd = buffer.indexOf("\r\n\r\n");
			if (headerEnd < 0) {
				return;
			}
			const header = buffer.subarray(0, headerEnd).toString();
			const length = Number(/Content-Length: (\d+)/i.exec(header)[1]);
			const bodyStart = headerEnd + 4;
			if (buffer.length < bodyStart + length) {
				return;
			}
			const body = buffer.subarray(bodyStart, bodyStart + length);
			buffer = buffer.subarray(bodyStart + length);
			handle(JSON.parse(body.toString()));
		}
	});

	function handle(message) {
		if (message.id === "configuration" && !message.method) {
			respond(configurationId, message.result);
			return;
		}
		switch (message.method) {
			case "initialize":
				respond(message.id, { capabilities: {}, serverInfo: { name } });
				break;
			case "test/configuration":
				configurationId = message.id;
				send({
					id: "configuration",
					method: "workspace/configuration",
					params: message.params,
				});
				break;
			case "shutdown":
				if (answerShutdown) {
					respond(message.id, null);
				}
				break;
			case "exit":
				process.exit(0);
		}
	}

	function respond(id, result) {
		send({ id, result });
	}

	function send(message) {
		const body = JSON.stringify({ jsonrpc: "2.0", ...message });
		process.stdout.write(
			`Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`,
		);
	}
};
