import { useState } from "react";
import { z } from "zod";
import { taskFetch } from "../acp/taskFetch";

const signal = z.strictObject({
  code: z.literal("sha256_mismatch"), examples: z.array(z.int().positive()).min(2).max(5),
  addition: z.string().min(1).max(4096).regex(/^[^\r\n]+$/).optional(),
});

export function RecurringFailures({ binding, revision, constraints, onDraft }: {
  binding: string; revision: number; constraints: string[]; onDraft(text: string): void;
}) {
  const [signals, setSignals] = useState<z.infer<typeof signal>[]>([]);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");

  async function review() {
    if (busy) return;
    setBusy(true);
    setSignals([]);
    setMessage("Checking recent workflow events…");
    try {
      const response = await taskFetch("/api/task/learning/recurring", {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ binding, expected: revision }), redirect: "error", signal: AbortSignal.timeout(10000),
      });
      if (response.status === 404) return setMessage("Learning review is disabled on this server.");
      if (!response.ok) throw new Error();
      const result = z.strictObject({ binding: z.literal(binding), revision: z.literal(revision),
        signals: z.array(signal).max(128) }).parse(await response.json());
      setSignals(result.signals);
      setMessage(result.signals.length ? `Repeated failures at revision ${revision}` : "No repeated failures found in recent workflow events.");
    } catch {
      setMessage("Could not check the current revision. Reload Task memory before retrying.");
    } finally { setBusy(false); }
  }

  return <section aria-label="Recurring verification failures">
    <button type="button" className="link-button" disabled={busy} onClick={() => void review()}>Review repeated failures</button>
    {message && <p role="status">{message}</p>}
    {signals.map(({ examples, addition }) => <div key={examples.join(",")}>
      <p>SHA-256 mismatch · events {examples.join(", ")}</p>
      {addition && !constraints.includes(addition) && <>
        <p>+ {addition}</p>
        <button type="button" onClick={() => onDraft(addition)}>Add to draft</button>
      </>}
    </div>)}
  </section>;
}
