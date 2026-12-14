import { Terms } from "../Terms";
import { useState } from "react";
import { type Notice, intentWords, rowLabel, startDownload } from "../acquire";
import { api, errorText } from "../api";
import { bytes, when, words } from "../format";
import type { Snapshot as SnapshotData, TreePage } from "../types";
import { useLoad } from "../useLoad";

const TREE_PAGE = 200;

/** One snapshot: what it is, who lists it, what is held, and its files. */
export function Snapshot({ id }: { id: number }) {
  const snap = useLoad((s) => api<SnapshotData>(`/snapshots/${id}`, { signal: s }), String(id), undefined, ["torrents", "audit"]);
  const [notice, setNotice] = useState<Notice | null>(null);
  const [busy, setBusy] = useState(false);
  // Files and folders to fetch; empty means every file.
  const [chosen, setChosen] = useState<string[]>([]);
  const toggle = (p: string) => setChosen((c) => (c.includes(p) ? c.filter((x) => x !== p) : [...c, p]));

  const change = async (what: () => Promise<unknown>) => {
    setBusy(true);
    setNotice(null);
    try {
      await what();
      snap.reload();
    } catch (err) {
      setNotice({ text: errorText(err), error: true });
    } finally {
      setBusy(false);
    }
  };

  const s = snap.data;
  if (snap.error) return <p className="error">{snap.error}</p>;
  if (!s) return <p className="muted">Loading…</p>;

  const repoKey = `repo_type=${encodeURIComponent(s.repo_type)}&repo_id=${encodeURIComponent(s.repo_id)}`;
  const follow = (autoFetch: boolean, filter: string[] = s.follow?.file_filter ?? []) =>
    change(() =>
      api("/follows", { method: "PUT", body: { repo_type: s.repo_type, repo_id: s.repo_id, auto_fetch: autoFetch, file_filter: filter } }),
    );

  return (
    <div className="stack">
      <p className="small">
        <a href="#/catalog">Catalog</a>
      </p>
      <section className="card wide" aria-labelledby="snapshot-heading">
        <h2 id="snapshot-heading">{s.repo_type}</h2>
        <p className="title repo">{s.repo_id}</p>
        <dl className="facts">
          <dt>Revision</dt>
          <dd className="mono">{s.revision ?? "not pinned"}</dd>
          <dt>License</dt>
          <dd>{s.license ?? "unknown"}</dd>
          <dt>Size</dt>
          <dd>
            {bytes(s.total_size)} in {s.file_count.toLocaleString()} files
          </dd>
          <dt>Held here</dt>
          <dd>
            {s.files_held.toLocaleString()} of {s.file_count.toLocaleString()} files verified
          </dd>
          <dt>First seen</dt>
          <dd>{when(s.first_seen_at)}</dd>
        </dl>
        {notice && (
          <p className={notice.error ? "error" : "notice"} role="status">
            {notice.text}
          </p>
        )}
        {notice?.terms && <Terms terms={notice.terms} onNotice={setNotice} />}
        <div className="choices">
          <div>
            <h3>Keep</h3>
            <p className="muted small">
              {s.pinned ? "Pinned: clean-up never removes this revision." : "Not pinned. Clean-up may remove it when space runs short."}
              {s.manual && " It was downloaded by hand, so clean-up keeps it."}
            </p>
            <div className="inline">
              {s.pinned ? (
                <button type="button" className="quiet" disabled={busy} onClick={() => void change(() => api(`/snapshots/${id}/pin`, { method: "DELETE" }))}>
                  Unpin
                </button>
              ) : (
                <button type="button" disabled={busy} onClick={() => void change(() => api(`/snapshots/${id}/pin`, { method: "PUT" }))}>
                  Pin
                </button>
              )}
              {s.manual && (
                <button type="button" className="quiet" disabled={busy} onClick={() => void change(() => api(`/snapshots/${id}/manual`, { method: "DELETE" }))}>
                  Let clean-up remove it
                </button>
              )}
            </div>
          </div>
          <div>
            <h3>Follow</h3>
            <p className="muted small">
              {s.follow
                ? s.follow.auto_fetch
                  ? "Followed: every revision is kept, and new revisions download by themselves."
                  : "Followed: every revision is kept. New revisions are not downloaded by themselves."
                : "Following keeps every revision of this repository and can download new ones as they appear."}
            </p>
            <div className="inline">
              {s.follow ? (
                <>
                  <label>
                    <input type="checkbox" checked={s.follow.auto_fetch} disabled={busy} onChange={(e) => void follow(e.target.checked)} />
                    Download new revisions
                  </label>
                  <button type="button" className="quiet" disabled={busy} onClick={() => void change(() => api(`/follows?${repoKey}`, { method: "DELETE" }))}>
                    Unfollow
                  </button>
                </>
              ) : (
                <button type="button" disabled={busy} onClick={() => void follow(false)}>
                  Follow
                </button>
              )}
            </div>
            {s.follow?.auto_fetch && (
              <FollowFilter key={(s.follow.file_filter ?? []).join("\n")} filter={s.follow.file_filter ?? []} busy={busy} onSave={(f) => void follow(true, f)} />
            )}
          </div>
        </div>
      </section>

      <section className="card wide" aria-labelledby="sources-heading">
        <h2 id="sources-heading">Sources</h2>
        <Chosen chosen={chosen} onClear={() => setChosen([])} onAdd={(p) => setChosen((c) => (c.includes(p) ? c : [...c, p]))} />
        <div className="table-scroll">
          <table>
            <thead>
              <tr>
                <th>Listing</th>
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
              {s.listings.map((r) => (
                <tr key={`${r.provider}/${r.external_id}`}>
                  <td>
                    <span className="repo">{rowLabel(r)}</span>
                    <span className="muted small block">
                      {[r.health, r.security_status && r.security_status !== "safe" ? `security: ${r.security_status}` : null, intentWords(r.intents)]
                        .filter(Boolean)
                        .join(" · ")}
                    </span>
                  </td>
                  <td>{r.provider}</td>
                  <td className="num">{r.tier ?? ""}</td>
                  <td className="num">{r.seeders ?? ""}</td>
                  <td className="num">{bytes(r.size_bytes)}</td>
                  <td>
                    {r.held ? (
                      <span className="muted small">Held</span>
                    ) : (
                      <button type="button" className="small-button" onClick={() => void startDownload(r, chosen).then(setNotice)}>
                        {chosen.length > 0 ? "Download chosen" : "Download"}
                      </button>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        {s.listings.length === 0 && <p className="muted">No provider lists this revision now.</p>}
        {s.held.length > 0 && (
          <p className="muted small">
            Held:{" "}
            {s.held
              .map((h) => `${h.subset ? `${h.subset}, ` : ""}torrent ${h.torrent_id} on ${h.volume} (${words(h.engine_state ?? "unknown")})`)
              .join("; ")}
            . Make download links under <a href="#/torrents">Torrents</a>.
          </p>
        )}
      </section>

      <FileTree id={id} chosen={chosen} onToggle={toggle} />

      {s.other_revisions.length > 0 && (
        <section className="card wide" aria-labelledby="revisions-heading">
          <h2 id="revisions-heading">Other revisions</h2>
          <ul className="rows">
            {s.other_revisions.map((r) => (
              <li key={r.id}>
                <a href={`#/snapshot/${r.id}`} className="mono repo">
                  {r.revision ?? "unpinned"}
                </a>{" "}
                <span className="muted small">
                  first seen {when(r.first_seen_at)}
                  {r.held && " · held"}
                </span>
              </li>
            ))}
          </ul>
        </section>
      )}
    </div>
  );
}

/** Folder-by-folder view of a snapshot's files, so huge trees stay quick. */
function FileTree({ id, chosen, onToggle }: { id: number; chosen: string[]; onToggle: (path: string) => void }) {
  const [path, setPath] = useState("");
  const [offset, setOffset] = useState(0);
  const query = new URLSearchParams({ path, offset: String(offset), limit: String(TREE_PAGE) });
  const page = useLoad((s) => api<TreePage>(`/snapshots/${id}/tree?${query}`, { signal: s }), `${id}?${query}`);
  const open = (p: string) => {
    setPath(p);
    setOffset(0);
  };
  const parts = path ? path.split("/") : [];
  const total = page.data?.total ?? 0;

  return (
    <section className="card wide" aria-labelledby="files-heading">
      <h2 id="files-heading">Files</h2>
      <nav aria-label="Folder" className="crumbs small">
        <button type="button" className="link-button" onClick={() => open("")} aria-current={path === "" ? "location" : undefined}>
          top
        </button>
        {parts.map((name, i) => {
          const to = parts.slice(0, i + 1).join("/");
          return (
            <span key={to}>
              <span aria-hidden="true"> / </span>
              <button type="button" className="link-button" onClick={() => open(to)} aria-current={to === path ? "location" : undefined}>
                {name}
              </button>
            </span>
          );
        })}
      </nav>
      {page.error && <p className="error">{page.error}</p>}
      <div className="table-scroll">
        <table>
          <thead>
            <tr>
              <th>
                <span className="visually-hidden">Choose</span>
              </th>
              <th>Name</th>
              <th className="num">Size</th>
              <th className="num">Held here</th>
            </tr>
          </thead>
          <tbody>
            {page.data?.entries.map((e) => (
              <tr key={e.path}>
                <td>
                  <input
                    type="checkbox"
                    aria-label={`Choose ${e.dir ? "folder" : "file"} ${e.name}`}
                    checked={chosen.includes(e.dir ? `${e.path}/` : e.path)}
                    onChange={() => onToggle(e.dir ? `${e.path}/` : e.path)}
                  />
                </td>
                <td className="repo">
                  {e.dir ? (
                    <button type="button" className="link-button" onClick={() => open(e.path)}>
                      {e.name}/
                    </button>
                  ) : (
                    <>
                      {e.name}
                      {e.sha256 && (
                        <span className="muted small block mono" title="SHA-256">
                          {e.sha256.slice(0, 16)}…
                        </span>
                      )}
                    </>
                  )}
                </td>
                <td className="num nowrap">{bytes(e.size)}</td>
                <td className="num nowrap">{e.dir ? `${e.files_held} of ${e.files}` : e.files_held ? "yes" : "no"}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {total > TREE_PAGE && (
        <div className="pager">
          <button type="button" disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - TREE_PAGE))}>
            Previous
          </button>
          <span className="muted small">
            {offset + 1} to {Math.min(offset + TREE_PAGE, total)} of {total.toLocaleString()}
          </span>
          <button type="button" disabled={offset + TREE_PAGE >= total} onClick={() => setOffset(offset + TREE_PAGE)}>
            Next
          </button>
        </div>
      )}
    </section>
  );
}

/** What a download will fetch: every file, or the chosen files, folders and patterns. */
function Chosen({ chosen, onClear, onAdd }: { chosen: string[]; onClear: () => void; onAdd: (pattern: string) => void }) {
  const [pattern, setPattern] = useState("");
  const add = () => {
    const p = pattern.trim();
    if (p) onAdd(p);
    setPattern("");
  };
  return (
    <div className="stack small">
      <p className="muted">
        {chosen.length === 0
          ? "Downloads fetch every file. Tick files or folders below, or add a pattern such as *Q4_K_M*, to fetch only those."
          : `Downloads fetch only: ${chosen.join(", ")}.`}
      </p>
      <form
        className="inline"
        onSubmit={(e) => {
          e.preventDefault();
          add();
        }}
      >
        <label>
          <span className="visually-hidden">File pattern</span>
          <input type="text" value={pattern} placeholder="*Q4_K_M*" onChange={(e) => setPattern(e.target.value)} />
        </label>
        <button type="submit" className="quiet" disabled={!pattern.trim()}>
          Add pattern
        </button>
        {chosen.length > 0 && (
          <button type="button" className="quiet" onClick={onClear}>
            Fetch every file
          </button>
        )}
      </form>
    </div>
  );
}

/** Which files new revisions of a followed repository fetch. */
function FollowFilter({ filter, busy, onSave }: { filter: string[]; busy: boolean; onSave: (filter: string[]) => void }) {
  const [text, setText] = useState(filter.join(", "));
  const parsed = text
    .split(/[,\n]/)
    .map((p) => p.trim())
    .filter(Boolean);
  return (
    <form
      className="inline small"
      onSubmit={(e) => {
        e.preventDefault();
        onSave(parsed);
      }}
    >
      <label>
        Only files matching
        <input type="text" value={text} placeholder="every file" onChange={(e) => setText(e.target.value)} />
      </label>
      <button type="submit" className="quiet" disabled={busy || parsed.join(",") === filter.join(",")}>
        Save
      </button>
    </form>
  );
}
