/** A failed API call, with the daemon's own message when it sent one. */
export class ApiError extends Error {
  readonly status: number;
  /** The daemon's JSON answer, when it sent one. */
  readonly body: Record<string, unknown> | null;
  constructor(status: number, message: string, body: Record<string, unknown> | null = null) {
    super(message);
    this.status = status;
    this.body = body;
  }
}

let csrfToken: string | null = null;

/** The CSRF token from the last login, sent on every request that changes something. */
export function setCsrfToken(token: string | null) {
  csrfToken = token;
}

/** Calls `/api/v1{path}`. Answers with no body (204) resolve to `undefined`. */
export async function api<T>(path: string, init: { method?: string; body?: unknown; signal?: AbortSignal } = {}): Promise<T> {
  const method = init.method ?? "GET";
  const headers: Record<string, string> = { Accept: "application/json" };
  if (init.body !== undefined) headers["Content-Type"] = "application/json";
  if (method !== "GET" && csrfToken) headers["X-CSRF-Token"] = csrfToken;
  const response = await fetch(`/api/v1${path}`, {
    method,
    headers,
    credentials: "same-origin",
    body: init.body === undefined ? null : JSON.stringify(init.body),
    signal: init.signal ?? null,
  });
  if (!response.ok) {
    let message = `${response.status} ${response.statusText}`.trim();
    let json: Record<string, unknown> | null = null;
    try {
      const body: unknown = await response.json();
      if (body && typeof body === "object") {
        json = body as Record<string, unknown>;
        if ("error" in body && typeof body.error === "string") message = body.error;
      }
    } catch {
      // Not JSON: keep the status line.
    }
    throw new ApiError(response.status, message, json);
  }
  if (response.status === 204) return undefined as T;
  return (await response.json()) as T;
}

/** A message for people. A request that never got an answer becomes a plain sentence. */
export function errorText(err: unknown): string {
  if (err instanceof TypeError) return "The daemon did not answer. Check that it is running and that this page's address points to it.";
  return err instanceof Error ? err.message : String(err);
}
