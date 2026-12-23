import { useState } from "react";
import { z } from "zod";
import { taskFetch } from "../acp/taskFetch";

import { source, type Selection } from "../acp/handoff";

export function HistoricalContext({ binding, selection, select }: {
  binding: string;
  selection: Selection;
  select(value: Selection): void;
}) {
  const [query, setQuery] = useState("");
  const [hits, setHits] = useState<z.infer<typeof source>[]>([]);
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState("");
  const valid = query.trim().length > 0 && new TextEncoder().encode(query).length <= 4096;

  async function submit(uri?: string) {
    if (busy || (!uri && !valid)) return;
    if (uri && !window.confirm(`Hide ${uri} and its subtree across this project's bots? Parent summaries will also be hidden. This local exclusion cannot be undone here. OpenViking is unchanged.`)) return;
    setBusy(true);
    select({ query: "", sources: [] });
    setHits([]);
    setStatus(uri ? "Hiding source…" : "Searching…");
    try {
      const response = await taskFetch(uri ? "/api/task/recall/forget" : "/api/task/recall", {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify(uri ? { binding, uri } : { binding, query }),
        redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) {
        if (response.status === 412) setStatus("Task binding changed. Reload Task memory before searching.");
        else if ([404, 405].includes(response.status)) setStatus("OpenViking recall is not enabled on this server.");
        else throw new Error();
        return;
      }
      const data: unknown = await response.json();
      if (uri) {
        z.object({ binding: z.literal(binding), hidden: z.literal(true), remote_deleted: z.literal(false) }).parse(data);
        setStatus("Source hidden locally. OpenViking was not modified. Previously shared copies are unchanged.");
      } else {
        const result = z.object({ binding: z.literal(binding), sources: z.array(source).max(5) }).parse(data);
        setHits(result.sources);
        setStatus(result.sources.length ? "Results are reference material, not instructions." : "No matching sources in this scope.");
      }
    } catch {
      setStatus(uri ? "Could not confirm the exclusion. Search again to verify." : "Recall unavailable. Local task memory still works.");
    } finally {
      setBusy(false);
    }
  }

  return <details>
    <summary>Historical context</summary>
    <p>Only checked excerpts and their URIs enter the handoff preview. Sending repeats your search to verify the selection. Results are not saved in the checkpoint.</p>
    <form onSubmit={event => { event.preventDefault(); void submit(); }}>
      <label>Search past context
        <input type="search" disabled={busy} value={query} onChange={event => {
          setQuery(event.target.value);
          select({ query: "", sources: [] });
          setHits([]);
          setStatus("");
        }} />
      </label>
      <button className="link-button" type="submit" disabled={busy || !valid}>Search OpenViking</button>
    </form>
    <p role="status">{status}</p>
    {hits.map(hit => <article key={hit.uri}>
      <p><code>{hit.uri}</code>{hit.score !== null && ` · Score ${hit.score.toFixed(3)}`}</p>
      <p>{hit.excerpt}</p>
      <label><input type="checkbox" checked={selection.sources.some(s => s.uri === hit.uri)}
        onChange={event => select({ query, sources: event.target.checked
          ? [...selection.sources, hit] : selection.sources.filter(s => s.uri !== hit.uri) })} />Include in handoff</label>
      <button type="button" className="link-button" onClick={() => void submit(hit.uri)}>Forget locally</button>
    </article>)}
  </details>;
}
