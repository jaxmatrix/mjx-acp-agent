import { expect, test, vi } from "vitest";
import { runtimeForViewer, checkpointHook } from "./turnRuntime";

test("checkpoint hook rechecks the exact session consent, skips handoffs and blocks stale or unresolved context", async () => {
  const binding = crypto.randomUUID();
  const consent = { sessionId: "s1", binding, revision: 2 };
  const state = { objective: "audit", constraints: ["Keep original"], next_step: "review", outstanding_checks: [], unresolved_effects: [] };
  const fetcher = vi.fn(async () => Response.json({ binding, revision: 2, state }));
  vi.stubGlobal("fetch", fetcher);
  try {
    const runtime = runtimeForViewer("?mjxRuntime=1", { hooks: [checkpointHook(consent)], warn: vi.fn() })!;
    const dispatch = vi.fn(async () => "end_turn" as const);
    await runtime.run({ ...input(), kind: "handoff" }, dispatch);
    await runtime.run({ ...input(), sessionId: "s2" }, dispatch);
    expect(fetcher).not.toHaveBeenCalled();
    await runtime.run(input(), dispatch);
    expect(dispatch).toHaveBeenLastCalledWith([expect.objectContaining({ text: expect.stringContaining("Keep original") }), ...input().prompt]);
    for (const changed of [{ revision: 3 }, { binding: crypto.randomUUID() }, { state: { ...state, unresolved_effects: ["unknown"] } }]) {
      fetcher.mockResolvedValueOnce(Response.json({ binding, revision: 2, state, ...changed }));
      await expect(runtime.run(input(), dispatch)).rejects.toThrow(/checkpoint/);
    }
    expect(dispatch).toHaveBeenCalledTimes(3);
  } finally { vi.unstubAllGlobals(); }
});

test("a stalled event observer and overflow leave the final outcome intact but incomplete", async () => {
  const after = vi.fn();
  const warn = vi.fn();
  const runtime = runtimeForViewer("?mjxRuntime=1", { warn, hooks: [
    { id: "stalled", priority: 0, timeoutMs: 10, event: () => new Promise<void>(() => {}), after },
  ] })!;
  const result = await runtime.run(input(), async () => {
    for (let i = 0; i < 130; i++) runtime.observe!("s1", "tool_failed", String(i));
    return "cancelled";
  });
  expect(result).toBe("cancelled");
  expect(warn).toHaveBeenCalledTimes(1);
  expect(after.mock.calls[0]?.[0]).toMatchObject({ outcome: "cancelled", observed: 128, incomplete: true });
  runtime.observe!("s1", "tool_completed", "late");
  await runtime.run(input(), async () => "end_turn");
  expect(after.mock.calls[1]?.[0]).toMatchObject({ outcome: "end_turn", observed: 0, incomplete: false });
});

test("receipt includes observer warnings and summary but not prompts or raw errors", async () => {
  const receipt = vi.fn();
  const runtime = runtimeForViewer("?mjxRuntime=1", {
    hooks: [{ id: "audit", priority: 0, after: () => { throw new Error("private failure"); } }], warn: vi.fn(),
  })!;
  const turn = { ...input(), receipt };
  await runtime.run(turn, async () => {
    runtime.observe!(turn.sessionId, "tool_failed", "private-id");
    return "refusal";
  });
  expect(receipt).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({
    outcome: "refusal", kind: "message", observed: 1, incomplete: false, warnings: ["after"],
  }));
  expect(JSON.stringify(receipt.mock.calls)).not.toContain("private");
});

function input() {
  return { sessionId: "s1", prompt: [{ type: "text" as const, text: "private message" }], signal: new AbortController().signal };
}

test("only an enabled runtime validates hook registrations and bounds their deadlines", () => {
  const warn = vi.fn();
  const hook = { id: "audit", priority: 0, after: vi.fn() };
  const hooks = Array.from({ length: 16 }, (_, i) => ({ ...hook, id: `audit-${i}`, timeoutMs: i ? 5000 : 1 }));
  expect(runtimeForViewer("?mjxRuntime=1", { hooks, warn })).toBeDefined();
  for (const invalid of [
    [hook, hook], [...hooks, hook], [{ id: "empty", priority: 0 }],
    ...["", "invalid id", "a\0b", "x".repeat(65)].map(id => [{ ...hook, id }]),
    ...[NaN, Infinity].map(priority => [{ ...hook, priority }]),
    ...[0, 1.5, 5001].map(timeoutMs => [{ ...hook, timeoutMs }]),
    [{ ...hook, before: false as never }], [{ ...hook, optional: "false" as never }],
  ]) {
    expect(runtimeForViewer("?mjxRuntime=0", { hooks: invalid, warn })).toBeUndefined();
    expect(() => runtimeForViewer("?mjxRuntime=1", { hooks: invalid, warn })).toThrow();
  }
  expect(() => runtimeForViewer("?mjxRuntime=1", { hooks, warn: null as never })).toThrow();
  expect(hook.after).not.toHaveBeenCalled();
});

test("registration snapshots prototype callbacks, metadata and warning sink", async () => {
  const events = vi.fn();
  class Hook {
    id = "audit";
    priority = 1;
    optional = true;
    before() { throw new Error("original"); }
    event() { events(); }
  }
  const hook = new Hook();
  const warn = vi.fn();
  const config = { hooks: [hook], warn };
  const runtime = runtimeForViewer("?mjxRuntime=1", config)!;
  config.hooks.length = 0;
  config.warn = vi.fn();
  Object.assign(hook, { id: "changed", optional: false, before: vi.fn(), event: vi.fn() });
  await runtime.run(input(), async () => {
    runtime.observe!("s1", "tool_completed", "id");
    return "end_turn";
  });
  expect(warn).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ hook: "audit", stage: "before" }));
  expect(events).toHaveBeenCalledTimes(1);
  expect(config.warn).not.toHaveBeenCalled();
});

test("trusted hooks compose in order and observe the actual stop reason without transcript access", async () => {
  const seen: unknown[] = [];
  const runtime = runtimeForViewer("?mjxRuntime=1", {
    hooks: [
      { id: "later", priority: 20, before: () => ({ context: "second" }) },
      { id: "first", priority: 1, before: turn => { seen.push(turn); return { context: "first" }; },
        after: turn => { seen.push(turn); } },
    ],
    warn: vi.fn(),
  })!;
  const turn = input();
  const dispatch = vi.fn(async () => "max_tokens" as const);
  expect(await runtime.run(turn, dispatch)).toBe("max_tokens");
  expect(dispatch).toHaveBeenCalledExactlyOnceWith([
    { type: "text", text: "first" }, { type: "text", text: "second" }, ...turn.prompt,
  ]);
  expect(turn.prompt).toEqual(input().prompt);
  expect(seen[0]).toMatchObject({ version: 1, sessionId: "s1", turnId: expect.any(String) });
  expect(seen[1]).toMatchObject({ ...(seen[0] as object), outcome: "max_tokens" });
  expect(JSON.stringify(seen)).not.toContain("private message");
});

test("optional faults warn without revealing errors or replacing the ACP outcome", async () => {
  const warn = vi.fn();
  const fail = () => { throw new Error("private detail"); };
  const runtime = runtimeForViewer("?mjxRuntime=1", {
    hooks: [{ id: "optional", priority: 1, optional: true, before: fail, after: fail }], warn,
  })!;
  await expect(runtime.run(input(), async () => "refusal")).resolves.toBe("refusal");
  expect(warn.mock.calls.map(([event]) => event.stage)).toEqual(["before", "after"]);
  expect(JSON.stringify(warn.mock.calls)).not.toContain("private detail");
  const original = new Error("transport");
  await expect(runtime.run(input(), async () => { throw original; })).rejects.toBe(original);
});

test("mandatory deadline blocks late dispatch, reports once and releases the session", async () => {
  const after = vi.fn();
  const dispatch = vi.fn(async () => "end_turn" as const);
  let late!: () => void;
  const runtime = runtimeForViewer("?mjxRuntime=1", {
    hooks: [{ id: "policy", priority: 1, timeoutMs: 10, after,
      before: () => new Promise<void>(resolve => { late = resolve; }) }], warn: vi.fn(),
  })!;
  await expect(runtime.run(input(), dispatch)).rejects.toThrow(/policy/);
  late();
  expect(dispatch).not.toHaveBeenCalled();
  expect(after).toHaveBeenCalledTimes(1);
  expect(after.mock.calls[0]?.[0].outcome).toBe("blocked");
  const controller = new AbortController();
  const pending = runtime.run({ ...input(), signal: controller.signal }, dispatch);
  controller.abort();
  await expect(pending).rejects.toMatchObject({ name: "AbortError" });
  expect(after.mock.calls[1]?.[0].outcome).toBe("cancelled");
  expect(dispatch).not.toHaveBeenCalled();
});

test("explicit refusal always blocks and after timeout cannot undo a dispatch", async () => {
  const warn = vi.fn();
  const dispatch = vi.fn(async () => "end_turn" as const);
  const runtime = runtimeForViewer("?mjxRuntime=1", {
    hooks: [{ id: "gate", priority: 0, optional: true, before: () => ({ block: true }) }], warn,
  })!;
  await expect(runtime.run(input(), dispatch)).rejects.toThrow(/blocked/);
  expect(dispatch).not.toHaveBeenCalled();
  const slow = runtimeForViewer("?mjxRuntime=1", {
    hooks: [{ id: "observer", priority: 0, timeoutMs: 10, after: () => new Promise<void>(() => {}) }], warn,
  })!;
  await expect(slow.run(input(), dispatch)).resolves.toBe("end_turn");
  expect(warn).toHaveBeenCalledWith(expect.objectContaining({ stage: "after", hook: "observer" }));
});
