/**
 * Mastra's stream, rendered as ACP `session/update` notifications.
 *
 * This is the only non-trivial piece of the harness: everything else is a
 * handler that returns a value, but a prompt turn is a stream of Mastra chunks
 * that has to become a stream of protocol notifications while the request is
 * still in flight. The mapping table is the contract, so it lives in one place.
 *
 * A turn is a *loop*, not one pass. An approval-gated tool suspends the run and
 * ends the stream; answering the prompt starts a new one that continues where
 * the last left off. So `runTurn` pumps, asks, and pumps the continuation.
 */
import type * as acp from "@agentclientprotocol/sdk";
import { methods } from "@agentclientprotocol/sdk";
import type { StopReason } from "@agentclientprotocol/sdk";

/**
 * Just enough of a Mastra chunk to route it. Deliberately structural rather
 * than Mastra's own `ChunkType` union: this file only reads a handful of fields
 * out of a few dozen chunk kinds, and matching the full union would make every
 * upstream chunk addition a compile error here for no benefit.
 */
type Chunk = { type: string; payload?: any };
type Stream = AsyncIterable<Chunk>;

/** A tool call waiting on the user. */
export interface PendingApproval {
  toolCallId: string;
  toolName: string;
  args: Record<string, unknown>;
}

export interface TurnDeps {
  sessionId: string;
  notify(update: Record<string, unknown>): Promise<void>;
  /** Put the question to the user. `true` to run the tool. */
  ask(pending: PendingApproval): Promise<boolean>;
  /** Resume the run with the user's answer; returns the continuation stream. */
  approve(pending: PendingApproval): Promise<Stream>;
  decline(pending: PendingApproval): Promise<Stream>;
}

/**
 * Mastra names tools freely; ACP wants one of a fixed set of kinds, which picks
 * the icon on the tool-call card. A substring match is a guess, but a wrong icon
 * is cosmetic and the alternative is making every tool declare it.
 */
export function toolKind(name: string): string {
  const n = name.toLowerCase();
  if (/(delete|remove|\brm\b)/.test(n)) return "delete";
  if (/(move|rename)/.test(n)) return "move";
  if (/(write|edit|patch|replace|create)/.test(n)) return "edit";
  if (/(read|cat|view|open)/.test(n)) return "read";
  if (/(search|grep|find|glob)/.test(n)) return "search";
  if (/(run|exec|bash|shell|command|terminal|test)/.test(n)) return "execute";
  if (/(fetch|http|url|web)/.test(n)) return "fetch";
  if (/(think|plan|reason)/.test(n)) return "think";
  return "other";
}

/** Mastra's finish reasons, in ACP's vocabulary. */
function stopReason(reason: unknown): StopReason {
  switch (reason) {
    case "length":
      return "max_tokens";
    case "content-filter":
      return "refusal";
    default:
      return "end_turn";
  }
}

/** Tool results are arbitrary JSON; the card renders text. */
function renderResult(result: unknown): string {
  if (typeof result === "string") return result;
  try {
    return JSON.stringify(result, null, 2) ?? String(result);
  } catch {
    return String(result);
  }
}

/**
 * Drains one stream, emitting updates as it goes.
 *
 * Chunk types not listed are deliberately dropped rather than forwarded:
 * `start`/`step-start`/`text-start` and friends carry nothing the viewer
 * renders, and inventing a `sessionUpdate` kind is worse than silence.
 */
async function pump(
  stream: Stream,
  deps: TurnDeps,
): Promise<{ reason: StopReason; pending?: PendingApproval }> {
  let reason: StopReason = "end_turn";
  let pending: PendingApproval | undefined;

  for await (const chunk of stream) {
    const p = (chunk.payload ?? {}) as Record<string, any>;

    switch (chunk.type) {
      case "text-delta":
        if (p.text) {
          await deps.notify({
            sessionUpdate: "agent_message_chunk",
            content: { type: "text", text: p.text },
          });
        }
        break;

      case "reasoning-delta":
        if (p.text) {
          await deps.notify({
            sessionUpdate: "agent_thought_chunk",
            content: { type: "text", text: p.text },
          });
        }
        break;

      case "tool-call":
        await deps.notify({
          sessionUpdate: "tool_call",
          toolCallId: p.toolCallId,
          title: p.toolName,
          kind: toolKind(p.toolName ?? ""),
          status: "in_progress",
          rawInput: p.args ?? {},
        });
        break;

      case "tool-result":
        await deps.notify({
          sessionUpdate: "tool_call_update",
          toolCallId: p.toolCallId,
          status: p.isError ? "failed" : "completed",
          content: [
            { type: "content", content: { type: "text", text: renderResult(p.result) } },
          ],
          rawOutput: { result: p.result ?? null },
        });
        break;

      case "tool-call-approval":
        // The run suspends here. Record it and keep draining — the stream ends
        // on its own, and asking mid-iteration would deadlock the pump.
        pending = {
          toolCallId: p.toolCallId,
          toolName: p.toolName,
          args: p.args ?? {},
        };
        break;

      case "finish":
        reason = stopReason(p.stepResult?.reason);
        break;

      case "error":
        throw p.error instanceof Error ? p.error : new Error(String(p.error));
    }
  }

  return { reason, pending };
}

/** How many approval round-trips before we assume something is looping. */
const MAX_APPROVALS = 100;

/** Runs a whole turn, including any approval round-trips, and returns why it stopped. */
export async function runTurn(first: Stream, deps: TurnDeps): Promise<StopReason> {
  let stream = first;

  for (let i = 0; i < MAX_APPROVALS; i++) {
    const { reason, pending } = await pump(stream, deps);
    if (!pending) return reason;

    // The card is already on screen as `in_progress`; the prompt names the same
    // tool call, so answering it updates that card rather than adding a second.
    const allowed = await deps.ask(pending);
    await deps.notify({
      sessionUpdate: "tool_call_update",
      toolCallId: pending.toolCallId,
      status: allowed ? "in_progress" : "failed",
    });

    stream = allowed ? await deps.approve(pending) : await deps.decline(pending);
  }

  throw new Error(`turn exceeded ${MAX_APPROVALS} approval round-trips`);
}

/**
 * A stored message, as the `session/update` notifications that redraw it.
 *
 * `session/load` replays a conversation by re-emitting the updates that built
 * it, so this is the same vocabulary the live turn uses — a replayed thread and
 * a fresh one go through identical code in the viewer.
 *
 * Parts we cannot render are skipped rather than guessed at: a half-drawn tool
 * card is worse than an absent one.
 */
export function* replayUpdates(message: {
  role: string;
  content?: { parts?: any[] };
}): Generator<Record<string, unknown>> {
  const speaking =
    message.role === "user" ? "user_message_chunk" : "agent_message_chunk";

  for (const part of message.content?.parts ?? []) {
    if (part?.type === "text" && part.text) {
      yield { sessionUpdate: speaking, content: { type: "text", text: part.text } };
      continue;
    }

    // Tool calls are stored as an invocation part carrying both the arguments
    // and, once it finished, the result — so one stored part becomes the two
    // updates that a live call would have produced.
    const call = part?.type === "tool-invocation" ? part.toolInvocation : undefined;
    if (!call?.toolCallId) continue;

    yield {
      sessionUpdate: "tool_call",
      toolCallId: call.toolCallId,
      title: call.toolName,
      kind: toolKind(call.toolName ?? ""),
      status: call.state === "result" ? "completed" : "failed",
      rawInput: call.args ?? {},
    };
    if (call.state === "result") {
      yield {
        sessionUpdate: "tool_call_update",
        toolCallId: call.toolCallId,
        status: "completed",
        content: [
          { type: "content", content: { type: "text", text: renderResult(call.result) } },
        ],
      };
    }
  }
}

/** The permission options offered for an approval-gated tool. */
export function permissionOptions(): acp.PermissionOption[] {
  return [
    { optionId: "allow", name: "Allow", kind: "allow_once" },
    { optionId: "reject", name: "Reject", kind: "reject_once" },
  ];
}

/** The prompt's text, flattened. Non-text blocks are named so nothing vanishes silently. */
export function promptText(blocks: acp.ContentBlock[] | undefined): string {
  return (blocks ?? [])
    .map((block) => {
      if (block.type === "text") return block.text;
      if (block.type === "resource_link") return `@${block.uri}`;
      if (block.type === "resource" && "text" in block.resource) {
        return `${block.resource.uri}\n${block.resource.text}`;
      }
      return `[${block.type}]`;
    })
    .join("\n")
    .trim();
}

export const SESSION_UPDATE = methods.client.session.update;
export const REQUEST_PERMISSION = methods.client.session.requestPermission;
