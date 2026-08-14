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
import { RequestContext } from "@mastra/core/request-context";
import {
  REQUEST_PERMISSION,
  SESSION_UPDATE,
  type PendingApproval,
  permissionOptions,
  promptText,
  replayUpdates,
  runTurn,
} from "./bridge.ts";
import { agent, flushTracing, memory } from "./mastra.ts";
import { log } from "./stdio.ts";
import { ACP_CONTEXT_KEY, type AcpHandle } from "./tools.ts";

/** Sessions are threads; the directory they belong to is the memory resource. */
const sessionCwd = new Map<string, string>();

/** In-flight turns, so `session/cancel` has something to cancel. */
const running = new Map<string, AbortController>();

/**
 * What the client said it could do. The relay adds `fs` and `terminal` to every
 * `initialize` on the way past, because it answers those itself — but an agent
 * that assumes so would hang against a client that does not.
 */
let can = { readFile: false, writeFile: false, terminal: false };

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

    .onRequest(methods.agent.initialize, (ctx) => {
      const client = ctx.params.clientCapabilities ?? {};
      can = {
        readFile: Boolean(client.fs?.readTextFile),
        writeFile: Boolean(client.fs?.writeTextFile),
        terminal: Boolean(client.terminal),
      };
      log(`initialize: client can ${JSON.stringify(can)}`);

      return {
        protocolVersion: PROTOCOL_VERSION,
        agentInfo: { name: "mjx-mastra-acp", version: "0.1.0" },
        agentCapabilities: {
          loadSession: true,
          promptCapabilities: { embeddedContext: true },
          // Only what is implemented below. The viewer reads this to decide
          // which History buttons exist, so listing `fork` or `resume` here
          // would render a button that answers "method not found".
          // Members are objects, not booleans — `list: true` is not the same
          // thing and is silently ignored.
          sessionCapabilities: { list: {}, delete: {} },
        },
        // No credentials of our own: the model key comes from the environment
        // the server was started in, so there is nothing to prompt for.
        authMethods: [],
      };
    })

    .onRequest(methods.agent.session.new, async (ctx) => {
      const cwd = ctx.params.cwd;
      const thread = await memory.createThread({ resourceId: cwd });
      sessionCwd.set(thread.id, cwd);
      log(`session/new ${thread.id} in ${cwd}`);
      return { sessionId: thread.id };
    })

    .onRequest(methods.agent.session.list, async (ctx) => {
      // Scoped to the directory asked about — an agent's history spans every
      // project it has been used in, and the useful answer is this one's.
      const resourceId = ctx.params.cwd ?? undefined;
      const { threads } = await memory.listThreads({
        filter: resourceId ? { resourceId } : undefined,
        orderBy: { field: "updatedAt", direction: "DESC" },
        perPage: false,
      });

      return {
        sessions: threads.map((thread) => ({
          sessionId: thread.id,
          cwd: thread.resourceId,
          title: thread.title ?? null,
          updatedAt: thread.updatedAt?.toISOString() ?? null,
        })),
      };
    })

    .onRequest(methods.agent.session.load, async (ctx) => {
      const { sessionId, cwd } = ctx.params;
      // A session belongs to the directory it was started in. Loading one from
      // elsewhere is refused rather than silently answered against the wrong
      // workspace, which is what `-32002` means to the viewer.
      const thread = await memory.getThreadById({ threadId: sessionId });
      if (!thread) {
        throw new acp.RequestError(-32002, `no session ${sessionId}`);
      }
      if (thread.resourceId !== cwd) {
        throw new acp.RequestError(
          -32002,
          `session ${sessionId} belongs to ${thread.resourceId}`,
        );
      }
      sessionCwd.set(sessionId, thread.resourceId);

      const { messages } = await memory.recall({ threadId: sessionId, perPage: false });
      // These land *during* this request, before its response. Both thread
      // models empty the session before the call goes out and refill from what
      // arrives — replying first and replaying after would double the thread.
      for (const message of messages) {
        for (const update of replayUpdates(message)) {
          await ctx.client.notify(SESSION_UPDATE, { sessionId, update } as never);
        }
      }
      log(`session/load ${sessionId} replayed ${messages.length} messages`);
      return {};
    })

    .onRequest(methods.agent.session.delete, async (ctx) => {
      await memory.deleteThread(ctx.params.sessionId);
      sessionCwd.delete(ctx.params.sessionId);
      return {};
    })

    .onRequest(methods.agent.session.prompt, async (ctx) => {
      const { sessionId } = ctx.params;
      const cwd = cwdOf(sessionId);

      const abort = new AbortController();
      running.set(sessionId, abort);
      // A dropped connection should stop the model too, not just the request.
      ctx.signal.addEventListener("abort", () => abort.abort(), { once: true });

      const handle: AcpHandle = { sessionId, client: ctx.client, can };
      const requestContext = new RequestContext([[ACP_CONTEXT_KEY, handle]]);
      const shared = {
        memory: { thread: sessionId, resource: cwd },
        requestContext,
        abortSignal: abort.signal,
      };

      try {
        const first = await agent.stream(promptText(ctx.params.prompt), shared);

        const stopReason = await runTurn(first.fullStream, {
          sessionId,
          notify: (update) =>
            ctx.client.notify(SESSION_UPDATE, { sessionId, update } as never),

          ask: async (pending) => {
            const res = await ctx.client.request(REQUEST_PERMISSION, {
              sessionId,
              toolCall: {
                toolCallId: pending.toolCallId,
                title: pending.toolName,
                rawInput: pending.args,
              },
              options: permissionOptions(),
            });
            // "cancelled" means the user closed the prompt rather than choosing;
            // treat anything that is not an explicit allow as a refusal.
            return (
              res.outcome?.outcome === "selected" &&
              res.outcome.optionId === "allow"
            );
          },

          approve: async (pending: PendingApproval) =>
            (await agent.approveToolCall({ ...shared, runId: first.runId, toolCallId: pending.toolCallId }))
              .fullStream,

          decline: async (pending: PendingApproval) =>
            (await agent.declineToolCall({
              ...shared,
              runId: first.runId,
              toolCallId: pending.toolCallId,
              reason: "The user declined this action.",
            })).fullStream,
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
        // Bounds trace loss to at most the turn in flight when the tab closes.
        await flushTracing();
      }
    })

    .onNotification(methods.agent.session.cancel, (ctx) => {
      running.get(ctx.params.sessionId)?.abort();
    });
}
