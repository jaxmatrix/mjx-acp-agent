import { z } from "zod";
import { taskFetch } from "./taskFetch.ts";
import type { StopReason } from "./types";

export type HandoffRequest = {
  binding: string;
  revision: number;
  text: string;
  message: string;
  refresh?: boolean;
  verify: () => Promise<void>;
};

const terminal = {
  end_turn: "end_turn", cancelled: "cancelled", refusal: "refused",
  max_tokens: "limited", max_turn_requests: "limited",
} as const satisfies Record<StopReason, string>;

const receipt = z.object({
  intent: z.object({ id: z.string().min(1), revision: z.int().positive(), agent: z.string(),
    session: z.string(), bytes: z.int().positive() }),
  started: z.int(), finished: z.int().nullable(),
  outcome: z.enum(["uncertain", "end_turn", "cancelled", "refused", "limited", "failed", "reconciled"]),
});
export type Receipt = z.infer<typeof receipt>;

export async function latestReceipt(binding: string) {
  const response = await taskFetch("/api/task/handoff", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ action: "load" }), redirect: "error", signal: AbortSignal.timeout(10000),
  });
  if (!response.ok) throw new Error("Receipt unavailable");
  return z.object({ binding: z.literal(binding), receipt: receipt.nullable() }).parse(await response.json()).receipt;
}

export async function reconcile(binding: string, id: string) {
  await acknowledge(binding, id, { action: "reconcile", id });
  return latestReceipt(binding);
}

async function acknowledge(binding: string, id: string, body: object) {
  const response = await taskFetch("/api/task/handoff", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ binding, ...body }), redirect: "error", signal: AbortSignal.timeout(10000),
  });
  if (!response.ok) throw new Error("Handoff receipt not acknowledged");
  z.object({ binding: z.literal(binding), id: z.literal(id) }).parse(await response.json());
}

/** No retries: after an ambiguous write the operator must inspect the latest receipt. */
export async function reserveHandoff({ binding, revision, agent, session, bytes }: {
  binding: string; revision: number; agent: string; session: string; bytes: number;
}) {
  const id = crypto.randomUUID();
  await acknowledge(binding, id, { action: "begin", intent: { id, revision, agent, session, bytes } });
  return async (reason: StopReason) => {
    if (!Object.hasOwn(terminal, reason)) throw new Error("Unknown terminal response");
    await acknowledge(binding, id, { action: "finish", id, outcome: terminal[reason] });
  };
}
