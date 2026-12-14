import { useState } from "react";
import { api, errorText } from "../api";
import { bytes, rate, words } from "../format";
import type { CreatedToken, Held, Job, ServedFile, Storage } from "../types";
import { useLoad } from "../useLoad";

/** The folders a link can be limited to: every parent folder of a file. */
export function folders(files: ServedFile[]): string[] {
  const out = new Set<string>();
  for (const f of files) {
    const parts = f.path.split("/");
    for (let i = 1; i < parts.length; i++) out.add(parts.slice(0, i).join("/"));
  }
  return [...out].sort();
}

/** A folder of a file tree built from flat paths. */
export interface TreeNode {
  name: string;
  size: number;
  files: number;
  dirs: Map<string, TreeNode>;
  leaves: ServedFile[];
}

/** Groups flat file paths into folders, with each folder's size and file count. */
export function buildTree(files: ServedFile[]): TreeNode {
  const root: TreeNode = { name: "", size: 0, files: 0, dirs: new Map(), leaves: [] };
  for (const f of files) {
    const parts = f.path.split("/");
    let node = root;
    node.size += f.size;
    node.files += 1;
    for (const part of parts.slice(0, -1)) {
      let next = node.dirs.get(part);
      if (!next) {
        next = { name: part, size: 0, files: 0, dirs: new Map(), leaves: [] };
        node.dirs.set(part, next);
      }
      next.size += f.size;
      next.files += 1;
      node = next;
    }
    node.leaves.push(f);
  }
  return root;
}

/** One folder; its contents are drawn only while it is open, so huge trees stay quick. */
function Folder({ node, open: startOpen }: { node: TreeNode; open?: boolean }) {
  const [open, setOpen] = useState(startOpen ?? false);
  const body = (
    <ul className="files">
      {[...node.dirs.values()]
        .sort((a, b) => a.name.localeCompare(b.name))
        .map((d) => (
          <li key={d.name} className="folder">
            <Folder node={d} />
          </li>
        ))}
      {node.leaves.map((f) => (
        <li key={f.path}>
          <span>{f.path.split("/").pop()}</span>
          <span className="num muted">{bytes(f.size)}</span>
        </li>
      ))}
    </ul>
  );
  if (startOpen) return body;
  return (
    <>
      <button type="button" className="link-button" aria-expanded={open} onClick={() => setOpen(!open)}>
        {open ? "▾" : "▸"} {node.name}/
      </button>{" "}
      <span className="muted small">
        {node.files.toLocaleString()} files, {bytes(node.size)}
      </span>
      {open && body}
    </>
  );
}

/** Checking files now, and moving the torrent to another volume. */
function Upkeep({ torrent, onDone }: { torrent: Held; onDone: () => void }) {
  const storage = useLoad((s) => api<Storage>("/storage", { signal: s }), "");
  const [to, setTo] = useState("");
  const [notice, setNotice] = useState<{ text: string; error: boolean } | null>(null);
  const targets = (storage.data?.volumes ?? []).filter((v) => v.roles.includes("archive") && v.name !== torrent.volume);
  const ask = async (path: string, body: unknown, done: (j: Job) => string) => {
    setNotice(null);
    try {
      const job = await api<Job>(path, { method: "POST", body });
      setNotice({ text: done(job), error: false });
      onDone();
    } catch (err) {
      setNotice({ text: errorText(err), error: true });
    }
  };
  return (
    <div className="inline small">
      <button
        type="button"
        className="quiet"
        onClick={() => void ask("/verify", { torrent_id: torrent.torrent_id }, (j) => `Checking every file as job ${j.id}. See Jobs.`)}
      >
        Check files now
      </button>
      {targets.length > 0 && (
        <>
          <label>
            Move to
            <select value={to} onChange={(e) => setTo(e.target.value)}>
              <option value="">the archive volume with most room</option>
              {targets.map((v) => (
                <option key={v.name} value={v.name}>
                  {v.name}
                </option>
              ))}
            </select>
          </label>
          <button
            type="button"
            className="quiet"
            onClick={() =>
              void ask("/migrations", { torrent_id: torrent.torrent_id, to: to || null }, (j) => `Moving it as job ${j.id}. It keeps seeding meanwhile.`)
            }
          >
            Move
          </button>
        </>
      )}
      {notice && (
        <p className={notice.error ? "error" : "notice"} role="status">
          {notice.text}
        </p>
      )}
    </div>
  );
}

function LinkMaker({ torrentId }: { torrentId: number }) {
  const files = useLoad((s) => api<ServedFile[]>(`/torrents/${torrentId}/files`, { signal: s }), String(torrentId));
  const [prefix, setPrefix] = useState("");
  const [hours, setHours] = useState(168);
  const [made, setMade] = useState<CreatedToken | null>(null);
  const [error, setError] = useState<string | null>(null);

  const create = async () => {
    setError(null);
    try {
      setMade(
        await api<CreatedToken>("/downloads/tokens", {
          method: "POST",
          body: { torrent_id: torrentId, prefix: prefix || null, expires_hours: hours },
        }),
      );
    } catch (err) {
      setError(errorText(err));
    }
  };

  const list = files.data ?? [];
  const total = list.reduce((sum, f) => sum + f.size, 0);
  return (
    <div className="detail">
      {files.error && <p className="error">{files.error}</p>}
      <p className="muted small">
        {list.length} files, {bytes(total)}
      </p>
      <div className="inline">
        <label>
          Folder
          <select value={prefix} onChange={(e) => setPrefix(e.target.value)}>
            <option value="">All files</option>
            {folders(list).map((f) => (
              <option key={f} value={f}>
                {f}
              </option>
            ))}
          </select>
        </label>
        <label>
          Expires after
          <select value={hours} onChange={(e) => setHours(Number(e.target.value))}>
            <option value={24}>1 day</option>
            <option value={168}>1 week</option>
            <option value={720}>30 days</option>
          </select>
        </label>
        <button type="button" onClick={() => void create()} disabled={list.length === 0}>
          Create download link
        </button>
      </div>
      {error && <p className="error">{error}</p>}
      {made && (
        <div className="notice" role="status">
          <p>
            Link for {made.files} files ({bytes(made.bytes)}), valid until {new Date(made.expires_at).toLocaleString()}. It
            is shown only once. Anyone with it can download these files.
          </p>
          <code className="copy">{`${window.location.origin}${made.manifest}`}</code>
          <p className="muted small">
            Fetch everything with <code>aria2c -i &lt;link&gt;</code>, which keeps the folders, resumes and checks each
            file.
          </p>
          {made.zip && (
            <p className="small">
              Or{" "}
              <a href={made.zip} download>
                download everything as one ZIP
              </a>{" "}
              ({bytes(made.bytes)}, not resumable).
            </p>
          )}
        </div>
      )}
      <details>
        <summary>Files</summary>
        <Folder node={buildTree(list)} open />
      </details>
    </div>
  );
}

export function Torrents() {
  const held = useLoad((s) => api<Held[]>("/torrents", { signal: s }), "", 30_000, ["torrents"]);
  const [open, setOpen] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);

  const remove = async (t: Held) => {
    const name = t.repo_id ?? `torrent ${t.torrent_id}`;
    if (!window.confirm(`Remove ${name} and delete its files from ${t.volume}?`)) return;
    setError(null);
    try {
      await api(`/torrents/${t.torrent_id}`, { method: "DELETE" });
      held.reload();
    } catch (err) {
      setError(errorText(err));
    }
  };

  return (
    <section className="card wide" aria-labelledby="torrents-heading">
      <h2 id="torrents-heading">Torrents</h2>
      {held.error && <p className="error">{held.error}</p>}
      {error && <p className="error">{error}</p>}
      {held.data?.length === 0 && <p className="muted">Nothing is held yet. Start a download from the catalog.</p>}
      <ul className="rows">
        {held.data?.map((t) => (
          <li key={t.torrent_id}>
            <div className="row-head">
              <strong className="repo">{t.repo_id ?? `torrent ${t.torrent_id}`}</strong>
              <span className="muted">
                {words(t.state)} on {t.volume}
              </span>
              <span className="spacer" />
              {t.engine && (
                <span className="muted small num">
                  {(t.engine.progress_ppm / 10_000).toFixed(1)}% · {t.engine.peers} peers · up {rate(t.engine.upload_rate)}
                </span>
              )}
              <button type="button" className="small-button" onClick={() => setOpen(open === t.torrent_id ? null : t.torrent_id)}>
                {open === t.torrent_id ? "Close" : "Files and links"}
              </button>
              <button type="button" className="small-button quiet" onClick={() => void remove(t)}>
                Remove
              </button>
            </div>
            {open === t.torrent_id && (
              <>
                {t.state === "seeding" && <Upkeep torrent={t} onDone={held.reload} />}
                <LinkMaker torrentId={t.torrent_id} />
              </>
            )}
          </li>
        ))}
      </ul>
    </section>
  );
}
