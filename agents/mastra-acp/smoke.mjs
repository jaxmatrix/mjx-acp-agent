#!/usr/bin/env node
/**
 * Drives the agent the way the relay does — over its stdio, as a real ACP
 * client — and checks what this package promises.
 *
 *   node agents/mastra-acp/smoke.mjs
 *
 * No server, no browser, no port: the relay is already covered by
 * `web/scripts/smoke.mjs`, and what is unproven here is this agent. Being a
 * client also means this script answers `fs/*` and the permission prompt
 * itself, so the tool round-trip is exercised end to end without a workspace
 * jail or a human in the loop.
 *
 * The protocol checks run with no credentials. The turn checks need a model, so
 * they run only when OPENROUTER_API_KEY is set and are reported as skipped
 * otherwise — a pass with no key means "the protocol is sound", not "the agent
 * works".
 *
 * Exits non-zero with a description of what was missing.
 */
import * as acp from "@agentclientprotocol/sdk";
import { spawn } from "node:child_process";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Readable, Writable } from "node:stream";

const entrypoint = fileURLToPath(new URL("./src/main.ts", import.meta.url));
const hasKey = Boolean(process.env.OPENROUTER_API_KEY);

const failures = [];
const skipped = [];
function check(condition, description) {
  if (!condition) failures.push(description);
}

// A scratch workspace, so the agent's file tools have something real to touch
// and nothing of the user's is at risk.
const cwd = mkdtempSync(join(tmpdir(), "mjx-mastra-smoke-"));
writeFileSync(join(cwd, "hello.txt"), "the magic word is xyzzy\n");

const child = spawn(entrypoint, [], { stdio: ["pipe", "pipe", "pipe"] });
const stderr = [];
child.stderr.on("data", (b) => stderr.push(b.toString()));

const stream = acp.ndJsonStream(
  Writable.toWeb(child.stdin),
  Readable.toWeb(child.stdout),
);

/** Everything the agent told us about the conversation. */
const updates = [];
let permissionAsked = 0;

const client = acp
  .client({ name: "mjx-mastra-smoke" })
  .onNotification(acp.methods.client.session.update, (ctx) => {
    updates.push(ctx.params.update);
  })
  // We are the client, so the agent's file tools are answered here.
  .onRequest(acp.methods.client.fs.readTextFile, (ctx) => ({
    content: readFileSync(join(cwd, ctx.params.path.replace(cwd, ".")), "utf8"),
  }))
  .onRequest(acp.methods.client.fs.writeTextFile, (ctx) => {
    writeFileSync(join(cwd, ctx.params.path.replace(cwd, ".")), ctx.params.content);
    return {};
  })
  .onRequest(acp.methods.client.session.requestPermission, (ctx) => {
    permissionAsked += 1;
    const allow = ctx.params.options.find((o) => o.kind === "allow_once");
    return { outcome: { outcome: "selected", optionId: allow.optionId } };
  });

const kinds = () => updates.map((u) => u.sessionUpdate);

/**
 * All the streamed text in a slice of updates, joined.
 *
 * Chunk boundaries are arbitrary — the model that says "the magic word is
 * xyzzy" may send it as "...xy" + "zzy" — so asserting a substring against any
 * single chunk fails at random. Join first, then assert.
 */
const textOf = (slice) =>
  slice
    .filter((u) => u.sessionUpdate === "agent_message_chunk")
    .map((u) => u.content?.text ?? "")
    .join("");

await client.connectWith(stream, async (agent) => {
  // ---- handshake ---------------------------------------------------------
  const init = await agent.request(acp.methods.agent.initialize, {
    protocolVersion: acp.PROTOCOL_VERSION,
    clientCapabilities: {
      fs: { readTextFile: true, writeTextFile: true },
      terminal: false,
    },
  });
  check(init.protocolVersion === acp.PROTOCOL_VERSION, "protocol version was not negotiated to 1");
  check(init.agentCapabilities?.loadSession === true, "loadSession was not advertised");
  // Objects, not booleans — the difference is silent, so pin it.
  check(
    typeof init.agentCapabilities?.sessionCapabilities?.list === "object",
    "sessionCapabilities.list was not an object, so History gets no list button",
  );

  // ---- a session, and finding it again ------------------------------------
  const { sessionId } = await agent.request(acp.methods.agent.session.new, {
    cwd,
    mcpServers: [],
  });
  check(Boolean(sessionId), "session/new returned no sessionId");

  const listed = await agent.request(acp.methods.agent.session.list, { cwd });
  check(
    listed.sessions.some((s) => s.sessionId === sessionId),
    "session/list did not include the session just created",
  );
  check(
    listed.sessions.every((s) => s.cwd === cwd),
    "session/list returned sessions from another directory",
  );

  // A conversation started elsewhere must not be loadable here, or the agent
  // would answer against the wrong workspace.
  const elsewhere = mkdtempSync(join(tmpdir(), "mjx-mastra-other-"));
  const other = await agent.request(acp.methods.agent.session.new, {
    cwd: elsewhere,
    mcpServers: [],
  });
  const scoped = await agent.request(acp.methods.agent.session.list, { cwd });
  check(
    !scoped.sessions.some((s) => s.sessionId === other.sessionId),
    "session/list leaked a session belonging to another directory",
  );
  await agent
    .request(acp.methods.agent.session.load, {
      sessionId: other.sessionId,
      cwd,
      mcpServers: [],
    })
    .then(
      () => check(false, "session/load accepted a session from another directory"),
      () => {},
    );

  // ---- a real turn --------------------------------------------------------
  if (hasKey) {
    const res = await agent.request(acp.methods.agent.session.prompt, {
      sessionId,
      prompt: [{ type: "text", text: "Reply with exactly the word: pong" }],
    });
    check(res.stopReason === "end_turn", `stopReason was ${res.stopReason}, wanted end_turn`);
    check(kinds().includes("agent_message_chunk"), "no agent_message_chunk was streamed");

    const before = updates.length;
    await agent.request(acp.methods.agent.session.prompt, {
      sessionId,
      prompt: [
        {
          type: "text",
          text: `Read the file ${join(cwd, "hello.txt")} and tell me the magic word.`,
        },
      ],
    });
    const turn = updates.slice(before);
    const calls = turn.filter((u) => u.sessionUpdate === "tool_call");
    const done = turn.filter(
      (u) => u.sessionUpdate === "tool_call_update" && u.status === "completed",
    );
    check(calls.length > 0, "the agent never called a tool to read the file");
    check(done.length > 0, "no tool call reached completed");
    check(
      textOf(turn).includes("xyzzy"),
      "the agent never reported the file's contents, so the tool result did not reach the model",
    );

    // The approval round-trip. This is the intricate path — an approval-gated
    // tool suspends the run and the answer resumes it into a *new* stream — so
    // it is the one most worth proving rather than assuming.
    const beforeWrite = updates.length;
    const target = join(cwd, "note.txt");
    await agent.request(acp.methods.agent.session.prompt, {
      sessionId,
      prompt: [
        {
          type: "text",
          text: `Write the single line "approved" to the file ${target}.`,
        },
      ],
    });
    check(permissionAsked > 0, "write_file ran without asking permission");
    check(
      readFileSync(target, "utf8").includes("approved"),
      "the file was never written, so the resumed stream did not run the tool",
    );
    check(
      updates
        .slice(beforeWrite)
        .some((u) => u.sessionUpdate === "tool_call_update" && u.status === "completed"),
      "the write tool call never reported completed after approval",
    );

    // Replaying a conversation must reproduce it.
    updates.length = 0;
    await agent.request(acp.methods.agent.session.load, {
      sessionId,
      cwd,
      mcpServers: [],
    });
    check(updates.length > 0, "session/load replayed nothing");
    check(
      kinds().includes("user_message_chunk"),
      "session/load replayed no user messages",
    );
    check(
      textOf(updates).includes("pong"),
      "session/load did not replay the first turn",
    );
  } else {
    skipped.push("the prompt turn, tool round-trip and replay (no OPENROUTER_API_KEY)");
    // The handler still has to work on an empty thread.
    await agent.request(acp.methods.agent.session.load, {
      sessionId,
      cwd,
      mcpServers: [],
    });
  }

  // ---- deleting ----------------------------------------------------------
  await agent.request(acp.methods.agent.session.delete, { sessionId });
  const after = await agent.request(acp.methods.agent.session.list, { cwd });
  check(
    !after.sessions.some((s) => s.sessionId === sessionId),
    "session/delete left the session listed",
  );
});

child.kill();

console.log(`workspace  ${cwd}`);
console.log(`updates    ${updates.length} (${new Set(kinds()).size} kinds)`);
console.log(`permission ${permissionAsked} prompt(s)`);
for (const s of skipped) console.log(`skipped    ${s}`);

if (failures.length > 0) {
  console.error(`\n${failures.length} check(s) failed:`);
  for (const failure of failures) console.error(`  ✗ ${failure}`);
  console.error(`\nagent stderr:\n${stderr.join("").slice(-2000)}`);
  process.exit(1);
}
console.log("\nall checks passed");
