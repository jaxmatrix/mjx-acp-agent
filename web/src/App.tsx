/** The shell: pick an agent, then talk to it — as many at once as you like. */

import { lazy, Suspense, useEffect, useState, useSyncExternalStore } from "react";
import { onTaskRetired, taskRetired } from "./acp/taskFetch";

import { AgentPicker } from "./components/AgentPicker";
import { AuthPanel } from "./components/AuthPanel";
import { BotSettings } from "./components/BotSettings";
import { Composer } from "./components/Composer";
import { Inspector } from "./components/Inspector";
import { SessionHistory } from "./components/SessionHistory";
import { Sidebar } from "./components/Sidebar";
import { TabStrip } from "./components/TabStrip";
import { TaskMemory } from "./components/TaskMemory";
import { runtimeEnabled } from "./acp/turnRuntime";
import type { ConnectionStatus } from "./acp/agentConnection";
import { useSessions, type TabState, type Viewer } from "./useSessions";

// xterm and react-markdown dominate the bundle and are only needed once a
// conversation is open — keep them off the agent-picker critical path.
const ThreadView = lazy(async () => {
  const mod = await import("./components/ThreadView");
  return { default: mod.ThreadView };
});

export function App() {
  const viewer = useSessions();
  const [picking, setPicking] = useState(false);

  // Nothing open — a first visit, or everything closed. The picker is the whole
  // page then, and a way to add an agent beside the ones already open when not.
  //
  // What is open is restored rather than empty: the server keeps agents alive
  // across a reload, and a page that came back to the picker would leave those
  // conversations running where nobody could see them.
  if (viewer.tabs.length === 0 || picking) {
    return (
      <AgentPicker
        onConnect={(agentId, cwd) => {
          void viewer.connect(agentId, cwd).then(() => setPicking(false));
        }}
        {...(viewer.tabs.length > 0 ? { onCancel: () => setPicking(false) } : {})}
      />
    );
  }

  // Connections are open but no conversation has come back yet.
  if (!viewer.current) return <p className="callout">Connecting…</p>;

  return <Conversation viewer={viewer} current={viewer.current} onAdd={() => setPicking(true)} />;
}

function Conversation({
  viewer,
  current,
  onAdd,
}: {
  viewer: Viewer;
  current: TabState;
  onAdd(): void;
}) {
  const retired = useSyncExternalStore(onTaskRetired, taskRetired);
  const [showInspector, setShowInspector] = useState(false);
  const [showHistory, setShowHistory] = useState(false);
  const busy = current.thread.status === "generating";
  const { capabilities, refreshSessions } = current;

  // Only agents that advertise `session/list` have a history to show, and that
  // is not known until the handshake has answered.
  const canList = capabilities.session.list;

  // The history is one agent's, so the tabs it can point at are that agent's.
  const onThisConnection = viewer.tabs.filter(
    (tab) => tab.agentId === current.tab.agentId && tab.cwd === current.tab.cwd,
  );

  useEffect(() => {
    if (canList) refreshSessions();
  }, [canList, refreshSessions]);

  return (
    <div
      className={`app ${showInspector ? "app--with-inspector" : ""} ${
        showHistory ? "app--with-history" : ""
      }`}
    >
      <TabStrip
        tabs={viewer.tabs}
        focused={viewer.focused}
        nameOf={viewer.nameOf}
        agentNameOf={viewer.agentNameOf}
        busy={viewer.busy}
        onFocus={viewer.focus}
        onClose={viewer.closeTab}
        onAdd={onAdd}
      />

      <header className="topbar">
        {canList && (
          <button
            type="button"
            className="link-button"
            onClick={() => setShowHistory((v) => !v)}
            aria-pressed={showHistory}
          >
            History ({current.sessions.length})
          </button>
        )}
        <StatusPill status={current.status} busy={busy} />
        {retired && <p role="alert">Task retired locally. Close old sessions and reload with a new task scope.</p>}
        {!retired && runtimeEnabled(window.location.search) && (
          <>
            {current.botRun && (
              <span className="pill">
                {current.botRun.definition.name} · r{current.botRun.revision} · {current.botRun.definition.mode === "default"
                  ? "harness default" : `sent ${current.botRun.definition.mode}`}
                {current.botRun.lesson && ` · ${current.botRun.lesson.skill} lesson v${current.botRun.lesson.version}`}
              </span>
            )}
            <BotSettings
              support={capabilities.systemPrompt}
              agent={current.agentInfo?.name ?? current.tab.agentId}
              ready={current.status.state === "ready"}
              onStart={current.startBot}
            />
            {current.checkpointRevision !== undefined && <span className="pill">Auto-context · r{current.checkpointRevision}</span>}
            <TaskMemory
              sessionId={current.tab.sessionId}
              attached={current.checkpointRevision}
              turnReceipt={current.turnReceipt}
              setTurnReceipts={current.setTurnReceipts}
              setCheckpoint={current.setCheckpoint}
              pin={current.status.state === "ready" && current.botRun?.binding ? {
                binding: current.botRun.binding, agent: current.tab.agentId,
                bot: current.botRun.id, revision: current.botRun.revision, lesson: current.botRun.lesson,
              } : undefined}
              reviewSession={current.needsReview ? current.tab.sessionId : undefined}
              destination={`${current.agentInfo?.name ?? current.tab.agentId} · ${current.agentInfo?.cwd ?? current.tab.cwd}`}
              handoff={current.status.state === "ready" && !viewer.tabs.some(viewer.busy) ? current.handoff : undefined}
            />
          </>
        )}
        <button
          type="button"
          className="link-button"
          data-testid="inspector-toggle"
          onClick={() => setShowInspector((v) => !v)}
          aria-pressed={showInspector}
        >
          {showInspector ? "Hide" : "Show"} protocol ({current.frames.length})
        </button>
      </header>

      {current.error && <p className="callout callout--error">{current.error}</p>}
      {current.status.state === "reconnecting" && (
        <p className="callout">
          Connection lost — reconnecting (attempt {current.status.attempt})…
        </p>
      )}
      {current.status.state === "failed" && (
        <p className="callout callout--error">Connection failed: {current.status.message}</p>
      )}
      {current.status.state === "needsAuth" && current.auth && (
        // Not a failure banner. The agent works and has said how it will accept
        // being let in; showing that instead of a stringified JSON-RPC error is
        // the whole point of this screen.
        <AuthPanel
          agentName={current.agentInfo?.name ?? current.tab.agentId}
          auth={current.auth}
          terminals={current.terminals}
          onAuthenticate={current.authenticate}
          onTerminalInput={current.sendTerminalInput}
          onTerminalResize={current.resizeTerminal}
        />
      )}
      {current.status.state === "takenOver" && (
        // The agent is still running; it is just answering to another tab now.
        // Taking it back is the same move that tab made to get it, and every
        // conversation open on this connection comes back with it.
        //
        // Named, because another agent may be open beside this one and only
        // this one has been taken.
        <p className="callout">
          {current.agentInfo?.name ?? current.tab.agentId} was opened in another tab.{" "}
          <button type="button" className="link-button" onClick={current.reconnect}>
            Take it back
          </button>
        </p>
      )}

      {!retired && current.needsReview && !busy && (
        <div className="callout" role="status">
          This agent compressed its context. Open Task memory → Preview handoff to restore it here, or{" "}
          <button type="button" className="link-button" onClick={current.continueWithoutMemory}>
            Continue without adding memory
          </button>
        </div>
      )}
      {current.replayingSessionId && <p className="callout">Replaying the conversation…</p>}

      <div className="app__body">
        {showHistory && (
          <SessionHistory
            sessions={current.sessions}
            currentSessionId={current.tab.sessionId}
            openSessionIds={onThisConnection.map((tab) => tab.sessionId)}
            onFocusSession={(sessionId) => {
              const open = onThisConnection.find((tab) => tab.sessionId === sessionId);
              if (open) viewer.focus(open);
            }}
            workspaceCwd={current.tab.cwd}
            capabilities={current.capabilities}
            replayingSessionId={current.replayingSessionId}
            moreSessions={current.moreSessions}
            onLoad={current.loadSession}
            onResume={current.resumeSession}
            onFork={current.forkSession}
            onDelete={current.deleteSession}
            onClose={current.closeSession}
            onNew={current.newSession}
            onRefresh={current.refreshSessions}
            onMore={current.moreSessionsPlease}
          />
        )}

        <main className="app__main">
          <Suspense fallback={<p className="dim">Loading conversation…</p>}>
            <ThreadView
              thread={current.thread}
              terminals={current.terminals}
              onPermission={current.answerPermission}
              onElicitation={current.answerElicitation}
            />
          </Suspense>
          <Composer
            busy={busy}
            ready={!retired && current.status.state === "ready" && !current.needsReview}
            commands={current.thread.availableCommands}
            cwd={current.agentInfo?.cwd ?? current.tab.cwd}
            onSend={current.prompt}
            onCancel={current.cancel}
          />
        </main>

        <Sidebar
          thread={current.thread}
          agentInfo={current.agentInfo}
          status={current.status}
          onSetMode={current.setMode}
          onSetConfigOption={current.setConfigOption}
        />

        {showInspector && <Inspector frames={current.frames} />}
      </div>

    </div>
  );
}

/** What the pill says, and the class that colours it, per connection state. */
const STATUS: Record<string, { label: string; modifier?: string }> = {
  connecting: { label: "connecting…" },
  reconnecting: { label: "reconnecting…", modifier: "failed" },
  failed: { label: "disconnected", modifier: "failed" },
  takenOver: { label: "other tab", modifier: "failed" },
  closed: { label: "closed", modifier: "failed" },
  needsAuth: { label: "needs auth" },
};

function StatusPill({ status, busy }: { status: ConnectionStatus; busy: boolean }) {
  const { label, modifier } = STATUS[status.state] ?? {
    label: busy ? "working" : "ready",
    modifier: busy ? "in_progress" : "completed",
  };

  // One element rather than five returns, so what is on screen can be read
  // from outside — by a browser check, or by anyone reading the DOM.
  return (
    <span
      className={modifier ? `pill pill--${modifier}` : "pill"}
      data-testid="status"
      data-state={status.state}
      data-busy={busy}
    >
      {label}
    </span>
  );
}
