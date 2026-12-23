// Run with node --test scripts/check-server-lifecycle.mjs. No network or real agent.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import test from "node:test";
import { serverOrigin, stopServer } from "./test-server.mjs";

const fixture = code => spawn(process.execPath, ["-e", code], { stdio: ["ignore", "pipe", "inherit"] });

test("readiness rejects a missing executable and exit before listening", async () => {
  await assert.rejects(serverOrigin(spawn(process.execPath + ".missing"), 5000), { code: "ENOENT" });
  await assert.rejects(serverOrigin(fixture("process.exit(1)"), 5000), /before readiness/);
});

test("readiness drains logs after the first address", { timeout: 10000 }, async t => {
  const child = fixture(`console.log('listening on http://127.0.0.1:9999');
    process.stdout.write('x'.repeat(2 ** 21), () => process.exit(0));`);
  t.after(() => child.kill("SIGKILL"));
  const exit = once(child, "exit");
  assert.equal(await serverOrigin(child, 5000), "http://127.0.0.1:9999");
  assert.equal((await exit)[0], 0);
});

test("timeout rejects even when a child ignores TERM, then teardown reaps it", { timeout: 10000 }, async t => {
  const child = fixture(`process.on('SIGTERM', () => {}); console.log('boot'); setInterval(() => {}, 1000)`);
  t.after(() => child.kill("SIGKILL"));
  await once(child.stdout, "data");
  await assert.rejects(serverOrigin(child, 20), /timed out/);
  await stopServer(child, 50);
  assert.ok(child.signalCode || child.exitCode !== null);
  if (process.platform !== "win32") assert.equal(child.signalCode, "SIGKILL");
});
