/**
 * Live updates: one `EventSource` on `/api/v1/events`, shared by every view.
 * The server names an area when it changes ("jobs", "torrents", "storage",
 * "audit", "vpn", "engine"); views that show it reload. Polling stays as a
 * fallback, for when the stream is down.
 */
export type Topic =
  | "jobs"
  | "torrents"
  | "storage"
  | "audit"
  | "vpn"
  | "engine";

const listeners = new Map<Topic, Set<() => void>>();
let source: EventSource | null = null;

function connect() {
  if (source || typeof EventSource === "undefined") return;
  source = new EventSource("/api/v1/events");
  source.addEventListener("change", (e) => {
    const topic = (e as MessageEvent<string>).data as Topic;
    listeners.get(topic)?.forEach((fn) => fn());
  });
  // EventSource reconnects by itself after errors.
}

function disconnect() {
  if ([...listeners.values()].some((s) => s.size > 0)) return;
  source?.close();
  source = null;
}

/** Calls `fn` whenever any of `topics` changes. Returns an unsubscribe. */
export function subscribe(topics: Topic[], fn: () => void): () => void {
  for (const t of topics) {
    if (!listeners.has(t)) listeners.set(t, new Set());
    listeners.get(t)!.add(fn);
  }
  connect();
  return () => {
    for (const t of topics) listeners.get(t)?.delete(fn);
    disconnect();
  };
}
