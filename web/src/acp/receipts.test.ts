import { afterEach, expect, test, vi } from "vitest";
import { reserveHandoff } from "./receipts";

const binding = crypto.randomUUID();
const scope = { binding, revision: 3, agent: "receiver", session: "s1", bytes: 250 };
afterEach(() => { vi.unstubAllGlobals(); });

test.each(["offline", "wrong id", "wrong binding", "conflict"])("reservation fails closed: %s", async failure => {
  const send = vi.fn(async (_url, init) => {
    const { intent } = JSON.parse(init.body);
    if (failure === "offline") throw new Error("disconnected");
    return Response.json({ binding: failure === "wrong binding" ? crypto.randomUUID() : binding,
      id: failure === "wrong id" ? "other" : intent.id }, { status: failure === "conflict" ? 409 : 200 });
  });
  vi.stubGlobal("fetch", send);
  await expect(reserveHandoff(scope)).rejects.toThrow();
  expect(send).toHaveBeenCalledTimes(1);
});

test.each([
  ["end_turn", "end_turn"], ["cancelled", "cancelled"], ["max_tokens", "limited"],
  ["max_turn_requests", "limited"], ["refusal", "refused"],
] as const)("reports %s using the acknowledged operation ID", async (reason, outcome) => {
  const calls = [] as Record<string, unknown>[];
  vi.stubGlobal("fetch", async (_url: string, init: RequestInit) => {
    const body = JSON.parse(String(init.body));
    calls.push(body);
    return Response.json({ binding, id: body.intent?.id ?? body.id });
  });
  const finish = await reserveHandoff({ ...scope, ...{ text: "private" } });
  expect(calls).toHaveLength(1);
  await finish(reason);
  const id = (calls[0]?.intent as {id: string}).id;
  expect(calls).toEqual([
    { action: "begin", binding, intent: { id, agent: "receiver", session: "s1", revision: 3, bytes: 250 } },
    { action: "finish", binding, id, outcome },
  ]);
});
