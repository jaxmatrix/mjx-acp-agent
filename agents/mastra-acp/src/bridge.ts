/**
 * Mastra's stream, rendered as ACP `session/update` notifications.
 *
 * This is the only non-trivial piece of the harness: everything else is a
 * handler that returns a value, but a prompt turn is a stream of Mastra chunks
 * that has to become a stream of protocol notifications while the request is
 * still in flight. The mapping table is the contract, so it lives in one place.
 */
import type * as acp from "@agentclientprotocol/sdk";
import { methods } from "@agentclientprotocol/sdk";
import type { StopReason } from "@agentclientprotocol/sdk";

/** Just enough of a Mastra chunk to route it; the payloads are checked per case. */
type Chunk = { type: string; payload?: Record<string, unknown> };

/** What we need from the ACP side to emit an update. Kept narrow so this is testable. */
export interface UpdateSink {
  sessionId: string;
  notify(update: Record<string, unknown>): Promise<void>;
}

/**
 * Mastra names tools freely; ACP wants one of a fixed set of kinds, which is
 * what picks the icon on the tool-call card. A substring match is a guess, but a
 * wrong icon is cosmetic and the alternative is making every tool declare it.
 */
export function toolKind(name: string): string {
  const n = name.toLowerCase();
  if (/(^|_)(read|cat|view|open)/.test(n)) return "read";
  if (/(write|edit|patch|replace|create)/.test(n)) return "edit";
  if (/(delete|remove|rm)/.test(n)) return "delete";
  if (/(move|rename)/.test(n)) return "move";
  if (/(search|grep|find|glob)/.test(n)) return "search";
  if (/(run|exec|bash|shell|command|terminal|test)/.test(n)) return "execute";
  if (/(fetch|http|url|web)/.test(n)) return "fetch";
  if (/(think|plan|reason)/.test(n)) return "think";
  return "other";
}

/** Mastra's finish reasons, in ACP's vocabulary. */
function stopReason(reason: unknown): StopReason {
  switch (reason) {
    case "stop":
    case "tool-calls":
      return "end_turn";
    case "length":
      return "max_tokens";
    case "content-filter":
      return "refusal";
    default:
      return "end_turn";
  }
}

/**
 * Drains a Mastra `fullStream`, emitting `session/update` as it goes, and
 * returns the turn's stop reason.
 *
 * Chunk types not listed here are deliberately dropped rather than forwarded:
 * `start`/`step-start`/`text-start` and friends carry no information the viewer
 * renders, and an unrecognised `sessionUpdate` kind is worse than silence.
 */
export async function pumpStream(
  stream: AsyncIterable<Chunk>,
  sink: UpdateSink,
): Promise<StopReason> {
  let reason: StopReason = "end_turn";

  for await (const chunk of stream) {
    const p = (chunk.payload ?? {}) as Record<string, any>;

    switch (chunk.type) {
      case "text-delta":
        if (p.text) {
          await sink.notify({
            sessionUpdate: "agent_message_chunk",
            content: { type: "text", text: p.text },
          });
        }
        break;

      case "reasoning-delta":
        if (p.text) {
          await sink.notify({
            sessionUpdate: "agent_thought_chunk",
            content: { type: "text", text: p.text },
          });
        }
        break;

      case "tool-call":
        await sink.notify({
          sessionUpdate: "tool_call",
          toolCallId: p.toolCallId,
          title: p.toolName,
          kind: toolKind(p.toolName ?? ""),
          status: "in_progress",
          rawInput: p.args ?? {},
        });
        break;

      case "tool-result":
        await sink.notify({
          sessionUpdate: "tool_call_update",
          toolCallId: p.toolCallId,
          status: p.isError ? "failed" : "completed",
          content: [
            {
              type: "content",
              content: { type: "text", text: renderResult(p.result) },
            },
          ],
          rawOutput: { result: p.result ?? null },
        });
        break;

      case "finish":
        reason = stopReason(p.stepResult?.reason);
        break;

      case "error":
        throw p.error instanceof Error ? p.error : new Error(String(p.error));
    }
  }

  return reason;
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
