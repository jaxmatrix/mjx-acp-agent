# mjx-mastra-acp

A [Mastra](https://mastra.ai) agent that speaks the
[Agent Client Protocol](https://agentclientprotocol.com), so the viewer in this
repo can drive it.

This is a **starting point**, not a finished agent. The protocol is done; the
agent is three tools and a paragraph of instructions, and that is the part meant
to be replaced.

## Running it

```bash
cp agents/mastra-acp/.env.example agents/mastra-acp/.env   # add your keys
./scripts/demo.sh                                          # from the repo root
```

`.env` is gitignored and read by the agent at startup, so credentials do not have
to be exported in every new shell.

**`.env` wins over the ambient environment**, which is the opposite of the usual
dotenv rule and is deliberate — see [Configuration](#configuration). Every
override is logged to the agent-log pane, so it is never silent.

Then pick **Mastra Agent (dev)** in the agent picker.

There is no build step. Node strips the TypeScript itself, so the file the
server spawns is the file you edit — and because every WebSocket connection
spawns a fresh subprocess, **the dev loop is: save, open a new tab** (**+** in
the tab strip). No watcher, no restart, no `npm run build`.

Logs go to stderr, which the viewer shows in its agent-log pane. `console.log`
is safe: `src/stdio.ts` diverts it there for you.

## Where to edit

| You want to change | Edit |
|---|---|
| What the agent is and how it behaves | `src/mastra.ts` — `instructions`, `model` |
| What it can do | `src/tools.ts` — add a `createTool` and list it in `tools` |
| Which protocol methods it answers | `src/acp.ts` |
| How a Mastra chunk becomes something on screen | `src/bridge.ts` |

Most work is the first two rows. The last two are the harness.

### Adding a tool

```ts
export const grep = createTool({
  id: "grep",
  description: "Search the workspace for a pattern.",   // the model reads this
  requireApproval: false,                                // true ⇒ the user is asked first
  inputSchema: z.object({ pattern: z.string() }),
  execute: async ({ pattern }, context) => {
    const { sessionId, client } = handleFrom(context);   // the live ACP connection
    // ...
  },
});
```

Then add it to the `tools` export. Two things come for free:

- **`requireApproval: true`** raises the viewer's permission prompt before the
  tool runs, and the answer resumes the turn. Nothing else to wire.
- The tool call appears as a card in the conversation, with an icon picked from
  the tool's name (`toolKind` in `src/bridge.ts`).

**Reach the workspace through `client.request(...)`, not `node:fs`.** The server
jails every path to the configured workspace roots and mirrors writes back to the
browser as `_mjx/fs/wrote`, which is what draws the diff. Going straight to disk
escapes the jail and renders nothing.

## How it fits together

```
viewer  ──ndJSON/stdio──▶  src/main.ts  ──▶  src/acp.ts   protocol handlers
                                              │
                                              ├─▶ src/bridge.ts  chunks → session/update
                                              └─▶ src/mastra.ts  the Agent
                                                       │
                                                       └─▶ src/tools.ts ──requests──▶ viewer
```

A prompt turn is a loop, not one pass: an approval-gated tool suspends the run,
the bridge asks the user, and the answer resumes into a new stream that gets
pumped the same way.

## Sessions

A session is a Mastra thread; the directory it was started in is the thread's
`resourceId`. So `session/list` is `listThreads` filtered by that directory, and
the History drawer shows this project's conversations rather than every
conversation in every checkout. Stored in `.data/sessions.db` (gitignored).

Loading a session from a different directory is refused with `-32002` rather
than answered against the wrong workspace.

## Checks

```bash
npm --prefix agents/mastra-acp run typecheck
node agents/mastra-acp/smoke.mjs
```

The smoke test drives the agent over its stdio as a real ACP client — answering
`fs/*` and the permission prompt itself — so it needs no server and no browser.
Without `OPENROUTER_API_KEY` it checks the protocol and reports the
model-dependent checks as skipped; with a key it also covers a real turn, the tool
round-trip, the approval round-trip and replay.

Assertions about streamed text join the chunks before matching. Chunk boundaries
are arbitrary — a model saying `xyzzy` may send `xy` then `zzy` — so matching
against any single chunk fails at random.

The typecheck is not optional decoration: it enforces `erasableSyntaxOnly` and
`rewriteRelativeImportExtensions`, which are what keep the no-build-step trick
working. Code that passes `tsc` here is code Node will run.

## Configuration

Credentials come from `.env` beside this package (gitignored), or from the
environment of the **server**, because a subprocess inherits it. Variables the
file does not mention are left alone.

Where both set the same variable, **the file wins**. That inverts the usual
dotenv convention on purpose: a machine-wide export is incidental to this agent,
while a file sitting beside it was written for it. The failure this prevents is
not hypothetical — a stale `LANGFUSE_PUBLIC_KEY` in a shell routes every trace
into a *different project on the same Langfuse host*, while the exporter reports
success throughout. Each override is logged with a fingerprint of both values, so
the shadowing is visible either way.

See [`.env.example`](.env.example). Nothing about this agent's credentials
belongs in `mjx.toml`.

- `OPENROUTER_API_KEY` — required. The model is reached through OpenRouter;
  Mastra's model router knows the provider and reads this variable itself, so
  there is no provider package to install.
- `LANGFUSE_PUBLIC_KEY` / `LANGFUSE_SECRET_KEY` / `LANGFUSE_BASE_URL` — optional.
  With both keys set, every turn is traced; with neither, tracing is not
  constructed at all and the agent runs exactly as before.

## Known limitations

- **No MCP.** `mcpServers` arriving on `session/new` is ignored.
- **No `session/fork` or `session/resume`.** The capability object omits them, so
  the viewer does not offer the buttons.
- **`run_command` has no timeout.** A command that never exits parks the turn
  until the user cancels it.
- **Prompt content is flattened to text.** Images and audio are named rather than
  passed to the model, and `promptCapabilities` says so.
