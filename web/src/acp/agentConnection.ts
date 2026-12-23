/**
 * Drives one connection: handshake, session, prompts, and the update stream.
 *
 * The whole ACP surface the UI touches lives here, so the React layer only ever
 * sees a `Thread` and a few callbacks.
 */

import * as acp from "@agentclientprotocol/sdk";
import type { ContentBlock } from "@agentclientprotocol/sdk";
import type { TurnReceipt, TurnRuntime } from "./turnRuntime";
import { createWebSocketStream } from "@agentclientprotocol/sdk/experimental/ws-client";

import {
  agentCapabilitiesOf,
  authMethodsOf,
  noCapabilities,
  type AgentCapabilities,
  type AuthMethod,
} from "./capabilities";
import {
  decodeChunk,
  encodeChunk,
  ext,
  websocketUrl,
  type ConnectOptions,
} from "./connection";
import { botPins } from "./resume";
import { restoreBot } from "./botRevision";
import { withSkills, type LessonPin, type SkillLock } from "./skills";
import { threadFromReplay } from "./replay";
import {
  addTerminal,
  appendTerminalOutput,
  setTerminalExit,
  type Terminals,
} from "./terminals";
import {
  appendUserPrompt,
  applyUpdate,
  attachElicitation,
  attachPermission,
  cancelPendingElicitations,
  clearPermission,
  completeElicitation,
  settleElicitation,
} from "./thread";
import {
  emptyThread,
  type AgentInfo,
  type AuthAttemptResult,
  type AuthProgress,
  type AuthState,
  type ElicitationAnswer,
  type ElicitationMode,
  type ElicitationState,
  type InspectorEntry,
  type SessionConfigOption,
  type SessionInfo,
  type SessionMode,
  type StopReason,
  type Thread,
} from "./types";

/** What the UI subscribes to. */
export interface ConnectionEvents {
  /** A new thread state, for the conversation it belongs to. */
  thread(sessionId: string, next: Thread): void;
  /** New terminal state, for every terminal on this connection. */
  terminals(next: Terminals): void;
  /** Which agent the server connected us to. */
  agentInfo(info: AgentInfo): void;
  /** What the agent said it can do, once the handshake has answered. */
  capabilities(capabilities: AgentCapabilities): void;
  /** How this connection stands on authenticating its agent. */
  auth(state: AuthState): void;
  /** Which session is being replayed by `session/load`, if one is. */
  replaying(sessionId?: string): void;
  /** A conversation this connection now has a thread for. */
  sessionOpened(sessionId: string): void;
  /** A conversation the agent no longer has — deleted, or closed. */
  sessionClosed(sessionId: string): void;
  /** A frame for the inspector. */
  frame(entry: Omit<InspectorEntry, "seq" | "at">): void;
  /** Connection lifecycle. */
  status(status: ConnectionStatus): void;
}

/**
 * Which conversations this tab has open, across a reload.
 *
 * An interface rather than the storage itself, because nothing under `acp/`
 * should know about `sessionStorage` — and because a session that is never
 * remembered still works, it just comes back to the connection's original
 * conversation.
 *
 * A set rather than one id: the relay answers a repeat `session/new` with the
 * conversation the connection started with, and has no way to know which others
 * were open beside it. Only the tab knows, so only the tab can say.
 */
export interface OpenSessions {
  get(): string[];
  add(sessionId: string): void;
  remove(sessionId: string): void;
}

/**
 * A session to act on: the listing it came from, or a bare id.
 *
 * Taking the whole listing is what keeps a load from being sent with the wrong
 * directory. An agent's history spans every project it has been used in, and
 * ACP refuses a load, resume or fork whose `cwd` is not the session's own — so
 * the directory has to travel with the id rather than be assumed from the
 * connection. A bare string means "the conversation this connection started",
 * which is the only one whose directory is ours to assume.
 */
export type TargetSession = string | { sessionId: string; cwd?: string };

/** Where the connection is in its lifecycle. */
export type ConnectionStatus =
  | { state: "connecting" }
  // No session id: a connection carries however many conversations the viewer
  // has open on it, and naming one of them here would name the wrong one.
  | { state: "ready" }
  // The agent works, and will do nothing until it is authenticated. Distinct
  // from `failed`, which is what this used to be reported as: nothing is
  // broken, and there is something the user can do about it.
  | { state: "needsAuth" }
  | { state: "failed"; message: string }
  /** Another tab attached to this agent, and this socket is being closed. */
  | { state: "takenOver" }
  /** The socket dropped; a backoff reconnect is in flight. */
  | { state: "reconnecting"; attempt: number }
  | { state: "closed" };

export interface BotRun {
  lesson?: LessonPin;
  binding?: string;
  id: string;
  revision: number;
  definition: {
    name: string;
    mode: "default" | "append" | "override";
    instructions: string;
    skills?: SkillLock;
  };
}

/** A live connection to one agent. */
export class AgentConnection {
  readonly #botRuns = new Map<string, BotRun>();
  readonly #unresolvedPins = new Set<string>();
  #pins?: ReturnType<typeof botPins>;

  async #restorePin(sessionId: string): Promise<void> {
    if (!this.#resumed || this.#botRuns.has(sessionId)) return;
    const raw = this.#pins?.get(sessionId);
    if (raw === undefined) {
      if (this.#unresolvedPins.has(sessionId)) throw new Error("Missing bot revision reference");
      return;
    }
    const run = await restoreBot(raw);
    this.#validatePrompt(run.definition);
    await withSkills(run.definition, run.binding, run.lesson, true);
    if (this.#pins?.get(sessionId) !== raw) throw new Error("Bot binding changed");
    this.#unresolvedPins.delete(sessionId);
    this.#botRuns.set(sessionId, run);
  }

  botRun(sessionId: string): BotRun | undefined {
    return this.#botRuns.get(sessionId);
  }

  async startBot(run: BotRun): Promise<string> {
    const pinned = structuredClone(run);
    this.#validatePrompt(pinned.definition);
    const id = await this.newSession(await withSkills(pinned.definition, pinned.binding, pinned.lesson));
    if (!id) throw new Error("Bot session did not open");
    this.#botRuns.set(id, pinned);
    if (pinned.binding) this.#pins?.set(id, { binding: pinned.binding, id: pinned.id, revision: pinned.revision, lesson: pinned.lesson });
    return id;
  }
  #connection?: acp.ClientConnection;
  #agent?: acp.ClientContext;
  /**
   * The conversation this connection started with.
   *
   * Not "the one on screen" — that is the viewer's business, and it may have
   * several of these open at once. This is only the session `session/new`
   * answered with, which is the one whose directory is ours to assume and the
   * one a question with no session of its own is shown against.
   */
  #anchor?: string;
  /**
   * A thread per conversation.
   *
   * The server has held one of these per session all along — `SessionStore` is
   * keyed by session id — and this is the browser catching up. Updates are
   * folded into the thread they name rather than into "the current one", so a
   * conversation the user is not looking at keeps running rather than going
   * quiet until they look back.
   */
  #threads = new Map<string, Thread>();
  /**
   * Every terminal the server has started for this agent.
   *
   * On the connection rather than in a thread, because that is where one
   * belongs: see `acp/terminals.ts`.
   */
  #terminals: Terminals = {};
  #events: ConnectionEvents;
  /** Resolvers for permission prompts the user hasn't answered yet. */
  #pendingPermissions = new Map<
    string | number,
    { sessionId: string; toolCallId: string; resolve: (optionId: string | null) => void }
  >();
  /**
   * Resolvers for elicitations the user hasn't answered yet, keyed by request id.
   *
   * The request id and not the thread entry, because that is the one identity
   * the replayed copy of a question and the re-asked one share.
   *
   * The session travels alongside because an elicitation need not have one: the
   * scope is a union, and its other arm is a question asked before any session
   * exists. Only a session-scoped one belongs to a turn, and so only one of
   * those is given up when a turn ends.
   */
  #pendingElicitations = new Map<
    string,
    { sessionId?: string; resolve: (response: acp.CreateElicitationResponse) => void }
  >();
  /** Whether this socket rejoined an agent that was already running. */
  #resumed = false;
  /**
   * Set when another tab took this connection over.
   *
   * The socket closes straight afterwards, and the close handler must not
   * overwrite the explanation with a bare "closed".
   */
  #takenOver = false;
  /** What the agent said it can do, from the `initialize` response. */
  #capabilities: AgentCapabilities = noCapabilities();
  /** How the agent will accept being authenticated, from the same response. */
  #authMethods: AuthMethod[] = [];
  /**
   * How this connection stands on authenticating, as the server sees it.
   *
   * The server's view rather than one assembled here: it is the side that knows
   * which provider would take each method and what is missing, and it is the
   * side that must not send a value.
   */
  #auth?: AuthState;
  /** Where the session on screen is remembered across a reload. */
  #memory?: OpenSessions;
  /**
   * The directory this connection was opened for.
   *
   * Only a fallback. A session belongs to the directory it was *started* in,
   * which for anything out of `session/list` is that session's own `cwd` — an
   * agent's history spans every project it has been used in, and the protocol
   * refuses a load whose `cwd` is not the session's.
   */
  #cwd = "";

  readonly #runtime?: TurnRuntime;
  readonly #compactions = new Map<string, Set<string>>();
  readonly #reviews = new Map<string, string>();

  // Object identity prevents a late receipt from surviving disable/re-enable.
  readonly #receipts = new Map<string, { latest: TurnReceipt | null }>();

  turnReceipt(sessionId: string) {
    return this.#receipts.get(sessionId)?.latest;
  }

  setTurnReceipts(sessionId: string, enabled: boolean): void {
    if (!this.#runtime || !this.#threads.has(sessionId)) return;
    if (enabled) this.#receipts.set(sessionId, { latest: null });
    else this.#receipts.delete(sessionId);
    this.#update(sessionId, thread => ({ ...thread }));
  }

  checkpointRevision(sessionId: string) {
    return this.#runtime?.checkpointRevision?.(sessionId);
  }

  setCheckpoint(sessionId: string, pin?: { binding: string; revision: number }): void {
    if (!this.#runtime?.setCheckpoint || !this.#threads.has(sessionId)) return;
    this.#preparing.get(sessionId)?.abort();
    this.#runtime.setCheckpoint(sessionId, pin);
    this.#update(sessionId, thread => ({ ...thread }));
  }

  reviewId(sessionId: string): string | undefined {
    return this.#reviews.get(sessionId);
  }
  readonly #loadingHistory = new Set<string>();

  needsReview(sessionId: string): boolean {
    return this.#reviews.has(sessionId);
  }

  continueWithoutMemory(sessionId: string): void {
    this.#preparing.get(sessionId)?.abort();
    this.#runtime?.setCheckpoint?.(sessionId);
    this.#pins?.setReview(sessionId);
    if (this.#reviews.delete(sessionId) && this.#threads.has(sessionId)) {
      this.#update(sessionId, (thread) => thread);
    }
  }
  readonly #preparing = new Map<string, AbortController>();

  #abortPreparations(): void {
    this.#receipts.clear();
    this.#runtime?.clearCheckpoints?.();
    for (const controller of this.#preparing.values()) controller.abort();
  }

  constructor(events: ConnectionEvents, memory?: OpenSessions, runtime?: TurnRuntime) {
    this.#runtime = runtime;
    this.#events = events;
    this.#memory = memory;
  }

  /** The conversation this connection started with. */
  get anchor(): string | undefined {
    return this.#anchor;
  }

  /** How this connection stands on authenticating its agent. */
  get auth(): AuthState | undefined {
    return this.#auth;
  }

  /** What the agent advertised in `initialize`, whether or not it has refused. */
  get authMethods(): AuthMethod[] {
    return this.#authMethods;
  }

  /** Every conversation open on this connection. */
  get sessions(): string[] {
    return [...this.#threads.keys()];
  }

  /** One conversation's thread, empty if this connection has no such session. */
  thread(sessionId: string): Thread {
    return this.#threads.get(sessionId) ?? emptyThread();
  }

  /** The terminals running on this connection. */
  get terminals(): Terminals {
    return this.#terminals;
  }

  /** What the connected agent supports. */
  get capabilities(): AgentCapabilities {
    return this.#capabilities;
  }

  /**
   * Opens the connection, handshakes, and creates a session.
   *
   * `openStream` exists so the tests can put a real ACP agent on the other end
   * without a socket. The default is the only one the app uses.
   */
  async connect(
    options: ConnectOptions,
    openStream: (options: ConnectOptions) => acp.Stream = (o) =>
      createWebSocketStream(websocketUrl(o)),
  ): Promise<void> {
    this.#events.status({ state: "connecting" });
    this.#cwd = options.cwd ?? "";

    const stream = openStream(options);
    const app = acp
      .client({ name: "mjx-acp-viewer" })
      .onNotification(acp.methods.client.session.update, (ctx) => {
        this.#record(ctx.params, acp.methods.client.session.update);
        const { sessionId, update } = ctx.params;
        if (!this.#loadingHistory.has(sessionId) &&
            (update.sessionUpdate === "tool_call" || update.sessionUpdate === "tool_call_update")) {
          if (update.status === "completed" || update.status === "failed") {
            this.#runtime?.observe?.(sessionId, update.status === "completed" ? "tool_completed" : "tool_failed", update.toolCallId);
          }
        }
        if (this.#runtime && update.sessionUpdate === "compaction_update" && update.status === "completed") {
          const seen = this.#compactions.get(sessionId) ?? new Set<string>();
          if (!seen.has(update.compactionId) && !this.#loadingHistory.has(sessionId)) {
            this.#runtime.observe?.(sessionId, "compaction_completed", update.compactionId);
            this.#reviews.set(sessionId, update.compactionId);
            this.#pins?.setReview(sessionId, update.compactionId);
          }
          seen.add(update.compactionId);
          this.#compactions.set(sessionId, seen);
        }
        // Into the thread this update names. One connection carries several
        // conversations — a fork leaves the original running, and the viewer
        // keeps more than one open deliberately — and each of them is somewhere
        // on screen, so none of this is ours to drop.
        this.#update(ctx.params.sessionId, (thread) => applyUpdate(thread, ctx.params));
      })
      .onRequest(acp.methods.client.session.requestPermission, (ctx) =>
        this.#requestPermission(ctx.params, ctx.requestId),
      )
      .onRequest(acp.methods.client.elicitation.create, (ctx) =>
        // `ctx.requestId` is the JSON-RPC id, not anything in the params. It is
        // the one identity this question shares with the copy of it the server
        // folded into the thread, which is what lets a reload show one form.
        //
        // A null id means a notification, which this is not — but the SDK types
        // it as possible, and a question we could never answer is one to decline
        // rather than to put in front of someone.
        ctx.requestId == null
          ? { action: "decline" }
          : this.#createElicitation(ctx.params, ctx.requestId),
      )
      .onNotification(acp.methods.client.elicitation.complete, (ctx) => {
        this.#record(ctx.params, acp.methods.client.elicitation.complete);
        this.#completeElicitation(ctx.params.elicitationId);
      });

    this.#registerExtensions(app);

    try {
      const connection = app.connect(stream);
      this.#connection = connection;
      this.#agent = connection.agent;

      connection.closed
        .finally(() => {
          if (this.#connection === connection) this.#abortPreparations();
        })
        .then(() => {
          // A socket that was taken over has already been explained. Saying
          // "closed" now would replace the reason with the symptom.
          if (!this.#takenOver) this.#events.status({ state: "closed" });
        })
        .catch((error: unknown) => {
          if (this.#takenOver) return;
          this.#events.status({ state: "failed", message: describe(error) });
        });

      // The browser declares only what it can actually do. The server merges in
      // `fs` and `terminal` on the way past, because those live on its side.
      //
      // `configOptions.boolean` is declared because the sidebar renders a
      // toggle for one. Selects need no such opt-in, so this is the only part
      // of the config-option surface that has to be announced.
      //
      // `elicitation` is declared *here* rather than merged in by the server,
      // even though every other client capability the agent gets is the
      // server's. An elicitation needs a human, and the human is on this side
      // of the socket — so it is not a server-provided capability and the
      // relay has no business answering one.
      //
      // Both values are `{}` and not `true`: the schema types these as objects
      // (`ElicitationFormCapabilities`) with a lenient deserializer, so `true`
      // reads as "absent" on the agent's side and silently disables the whole
      // feature.
      const initialized = await connection.agent.request(acp.methods.agent.initialize, {
        protocolVersion: acp.PROTOCOL_VERSION,
        clientCapabilities: {
          session: { configOptions: { boolean: {} }, ...(this.#runtime ? { compaction: {} } : {}) },
          elicitation: { form: {}, url: {} },
        },
        clientInfo: { name: "mjx-acp-viewer", version: "0.1.0" },
      });

      // Which session methods the UI may offer. Read here rather than thrown
      // away, because it varies enormously between agents and a client that
      // guesses calls methods the agent never claimed.
      this.#capabilities = agentCapabilitiesOf(initialized);
      this.#events.capabilities(this.#capabilities);

      // What the agent will accept, read here rather than dropped. It is the
      // difference between a panel that says which variable to set and a
      // stringified JSON-RPC error.
      this.#authMethods = authMethodsOf(initialized);

      // Read before anything writes it: `#openSession` below records the
      // session this connection came back with, which would otherwise be mixed
      // in with the ones the tab actually had open.
      const remembered = this.#memory?.get() ?? [];

      // Exactly one, however many conversations this browser is restoring. The
      // relay answers the *first* `session/new` of an attachment from its
      // recording and lets every later one reach the agent — so asking once per
      // remembered conversation would leave a real, empty session behind for
      // each of them on every reload.
      let session;
      try {
        session = await connection.agent.request(acp.methods.agent.session.new, {
          cwd: options.cwd ?? "",
          mcpServers: [],
        });
      } catch (error) {
        // An agent that wants authenticating is not a broken agent. Stop here
        // rather than throwing: the connection is live, the server has told us
        // what it offered, and the user has something to do about it.
        const state = authStateOf(error);
        if (!state) throw error;
        this.#auth = state;
        this.#events.auth(state);
        this.#events.status({ state: "needsAuth" });
        return;
      }

      this.#anchor = session.sessionId;
      this.#openSession(session.sessionId);
      this.#applySessionState(session.sessionId, session);

      // On a resumed connection neither of those requests reached the agent:
      // the server answered both from what the agent said the first time, so
      // this is the same session it was already running. What it has been doing
      // since is in the thread the server folded.
      if (this.#resumed) {
        await this.#restore(connection.agent, session.sessionId, remembered);
      }

      this.#events.status({ state: "ready" });
    } catch (error) {
      this.#events.status({ state: "failed", message: describe(error) });
      throw error;
    }
  }

  /**
   * Takes the conversation back from the server after a reload.
   *
   * The thread is **replaced**, not merged. The server's copy is the whole
   * conversation, folded from the same stream this side would have folded, so
   * anything already here is a duplicate of part of it.
   *
   * A failure is survivable: the connection is real and the agent is running,
   * so an empty timeline is a worse page rather than a broken one, and saying
   * so beats refusing to connect.
   */
  async #replay(agent: acp.ClientContext, sessionId: string): Promise<boolean> {
    try {
      const replayed: unknown = await agent.request(ext.sessionReplay, { sessionId });
      const thread = threadFromReplay(replayed);
      if (thread) this.#update(sessionId, () => thread);
      return thread !== null;
    } catch (error) {
      this.#events.frame({
        direction: "agentToClient",
        method: ext.sessionReplay,
        intercepted: true,
        line: `could not replay the thread: ${describe(error)}`,
      });
      return false;
    }
  }

  /**
   * Takes back every conversation this tab had open before the reload.
   *
   * One of them is the session the connection started with, and `recorded` —
   * the id the relay answered `session/new` with from its recording — is it.
   * The rest were opened from the history or started since, and the relay has
   * no way to know about them: it answers the handshake the same either way. So
   * the tab remembers, and what it remembers is what comes back.
   *
   * One `session/new` has already been sent, and only one may be: the relay
   * answers the first of an attachment from its recording and lets every later
   * one through to the agent, so asking again per remembered conversation would
   * leave a real, empty session behind for each of them on every reload. These
   * come back by replay alone.
   *
   * A remembered session the server has no thread for has been deleted, or
   * belongs to a connection that has since been reaped. It is dropped and the
   * others are unaffected — one conversation going missing is no reason to lose
   * the rest.
   */
  async #restore(
    agent: acp.ClientContext,
    recorded: string,
    remembered: string[],
  ): Promise<void> {
    await this.#replay(agent, recorded);

    for (const sessionId of remembered) {
      if (sessionId === recorded) continue;
      try {
        await this.#restorePin(sessionId);
      } catch {
        // Keep the live agent attached; require resolution before any new turn.
        this.#unresolvedPins.add(sessionId);
      }
      this.#openSession(sessionId);
      if (await this.#replay(agent, sessionId)) continue;
      this.#forget(sessionId);
    }
  }

  /**
   * Authenticates with one of the methods the agent advertised.
   *
   * A method id and nothing else crosses the socket. Whatever the credential
   * is, the server already has it — that is the arrangement, and it is what
   * keeps a viewer with no authentication of its own from being a way to hand
   * one over.
   *
   * The result may be `authenticated: false` and still be going well: a
   * terminal login is answered as soon as its terminal exists, because it is
   * waiting for keystrokes this answer unlocks. `_mjx/auth/progress` carries
   * the outcome.
   */
  async authenticate(methodId: string): Promise<AuthAttemptResult> {
    if (!this.#agent) {
      return { authenticated: false, message: "Not connected." };
    }
    const result = (await this.#agent.request(ext.authAttempt, {
      methodId,
    })) as AuthAttemptResult;
    if (result.terminalId) this.#markInteractive(result.terminalId);
    return result;
  }

  /** Asks the server how this connection stands, after attaching to one. */
  async refreshAuth(): Promise<AuthState | undefined> {
    if (!this.#agent) return undefined;
    const state = (await this.#agent.request(ext.authState, {})) as AuthState;
    this.#auth = state;
    this.#events.auth(state);
    return state;
  }

  /**
   * Sends keystrokes to a login terminal.
   *
   * Refused by the server on any terminal it did not open for a login. The
   * check here is so the UI does not offer what would be refused; the one that
   * matters is on the far side, where the terminal actually is.
   */
  async sendTerminalInput(terminalId: string, bytes: Uint8Array): Promise<void> {
    if (!this.#agent) return;
    await this.#agent.request(ext.terminalInput, {
      terminalId,
      bytes: encodeChunk(bytes),
    });
  }

  /** Tells the server how large a terminal is being shown. */
  async resizeTerminal(terminalId: string, rows: number, cols: number): Promise<void> {
    if (!this.#agent) return;
    await this.#agent.request(ext.terminalResize, { terminalId, rows, cols });
  }

  /** Lists the conversations the agent knows about. */
  async listSessions(cursor?: string): Promise<{ sessions: SessionInfo[]; nextCursor?: string }> {
    if (!this.#agent) return { sessions: [] };
    const response = await this.#agent.request(acp.methods.agent.session.list, {
      ...(cursor ? { cursor } : {}),
    });
    return {
      sessions: (response.sessions ?? []) as SessionInfo[],
      ...(response.nextCursor ? { nextCursor: response.nextCursor } : {}),
    };
  }

  /**
   * Opens a past conversation, and returns the id it is now under.
   *
   * `session/load` streams the whole history back as `session/update`
   * notifications, and those arrive *during* this call — the response is not
   * the start of the replay, it is the end of it. So the thread is opened
   * *before* the request goes out; anything else would drop the first few
   * updates for naming a session this client did not yet have.
   *
   * A load that fails costs nothing: the thread it opened is dropped again,
   * unless the conversation was already open, in which case it was never ours
   * to drop.
   */
  async loadSession(session: TargetSession): Promise<string> {
    const { sessionId, cwd } = this.#target(session);
    if (!this.#agent) return sessionId;
    const setup: acp.LoadSessionRequest = { sessionId, cwd, mcpServers: [] };
    await this.#restorePin(sessionId);
    const pinned = this.#botRuns.get(sessionId);
    this.#applyPrompt(setup, pinned ? await withSkills(pinned.definition, pinned.binding, pinned.lesson, true) : undefined);
    const wasOpen = this.#threads.has(sessionId);

    this.#openSession(sessionId);
    this.#update(sessionId, () => emptyThread());
    this.#events.replaying(sessionId);
    this.#loadingHistory.add(sessionId);
    try {
      const loaded = await this.#agent.request(acp.methods.agent.session.load, setup);
      this.#applySessionState(sessionId, loaded);
      return sessionId;
    } catch (error) {
      if (!wasOpen) this.#forget(sessionId);
      throw error;
    } finally {
      this.#loadingHistory.delete(sessionId);
      this.#events.replaying(undefined);
    }
  }

  /**
   * Reactivates a session without replaying it.
   *
   * The difference from a load, and the only reason both exist: the agent picks
   * the conversation back up, but says nothing about what is in it. So the
   * thread comes from the server's fold — which is the same thing a reload
   * does — rather than from the agent.
   */
  async resumeSession(session: TargetSession): Promise<string> {
    const { sessionId, cwd } = this.#target(session);
    if (!this.#agent) return sessionId;
    const setup: acp.ResumeSessionRequest = { sessionId, cwd };
    await this.#restorePin(sessionId);
    const pinned = this.#botRuns.get(sessionId);
    this.#applyPrompt(setup, pinned ? await withSkills(pinned.definition, pinned.binding, pinned.lesson, true) : undefined);
    const resumed = await this.#agent.request(acp.methods.agent.session.resume, setup);
    this.#openSession(sessionId);
    this.#update(sessionId, () => emptyThread());
    this.#applySessionState(sessionId, resumed);
    await this.#replay(this.#agent, sessionId);
    return sessionId;
  }

  /**
   * Branches a conversation, and moves to the branch.
   *
   * The fork carries the context of the session it came from, but not its
   * history as updates — the agent replays nothing — so the thread starts
   * empty. The original is untouched and still in the list.
   */
  async forkSession(session: TargetSession): Promise<string | undefined> {
    if (!this.#agent) return undefined;
    const { sessionId, cwd } = this.#target(session);
    const forked = await this.#agent.request(acp.methods.agent.session.fork, {
      sessionId,
      cwd,
    });
    this.#openSession(forked.sessionId);
    this.#update(forked.sessionId, () => emptyThread());
    this.#applySessionState(forked.sessionId, forked);
    return forked.sessionId;
  }

  /** Removes a conversation from the agent for good. */
  async deleteSession(session: TargetSession): Promise<void> {
    if (!this.#agent) return;
    const { sessionId } = this.#target(session);
    await this.#agent.request(acp.methods.agent.session.delete, { sessionId });
    this.#botRuns.delete(sessionId);
    this.#reviews.delete(sessionId);
    this.#compactions.delete(sessionId);
    this.#unresolvedPins.delete(sessionId);
    this.#pins?.remove(sessionId);
    this.#forget(sessionId);
  }

  /**
   * Stops holding a conversation, without touching it on the agent.
   *
   * What closing a tab means. The agent keeps the session — it is still in the
   * history, and can be opened again — this only gives up the thread and the
   * questions that came with it. `closeSession` is the destructive one.
   */
  dropSession(sessionId: string): void {
    this.#forget(sessionId);
  }

  /** Frees a conversation's resources, leaving it in the list. */
  async closeSession(session: TargetSession): Promise<void> {
    if (!this.#agent) return;
    const { sessionId } = this.#target(session);
    await this.#agent.request(acp.methods.agent.session.close, { sessionId });
    this.#forget(sessionId);
  }

  /**
   * Starts a fresh conversation on the connection we already have.
   *
   * The relay answers the *first* `session/new` of an attachment from its
   * recording; this is a later one, so it reaches the agent and really is new.
   */
  async newSession(bot?: Pick<BotRun["definition"], "mode" | "instructions">): Promise<string | undefined> {
    if (!this.#agent) return undefined;
    // A new session belongs to this connection's directory, not a listed one's.
    const setup: acp.NewSessionRequest = { cwd: this.#cwd, mcpServers: [] };
    this.#applyPrompt(setup, bot);
    const session = await this.#agent.request(acp.methods.agent.session.new, setup);
    if (this.#threads.has(session.sessionId) || this.#botRuns.has(session.sessionId)) {
      throw new Error("Agent reused an existing session ID");
    }
    this.#openSession(session.sessionId);
    this.#update(session.sessionId, () => emptyThread());
    this.#applySessionState(session.sessionId, session);
    return session.sessionId;
  }

  #applyPrompt(
    setup: acp.NewSessionRequest | acp.LoadSessionRequest | acp.ResumeSessionRequest,
    bot?: Pick<BotRun["definition"], "mode" | "instructions">,
  ): void {
    if (!bot) return;
    if (setup.cwd !== this.#cwd) throw new Error("Bot session belongs to another workspace");
    this.#validatePrompt(bot);
    if (bot.mode !== "default") {
      setup.systemPrompt = { mode: bot.mode, content: [{ type: "text", text: bot.instructions }] };
    }
  }

  #validatePrompt(bot: Pick<BotRun["definition"], "mode" | "instructions">): void {
    if (bot.mode === "default") {
      if (bot.instructions) throw new Error("Default mode cannot apply bot instructions");
      return;
    }
    if (this.#capabilities.systemPrompt[bot.mode] !== true) {
      throw new Error(`Agent did not advertise ${bot.mode} system prompts`);
    }
    if (!bot.instructions.trim()) throw new Error("Missing system instructions");
  }

  /**
   * The id and directory to send for a session.
   *
   * A bare id is taken to mean the conversation this connection started, which
   * is the only one whose directory is ours to assume.
   */
  #target(session: TargetSession): { sessionId: string; cwd: string } {
    if (typeof session === "string") return { sessionId: session, cwd: this.#cwd };
    return { sessionId: session.sessionId, cwd: session.cwd || this.#cwd };
  }

  /**
   * Gives a conversation a thread, and says so.
   *
   * Idempotent, because every way of arriving at a session goes through here
   * and an agent may hand back one that is already open — a load of the
   * conversation already on screen, or a resume of one in another tab. Opening
   * it twice would replace a live thread with an empty one.
   */
  #openSession(sessionId: string): void {
    const pending = this.#resumed ? this.#pins?.review(sessionId) : undefined;
    if (pending !== undefined && !this.#reviews.has(sessionId)) {
      this.#reviews.set(sessionId, pending);
      const seen = this.#compactions.get(sessionId) ?? new Set<string>();
      seen.add(pending);
      this.#compactions.set(sessionId, seen);
    }
    this.#memory?.add(sessionId);
    if (this.#threads.has(sessionId)) return;
    this.#threads.set(sessionId, emptyThread());
    this.#events.sessionOpened(sessionId);
  }

  /**
   * Drops a conversation the agent no longer has.
   *
   * Anything of its still waiting on a human goes with it: the session is gone,
   * so an answer would have nowhere to land, and the agent is no longer
   * listening for one.
   */
  #forget(sessionId: string): void {
    // Dropping a tab leaves its session in history. Only deletion retires the pin.
    this.#preparing.get(sessionId)?.abort();
    this.#receipts.delete(sessionId);
    this.#runtime?.setCheckpoint?.(sessionId);
    this.#memory?.remove(sessionId);
    if (!this.#threads.delete(sessionId)) return;
    for (const [key, pending] of this.#pendingElicitations) {
      if (pending.sessionId !== sessionId) continue;
      pending.resolve({ action: "cancel" });
      this.#pendingElicitations.delete(key);
    }
    for (const [key, pending] of this.#pendingPermissions) {
      if (pending.sessionId !== sessionId) continue;
      pending.resolve(null);
      this.#pendingPermissions.delete(key);
    }
    this.#events.sessionClosed(sessionId);
  }

  /**
   * Folds in the modes and config options a session answered with.
   *
   * `session/new`, `session/load`, `session/resume` and `session/fork` all
   * carry the same two, which is why this is not written out four times.
   */
  #applySessionState(
    sessionId: string,
    response: {
      modes?: { currentModeId: string; availableModes: SessionMode[] } | null;
      configOptions?: unknown[] | null;
    },
  ): void {
    if (response.configOptions) {
      const configOptions = response.configOptions as SessionConfigOption[];
      this.#update(sessionId, (thread) => ({ ...thread, configOptions }));
    }
    if (response.modes) {
      const modes = response.modes;
      this.#update(sessionId, (thread) => ({
        ...thread,
        modes: {
          currentModeId: modes.currentModeId,
          availableModes: modes.availableModes,
        },
      }));
    }
  }

  /**
   * Sends a prompt and runs a turn to completion.
   *
   * The blocks, not the text: a prompt carrying an `@`-mention is a run of
   * text and `resource_link` blocks, and the optimistic copy on screen has to
   * be the same blocks the agent will echo back.
   */
  async prompt(sessionId: string, prompt: ContentBlock[], reviewed?: string,
    kind: "message" | "handoff" = reviewed === undefined ? "message" : "handoff",
  ): Promise<StopReason> {
    const approved = kind === "handoff" ? structuredClone(prompt) : undefined;
    const agent = this.#agent;
    if (!agent) throw new Error("not connected");

    if (this.#unresolvedPins.has(sessionId)) {
      throw new Error("Bot revision unavailable. Reload the session before sending.");
    }
    if (this.#preparing.has(sessionId)) throw new Error("turn already preparing");
    const controller = this.#runtime ? new AbortController() : undefined;
    if (controller) this.#preparing.set(sessionId, controller);
    let request: Promise<StopReason> | undefined;
    const dispatch = (blocks: ContentBlock[]): Promise<StopReason> => {
      if (this.reviewId(sessionId) !== reviewed) return Promise.reject(new Error("Review memory after compaction"));
      if (request) return Promise.reject(new Error("turn already dispatched"));
      if (controller && this.#preparing.get(sessionId) !== controller) {
        return Promise.reject(new Error("turn expired"));
      }
      if (controller?.signal.aborted) return Promise.reject(controller.signal.reason);
      if (this.#agent !== agent) return Promise.reject(new Error("connection changed"));
      if (approved) {
        if (JSON.stringify(blocks) !== JSON.stringify(approved)) {
          return Promise.reject(new Error("A hook changed the reviewed handoff"));
        }
        // Do not give a hook a mutable reference to the actual outbound payload.
        blocks = approved;
      }
      this.#preparing.delete(sessionId);
      // Keep the optimistic entry identical to what the relay records for replay.
      this.#update(sessionId, (thread) => appendUserPrompt(thread, blocks));
      // Only the ACP result can settle the thread, never a hook's return value.
      request = agent.request(acp.methods.agent.session.prompt, { sessionId, prompt: blocks })
        .then((response) => {
          const reason = response.stopReason as StopReason;
          if (reviewed !== undefined && this.reviewId(sessionId) === reviewed && reason === "end_turn") {
            this.#reviews.delete(sessionId);
            this.#pins?.setReview(sessionId);
          }
          this.#update(sessionId, (thread) => this.#endTurn(sessionId, thread, reason));
          return reason;
        }, (error: unknown) => {
          this.#update(sessionId, (thread) => this.#endTurn(sessionId, thread, thread.stopReason));
          throw error;
        });
      return request;
    };
    try {
      if (this.#runtime && controller) {
        const { signal } = controller;
        const cancelled = new Promise<void>((resolve) => {
          signal.addEventListener("abort", () => resolve(), { once: true });
        });
        const slot = this.#receipts.get(sessionId);
        const receipt = slot ? (value: TurnReceipt) => {
          if (this.#receipts.get(sessionId) !== slot) return;
          slot.latest = value;
          this.#update(sessionId, thread => ({ ...thread }));
        } : undefined;
        await Promise.race([
          this.#runtime.run({ sessionId, prompt: structuredClone(prompt), signal, kind, receipt }, dispatch),
          cancelled,
        ]);
        if (signal.aborted) return "cancelled";
        if (!request) throw new Error("runtime did not dispatch the turn");
        return await request;
      }
      return await dispatch(prompt);
    } finally {
      if (controller && this.#preparing.get(sessionId) === controller) {
        this.#preparing.delete(sessionId);
      }
    }
  }

  /** Asks the agent to abandon one conversation's turn. */
  async cancel(sessionId: string): Promise<void> {
    const preparing = this.#preparing.get(sessionId);
    if (preparing) {
      preparing.abort();
      return;
    }
    if (!this.#agent) return;
    await this.#agent.notify(acp.methods.agent.session.cancel, { sessionId });
    // Some harnesses wait for outstanding permission replies even after cancellation.
    for (const [id, pending] of this.#pendingPermissions) {
      if (pending.sessionId === sessionId) this.answerPermission(sessionId, id, null);
    }
  }

  /** Switches a session's mode. */
  async setMode(sessionId: string, modeId: string): Promise<void> {
    if (!this.#agent) return;
    await this.#agent.request(acp.methods.agent.session.setMode, { sessionId, modeId });
    this.#update(sessionId, (thread) =>
      thread.modes ? { ...thread, modes: { ...thread.modes, currentModeId: modeId } } : thread,
    );
  }

  /**
   * Switches a session config option — the model, the thinking level, and
   * whatever else the agent offers.
   *
   * Unlike `setMode`, nothing is patched optimistically. The response carries
   * the whole refreshed set, because setting one option can change another's
   * available values, so the agent's answer replaces what we had.
   */
  async setConfigOption(
    sessionId: string,
    configId: string,
    value: string | boolean,
  ): Promise<void> {
    if (!this.#agent) return;
    const response = await this.#agent.request(acp.methods.agent.session.setConfigOption, {
      sessionId,
      configId,
      // A select value goes untyped: the schema reads an absent `type` as a
      // value id, which is what a select is.
      ...(typeof value === "boolean" ? { type: "boolean" as const, value } : { value }),
    });
    const configOptions = (response.configOptions ?? []) as SessionConfigOption[];
    this.#update(sessionId, (thread) => ({ ...thread, configOptions }));
  }

  /**
   * Answers an outstanding permission prompt.
   *
   * Tool call ids are local to a session. Only answer the exact request
   * rendered by that tab, even when another tab uses the same tool id.
   */
  answerPermission(sessionId: string, requestId: string | number, optionId: string | null): void {
    const pending = this.#pendingPermissions.get(requestId);
    if (!pending || pending.sessionId !== sessionId) return;
    pending.resolve(optionId);
    this.#pendingPermissions.delete(requestId);
    this.#update(sessionId, (thread) => clearPermission(thread, pending.toolCallId));
  }

  /** Answers an outstanding elicitation. */
  answerElicitation(requestId: string | number, answer: ElicitationAnswer): void {
    const key = String(requestId);
    const pending = this.#pendingElicitations.get(key);
    if (!pending) return;
    pending.resolve(toElicitationResponse(answer));
    this.#pendingElicitations.delete(key);
    this.#update(pending.sessionId ?? this.#anchor ?? "", (thread) =>
      settleElicitation(
        thread,
        requestId,
        SETTLED[answer.action],
        answer.action === "accept" ? answer.content : undefined,
      ),
    );
  }

  /** Closes the connection. */
  close(): void {
    this.#abortPreparations();
    // Anything still waiting on a human will never be answered now; reject it
    // so the agent isn't left blocked on a dead socket.
    for (const { resolve } of this.#pendingPermissions.values()) resolve(null);
    this.#pendingPermissions.clear();
    // An elicitation is cancelled rather than declined: nobody refused it, the
    // socket simply went away, and `decline` would tell the agent the user said
    // no to something they were never shown the end of.
    for (const { resolve } of this.#pendingElicitations.values()) resolve({ action: "cancel" });
    this.#pendingElicitations.clear();
    this.#connection?.close();
  }

  /**
   * Blocks the agent until the user answers.
   *
   * ACP models permission as an ordinary request, so simply not resolving is
   * what "waiting for the user" means — the agent's turn is suspended until
   * this promise settles.
   */
  #requestPermission(
    params: acp.RequestPermissionRequest,
    requestId: string | number | null,
  ): Promise<acp.RequestPermissionResponse> {
    const toolCallId = params.toolCall.toolCallId;
    const sessionId = params.sessionId;
    this.#record(params, acp.methods.client.session.requestPermission);
    if (requestId == null || this.#pendingPermissions.has(requestId)) {
      return Promise.resolve({ outcome: { outcome: "cancelled" } });
    }
    // A card can display only one request. Retire a superseded question.
    for (const [id, pending] of this.#pendingPermissions) {
      if (pending.sessionId === sessionId && pending.toolCallId === toolCallId) {
        this.answerPermission(sessionId, id, null);
      }
    }

    this.#update(sessionId, (thread) =>
      attachPermission(
        thread,
        toolCallId,
        { requestId, options: params.options },
        params.toolCall.title ?? "Permission required",
      ),
    );

    return new Promise((resolve) => {
      this.#pendingPermissions.set(requestId, {
        sessionId,
        toolCallId,
        resolve: (optionId) => {
          resolve(
            optionId
              ? { outcome: { outcome: "selected", optionId } }
              : { outcome: { outcome: "cancelled" } },
          );
        },
      });
    });
  }

  /**
   * Marks a turn finished, and gives up on what it was still asking.
   *
   * A form left on screen after the turn is over would collect an answer with
   * nowhere to go: the agent has stopped listening. The server does the same to
   * its own copy of the thread, so a reload agrees with what was on screen.
   */
  #endTurn(sessionId: string, thread: Thread, stopReason: StopReason | undefined): Thread {
    // A request may have arrived between session/cancel and the terminal response.
    for (const [id, pending] of this.#pendingPermissions) {
      if (pending.sessionId !== sessionId) continue;
      this.#pendingPermissions.delete(id);
      pending.resolve(null);
      thread = clearPermission(thread, pending.toolCallId);
    }
    for (const [key, pending] of this.#pendingElicitations) {
      // Only this conversation's, and only the ones that have a conversation.
      // Another session's turn is still running, and a request-scoped question
      // belongs to no turn at all — it was asked outside one, so no turn ending
      // is the end of it.
      if (pending.sessionId !== sessionId) continue;
      this.#pendingElicitations.delete(key);
    }
    return { ...cancelPendingElicitations(thread), status: "idle", stopReason };
  }

  /**
   * Blocks the agent until the user answers a structured question.
   *
   * The same shape as `#requestPermission` — an unresolved promise is what
   * "waiting for the user" means — with one difference: a mode this client
   * cannot draw is declined immediately rather than waited on. The spec forbids
   * rendering an unknown mode as if we understood it, and leaving the agent
   * hanging on a form nobody can see would be worse than saying no.
   */
  #createElicitation(
    params: acp.CreateElicitationRequest,
    requestId: string | number,
  ): Promise<acp.CreateElicitationResponse> {
    this.#record(params, acp.methods.client.elicitation.create);

    const mode = toElicitationMode(params);
    if (!mode) return Promise.resolve({ action: "decline" });

    // A question asked outside any session — during auth, or configuration —
    // has no conversation of its own to appear in. It is shown against the one
    // this connection started with, which is the only thread that is certainly
    // there, and it is answerable wherever it is shown.
    const sessionId = sessionOf(params);
    const shownIn = sessionId ?? this.#anchor ?? "";

    this.#update(shownIn, (thread) =>
      attachElicitation(thread, {
        // Numbered by position, the way every other minted entry id is. A
        // replayed copy of this question is renumbered the same way, so the two
        // agree without either having to know about the other.
        id: `elicitation-${thread.entries.length}`,
        requestId,
        message: params.message,
        ...(toolCallOf(params) ? { toolCallId: toolCallOf(params)! } : {}),
        ...mode,
        state: "pending",
      }),
    );

    return new Promise((resolve) => {
      this.#pendingElicitations.set(String(requestId), {
        ...(sessionId ? { sessionId } : {}),
        resolve,
      });
    });
  }

  /**
   * Finishes a URL-mode exchange the agent says is over.
   *
   * The request is still outstanding at this point — URL mode ends with this
   * notification rather than with the user pressing anything — so it is answered
   * here. `accept` is the honest reading: the agent would not be telling us it
   * is finished unless it had what it needed.
   */
  #completeElicitation(elicitationId: string): void {
    // Which request to answer is in the thread, on the entry this notification
    // names — no second index to keep in step with it. The notification names
    // no session either, so every conversation is looked through; the id is the
    // agent's and unique across all of them.
    for (const [sessionId, thread] of this.#threads) {
      const asked = thread.entries.find(
        (entry) =>
          entry.type === "elicitation" &&
          entry.elicitation.mode.mode === "url" &&
          entry.elicitation.mode.elicitationId === elicitationId,
      );
      if (asked?.type !== "elicitation") continue;

      const key = String(asked.elicitation.requestId);
      this.#pendingElicitations.get(key)?.resolve({ action: "accept" });
      this.#pendingElicitations.delete(key);
      this.#update(sessionId, (next) => completeElicitation(next, elicitationId));
      return;
    }
  }

  /**
   * Registers the `_mjx/*` notifications.
   *
   * These carry what ACP has no vocabulary for, because it only arises when the
   * client is remote: the terminal and filesystem work the server did on our
   * behalf, and the frames we would otherwise never see.
   */
  #registerExtensions(app: acp.ClientApp): void {
    const passthrough = <T>(value: unknown): T => value as T;

    app.onNotification(ext.agentInfo, passthrough<AgentInfo>, (ctx) => {
      // Sent immediately after the handshake response, a full round trip
      // before `session/new` resolves, so this is always set by the time
      // `connect` reads it.
      this.#resumed = ctx.params.resumed === true;
      if (this.#runtime && ctx.params.connectionId) {
        this.#pins = botPins(ctx.params.agentId, ctx.params.cwd, ctx.params.connectionId);
      }
      this.#events.agentInfo(ctx.params);
    });

    app.onNotification(
      ext.sessionTurnEnded,
      passthrough<{ sessionId: string; stopReason: string }>,
      (ctx) => {
        // A turn started on a socket that has since gone. ACP ends a turn with
        // the response to `session/prompt`, and that response was owed to the
        // browser that sent it — so without this the thread would sit at
        // "generating" for a turn that finished minutes ago.
        //
        // The conversation it names, and no other: the connection may well
        // have another turn running, and ending that one would leave an agent
        // working against a thread that says it is idle.
        const { sessionId } = ctx.params;
        this.#update(sessionId, (thread) =>
          this.#endTurn(sessionId, thread, ctx.params.stopReason as StopReason),
        );
      },
    );

    app.onNotification(ext.connectionTakenOver, passthrough<unknown>, () => {
      this.#takenOver = true;
      this.#events.status({ state: "takenOver" });
    });

    app.onNotification(ext.agentStderr, passthrough<{ line: string }>, (ctx) => {
      this.#events.frame({
        direction: "agentToClient",
        method: "stderr",
        intercepted: true,
        line: ctx.params.line,
      });
    });

    app.onNotification(
      ext.terminalCreated,
      passthrough<{ terminalId: string; command: string; args: string[]; cwd: string }>,
      (ctx) => {
        const { terminalId, command, args, cwd } = ctx.params;
        this.#updateTerminals((terminals) =>
          addTerminal(terminals, { id: terminalId, command, args, cwd }),
        );
      },
    );

    app.onNotification(
      ext.terminalOutput,
      passthrough<{ terminalId: string; chunk: string; truncated: boolean }>,
      (ctx) => {
        const bytes = decodeChunk(ctx.params.chunk);
        this.#updateTerminals((terminals) =>
          appendTerminalOutput(terminals, ctx.params.terminalId, bytes, ctx.params.truncated),
        );
      },
    );

    app.onNotification(
      ext.terminalExit,
      passthrough<{ terminalId: string; exitCode?: number; signal?: string }>,
      (ctx) => {
        this.#updateTerminals((terminals) =>
          setTerminalExit(terminals, ctx.params.terminalId, ctx.params.exitCode, ctx.params.signal),
        );
      },
    );

    app.onNotification(ext.authRequired, passthrough<AuthState>, (ctx) => {
      // Beside the error rather than instead of it. The refusal belongs to the
      // connection, so it reaches a browser that was not the one refused — one
      // that reloaded, or that attached after the fact.
      this.#auth = ctx.params;
      this.#events.auth(ctx.params);
    });

    app.onNotification(ext.authProgress, passthrough<AuthProgress>, (ctx) => {
      // A terminal login outlives the request that started it, so this is the
      // only thing that says how it went.
      this.#events.frame({
        direction: "agentToClient",
        method: ext.authProgress,
        intercepted: true,
        line: JSON.stringify(ctx.params),
      });
      if (ctx.params.authenticated === true) {
        // Asking rather than assuming: the server knows which method settled
        // it and what the panel should now say.
        void this.refreshAuth();
      }
    });

    app.onNotification(
      ext.inspectorFrame,
      passthrough<Omit<InspectorEntry, "seq" | "at">>,
      (ctx) => this.#events.frame(ctx.params),
    );
  }

  /**
   * Marks a terminal as one the user may type into.
   *
   * Set from the `_mjx/auth/attempt` result rather than from
   * `_mjx/terminal/created`, because that notification is the same for every
   * terminal — the agent's and this one's — and only the attempt knows which it
   * asked for.
   */
  #markInteractive(terminalId: string): void {
    this.#updateTerminals((terminals) => {
      const terminal = terminals[terminalId];
      if (!terminal) return terminals;
      return { ...terminals, [terminalId]: { ...terminal, interactive: true } };
    });
  }

  #update(sessionId: string, mutate: (thread: Thread) => Thread): void {
    const next = mutate(this.#threads.get(sessionId) ?? emptyThread());
    this.#threads.set(sessionId, next);
    this.#events.thread(sessionId, next);
  }

  #updateTerminals(mutate: (terminals: Terminals) => Terminals): void {
    this.#terminals = mutate(this.#terminals);
    this.#events.terminals(this.#terminals);
  }

  #record(params: unknown, method: string): void {
    this.#events.frame({
      direction: "agentToClient",
      method,
      intercepted: false,
      line: JSON.stringify({ jsonrpc: "2.0", method, params }),
    });
  }
}

/** The protocol's action, as the thread spells the state it leaves behind. */
const SETTLED: Record<ElicitationAnswer["action"], ElicitationState> = {
  accept: "accepted",
  decline: "declined",
  cancel: "cancelled",
};

function toElicitationResponse(answer: ElicitationAnswer): acp.CreateElicitationResponse {
  return answer.action === "accept" && answer.content
    ? { action: "accept", content: answer.content }
    : { action: answer.action };
}

/**
 * The tool call an elicitation names, if it names one.
 *
 * Only a session-scoped elicitation can: `toolCallId` lives on that scope, and
 * the scope is flattened into the request, so it is absent rather than null on
 * anything else.
 */
function toolCallOf(params: acp.CreateElicitationRequest): string | undefined {
  const scoped = params as { toolCallId?: string | null };
  return typeof scoped.toolCallId === "string" ? scoped.toolCallId : undefined;
}

/**
 * The conversation an elicitation belongs to, if it belongs to one.
 *
 * The scope is a union with two arms, flattened onto the request the way
 * `toolCallId` above is: a session-scoped question carries `sessionId`, and a
 * request-scoped one carries only `requestId` — that is how an agent asks
 * something during auth or configuration, before any session exists. The server
 * makes exactly this distinction when it folds one into a thread.
 */
function sessionOf(params: acp.CreateElicitationRequest): string | undefined {
  const scoped = params as { sessionId?: string | null };
  return typeof scoped.sessionId === "string" ? scoped.sessionId : undefined;
}

/**
 * The mode, or null if this client cannot draw it.
 *
 * Narrowed with the SDK's own guards rather than by reading `mode`: the union is
 * flattened on the wire, and the guards are generated from the schema.
 */
function toElicitationMode(params: acp.CreateElicitationRequest): { mode: ElicitationMode } | null {
  if (acp.CreateElicitationRequest.isForm(params)) {
    return { mode: { mode: "form", requestedSchema: params.requestedSchema } };
  }
  if (acp.CreateElicitationRequest.isUrl(params)) {
    return { mode: { mode: "url", elicitationId: params.elicitationId, url: params.url } };
  }
  return null;
}

/**
 * The auth detail a `-32000` carries, or `undefined` for any other failure.
 *
 * The SDK wraps a JSON-RPC error before it reaches us, and how deeply varies —
 * so this looks for the code and the payload rather than for a particular
 * wrapper. Everything here is untrusted: a `-32000` whose `data` is missing or
 * malformed still counts as an auth refusal, because the *code* is the part the
 * agent guaranteed, and an empty panel that says "authenticate" beats a
 * stringified error object.
 */
function authStateOf(error: unknown): AuthState | undefined {
  const found = findAuthError(error, 0);
  if (!found) return undefined;
  const data = found.data;
  const methods =
    typeof data === "object" && data !== null && Array.isArray((data as AuthState).methods)
      ? (data as AuthState).methods
      : [];
  return {
    required: true,
    authenticated: false,
    methods,
    refusedMethod:
      typeof data === "object" && data !== null
        ? (data as AuthState).refusedMethod
        : undefined,
  };
}

/** Finds a `-32000` anywhere in a thrown value's first few layers. */
function findAuthError(value: unknown, depth: number): { data?: unknown } | undefined {
  if (depth > 3 || typeof value !== "object" || value === null) return undefined;
  const record = value as Record<string, unknown>;
  if (record.code === AUTH_REQUIRED) return { data: record.data };
  // The SDK may hand back an `Error` carrying the frame, or the frame itself.
  for (const key of ["error", "cause", "data"]) {
    const found = findAuthError(record[key], depth + 1);
    if (found) return found;
  }
  return undefined;
}

/** ACP's "authenticate first". Mirrors `frame::AUTH_REQUIRED`. */
const AUTH_REQUIRED = -32000;

/** A human-readable message for anything thrown. */
function describe(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (typeof error === "string") return error;
  return JSON.stringify(error);
}
