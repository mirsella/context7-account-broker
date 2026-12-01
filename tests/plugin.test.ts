import { describe, expect, test } from "bun:test";
import plugin from "../plugin/context7";

describe("OpenCode V1 plugin", () => {
	test("refuses an existing MCP entry", async () => {
		const hooks = await plugin.server();
		const config = { mcp: { "context7-broker": { type: "local" } } };
		await expect(hooks.config(config)).rejects.toThrow("cannot replace");
		expect(config.mcp["context7-broker"]).toEqual({ type: "local" });
	});

	test("registers the native MCP command without launching a broker during configuration", async () => {
		const hooks = await plugin.server();
		const config: { mcp?: Record<string, unknown> } = {};
		await hooks.config(config);
		expect(config.mcp).toEqual({
			"context7-broker": {
				type: "local",
				command: [expect.stringContaining("vendor/context7-account-broker"), "mcp"],
				enabled: true,
				timeout: 30_000,
			},
		});
	});
});

describe("OpenCode V2 plugin", () => {
	type Context = Parameters<typeof plugin.setup>[0];
	type Editor = Parameters<Parameters<Context["mcp"]["transform"]>[0]>[0];

	function context(servers: Map<string, Parameters<Editor["set"]>[1]>) {
		return {
			mcp: {
				transform: async (edit: (editor: Pick<Editor, "get" | "set">) => void) => {
					edit({ get: (name) => servers.get(name), set: (name, config) => servers.set(name, config) });
				},
			},
		} as Context;
	}

	test("registers the native command with a 30-second execution budget", async () => {
		const servers = new Map();
		await plugin.setup(context(servers));
		expect(servers.get("context7-broker")).toEqual({
			type: "local",
			command: [expect.stringContaining("vendor/context7-account-broker"), "mcp"],
			timeout: { execution: 30_000 },
		});
	});

	test("refuses to overwrite a manually configured server", async () => {
		const existing = { type: "local" as const, command: ["manual"], disabled: true };
		const servers = new Map([["context7-broker", existing]]);
		await expect(plugin.setup(context(servers))).rejects.toThrow("cannot replace");
		expect(servers.get("context7-broker")).toEqual(existing);
	});
});
