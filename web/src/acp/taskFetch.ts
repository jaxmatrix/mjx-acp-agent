/** One server-selected task per viewer page. A 410 invalidates even requests
 * that were already in flight. A different scope requires a fresh page. */
const retirement = new AbortController();

export const taskRetired = () => retirement.signal.aborted;
export function onTaskRetired(listener: () => void) {
  retirement.signal.addEventListener("abort", listener, { once: true });
  return () => retirement.signal.removeEventListener("abort", listener);
}

export async function taskFetch(path: `/api/task/${string}`, init: RequestInit) {
  const { signal } = retirement;
  signal.throwIfAborted();
  const response = await fetch(path, {
    ...init, signal: init.signal ? AbortSignal.any([signal, init.signal]) : signal,
  });
  if (response.status === 410) retirement.abort(new Error("Task retired locally"));
  signal.throwIfAborted();
  return response;
}
