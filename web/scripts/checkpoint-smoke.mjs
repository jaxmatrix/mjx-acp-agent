// Run after cargo build --workspace and npm --prefix web run build.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { once } from "node:events";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { serverOrigin, stopServer } from "./test-server.mjs";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright";

const repo = fileURLToPath(new URL("../../", import.meta.url));
const bin = resolve(process.env.CARGO_TARGET_DIR ?? join(repo, "target"), "debug");
const exe = (name) => join(bin, name + (process.platform === "win32" ? ".exe" : ""));
const dir = await mkdtemp(join(tmpdir(), "mjx-checkpoints-"));
let server, browser;
const searches = [];
const provider = createServer(async (req, res) => {
  let body = "";
  for await (const chunk of req) body += chunk;
  const search = JSON.parse(body);
  searches.push(search);
  assert.equal(req.url, "/api/v1/search/search");
  assert.equal(search.target_uri, "viking://resources/audit");
  if (search.query === "offline") return res.writeHead(503).end();
  res.writeHead(200, { "Content-Type": "application/json" });
  res.end(JSON.stringify({ status: "ok", result: { resources: [
    { context_type: "resource", uri: `viking://resources/audit/${search.query === "totals" ? "note" : "other"}`, score: 0.87,
      abstract: search.query === "unstable" && searches.filter(s => s.query === "unstable").length > 1 ? "Changed" : "Compare approved totals" },
    { context_type: "resource", uri: "viking://resources/unrelated", abstract: "Unrelated private note" },
  ] } }));
});
try {
  provider.listen(0, "127.0.0.1");
  await once(provider, "listening");
  await mkdir(join(dir, "private"));
  await mkdir(join(dir, "workspace"));
  for (const [skill, requires] of [["review", "verify"], ["verify", ""]]) {
    const folder = join(dir, "skills", skill);
    await mkdir(folder, { recursive: true });
    await writeFile(join(folder, "SKILL.md"), `---\nname: ${skill}\ndescription: Use ${skill}\nmetadata:\n  version: '1.0'\n  mjx-requires: '${requires}'\n---\nPrivate ${skill} instructions`);
  }
  await writeFile(join(dir, "mjx.toml"), `[workspace]
roots = ["workspace"]
[registry]
url = "http://127.0.0.1:1/offline"
[[agents]]
id = "mock"
name = "Mock"
command = ${JSON.stringify(exe("mjx-mock-agent"))}
args = ["--mock-append"]
`);
  const lessonArgs = [
    "--skills-dir", "skills", "--task-store-dir", "private", "--task-scope", "tester", "reviewer", "check",
    "--learning", "suggest",
    "--lesson-checks", JSON.stringify({ skill: "review", cases: [
      { id: "totals", target: true, sha256: "e88c192c714d4d59c8abf0a77e33ea8846ec5b80d45bad597a0cdb1e9f95e110" },
      { id: "original", target: false, sha256: "20f448e111c4cae1bf654d52e4ecf0a0f5406a710b11d87d1e5a991d202b8191" },
    ] }),
  ];
  const decide = async (...args) => {
    const child = spawn(exe("mjx-acp-server"), [...lessonArgs, ...args], { cwd: dir, stdio: "inherit", timeout: 30000 });
    const [code] = await once(child, "exit");
    assert.equal(code, 0, args[0]);
  };
  server = spawn(exe("mjx-acp-server"), ["--bind", "127.0.0.1:0", "--web-dir", process.env.MJX_SMOKE_WEB_DIR ?? join(repo, "web/dist"),
    ...lessonArgs,
    "--workflow-plan", JSON.stringify(["report.txt", "review.txt"].map((file, index) => ({
      file, approval: index === 1, sha256: "2687f86ed6784b8a5fca36e6c468e12aa44dc3c7e8137e3160d1a95079bdcd02",
    }))),
    "--openviking", `127.0.0.1:${provider.address().port}`, "--recall-root", "viking://resources/audit"],
  { cwd: dir, stdio: ["pipe", "pipe", "inherit"], env: { ...process.env, MJX_LOG: "info" } });
  const ready = serverOrigin(server, Number(process.env.MJX_SMOKE_TIMEOUT_MS ?? 15000));
  server.stdin.end("fixture-only\n");
  const origin = await ready;
  browser = await chromium.launch({ channel: process.env.MJX_BROWSER_CHANNEL, executablePath: process.env.MJX_BROWSER_PATH });
  const page = await browser.newPage();
  page.setDefaultTimeout(Number(process.env.MJX_SMOKE_TIMEOUT_MS ?? 8000));
  const frames = [];
  page.on("websocket", socket => socket.on("framesent", ({ payload }) => {
    const frame = JSON.parse(payload.toString());
    if (frame.method) frames.push(frame);
  }));
  const handoffs = [];
  page.on("request", request => {
    if (request.url().endsWith("/api/task/handoff")) handoffs.push(request.postDataJSON());
  });
  const requests = [];
  page.on("request", (request) => {
    if (request.url().endsWith("/api/task/checkpoint")) requests.push(request.postDataJSON());
  });
  await page.goto(origin);
  await page.locator('[data-agent-id="mock"]').first().click();
  const connected = () => page.locator('[data-testid="composer-input"]:not([disabled])').waitFor();
  await connected();
  const button = (name) => page.getByRole("button", { name, exact: true });
  assert.equal(await button("Task memory").count(), 0);
  assert.equal(await button("Bot settings").count(), 0);
  await page.goto(origin + "/?mjxRuntime=1");
  await connected();
  assert.equal(requests.length, 0);
  await button("Bot settings").click();
  const name = page.getByLabel("Bot name", { exact: true });
  await name.fill("Reviewer");
  await page.getByLabel("Prompt mode").selectOption("override");
  await page.getByText(/does not advertise override/).waitFor();
  assert.equal(await button("Save bot").isDisabled(), true);
  await page.getByLabel("System instructions").fill("Verify totals");
  await button("Browse skills").click();
  const review = page.getByRole("checkbox", { name: "review", exact: true });
  await review.click();
  await page.getByText(/verify · 1.0 · required by review/).waitFor();
  assert.equal(await review.isChecked(), true);
  await button("Save bot").click();
  await page.getByText("Saved bot revision 1").waitFor();
  await button("Preview export").click();
  await page.getByText(/Private verify instructions/).waitFor();
  const downloading = page.waitForEvent("download");
  await button("Download package").click();
  const file = await (await downloading).path();
  await page.getByLabel("Import bot package").setInputFiles(file);
  await button("Install as new bot").click();
  await page.getByText(/Installed new bot/).waitFor();
  assert.equal(await name.inputValue(), "Reviewer");
  console.log("PASS: reviewed package round trip without switching the active bot");
  await page.reload();
  await connected();
  await button("Bot settings").click();
  await page.getByText("Loaded bot revision 1").waitFor();
  assert.equal(await page.getByLabel("System instructions").inputValue(), "Verify totals");
  await name.fill("Senior reviewer");
  await button("Save bot").click();
  await page.getByText("Saved bot revision 2").waitFor();
  await page.getByLabel("Clone name").fill("Independent reviewer");
  await button("Clone bot").click();
  await page.getByText(/Created clone/).waitFor();
  assert.equal(await name.inputValue(), "Senior reviewer");
  await button("Archive bot").click();
  await button("Restore bot").waitFor();
  assert.equal(await name.isDisabled(), true);
  await button("Restore bot").click();
  await page.getByText("Restored bot revision 4").waitFor();
  assert.equal(await name.isEnabled(), true);
  const startBot = button("Start bot session");
  assert.equal(await startBot.isDisabled(), true);
  await page.getByLabel("Prompt mode").selectOption("default");
  await page.getByLabel("System instructions").fill("");
  assert.equal(await button("Save bot").isDisabled(), true);
  await page.getByText(/verify · 1.0 · required by review/).waitFor();
  await button("Remove skills").click();
  assert.equal(await startBot.isDisabled(), true);
  await button("Save bot").click();
  await page.getByText("Saved bot revision 5").waitFor();
  await startBot.click();
  await page.getByText("Senior reviewer · r5 · harness default").waitFor();
  await button("Bot settings").click();
  await name.fill("New version");
  await button("Save bot").click();
  await page.getByText("Saved bot revision 6").waitFor();
  await button("Close").click();
  await page.getByText("Senior reviewer · r5 · harness default").waitFor();
  console.log("PASS: bot lifecycle, incompatible and dirty launch blocked, pinned session after edit");
  await button("Task memory").click();
  const pins = page.getByLabel("Pinned constraints");
  await pins.fill("Keep original\nReview copy");
  await page.getByLabel("Objective").fill("Check report");
  assert.equal(await button("Save as correction").count(), 0);
  await button("Save checkpoint").click();
  await page.getByText("Saved revision 1").waitFor();
  const workflow = page.getByText("Workflow verification", { exact: true });
  await workflow.click();
  const phase = (text) => page.getByTestId("workflow-phase").getByText(text, { exact: true }).waitFor();
  await phase("Ready");
  await button("Start stage").waitFor();
  const taskClass = page.getByLabel("Task class (optional)");
  await taskClass.fill("private words");
  assert.equal(await button("Start stage").isDisabled(), true);
  assert.equal(await button("Start with attribution: mock · reviewer r5").isDisabled(), true);
  await taskClass.fill("audit.v1");
  const starting = page.waitForRequest(r => r.url().endsWith("/api/task/workflow") && r.postDataJSON().action === "start");
  const [startRequest] = await Promise.all([starting, button("Start with attribution: mock · reviewer r5").click()]);
  assert.equal(startRequest.postDataJSON().task_class, "audit.v1");
  assert.deepEqual(startRequest.postDataJSON().attribution, { agent: "mock", bot: "reviewer", revision: 5 });
  await phase("Running");
  await button("Refresh stage").click();
  await page.getByText("Reported at start: mock · reviewer r5", { exact: true }).waitFor();
  await button("Submit for verification").click();
  await phase("Awaiting evidence");
  assert.equal(await button("Complete stage").count(), 0);
  await button("Verify file").click();
  await phase("Blocked");
  await page.getByText(/Artifact unavailable/).waitFor();
  const report = join(dir, "workspace", "report.txt");
  await writeFile(report, "approved");
  await button("Verify file").click();
  await phase("Verified");
  await writeFile(report, "changed");
  await button("Complete stage").click();
  await phase("Blocked");
  await page.getByText(/Artifact changed/).waitFor();
  await writeFile(report, "approved");
  await button("Verify file").click();
  await phase("Verified");
  await button("Complete stage").click();
  await phase("Running");
  assert.match(await page.getByTestId("workflow-phase").innerText(), /Stage 2 of 2/);
  await page.getByText("Task class: audit.v1", { exact: true }).waitFor();
  const reviewFile = join(dir, "workspace", "review.txt");
  await writeFile(reviewFile, "approved");
  await button("Submit for verification").click();
  await button("Verify file").click();
  await phase("Awaiting approval");
  assert.equal(await button("Complete stage").count(), 0);
  const decisions = [];
  page.on("request", request => {
    if (request.url().endsWith("/api/task/workflow")) decisions.push(request.postDataJSON().action);
  });
  page.once("dialog", d => d.dismiss());
  await button("Approve stage").click();
  assert.deepEqual(decisions, []);
  await writeFile(reviewFile, "changed");
  page.once("dialog", d => d.accept());
  await button("Approve stage").click();
  await phase("Blocked");
  await writeFile(reviewFile, "approved");
  await button("Verify file").click();
  await phase("Awaiting approval");
  page.once("dialog", d => d.accept());
  await button("Approve stage").click();
  await phase("Verified");
  await button("Complete stage").click();
  await phase("Complete");
  assert.deepEqual(decisions, ["approve", "verify", "approve", "complete"]);
  await workflow.click();
  console.log("PASS: ordered workflow, dismissed approval, changed artifact blocked and fresh approval verified");
  await page.getByText("Preview handoff", { exact: true }).click();
  const preview = page.getByTestId("handoff-preview");
  await preview.waitFor();
  assert.match(await preview.innerText(), /Keep original/);
  assert.match(await preview.innerText(), /revision 1/);
  assert.equal(requests.length, 2);
  await page.getByText("Historical context", { exact: true }).click();
  const query = page.getByLabel("Search past context");
  await query.fill("totals");
  assert.equal(searches.length, 0);
  await button("Search OpenViking").click();
  await page.getByText("Compare approved totals", { exact: true }).waitFor();
  await page.getByText(/viking:\/\/resources\/audit\/note/).waitFor();
  assert.equal(await page.getByText("Unrelated private note").count(), 0);
  assert.equal((await preview.innerText()).includes("Compare approved totals"), false);
  const include = page.getByRole("checkbox", { name: "Include in handoff" });
  await include.check();
  assert.match(await preview.innerText(), /Compare approved totals/);
  assert.doesNotMatch(await preview.innerText(), /0\.87/);
  await include.uncheck();
  assert.doesNotMatch(await preview.innerText(), /Compare approved totals/);
  await include.check();
  page.once("dialog", d => d.dismiss());
  await button("Forget locally").click();
  await page.getByText("Compare approved totals", { exact: true }).waitFor();
  page.once("dialog", d => d.accept());
  await button("Forget locally").click();
  await page.getByText(/OpenViking was not modified/).waitFor();
  assert.doesNotMatch(await preview.innerText(), /Compare approved totals/);
  await button("Search OpenViking").click();
  await page.getByText(/No matching sources/).waitFor();
  await query.fill("offline");
  await button("Search OpenViking").click();
  await page.getByText(/Recall unavailable/).waitFor();
  assert.equal(await pins.inputValue(), "Keep original\nReview copy");
  assert.deepEqual(searches.map(s => s.query), ["totals", "totals", "offline"]);
  assert.equal(frames.some(frame => frame.method === "session/prompt"), false);
  console.log("PASS: opt-in scoped search, no implicit disclosure, local forget and offline fallback");
  const auto = button("Attach checkpoint to each message");
  page.once("dialog", d => d.dismiss());
  await auto.click();
  assert.equal(await button("Stop attaching checkpoint").count(), 0);
  page.once("dialog", d => d.accept());
  await auto.click();
  await button("Stop attaching checkpoint").waitFor();
  await button("Stop attaching checkpoint").click();
  await auto.waitFor();
  page.once("dialog", d => d.accept());
  await auto.click();
  await button("Close").click();
  await page.getByText("Auto-context · r1", { exact: true }).waitFor();
  assert.equal(frames.some(frame => frame.method === "session/prompt"), false);
  await page.reload();
  await connected();
  assert.equal(await page.getByText("Auto-context · r1", { exact: true }).count(), 0);
  console.log("PASS: checkpoint consent, revocation and reset on reload");
  await page.getByText("Senior reviewer · r5 · harness default").waitFor();
  assert.ok(!await page.evaluate(() => JSON.stringify(sessionStorage).includes("Senior reviewer")));
  await button("Task memory").click();
  await page.getByText("Loaded revision 1").waitFor();
  assert.equal(await pins.inputValue(), "Keep original\nReview copy");
  assert.equal(await page.getByLabel("Objective").inputValue(), "Check report");
  const competing = { ...requests.find((r) => r.action === "save"), expected: 1, event: "other" };
  assert.equal(await page.evaluate(async (body) => (await fetch("/api/task/checkpoint", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  })).status, competing), 200);
  await page.getByText("Preview handoff", { exact: true }).click();
  const send = button("Send to new session");
  const message = page.getByLabel("Handoff message");
  await message.fill("Confirm the next step only.");
  const promptFrames = () => frames.filter(frame => frame.method === "session/prompt");
  await send.click();
  await page.getByText(/checkpoint changed before handoff/i).waitFor();
  assert.equal(promptFrames().length, 0);
  await pins.fill("Unsaved draft");
  await button("Save checkpoint").click();
  await page.getByText(/changed elsewhere/).waitFor();
  assert.equal(await pins.inputValue(), "Unsaved draft");
  await page.route("**/api/task/checkpoint", (route) => {
    const body = route.request().postDataJSON();
    return route.continue({ postData: JSON.stringify({ ...body, binding: "expired" }) });
  }, { times: 1 });
  await button("Save checkpoint").click();
  await page.getByText(/server restarted/i).waitFor();
  assert.equal(await pins.inputValue(), "Unsaved draft");
  page.once("dialog", d => d.accept());
  await button("Reload").click();
  await page.getByText("Loaded revision 2").waitFor();
  const reviews = [];
  page.on("request", r => {
    if (r.url().endsWith("/api/task/learning")) reviews.push(r.postDataJSON());
  });
  await page.getByLabel("Unresolved actions").fill("Unknown upload status");
  await pins.fill("Keep original\nVerify totals independently");
  await button("Save as correction").click();
  await page.getByText("Saved correction · revision 3").waitFor();
  assert.equal(requests.filter(r => r.action === "save").at(-1).correction, true);
  assert.equal(reviews.length, 0);
  await button("Review correction").click();
  const choice = page.getByLabel("Constraint to review");
  await choice.waitFor();
  assert.equal(await button("Preview lesson").isDisabled(), true);
  await choice.selectOption("1");
  await button("Preview lesson").click();
  const lesson = page.getByRole("region", { name: "Pending lesson" });
  await lesson.getByText("+ Verify totals independently", { exact: true }).waitFor();
  assert.doesNotMatch(await lesson.innerText(), /Keep original/);
  const binding = requests.filter(r => r.action === "save").at(-1).binding;
  assert.deepEqual(reviews, [{ binding, expected: 3 }, { binding, expected: 3, constraint: 1 }]);
  await button("Keep proposal").click();
  await lesson.getByText(/Retained for review/).waitFor();
  const evaluate = button("Check lesson");
  await evaluate.click();
  const evidence = lesson.getByRole("region", { name: "Lesson evidence" });
  await evidence.getByText("Structural checks passed · not approved").waitFor();
  await evidence.getByText("Target totals: fail → pass").waitFor();
  await evidence.getByText("Control original: pass → pass").waitFor();
  await evidence.getByText("Evidence details").click();
  assert.match(await evidence.innerText(), /verify · [a-f0-9]{64}/);
  assert.match(await evidence.innerText(), /Owner review · [a-f0-9]{64}/);
  const ownerDigest = (await evidence.innerText()).match(/Owner review · ([a-f0-9]{64})/)[1];
  const proposalId = (await lesson.innerText()).match(/Retained for review · ([a-f0-9-]{36})/)[1];
  const recheck = button("Recheck evidence");
  const [sent] = await Promise.all([
    page.waitForRequest(r => r.url().endsWith("/api/task/learning/evaluate")), recheck.click(),
  ]);
  assert.match(sent.postDataJSON().reviewed_digest, /^[a-f0-9]{64}$/);
  await evidence.getByText("Evidence matched · not approved").waitFor();
  const dependency = join(dir, "skills/verify/SKILL.md");
  const originalSkill = await readFile(dependency);
  await writeFile(dependency, "changed");
  await recheck.click();
  await lesson.getByText(/Proposal or skills changed/).waitFor();
  assert.equal(await evidence.count(), 0);
  await writeFile(dependency, originalSkill);
  console.log("PASS: lesson evidence compares both cases and clears on changed dependency");

  // A separate browser context keeps this drill independent of the handoff tab.
  const pilot = await browser.newPage();
  pilot.setDefaultTimeout(10000);
  const launches = [];
  pilot.on("websocket", socket => socket.on("framesent", ({ payload }) => {
    const frame = JSON.parse(payload.toString());
    if (frame.method === "session/new") launches.push(frame.params);
  }));
  const click = name => pilot.getByRole("button", { name, exact: true }).click();
  await pilot.goto(origin + "/?mjxRuntime=1");
  await pilot.locator('[data-agent-id="mock"]').first().click();
  await pilot.locator('[data-testid="composer-input"]:not([disabled])').waitFor();
  await click("Bot settings");
  await pilot.getByText("Loaded bot revision 6").waitFor();
  await pilot.getByLabel("Prompt mode").selectOption("append");
  await pilot.getByLabel("System instructions").fill("Review the report");
  await click("Browse skills");
  await pilot.getByRole("checkbox", { name: "review", exact: true }).click();
  await pilot.getByText(/verify · 1.0 · required by review/).waitFor();
  await click("Save bot");
  await pilot.getByText("Saved bot revision 7").waitFor();
  const launchLesson = "Start with active lesson";
  assert.equal(await pilot.getByRole("button", { name: launchLesson }).isEnabled(), true);
  await decide("--approve-lesson", proposalId, ownerDigest);
  await decide("--activate-lesson", proposalId, ownerDigest, "0");
  const count = launches.length;
  pilot.once("dialog", d => d.dismiss());
  await click(launchLesson);
  await pilot.getByText("Lesson launch cancelled.").waitFor();
  assert.equal(launches.length, count);
  pilot.once("dialog", d => d.accept());
  await click(launchLesson);
  const label = pilot.getByText(/New version · r7 · sent append · review lesson v1/);
  await label.waitFor();
  assert.equal(launches.length, count + 1);
  assert.match(launches.at(-1).systemPrompt.content[0].text, /Private verify instructions.*Private review instructions.*Verify totals independently/s);
  assert.equal(await pilot.evaluate(() => JSON.stringify(sessionStorage).includes("Verify totals independently")), false);
  await decide("--rollback-lesson", "review", "1");
  await pilot.reload();
  await label.waitFor();
  await click("Task memory");
  await pilot.getByText("Workflow verification", { exact: true }).click();
  const attributed = "mock · reviewer r7 · review lesson v1";
  await click(`Start with attribution: ${attributed}`);
  await pilot.getByText(`Reported at start: ${attributed}`, { exact: true }).waitFor();
  await writeFile(report, "wrong");
  for (const restart of [false, true]) {
    if (restart) await click(`Restart with attribution: ${attributed}`);
    await click("Submit for verification");
    await click("Verify file");
    await pilot.getByTestId("workflow-phase").getByText("Blocked").waitFor();
  }
  await click("Review repeated failures");
  await pilot.getByText(/SHA-256 mismatch · events/).waitFor();
  await click("Add to draft");
  assert.match(await pilot.getByLabel("Pinned constraints").inputValue(), /Verify totals independently\nCheck the final artifact/);
  await pilot.getByText(/Draft only/).waitFor();
  await writeFile(report,"approved");
  console.log("PASS: repeated failures produce a reviewable draft, not an automatic save");
  await click("Close");
  console.log("PASS: historical lesson attribution after rollback and reload");
  await click("Bot settings");
  await pilot.getByText("Loaded bot revision 7").waitFor();
  const afterReload = launches.length;
  await click(launchLesson);
  await pilot.getByText(/Launch not confirmed/).waitFor();
  assert.equal(launches.length, afterReload);
  await click("Start bot session");
  await pilot.getByText("New version · r7 · sent append", { exact: true }).waitFor();
  assert.doesNotMatch(launches.at(-1).systemPrompt.content[0].text, /Verify totals independently/);
  await pilot.close();
  console.log("PASS: local approval, launch consent, ACP lesson prompt, rollback, pinned reload and base-only launch");
  page.once("dialog", d => d.dismiss());
  await button("Reject proposal").click();
  await button("Reject proposal").waitFor();
  page.once("dialog", d => d.accept());
  await button("Reject proposal").click();
  await page.getByText(/Proposal rejected/).waitFor();
  assert.equal(await lesson.count(), 0);
  await choice.selectOption("0");
  await button("Preview lesson").click();
  await lesson.getByText("+ Keep original", { exact: true }).waitFor();
  await choice.selectOption("1");
  assert.equal(await lesson.count(), 0);
  await button("Preview lesson").click();
  await page.getByText(/current correction and a valid selection/).waitFor();
  assert.equal(await lesson.count(), 0);
  assert.equal(promptFrames().length, 0);
  console.log("PASS: explicit correction review, one selected lesson, no agent prompt");
  await page.getByText("Preview handoff", { exact: true }).click();
  await page.getByText(/reconcile unresolved actions before handoff/i).waitFor();
  assert.equal(await send.count(), 0);
  await page.getByLabel("Unresolved actions").fill("");
  await button("Save checkpoint").click();
  await page.getByText("Saved revision 4").waitFor();
  assert.equal(requests.filter(r => r.action === "save").at(-1).correction, undefined);
  console.log("PASS: correction is explicit, one revision only and sends no prompt");
  await page.getByText("Preview handoff", { exact: true }).click();
  const reviewed = await preview.textContent();
  await message.fill("Confirm the next step only.");
  // Commit the reservation but lose its HTTP acknowledgement before dispatch.
  await page.route("**/api/task/handoff", async route => {
    assert.equal(route.request().postDataJSON().action, "begin");
    const response = await route.fetch();
    assert.equal(response.status(), 200);
    await route.abort();
  }, { times: 1 });
  await send.click();
  await page.getByText(/Handoff stopped/).waitFor();
  assert.equal(promptFrames().length, 0);
  await button("Reload").click();
  await page.getByText(/Last handoff: uncertain/).waitFor();
  await page.getByText("Preview handoff", { exact: true }).click();
  assert.equal(await send.isDisabled(), true);
  page.once("dialog", d => d.dismiss());
  await button("Mark reconciled").click();
  assert.equal(handoffs.filter(h => h.action === "reconcile").length, 0);
  page.once("dialog", d => d.accept());
  await button("Mark reconciled").click();
  await page.getByText(/Last handoff: reconciled/).waitFor();
  assert.equal(promptFrames().length, 0);
  if (!await preview.isVisible()) await page.getByText("Preview handoff", { exact: true }).click();
  await message.fill("Confirm the next step only.");
  const before = frames.length;
  await send.click();
  await page.getByRole("dialog").waitFor({ state: "hidden" });
  await page.waitForFunction(() => document.body.innerText.includes("Confirm the next step only."));
  assert.equal(frames.slice(before).filter(f => f.method === "session/new").length, 1);
  assert.equal(promptFrames().length, 1);
  assert.deepEqual(promptFrames()[0].params.prompt, [
    { type: "text", text: reviewed }, { type: "text", text: "Confirm the next step only." },
  ]);
  const reservations = handoffs.filter(h => h.action === "begin");
  assert.equal(reservations.length, 2);
  assert.notEqual(reservations[0].intent.id, reservations[1].intent.id);
  assert.equal(reservations[1].intent.session, promptFrames()[0].params.sessionId);
  assert.equal(reservations[1].intent.bytes, Buffer.byteLength(reviewed));
  assert.equal(reservations[1].intent.revision, 4);
  const finished = page.waitForResponse(r => r.url().endsWith("/api/task/handoff") && r.request().postDataJSON().action === "finish");
  const permission = page.locator('[data-testid="permission-option"][data-kind="allow_once"]');
  await permission.waitFor();
  await page.getByTestId("composer-stop").click();
  assert.equal((await finished).status(), 200);
  await permission.waitFor({ state: "hidden", timeout: 3000 });
  await button("Task memory").click();
  await page.getByText(/Last handoff: cancelled/).waitFor();
  assert.equal(await button("Mark reconciled").count(), 0);
  assert.equal(JSON.stringify(handoffs).includes("Check report"), false);
  console.log("PASS: lost acknowledgement, explicit reconciliation without resend, exact dispatch and cancellation receipt");
  // Simulate a pending marker from the prior page. The SDK tests cover the live notification.
  const target = promptFrames()[0].params.sessionId;
  await page.evaluate(id => {
    const pin = Object.keys(sessionStorage).find(key => key.startsWith("mjx.bot."));
    const scope = JSON.parse(pin.slice("mjx.bot.".length));
    scope[3] = id;
    sessionStorage.setItem(`review.mjx.bot.${JSON.stringify(scope)}`, "test-compaction");
  }, target);
  await page.reload();
  await button("Continue without adding memory").waitFor();
  await button("Task memory").click();
  await button("Show turn receipts").click();
  await page.getByText("Waiting for the next turn.").waitFor();
  await page.getByText("Preview handoff", { exact: true }).click();
  await message.fill("Resume review");
  for (const term of ["unstable", "selected"]) {
    await page.getByText("Historical context", { exact: true }).click();
    await query.fill(term);
    await button("Search OpenViking").click();
    await include.check();
    if (term === "unstable") {
      await button("Restore in this session").click();
      await page.getByText(/Historical context changed/).waitFor();
      assert.equal(promptFrames().length, 1);
    }
  }
  const selectedPreview = await preview.textContent();
  assert.match(selectedPreview, /Compare approved totals/);
  const start = frames.length;
  await button("Restore in this session").click();
  await page.getByTestId("composer-stop").waitFor();
  assert.equal(frames.slice(start).some(f => f.method === "session/new"), false);
  assert.equal(promptFrames().length, 2);
  assert.equal(promptFrames()[1].params.sessionId, target);
  assert.equal(promptFrames()[1].params.prompt[0].text, selectedPreview);
  assert.equal(searches.filter(s => s.query === "selected").length, 3);
  console.log("PASS: pending review restored to same session without creating another session");
  await page.getByTestId("composer-stop").click();
  await button("Task memory").click();
  const receipt = page.getByRole("region", { name: "Latest turn receipt" });
  await receipt.getByText(/handoff · cancelled/).waitFor();
  assert.doesNotMatch(await receipt.innerText(), /Resume review|Compare approved totals/);
  await button("Clear and disable receipts").click();
  assert.equal(await receipt.count(), 0);
  console.log("PASS: optional turn receipt, cancellation, redaction and clearing");
  await page.getByText("Loaded revision 4").waitFor();
  await page.getByText("Historical context", { exact: true }).click();
  await query.fill("selected");
  await button("Search OpenViking").click();
  await include.check();
  const sendsBeforeRetirement = promptFrames().length;
  await decide("--retire-task", "4", "check");
  await button("Search OpenViking").click();
  await page.getByText(/Task retired locally/).waitFor();
  assert.equal(await page.locator("dialog.task-memory").count(), 0);
  assert.equal(await button("Task memory").count(), 0);
  assert.equal(await button("Bot settings").count(), 0);
  assert.equal(promptFrames().length, sendsBeforeRetirement);
  console.log("PASS: retirement clears task panels on a stale recall response without dispatch");

  // Drop the runtime flag and start a fresh conversation, not a replay of a
  // session to which we have already disclosed the checkpoint.
  const direct = await browser.newPage();
  direct.setDefaultTimeout(Number(process.env.MJX_SMOKE_TIMEOUT_MS ?? 8000));
  const directRequests = [], directFrames = [];
  direct.on("request", request => {
    if (new URL(request.url()).pathname.startsWith("/api/task/")) directRequests.push(request.method());
  });
  direct.on("websocket", socket => socket.on("framesent", ({ payload }) => {
    const frame = JSON.parse(payload.toString());
    if (frame.method) directFrames.push(frame);
  }));
  await direct.goto(origin);
  await direct.locator('[data-agent-id="mock"]').first().click();
  const composer = direct.locator('[data-testid="composer-input"]:not([disabled])');
  await composer.fill("Direct chat after rollback");
  await composer.press("Enter");
  await direct.getByTestId("composer-stop").click();
  await composer.waitFor();
  assert.deepEqual(directFrames.filter(f => f.method === "session/prompt").map(f => f.params.prompt),
    [[{ type: "text", text: "Direct chat after rollback" }]]);
  assert.ok(directFrames.some(f => f.method === "session/cancel"));
  assert.deepEqual(directRequests, []);
  await direct.close();
  console.log("PASS: direct chat sends only user text and cancels without task API access after retirement");
} finally {
  provider.close();
  provider.closeAllConnections();
  await browser?.close();
  // Windows kill() ends only the parent, leaving a mock awaiting permission
  // with the disposable workspace as its current directory.
  if (process.platform === "win32" && server?.pid && server.exitCode === null && !server.signalCode) {
    const exit = once(server, "exit");
    const killer = spawn("taskkill.exe", ["/PID", String(server.pid), "/T", "/F"], { stdio: "ignore" });
    const [code] = await once(killer, "exit");
    assert.equal(code, 0, "failed to stop disposable test server tree");
    await exit;
  } else {
    await stopServer(server);
  }
  await rm(dir, { recursive: true, force: true, maxRetries: 3 });
}
