/**
 * stdout belongs to the protocol.
 *
 * ACP is newline-delimited JSON-RPC over this process's stdio, so a single
 * stray byte on stdout corrupts a frame — and the relay's reaction to a line it
 * cannot parse is to close the agent stream (`crates/mjx-acp-server/src/relay.rs`).
 * Any dependency that logs a banner, a deprecation notice or a progress bar is
 * therefore a crash waiting to happen, and there are a lot of dependencies.
 *
 * So this module takes stdout away from everybody: it captures the real writer,
 * points the public `process.stdout.write` at stderr, and hands the captured one
 * out as `protocolStdout`. Whatever a library writes ends up in the viewer's
 * agent-log pane (`_mjx/agent/stderr`) instead of on the wire.
 *
 * This must be the FIRST import in the entrypoint. ES module imports are
 * evaluated in order, so anything imported above it gets to run its top-level
 * code while stdout is still the real one.
 */
import { Writable } from "node:stream";

const realWrite = process.stdout.write.bind(process.stdout);

process.stdout.write = process.stderr.write.bind(
  process.stderr,
) as typeof process.stdout.write;

/** The only writer that reaches the client. Give this to `ndJsonStream`. */
export const protocolStdout = new Writable({
  write(chunk, encoding, callback) {
    realWrite(chunk, encoding as BufferEncoding, callback);
  },
});

/** Diagnostics. Goes to stderr, which the viewer shows as `_mjx/agent/stderr`. */
export function log(...parts: unknown[]): void {
  process.stderr.write(`${parts.map(String).join(" ")}\n`);
}
