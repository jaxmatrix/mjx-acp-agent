import { useRef, useState } from "react";
import { z } from "zod";
import { taskFetch } from "../acp/taskFetch";
import { mode, definition, snapshot } from "../acp/botRevision";
import { listSkills, loadLesson, resolveSkills, type LessonPin, type Summary } from "../acp/skills";
import { BotPackage } from "./BotPackage";
import "./TaskMemory.css";
type Definition = z.infer<typeof definition>;
const empty: Definition = { name: "", mode: "default", instructions: "" };
const bytes = (text: string) => new TextEncoder().encode(text).length;
const validName = (name: string) => !!name.trim() && bytes(name) <= 128;

export function BotSettings({ support, agent, ready, onStart }: {
  support: { append: boolean; override: boolean };
  agent: string;
  ready: boolean;
  onStart(bot: NonNullable<z.infer<typeof snapshot>["bot"]> & { binding: string; lesson?: LessonPin }): Promise<void>;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [current, setCurrent] = useState<z.infer<typeof snapshot>>();
  const [draft, setDraft] = useState(empty);
  const [copy, setCopy] = useState("");
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  const bot = current?.bot;
  const saved = bot?.definition ?? empty;
  const [catalog, setCatalog] = useState<Summary[]>([]);
  const dirty = draft.name !== saved.name || draft.mode !== saved.mode || draft.instructions !== saved.instructions ||
    JSON.stringify(draft.skills) !== JSON.stringify(saved.skills);
  const valid = validName(draft.name) && bytes(draft.instructions) <= 32768 &&
    (draft.mode === "default" ? !draft.instructions && !draft.skills : !!draft.instructions.trim());

  async function choose(requested?: string[]) {
    if (!current || busy) return;
    setBusy(true);
    try {
      if (!requested) {
        const items = await listSkills(current.binding);
        setCatalog(items);
        setMessage(items.length ? "Choose skills to lock their dependencies." : "No skills configured.");
      } else {
        const skills = requested.length ? await resolveSkills(current.binding, requested) : undefined;
        setDraft({ ...draft, skills });
        setMessage("Review your selection and save the bot.");
      }
    } catch {
      setMessage("Could not resolve skills. Check --skills-dir and reload the bot.");
    } finally {
      setBusy(false);
    }
  }
  const disabled = busy || !current || bot?.archived;

  const canStart = ready && bot && !disabled && valid && !dirty &&
    (draft.mode === "default" || support[draft.mode]);

  async function sync(action: "load" | "save" | "archive" | "clone" | "start", useLesson = false) {
    if (busy) return;
    if (action === "load" && dirty && !window.confirm("Discard unsaved bot edits?")) return;
    const base = { action, binding: current?.binding, expected: bot?.revision ?? 0 };
    const body = action === "load" || action === "start" ? { action: "load" }
      : action === "save" ? { ...base, definition: draft }
      : action === "archive" ? { ...base, archived: !bot?.archived }
      : { ...base, name: copy };
    setBusy(true);
    setMessage("Working…");
    try {
      const response = await taskFetch("/api/task/bot", {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body), redirect: "error", signal: AbortSignal.timeout(10000),
      });
      if (!response.ok) {
        if ([409, 412].includes(response.status)) setMessage("Bot or server changed. Copy your edits before reloading.");
        else if ([413, 422].includes(response.status)) setMessage("Check the name, mode and instruction length.");
        else setMessage("Bot unavailable. Check the server URL and --task-scope configuration.");
        return;
      }
      const result = snapshot.parse(await response.json());
      if (action === "start") {
        if (!canStart || !bot || !result.bot || result.bot.archived ||
            result.binding !== current?.binding || result.bot.id !== bot.id || result.bot.revision !== bot.revision) {
          setMessage("Bot or server changed. Reload and review the new settings before starting.");
          return;
        }
        if (!dialog.current?.open) return;
        let lesson: LessonPin | undefined;
        if (useLesson) {
          if (!bot.definition.skills) throw new Error("Missing skill lock");
          const preview = await loadLesson(result.binding, bot.definition.skills);
          if (!dialog.current?.open || !window.confirm(
            `Start ${agent} with ${preview.pin.skill} lesson v${preview.pin.version}? This sends the following skill text with the bot instructions and dependencies:\n\n${preview.instructions}`,
          )) {
            setMessage("Lesson launch cancelled.");
            return;
          }
          lesson = preview.pin;
        }
        await onStart({ ...bot, binding: result.binding, lesson });
        dialog.current?.close();
        return;
      }
      if (action !== "load" && (!result.bot || result.binding !== current?.binding)) throw new Error();
      if (action === "clone") {
        setCopy("");
        setMessage(`Created clone ${result.bot!.id}. Use this ID as the bot in --task-scope.`);
        return;
      }
      setCurrent(result);
      setDraft(result.bot?.definition ?? empty);
      const verb = action === "load" ? "Loaded" : action === "save" ? "Saved"
        : result.bot?.archived ? "Archived" : "Restored";
      setMessage(result.bot ? `${verb} bot revision ${result.bot.revision}` : "No definition yet. Create one below.");
    } catch {
      setMessage(action === "start" && draft.skills
        ? "Launch not confirmed. Check locked skill versions, agent support and the 32 KiB combined prompt limit."
        : "Could not confirm the result. Reload before retrying.");
    } finally {
      setBusy(false);
    }
  }

  return <>
    <button type="button" className="link-button" onClick={() => {
      dialog.current?.showModal();
      if (!dirty && !copy) void sync("load");
    }}>Bot settings</button>
    <dialog ref={dialog} className="task-memory" aria-labelledby="bot-title">
      <header>
        <h2 id="bot-title">Bot settings</h2>
        <button type="button" className="link-button" onClick={() => dialog.current?.close()}>Close</button>
      </header>
      {bot && <p>{bot.id} · Revision {bot.revision}{bot.archived && " · Archived"}</p>}
      <p>Start a new session with {agent} using the saved revision. Existing chats won't change. Keep secrets out of saved instructions.</p>
      <button type="button" className="link-button" disabled={!canStart} onClick={() => void sync("start")}>Start bot session</button>
      {bot?.definition.skills?.requested.length === 1 && <button type="button" className="link-button"
        disabled={!canStart} onClick={() => void sync("start", true)}>Start with active lesson</button>}
      <label>Bot name
        <input disabled={disabled} value={draft.name} onChange={e => setDraft({ ...draft, name: e.target.value })} />
      </label>
      <label>Prompt mode
        <select disabled={disabled} value={draft.mode} onChange={e => setDraft({ ...draft, mode: mode.parse(e.target.value) })}>
          <option value="default">Harness default</option>
          <option value="append">Append instructions</option>
          <option value="override">Strict override</option>
        </select>
      </label>
      <p aria-live="polite">
        {draft.mode === "default" ? "No system prompt will be supplied."
          : support[draft.mode] ? `This agent advertises ${draft.mode}. Workspace instructions may still apply.`
          : `This agent does not advertise ${draft.mode}. You can save this definition, but cannot run it here.`}
      </p>
      <label>System instructions
        <textarea disabled={disabled} rows={6} value={draft.instructions} onChange={e => setDraft({ ...draft, instructions: e.target.value })} />
      </label>
      <small>{draft.mode === "default" ? "Leave instructions empty for default mode." : "Instructions required."} {bytes(draft.instructions)} / 32768 bytes</small>
      <section aria-label="Bot skills">
        <button type="button" className="link-button" disabled={disabled} onClick={() => void choose()}>Browse skills</button>
        {catalog.map(item => {
          const selected = draft.skills?.requested ?? [];
          return <label key={item.name}>
            <input type="checkbox" aria-label={item.name} disabled={disabled || draft.mode === "default"}
              checked={selected.includes(item.name)} onChange={e => void choose(e.target.checked
                ? [...selected, item.name] : selected.filter(name => name !== item.name))} />
            {item.name} — {item.description}
          </label>;
        })}
        {draft.mode === "default" && (catalog.length > 0 || draft.skills) && <p>Skills require append or strict override. Remove skills to use harness defaults.</p>}
        {draft.skills && <>
          <p>These instructions will be sent to {agent} at launch. Scripts are not run by MJX.</p>
          {draft.skills.pins.map(pin => <p key={pin.name} title={pin.digest}>
            {pin.name} · {pin.version ?? pin.digest.slice(0, 12)} · {pin.required_by ? `required by ${pin.required_by}` : "selected"}
          </p>)}
          <button type="button" className="link-button" disabled={disabled} onClick={() => void choose([])}>Remove skills</button>
        </>}
      </section>
      {current && !busy && !dirty && <BotPackage key={`${current.binding}:${bot?.revision}`}
        binding={current.binding} revision={bot?.archived ? undefined : bot?.revision} />}
      {bot && <label>Clone name
        <input disabled={busy || dirty} value={copy} onChange={e => setCopy(e.target.value)} />
      </label>}
      <p role="status">{message}</p>
      <footer>
        <button type="button" className="link-button" disabled={busy} onClick={() => void sync("load")}>Reload</button>
        {bot && <>
          <button type="button" className="link-button" disabled={busy || dirty || !validName(copy)} onClick={() => void sync("clone")}>Clone bot</button>
          <button type="button" className="link-button" disabled={busy || dirty} onClick={() => void sync("archive")}>{bot.archived ? "Restore bot" : "Archive bot"}</button>
        </>}
        <button type="button" disabled={disabled || !dirty || !valid} onClick={() => void sync("save")}>Save bot</button>
      </footer>
    </dialog>
  </>;
}
