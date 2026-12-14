import { Terms } from "../Terms";
import { useState, type FormEvent } from "react";
import {
  type Notice,
  type RepoLookup,
  addFromHuggingFace,
  addImport,
  fileBase64,
  intentWords,
  rowLabel,
  startDownload,
} from "../acquire";
import { api, errorText } from "../api";
import { bytes } from "../format";
import type { CatalogPage, CatalogRow, Found, Provider, Storage } from "../types";
import { useLoad } from "../useLoad";

const PAGE = 50;

const GB = 1e9;
/** Size ranges offered as a filter. */
export const SIZES: Record<string, { min?: number; max?: number }> = {
  "under 10 GB": { max: 10 * GB },
  "10 to 100 GB": { min: 10 * GB, max: 100 * GB },
  "100 GB to 1 TB": { min: 100 * GB, max: 1000 * GB },
  "over 1 TB": { min: 1000 * GB },
};
/** Common file formats of model weights and datasets. */
const FORMATS = ["safetensors", "gguf", "bin", "pt", "onnx", "parquet", "jsonl", "arrow", "csv"];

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

/** Offers to look up a magnet or info hash no catalog lists. */
function Unlisted({ magnet, onNotice }: { magnet: string; onNotice: (n: Notice) => void }) {
  const [busy, setBusy] = useState(false);
  const add = async () => {
    setBusy(true);
    onNotice(await addImport({ magnet }, "the torrent"));
    setBusy(false);
  };
  return (
    <p className="row-head">
      <span className="muted">
        No catalog lists this torrent. Nunatak can ask its peers for the file list, then download it.
      </span>
      <button type="button" className="small-button" disabled={busy} onClick={() => void add()}>
        Download this torrent
      </button>
    </p>
  );
}

/** Adds a .torrent file, or files already on a volume. */
function Import({ onNotice }: { onNotice: (n: Notice) => void }) {
  const storage = useLoad((s) => api<Storage>("/storage", { signal: s }));
  const volumes = storage.data?.volumes ?? [];
  const [kind, setKind] = useState<"model" | "dataset">("model");
  const [file, setFile] = useState<File | null>(null);
  const [volume, setVolume] = useState("");
  const [path, setPath] = useState("");
  const [busy, setBusy] = useState(false);

  const sendTorrent = async (e: FormEvent) => {
    e.preventDefault();
    if (!file) return;
    setBusy(true);
    const torrent = await fileBase64(file);
    onNotice(await addImport({ torrent, repo_type: kind }, file.name));
    setBusy(false);
  };
  const sendPath = async (e: FormEvent) => {
    e.preventDefault();
    const v = volume || volumes[0]?.name;
    if (!v || !path.trim()) return;
    setBusy(true);
    onNotice(await addImport({ volume: v, path: path.trim(), repo_type: kind }, path.trim()));
    setBusy(false);
  };

  return (
    <details className="import">
      <summary>Add a .torrent file or files already on a volume</summary>
      <label>
        List it as a{" "}
        <select value={kind} onChange={(e) => setKind(e.target.value as "model" | "dataset")}>
          <option value="model">model</option>
          <option value="dataset">dataset</option>
        </select>
      </label>
      <form className="inline" onSubmit={(e) => void sendTorrent(e)}>
        <input
          type="file"
          accept=".torrent,application/x-bittorrent"
          aria-label=".torrent file"
          onChange={(e) => setFile(e.target.files?.[0] ?? null)}
        />
        <button type="submit" disabled={busy || !file}>
          Download it
        </button>
      </form>
      <form className="inline" onSubmit={(e) => void sendPath(e)}>
        <select aria-label="Volume" value={volume} onChange={(e) => setVolume(e.target.value)}>
          {volumes.map((v) => (
            <option key={v.name} value={v.name}>
              {v.name}
            </option>
          ))}
        </select>
        <input
          className="grow"
          placeholder="Folder inside the volume, such as imports/my-model"
          aria-label="Folder inside the volume"
          value={path}
          onChange={(e) => setPath(e.target.value)}
        />
        <button type="submit" disabled={busy || volumes.length === 0}>
          Seed it
        </button>
      </form>
      <p className="muted">
        Files on a volume are hardlinked into Nunatak&apos;s folder and seeded; the originals stay where they are.
        They must be on the same filesystem as the volume.
      </p>
    </details>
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
      {found?.lookup.kind === "torrent" && found.items.length === 0 && (
        <Unlisted magnet={input.trim()} onNotice={onNotice} />
      )}
      <Import onNotice={onNotice} />
    </section>
  );
}

export function Catalog() {
  const [draft, setDraft] = useState("");
  const [q, setQ] = useState("");
  const [provider, setProvider] = useState("");
  const [held, setHeld] = useState("");
  const [repoType, setRepoType] = useState("");
  const [tier, setTier] = useState("");
  const [health, setHealth] = useState("");
  const [format, setFormat] = useState("");
  const [size, setSize] = useState("");
  const [sort, setSort] = useState("repo");
  const [offset, setOffset] = useState(0);
  const [notice, setNotice] = useState<Notice | null>(null);
  const query = new URLSearchParams({ limit: String(PAGE), offset: String(offset) });
  if (q) query.set("q", q);
  if (provider) query.set("provider", provider);
  if (held) query.set("held", held);
  if (repoType) query.set("repo_type", repoType);
  if (tier) query.set("tier", tier);
  if (health) query.set("health", health);
  if (format) query.set("format", format);
  const range = SIZES[size];
  if (range?.min !== undefined) query.set("min_size", String(range.min));
  if (range?.max !== undefined) query.set("max_size", String(range.max));
  if (sort !== "repo") query.set("sort", sort);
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
      {notice?.terms && <Terms terms={notice.terms} onNotice={setNotice} />}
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
          <label>
            Type
            <select value={repoType} onChange={(e) => filter(setRepoType)(e.target.value)}>
              <option value="">all</option>
              <option value="model">models</option>
              <option value="dataset">datasets</option>
            </select>
          </label>
          <label>
            Tier
            <select value={tier} onChange={(e) => filter(setTier)(e.target.value)}>
              <option value="">all</option>
              <option value="0">0</option>
              <option value="1">1</option>
              <option value="2">2</option>
            </select>
          </label>
          <label>
            Health
            <select value={health} onChange={(e) => filter(setHealth)(e.target.value)}>
              <option value="">all</option>
              <option value="endangered">endangered (0 to 2 seeders)</option>
              <option value="vulnerable">vulnerable (3 to 9)</option>
              <option value="immortal">immortal (10 or more)</option>
            </select>
          </label>
          <label>
            Format
            <select value={format} onChange={(e) => filter(setFormat)(e.target.value)}>
              <option value="">all</option>
              {FORMATS.map((f) => (
                <option key={f} value={f}>
                  {f}
                </option>
              ))}
            </select>
          </label>
          <label>
            Size
            <select value={size} onChange={(e) => filter(setSize)(e.target.value)}>
              <option value="">any</option>
              {Object.keys(SIZES).map((k) => (
                <option key={k} value={k}>
                  {k}
                </option>
              ))}
            </select>
          </label>
          <label>
            Order
            <select value={sort} onChange={(e) => filter(setSort)(e.target.value)}>
              <option value="repo">by name</option>
              <option value="seeders">fewest seeders first</option>
              <option value="most_seeders">most seeders first</option>
              <option value="size">largest first</option>
              <option value="smallest">smallest first</option>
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
