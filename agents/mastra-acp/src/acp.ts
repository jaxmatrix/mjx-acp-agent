/**
 * The ACP surface: which protocol methods this agent answers, and how.
 *
 * Only `initialize`, `session/new` and `session/prompt` are mandatory. Anything
 * else an agent implements it also has to *announce* in `initialize`, because
 * that is what the viewer reads to decide which buttons to render — so the
 * capability object below and the handlers registered here have to stay in step.
 */
import * as acp from "@agentclientprotocol/sdk";
import { PROTOCOL_VERSION, methods } from "@agentclientprotocol/sdk";
import { agent, memory } from "./mastra.ts";
import { SESSION_UPDATE, promptText, pumpStream } from "./bridge.ts";
import { log } from "./stdio.ts";

/** Sessions are threads; the directory they belong to is the memory resource. */
const sessionCwd = new Map<string, string>();

/** In-flight turns, so `session/cancel` has something to cancel. */
const running = new Map<string, AbortController>();

function cwdOf(sessionId: string): string {
  const cwd = sessionCwd.get(sessionId);
  if (!cwd) {
    throw acp.RequestError.invalidParams(`unknown session ${sessionId}`);
  }
  return cwd;
}

export function buildAgentApp(): acp.AgentApp {
  return acp
    .agent({ name: "mjx-mastra-acp" })

    .onRequest(methods.agent.initialize, () => ({
      protocolVersion: PROTOCOL_VERSION,
      agentInfo: { name: "mjx-mastra-acp", version: "0.1.0" },
      agentCapabilities: {
        // Advertise only what is implemented below. `loadSession` and the
        // `sessionCapabilities` members arrive with the history commit.
        loadSession: false,
        promptCapabilities: { embeddedContext: true },
      },
      // No credentials of our own: the model key comes from the environment the
      // server was started in, so there is nothing for the viewer to prompt for.
      authMethods: [],
    }))

    .onRequest(methods.agent.session.new, async (ctx) => {
      const cwd = ctx.params.cwd;
      const thread = await memory.createThread({ resourceId: cwd });
      sessionCwd.set(thread.id, cwd);
      log(`session/new ${thread.id} in ${cwd}`);
      return { sessionId: thread.id };
    })

    .onRequest(methods.agent.session.prompt, async (ctx) => {
      const { sessionId } = ctx.params;
      const cwd = cwdOf(sessionId);

      const abort = new AbortController();
      running.set(sessionId, abort);
      // A dropped connection should stop the model too, not just the request.
      ctx.signal.addEventListener("abort", () => abort.abort(), { once: true });

      try {
        const stream = await agent.stream(promptText(ctx.params.prompt), {
          memory: { thread: sessionId, resource: cwd },
          abortSignal: abort.signal,
        });

        const stopReason = await pumpStream(stream.fullStream, {
          sessionId,
          notify: (update) =>
            ctx.client.notify(SESSION_UPDATE, { sessionId, update } as never),
        });

        return { stopReason: abort.signal.aborted ? "cancelled" : stopReason };
      } catch (error) {
        if (abort.signal.aborted) return { stopReason: "cancelled" };
        // The default JSON-RPC rendering of a thrown error is a bare "Internal
        // error", which in the browser looks identical whether the model key is
        // missing, the model id is wrong, or a tool threw. Put the real text
        // where both the user and the log can see it.
        const detail = error instanceof Error ? error.message : String(error);
        log(`session/prompt failed: ${detail}`);
        if (error instanceof Error && error.stack) log(error.stack);
        throw acp.RequestError.internalError({ details: detail }, detail);
      } finally {
        running.delete(sessionId);
      }
    })

    .onNotification(methods.agent.session.cancel, (ctx) => {
      running.get(ctx.params.sessionId)?.abort();
    });
}
