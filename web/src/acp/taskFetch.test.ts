import { expect, test, vi } from "vitest";
import { taskFetch } from "./taskFetch";
import { runtimeForViewer } from "./turnRuntime";

test("retirement blocks pending preparation, late responses and further requests", async () => {
  let release!: () => void;
  const waiting = new Promise<void>(resolve => { release = resolve; });
  const fetcher = vi.fn(async () => new Response(null, { status: 410 }))
    .mockImplementationOnce(async () => { await waiting; return Response.json({ state: "late" }); });
  vi.stubGlobal("fetch", fetcher);
  try {
    const dispatch = vi.fn(async () => "end_turn" as const);
    const runtime = runtimeForViewer("?mjxRuntime=1", {
      hooks: [{ id: "delay", priority: 1, before: () => waiting }], warn: vi.fn(),
    })!;
    const prompt = runtime.run({ sessionId: "s", prompt: [], signal: new AbortController().signal }, dispatch);
    const load = taskFetch("/api/task/checkpoint", {});
    await expect(taskFetch("/api/task/recall", {})).rejects.toThrow(/retired/);
    release();
    await expect(load).rejects.toThrow(/retired/);
    await expect(prompt).rejects.toThrow(/retired/);
    expect(dispatch).not.toHaveBeenCalled();
    await expect(taskFetch("/api/task/bot", {})).rejects.toThrow(/retired/);
    expect(fetcher).toHaveBeenCalledTimes(2);
  } finally { vi.unstubAllGlobals(); }
});
