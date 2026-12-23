import { expect, test } from "vitest";
import { definition } from "./botRevision";

test("a viewer must not silently strip unfamiliar requirements from a bot", () => {
  const bot = { name: "Review", mode: "append", instructions: "Check totals" };
  expect(definition.parse(bot)).toEqual(bot);
  expect(definition.safeParse({ ...bot, requiredFutureGate: true }).success).toBe(false);
});
