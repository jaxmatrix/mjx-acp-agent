import { useEffect, useRef, useState } from "react";
import { taskFetch } from "../acp/taskFetch";
import { permittedActions, taskClass, workflowState, type WorkflowState, type Transition, type WorkflowAttribution } from "../acp/workflow";

const describe = (pin: WorkflowAttribution) => `${pin.agent} · ${pin.bot} r${pin.revision}` +
  (pin.lesson ? ` · ${pin.lesson.skill} lesson v${pin.lesson.version}` : "");

const labels: Record<WorkflowState["phase"], string> = {
  ready: "Ready", running: "Running", awaiting_evidence: "Awaiting evidence", verified: "Verified",
  awaiting_approval: "Awaiting approval", complete: "Complete", blocked: "Blocked", cancelled: "Cancelled", failed: "Failed",
};
const buttons: Record<Transition, string> = {
  start: "Start stage", submit: "Submit for verification", verify: "Verify file", approve: "Approve stage",
  complete: "Complete stage", cancel: "Cancel stage", fail: "Mark failed",
};
type Action = "load" | Transition;

/** The viewer can request a check, never supply its target, digest or verdict. */
export function WorkflowVerification({ binding, revision, pin }: {
  binding: string; revision: number; pin: WorkflowAttribution | undefined;
}) {
  const [state, setState] = useState<WorkflowState>();
  const [label, setLabel] = useState("");
  const invalidLabel = label !== "" && !taskClass.safeParse(label).success;
  const [now, setNow] = useState(() => Date.now() / 1000);
  useEffect(() => {
    if (!state?.expires_at) return;
    const timer = window.setTimeout(() => setNow(Date.now() / 1000), Math.max(0, state.expires_at * 1000 - Date.now() + 1));
    return () => window.clearTimeout(timer);
  }, [state?.expires_at]);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const inFlight = useRef(false);

  async function run(action: Action, attribution?: WorkflowAttribution) {
    if (inFlight.current || (action !== "load" && !state) || (action === "start" && invalidLabel)) return;
    if ((action === "cancel" || action === "fail") &&
        !window.confirm(`Mark this stage ${action === "cancel" ? "cancelled" : "failed"}? This does not stop a running agent.`)) return;
    if (action === "approve" && state && !window.confirm(
      `Approve stage ${state.position} of ${state.count}: ${state.artifact} for checkpoint revision ${revision}? The server will recheck the file.`,
    )) return;
    if (action !== "load" && state && !permittedActions(state, revision, Date.now() / 1000).includes(action)) {
      setNow(Date.now() / 1000);
      return;
    }
    inFlight.current = true;
    setBusy(true);
    setError("");
    try {
      const response = await taskFetch("/api/task/workflow", {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify(action === "load" ? { action } : {
          action, binding, expected: state?.sequence, attribution: action === "start" ? attribution : undefined,
          task_class: action === "start" && label ? label : undefined,
        }),
        redirect: "error", signal: AbortSignal.timeout(15000),
      });
      if (!response.ok) {
        setState(undefined);
        if ([404, 405].includes(response.status)) setError("File verification is not enabled on this server.");
        else if (response.status === 412) setError("Server changed. Reload Task memory before continuing.");
        else if (response.status === 409) setError("Stage changed or transition unavailable. Refresh the stage before continuing.");
        else setError("Could not confirm the stage. Refresh before retrying.");
        return;
      }
      const result = workflowState.parse(await response.json());
      setNow(Date.now() / 1000);
      if (result.binding !== binding || (action !== "load" && result.sequence !== state!.sequence + 1)) {
        throw new Error("Stale response");
      }
      if (action === "start") setLabel("");
      setState(result);
    } catch {
      setState(undefined);
      setError("Could not confirm the stage. Reload Task memory to check the current state.");
    } finally {
      inFlight.current = false;
      setBusy(false);
    }
  }

  const stale = state?.task_revision !== undefined && state.task_revision !== revision;
  const actions = state ? permittedActions(state, revision, now) : [];
  const action = (id: Action, text: string) => (
    <button key={id} type="button" className="link-button" disabled={busy || (id === "start" && invalidLabel)}
      onClick={() => void run(id)}>{text}</button>
  );
  return <details onToggle={event => { if (event.currentTarget.open) void run("load"); }}>
    <summary>Workflow verification</summary>
    <p>Server-enforced file match. This checks exact bytes, not the meaning of the file or the agent’s work.</p>
    {error && <p role="alert">{error}</p>}
    {state && <>
      <p data-testid="workflow-phase" role="status"><strong>{labels[state.phase]}</strong> · <code>{state.artifact}</code> · Stage {state.position} of {state.count}</p>
      {state.approval && <p>{state.approved_at ? `Approved ${new Date(state.approved_at * 1000).toLocaleString()}` : "Explicit approval required"}</p>}
      {state.task_revision !== undefined && <p>Checkpoint revision {state.task_revision}</p>}
      {stale && <p role="alert">This stage belongs to an older checkpoint. Start a new attempt for the current revision.</p>}
      {state.reason && <p role="alert">{state.reason}</p>}
      {(state.phase === "verified" || state.phase === "awaiting_approval") && (
        state.expires_at && state.expires_at > now
          ? <p>Evidence expires {new Date(state.expires_at * 1000).toLocaleString()}. Completion rechecks the file.</p>
          : <p role="alert">Evidence expired or unavailable. Cancel the stage and restart verification.</p>
      )}
    </>}
    {state?.attribution && <p>Reported at start: {describe(state.attribution)}</p>}
    {state?.task_class && <p>Task class: {state.task_class}</p>}
    {actions.includes("start") && <>
      <label>Task class (optional)
        <input value={label} disabled={busy} aria-invalid={invalidLabel} placeholder="audit.v1"
          onChange={event => setLabel(event.target.value)} />
      </label>
      <p>Stored in local reports. Don’t include private information.</p>
      {invalidLabel && <p role="alert">Use up to 64 ASCII letters, numbers, dots, underscores or hyphens.</p>}
    </>}
    <div className="workflow-actions">
      {action("load", busy ? "Checking…" : "Refresh stage")}
      {state && pin && actions.includes("start") && (
        <button type="button" className="link-button" disabled={busy || invalidLabel} onClick={() => void run("start", pin)}>
          {state.phase === "blocked" ? "Restart" : "Start"} with attribution: {describe(pin)}
        </button>
      )}
      {state && actions.map(id =>
        action(id, id === "start" && state.phase === "blocked" ? "Restart workflow" : buttons[id]),
      )}
    </div>
  </details>;
}
