import { useState, type FormEvent } from "react";
import { type Notice, type RepoLookup, addFromHuggingFace, intentWords, rowLabel, startDownload } from "../acquire";
import { api, errorText } from "../api";
import { bytes } from "../format";
import type { CatalogPage, CatalogRow, Found, Provider } from "../types";
import { useLoad } from "../useLoad";

const PAGE = 50;

/** One table of catalog listings, used for search results and lookups. */
function Listings({ rows, onNotice }: { rows: CatalogRow[]; onNotice: (n: Notice) => void }) {
  return (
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
          {rows.map((r) => (
            <tr key={`${r.provider}/${r.external_id}`}>
              <td>
                {r.snapshot_id !== null ? (
                  <a className="repo" href={`#/snapshot/${r.snapshot_id}`}>
                    {rowLabel(r)}
                  </a>
                ) : (
                  <span className="repo">{rowLabel(r)}</span>
                )}
                <span className="muted small block">
                  {[
                    r.repo_type,
                    r.license,
                    r.health,
                    r.security_status && r.security_status !== "safe" ? `security: ${r.security_status}` : null,
                    intentWords(r.intents),
                  ]
                    .filter(Boolean)
                    .join(" · ")}
                </span>
              </td>
              <td>{r.provider}</td>
              <td className="num">{r.tier ?? ""}</td>
              <td className="num">{r.seeders ?? ""}</td>
              <td className="num nowrap">{bytes(r.size_bytes)}</td>
              <td>
                {r.held ? (
                  <span className="muted small">Held</span>
                ) : (
                  <button type="button" className="small-button" onClick={() => void startDownload(r).then(onNotice)}>
                    Download
                  </button>
                )}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

/** Offers to fetch a repository from Hugging Face when no torrent will do. */
function HuggingFace({ repo, onNotice }: { repo: RepoLookup; onNotice: (n: Notice) => void }) {
  const [busy, setBusy] = useState(false);
  const add = async () => {
    setBusy(true);
    onNotice(await addFromHuggingFace(repo));
    setBusy(false);
  };
  return (
    <p className="row-head">
      <span className="muted">
        Not listed, or want a different commit? Nunatak can download {repo.repo_id} from Hugging Face over HTTPS
        and seed it as a torrent of its own.
      </span>
      <button type="button" className="small-button" disabled={busy} onClick={() => void add()}>
        Download from Hugging Face
      </button>
    </p>
  );
}

/** Finds what a pasted repository, URL, magnet link or hash matches. */
function Add({ onNotice }: { onNotice: (n: Notice) => void }) {
  const [input, setInput] = useState("");
  const [found, setFound] = useState<Found | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const look = async (e: FormEvent) => {
    e.preventDefault();
    setError(null);
    setFound(null);
    if (!input.trim()) return;
    setBusy(true);
    try {
      setFound(await api<Found>(`/find?${new URLSearchParams({ q: input.trim() })}`));
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <section className="card wide" aria-labelledby="add-heading">
      <h2 id="add-heading">Add</h2>
      <form className="inline" onSubmit={(e) => void look(e)}>
        <input
          className="grow"
          placeholder="org/name, a Hugging Face link, a magnet link or a SHA-256"
          aria-label="Repository, link or hash to add"
          value={input}
          onChange={(e) => setInput(e.target.value)}
        />
        <button type="submit" disabled={busy}>
          Look up
        </button>
      </form>
      {error && <p className="error">{error}</p>}
      {found && found.items.length > 0 && <Listings rows={found.items} onNotice={onNotice} />}
      {found?.note && <p className="muted">{found.note}</p>}
      {found?.lookup.kind === "repository" && (
        <HuggingFace repo={found.lookup as unknown as RepoLookup} onNotice={onNotice} />
      )}
    </section>
  );
}

export function Catalog() {
  const [draft, setDraft] = useState("");
  const [q, setQ] = useState("");
  const [provider, setProvider] = useState("");
  const [held, setHeld] = useState("");
  const [offset, setOffset] = useState(0);
  const [notice, setNotice] = useState<Notice | null>(null);
  const query = new URLSearchParams({ limit: String(PAGE), offset: String(offset) });
  if (q) query.set("q", q);
  if (provider) query.set("provider", provider);
  if (held) query.set("held", held);
  const page = useLoad((s) => api<CatalogPage>(`/catalog?${query}`, { signal: s }), query.toString());
  const providers = useLoad((s) => api<Provider[]>("/providers", { signal: s }));

  const search = (e: FormEvent) => {
    e.preventDefault();
    setOffset(0);
    setQ(draft.trim());
  };
  const filter = (set: (v: string) => void) => (v: string) => {
    setOffset(0);
    set(v);
  };

  const total = page.data?.total ?? 0;
  return (
    <div className="stack">
      {notice && (
        <p className={notice.error ? "error" : "notice"} role="status">
          {notice.text}
        </p>
      )}
      <Add onNotice={setNotice} />
      <section className="card wide" aria-labelledby="catalog-heading">
        <h2 id="catalog-heading">Catalog</h2>
        <form className="inline" onSubmit={search} role="search">
          <input
            type="search"
            className="grow"
            placeholder="Search by repository, such as org/model"
            aria-label="Search the catalog"
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
          />
          <button type="submit">Search</button>
        </form>
        <div className="inline">
          <label>
            Provider
            <select value={provider} onChange={(e) => filter(setProvider)(e.target.value)}>
              <option value="">all</option>
              {providers.data?.map((p) => (
                <option key={p.name} value={p.name}>
                  {p.name}
                </option>
              ))}
            </select>
          </label>
          <label>
            Show
            <select value={held} onChange={(e) => filter(setHeld)(e.target.value)}>
              <option value="">everything</option>
              <option value="true">held here</option>
              <option value="false">not held</option>
            </select>
          </label>
        </div>
        {page.error && <p className="error">{page.error}</p>}
        <p className="muted small">
          {total.toLocaleString()} listings{q && ` matching "${q}"`}
        </p>
        {page.data && <Listings rows={page.data.items} onNotice={setNotice} />}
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
    </div>
  );
}
