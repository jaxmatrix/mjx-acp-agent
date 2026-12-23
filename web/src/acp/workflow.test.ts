import { expect, test } from "vitest";
import { workflowState, permittedActions } from "./workflow";

const pending = {
  binding: crypto.randomUUID(), phase: "awaiting_approval", position: 2, count: 2,
  artifact: "review.txt", task_revision: 1, approval: true, approved_at: null,
  sequence: 7, expires_at: 120,
};

test("approval is separate from completion and only current evidence can be approved", () => {
  const state = workflowState.parse(pending);
  expect(permittedActions(state, 1, 119)).toEqual(["approve", "cancel", "fail"]);
  expect(permittedActions(state, 2, 119)).toEqual(["cancel", "fail"]);
  expect(permittedActions(state, 1, 120)).toEqual(["cancel", "fail"]);
  const verified = workflowState.parse({ ...pending, phase: "verified", approved_at: 110 });
  expect(permittedActions(verified, 1, 119)).toContain("complete");
  expect(permittedActions(verified, 1, 120)).not.toContain("complete");
  expect(permittedActions({ ...verified, approved_at: null }, 1, 119)).not.toContain("complete");
});

test("reject impossible progress and missing approval policy", () => {
  expect(workflowState.safeParse({ ...pending, count: 1 }).success).toBe(false);
  expect(workflowState.safeParse({ ...pending, approval: false }).success).toBe(false);
});
