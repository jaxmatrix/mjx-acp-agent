import { z } from "zod";
import { lessonPin } from "./skills";

const phase = z.enum(["ready", "running", "awaiting_evidence", "awaiting_approval", "verified", "complete", "blocked", "cancelled", "failed"]);
const attribution = z.strictObject({
  lesson: lessonPin.optional(),
  agent: z.string().regex(/^[a-zA-Z0-9._-]{1,128}$/), bot: z.string().min(1), revision: z.int().positive(),
});
export type WorkflowAttribution = z.infer<typeof attribution>;
export const taskClass = z.string().regex(/^[A-Za-z0-9._-]{1,64}$/);
export const workflowState = z.object({
  task_class: taskClass.nullish(),
  attribution: attribution.nullish(),
  binding: z.uuid(), phase, sequence: z.int().nonnegative(), artifact: z.string().min(1),
  position: z.int().positive(), count: z.int().positive().max(32), approval: z.boolean(),
  approved_at: z.int().nullish(), task_revision: z.int().positive().optional(),
  reason: z.string().nullish(), expires_at: z.int().nullish(),
}).refine(s => s.position <= s.count && (s.phase !== "awaiting_approval" || s.approval));
export type WorkflowState = z.infer<typeof workflowState>;
export type Transition = "start" | "submit" | "verify" | "approve" | "complete" | "cancel" | "fail";

/** UI hints only. The server independently checks sequence, file, policy and time. */
export function permittedActions(s: WorkflowState, revision: number, now: number): Transition[] {
  if (["ready", "complete", "cancelled", "failed"].includes(s.phase)) return ["start"];
  const actions: Transition[] = ["cancel", "fail"];
  if (s.phase === "blocked") actions.unshift("start");
  if (s.task_revision !== revision) return actions;
  if (s.phase === "running") actions.unshift("submit");
  if (s.phase === "awaiting_evidence" || s.phase === "blocked") actions.unshift("verify");
  if (s.expires_at && now < s.expires_at) {
    if (s.phase === "awaiting_approval") actions.unshift("approve");
    if (s.phase === "verified" && (!s.approval || s.approved_at != null)) actions.unshift("complete");
  }
  return actions;
}
