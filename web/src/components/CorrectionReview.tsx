import { useState } from "react";
import { z } from "zod";
import { taskFetch } from "../acp/taskFetch";
import { LessonEvidence } from "./LessonEvidence";

/** Review one saved constraint. Never post checkpoint text or select the server mode. */
export function CorrectionReview({ binding, revision, constraints }: {
  binding: string; revision: number; constraints: string[];
}) {
  const [busy, setBusy] = useState(false);
  const [suggest, setSuggest] = useState(false);
  const [choice, setChoice] = useState("");
  const [addition, setAddition] = useState("");
  const [notice, setNotice] = useState("");

  const [proposal, setProposal] = useState("");

  async function decide(action: "retain" | "reject") {
    if (busy || !addition || !suggest || choice === "") return;
    if (action === "reject" && (!proposal || !window.confirm(
      "Reject this proposal? Identical text will no longer be suggested for this task.",
    ))) return;
    setBusy(true);
    setNotice("");
    try {
      const body = action === "retain" ? { expected: revision, constraint: Number(choice) } : { id: proposal };
      const response = await taskFetch("/api/task/learning/proposals", {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ action, binding, ...body }),
        redirect: "error", signal: AbortSignal.timeout(10000),
      });
      if (!response.ok) throw new Error("Proposal unavailable");
      const receipt = z.strictObject({
        binding: z.literal(binding), id: z.uuid(), status: z.literal(action === "retain" ? "pending" : "rejected"),
      }).parse(await response.json());
      if (action === "retain") {
        setProposal(receipt.id);
      } else {
        if (receipt.id !== proposal) throw new Error("Unexpected receipt");
        setProposal("");
        setAddition("");
        setChoice("");
        setNotice("Proposal rejected. The checkpoint is unchanged.");
      }
    } catch {
      setNotice("Could not confirm the decision. Reload Task memory and review again.");
      setProposal("");
      setAddition("");
      setSuggest(false);
    } finally {
      setBusy(false);
    }
  }

  async function review(constraint?: number) {
    if (busy) return;
    setProposal("");
    setBusy(true);
    setAddition("");
    setNotice("");
    try {
      const response = await taskFetch("/api/task/learning", {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ binding, expected: revision, constraint }),
        redirect: "error", signal: AbortSignal.timeout(10000),
      });
      if (!response.ok) {
        setSuggest(false);
        setChoice("");
        if (response.status === 404) setNotice("Learning review is disabled on this server.");
        else if (response.status === 409) setNotice("Review requires the current correction and a valid selection. Reload Task memory.");
        else setNotice("Review unavailable. Reload Task memory before retrying.");
        return;
      }
      const result = z.strictObject({
        binding: z.literal(binding), mode: z.enum(["observe", "suggest"]),
        review: z.strictObject({ revision: z.literal(revision), draft: z.strictObject({
          constraint: z.int().nonnegative(), addition: z.string().min(1), status: z.literal("pending"),
        }).optional() }),
      }).parse(await response.json());
      const draft = result.review.draft;
      if (constraint !== undefined) {
        if (result.mode !== "suggest" || !draft || draft.constraint !== constraint ||
            draft.addition !== constraints[constraint]) throw new Error("Unexpected lesson");
        setAddition(draft.addition);
      } else {
        if (draft) throw new Error("Unexpected draft");
        setChoice("");
        setSuggest(result.mode === "suggest" && constraints.length > 0);
        if (result.mode === "observe") setNotice(`Observe only · correction at revision ${revision}. No draft created.`);
        else if (!constraints.length) setNotice("This correction has no pinned constraints to review.");
      }
    } catch {
      setSuggest(false);
      setChoice("");
      setNotice("Could not confirm the correction. Reload Task memory before retrying.");
    } finally {
      setBusy(false);
    }
  }

  return <section aria-label="Correction review">
    <button type="button" className="link-button" disabled={busy} onClick={() => void review()}>Review correction</button>
    {busy && <p role="status">Checking correction…</p>}
    {notice && <p role="status">{notice}</p>}
    {suggest && <>
      <label>Constraint to review
        <select value={choice} disabled={busy} onChange={event => {
          setChoice(event.target.value);
          setAddition("");
        }}>
          <option value="">Choose a pinned constraint</option>
          {constraints.map((text, index) => <option key={index} value={index}>{text}</option>)}
        </select>
      </label>
      <button type="button" disabled={busy || !choice} onClick={() => void review(Number(choice))}>Preview lesson</button>
      {addition && <section aria-label="Pending lesson">
        <p>Pending lesson · checkpoint revision {revision}</p>
        <p style={{ whiteSpace: "pre-wrap" }}>+ {addition}</p>
        {proposal ? <>
          <p>Retained for review · {proposal}</p>
          <LessonEvidence key={proposal} binding={binding} revision={revision} proposal={proposal} disabled={busy} />
          <button type="button" disabled={busy} onClick={() => void decide("reject")}>Reject proposal</button>
        </> : <button type="button" disabled={busy} onClick={() => void decide("retain")}>Keep proposal</button>}
        <p><small>Not sent to an agent or applied to a skill.</small></p>
      </section>}
    </>}
  </section>;
}
