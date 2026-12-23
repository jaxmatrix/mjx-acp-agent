import { z } from "zod";
import { taskFetch } from "./taskFetch.ts";

const name = z.string().min(1).max(128);
const pin = z.strictObject({ name, version: z.string().nullable(), digest: z.string().regex(/^[a-f0-9]{64}$/), required_by: name.nullable() });
const pins = z.array(pin).min(1).max(64);
export const skillLock = z.strictObject({ requested: z.array(name).min(1).max(64), pins });
export type SkillLock = z.infer<typeof skillLock>;
const summary = z.object({ name, description: z.string(), version: z.string().nullable() });
export type Summary = z.infer<typeof summary>;

async function request(body: object) {
  const response = await taskFetch("/api/task/skills", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
    redirect: "error", signal: AbortSignal.timeout(10000),
  });
  if (!response.ok) throw new Error("Skill catalog unavailable or locked package changed");
  return response.json();
}

export async function listSkills(binding: string) {
  return z.object({ binding: z.literal(binding), skills: z.array(summary) })
    .parse(await request({ action: "index" })).skills;
}

export async function resolveSkills(binding: string, requested: string[]): Promise<SkillLock> {
  const result = z.object({ binding: z.literal(binding), pins })
    .parse(await request({ action: "resolve", binding, requested }));
  return { requested, pins: result.pins };
}

const versionPin = z.strictObject({ version: z.int().positive(), digest: pin.shape.digest });
export const lessonPin = versionPin.extend({ skill: name });
export type LessonPin = z.infer<typeof lessonPin>;

export async function loadLesson(binding: string, lock: SkillLock, lesson?: LessonPin, restoring = false) {
  const [skill] = lock.requested;
  if (!skill || lock.requested.length !== 1 || (lesson && lesson.skill !== skill)) throw new Error("Lesson scope mismatch");
  const response = await taskFetch("/api/task/learning/version", {
    method: "POST", headers: { "Content-Type": "application/json" }, redirect: "error",
    body: JSON.stringify({ binding, skill, pin: lesson && { version: lesson.version, digest: lesson.digest } }),
    signal: AbortSignal.timeout(10000),
  });
  if (!response.ok) throw new Error("Lesson unavailable");
  const result = z.strictObject({ binding: z.literal(binding), skill: z.literal(skill), active: z.boolean(),
    pin: versionPin, pins, instructions: z.string().min(1) }).parse(await response.json());
  if ((!restoring && !result.active) || (lesson && (lesson.version !== result.pin.version || lesson.digest !== result.pin.digest)) ||
      !lock.pins.some(p => p.name === skill && p.digest !== result.pin.digest) ||
      result.pins.length !== lock.pins.length || lock.pins.some((p, i) => {
        const actual = result.pins[i];
        return !actual || actual.name !== p.name || actual.version !== p.version || actual.required_by !== p.required_by ||
          actual.digest !== (p.name === skill ? result.pin.digest : p.digest);
      })) throw new Error("Lesson or dependency changed");
  return { pin: { skill, ...result.pin }, instructions: result.instructions };
}

/** Compose from the saved base each time; never persist instruction bodies in the lock. */
export async function withSkills<T extends { mode: string; instructions: string; skills?: SkillLock }>(
  definition: T, binding?: string, lesson?: LessonPin, restoring = false,
) {
  const lock = definition.skills;
  if (lesson && !lock) throw new Error("Lesson requires a skill lock");
  if (!lock) return definition;
  if (!binding || definition.mode === "default") throw new Error("Skills require a bound custom prompt");
  const result = z.object({ binding: z.literal(binding), instructions: z.array(z.string().min(1)).length(lock.pins.length) })
    .parse(await request({ action: "load", binding, ...lock }));
  if (lesson) {
    const checked = await loadLesson(binding, lock, lesson, restoring);
    result.instructions[lock.pins.findIndex(p => p.name === lesson.skill)] = checked.instructions;
  }
  const instructions = [definition.instructions, ...lock.pins.map((p, i) =>
    `## Skill: ${p.name}\n${result.instructions[i]}`)].join("\n\n");
  if (new TextEncoder().encode(instructions).length > 32768) throw new Error("Skill prompt exceeds 32 KiB");
  return { ...definition, instructions };
}
