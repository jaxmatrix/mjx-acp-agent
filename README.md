# mjx-acp-viewer

[![CI](https://github.com/jaxmatrix/mjx-acp-agent/actions/workflows/ci.yml/badge.svg)](https://github.com/jaxmatrix/mjx-acp-agent/actions/workflows/ci.yml)

**A web transport for the [Agent Client Protocol](https://agentclientprotocol.com).**

ACP standardises how a coding agent talks to the editor driving it — streaming
messages, tool calls, diffs, terminals, permission prompts. In practice it has
exactly one transport: newline-delimited JSON-RPC over a subprocess's stdio.
[Zed](https://github.com/zed-industries/zed), the reference implementation,
constructs no other. A browser cannot spawn a subprocess, so ACP has never had a
web client.

This adds one.

```
  Browser (React + Vite + TS)              Rust server                    Agent subprocess
  ─────────────────────────────           ─────────────────────          ──────────────────
  ACP *client* role                       mjx-acp-server                 claude-acp / kilo /
  @agentclientprotocol/sdk    ◄── WS ──►  relay + client-side   ◄─stdio─► gemini / codex /
  createWebSocketStream                   capability host                mjx-mock-agent
```

One WebSocket = one ACP connection = one agent subprocess. Both hops carry the
same JSON-RPC frames, so the browser is an ordinary ACP client and the agent an
ordinary ACP agent. Neither knows the other is remote.

**Opt-in turn runtime.** Append `?mjxRuntime=1` to the viewer URL and reload
before opening a connection. The browser then rejects overlapping prompts in
the same session while allowing other sessions to continue. This pilot passes
prompt blocks through unchanged and grants no new permissions. Remove the
parameter and reload to return to direct chat. The flag alone does not enable storage.

`runtimeForViewer` accepts an optional trusted application hook configuration.
An enabled runtime snapshots up to 16 hooks and the warning callback at connection
creation. Each hook needs a unique ID (1–64 ASCII letters, digits, `.`, `_` or `-`),
a finite priority and at least one stage callback. Lower priorities run first;
ties keep registration order. Optional `timeoutMs` must be an integer from 1 to
5000 (default 1000). Direct chat skips registration and validation.
Before hooks can block dispatch or prepend separate text blocks (16 KiB total).
Event hooks receive ordered tool completion, tool failure and completed compaction
notifications during a live turn, not tool arguments, output or history replay.
Duplicate terminal IDs count once per turn. After hooks receive the ACP outcome,
observed count and an incomplete flag for observer failure or overflow (128 events).
These are observations, not verification or permission grants. Required preparation errors
block dispatch; optional failures and observer errors produce metadata warnings.
Deadlines bound asynchronous waits, not synchronous code or external side effects.
The viewer registers no hooks by default. No imported code is loaded.
**Task memory → Show turn receipts** keeps only the latest turn ID, type,
outcome, observed event count, incomplete flag and hook warning stages in
memory for this session. Clearing, closing the tab or disconnecting discards it.
This is separate from the durable handoff reservation and does not store text.
Choose **Task memory → Attach checkpoint to each message** to review the
checkpoint and destination. Confirmation enables only that revision in the
current session. **Stop attaching checkpoint** revokes it; dropping the tab,
reloading the page or disconnecting also clears it. A changed checkpoint blocks
ordinary sends until you revoke the old selection and optionally review again.
The built-in `checkpointHook` checks the selected session, server binding and checkpoint revision before
an ordinary prompt. It never retrieves optional sources. Handovers and reviewed
compaction refreshes skip this hook; dispatch rejects any rewrite of those blocks.

**Manual task memory.** Start the server with `--task-store-dir <private-dir>
--task-scope <owner> <bot> <task>` and one configured workspace root. Use an
existing private directory outside the workspace and web root. Open the printed
loopback URL with `?mjxRuntime=1`, connect, then choose **Task memory**. Save
an objective, pinned constraints, next step, checks and unresolved actions.
Reload retrieves the saved revision. All tabs share this server-selected task;
the task store saves no transcript. Automatic inclusion requires the separate
per-session opt-in above.
To transfer context, switch to the destination agent, open **Task memory →
Preview handoff**, review the exact saved block and destination, enter your
message and choose **Send to new session**. This starts a fresh harness-default
conversation, not a bot launch. The destination receives the checkpoint and
message, not the old thread. Resolve any uncertain actions first. Context over
16 KiB is blocked rather than truncated.

The scoped `POST /api/task/handoff` endpoint supports `load` (latest receipt),
`begin` (reserve an intent), `finish` (report a terminal outcome), and
`reconcile` (explicitly clear an uncertain operation after investigation).
Mutations require the current server binding. A pending intent blocks another
reservation even after restart. Receipts are client reports, not proof that a
tool completed an action. The viewer waits for the matching receipt before
sending the prompt. A lost response leaves the outcome uncertain; inspect the
destination before explicitly reconciling. In **Task memory**, reload to see
the latest receipt. If it is uncertain, check the destination session and any
external effects, then choose **Mark reconciled** only after work has stopped.
This clears the pending reservation without sending another prompt. It does
not verify success or undo effects. Never automatically retry a send.
See [SECURITY.md](SECURITY.md) before enabling storage.

**One-shot local retention.** With `--task-store-dir` and `--task-scope OWNER BOT TASK`,
use `--prune-task-history LESSON_DAYS HANDOFF_DAYS CONFIRM_TASK`. Repeat the task ID
for confirmation. Choose positive days or `keep` independently for each category.
For example, `--prune-task-history keep 30 audit` redacts agent and session names
on settled handoffs older than 30 days for the scoped task `audit`. Receipt IDs,
outcomes and pending destinations remain. Lesson pruning deletes superseded versions
older than the cutoff, never the latest version per skill. Sessions pinned to a
removed version cannot restore it. No automatic expiry runs. This does not purge
checkpoints, workflow records, existing exports, backups or remote data.

**Permanent local task retirement.** Stop active work and reconcile pending
handoffs first. With the same workspace configuration, `--task-store-dir` and
`--task-scope OWNER BOT TASK`, add `--retire-task EXPECTED_REVISION CONFIRM_TASK`.
Repeat the exact task ID as `CONFIRM_TASK` and use the current checkpoint revision.
This one-shot operator command removes the local checkpoint, handoff and workflow
history, task counters, lessons and approvals. The task ID cannot be reused in
that scope. Shared bot revisions and project recall exclusions remain. Task API
requests for the retired scope return HTTP 410. When this page receives a 410
it clears task panels, cancels pending task requests and blocks runtime sends.
There is no push notification to idle tabs. Close old tabs and agent sessions:
retirement cannot recall text already disclosed, clear browser copies, erase
backups or delete OpenViking data. This is logical deletion, not secure erasure.

**Optional OpenViking recall.** With task storage and scope configured, add
`--openviking 127.0.0.1:1933 --recall-root viking://resources/reports` (replace
with your trusted local endpoint and authorised subtree). Pipe one line from a
credential manager to the server's standard input, using a read-only key scoped
by OpenViking. Do not put the key in flags, the agent environment or project
files. All local viewers of this server share the grant; this is not user
authentication. Omit both flags to disable recall. JSON POST `/api/task/recall`
accepts only `binding` from the checkpoint response and `query`. It returns up
to five source abstracts, not full documents. No automatic queries or writes.
Provider errors return 503 without disabling the local checkpoint API.
Open **Task memory → Historical context** to search explicitly and inspect
source URIs, abstracts and scores. **Include in handoff** adds only the checked
URI and excerpt to the preview, not the query or score. Sending repeats the
scoped search to confirm availability before and after reservation. A missing
or changed source stops dispatch. **Forget locally** asks for confirmation and clears the results;
search again to verify the exclusion.

`POST /api/task/recall/forget` accepts `binding` and an in-scope `uri`.
It hides the source subtree and parent summaries across bots and tasks for
this owner and project. OpenViking overview and abstract URIs identify the
containing subtree. The exclusion persists locally as path digests, not a copy
of the excerpt. This does **not** delete the provider's data, copies under
other URIs, or content previously disclosed to a viewer or agent.

**Bot definitions.** With the same runtime and storage settings, open **Bot settings**
to create, edit, clone, archive or restore the configured bot. Copy the ID shown
after cloning to select that bot on a later server launch. **Start bot session**
opens a new conversation on the displayed agent using the saved revision.
Existing chats are unchanged. Unsupported modes are blocked, not downgraded.
The session badge reports the mode sent, not the agent's internal prompt.
The revision badge survives a same-tab reload when the relay resumes the same
connection and session storage is available. Only revision references are saved
in the tab; the definition is fetched from the server. A failed lookup blocks
that conversation until restored. New connections do not inherit these pins.

The same operator scope enables JSON POST `/api/task/bot`.
`{"action":"load"}` returns `binding` and `bot` (null until created). Supply
`revision` to load an immutable earlier version. Mutations require that
`binding` plus `expected` (current revision, or zero to create). Use `save`
with a `definition` containing `name`, `mode` and `instructions`, `archive`
with `archived` true or false, or `clone` with a new `name`. A clone returns a
fresh bot ID for a future `--task-scope`; it does not switch the active bot.
These operations store definitions, not live ACP prompt changes.

---

**Optional skill catalog.** With task scope configured, pass `--skills-dir`
pointing at a trusted directory separate from the workspace and served files.
Only use packages you are willing to disclose to all local viewers. Put one
`SKILL.md` under each named directory. Optional YAML `metadata.version` and
`metadata.mjx-requires` are strings; the latter lists comma-separated skill names.
`POST /api/task/skills` accepts `index` for summaries, `resolve` with `binding`
and `requested` names for dependency pins, then `load` with those fields and
`pins` for checked instructions in dependency order. A changed package blocks
loading. Restart to refresh the startup catalog. This API runs no scripts and
never grants permissions or sends instructions to an agent by itself.

A bot API save can include `definition.skills` with `requested` names and the
complete `pins` returned by `resolve`. The server rechecks the graph and files
before saving. Revision history and clones retain the lock, not skill bodies.
In **Bot settings → Browse skills**, select packages and review their pinned
dependencies before saving. Append or strict override is required. The viewer
revalidates the lock before launching or restoring a session and includes
verified instruction bodies in dependency order after the base instructions.
Prompts above 32 KiB are rejected, never truncated. No scripts are run by MJX.

## Sharing a bot

In **Bot settings**, save edits before choosing **Preview export**. Review the
instructions and every locked SKILL.md for sensitive text before choosing
**Download package**. A digest detects changes, not a trustworthy author.

**Import bot package** sends the selected JSON (up to 1 MiB) to the local
server for inspection. **Install as new bot** requires a matching local skill
catalog and creates a fresh ID at revision 1. Record the ID for `--task-scope`;
the active bot does not switch. No history, grants or scripts are installed.
The `/api/task/package` review ticket is single-use and expires after five
minutes. Preview again if it expires.

## Local correction review

**Review repeated failures** checks the last 256 workflow events for the current
checkpoint. Two distinct attempts must have failed the same SHA-256 check with
matching stage, expected artifact and attribution. Observe shows only the failure
code and sample event numbers. Suggest can also show a proposed constraint unless
that text was rejected. **Add to draft** edits the local form only. Review it and
choose **Save as correction** to start the existing correction process.

In **Task memory**, save an edit as a correction, then select **Review correction**.
In Suggest mode, choose one pinned constraint and select **Preview lesson**.
Changing the selection or editing the checkpoint clears the preview. Saving a
correction alone does not request a review.

**Keep proposal** stores a local reference and content digest, not another copy
of the constraint. Repeating this action on the same selection returns its ID.
**Reject proposal** requires confirmation and suppresses identical text for this
task, even if reordered in a later correction. Neither action activates a skill.
`POST /api/task/learning/proposals` is available only in Suggest mode. Use
`retain` with `binding`, `expected` and `constraint`, or `reject` with `binding`
and the retained `id`.

Learning review is off by default. With `--task-scope`, the operator can add
`--learning observe` or `--learning suggest`. `POST /api/task/learning` accepts
`binding`, `expected` (the current checkpoint revision) and an optional
zero-based `constraint` index. Only the current checkpoint explicitly saved as
a correction qualifies. Observe returns its revision without text. Suggest can
also preview the selected constraint as a pending addition (up to 4096 bytes).
The correction flag applies to the checkpoint, not every line: select only a
constraint you intend to review. The endpoint does not persist drafts, send
messages, evaluate suggestions or modify bots, skills or permissions.

### Optional structural lesson checks

After **Keep proposal**, choose **Check lesson** to compare the baseline and
candidate for each target and control. **Evidence details** lists the test suite,
skill and dependency digests. **Recheck evidence** repeats the checks and
compares them with the displayed snapshot. If they differ, the viewer clears
the old results. Matching results never activate a lesson.

With `--learning suggest` and `--skills-dir`, pass `--lesson-checks` a JSON
object with `skill` (the approved package name) and `cases` (2–64 entries).
Each case has a unique `id`, a boolean `target` and a distinct lowercase `sha256`
of one exact, nonblank UTF-8 instruction line without its newline. Include at
least one target and one unrelated control. Use non-sensitive fixtures; command
arguments are visible locally and short lines can be guessed from digests.

`POST /api/task/learning/evaluate` accepts `binding`, retained proposal `id`
and optionally the previous `evidence_digest` as `reviewed_digest`. A mismatch
returns HTTP 409. The server rechecks the startup dependency lock, compares the selected
skill body before and after the proposed addition and returns case results,
pins and digests. Targets must change from absent to present and controls must
remain present. This tests document contents, **not agent behavior**. Results
are snapshots, not approval. No skill files are written.

For an eligible lesson, inspect the proposed text and results. To record approval,
run `mjx-acp-server` locally with the same configuration, task store, scope,
skills directory, `--learning suggest` and identical `--lesson-checks` JSON,
adding `--approve-lesson PROPOSAL_ID OWNER_DIGEST`. Use **Owner review** in
Evidence details, not the temporary Snapshot digest. This one-shot command
reruns the checks and exits without starting a listener or activating the lesson.
There is no browser approval route. Local access to the operator account and
private store is the trust boundary, not the digest or the owner label.

To activate an approved lesson in the task store, replace the approval flag with
`--activate-lesson PROPOSAL_ID OWNER_DIGEST EXPECTED_VERSION`. Use `0` for the
first activation, then the version printed by the most recent rollback. The
command repeats the checks and stores the selected instruction text and pins
in the private database. It never edits the shared skill directory.

Use `--rollback-lesson SKILL EXPECTED_VERSION` with the same task scope, store
and workspace to record a new base version. Rollback does not require learning
or access to the skill directory. It preserves earlier versions and their text.
Stale versions fail. In Suggest mode with `--skills-dir`, the local endpoint
`POST /api/task/learning/version` accepts `binding` and `skill` for the latest
version, or an additional `pin` with `version` and `digest` for an exact read.
It returns the verified instruction body, resolved pins and whether that lesson
is currently active. Rollback preserves historical reads; rejection blocks them.
In **Bot settings**, a saved bot with one requested skill (plus its locked
dependencies) can use **Start with active lesson**. Review the skill text and
confirm the destination before launch. Ordinary launches still use the base
skill. Reload and resume use the original version and digest, not the latest
lesson; missing or rejected pins block restoration.

## Local workflow outcome report (optional)

As the database operator, run `uv run --no-project scripts/outcome_report.py DATABASE OWNER BOT PROJECT TASK`
against a trusted schema 6–12 database. Pass `--all-tasks` instead of `TASK` to
aggregate across all tasks for `(OWNER, BOT, PROJECT)` without bleeding runs across
tasks. Optional filters `--task-class`, `--agent` and `--revision` narrow runs after
run grouping so retry and recovery counts stay intact. The IDs filter the scope; they
are not access controls. The separate process reads at most 100,000 committed workflow
events (refusing larger reports), closes SQLite and aggregates workflow metadata in
memory using DuckDB. It does not copy bot instructions or conversation text.

Each first-stage start counts once. Only completed plans count as verified passes;
explicit failures count as failures. `cancelled` and `interrupted` runs are reported
separately from `unknown` (all other endings). `pass_rate` excludes non-decided runs
and is `null` without decided runs, paired with `pass_rate_status` (`"not enough evidence"`
or `"computed"`). Top-level `evidence_kind` is always `"observational"`. `verification_retries`
counts rechecks after a block, including those that produced evidence but stayed blocked.
`verification_recoveries` counts only those that reached verified or awaiting
approval. Missing artifacts produce no verification evidence and do not count
as completed rechecks.
These are historical observations, not controlled comparisons or proof of current
artifact validity. Schema 7 adds task-wide `recall_failures` and the subset
`recall_timeouts` since upgrade. Only counts are retained, not queries or results.
Invalid requests are excluded. Schema 6 omits these fields. Schema 8 counts
only checkpoint updates explicitly marked `"correction": true` in a save
request. In **Task memory**, edit an existing checkpoint and choose **Save as
correction** to mark just that revision. This does not send a message or change
bot instructions. Ordinary saves and migrated receipts are not corrections. Replaying
the same event cannot relabel it. Workflow `start` requests may include
`attribution` with `agent`, `bot` and `revision`. MJX checks the scoped bot
revision and keeps that reference across stages. The agent ID is client-reported,
not verification evidence. In **Task memory → Workflow verification**, select
**Start with attribution** to record the connected session’s agent ID, bot ID
and pinned revision. **Start stage** remains unattributed. If any run is
attributed, `by_attribution` groups outcomes by starting agent, bot revision and optional
lesson pin, with a separate null group for unattributed runs. Lesson runs show
the effective skill digest, not the base digest. Each group lists historical
skill names, versions and digests in lock order. `skills: null` means the revision
is unavailable or unknown; `[]` means no skills were pinned. Each run counts
once regardless of dependencies. Corrections and recall counters stay task-wide.

Either start button accepts an optional **Task class** such as `audit.v1`
(`task_class` in the API; 1–64 ASCII letters, digits, dots, underscores or hyphens).
Use non-sensitive labels: the label is stored with the run and printed in reports.
It cannot change between stages or affect verification. If any run has a class,
`by_task_class` reports a separate breakdown with a null group for unlabeled runs.
Do not add it to `by_attribution`: both describe the same runs.

## Exact-file workflow gate

With `--task-scope` configured, add `--verify-artifact report.txt` and
`--expected-sha256 <trusted-64-hex-digest>` to check a known output. The path
is relative to the workspace root. This checks byte identity only, not the
meaning of an arbitrary report. Only regular files up to 64 MiB are supported.

In runtime mode, save a checkpoint and open **Task memory → Workflow verification**.
Start the stage, submit it for verification, then choose **Verify file**. If the
file is missing or changed, correct it and verify again. **Complete stage** is
only offered after verification. Cancelling a stage does not cancel an agent turn.

Alternatively, pass `--workflow-plan` with a JSON array of 1–32 distinct
artifacts in order. Each object requires `file` and `sha256` and can set
`approval` to true. Do not combine with `--verify-artifact`. After verification,
protected stages require an explicit `approve` API action before `complete`.
The server checks the file again on both actions. Completing an intermediate
stage starts the next stage, not an agent turn. A changed plan blocks old
attempts. Approval is a local operator action, not authenticated proof of
identity; use only with trusted users and processes.

POST `{"action":"load"}` to `/api/task/workflow` for the current state. Send
`start`, `submit`, `verify`, `complete`, `cancel` or `fail` with the returned
`binding` and `expected` sequence. Start requires a saved checkpoint. Submit
only requests verification; the server reads the file at verification and
again at completion. Evidence expires after five minutes. A missing or changed
file blocks progress. Correct the file and verify again. This optional gate
controls workflow status, not the agent's ability to edit files.

## Local pilot check

After `cargo build --locked --workspace`, run `npm --prefix web run pilot:local`
with Node 24+ and the same absolute `CARGO_TARGET_DIR` if customised. This uses
an isolated database and disposable loopback servers. It times two checkpoint
reads and compilations, a durable handoff reservation and the runtime path up
to dispatch. It checks unique pins across restarts and four scopes. `local-v2`
also tests the opt-in ordinary-message checkpoint hook against the same preview.
The first five samples per scope and path are warmups; the next 25 count towards
separate 200 ms p95 thresholds for handoff and automatic context. Stage timings
include the durable reservation; individual percentiles are not additive.
This excludes the UI, agent session creation, provider recall,
model calls and receipt finalisation. It is not a live harness compatibility test.

## Quick start

```bash
./scripts/demo.sh
```

Builds both halves, starts the server on <http://localhost:4321>, and opens it.
Needs no credentials and no network.

Pick **Mock Agent** and ask it anything. It scripts a full turn — a thought
block, streaming text, a file read, a plan, a diff, a permission request, a live
terminal, and a form to fill in — so every UI surface is exercised out of the
box. It also starts with one conversation already behind it, so **History** has
something to open before you have had a second one. Open a few at once — **+**
in the tab strip opens the agent picker again: pick a new agent for another
socket, or the same one for another blank conversation (focused when it opens).
**New** in the history also starts a conversation on this agent, and every tab
keeps running whether or not it is the one on screen. It genuinely
reads and rewrites `demo/workspace/stats.js` and genuinely runs `node --test`
against it, so the green test run at the end is real, not staged.

Then pick a real agent from the same list.

## How it works

The server is a **relay with exactly four interception points**. Everything else
passes through untouched — including frames it cannot classify, because a relay
that only forwards what it understands breaks the day either peer speaks a newer
protocol version.

**1. `initialize`, on its way to the agent.** The browser declares what it can
do, which is very little: it has no filesystem and cannot start a process. The
server merges in `fs.readTextFile`, `fs.writeTextFile` and `terminal` before
forwarding, because those live on its side. Without this the agent would never
call them at all.

**2. `fs/*` and `terminal/*`, on their way from the agent.** Never forwarded.
The server answers them against the workspace and replies directly. Files are
read and written through a jail that canonicalises paths first, so `..` and
symlinks are resolved before the containment check. Terminals get a real PTY,
because test runners and build tools change their output when stdout is not a
TTY, and the point is to show what a terminal would show.

**3. The MCP servers, added on the way to the agent.** `mcpServers` is the ACP
client's field to fill, and the browser sends it empty — the servers are
configured in `mjx.toml`, on this side. So the server merges them into
`session/new`, `session/load`, `session/fork` and `session/resume` as they pass,
by name, so a client that configures its own keeps it. See
[Configuration](#mcp-servers).

**4. `mcp/*`, on its way from the agent — when, and only when, something is
configured `transport = "acp"`.** Then this server spawns the MCP server and
holds it, and the agent reaches it through `mcp/connect` and `mcp/message`
without ever being told the command or its environment. With nothing configured
these are forwarded like everything else, which is honest: the browser does not
implement them.

That leaves the UI with a blind spot — it never sees the traffic the server
answered — so every outcome is mirrored back over an `_mjx/*` extension
notification. ACP routes any `_`-prefixed method to its extension mechanism, so
these coexist with the protocol rather than colliding with it.

| Method | Direction | Carries |
|---|---|---|
| `_mjx/agent/info` | → browser | which agent started, its command line and cwd, and the id to resume it with |
| `_mjx/agent/stderr` | → browser | the agent's diagnostics, so a crash is visible |
| `_mjx/terminal/created` | → browser | a terminal exists, before any of its output |
| `_mjx/terminal/output` | → browser | incremental PTY bytes, base64 |
| `_mjx/terminal/exit` | → browser | exit code or signal |
| `_mjx/fs/wrote` | → browser | a file changed, with before and after |
| `_mjx/inspector/frame` | → browser | a frame the browser never saw, for the inspector |
| `_mjx/session/replay` | → server | give me the thread state you folded |
| `_mjx/session/turn_ended` | → browser | a turn started on an earlier socket has finished |
| `_mjx/connection/taken_over` | → browser | another tab attached; this socket is closing |

`_mjx/*` is between the browser and this server only. An agent never receives
one.

### Reloading, and agents that outlive the socket

Closing a tab is not quitting an editor, so the agent does not die with the
socket. It keeps running, along with the thread the server folded and any
terminals it started, and the browser is given an id on `_mjx/agent/info` to
come back with as `?resume=`. On the way back the server answers `initialize`
and `session/new` from what the agent said the first time — so the reload gets
the session it already had rather than a second one beside it — and the browser
replaces its thread from `_mjx/session/replay`.

Three consequences worth knowing:

- **A turn that was running keeps running.** A question the agent asked and the
  departed browser never answered is put to the browser that replaces it, which
  is what stops a reload during a permission prompt parking the agent forever.
- **A second tab takes over rather than being refused.** On a reload the new
  socket can arrive before the old one's close has been processed, so refusing
  would make an ordinary refresh fail. The displaced tab is told, and offers to
  take it back.
- **An open form comes back twice, and lands once.** A pending
  `elicitation/create` is both carried in the replayed thread and re-asked over
  the new socket. Neither alone works: the thread is what makes the question and
  its answer part of the conversation, and the re-ask is what makes it
  answerable, since a browser cannot respond to a request the connection it is
  holding never received. The browser matches them by JSON-RPC id.
- **Anything the handshake announced is announced as of when it started.**
  Session modes and config options — the model selector among them — arrive on
  the `session/new` response, and after a reload that response is a recording.
  So the server folds them into the thread as well, and the sidebar reads the
  model actually in effect from the replay rather than from the handshake.

An agent nobody comes back to is reaped after `[server] resume_ttl_secs`, five
minutes by default; `0` turns the whole thing off. `GET /api/connections` shows
what is currently pooled — without the ids, since a connection id is the
capability to talk to a running agent and nothing authenticates that endpoint.

### Session history

An agent that keeps its conversations can offer them back. `claude-acp` and
`kilo` advertise `loadSession` and `sessionCapabilities: { list, delete, fork,
resume, close }`; most of the registry advertises none of it. So the history
drawer is built from what the connected agent said in `initialize` and nothing
else — every button is one capability, and an agent that lists but cannot fork
gets no Fork.

The relay forwards all six untouched. The session lifecycle is not intercepted:
what
the server adds is the *fold*, because it keeps a thread per session and a
`session/load` replays a whole conversation back as `session/update`
notifications. Those arrive **during** the call, before its response, so both
sides empty that session's thread before the request goes out. Otherwise the
replay lands on top of what was already there — every message twice, and three
times after the next load.

Two smaller consequences:

- **The tab remembers every conversation it has open.** A reload still has its
  `session/new` answered from the recording made when the connection started,
  which is what makes resuming transparent to an ordinary ACP client — but that
  is only one of the conversations on screen, and the relay has no way to know
  about the rest. So the browser sends exactly one `session/new` and then one
  `_mjx/session/replay` per conversation it remembers: every later `session/new`
  reaches the agent, and asking once per tab would leave a real, empty session
  behind for each of them on every reload. One that the server has no thread for
  has been deleted or reaped; it costs that tab and not the others.
- **`session/update` is folded into the conversation it names.** A fork leaves
  the original running, and the viewer keeps several open deliberately, so all of
  them are live on one connection at once.

A session belongs to the directory it was started in, and an agent's history
spans every project it has been used in — so a load, resume or fork carries
*that session's* `cwd`, not this connection's. Sending the wrong one is refused
with `-32002`, which reads as if the conversation were missing when it is only
somewhere else. Opening one from another directory works; the drawer marks it,
because the workspace the server reads and writes through is still this
connection's, so files outside it will be refused.

`session/delete` removes a conversation; `session/close` only frees what it is
holding and leaves it listed. `session/resume` picks one back up *without*
replaying it, so the thread comes from the server's fold rather than the agent.

### Two thread models, pinned together

Both sides fold the `session/update` stream into a renderable thread: the server
in `crates/mjx-acp-thread` (a GPUI-free port of Zed's `acp_thread`) and the
browser in `web/src/acp/thread.ts`. The rules are subtle — when two streamed
chunks are the same message, when a tool call is new rather than an update,
which fields a partial update may overwrite — so both are folded through the
same recorded turn, `fixtures/session-updates.jsonl`, and asserted against the
same numbers. Two implementations of the same rules are only worth having if
something notices when they disagree.

Two entry kinds cannot be covered that way, because they arrive as *requests*
rather than as updates and so can never appear in a recorded notification
stream. For elicitations the Rust model writes
`fixtures/session-elicitations.json` instead and the browser reads it back
through its replay adapter, which pins the serialization the same way.

`MentionUri` — what an `@`-mention points at — is ported twice for the same
reason, and pinned the same way by `fixtures/mention-uris.json`. It is not a
folding rule but a parser, and the place two ports of a URI parser drift is
percent-encoding: Rust's `Url::set_path` and the WHATWG `pathname` setter do not
escape the same set, so the browser builds its URIs by hand and the fixture
holds the two to the same 49 answers.

## Agents

Anything in the [ACP registry](https://agentclientprotocol.com/registry) that
ships via `npx` or `uvx` is offered automatically — 39 agents at time of
writing. The picker shows the command it will run and explains what it can't
start rather than hiding it.

| Agent | How it starts | Setup |
|---|---|---|
| `mock` | the binary in this repo | none — this is the demo agent |
| `claude-acp` | `npx @agentclientprotocol/claude-agent-acp` | none, if the `claude` CLI is already signed in |
| `kilo` | `kilo acp` | whatever `kilo auth` needs |
| `gemini`, `codex-acp`, +30 more | `npx …` / `uvx …` from the registry | their own credentials |

Agents published only as a binary download are offered with an Install button:
the archive is fetched into `cache_dir`, checksummed when the registry provides
a `sha256`, and extracted. Nothing is downloaded until you ask — see
[SECURITY.md](SECURITY.md).

## Agent authentication

Most registry agents will not start until they have credentials. They say so in
`initialize`, by advertising `authMethods`, and then answer `session/new` with
`-32000` until one has been used.

The viewer reads both. Instead of a connection failure it shows a panel naming
every method the agent offered, which variables each wants and whether they are
set, the documentation link the agent supplied, and — where nothing is
configured — why each provider passed on it. An agent that needs an API key you
have not set says so by name.

**These credentials are the server operator's, not any viewer's.** They come
from the environment the server was started in and from `mjx.toml`, and every
browser attached acts as that one operator. Values never travel to the browser;
only names and reasons do.

How an agent gets them is pluggable. `[[auth_providers]]` entries are tried in
order, and the first that can handle a method is the one that does:

```toml
# An API key, given to the agent when it starts.
[[auth_providers]]
name = "anthropic"
kind = "env"
agents = ["claude-acp"]           # absent = every agent
env_from = { ANTHROPIC_API_KEY = "ANTHROPIC_API_KEY" }

# An interactive login, run in a PTY you can type into from the browser.
[[auth_providers]]
name = "interactive"
kind = "terminal"
```

An `env` provider contributes at spawn, because a process inherits its
environment when it starts — a variable set after that reaches the agent only on
the next connection, which is what the panel tells you. A `terminal` provider
runs **the agent's own binary** with the arguments the agent asked for; nothing
outside the server ever chooses what runs.

## Configuration

Everything in `mjx.toml` has a working default; the file is optional and a
partial file is fine. Paths resolve relative to the file, not the working
directory.

```toml
[server]
bind = "127.0.0.1:4321"      # loopback by design — see SECURITY.md

[workspace]
roots = ["demo/workspace"]   # the fs jail, and the cwd choices in the picker

[registry]
url = "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json"
cache_dir = ".mjx-cache"     # the catalog still works offline from this

[[agents]]                   # shadows the registry entry with the same id
id = "kilo"
name = "Kilo"
command = "kilo"
args = ["acp"]

[[mcp_servers]]              # offered to every agent this server starts
name = "git"
command = "npx"              # a bare name resolves on PATH; "./x" against this file
args = ["-y", "@modelcontextprotocol/server-git"]
env_from = { GITHUB_TOKEN = "GITHUB_MCP_TOKEN" }   # read from the environment
```

Configured agents lead the picker, in the order you wrote them.

### MCP servers

The browser is the ACP client, so `mcpServers` is nominally its to fill in — but
the servers are configured here, their paths resolve against this file, and their
credentials must not travel to a browser to be sent straight back. So the server
adds them to `session/new`, `session/load`, `session/fork` and `session/resume`
on the way past, merging by name so a client that configures its own keeps it.

`transport` is one of:

| `transport` | Who connects to it | Fields |
|---|---|---|
| `stdio` (default) | the agent | `command`, `args`, `env`, `env_from` |
| `http`, `sse` | the agent | `url`, `headers`, `headers_from` |
| `acp` | **this server** | `command`, `args`, `env`, `env_from` |

Only `stdio` is mandatory for an agent. An `http`, `sse` or `acp` server is
dropped for an agent that did not declare that transport in `mcpCapabilities`,
with the reason shown in the sidebar — an agent silently discards `mcpServers`
entries it does not understand, so nothing else would say so.

`acp` is MCP-over-ACP: this server spawns the MCP server and holds it, and the
agent reaches it through `mcp/connect` and `mcp/message`. It is offered as a name
and nothing else, so the command, its environment and therefore its credentials
never reach the agent — and an agent that could not spawn it (sandboxed, or
elsewhere) can still use it. Stdio commands only; the streamable-HTTP MCP
transport is not implemented here.

`env_from` and `headers_from` name an environment variable rather than holding a
token, so a working configuration can be committed. A variable that is not set
leaves that server configured but unoffered, with the reason in the sidebar.

## Development

```bash
cargo test   --workspace          # 338 tests
cargo clippy --workspace --all-targets
npm --prefix web test             # 191 tests
npm --prefix web run typecheck

npm --prefix web run dev          # hot reload against a `cargo run` server
```

Three test tiers, described in [CONTRIBUTING.md](CONTRIBUTING.md):

- **Unit** — frame parsing, request↔method correlation, the thread fold, the
  line diff, the filesystem jail.
- **Fixture parity** — both thread models folded through the same recorded turn.
- **End-to-end** — `crates/mjx-acp-server/tests/relay.rs` starts the real server
  on a real port, connects a real WebSocket, and drives the real mock agent
  through a real PTY.

Against a running server, over the browser's own code path:

```bash
node web/scripts/smoke.mjs              # drive a full turn and check every surface
node web/scripts/capture-fixture.mjs    # re-record fixtures/session-updates.jsonl
```

The browser is not optional as a test surface. Node's `ws` is lenient where a
browser is strict, and real bugs have only ever shown up in Chromium.

## Layout

| Path | What |
|---|---|
| `crates/mjx-acp-core` | JSON-RPC frames, ACP v1 method names, request↔method correlation, the `_mjx/*` vocabulary |
| `crates/mjx-acp-thread` | The thread model — a GPUI-free port of Zed's `acp_thread` |
| `crates/mjx-agent-catalog` | ACP registry fetch and agent command resolution |
| `crates/mjx-workspace` | Filesystem jail and PTY terminal manager |
| `crates/mjx-agent-auth` | Pluggable providers for an agent's own credentials |
| `crates/mjx-mcp` | An MCP server this process holds open, for MCP-over-ACP |
| `crates/mjx-acp-server` | The relay: static assets, `/api/*`, `/ws`, and the pool of running agents |
| `crates/mjx-mock-agent` | Scripted credential-free agent, for the demo and the tests |
| `web/` | The browser client; `web/src/acp/` is protocol-only and React-free |
| `demo/pristine/` | The demo's source project, copied to the ignored `demo/workspace/` |
| `fixtures/` | The recorded turn, the mention URIs, the elicitation shapes, and a registry snapshot |
| `reference/` | Where the local-only Zed copy goes. Git-ignored. |

## Known limitations

- **A reload keeps the conversations, but not the terminal scrollback.** The
  agent outlives the socket, so refreshing rejoins the same agent and every
  conversation that was open on it, and a turn that was running carries on. What
  a terminal printed before the reload is gone, though: that lives in the
  workspace rather than in the thread the server folds. Within one page it now
  survives opening another conversation and coming back, which it did not before
  — the scrollback is held by the connection rather than by a thread a replay
  replaces.
- **Conversations are tabs, not panes.** Several are open and live at once, one
  is drawn at a time, and the strip marks the ones still working. Showing two
  side by side is a window-manager job and is not done here.
- **Nothing guarantees an agent works on two conversations at once.** The relay
  forwards concurrent prompts and attributes the answers correctly, but an agent
  is free to serialise them internally, and several do.
- **A dropped connection is retried with backoff.** A network blip schedules
  reconnects (0.5s → 15s cap) and rejoins the same agent via its resume id. Closing
  the last tab stops retries; another tab taking the agent over still needs
  "Take it back".
- **A terminal the agent started is display-only.** ACP gives a client no way to
  type into one, so neither does this. The exception is a login terminal the
  server opened for an auth method, which is the only place keystrokes go
  anywhere — see [Agent authentication](#agent-authentication).
- **Binary-only registry agents need an Install click.** Archives for this host
  are fetched into `cache_dir` on demand (checksummed when the registry provides
  a `sha256`). Agents with no binary for this OS still need a manual
  `[[agents]]` entry.
- **A form's half-filled answer does not survive a reload.** The question and
  what was finally answered do — they are part of the thread — but text typed
  into a form and not yet sent is browser-local and goes with the page.
- **Session history is only as good as the agent's.** Everything in the drawer
  comes from `session/list`; an agent that does not keep conversations has none,
  and the drawer is not offered at all. `additionalDirectories` on a load or a
  fork is not sent, and pagination is a "load more" rather than infinite scroll.
- **Only three kinds of mention can be *made*.** `@` offers a file, a directory
  or a URL — everything the browser has a source for. The other ten `MentionUri`
  variants (a symbol, a selection, a diagnostic set…) parse and render, because
  an agent may send one, but nothing here makes one: that needs an editor.
- **A mention chip is not clickable.** Clicking it should open the file it
  names, and there is no editor here to open it in.
- **A mention is always a `resource_link`, never embedded content**, even when
  the agent advertises `embeddedContext`. The browser cannot read a file to
  embed it; the server could, but that would be another interception and it needs
  its own reason written down.
- **The composer shows the raw `[@name](uri)` while you type.** The text is the
  model, the way Zed's is; the sent message shows a chip.
- **The file picker is not `.gitignore`-aware** and is capped at 500 entries. A
  `.env` under a workspace root is offered by name. See
  [SECURITY.md](SECURITY.md).
- **MCP-over-ACP hosts stdio servers only.** An `acp`-transport entry runs a
  command; the streamable-HTTP MCP transport is a subsystem of its own.
- **MCP servers cannot be chosen per session** from the UI. The list is per
  connection, from `mjx.toml`, which is read at startup — changing it needs a
  restart.
- **`mcp/*` is forwarded when nothing is configured to be hosted here.** An agent
  that reaches for MCP-over-ACP uninvited is talking to a browser that does not
  implement it, and gets `method not found`. That is the truth: pretending
  otherwise would leave the agent's request parked forever on the re-ask list.
- **No authentication.** See below.

## Security

There is **no authentication**, deliberately, so the demo works with no setup.
The consequence is blunt: anyone who can reach the port can read your files and
run commands as you. The server binds `127.0.0.1` only and refuses a non-loopback
address without an explicit flag; the filesystem is jailed to the configured
roots. Terminals are **not** sandboxed. Read [SECURITY.md](SECURITY.md) before
exposing it to anything.

## License

**GPL-3.0-or-later.** This project ports code from
[Zed](https://github.com/zed-industries/zed), which is GPL-3.0-or-later, so the
copyleft carries over. Every ported piece names its origin in a doc comment; see
[NOTICE](NOTICE) for the full attribution.

The Agent Client Protocol SDKs it depends on are Apache-2.0.
