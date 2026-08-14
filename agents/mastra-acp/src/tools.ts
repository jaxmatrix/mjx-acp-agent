/**
 * Tools that reach the workspace through the client, not through `node:fs`.
 *
 * The obvious implementation of a file tool is `readFile`/`writeFile`. It works,
 * and it is wrong here for two reasons: the relay jails every path to the
 * configured workspace roots (canonicalising first, so `..` and symlinks are
 * resolved before the containment check), and it mirrors every write back to the
 * browser as `_mjx/fs/wrote`, which is what draws the diff. Going direct to the
 * filesystem escapes the jail and renders nothing.
 *
 * So each tool below is a thin shim over an ACP client request. The connection
 * it needs is per-turn, not per-process, so it arrives through Mastra's
 * `requestContext` under `ACP_CONTEXT_KEY`.
 */
import * as acp from "@agentclientprotocol/sdk";
import { methods } from "@agentclientprotocol/sdk";
import { createTool } from "@mastra/core/tools";
import { z } from "zod";

export const ACP_CONTEXT_KEY = "acp";

/** What a tool needs to talk back to the client that started this turn. */
export interface AcpHandle {
  sessionId: string;
  client: acp.AgentContext;
  /** What the client said it could do in `initialize`. */
  can: { readFile: boolean; writeFile: boolean; terminal: boolean };
}

function handleFrom(context: { requestContext?: { get(k: string): unknown } }): AcpHandle {
  const handle = context.requestContext?.get(ACP_CONTEXT_KEY) as AcpHandle | undefined;
  if (!handle) {
    // A programming error, not a model error: the turn forgot to pass the
    // connection through. Say so plainly rather than failing as "undefined".
    throw new Error("no ACP context on this run — tools cannot reach the client");
  }
  return handle;
}

export const readFile = createTool({
  id: "read_file",
  description:
    "Read a UTF-8 text file from the user's workspace. Paths must be absolute. " +
    "Prefer this over guessing at a file's contents.",
  inputSchema: z.object({
    path: z.string().describe("Absolute path to the file."),
    line: z.number().int().optional().describe("1-based line to start from."),
    limit: z.number().int().optional().describe("Maximum number of lines to return."),
  }),
  execute: async ({ path, line, limit }, context) => {
    const acpHandle = handleFrom(context);
    if (!acpHandle.can.readFile) {
      return { error: "This client cannot read files." };
    }
    const res = await acpHandle.client.request(methods.client.fs.readTextFile, {
      sessionId: acpHandle.sessionId,
      path,
      line: line ?? null,
      limit: limit ?? null,
    });
    return { content: res.content };
  },
});

export const writeFile = createTool({
  id: "write_file",
  description:
    "Write a UTF-8 text file in the user's workspace, creating or replacing it. " +
    "Paths must be absolute. Pass the file's full intended contents, not a patch.",
  // The user approves this before it runs. Mastra suspends the turn and emits a
  // `tool-call-approval` chunk; the bridge turns that into the viewer's
  // permission prompt and resumes with the answer. Doing it here rather than
  // inside `execute` means the model never sees a half-applied write, and every
  // approval-gated tool gets the same treatment for free.
  requireApproval: true,
  inputSchema: z.object({
    path: z.string().describe("Absolute path to the file."),
    content: z.string().describe("The complete new contents of the file."),
  }),
  execute: async ({ path, content }, context) => {
    const acpHandle = handleFrom(context);
    if (!acpHandle.can.writeFile) {
      return { error: "This client cannot write files." };
    }
    await acpHandle.client.request(methods.client.fs.writeTextFile, {
      sessionId: acpHandle.sessionId,
      path,
      content,
    });
    return { written: path, bytes: Buffer.byteLength(content, "utf8") };
  },
});

export const runCommand = createTool({
  id: "run_command",
  description:
    "Run a command in the user's workspace and return its output and exit code. " +
    "Use this for builds, tests and any other shell work.",
  // Running a command can do anything writing a file can, so it asks too.
  requireApproval: true,
  inputSchema: z.object({
    command: z.string().describe("The program to run, e.g. 'node' or 'git'."),
    args: z.array(z.string()).optional().describe("Arguments to the program."),
    cwd: z.string().optional().describe("Absolute working directory. Defaults to the session's."),
  }),
  execute: async ({ command, args, cwd }, context) => {
    const acpHandle = handleFrom(context);
    if (!acpHandle.can.terminal) {
      return { error: "This client cannot run commands." };
    }
    const { sessionId, client } = acpHandle;

    const { terminalId } = await client.request(methods.client.terminal.create, {
      sessionId,
      command,
      args: args ?? [],
      cwd: cwd ?? null,
    });

    try {
      // The client streams the PTY to the browser as it runs — this only waits
      // for the end and then collects what was produced.
      const exit = await client.request(methods.client.terminal.waitForExit, {
        sessionId,
        terminalId,
      });
      const out = await client.request(methods.client.terminal.output, {
        sessionId,
        terminalId,
      });
      return {
        output: out.output,
        truncated: out.truncated,
        exitCode: exit.exitCode ?? null,
        signal: exit.signal ?? null,
      };
    } finally {
      // A terminal outlives the request that made it, so leaving it unreleased
      // leaks a PTY per command for the life of the connection.
      await client.request(methods.client.terminal.release, { sessionId, terminalId });
    }
  },
});

export const tools = {
  read_file: readFile,
  write_file: writeFile,
  run_command: runCommand,
};
