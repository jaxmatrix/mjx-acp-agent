import { describe, expect, test } from "vitest";

import { basename } from "./TabStrip";

describe("a tab's directory label", () => {
  test("is the last path segment", () => {
    expect(basename("/home/me/proj")).toBe("proj");
    expect(basename("/home/me/proj/")).toBe("proj");
  });
});
