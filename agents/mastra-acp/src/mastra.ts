/**
 * The agent itself. This is the part you edit.
 *
 * Everything else in this package is protocol plumbing that does not care what
 * the agent does; this file is where the model, the instructions and the tools
 * live.
 */
import { Agent } from "@mastra/core/agent";
import { Mastra } from "@mastra/core/mastra";
import { LangfuseExporter } from "@mastra/langfuse";
import { LibSQLStore } from "@mastra/libsql";
import { Observability } from "@mastra/observability";
import { Memory } from "@mastra/memory";
import { mkdirSync } from "node:fs";
import { dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { tools } from "./tools.ts";

/**
 * Sessions are persisted here, keyed by the directory they were started in — so
 * the viewer's History drawer shows this project's conversations and not every
 * conversation ever had. Relative to this file, not to the agent's cwd, which is
 * the workspace root and would scatter a database into each project.
 */
const dbPath = fileURLToPath(new URL("../.data/sessions.db", import.meta.url));
mkdirSync(dirname(dbPath), { recursive: true });

export const memory = new Memory({
  storage: new LibSQLStore({ id: "mjx-sessions", url: `file:${dbPath}` }),
});

export const agent = new Agent({
  id: "mjx",
  name: "mjx",
  instructions: [
    "You are a coding agent working inside a user's project.",
    "Read a file before you change it, and pass write_file the file's complete",
    "new contents rather than a fragment — it replaces the file.",
    "Be concise: say what you found or changed, not what you are about to do.",
  ].join("\n"),
  // Routed through OpenRouter: Mastra's model router already knows the provider
  // and reads OPENROUTER_API_KEY itself, so this needs no provider package of
  // its own. The trailing two segments are OpenRouter's own model id.
  //
  // Thinking is adaptive by default on this model and temperature/top_p are
  // rejected, so there is deliberately nothing else to configure.
  model: "openrouter/anthropic/claude-opus-5",
  memory,
  tools,
});

/**
 * Tracing, when there are keys for it.
 *
 * Built conditionally rather than relying on the exporter to no-op: an agent
 * that will not start without Langfuse credentials is a worse agent, and "runs
 * with nothing configured" is the property that makes this thing easy to try.
 *
 * A `SensitiveDataFilter` is applied to every configured instance by default,
 * so prompts carrying an API key do not walk out to the exporter.
 */
const tracing =
  process.env.LANGFUSE_PUBLIC_KEY && process.env.LANGFUSE_SECRET_KEY
    ? new Observability({
        configs: {
          langfuse: {
            serviceName: "mjx-mastra-acp",
            // Keys and base URL are read from the environment by the exporter.
            exporters: [new LangfuseExporter()],
          },
        },
      })
    : undefined;

/**
 * Registering the agent on a Mastra instance is what wires tracing into it —
 * the agent alone has nowhere to send spans.
 */
export const mastra = new Mastra({
  agents: { mjx: agent },
  observability: tracing,
  // The default logger writes to stdout, which belongs to the protocol.
  logger: false,
});

/**
 * Ships whatever tracing has buffered.
 *
 * This process is short-lived — one per connection — and dies when the socket
 * closes, which is early enough to lose the turn that just finished. So the
 * caller flushes at the end of each turn and again on the way out, rather than
 * trusting the exporter's own interval to win the race against exit.
 */
export async function flushTracing(): Promise<void> {
  await tracing?.flush();
}
