/**
 * Loads `agents/mastra-acp/.env`, if there is one.
 *
 * Credentials can also arrive through the environment of the server that spawns
 * this process, since a subprocess inherits it. That still works — anything this
 * file does not mention is left alone.
 *
 * **`.env` wins where both set the same variable**, which is the opposite of the
 * usual dotenv rule, and deliberate. A machine-wide export is incidental to this
 * agent; a file sitting beside it was written for it. Getting this backwards is
 * not a harmless preference: a stale `LANGFUSE_PUBLIC_KEY` in someone's shell
 * silently routes every trace into a *different project* on the same Langfuse
 * host, and the exporter reports success the whole time. That is a bad hour.
 *
 * Every override is logged, so the shadowing is never silent in either
 * direction.
 *
 * Must be imported before anything that reads `process.env` at module scope.
 */
import { readFileSync } from "node:fs";
import { parseEnv } from "node:util";
import { fileURLToPath } from "node:url";
import { log } from "./stdio.ts";

/** Enough of a secret to identify it in a log, never enough to use it. */
function fingerprint(value: string): string {
  return value.length > 12 ? `${value.slice(0, 10)}…` : "…";
}

const envFile = fileURLToPath(new URL("../.env", import.meta.url));

try {
  const parsed = parseEnv(readFileSync(envFile, "utf8"));
  for (const [name, value] of Object.entries(parsed)) {
    if (typeof value !== "string") continue;
    const previous = process.env[name];
    if (previous && previous !== value) {
      log(
        `.env overrides ${name} from the environment ` +
          `(${fingerprint(previous)} → ${fingerprint(value)})`,
      );
    }
    process.env[name] = value;
  }
} catch {
  // No .env is the normal case for a fresh clone, and for anyone exporting
  // their credentials the usual way. Not worth a warning.
}

const missing = ["OPENROUTER_API_KEY"].filter((name) => !process.env[name]);
if (missing.length > 0) {
  // Said once, at startup, rather than as a failed turn ten seconds later.
  log(`warning: ${missing.join(", ")} is not set — prompts will fail`);
}
