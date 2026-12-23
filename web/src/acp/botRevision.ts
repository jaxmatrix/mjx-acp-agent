import { z } from "zod";
import { taskFetch } from "./taskFetch.ts";

import { lessonPin, skillLock } from "./skills";

export const mode = z.enum(["default", "append", "override"]);
export const definition = z.strictObject({ name: z.string(), mode, instructions: z.string(), skills: skillLock.optional() });
const revision = z.int().positive();
export const snapshot = z.object({
  binding: z.uuid(),
  bot: z.object({ id: z.string(), revision, archived: z.boolean(), definition }).nullable(),
});
const pin = z.strictObject({ binding: z.uuid(), id: z.string(), revision, lesson: lessonPin.optional() });

/** Never substitute the current bot head for an unavailable historical revision. */
export async function restoreBot(raw: string) {
  const ref = pin.parse(JSON.parse(raw));
  const response = await taskFetch("/api/task/bot", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ action: "load", revision: ref.revision }),
    redirect: "error", signal: AbortSignal.timeout(10000),
  });
  if (!response.ok) throw new Error("Bot revision unavailable");
  const { binding, bot } = snapshot.parse(await response.json());
  if (binding !== ref.binding || !bot || bot.archived || bot.id !== ref.id || bot.revision !== ref.revision) {
    throw new Error("Bot revision no longer matches the session");
  }
  return { ...bot, binding, lesson: ref.lesson };
}
