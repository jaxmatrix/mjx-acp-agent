import type { ContentBlock } from "@agentclientprotocol/sdk";
import type { StopReason } from "./types";
import { z } from "zod";
import { taskFetch, taskRetired } from "./taskFetch.ts";
import { checkpoint, compileHandoff } from "./handoff.ts";

/** Optional per-connection boundary. Reject before dispatch to block a turn;
 * otherwise await the single dispatch and return its actual stop reason.
 * Streaming updates and permission requests stay on the SDK connection. */
export type CheckpointPin = Readonly<{ binding: string; revision: number }>;

export interface TurnRuntime {
  setCheckpoint?(sessionId: string, pin?: CheckpointPin): void;
  checkpointRevision?(sessionId: string): number | undefined;
  clearCheckpoints?(): void;
  observe?(sessionId: string, event: AgentEvent, upstreamId: string): void;
  run(
    turn: { sessionId: string; prompt: ContentBlock[]; signal: AbortSignal; kind?: "message" | "handoff"; receipt?: (value: TurnReceipt) => void },
    dispatch: (blocks: ContentBlock[]) => Promise<StopReason>,
  ): Promise<StopReason>;
}

export function runtimeEnabled(search: string): boolean {
  return new URLSearchParams(search).get("mjxRuntime") === "1";
}

type TurnInfo = Readonly<{ version: 1; sessionId: string; turnId: string; kind: "message" | "handoff" }>;
type Outcome = StopReason | "blocked" | "error";
type BeforeResult = void | { context: string } | { block: true };
type MaybeAsync<T> = T | Promise<T>;

/** Trusted application code only. Never resolve callbacks from a package or URL. */
export interface TurnHook {
  id: string;
  priority: number;
  optional?: boolean;
  timeoutMs?: number;
  before?(turn: TurnInfo, signal: AbortSignal): MaybeAsync<BeforeResult>;
  event?(turn: TurnInfo & Readonly<{ event: AgentEvent; sequence: number }>, signal: AbortSignal): MaybeAsync<void>;
  after?(turn: TurnInfo & Readonly<{ outcome: Outcome; observed: number; incomplete: boolean }>, signal: AbortSignal): MaybeAsync<void>;
}

export function checkpointHook({ sessionId, binding, revision }: {
  sessionId: string; binding: string; revision: number;
}): TurnHook {
  const saved = z.object({ binding: z.literal(binding), revision: z.literal(revision), state: checkpoint });
  return {
    id: "checkpoint", priority: 0,
    async before(turn, signal) {
      if (turn.sessionId !== sessionId || turn.kind === "handoff") return;
      const response = await taskFetch("/api/task/checkpoint", {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ action: "load" }), redirect: "error", signal,
      });
      if (!response.ok) return { block: true };
      const { state } = saved.parse(await response.json());
      if (state.unresolved_effects.length) return { block: true };
      const compiled = compileHandoff(revision, state);
      return compiled.ready ? { context: compiled.text } : { block: true };
    },
  };
}

type AgentEvent = "tool_completed" | "tool_failed" | "compaction_completed";
type HookStage = "before" | "event" | "after";
export type TurnReceipt = Readonly<{
  turnId: string; kind: TurnInfo["kind"]; outcome: Outcome;
  observed: number; incomplete: boolean; warnings: readonly HookStage[];
}>;

export interface HookConfig {
  hooks: readonly TurnHook[];
  warn(warning: TurnInfo & { hook: string; stage: HookStage }): void;
}

/** Isolate the live observation queue from the ACP notification handler. */
function observations(info: TurnInfo, hooks: TurnHook[], warn: (hook: TurnHook, stage: HookStage) => void) {
  const seen = new Set<string>();
  const failed = new Set<TurnHook>();
  const drain = new AbortController();
  let queue = Promise.resolve();
  let incomplete = false;
  return {
    push(event: AgentEvent, id: string) {
      if (!id || id.length > 512) { incomplete = true; return; }
      const key = `${event === "compaction_completed" ? "compaction" : "tool"}:${id}`;
      if (seen.has(key)) return;
      if (seen.size >= 128) { incomplete = true; return; }
      seen.add(key);
      const update = Object.freeze({ ...info, event, sequence: seen.size });
      queue = queue.then(async () => {
        for (const hook of hooks) {
          const observe = hook.event;
          if (!observe || failed.has(hook) || drain.signal.aborted) continue;
          try { await bounded(hook, child => observe(update, child), drain.signal); }
          catch {
            incomplete = true;
            failed.add(hook);
            warn(hook, "event");
          }
        }
      });
    },
    async finish() {
      const timer = setTimeout(() => drain.abort(), 1000);
      try { await queue; } finally { clearTimeout(timer); }
      return { observed: seen.size, incomplete };
    },
  };
}

// Bound asynchronous waits. Trusted callbacks must cooperate with cancellation;
// synchronous code runs on the viewer thread and is not sandboxed.
async function bounded<T>(hook: TurnHook, run: (signal: AbortSignal) => MaybeAsync<T>, parent?: AbortSignal) {
  parent?.throwIfAborted();
  const controller = new AbortController();
  const abort = () => controller.abort(parent?.reason);
  parent?.addEventListener("abort", abort, { once: true });
  const timer = setTimeout(() => controller.abort(), hook.timeoutMs ?? 1000);
  const { signal } = controller;
  try {
    const stopped = new Promise<never>((_, reject) => {
      signal.addEventListener("abort", () => reject(signal.reason), { once: true });
    });
    return await Promise.race([stopped, run(signal)]);
  } finally {
    clearTimeout(timer);
    parent?.removeEventListener("abort", abort);
  }
}

function registerHooks(config?: HookConfig) {
  const hooks: TurnHook[] = [];
  if (config === undefined) return { hooks, warn: undefined };
  const { hooks: supplied, warn } = config;
  if (!Array.isArray(supplied) || supplied.length > 16 || typeof warn !== "function") {
    throw new TypeError("Invalid hook configuration");
  }
  const ids = new Set<string>();
  // Project explicitly: spreading a class instance drops its prototype callbacks.
  for (const { id, priority, optional, timeoutMs, before, event, after } of supplied) {
    if (typeof id !== "string" || !/^[A-Za-z0-9._-]{1,64}$/.test(id) || ids.has(id)) {
      throw new TypeError("Invalid or duplicate hook ID");
    }
    ids.add(id);
    if (!Number.isFinite(priority) || (optional !== undefined && typeof optional !== "boolean") ||
        (timeoutMs !== undefined && (!Number.isInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 5000))) {
      throw new TypeError(`Invalid hook options: ${id}`);
    }
    if ((!before && !event && !after) ||
        [before, event, after].some(fn => fn !== undefined && typeof fn !== "function")) {
      throw new TypeError(`Invalid hook callbacks: ${id}`);
    }
    hooks.push({ id, priority, optional, timeoutMs, before, event, after });
  }
  return { hooks: hooks.sort((a, b) => a.priority - b.priority), warn };
}

/** Construct once per socket: different agents can reuse session ids. */
export function runtimeForViewer(search: string, config?: HookConfig): TurnRuntime | undefined {
  if (!runtimeEnabled(search)) return undefined;

  const { hooks: configured, warn: report } = registerHooks(config);
  const checkpoints = new Map<string, CheckpointPin>();
  const active = new Set<string>();
  const live = new Map<string, ReturnType<typeof observations>>();
  return {
    observe(sessionId, event, id) { live.get(sessionId)?.push(event, id); },
    setCheckpoint(sessionId, pin) {
      if (pin) checkpoints.set(sessionId, { ...pin });
      else checkpoints.delete(sessionId);
    },
    checkpointRevision: sessionId => checkpoints.get(sessionId)?.revision,
    clearCheckpoints: () => checkpoints.clear(),
    async run({ sessionId, prompt, signal, kind = "message", receipt }, dispatch) {
      if (taskRetired()) throw new Error("Task retired locally");
      const pin = checkpoints.get(sessionId);
      // Revalidate the pinned revision last, immediately before dispatch.
      const hooks = pin && kind === "message" ? [...configured, checkpointHook({ ...pin, sessionId })] : configured;
      if (active.has(sessionId)) throw new Error("turn already active");
      active.add(sessionId);
      try {
        if (!hooks.length && !receipt) return await dispatch(prompt);
        const warnings = new Set<HookStage>();
        const info = Object.freeze({ version: 1 as const, sessionId, kind, turnId: crypto.randomUUID() });
        const additions: ContentBlock[] = [];
        const warn = (hook: TurnHook, stage: HookStage) => {
          warnings.add(stage);
          try { report?.({ ...info, hook: hook.id, stage }); } catch { /* Never mask the agent result. */ }
        };
        let bytes = 0;
        let outcome: Outcome = "blocked";
        try {
          for (const hook of hooks) {
            const before = hook.before;
            if (!before) continue;
            let result: BeforeResult;
            try {
              result = await bounded(hook, child => before(info, child), signal);
              if (result !== undefined && !("block" in result)) {
                if (typeof result.context !== "string" || !result.context.trim()) throw new Error();
                const size = new TextEncoder().encode(result.context).length;
                if (bytes + size > 16384) throw new Error();
                bytes += size;
                additions.push({ type: "text", text: result.context });
              }
            } catch {
              signal.throwIfAborted();
              if (!hook.optional) throw new Error(`Required hook failed: ${hook.id}`);
              warn(hook, "before");
              continue;
            }
            if (result && "block" in result) throw new Error(`Turn blocked by ${hook.id}`);
          }
          signal.throwIfAborted();
          if (taskRetired()) throw new Error("Task retired locally");
          if (pin && kind === "message" && checkpoints.get(sessionId) !== pin) {
            throw new Error("Checkpoint consent changed");
          }
          outcome = "error";
          if (receipt || hooks.some(hook => hook.event || hook.after)) live.set(sessionId, observations(info, hooks, warn));
          outcome = await dispatch([...additions, ...prompt]);
          return outcome;
        } finally {
          const events = live.get(sessionId);
          live.delete(sessionId);
          const summary = events ? await events.finish() : { observed: 0, incomplete: false };
          if (signal.aborted && outcome === "blocked") outcome = "cancelled";
          const completed = Object.freeze({ ...info, outcome, ...summary });
          for (const hook of hooks) {
            const after = hook.after;
            if (!after) continue;
            try { await bounded(hook, child => after(completed, child)); }
            catch { warn(hook, "after"); }
          }
          try {
            receipt?.({ turnId: info.turnId, kind, outcome, ...summary, warnings: [...warnings] });
          } catch { /* A display error must not change the ACP outcome. */ }
        }
      } finally {
        active.delete(sessionId);
      }
    },
  };
}
