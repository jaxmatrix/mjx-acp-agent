import { useState } from "react";
import { z } from "zod";
import { taskFetch } from "../acp/taskFetch";
import { skillLock } from "../acp/skills";

const digest = z.string().regex(/^[a-f0-9]{64}$/);
const verdict = z.enum(["pass", "fail", "unknown"]);
const evidence = z.strictObject({
  binding: z.uuid(), suite_digest: digest, evidence_digest: digest, owner_digest: digest, pins: skillLock.shape.pins,
  report: z.strictObject({
    proposal: z.uuid(), revision: z.int().positive(), skill: z.string().min(1),
    base_digest: digest, candidate_digest: digest, eligible: z.boolean(),
    results: z.array(z.strictObject({
      case: z.strictObject({ id: z.string().min(1).max(128), target: z.boolean() }),
      baseline: verdict, candidate: verdict,
    })).min(2).max(64),
  }),
});

/** Display only. A result snapshot is never an activation credential. */
export function LessonEvidence({ binding, revision, proposal, disabled }: {
  binding: string; revision: number; proposal: string; disabled: boolean;
}) {
  const [snapshot, setSnapshot] = useState<z.infer<typeof evidence>>();
  const [checking, setChecking] = useState(false);
  const [error, setError] = useState("");

  const [matched, setMatched] = useState(false);
  async function check() {
    if (checking || disabled) return;
    const reviewed = snapshot?.evidence_digest;
    setMatched(false);
    setChecking(true);
    setSnapshot(undefined);
    setError("");
    try {
      const response = await taskFetch("/api/task/learning/evaluate", {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ binding, id: proposal, reviewed_digest: reviewed }), redirect: "error", signal: AbortSignal.timeout(15000),
      });
      if (response.status === 404) return setError("Lesson checks are not configured on this server.");
      if (response.status === 409) return setError("Proposal or skills changed. Review the correction again.");
      if (!response.ok) throw new Error("Check unavailable");
      const result = evidence.parse(await response.json());
      const { report, pins } = result;
      const cases = report.results;
      const passed = cases.every(row => row.candidate === "pass" && row.baseline === (row.case.target ? "fail" : "pass"));
      if (result.binding !== binding || report.proposal !== proposal || report.revision !== revision ||
          pins.find(pin => pin.name === report.skill)?.digest !== report.base_digest ||
          new Set(pins.map(pin => pin.name)).size !== pins.length ||
          new Set(cases.map(row => row.case.id)).size !== cases.length ||
          !cases.some(row => row.case.target) || !cases.some(row => !row.case.target) ||
          report.eligible !== passed) throw new Error("Mismatched evaluation");
      if (snapshot && (result.evidence_digest !== reviewed || JSON.stringify(snapshot) !== JSON.stringify(result))) {
        throw new Error("Evidence changed");
      }
      setMatched(!!snapshot);
      setSnapshot(result);
    } catch {
      setError("Could not verify the results. Reload Task memory before retrying.");
    } finally {
      setChecking(false);
    }
  }

  return <>
    <button type="button" disabled={disabled || checking} onClick={() => void check()}>
      {snapshot ? "Recheck evidence" : "Check lesson"}
    </button>
    {checking && <p role="status">Checking skill documents…</p>}
    {error && <p role="alert">{error}</p>}
    {snapshot && <section aria-label="Lesson evidence">
      <p role="status">{snapshot.report.eligible ? "Structural checks passed · not approved" : "Structural checks did not pass"}</p>
      <p>{snapshot.report.skill} · baseline → candidate. Checks instruction lines, not agent behavior.</p>
      {snapshot.report.results.map(row => <p key={row.case.id}>
        {row.case.target ? "Target" : "Control"} {row.case.id}: {row.baseline} → {row.candidate}
      </p>)}
      {matched && snapshot.report.eligible && <p role="status">Evidence matched · not approved</p>}
      <details>
        <summary>Evidence details</summary>
        {snapshot.report.eligible && <p>Owner review · {snapshot.owner_digest}</p>}
        <p>Snapshot · {snapshot.evidence_digest}</p>
        <p>Test suite · {snapshot.suite_digest}</p>
        <p>Baseline · {snapshot.report.base_digest}</p>
        <p>Candidate · {snapshot.report.candidate_digest}</p>
        {snapshot.pins.map(pin => <p key={pin.name}>{pin.name} · {pin.digest}</p>)}
      </details>
    </section>}
  </>;
}
