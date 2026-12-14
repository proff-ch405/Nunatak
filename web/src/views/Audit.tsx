import { useState } from "react";
import { api, errorText } from "../api";
import { when, words } from "../format";
import type { AuditEntry } from "../types";
import { useLoad } from "../useLoad";

const PAGE = 100;

/** Short text for an entry's detail: the fields that say why. */
export function detailText(detail: unknown): string {
  if (!detail || typeof detail !== "object") return "";
  return Object.entries(detail as Record<string, unknown>)
    .filter(([, v]) => v !== null && v !== undefined && typeof v !== "object")
    .map(([k, v]) => `${words(k)}: ${String(v)}`)
    .join(" · ");
}

/** Everything the admin and the daemon changed, newest first. */
export function Audit() {
  const first = useLoad((s) => api<AuditEntry[]>(`/audit?limit=${PAGE}`, { signal: s }), "", 30_000, ["audit"]);
  const [older, setOlder] = useState<AuditEntry[]>([]);
  const [done, setDone] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const entries = [...(first.data ?? []), ...older];
  const more = async () => {
    const last = entries.at(-1);
    if (!last) return;
    try {
      const page = await api<AuditEntry[]>(`/audit?limit=${PAGE}&before=${last.id}`);
      setOlder([...older, ...page]);
      if (page.length < PAGE) setDone(true);
    } catch (err) {
      setError(errorText(err));
    }
  };

  return (
    <section className="card wide" aria-labelledby="audit-heading">
      <h2 id="audit-heading">Audit log</h2>
      {first.error && <p className="error">{first.error}</p>}
      {error && <p className="error">{error}</p>}
      <ul className="rows">
        {entries.map((e) => (
          <li key={e.id}>
            <div className="row-head">
              <strong>{words(e.action.replaceAll(".", " "))}</strong>
              <span className="muted small repo">{e.target ?? ""}</span>
              <span className="spacer" />
              <span className="muted small nowrap">
                {e.actor === "admin" ? "you" : "Nunatak"} · {when(e.at)}
              </span>
            </div>
            {detailText(e.detail) && <p className="muted small">{detailText(e.detail)}</p>}
          </li>
        ))}
      </ul>
      {first.data?.length === 0 && <p className="muted">Nothing recorded yet.</p>}
      {!done && (first.data?.length ?? 0) >= PAGE && (
        <div className="pager">
          <button type="button" onClick={() => void more()}>
            Older entries
          </button>
        </div>
      )}
    </section>
  );
}
