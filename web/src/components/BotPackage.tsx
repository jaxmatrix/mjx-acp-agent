import { useRef, useState } from "react";
import { z } from "zod";
import { taskFetch } from "../acp/taskFetch";
import { definition } from "../acp/botRevision";

const preview = z.strictObject({
  definition, documents: z.array(z.string()), digest: z.string().regex(/^[a-f0-9]{64}$/),
  compatible: z.boolean(), ticket: z.uuid().nullable(), grants: z.array(z.never()),
});
type Source = { revision: number } | { package: string };
type Review = z.infer<typeof preview> & { source: Source };

export function BotPackage({ binding, revision }: { binding: string; revision?: number }) {
  const [review, setReview] = useState<Review>();
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  const panel = useRef<HTMLElement>(null);

  async function post(body: object) {
    const response = await taskFetch("/api/task/package", {
      method: "POST", headers: { "Content-Type": "application/json" }, redirect: "error",
      body: JSON.stringify({ binding, ...body }), signal: AbortSignal.timeout(10000),
    });
    if (!response.ok) throw new Error("Package unavailable");
    return response.json();
  }

  async function inspect(file?: File) {
    if (busy || (!file && !revision)) return;
    setReview(undefined);
    setBusy(true);
    setMessage("Checking package…");
    try {
      if (file && file.size > 1024 * 1024) return setMessage("Choose a package up to 1 MiB.");
      const source: Source = file ? { package: new TextDecoder("utf-8", { fatal: true }).decode(await file.arrayBuffer()) } : { revision: revision! };
      const result = preview.parse(await post({ action: file ? "preview_import" : "preview_export", ...source }));
      setReview({ ...result, source });
      setMessage(result.compatible ? "Review all instructions for private or unsafe content. No permissions transfer." : "Required skills do not match the local catalog.");
    } catch {
      setMessage("Preview unavailable. Check the file, saved revision and local skills.");
    } finally { setBusy(false); }
  }

  async function confirm() {
    if (busy || !review?.ticket || !review.compatible) return;
    const { digest, ticket, source } = review;
    const installing = "package" in source;
    setBusy(true);
    setReview(undefined);
    setMessage("Working…");
    try {
      const result = await post({ action: installing ? "install" : "export", digest, ticket, ...source });
      if (installing) {
        const { id } = z.object({ id: z.uuid(), revision: z.literal(1) }).parse(result);
        setMessage(`Installed new bot ${id}. Use this ID in --task-scope. Active bot unchanged.`);
      } else if (panel.current?.closest("dialog")?.open) {
        const data = z.object({ package: z.string() }).parse(result);
        const link = document.createElement("a");
        link.href = URL.createObjectURL(new Blob([data.package], { type: "application/json" }));
        link.download = "mjx.bot.json";
        link.click();
        setTimeout(() => URL.revokeObjectURL(link.href), 10000);
        setMessage("Download requested.");
      }
    } catch {
      setMessage(installing ? "Installation not confirmed. Check local bots before retrying." : "Export unavailable. Reload and preview again.");
    } finally { setBusy(false); }
  }

  return <section ref={panel} aria-label="Bot package">
    {revision && <button type="button" disabled={busy} onClick={() => void inspect()}>Preview export</button>}
    <label>Import bot package<input type="file" accept=".json" disabled={busy} onChange={event => {
      const file = event.target.files?.[0];
      event.target.value = "";
      if (file) void inspect(file);
    }} /></label>
    <p role="status">{message}</p>
    {review && <>
      <pre style={{ whiteSpace: "pre-wrap", overflowWrap: "anywhere", maxHeight: "16rem", overflow: "auto" }}>{JSON.stringify(review.definition, null, 2)}{"\n"}{review.documents.join("\n\n")} {"\nDigest: "}{review.digest}</pre>
      {review.compatible && review.ticket && <button type="button" onClick={() => void confirm()}>{"package" in review.source ? "Install as new bot" : "Download package"}</button>}
      <button type="button" onClick={() => { setReview(undefined); setMessage(""); }}>Discard preview</button>
    </>}
  </section>;
}
