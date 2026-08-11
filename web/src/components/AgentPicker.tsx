/** Choose an agent and a working directory, then connect. */

import { useEffect, useState } from "react";
import type { CatalogEntry, WorkspaceRoot } from "../acp/types";

export function AgentPicker({
  onConnect,
  onCancel,
}: {
  onConnect(agentId: string, cwd: string): void;
  /** Absent on a first visit: there is nothing to go back to. */
  onCancel?(): void;
}) {
  const [agents, setAgents] = useState<CatalogEntry[]>([]);
  const [workspaces, setWorkspaces] = useState<WorkspaceRoot[]>([]);
  const [cwd, setCwd] = useState<string>();
  const [error, setError] = useState<string>();
  const [showAll, setShowAll] = useState(false);
  const [installing, setInstalling] = useState<string>();
  const [installProgress, setInstallProgress] = useState<string>();

  useEffect(() => {
    refreshCatalog()
      .then(([catalog, roots]) => {
        setAgents(catalog);
        setWorkspaces(roots);
        setCwd(roots[0]?.path);
      })
      .catch((cause: unknown) => {
        setError(cause instanceof Error ? cause.message : String(cause));
      });
  }, []);

  const ready = agents.filter((agent) => agent.availability.state === "ready");
  const installable = agents.filter((agent) => agent.availability.state === "needsInstall");
  const rest = agents.filter(
    (agent) =>
      agent.availability.state !== "ready" && agent.availability.state !== "needsInstall",
  );
  const shown = showAll ? [...ready, ...installable, ...rest] : [...ready, ...installable];

  async function install(agentId: string) {
    setInstalling(agentId);
    setInstallProgress("Starting…");
    setError(undefined);
    try {
      const response = await fetch(`/api/agents/${encodeURIComponent(agentId)}/install`, {
        method: "POST",
      });
      if (!response.ok) {
        const body = (await response.json().catch(() => null)) as { error?: string } | null;
        throw new Error(body?.error ?? `Install failed (${response.status})`);
      }
      if (!response.body) throw new Error("Install returned no progress stream");

      const reader = response.body.getReader();
      const decoder = new TextDecoder();
      let buffer = "";
      let failed: string | undefined;
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        const parts = buffer.split("\n\n");
        buffer = parts.pop() ?? "";
        for (const part of parts) {
          const dataLine = part
            .split("\n")
            .find((line) => line.startsWith("data:"));
          if (!dataLine) continue;
          const raw = dataLine.slice("data:".length).trim();
          if (!raw) continue;
          const event = JSON.parse(raw) as {
            phase: string;
            bytesDownloaded?: number;
            totalBytes?: number;
            message?: string;
          };
          setInstallProgress(describeProgress(event));
          if (event.phase === "error") {
            failed = event.message ?? "Install failed";
          }
        }
      }
      if (failed) throw new Error(failed);

      const [catalog] = await refreshCatalog();
      setAgents(catalog);
      setInstallProgress(undefined);
    } catch (cause: unknown) {
      setError(cause instanceof Error ? cause.message : String(cause));
      setInstallProgress(undefined);
    } finally {
      setInstalling(undefined);
    }
  }

  return (
    <main className="picker">
      <header className="picker__intro">
        <h1>mjx-acp-viewer</h1>
        <p className="dim">
          A web transport for the Agent Client Protocol. Pick an agent — the server starts it and
          relays the protocol to this page.
        </p>
        {onCancel && (
          // The conversations already open are still running behind this.
          <button type="button" className="link-button" onClick={onCancel}>
            ← Back
          </button>
        )}
      </header>

      {error && <p className="callout callout--error">{error}</p>}

      {workspaces.length > 1 && (
        <label className="picker__cwd">
          Working directory
          <select value={cwd} onChange={(event) => setCwd(event.target.value)}>
            {workspaces.map((root) => (
              <option key={root.path} value={root.path}>
                {root.name} — {root.path}
              </option>
            ))}
          </select>
        </label>
      )}

      <ul className="picker__list">
        {shown.map((agent) => {
          const available = agent.availability.state === "ready";
          const canInstall = agent.availability.state === "needsInstall";
          const isInstalling = installing === agent.id;
          return (
            <li key={agent.id}>
              <button
                type="button"
                className="agent-card"
                data-testid="agent-card"
                data-agent-id={agent.id}
                data-availability={agent.availability.state}
                disabled={!available || !cwd || !!installing}
                onClick={() => cwd && onConnect(agent.id, cwd)}
              >
                <span className="agent-card__name">
                  {agent.name}
                  {agent.isLocalOverride && (
                    <span className="pill" title="Configured in mjx.toml">
                      local
                    </span>
                  )}
                </span>
                {agent.description && <span className="dim">{agent.description}</span>}
                {/* The command is shown up front: this server spawns processes
                    on request, so what will run should never be a surprise. */}
                {agent.command && <code className="agent-card__command">{agent.command.join(" ")}</code>}
                {!available && <span className="agent-card__why">{whyNot(agent)}</span>}
                {isInstalling && installProgress && (
                  <span className="agent-card__why">{installProgress}</span>
                )}
              </button>
              {canInstall && (
                <button
                  type="button"
                  className="link-button"
                  data-testid="install-agent"
                  disabled={!!installing}
                  onClick={() => void install(agent.id)}
                >
                  {isInstalling ? "Installing…" : "Install"}
                </button>
              )}
            </li>
          );
        })}
      </ul>

      {rest.length > 0 && (
        <button type="button" className="link-button" onClick={() => setShowAll((v) => !v)}>
          {showAll ? "Hide" : `Show ${rest.length} unavailable`} agents
        </button>
      )}

      {agents.length === 0 && !error && <p className="dim">Loading agents…</p>}
    </main>
  );
}

function refreshCatalog(): Promise<[CatalogEntry[], WorkspaceRoot[]]> {
  return Promise.all([
    fetch("/api/agents").then((r) => r.json() as Promise<CatalogEntry[]>),
    fetch("/api/workspaces").then((r) => r.json() as Promise<WorkspaceRoot[]>),
  ]);
}

function describeProgress(event: {
  phase: string;
  bytesDownloaded?: number;
  totalBytes?: number;
  message?: string;
}): string {
  switch (event.phase) {
    case "download": {
      if (event.totalBytes && event.bytesDownloaded != null) {
        const pct = Math.min(100, Math.round((100 * event.bytesDownloaded) / event.totalBytes));
        return `Downloading… ${pct}%`;
      }
      if (event.bytesDownloaded != null) {
        return `Downloading… ${formatBytes(event.bytesDownloaded)}`;
      }
      return "Downloading…";
    }
    case "verify":
      return "Verifying checksum…";
    case "extract":
      return "Extracting…";
    case "done":
      return "Installed";
    case "error":
      return event.message ?? "Install failed";
    default:
      return event.phase;
  }
}

function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
}

/** Why an agent can't be started, in words the reader can act on. */
function whyNot(agent: CatalogEntry): string {
  switch (agent.availability.state) {
    case "missingProgram":
      return `${agent.availability.program} is not on PATH`;
    case "needsInstall":
      return "Published as a binary download — Install to fetch it into the server cache";
    case "needsManualInstall":
      return "No binary for this OS — install it yourself and add an [[agents]] entry";
    default:
      return "";
  }
}
