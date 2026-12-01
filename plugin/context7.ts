import type { Plugin } from "@opencode/plugin";
import { fileURLToPath } from "node:url";

const BINARY = fileURLToPath(new URL("../vendor/context7-account-broker", import.meta.url));
const MCP_NAME = "context7-broker";
const PLUGIN_ID = "@mirsella/context7-account-broker";
const TIMEOUT_MS = 30_000;

const legacyServer = async () => ({
	config: async (config: { mcp?: Record<string, unknown> }) => {
		if (config.mcp?.[MCP_NAME] !== undefined) {
			throw new Error(`${PLUGIN_ID} cannot replace the existing mcp.${MCP_NAME} configuration`);
		}
		config.mcp ??= {};
		config.mcp[MCP_NAME] = {
			type: "local",
			command: [BINARY, "mcp"],
			enabled: true,
			timeout: TIMEOUT_MS,
		};
	},
});

// Plugin.define returns this shape unchanged; keep the SDK out of the shipped runtime.
export default {
	id: PLUGIN_ID,
	async setup(ctx) {
		await ctx.mcp.transform((editor) => {
			if (editor.get(MCP_NAME) !== undefined) {
				throw new Error(`${PLUGIN_ID} cannot replace the existing mcp.servers.${MCP_NAME} configuration`);
			}
			editor.set(MCP_NAME, {
				type: "local",
				command: [BINARY, "mcp"],
				timeout: { execution: TIMEOUT_MS },
			});
		});
	},
	server: legacyServer,
} satisfies ReturnType<typeof Plugin.define> & { server: typeof legacyServer };
