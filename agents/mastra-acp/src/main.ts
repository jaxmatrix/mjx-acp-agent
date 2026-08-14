#!/usr/bin/env node
/**
 * Entrypoint. Run directly — there is no build step.
 *
 * Node strips the TypeScript itself (24.x, `process.features.typescript`), so
 * the file the viewer spawns is the file you edit. A new browser tab spawns a
 * new subprocess, which is the whole dev loop: no watcher, no restart.
 */
// MUST be first: it takes stdout away from every dependency loaded after it.
import { protocolStdout, log } from "./stdio.ts";
// Second: fills in credentials from .env before anything reads process.env.
import "./env.ts";

import { ndJsonStream } from "@agentclientprotocol/sdk";
import { Readable, Writable } from "node:stream";
import { buildAgentApp } from "./acp.ts";
import { flushTracing } from "./mastra.ts";

// Writable first. The argument order reads backwards and is easy to invert,
// which fails as a silent hang rather than an error.
const stream = ndJsonStream(
  Writable.toWeb(protocolStdout),
  Readable.toWeb(process.stdin) as ReadableStream<Uint8Array>,
);

log("mjx-mastra-acp ready");

await buildAgentApp().connect(stream).closed;

// The socket is gone, but spans from the last turn may not have shipped yet.
await flushTracing();
