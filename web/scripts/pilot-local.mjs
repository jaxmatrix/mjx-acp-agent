// Node 24+. Local preparation gate only; never contacts a model or real memory provider.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { serverOrigin, stopServer } from "./test-server.mjs";
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { cpus, platform, release, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { checkpoint, compileHandoff } from "../src/acp/handoff.ts";
import { reserveHandoff } from "../src/acp/receipts.ts";
import { runtimeForViewer } from "../src/acp/turnRuntime.ts";

const repo = fileURLToPath(new URL("../../", import.meta.url));
const binary = resolve(process.env.CARGO_TARGET_DIR ?? join(repo, "target"), "debug",
  platform() === "win32" ? "mjx-acp-server.exe" : "mjx-acp-server");
const dir = await mkdtemp(join(tmpdir(), "mjx-pilot-"));
const nativeFetch = globalThis.fetch;
const profiles = [
  ["alice", "reviewer", "a"], ["bob", "reviewer", "a"],
  ["alice", "writer", "a"], ["alice", "reviewer", "b"],
];
const canaries = profiles.map(() => crypto.randomUUID());
const retired = crypto.randomUUID();
const call = async body => {
  const r = await fetch("/api/task/checkpoint", { method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body), signal: AbortSignal.timeout(5000) });
  assert.equal(r.status, 200);
  return r.json();
};

async function scoped([owner, bot, project], run) {
  await writeFile(join(dir, "mjx.toml"), `[workspace]\nroots=['${project}']\n[registry]\nurl='http://127.0.0.1:1/offline'\n`);
  const child = spawn(binary, ["--bind", "127.0.0.1:0", "--task-store-dir", "private", "--task-scope", owner, bot, "same-task"],
    { cwd: dir, stdio: ["ignore", "pipe", "inherit"], env: { ...process.env, MJX_LOG: "info" } });
  let interrupted = false;
  const interrupt = () => {
    interrupted = true;
    child.kill("SIGKILL");
  };
  process.once("SIGINT", interrupt);
  process.once("SIGTERM", interrupt);
  try {
    const origin = await serverOrigin(child, 30000);
    // Browser-style relative fetch with a real loopback connection and no outbound fallback.
    globalThis.fetch = (path, init) => {
      const url = new URL(path, origin);
      assert.equal(url.origin, origin);
      return nativeFetch(url, { ...init, headers: { ...init.headers, origin }, redirect: "error" });
    };
    await run();
  } finally {
    globalThis.fetch = nativeFetch;
    try { await stopServer(child); } finally {
      process.off("SIGINT", interrupt);
      process.off("SIGTERM", interrupt);
    }
  }
  if (interrupted) throw new Error("Pilot interrupted");
}

try {
  for (const name of ["private", "a", "b"]) await mkdir(join(dir, name));
  for (const [index, profile] of profiles.entries()) {
    await scoped(profile, async () => {
      const { binding, state } = await call({ action: "load" });
      assert.equal(state, null, "new scope inherited another task");
      for (const [expected, pin] of [retired, canaries[index]].entries()) {
        const saved = await call({ action: "save", binding, expected, turn: `edit-${expected}`, event: `event-${expected}`,
          state: { objective: "Check the approved copy", constraints: [pin, "Read only"], next_step: "Compare totals",
            outstanding_checks: ["Verify source"], unresolved_effects: [] } });
        assert.equal(saved.revision, expected + 1);
      }
    });
  }
  const samples = [];
  const stages = { load: [], reserve: [], recheck: [], runtime: [], autoContext: [] };
  const percentile95 = values => values.toSorted((a, b) => a - b)[Math.ceil(values.length * 0.95) - 1];
  for (const [index, profile] of profiles.entries()) {
    await scoped(profile, async () => {
      const runtime = runtimeForViewer("?mjxRuntime=1");
      const load = async () => {
        const result = await call({ action: "load" });
        assert.equal(result.revision, 2);
        const compiled = compileHandoff(result.revision, checkpoint.parse(result.state));
        assert.ok(compiled.ready);
        return { ...compiled, binding: result.binding };
      };
      const preview = await load();
      for (let n = 0; n < 30; n++) {
        const start = performance.now();
        const before = await load();
        assert.equal(before.text, preview.text);
        const session = `local-${n}`;
        const loaded = performance.now();
        const finish = await reserveHandoff({ binding: before.binding, agent: "local-benchmark", session,
          revision: before.revision, bytes: before.bytes });
        const reserved = performance.now();
        const after = await load();
        assert.equal(after.binding, preview.binding);
        assert.equal(after.text, preview.text);
        const rechecked = performance.now();
        const reason = await runtime.run({ sessionId: session, kind: "handoff", signal: new AbortController().signal,
          prompt: [{ type: "text", text: after.text }, { type: "text", text: "Continue" }] }, async blocks => {
          const sent = performance.now();
          if (n >= 5) {
            samples.push(sent - start);
            stages.load.push(loaded - start);
            stages.reserve.push(reserved - loaded);
            stages.recheck.push(rechecked - reserved);
            stages.runtime.push(sent - rechecked);
          }
          const text = blocks[0].text;
          assert.ok(text.includes(canaries[index]) && text.includes("Compare totals") && text.includes("Read only"));
          assert.ok(!text.includes(retired) && !canaries.some((c, i) => i !== index && text.includes(c)), "scope leak");
          return "cancelled"; // Stop at the dispatch boundary, no model invocation.
        });
        await finish(reason);
      }
      // Exercise the same approved revision via the ordinary-message hook.
      const sessionId = "auto-context";
      runtime.setCheckpoint(sessionId, { binding: preview.binding, revision: preview.revision });
      for (let n = 0; n < 30; n++) {
        const start = performance.now();
        await runtime.run({ sessionId, signal: new AbortController().signal,
          prompt: [{ type: "text", text: "Continue" }] }, async blocks => {
          if (n >= 5) stages.autoContext.push(performance.now() - start);
          assert.deepEqual(blocks, [{ type: "text", text: preview.text }, { type: "text", text: "Continue" }]);
          return "end_turn";
        });
      }
    });
  }
  assert.equal(samples.length, 100);
  const p95 = percentile95(samples);
  const stage_p95_ms = Object.fromEntries(Object.entries(stages).map(([key, values]) => {
    assert.equal(values.length, samples.length);
    return [key, percentile95(values)];
  }));
  console.log(JSON.stringify({ fixture: "local-v2", os: platform(), release: release(), cpu: cpus()[0].model,
    node: process.version, scopes: profiles.length, samples: samples.length, p95_ms: p95, max_ms: Math.max(...samples), stage_p95_ms, leaks: 0 }));
  assert.ok(p95 < 200, "local handoff preparation exceeded 200 ms p95");
  assert.ok(stage_p95_ms.autoContext < 200, "local checkpoint hook exceeded 200 ms p95");
} finally {
  await rm(dir, { recursive: true, force: true, maxRetries: 4 });
}
