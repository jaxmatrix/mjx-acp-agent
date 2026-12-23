import { useLayoutEffect, useRef, useState } from "react";
import { z } from "zod";
import { taskFetch } from "../acp/taskFetch";
import { checkpoint, compileHandoff, fields, revalidate, type Checkpoint, type Selection } from "../acp/handoff";
import { latestReceipt, reconcile, type Receipt, type HandoffRequest } from "../acp/receipts";
import { HistoricalContext } from "./HistoricalContext";
import { CorrectionReview } from "./CorrectionReview";
import { RecurringFailures } from "./RecurringFailures";
import type { WorkflowAttribution } from "../acp/workflow";
import { WorkflowVerification } from "./WorkflowVerification";
import "./TaskMemory.css";
const loaded = z.union([
  z.object({ binding: z.uuid(), revision: z.literal(0), state: z.null() }),
  z.object({ binding: z.uuid(), revision: z.int().positive(), state: checkpoint }),
]);
const empty = { objective: "", constraints: "", next_step: "", outstanding_checks: "", unresolved_effects: "" };
function Preview({ revision, state, destination, send, reviewSession, selection }: {
  selection: Selection;
  reviewSession: string | undefined;
  revision: number;
  state: Checkpoint;
  destination: string;
  send?: (text: string, message: string, refresh?: boolean) => void;
}) {
  const [message, setMessage] = useState("");
  const result = compileHandoff(revision, state, undefined, selection.sources);
  return <details>
    <summary>Preview handoff</summary>
    <p>Saved task memory · revision {revision} · {result.bytes} / {result.limit} UTF-8 bytes</p>
    <ul>{result.included.map((item) => <li key={item}>{item}</li>)}</ul>
    {result.omitted.length > 0 && <p>Empty fields omitted: {result.omitted.join(", ")}</p>}
    {result.ready ? <>
      <pre data-testid="handoff-preview">{result.text}</pre>
      {state.unresolved_effects.length ? <p role="alert">Reconcile unresolved actions before handoff.</p> : <>
        <p>Destination: <strong>{destination}</strong>. {reviewSession
          ? `Restore this checkpoint in the current session (${reviewSession}) with the message below.`
          : "A new session will receive this checkpoint and message using harness defaults, without bot instructions."}</p>
        <label>Handoff message<textarea rows={2} value={message} onChange={e => setMessage(e.target.value)} /></label>
        <button type="button" className="link-button" disabled={!send || !message.trim()}
          onClick={() => send?.(result.text, message, !!reviewSession)}>
          {reviewSession ? "Restore in this session" : "Send to new session"}
        </button>
        {!send && <p>Wait for all open conversations to be idle and the destination to be ready.</p>}
      </>}
    </> : <p role="alert">{result.reason}</p>}
  </details>;
}

async function request(body: object): Promise<unknown> {
  const response = await taskFetch("/api/task/checkpoint", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
    redirect: "error",
    signal: AbortSignal.timeout(10000),
  });
  if (response.status === 409) throw new Error("Checkpoint changed elsewhere. Copy your edits before reloading.");
  if (response.status === 412) throw new Error("The server restarted. Copy your edits, then reload to check the active task.");
  if (response.status === 413) throw new Error("Checkpoint too large. Shorten the text and try again.");
  if ([403, 404, 405].includes(response.status)) {
    throw new Error("Use the server’s printed loopback URL with --task-store-dir and --task-scope enabled.");
  }
  if (!response.ok) throw new Error("Checkpoint unavailable. Reload to confirm the current revision.");
  return response.json();
}

/** One operator-selected task across all tabs. Never read or save the conversation. */
export function TaskMemory({ destination, handoff, reviewSession, pin, sessionId, attached, setCheckpoint, turnReceipt, setTurnReceipts }: {
  turnReceipt: import("../acp/turnRuntime").TurnReceipt | null | undefined;
  setTurnReceipts(enabled: boolean): void;
  sessionId: string;
  attached: number | undefined;
  setCheckpoint(pin?: { binding: string; revision: number }): void;
  pin: (WorkflowAttribution & { binding: string }) | undefined;
  reviewSession: string | undefined;
  destination: string;
  handoff: ((request: HandoffRequest) => Promise<void>) | undefined;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [selection, select] = useState<Selection>({ query: "", sources: [] });
  const [saved, setSaved] = useState<Checkpoint | null>(null);
  const [draft, setDraft] = useState(empty);
  const [revision, setRevision] = useState<number>();
  const [binding, setBinding] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [dirty, setDirty] = useState(false);
  const [status, setStatus] = useState("");

  // undefined means lookup failed or pending, null means no handoff exists.
  const [last, setLast] = useState<Receipt | null>();
  const canSend = handoff && last !== undefined && last?.outcome !== "uncertain";
  const [sending, setSending] = useState(false);

  async function resolveUncertain() {
    if (busy || !binding || !handoff || last?.outcome !== "uncertain") return;
    if (!window.confirm(`Have you checked session ${last.intent.session} on ${last.intent.agent}, confirmed work has stopped and reconciled any external effects? This unlocks handoffs without resending.`)) return;
    setBusy(true);
    try {
      const result = await reconcile(binding, last.intent.id);
      setLast(result);
      setStatus(result?.intent.id === last.intent.id && result.outcome === "reconciled"
        ? "Reconciliation recorded. No prompt was sent." : "The latest handoff changed. Review it before continuing.");
    } catch {
      setLast(undefined);
      setStatus("Could not confirm reconciliation. Reload to check the receipt.");
    } finally {
      setBusy(false);
    }
  }
  useLayoutEffect(() => {
    if (busy && !sending) select({ query: "", sources: [] });
  }, [busy, sending]);
  const allowed = useRef(destination);
  useLayoutEffect(() => {
    allowed.current = handoff ? destination : "";
  }, [destination, handoff]);

  async function send(text: string, message: string, refresh = false) {
    if (!handoff || busy || dirty || !binding || !revision || !message.trim()) return;
    setBusy(true);
    setSending(true);
    setStatus("Checking the saved checkpoint…");
    let stale = false;
    try {
      const verify = async () => {
        const latest = loaded.parse(await request({ action: "load" }));
        const compiled = latest.state && compileHandoff(latest.revision, latest.state, undefined, selection.sources);
        if (binding !== latest.binding || revision !== latest.revision || !compiled?.ready ||
            compiled.text !== text || latest.state?.unresolved_effects.length) {
          stale = true;
          throw new Error("Checkpoint changed");
        }
        if (!await revalidate(binding, selection).catch(() => false)) {
          stale = true;
          throw new Error("Source changed");
        }
        if (!dialog.current?.open || allowed.current !== destination) throw new Error("Destination unavailable");
      };
      await handoff({ binding, revision, text, message, verify, refresh });
      dialog.current?.close();
    } catch (error) {
      if (!stale) setLast(undefined);
      setStatus(error instanceof Error && error.message === "Source changed"
        ? "Historical context changed or is unavailable. Search again and review the selection."
        : stale ? "Checkpoint changed before handoff. Reload and review it again."
        : "Handoff stopped. Reload to check the receipt before trying again.");
    } finally {
      select({ query: "", sources: [] });
      setBusy(false);
      setSending(false);
    }
  }

  async function sync(save: boolean, correction = false) {
    if (busy || (save && revision === undefined) || (correction && (!saved || !dirty))) return;
    if (!save && dirty && !window.confirm("Discard unsaved edits and reload the checkpoint?")) return;
    setBusy(true);
    setStatus(save ? "Saving…" : "Loading…");
    try {
      if (save) {
        const lines = (value: string) => value.split("\n").filter((line) => line.trim());
        const event = crypto.randomUUID();
        const state = {
          ...draft,
          constraints: lines(draft.constraints),
          outstanding_checks: lines(draft.outstanding_checks),
          unresolved_effects: lines(draft.unresolved_effects),
        };
        const result = await request({
          action: "save", binding, expected: revision, event, turn: `manual:${event}`, state,
          ...(correction ? { correction: true } : {}),
        });
        const receipt = z.object({ revision: z.int().positive() }).parse(result);
        if (receipt.revision !== Number(revision) + 1) throw new Error("Unexpected revision. Reload before editing.");
        setSaved(state);
        setRevision(receipt.revision);
        setStatus(correction ? `Saved correction · revision ${receipt.revision}` : `Saved revision ${receipt.revision}`);
      } else {
        setSaved(null);
        setLast(undefined);
        const result = loaded.parse(await request({ action: "load" }));
        setLast(await latestReceipt(result.binding).catch(() => undefined));
        const state = result.state;
        setSaved(state);
        setDraft(state ? {
          ...state,
          constraints: state.constraints.join("\n"),
          outstanding_checks: state.outstanding_checks.join("\n"),
          unresolved_effects: state.unresolved_effects.join("\n"),
        } : empty);
        setBinding(result.binding);
        setRevision(result.revision);
        setStatus(state ? `Loaded revision ${result.revision}` : "No saved checkpoint yet.");
      }
      setDirty(false);
    } catch (error) {
      setStatus(error instanceof Error && error.constructor === Error
        ? error.message : "Could not confirm the checkpoint. Reload to check its state.");
    } finally {
      setBusy(false);
    }
  }

  return <>
    <button className="link-button" type="button" onClick={() => {
      dialog.current?.showModal();
      if (!dirty) void sync(false);
    }}>Task memory</button>
    <dialog className="task-memory" ref={dialog} aria-labelledby="task-memory-title">
      <header>
        <h2 id="task-memory-title">Task memory</h2>
        <button type="button" className="link-button" onClick={() => dialog.current?.close()}>Close</button>
      </header>
      <p>Saving does not send anything. Share by explicit handoff or enable automatic context for this session. Keep secrets out.</p>
      {turnReceipt === undefined ? (
        <button type="button" className="link-button" onClick={() => setTurnReceipts(true)}>Show turn receipts</button>
      ) : <section aria-label="Latest turn receipt">
        <small>Latest turn in this session only. Observations are not proof of success.</small>
        {turnReceipt ? <>
          <p role="status">{turnReceipt.kind} · {turnReceipt.outcome} · {turnReceipt.observed} events observed</p>
          {turnReceipt.incomplete && <p role="alert">Some events could not be observed.</p>}
          {turnReceipt.warnings.length > 0 && <p role="alert">Hook warnings: {turnReceipt.warnings.join(", ")}</p>}
          <p>Turn ID: {turnReceipt.turnId}</p>
        </> : <p>Waiting for the next turn.</p>}
        <button type="button" className="link-button" onClick={() => setTurnReceipts(false)}>Clear and disable receipts</button>
      </section>}
      {attached !== undefined ? <section>
        <p>Attaching checkpoint r{attached} to ordinary messages in this session. Reloading the page or disconnecting resets this choice.</p>
        {revision !== undefined && attached !== revision && <p role="alert">Checkpoint changed. Stop attaching and review the new revision before sending.</p>}
        <button type="button" className="link-button" onClick={() => setCheckpoint()}>Stop attaching checkpoint</button>
      </section> : binding && revision && saved && !dirty && !busy && !reviewSession && canSend && !saved.unresolved_effects.length ? (
        <button type="button" className="link-button" onClick={() => {
          const context = compileHandoff(revision, saved);
          if (!context.ready) return setStatus(context.reason);
          if (window.confirm(`Attach this checkpoint to each ordinary message to ${destination} (session ${sessionId})? Historical sources are excluded. This resets on reload or disconnect.\n\n${context.text}`)) {
            setCheckpoint({ binding, revision });
          }
        }}>Attach checkpoint to each message</button>
      ) : null}
      {fields.map(([key, label]) => <label key={key}>
        {label}
        {key !== "objective" && key !== "next_step" && <small aria-hidden="true">One per line</small>}
        <textarea rows={2} disabled={busy || revision === undefined} value={draft[key]} onChange={(e) => {
          setDraft({ ...draft, [key]: e.target.value });
          setDirty(true);
          setStatus(`Unsaved edits · revision ${revision}`);
        }} />
      </label>)}
      <p role="status">{status}</p>
      {binding && !busy && !dirty && saved && revision !== undefined && (
        <RecurringFailures key={`failures:${binding}:${revision}`} binding={binding} revision={revision}
          constraints={saved.constraints} onDraft={addition => {
            setDraft({ ...draft, constraints: [...saved.constraints, addition].join("\n") });
            setDirty(true);
            setStatus("Draft only. Review the pinned constraint and choose Save as correction to keep it.");
          }} />
      )}
      {binding && !busy && !dirty && saved && revision !== undefined && revision > 1 && (
        <CorrectionReview key={`${binding}:${revision}`} binding={binding} revision={revision} constraints={saved.constraints} />
      )}
      {binding && !busy && last === undefined && <p role="alert">Receipt unavailable. Reload before handing off.</p>}
      {last && <section aria-label="Latest handoff">
        <p>Last handoff: {last.outcome} · {last.intent.agent} · revision {last.intent.revision} · {last.intent.bytes} bytes</p>
        <p>Session {last.intent.session} · {new Date(last.started * 1000).toLocaleString()}</p>
        {last.outcome === "uncertain" && <>
          <p>Work may still be running. Inspect the destination and reload before clearing this reservation.</p>
          <button type="button" className="link-button" disabled={busy || !handoff} onClick={() => void resolveUncertain()}>Mark reconciled</button>
        </>}
      </section>}
      {binding && !busy && !dirty && saved && revision !== undefined && (
        <WorkflowVerification key={`workflow:${binding}`} binding={binding} revision={revision}
          pin={pin?.binding === binding ? { agent: pin.agent, bot: pin.bot, revision: pin.revision, lesson: pin.lesson } : undefined} />
      )}
      {binding && !busy && <HistoricalContext key={binding} binding={binding} selection={selection} select={select} />}
      {(!busy || sending) && !dirty && saved && revision !== undefined && (
        <fieldset disabled={sending} style={{ border: 0, padding: 0, minWidth: 0 }}>
          <Preview selection={selection} key={JSON.stringify([destination, reviewSession])} reviewSession={reviewSession} state={saved} revision={revision} destination={destination} send={canSend ? send : undefined} />
        </fieldset>
      )}
      <footer>
        <button type="button" className="link-button" disabled={busy} onClick={() => void sync(false)}>Reload</button>
        {saved && <button type="button" className="link-button" disabled={busy || !dirty}
          onClick={() => void sync(true, true)}>Save as correction</button>}
        <button type="button" disabled={busy || !dirty} onClick={() => void sync(true)}>Save checkpoint</button>
      </footer>
    </dialog>
  </>;
}
