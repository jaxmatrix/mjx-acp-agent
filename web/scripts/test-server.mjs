// Lifecycle of a disposable loopback server. The caller always stops it in finally.
import { once } from "node:events";
import { createInterface } from "node:readline";

export async function serverOrigin(child, timeoutMs) {
  const lines = createInterface({ input: child.stdout });
  let timer;
  try {
    return await new Promise((resolve, reject) => {
      timer = setTimeout(() => reject(new Error("server readiness timed out")), timeoutMs);
      child.once("error", reject);
      child.once("exit", code => reject(new Error(`server exited before readiness: ${code}`)));
      lines.on("line", line => {
        const url = line.match(/listening on (http:\/\/127\.0\.0\.1:\d+)/)?.[1];
        if (url) resolve(url);
      });
    });
  } finally {
    clearTimeout(timer);
    lines.close();
    // readline pauses its input on close. A full pipe would stall the server.
    child.stdout.resume();
  }
}

export async function stopServer(child, graceMs = 5000) {
  if (!child?.pid || child.exitCode !== null || child.signalCode) return;
  const exit = once(child, "exit");
  const timer = setTimeout(() => child.kill("SIGKILL"), graceMs);
  try {
    child.kill();
    await exit;
  } finally {
    clearTimeout(timer);
  }
}
