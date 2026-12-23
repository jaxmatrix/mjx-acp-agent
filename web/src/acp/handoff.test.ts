import { expect, test } from "vitest";
import { compileHandoff, stillAvailable } from "./handoff";

const state = {
  objective: "Audit 日本語",
  constraints: ["Read only", "Keep the original"],
  next_step: "Check totals",
  outstanding_checks: ["Compare source"],
  unresolved_effects: ["Possible upload; do not retry"],
};

test("handoff includes every checkpoint field, not transport metadata or past messages", () => {
  const source = { ...state, binding: "private", transcript: "do not send" };
  const result = compileHandoff(7, source);
  expect(result.ready).toBe(true);
  if (!result.ready) throw new Error(result.reason);
  expect(result.text).toContain("revision 7");
  expect(result.text).not.toContain("private");
  expect(result.text).not.toContain("do not send");
  expect(JSON.parse(result.text.slice(result.text.indexOf("{")))).toEqual(state);
  expect(result.bytes).toBe(new TextEncoder().encode(result.text).length);
  expect(result.bytes).toBeGreaterThan(result.text.length);
  expect(result.omitted).toEqual([]);
});

test("only selected references enter the budget and must still match at dispatch", () => {
  const hit = { uri: "viking://resources/report/note", excerpt: "Past result", score: 0.8, query: "private" };
  const result = compileHandoff(7, state, undefined, [hit]);
  if (!result.ready) throw new Error(result.reason);
  expect(result.text).toContain(hit.excerpt);
  expect(result.text).toContain(hit.uri);
  expect(result.text).not.toContain("private");
  expect(result.text).not.toContain("score");
  expect(compileHandoff(7, state, result.bytes - 1, [hit]).ready).toBe(false);
  expect(stillAvailable([hit], [])).toBe(false);
  expect(stillAvailable([hit], [{ ...hit, excerpt: "Changed" }])).toBe(false);
  expect(stillAvailable([hit], [{ ...hit, uri: "viking://resources/other" }])).toBe(false);
  expect(stillAvailable([hit], [hit])).toBe(true);
});

test("required context fits exactly or is blocked without a partial prompt", () => {
  const size = compileHandoff(7, state).bytes;
  expect(compileHandoff(7, state, size).ready).toBe(true);
  const blocked = compileHandoff(7, state, size - 1);
  expect(blocked.ready).toBe(false);
  expect(blocked).not.toHaveProperty("text");
});

test("empty sections are reported and blank checkpoints cannot be handed off", () => {
  const empty = { objective: "", constraints: [], next_step: "", outstanding_checks: [], unresolved_effects: [] };
  expect(compileHandoff(1, empty).ready).toBe(false);
  const partial = compileHandoff(1, { ...empty, constraints: ["Do not edit"] });
  expect(partial.omitted).toEqual(["Objective", "Next step", "Outstanding checks", "Unresolved actions"]);
  expect(partial.ready).toBe(true);
});
