/**
 * The agent itself. This is the part you edit.
 *
 * Everything else in this package is protocol plumbing that does not care what
 * the agent does; this file is where the model, the instructions and the tools
 * live.
 */
import { anthropic } from "@ai-sdk/anthropic";
import { Agent } from "@mastra/core/agent";
import { LibSQLStore } from "@mastra/libsql";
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
  // Thinking is adaptive by default on this model, and temperature/top_p are
  // rejected — there is deliberately nothing to configure here.
  model: anthropic("claude-opus-5"),
  memory,
  tools,
});
