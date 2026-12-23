/**
 * A tool call, with its status, content and any pending authorization.
 *
 * Follows the structure of Zed's `render_tool_call`
 * (`reference/zed-acp/agent_ui/src/conversation_view/thread_view.rs`): a header
 * that is always visible, and content that can be collapsed away.
 */

import { lazy, Suspense, useState } from "react";
import type { ToolKind } from "@agentclientprotocol/sdk";

import { DiffView } from "./DiffView";
import { ResourceRow } from "./Mention";
import { PermissionPrompt } from "./PermissionPrompt";
import type { Terminals } from "../acp/terminals";
import type { ToolCall } from "../acp/types";

const TerminalView = lazy(async () => {
  const mod = await import("./TerminalView");
  return { default: mod.TerminalView };
});

/** A glyph per tool kind, so the timeline is scannable without reading. */
const ICONS: Record<ToolKind, string> = {
  read: "📖",
  edit: "✏️",
  delete: "🗑️",
  move: "📦",
  search: "🔍",
  execute: "▶️",
  think: "💭",
  fetch: "🌐",
  switch_mode: "🔀",
  other: "🔧",
};

const STATUS_LABEL: Record<ToolCall["status"], string> = {
  pending: "pending",
  in_progress: "running",
  completed: "done",
  failed: "failed",
};

export function ToolCallCard({
  toolCall,
  terminals,
  onPermission,
}: {
  toolCall: ToolCall;
  terminals: Terminals;
  onPermission(requestId: string | number, optionId: string | null): void;
}) {
  // Finished calls start collapsed: the interesting one is the one running.
  const [expanded, setExpanded] = useState(
    toolCall.status === "in_progress" || toolCall.status === "pending",
  );
  const hasContent = toolCall.content.length > 0;

  return (
    <div
      className={`tool-call tool-call--${toolCall.status}`}
      data-testid="tool-call"
      data-status={toolCall.status}
    >
      <button
        type="button"
        className="tool-call__header"
        onClick={() => setExpanded((open) => !open)}
        aria-expanded={expanded}
        disabled={!hasContent}
      >
        <span className="tool-call__icon" aria-hidden="true">
          {ICONS[toolCall.kind] ?? ICONS.other}
        </span>
        <span className="tool-call__title">{toolCall.title}</span>
        <span className={`pill pill--${toolCall.status}`}>{STATUS_LABEL[toolCall.status]}</span>
        {hasContent && (
          <span className="tool-call__chevron" aria-hidden="true">
            {expanded ? "▾" : "▸"}
          </span>
        )}
      </button>

      {toolCall.locations.length > 0 && (
        <div className="tool-call__locations">
          {toolCall.locations.map((location) => (
            <code key={`${location.path}:${location.line ?? ""}`}>
              {shortenPath(location.path)}
              {location.line != null && `:${location.line}`}
            </code>
          ))}
        </div>
      )}

      {expanded && hasContent && (
        <div className="tool-call__content">
          {toolCall.content.map((content, index) => {
            switch (content.type) {
              case "diff":
                return (
                  <DiffView
                    key={index}
                    path={content.path}
                    oldText={content.oldText ?? ""}
                    newText={content.newText}
                  />
                );
              case "terminal": {
                const terminal = terminals[content.terminalId];
                return terminal ? (
                  <Suspense key={index} fallback={<p className="dim">Loading terminal…</p>}>
                    <TerminalView terminal={terminal} />
                  </Suspense>
                ) : (
                  <p key={index} className="dim">
                    Waiting for terminal {content.terminalId}…
                  </p>
                );
              }
              case "content":
                if (content.content.type === "resource_link") {
                  return (
                    <ResourceRow
                      key={index}
                      uri={content.content.uri}
                      name={content.content.name}
                    />
                  );
                }
                return (
                  <pre key={index} className="tool-call__text">
                    {content.content.type === "text"
                      ? content.content.text
                      : `[${content.content.type}]`}
                  </pre>
                );
              default:
                return null;
            }
          })}
        </div>
      )}

      {toolCall.awaitingPermission && (
        <PermissionPrompt
          options={toolCall.awaitingPermission.options}
          onChoose={(optionId) => onPermission(toolCall.awaitingPermission!.requestId, optionId)}
        />
      )}
    </div>
  );
}

/** Trims a path to its last two segments; the full path is in the title. */
function shortenPath(path: string): string {
  const parts = path.split("/");
  return parts.length <= 2 ? path : `…/${parts.slice(-2).join("/")}`;
}
