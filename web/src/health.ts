export interface Health {
  status: string;
  version: string;
}

export type DaemonState =
  | { kind: "loading" }
  | { kind: "ok"; version: string }
  | { kind: "unreachable" };

function isHealth(value: unknown): value is Health {
  if (typeof value !== "object" || value === null) return false;
  const v = value as Record<string, unknown>;
  return typeof v.status === "string" && typeof v.version === "string";
}

/** Reads the daemon's `/healthz` endpoint. Any failure counts as unreachable. */
export async function fetchDaemonState(signal?: AbortSignal): Promise<DaemonState> {
  try {
    const response = await fetch("/healthz", { signal: signal ?? null, headers: { Accept: "application/json" } });
    if (!response.ok) return { kind: "unreachable" };
    const body: unknown = await response.json();
    if (!isHealth(body) || body.status !== "ok") return { kind: "unreachable" };
    return { kind: "ok", version: body.version };
  } catch (err) {
    if (signal?.aborted) throw err;
    return { kind: "unreachable" };
  }
}
