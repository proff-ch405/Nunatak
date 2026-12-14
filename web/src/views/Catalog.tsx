import { useState, type FormEvent } from "react";
import { api, errorText } from "../api";
import { bytes } from "../format";
import type { CatalogPage, Job } from "../types";
import { useLoad } from "../useLoad";

const PAGE = 50;

export function Catalog() {
  const [draft, setDraft] = useState("");
  const [q, setQ] = useState("");
  const [offset, setOffset] = useState(0);
  const [notice, setNotice] = useState<{ text: string; error: boolean } | null>(null);
  const query = new URLSearchParams({ limit: String(PAGE), offset: String(offset) });
  if (q) query.set("q", q);
  const page = useLoad((s) => api<CatalogPage>(`/catalog?${query}`, { signal: s }), query.toString());

  const search = (e: FormEvent) => {
    e.preventDefault();
    setOffset(0);
    setQ(draft.trim());
  };

  const acquire = async (provider: string, externalId: string, label: string) => {
    setNotice(null);
    try {
      const job = await api<Job>("/acquire", { method: "POST", body: { provider, external_id: externalId } });
      setNotice({ text: `Queued ${label} as job ${job.id}. Follow it under Jobs.`, error: false });
    } catch (err) {
      setNotice({ text: `${label}: ${errorText(err)}`, error: true });
    }
  };

  const total = page.data?.total ?? 0;
  return (
    <section className="card wide" aria-labelledby="catalog-heading">
      <h2 id="catalog-heading">Catalog</h2>
      <form className="inline" onSubmit={search} role="search">
        <input
          type="search"
          placeholder="Search by repository, such as org/model"
          aria-label="Search the catalog"
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
        />
        <button type="submit">Search</button>
      </form>
      {notice && (
        <p className={notice.error ? "error" : "notice"} role="status">
          {notice.text}
        </p>
      )}
      {page.error && <p className="error">{page.error}</p>}
      <p className="muted small">
        {total.toLocaleString()} listings{q && ` matching "${q}"`}
      </p>
      <div className="table-scroll">
        <table>
          <thead>
            <tr>
              <th>Repository</th>
              <th>Provider</th>
              <th className="num">Tier</th>
              <th className="num">Seeders</th>
              <th className="num">Size</th>
              <th>
                <span className="visually-hidden">Action</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {page.data?.items.map((r) => {
              const label = r.subset ? `${r.repo_id} (${r.subset})` : r.repo_id;
              return (
                <tr key={`${r.provider}/${r.external_id}`}>
                  <td>
                    <span className="repo">{label}</span>
                    <span className="muted small block">
                      {r.repo_type}
                      {r.license && ` · ${r.license}`}
                      {r.health && ` · ${r.health}`}
                      {r.security_status && r.security_status !== "safe" && ` · security: ${r.security_status}`}
                    </span>
                  </td>
                  <td>{r.provider}</td>
                  <td className="num">{r.tier ?? ""}</td>
                  <td className="num">{r.seeders ?? ""}</td>
                  <td className="num">{r.size_bytes != null ? bytes(r.size_bytes) : "unknown"}</td>
                  <td>
                    {r.held ? (
                      <span className="muted small">Held</span>
                    ) : (
                      <button type="button" className="small-button" onClick={() => void acquire(r.provider, r.external_id, label)}>
                        Download
                      </button>
                    )}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
      <div className="pager">
        <button type="button" disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - PAGE))}>
          Previous
        </button>
        <span className="muted small">
          {total === 0 ? 0 : offset + 1} to {Math.min(offset + PAGE, total)}
        </span>
        <button type="button" disabled={offset + PAGE >= total} onClick={() => setOffset(offset + PAGE)}>
          Next
        </button>
      </div>
    </section>
  );
}
