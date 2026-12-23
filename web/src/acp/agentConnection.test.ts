/**
 * Drives {@link AgentConnection} against a real ACP agent, in process.
 *
 * The agent here is the SDK's own agent app rather than a hand-written double,
 * so every frame is parsed by the generated schemas on the way past — a request
 * this client builds wrongly fails here rather than against a real agent. What
 * it stands in for is the *server*, which for everything in this file is a wire
 * that forwards: the session lifecycle is not intercepted.
 */

import * as acp from "@agentclientprotocol/sdk";
import { describe, expect, test, vi } from "vitest";

import { AgentConnection, type ConnectionEvents, type OpenSessions } from "./agentConnection";
import { runtimeForViewer } from "./turnRuntime";
import type { Terminals } from "./terminals";
import { emptyThread, type Thread } from "./types";

/** A conversation the fake agent remembers, as the updates that built it. */
const YESTERDAY = [
  { sessionUpdate: "user_message_chunk", content: { type: "text", text: "rename avg" } },
  { sessionUpdate: "agent_message_chunk", content: { type: "text", text: "renamed it" } },
] as const;

/** What the test agent was asked to do, so a test can assert on it. */
interface AgentLog {
  clientCapabilities?: unknown;
  methods: string[];
  loaded: string[];
  replayed: string[];
  setup: unknown[];
  /** Every `session/prompt` the agent received, blocks and all. */
  prompts: acp.ContentBlock[][];
}

/**
 * An ACP agent that lists, loads and forks, wired straight to `AgentConnection`.
 *
 * A pair of object streams rather than a socket: the SDK reads and writes
 * messages, not bytes, so this is the same code path with the transport taken
 * out.
 */
function connectedAgent(
  capabilities: unknown,
  resumed = false,
  threads: Set<string> = new Set(["yesterday", "fresh"]),
  /** Sessions whose turn parks on an unanswered question instead of ending. */
  parks: Set<string> = new Set(),
): { stream: acp.Stream; log: AgentLog; push: Push } {
  const log: AgentLog = { methods: [], loaded: [], replayed: [], setup: [], prompts: [] };
  let minted = 0;
  /** The agent's handle on the client, for anything it starts itself. */
  let client: acp.AgentContext | undefined;
  /** Where each session lives, as an agent's history really does span projects. */
  const homes: Record<string, string> = {
    yesterday: "/w",
    fresh: "/w",
    forked: "/w",
    elsewhere: "/other",
  };
  const mustMatchCwd = (sessionId: string, cwd: string | undefined) => {
    const home = homes[sessionId];
    if (home && cwd !== home) {
      // -32002, the way a real agent refuses it: the session exists, but not
      // in the directory that was asked for.
      throw new acp.RequestError(-32002, `${sessionId} belongs to ${home}, not ${cwd}`);
    }
  };
  const toAgent = new TransformStream<acp.AnyMessage, acp.AnyMessage>();
  const toClient = new TransformStream<acp.AnyMessage, acp.AnyMessage>();

  const app = acp
    .agent({ name: "fake-agent" })
    .onRequest(acp.methods.agent.initialize, async (ctx) => {
      log.methods.push("initialize");
      log.clientCapabilities = ctx.params.clientCapabilities;
      client = ctx.client;
      // The server's announcement, which is what tells the browser it rejoined
      // an agent that was already running. Sent before the response, the way
      // the relay sends it.
      await ctx.client.notify("_mjx/agent/info" as never, {
        agentId: "fake",
        name: "Fake",
        command: [],
        cwd: "/w",
        connectionId: "c1",
        resumed,
      } as never);
      return { protocolVersion: acp.PROTOCOL_VERSION, agentCapabilities: capabilities } as never;
    })
    .onRequest(acp.methods.agent.session.prompt, async (ctx) => {
      log.methods.push("session/prompt");
      log.prompts.push(ctx.params.prompt);
      // A turn that stops on a question nobody has answered yet. The request
      // is awaited, so this handler never returns and the turn stays open —
      // which is what parking really is.
      if (parks.has(ctx.params.sessionId)) {
        await ctx.client.request(acp.methods.client.elicitation.create, {
          sessionId: ctx.params.sessionId,
          message: "which branch?",
          mode: "form",
          requestedSchema: {
            type: "object",
            properties: { branch: { type: "string" } },
          },
        } as never);
      }
      // The server's announcement, not the agent's: a terminal the relay
      // started on the agent's behalf. Sent during the turn, where one is.
      await ctx.client.notify("_mjx/terminal/created" as never, {
        terminalId: `term-${log.prompts.length}`,
        command: "cargo",
        args: ["test"],
        cwd: "/w",
      } as never);
      return { stopReason: "end_turn" as const };
    })
    .onRequest(acp.methods.agent.session.new, (ctx) => {
      log.setup.push(ctx.params);
      log.methods.push("session/new");
      // The first is the conversation this connection is anchored to, and the
      // one a reload is answered with from the relay's recording. Later ones
      // really are new, so they need ids of their own.
      minted += 1;
      return { sessionId: minted === 1 ? "fresh" : `fresh-${minted}` };
    })
    .onRequest(acp.methods.agent.session.list, () => {
      log.methods.push("session/list");
      return {
        sessions: [
          { sessionId: "yesterday", cwd: "/w", title: "Rename the helper" },
          { sessionId: "elsewhere", cwd: "/other", title: "Another project" },
          { sessionId: "fresh", cwd: "/w" },
        ],
      };
    })
    .onRequest(acp.methods.agent.session.resume, (ctx) => {
      log.setup.push(ctx.params);
      log.methods.push("session/resume");
      return {};
    })
    .onRequest(acp.methods.agent.session.load, async (ctx) => {
      log.setup.push(ctx.params);
      log.methods.push("session/load");
      log.loaded.push(`${ctx.params.sessionId}@${ctx.params.cwd}`);
      // ACP's rule, and the one a client gets wrong: a session belongs to the
      // directory it was started in, and a load naming any other is refused.
      mustMatchCwd(ctx.params.sessionId, ctx.params.cwd);
      // Streamed *before* the response, which is the ordering the client has to
      // survive: the response is the end of the replay, not the start.
      for (const update of YESTERDAY) {
        await ctx.client.notify(acp.methods.client.session.update, {
          sessionId: ctx.params.sessionId,
          update,
        } as never);
      }
      return { configOptions: [] };
    })
    .onRequest(acp.methods.agent.session.fork, (ctx) => {
      log.methods.push("session/fork");
      mustMatchCwd(ctx.params.sessionId, ctx.params.cwd);
      return { sessionId: "forked" };
    })
    .onRequest(acp.methods.agent.session.delete, () => {
      log.methods.push("session/delete");
      return {};
    });

  // The one thing here that is the *server* rather than the agent: the thread
  // it folded, which is how a reload gets its conversation back without asking
  // the agent to replay anything.
  const asIs = (params: unknown) => params as { sessionId: string };
  app.onRequest("_mjx/session/replay" as never, asIs as never, ((ctx: {
    params: { sessionId: string };
  }) => {
    log.replayed.push(ctx.params.sessionId);
    if (!threads.has(ctx.params.sessionId)) return null;
    return {
      entries: [{ type: "user", content: [{ type: "text", text: "rename avg" }] }],
      status: "idle",
    };
  }) as never);

  app.connect({ readable: toAgent.readable, writable: toClient.writable });
  const push: Push = {
    permission: (sessionId) => client!.request(acp.methods.client.session.requestPermission, {
      sessionId, toolCall: { toolCallId: "shared", title: "Approve?" },
      options: [{ optionId: "allow", name: "Allow", kind: "allow_once" }],
    }),
    update: (sessionId, update) =>
      client!.notify(acp.methods.client.session.update, { sessionId, update } as never),
    turnEnded: (sessionId, stopReason) =>
      client!.notify("_mjx/session/turn_ended" as never, { sessionId, stopReason } as never),
  };
  return { stream: { readable: toClient.readable, writable: toAgent.writable }, log, push };
}

/** What a test can make the agent — or the server — say, after connecting. */
interface Push {
  permission(sessionId: string): Promise<acp.RequestPermissionResponse>;
  update(sessionId: string, update: unknown): Promise<void>;
  turnEnded(sessionId: string, stopReason: string): Promise<void>;
}

/** Everything `AgentConnection` reports, collected. */
function watcher(): {
  events: ConnectionEvents;
  /** One conversation's thread, or the last one opened if none is named. */
  thread: (sessionId?: string) => Thread;
  terminals: () => Terminals;
  replaying: () => string[];
  /** Every conversation opened, in order, and every one dropped. */
  opened: () => string[];
  closed: () => string[];
} {
  const threads = new Map<string, Thread>();
  let terminals: Terminals = {};
  const replaying: string[] = [];
  const opened: string[] = [];
  const closed: string[] = [];
  return {
    thread: (sessionId) =>
      threads.get(sessionId ?? opened[opened.length - 1] ?? "") ?? emptyThread(),
    terminals: () => terminals,
    replaying: () => replaying,
    opened: () => opened,
    closed: () => closed,
    events: {
      thread: (sessionId, next) => threads.set(sessionId, next),
      terminals: (next) => (terminals = next),
      agentInfo: () => {},
      capabilities: () => {},
      auth: () => {},
      replaying: (sessionId) => replaying.push(sessionId ?? "—"),
      sessionOpened: (sessionId) => opened.push(sessionId),
      sessionClosed: (sessionId) => closed.push(sessionId),
      frame: () => {},
      status: () => {},
    },
  };
}

/** A memory that starts holding `sessionIds`, as a reloaded tab's would. */
function memory(sessionIds: string[] = []): OpenSessions & { value: () => string[] } {
  let held = [...sessionIds];
  return {
    get: () => held,
    add: (id) => {
      if (!held.includes(id)) held = [...held, id];
    },
    remove: (id) => (held = held.filter((one) => one !== id)),
    value: () => held,
  };
}

const LIFECYCLE = {
  loadSession: true,
  sessionCapabilities: { list: {}, delete: {}, fork: {}, resume: {}, close: {} },
};

async function connected(
  capabilities: unknown = LIFECYCLE,
  held?: string[],
  threads?: Set<string>,
  parks?: Set<string>,
) {
  const seen = watcher();
  const held_ = memory(held);
  // A tab that remembers a session is a tab that reloaded, so the connection it
  // gets back is a resumed one.
  const agent = connectedAgent(capabilities, held !== undefined, threads, parks);
  const session = new AgentConnection(seen.events, held_);
  await session.connect({ agentId: "fake", cwd: "/w" }, () => agent.stream);
  /**
   * The conversation a single-pane view would be showing: the last one opened
   * that is still open. A view that has one dropped under it moves to another,
   * which is why the closed ones come out.
   */
  const on = () => {
    const live = seen.opened().filter((id) => !seen.closed().includes(id));
    return live[live.length - 1] ?? "";
  };
  return {
    session,
    seen,
    on,
    memory: held_,
    log: agent.log,
    push: agent.push,
    prompt: (blocks: acp.ContentBlock[]) => session.prompt(on(), blocks),
  };
}

test("identical tool call IDs cannot cross session or permission boundaries", async () => {
  const { session, seen, push, on } = await connected();
  const first = on();
  const second = (await session.newSession())!;
  const pending = (id: string) => {
    const entry = seen.thread(id).entries.find(e => e.type === "toolCall");
    return entry?.toolCall.awaitingPermission?.requestId;
  };
  const a = push.permission(first);
  const b = push.permission(second);
  await vi.waitFor(() => expect(pending(second)).toBeDefined());
  const firstId = pending(first)!;
  const secondId = pending(second)!;
  expect(firstId).not.toBe(secondId);
  session.answerPermission(first, secondId, "allow");
  expect(pending(second)).toBe(secondId);
  await session.cancel(first);
  expect((await a).outcome).toEqual({ outcome: "cancelled" });
  expect(pending(first)).toBeUndefined();
  expect(pending(second)).toBe(secondId);
  session.answerPermission(second, secondId, "allow");
  expect((await b).outcome).toEqual({ outcome: "selected", optionId: "allow" });
  const next = push.permission(second);
  await vi.waitFor(() => expect(pending(second)).toBeDefined());
  session.answerPermission(second, secondId, "allow");
  expect(pending(second)).toBeDefined();
  session.dropSession(second);
  expect((await next).outcome).toEqual({ outcome: "cancelled" });
  session.close();
});

describe("bot revision recovery", () => {
  test.each(["malformed", "offline", "binding", "id", "revision", "archived", "unsupported"])(
    "%s pin blocks only the affected session", async (failure) => {
      const binding = crypto.randomUUID();
      const ref = { binding, id: "audit", revision: 3 };
      const raw = failure === "malformed" ? "not JSON" : JSON.stringify(ref);
      const storage = { getItem: (key: string) => key.endsWith('"yesterday"]') ? raw : null };
      const fetchRevision = vi.fn(async () => Response.json({
        binding: failure === "binding" ? crypto.randomUUID() : binding,
        bot: {
          id: failure === "id" ? "other" : "audit",
          revision: failure === "revision" ? 4 : 3,
          archived: failure === "archived",
          definition: { name: "Audit", mode: failure === "unsupported" ? "override" : "default",
            instructions: failure === "unsupported" ? "Verify" : "" },
        },
      }, { status: failure === "offline" ? 503 : 200 }));
      vi.stubGlobal("sessionStorage", storage);
      vi.stubGlobal("fetch", fetchRevision);
      try {
        const agent = connectedAgent(LIFECYCLE, true);
        const session = new AgentConnection(watcher().events, memory(["fresh", "yesterday"]), runtimeForViewer("?mjxRuntime=1"));
        await session.connect({ agentId: "fake", cwd: "/w", resume: "c1" }, () => agent.stream);
        expect(fetchRevision).toHaveBeenCalledTimes(failure === "malformed" ? 0 : 1);
        await expect(session.prompt("yesterday", [])).rejects.toThrow(/revision unavailable/);
        expect(session.botRun("yesterday")).toBeUndefined();
        await session.prompt("fresh", [{ type: "text", text: "independent" }]);
        expect(agent.log.prompts).toHaveLength(1);
        session.close();
      } finally {
        vi.unstubAllGlobals();
      }
    },
  );
});

describe("system prompt negotiation", () => {
  test.each(["loadSession", "resumeSession"] as const)("%s keeps pinned lesson after rollback but blocks new launches", async method => {
    const { session, log } = await connected({ loadSession: true, sessionCapabilities: { resume: {}, systemPrompt: {} } });
    const binding = crypto.randomUUID();
    const lesson = { skill: "review", version: 1, digest: "b".repeat(64) };
    const pins = ["base", "review"].map(name => ({ name, version: null, required_by: name === "base" ? "review" : null, digest: "a".repeat(64) }));
    const run = { binding, lesson, id: "audit", revision: 1, definition: { name: "Audit", mode: "append" as const,
      instructions: "Start", skills: { requested: ["review"], pins } } };
    let active = true;
    let drift = false;
    vi.stubGlobal("fetch", async (url: string, init: RequestInit) => {
      if (url === "/api/task/skills") return Response.json({ binding, instructions: ["Dependency", "Base only"] });
      expect(JSON.parse(String(init.body))).toEqual({ binding, skill: "review", pin: { version: 1, digest: lesson.digest } });
      return Response.json({ binding, active, skill: "review", pin: { version: 1, digest: lesson.digest },
        pins: [{ ...pins[0], digest: (drift ? "d" : "a").repeat(64) }, { ...pins[1], digest: lesson.digest }], instructions: "Base only\nLesson" });
    });
    try {
      const id = await session.startBot(run);
      expect(JSON.stringify(log.setup.at(-1))).toMatch(/Dependency.*Base only.*Lesson/);
      active = false;
      session.dropSession(id);
      await session[method](id);
      expect(JSON.stringify(log.setup.at(-1))).toContain("Lesson");
      const count = log.setup.length;
      await expect(session.startBot(run)).rejects.toThrow(/lesson/i);
      active = true;
      drift = true;
      await expect(session.startBot(run)).rejects.toThrow(/lesson/i);
      expect(log.setup).toHaveLength(count);
    } finally { vi.unstubAllGlobals(); }
  });

  test("bot launch checks skill bodies, preserves dependency order and refuses drift", async () => {
    const { session, log } = await connected({ sessionCapabilities: { systemPrompt: {} } });
    const binding = crypto.randomUUID();
    const skills = { requested: ["review"], pins: ["verify", "review"].map(name => ({
      name, version: "1.0", required_by: name === "verify" ? "review" : null, digest: "a".repeat(64),
    })) };
    const run = { binding, id: "audit", revision: 1, definition: {
      name: "Audit", mode: "append" as const, instructions: "Start here", skills,
    } };
    const fetchSkills = vi.fn().mockResolvedValueOnce(Response.json({ binding, instructions: ["Inspect evidence", "Write report"] }))
      .mockResolvedValueOnce(new Response(null, { status: 409 }));
    vi.stubGlobal("fetch", fetchSkills);
    try {
      await session.startBot(run);
      const setup = JSON.stringify(log.setup.at(-1));
      expect(setup).toMatch(/Start here.*Inspect evidence.*Write report/);
      expect(run.definition.instructions).toBe("Start here");
      await expect(session.startBot(run)).rejects.toThrow(/skill/i);
      await expect(session.startBot({ ...run, definition: { ...run.definition, mode: "default", instructions: "" } })).rejects.toThrow(/skill/i);
      expect(log.setup).toHaveLength(2);
      expect(fetchSkills).toHaveBeenCalledTimes(2);
    } finally { vi.unstubAllGlobals(); }
  });
  test.each(["loadSession", "resumeSession"] as const)("%s preserves only the original scoped bot prompt", async (method) => {
    const { session, log } = await connected({
      loadSession: true,
      sessionCapabilities: { resume: {}, systemPrompt: { mode: { override: {} } } },
    });
    const definition = { name: "Audit", mode: "override" as const, instructions: "Original" };
    const id = await session.startBot({ id: "audit", revision: 3, definition });
    definition.instructions = "Updated";
    session.dropSession(id);
    await session[method](id);
    expect(log.setup.at(-1)).toMatchObject({
      sessionId: id, systemPrompt: { mode: "override", content: [{ type: "text", text: "Original" }] },
    });
    expect(session.botRun(id)?.revision).toBe(3);
    const before = log.setup.length;
    await expect(session[method]({ sessionId: id, cwd: "/other" })).rejects.toThrow(/workspace/);
    expect(log.setup).toHaveLength(before);
    await session[method]("yesterday");
    expect(log.setup.at(-1)).not.toHaveProperty("systemPrompt");
    await session.deleteSession(id);
    expect(session.botRun(id)).toBeUndefined();
  });
  test.each([null, true, [], {}, { mode: { override: true } }])(
    "blocks strict override before session setup for %j", async (systemPrompt) => {
      const { session, log } = await connected({ sessionCapabilities: { systemPrompt } });
      await expect(session.newSession({ mode: "override", instructions: "Review" })).rejects.toThrow(/override/);
      expect(log.methods.filter((m) => m === "session/new")).toHaveLength(1);
    },
  );

  test.each(["append", "override"] as const)("sends advertised %s on a fresh session only", async (mode) => {
    const systemPrompt = mode === "append" ? {} : { mode: { override: {} } };
    const { session, log } = await connected({ sessionCapabilities: { systemPrompt } });
    await session.newSession({ mode, instructions: "Verify totals" });
    await session.newSession();
    expect(log.setup).toEqual([
      { cwd: "/w", mcpServers: [] },
      { cwd: "/w", mcpServers: [], systemPrompt: { mode, content: [{ type: "text", text: "Verify totals" }] } },
      { cwd: "/w", mcpServers: [] },
    ]);
  });
});

describe("opt-in turn runtime", () => {
  test.each(["", "?mjxRuntime=0", "?mjxRuntime=false"])('direct chat by default: %s', (query) => {
    expect(runtimeForViewer(query)).toBeUndefined();
  });

  test("checkpoint consent is local, revocable during preparation and cleared on tab drop", async () => {
    const agent = connectedAgent(LIFECYCLE, false);
    const session = new AgentConnection(watcher().events, undefined, runtimeForViewer("?mjxRuntime=1"));
    await session.connect({ agentId: "fake", cwd: "/w" }, () => agent.stream);
    const id = session.anchor!;
    const other = (await session.newSession())!;
    const binding = crypto.randomUUID();
    const state = { objective: "review", next_step: "check", constraints: ["Read only"], outstanding_checks: [], unresolved_effects: [] };
    const response = () => Response.json({ binding, revision: 3, state });
    let release!: (value: Response) => void;
    const fetcher = vi.fn(async () => response()).mockImplementationOnce(() => new Promise<Response>(resolve => { release = resolve; }));
    vi.stubGlobal("fetch", fetcher);
    try {
      session.setCheckpoint(id, { binding, revision: 3 });
      const pending = session.prompt(id, []);
      await vi.waitFor(() => expect(fetcher).toHaveBeenCalledTimes(1));
      session.setCheckpoint(id, undefined);
      release(response());
      expect(await pending).toBe("cancelled");
      expect(agent.log.prompts).toHaveLength(0);
      session.setCheckpoint(id, { binding, revision: 3 });
      await session.prompt(other, []);
      await session.prompt(id, [{ type: "text", text: "Proceed" }]);
      expect(agent.log.prompts).toEqual([[], [expect.objectContaining({ text: expect.stringContaining("Read only") }), { type: "text", text: "Proceed" }]]);
      session.dropSession(id);
      expect(session.checkpointRevision(id)).toBeUndefined();
    } finally { vi.unstubAllGlobals(); session.close(); }
  });

  test("live event hooks isolate sessions, redact payloads and deduplicate terminal updates before after-turn", async () => {
    const parks = new Set<string>();
    const peer = connectedAgent(LIFECYCLE, false, undefined, parks);
    const seen = watcher();
    const observed: unknown[] = [];
    const warn = vi.fn();
    const runtime = runtimeForViewer("?mjxRuntime=1", { warn, hooks: [
      { id: "broken", priority: 2, event: () => { throw new Error("private failure"); } },
      { id: "audit", priority: 1, event: event => { observed.push(event); }, after: turn => { observed.push(turn); } },
    ] });
    const session = new AgentConnection(seen.events, undefined, runtime);
    await session.connect({ agentId: "fake", cwd: "/w" }, () => peer.stream);
    const first = session.anchor!;
    const other = (await session.newSession())!;
    const tool = { sessionUpdate: "tool_call", toolCallId: "private-id", title: "private title", status: "completed" };
    await peer.push.update(first, tool);
    parks.add(first);
    const pending = session.prompt(first, []);
    await vi.waitFor(() => expect(seen.thread(first).entries.some(e => e.type === "elicitation")).toBe(true));
    const question = seen.thread(first).entries.find(e => e.type === "elicitation");
    if (!question) throw new Error("missing question");
    await peer.push.update(other, tool);
    await peer.push.update(first, { ...tool, toolCallId: "private-live" });
    await peer.push.update(first, { sessionUpdate: "tool_call_update", toolCallId: "private-live", status: "completed" });
    await peer.push.update(first, { sessionUpdate: "compaction_update", compactionId: "private-cycle", status: "completed" });
    await vi.waitFor(() => expect(observed).toHaveLength(2));
    session.answerElicitation(question.elicitation.requestId, { action: "cancel" });
    expect(await pending).toBe("end_turn");
    expect(observed).toMatchObject([
      { sessionId: first, sequence: 1, event: "tool_completed" },
      { sessionId: first, sequence: 2, event: "compaction_completed" },
      { sessionId: first, outcome: "end_turn", observed: 2 },
    ]);
    expect(new Set(observed.map(e => (e as { turnId: string }).turnId)).size).toBe(1);
    expect(warn).toHaveBeenCalledWith(expect.objectContaining({ stage: "event", hook: "broken" }));
    expect(JSON.stringify([observed, warn.mock.calls])).not.toContain("private");
    session.close();
  });

  test("the pilot flag serialises each session without blocking another", async () => {
    const runtime = runtimeForViewer("?mjxRuntime=1");
    expect(runtime).toBeDefined();
    const parks = new Set<string>();
    const agent = connectedAgent(LIFECYCLE, false, undefined, parks);
    const seen = watcher();
    const session = new AgentConnection(seen.events, undefined, runtime);
    await session.connect({ agentId: "fake", cwd: "/w" }, () => agent.stream);
    const first = session.anchor!;
    const second = (await session.newSession())!;
    parks.add(first);
    const pending = session.prompt(first, [{ type: "text", text: "hold" }]);
    await vi.waitFor(() => expect(agent.log.prompts).toHaveLength(1));
    await expect(session.prompt(first, [])).rejects.toThrow("turn already active");
    await session.prompt(second, [{ type: "text", text: "other" }]);
    await session.prompt(second, [{ type: "text", text: "again" }]);
    expect(agent.log.prompts).toHaveLength(3);
    const question = seen.thread(first).entries.find((entry) => entry.type === "elicitation");
    if (!question) throw new Error("missing question");
    session.answerElicitation(question.elicitation.requestId, { action: "cancel" });
    await pending;
    expect(seen.thread(first).stopReason).toBe("end_turn");
    session.close();
  });

  test("only a completed live compaction pauses the affected runtime session once", async () => {
    const agent = connectedAgent(LIFECYCLE);
    const session = new AgentConnection(watcher().events, undefined, runtimeForViewer("?mjxRuntime=1"));
    await session.connect({ agentId: "fake", cwd: "/w" }, () => agent.stream);
    expect(agent.log.clientCapabilities).toMatchObject({ session: { compaction: {} } });
    const id = session.anchor!;
    const other = (await session.newSession())!;
    const update = (status: string, compactionId: string) =>
      agent.push.update(id, { sessionUpdate: "compaction_update", status, compactionId });
    await update("failed", "a");
    await update("cancelled", "b");
    await update("in_progress", "c");
    await session.prompt(id, []);
    await update("completed", "c");
    await vi.waitFor(() => expect(session.needsReview(id)).toBe(true));
    await expect(session.prompt(id, [])).rejects.toThrow(/review/i);
    await session.prompt(other, []);
    session.setCheckpoint(id, { binding: crypto.randomUUID(), revision: 1 });
    session.continueWithoutMemory(id);
    expect(session.checkpointRevision(id)).toBeUndefined();
    await update("completed", "c");
    await session.prompt(id, [{ type: "text", text: "continue" }]);
    expect(session.needsReview(id)).toBe(false);
    expect(agent.log.prompts).toEqual([[], [], [{ type: "text", text: "continue" }]]);
    session.close();
  });

  test("a resumed session accepts only the latest reviewed compaction once", async () => {
    const items = new Map<string, string>();
    vi.stubGlobal("sessionStorage", {
      getItem: (k: string) => items.get(k) ?? null,
      setItem: (k: string, v: string) => items.set(k, v),
      removeItem: (k: string) => items.delete(k),
    });
    const attach = async (resumed: boolean) => {
      const peer = connectedAgent(LIFECYCLE, resumed);
      const session = new AgentConnection(watcher().events, memory(["fresh"]), runtimeForViewer("?mjxRuntime=1"));
      await session.connect({ agentId: "fake", cwd: "/w" }, () => peer.stream);
      return { session, peer };
    };
    try {
      const first = await attach(false);
      const completed = { sessionUpdate: "compaction_update", status: "completed", compactionId: "one" };
      await first.peer.push.update("fresh", completed);
      await vi.waitFor(() => expect(first.session.needsReview("fresh")).toBe(true));
      first.session.close();
      const { session, peer } = await attach(true);
      expect(session.needsReview("fresh")).toBe(true);
      await peer.push.update("fresh", { ...completed, compactionId: "two" });
      await vi.waitFor(() => expect(session.reviewId("fresh")).toBe("two"));
      const blocks = [{ type: "text" as const, text: "Reviewed checkpoint" }];
      await expect(session.prompt("fresh", blocks, "one")).rejects.toThrow(/review/i);
      await session.prompt("fresh", blocks, "two");
      await expect(session.prompt("fresh", blocks, "two")).rejects.toThrow(/review/i);
      expect(peer.log.prompts).toEqual([blocks]);
      expect(session.needsReview("fresh")).toBe(false);
      session.close();
      const third = await attach(true);
      expect(third.session.needsReview("fresh")).toBe(false);
      third.session.close();
    } finally {
      vi.unstubAllGlobals();
    }
  });

  test("direct chat does not opt into compaction", async () => {
    const { log } = await connected();
    expect(log.clientCapabilities).not.toHaveProperty("session.compaction");
  });

  test("an ordinary turn can add context but a reviewed handoff cannot be rewritten", async () => {
    const agent = connectedAgent(LIFECYCLE, false);
    const session = new AgentConnection(watcher().events, undefined, {
      async run({ prompt }, dispatch) {
        return dispatch([{ type: "text", text: "not reviewed" }, ...prompt]);
      },
    });
    await session.connect({ agentId: "fake", cwd: "/w" }, () => agent.stream);
    const blocks = [{ type: "text" as const, text: "approved" }];
    await expect(session.prompt(session.anchor!, blocks, undefined, "handoff")).rejects.toThrow(/reviewed handoff/i);
    expect(agent.log.prompts).toHaveLength(0);
    await session.prompt(session.anchor!, blocks);
    expect(agent.log.prompts).toEqual([[{ type: "text", text: "not reviewed" }, ...blocks]]);
    session.close();
  });

  test("wraps one dispatch without editing the user's blocks", async () => {
    const agent = connectedAgent(LIFECYCLE, false);
    const finished = vi.fn();
    const session = new AgentConnection(watcher().events, undefined, {
      async run({ sessionId, prompt }, dispatch) {
        const reason = await dispatch([{ type: "text", text: "context" }, ...prompt]);
        finished(sessionId, reason);
        return reason;
      },
    });
    await session.connect({ agentId: "fake", cwd: "/w" }, () => agent.stream);
    const blocks = [{ type: "text" as const, text: "review" }];
    await session.prompt(session.anchor!, blocks);
    expect(agent.log.prompts).toEqual([[{ type: "text", text: "context" }, ...blocks]]);
    expect(blocks).toHaveLength(1);
    expect(finished).toHaveBeenCalledExactlyOnceWith(session.anchor, "end_turn");
  });

  test("the agent owns the outcome and echoed context is not duplicated", async () => {
    const agent = connectedAgent(LIFECYCLE, false);
    const seen = watcher();
    const session = new AgentConnection(seen.events, undefined, {
      async run({ sessionId, prompt }, dispatch) {
        const blocks: acp.ContentBlock[] = [{ type: "text", text: "context" }, ...prompt];
        await dispatch(blocks);
        await expect(dispatch(blocks)).rejects.toThrow("already dispatched");
        for (const content of blocks) {
          await agent.push.update(sessionId, { sessionUpdate: "user_message_chunk", content });
        }
        return "refusal";
      },
    });
    await session.connect({ agentId: "fake", cwd: "/w" }, () => agent.stream);
    const actual = await session.prompt(session.anchor!, [{ type: "text", text: "review" }]);
    expect(actual).toBe("end_turn");
    expect(agent.log.prompts).toHaveLength(1);
    expect(seen.thread().stopReason).toBe("end_turn");
    expect(seen.thread().entries).toHaveLength(1);
    expect(seen.thread().entries[0]).toMatchObject({ content: agent.log.prompts[0] });
  });

  test("cancel while preparing prevents a late send and frees the session", async () => {
    const agent = connectedAgent(LIFECYCLE, false);
    let release!: () => void;
    const ready = new Promise<void>((resolve) => { release = resolve; });
    const session = new AgentConnection(watcher().events, undefined, {
      async run({ prompt }, dispatch) {
        await ready;
        return dispatch(prompt);
      },
    });
    await session.connect({ agentId: "fake", cwd: "/w" }, () => agent.stream);
    const id = session.anchor!;
    const pending = session.prompt(id, [{ type: "text", text: "cancel me" }]);
    await session.cancel(id);
    release();
    await pending;
    await session.prompt(id, [{ type: "text", text: "next" }]);
    expect(agent.log.prompts).toEqual([[{ type: "text", text: "next" }]]);
  });

  test("a rejected preparation cannot dispatch later", async () => {
    const agent = connectedAgent(LIFECYCLE, false);
    let delayed!: () => Promise<unknown>;
    const session = new AgentConnection(watcher().events, undefined, {
      async run({ prompt }, dispatch) {
        delayed = () => dispatch(prompt);
        throw new Error("blocked");
      },
    });
    await session.connect({ agentId: "fake", cwd: "/w" }, () => agent.stream);
    await expect(session.prompt(session.anchor!, [])).rejects.toThrow("blocked");
    await expect(delayed()).rejects.toThrow("turn expired");
    expect(agent.log.prompts).toEqual([]);
  });

  test("a blocked turn never reaches the agent", async () => {
    const agent = connectedAgent(LIFECYCLE, false);
    const session = new AgentConnection(watcher().events, undefined, {
      async run() { throw new Error("missing approval"); },
    });
    await session.connect({ agentId: "fake", cwd: "/w" }, () => agent.stream);
    await expect(session.prompt(session.anchor!, [])).rejects.toThrow("missing approval");
    expect(agent.log.prompts).toEqual([]);
  });
});

describe("a session that can reach its agent's history", () => {
  test("takes the lifecycle out of the handshake", async () => {
    const { session } = await connected();
    expect(session.capabilities.session.list).toBe(true);
    expect(session.capabilities.loadSession).toBe(true);

    const bare = await connected({ loadSession: false });
    expect(bare.session.capabilities.session.list).toBe(false);
  });

  test("lists what the agent has", async () => {
    const { session } = await connected();
    const { sessions } = await session.listSessions();
    expect(sessions.map((s) => s.sessionId)).toEqual(["yesterday", "elsewhere", "fresh"]);
    expect(sessions[0]?.title).toBe("Rename the helper");
  });

  test("a load rebuilds the thread from the replay alone", async () => {
    const { session, seen, log, on, prompt } = await connected();

    // Something on screen first, so an empty thread afterwards would be an
    // accident rather than the point.
    await prompt([{ type: "text", text: "hello" }]).catch(() => {});
    await session.loadSession({ sessionId: "yesterday", cwd: "/w" });

    // Exactly the replayed conversation: the prompt that was on screen belonged
    // to the session we left.
    expect(seen.thread().entries).toHaveLength(2);
    expect(seen.thread().entries[0]?.type).toBe("user");
    expect(on()).toBe("yesterday");
    expect(seen.replaying()).toEqual(["yesterday", "—"]);
    expect(log.loaded).toEqual(["yesterday@/w"]);
  });

  test("a terminal's scrollback outlives the conversation it was started in", async () => {
    // Why terminals are held by the connection rather than by a thread. A load
    // replaces the thread wholesale — it is rebuilt from the server's fold,
    // which has no terminals in it — so scrollback kept in one was lost the
    // moment a past conversation was opened.
    const { session, seen, prompt } = await connected();
    await prompt([{ type: "text", text: "run the tests" }]).catch(() => {});
    expect(Object.keys(seen.terminals())).toEqual(["term-1"]);

    await session.loadSession({ sessionId: "yesterday", cwd: "/w" });

    expect(seen.thread().entries).toHaveLength(2);
    expect(seen.terminals()["term-1"]?.command).toBe("cargo");
  });

  test("a second load is not a longer conversation", async () => {
    const { session, seen } = await connected();
    await session.loadSession({ sessionId: "yesterday", cwd: "/w" });
    const first = seen.thread().entries.length;
    await session.loadSession({ sessionId: "yesterday", cwd: "/w" });
    expect(seen.thread().entries).toHaveLength(first);
  });

  test("each conversation's updates land in that conversation's thread", async () => {
    // A fork leaves the original running, and its updates keep arriving. They
    // belong in the thread they name — putting them in whichever conversation
    // happens to be on screen would show one conversation's messages in
    // another, and dropping them would let a conversation nobody is looking at
    // fall silently out of date.
    const { session, seen } = await connected();
    await session.loadSession({ sessionId: "yesterday", cwd: "/w" });
    const before = seen.thread("yesterday").entries.length;
    expect(before).toBeGreaterThan(0);

    await session.forkSession({ sessionId: "yesterday", cwd: "/w" });
    expect(seen.opened()).toContain("forked");
    expect(seen.thread("forked").entries).toHaveLength(0);
    // Untouched by the fork, and still there to go back to.
    expect(seen.thread("yesterday").entries).toHaveLength(before);

    // Both conversations are open at once, each with a thread of its own.
    expect(session.sessions).toEqual(expect.arrayContaining(["yesterday", "forked"]));
  });

  test("opens a conversation from another directory with its own cwd", async () => {
    // The bug this guards: an agent's history spans every project it has been
    // used in, and sending *this* connection's directory for one of them is
    // refused — `resource_not_found`, which reads as if the conversation were
    // missing when it is only somewhere else.
    const { session, log, on } = await connected();
    const { sessions } = await session.listSessions();
    const elsewhere = sessions.find((s) => s.sessionId === "elsewhere");

    await session.loadSession(elsewhere!);

    expect(log.loaded).toEqual(["elsewhere@/other"]);
    expect(on()).toBe("elsewhere");
  });

  test("a bare id still means the conversation this connection started", async () => {
    const { session, log } = await connected();
    await session.loadSession("yesterday");
    expect(log.loaded).toEqual(["yesterday@/w"]);
  });

  test("remembers every conversation open, so a reload comes back to all of them", async () => {
    const { session, memory: held } = await connected();
    expect(held.value()).toEqual(["fresh"]);
    await session.loadSession({ sessionId: "yesterday", cwd: "/w" });
    // Both: the one the connection started with is still open beside the one
    // just loaded, and a reload that came back to only the last would lose it.
    expect(held.value()).toEqual(["fresh", "yesterday"]);
  });

  test("a reload takes back the sessions it remembers, not just the connection's first", async () => {
    // The relay answers a repeat `session/new` with the session the connection
    // started with, and knows nothing of the others. Only the tab does.
    const { session, log, seen } = await connected(LIFECYCLE, ["fresh", "yesterday"]);

    expect(session.sessions).toEqual(expect.arrayContaining(["fresh", "yesterday"]));
    // From the server's fold, not from the agent: nothing was asked to replay,
    // because the conversations never stopped.
    expect(log.replayed).toEqual(["fresh", "yesterday"]);
    expect(log.loaded).toEqual([]);
    expect(seen.thread("yesterday").entries).toHaveLength(1);
    expect(seen.thread("fresh").entries).toHaveLength(1);

    // And exactly one `session/new`, however many came back. The relay lets
    // every later one through to the agent, so one per conversation would
    // leave a real, empty session behind for each of them on every reload.
    expect(log.methods.filter((method) => method === "session/new")).toHaveLength(1);
  });

  test("a remembered session the server has lost costs that one, not the others", async () => {
    // Deleted, or on a connection that has since been reaped. Losing the whole
    // restore over one of them would be the wrong price: the rest are still
    // there, and a composer pointed at a session that is gone is worse than one
    // tab fewer.
    const { session, memory: held, log } = await connected(
      LIFECYCLE,
      ["fresh", "yesterday"],
      new Set(["fresh"]),
    );

    expect(log.replayed).toEqual(["fresh", "yesterday"]);
    expect(session.sessions).toEqual(["fresh"]);
    expect(held.value()).toEqual(["fresh"]);
  });

  test("deleting a conversation drops its thread and says so", async () => {
    // Whoever is showing it has to hear: a composer left pointed at a session
    // the agent has forgotten sends a prompt that fails with nothing to
    // explain it. Where to go instead is the viewer's decision, not this
    // object's — it may have the conversation on screen, or not.
    const { session, seen } = await connected();
    await session.deleteSession({ sessionId: "fresh", cwd: "/w" });

    expect(seen.closed()).toEqual(["fresh"]);
    expect(session.sessions).not.toContain("fresh");
  });
});

describe("a connection carrying more than one conversation", () => {
  const text = (t: string) => ({
    sessionUpdate: "agent_message_chunk",
    content: { type: "text", text: t },
  });

  test("interleaved updates each land in their own thread", async () => {
    // The whole point. Two conversations are live on one socket, and the agent
    // talks about them in whatever order it likes; neither may be dropped and
    // neither may end up in the other.
    const { session, seen, push } = await connected();
    const first = session.anchor!;
    const second = (await session.newSession())!;
    expect(second).not.toBe(first);

    await push.update(first, text("a1"));
    await push.update(second, text("b1"));
    await push.update(first, text("a2"));

    const said = (sessionId: string) =>
      seen
        .thread(sessionId)
        .entries.flatMap((entry) => (entry.type === "assistant" ? entry.chunks : []))
        .flatMap((chunk) => chunk.content)
        .map((block) => (block.type === "text" ? block.text : ""))
        .join("");

    expect(said(first)).toBe("a1a2");
    expect(said(second)).toBe("b1");
  });

  test("one conversation's turn ending leaves the other one working", async () => {
    // `_mjx/session/turn_ended` is how a turn started on a socket that has
    // since gone is closed out. It names its session, and ignoring that would
    // tell the viewer an agent had stopped when it is still working.
    // Both turns park, so neither ends on its own and the only thing that can
    // end one is the notification under test.
    const { session, seen, push } = await connected(LIFECYCLE, undefined, undefined, new Set([
      "fresh",
      "fresh-2",
    ]));
    const first = session.anchor!;
    const second = (await session.newSession())!;

    void session.prompt(first, [{ type: "text", text: "keep going" }]);
    void session.prompt(second, [{ type: "text", text: "you too" }]);
    await vi.waitFor(() => {
      expect(seen.thread(first).status).toBe("generating");
      expect(seen.thread(second).status).toBe("generating");
    });

    await push.turnEnded(second, "end_turn");

    expect(seen.thread(second).status).toBe("idle");
    expect(seen.thread(first).status).toBe("generating");
  });

  test("a question parked in one conversation survives another's turn ending", async () => {
    // Ending a turn gives up on the questions that turn asked, because nobody
    // is listening for the answers any more. Giving up on *every* pending
    // question would leave a form on screen in another conversation whose
    // agent is still waiting on it.
    const { session, seen, push } = await connected(LIFECYCLE, undefined, undefined, new Set([
      "fresh-2",
    ]));
    const first = session.anchor!;
    const second = (await session.newSession())!;
    expect(second).toBe("fresh-2");

    // Parks: the agent asks, and nothing answers.
    void session.prompt(second, [{ type: "text", text: "rename it" }]);
    await vi.waitFor(() => {
      expect(seen.thread(second).entries.some((e) => e.type === "elicitation")).toBe(true);
    });

    await push.turnEnded(first, "end_turn");

    const asked = seen
      .thread(second)
      .entries.find((entry) => entry.type === "elicitation");
    expect(asked?.type === "elicitation" && asked.elicitation.state).toBe("pending");

    // And it is still answerable: the resolver was not thrown away with the
    // other conversation's turn.
    const requestId =
      asked?.type === "elicitation" ? asked.elicitation.requestId : undefined;
    session.answerElicitation(requestId!, { action: "accept", content: { branch: "fix" } });
    const settled = seen.thread(second).entries.find((entry) => entry.type === "elicitation");
    expect(settled?.type === "elicitation" && settled.elicitation.state).toBe("accepted");
  });
});

describe("a prompt that carries more than text", () => {
  test("every block reaches the agent, in order", async () => {
    // The SDK validates the request against the real schema on the way past,
    // so this is the whole seam: composer to wire.
    const { log, prompt: send } = await connected();
    const prompt: acp.ContentBlock[] = [
      { type: "text", text: "fix the median bug in " },
      { type: "resource_link", uri: "file:///w/stats.js", name: "stats.js" },
      { type: "text", text: " please" },
    ];

    await send(prompt);

    expect(log.prompts).toHaveLength(1);
    expect(log.prompts[0]).toEqual(prompt);
  });

  test("the optimistic echo carries the same blocks that were sent", async () => {
    // Not the text of them: the agent echoes each block back and the fold
    // matches them one at a time, so a lossy optimistic copy shows the prompt
    // twice.
    const { seen, prompt: send } = await connected();
    const prompt: acp.ContentBlock[] = [
      { type: "text", text: "look at " },
      { type: "resource_link", uri: "file:///w/stats.js", name: "stats.js" },
    ];

    await send(prompt);

    const entries = seen.thread().entries;
    const user = entries.find((entry) => entry.type === "user");
    expect(user?.content).toEqual(prompt);
  });
});

describe("an agent that will not start until it is authenticated", () => {
  /** The methods a refusing agent advertises, in the shapes the schema defines. */
  const AUTH_METHODS = [
    { id: "own", name: "Sign in" },
    {
      type: "env_var",
      id: "api-key",
      name: "API key",
      vars: [{ name: "OPENAI_API_KEY" }],
      link: "https://example.test/keys",
    },
  ];

  /** The detail the server attaches to a `-32000`, mirroring `ext::AuthState`. */
  const DETAIL = {
    required: true,
    authenticated: false,
    refusedMethod: "session/new",
    methods: [
      {
        id: "api-key",
        name: "API key",
        kind: "envVar",
        instructions: "Set OPENAI_API_KEY in the environment the server runs in.",
        secrets: [{ name: "OPENAI_API_KEY", present: false, optional: false }],
        declines: [],
        satisfied: false,
      },
    ],
  };

  /** An agent that advertises `AUTH_METHODS` and refuses `session/new`. */
  function refusingAgent(error: acp.RequestError): acp.Stream {
    const toAgent = new TransformStream<acp.AnyMessage, acp.AnyMessage>();
    const toClient = new TransformStream<acp.AnyMessage, acp.AnyMessage>();
    const app = acp
      .agent({ name: "locked-agent" })
      .onRequest(acp.methods.agent.initialize, async (ctx) => {
        await ctx.client.notify("_mjx/agent/info" as never, {
          agentId: "locked",
          name: "Locked",
          command: [],
          cwd: "/w",
          connectionId: "c1",
          resumed: false,
        } as never);
        return {
          protocolVersion: acp.PROTOCOL_VERSION,
          agentCapabilities: {},
          authMethods: AUTH_METHODS,
        } as never;
      })
      .onRequest(acp.methods.agent.session.new, () => {
        throw error;
      });
    void app.connect({ readable: toAgent.readable, writable: toClient.writable });
    return { readable: toClient.readable, writable: toAgent.writable };
  }

  async function refused(error: acp.RequestError) {
    const seen = watcher();
    const states: unknown[] = [];
    const session = new AgentConnection({
      ...seen.events,
      auth: (state) => states.push(state),
      status: (status) => states.push(status),
    });
    await session.connect({ agentId: "locked", cwd: "/w" }, () => refusingAgent(error));
    return { session, states };
  }

  test("reports what the agent offered instead of throwing", async () => {
    // The whole change, in one assertion: this used to reject, and the page
    // showed `Connection failed: {"code":-32000,...}`.
    const { session } = await refused(
      new acp.RequestError(-32000, "authenticate first", DETAIL),
    );

    expect(session.auth?.required).toBe(true);
    expect(session.auth?.authenticated).toBe(false);
    expect(session.auth?.methods[0]?.secrets?.[0]?.name).toBe("OPENAI_API_KEY");
    expect(session.auth?.refusedMethod).toBe("session/new");
  });

  test("keeps the methods off the handshake, refusal or not", async () => {
    // Read from `initialize`, which is where they are, so the panel has
    // something even from a server too old to attach the detail.
    const { session } = await refused(
      new acp.RequestError(-32000, "authenticate first", DETAIL),
    );
    expect(session.authMethods.map((m) => m.kind)).toEqual(["agent", "envVar"]);
    expect(session.authMethods[1]?.link).toBe("https://example.test/keys");
  });

  test("says it needs authenticating rather than that it failed", async () => {
    const { states } = await refused(
      new acp.RequestError(-32000, "authenticate first", DETAIL),
    );
    const status = states.filter(
      (s): s is { state: string } =>
        typeof s === "object" && s !== null && "state" in s && typeof s.state === "string",
    );
    expect(status.some((s) => s.state === "needsAuth")).toBe(true);
    expect(status.some((s) => s.state === "failed")).toBe(false);
  });

  test("a -32000 with no detail is still an auth refusal", async () => {
    // The code is the part the agent guaranteed. An empty panel saying
    // "authenticate" beats a stringified error object.
    const { session } = await refused(new acp.RequestError(-32000, "nope"));
    expect(session.auth?.required).toBe(true);
    expect(session.auth?.methods).toEqual([]);
  });

  test("every other failure still fails", async () => {
    // The auth path must not swallow a genuinely broken agent.
    await expect(refused(new acp.RequestError(-32603, "the agent exploded"))).rejects.toThrow();
  });
});
