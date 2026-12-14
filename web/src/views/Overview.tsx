import { api } from "../api";
import { bytes, percent, when, words } from "../format";
import type { EngineStatus, Provider, Stats, StatsMove, Storage, VpnStatus } from "../types";
import { useLoad } from "../useLoad";

const EVERY_MS = 15_000;

function Meter({ used, reserved, budget }: { used: number; reserved: number; budget: number }) {
  const u = percent(used, budget);
  const r = percent(reserved, budget);
  return (
    <div className="meter" role="img" aria-label={`${bytes(used)} used and ${bytes(reserved)} reserved of ${bytes(budget)}`}>
      <span className="meter-used" style={{ width: `${u}%` }} />
      <span className="meter-reserved" style={{ width: `${Math.min(r, 100 - u)}%` }} />
    </div>
  );
}

/** How far a move or rolling download has got, in words. */
export function moveText(m: StatsMove): string {
  const p = m.progress ?? {};
  const num = (k: string) => (typeof p[k] === "number" ? (p[k] as number) : 0);
  if (m.state === "queued") return "waiting";
  if (num("files_total") > 0 && "files_moved" in p) {
    return `${num("files_moved")} of ${num("files_total")} files moved to the archive`;
  }
  if (num("bytes_total") > 0) {
    return `${percent(num("bytes_done"), num("bytes_total"))}% of ${bytes(num("bytes_total"))}`;
  }
  return typeof p.stage === "string" ? words(p.stage) : "running";
}

function Contribution({ stats }: { stats: Stats }) {
  return (
    <>
      <dl className="facts">
        <dt>Uploaded</dt>
        <dd>{bytes(stats.uploaded_bytes)}</dd>
        <dt>Downloaded</dt>
        <dd>{bytes(stats.downloaded_bytes)}</dd>
        <dt>Ratio</dt>
        <dd>{stats.ratio === null ? "none yet" : stats.ratio.toFixed(2)}</dd>
        <dt>Served to clients</dt>
        <dd>
          {stats.served_count.toLocaleString()} files, {bytes(stats.served_bytes)}
        </dd>
      </dl>
      {stats.top.length > 0 && (
        <>
          <h3 className="small">Uploaded most</h3>
          <ul className="plain">
            {stats.top.map((t) => (
              <li key={t.torrent_id} className="row-head">
                <span>{t.label}</span>
                <span className="spacer" />
                <span className="num">{bytes(t.uploaded_bytes)}</span>
              </li>
            ))}
          </ul>
        </>
      )}
    </>
  );
}

function Moves({ title, rows, empty }: { title: string; rows: StatsMove[]; empty: string }) {
  return (
    <>
      <h3 className="small">{title}</h3>
      {rows.length === 0 ? (
        <p className="muted small">{empty}</p>
      ) : (
        <ul className="plain">
          {rows.map((m) => (
            <li key={m.job_id} className="row-head">
              <span>{m.label}</span>
              <span className="spacer" />
              <span className="muted small">
                job {m.job_id}: {moveText(m)}
              </span>
            </li>
          ))}
        </ul>
      )}
    </>
  );
}

export function Overview() {
  const storage = useLoad((s) => api<Storage>("/storage", { signal: s }), "", EVERY_MS, ["storage"]);
  const engine = useLoad((s) => api<EngineStatus>("/engine", { signal: s }), "", EVERY_MS, ["engine"]);
  const vpn = useLoad((s) => api<VpnStatus>("/vpn", { signal: s }), "", EVERY_MS, ["vpn"]);
  const providers = useLoad((s) => api<Provider[]>("/providers", { signal: s }), "", EVERY_MS);
  const stats = useLoad((s) => api<Stats>("/stats", { signal: s }), "", EVERY_MS, ["jobs"]);

  return (
    <div className="grid">
      <section className="card wide" aria-labelledby="storage-heading">
        <h2 id="storage-heading">Storage</h2>
        {storage.error && <p className="error">{storage.error}</p>}
        {storage.data?.pressure && storage.data.pressure.volumes.length > 0 && (
          <p className="notice" role="status">
            {storage.data.pressure.volumes.join(", ")} is filling faster than the archive takes data. New downloads
            wait there until migrations free space
            {storage.data.pressure.download_limit
              ? `, and downloads are held to ${bytes(storage.data.pressure.download_limit)}/s`
              : ""}
            .
          </p>
        )}
        {storage.data && !storage.data.configured && (
          <p className="muted">No volumes are configured. Add a [[volume]] section to the config file.</p>
        )}
        <ul className="rows">
          {storage.data?.volumes.map((v) => (
            <li key={v.name}>
              <div className="row-head">
                <strong>{v.name}</strong>
                <span className="muted">{v.roles.join(" and ")}</span>
                <span className="spacer" />
                <span className="num">
                  {bytes(v.used_bytes)} of {bytes(v.budget_bytes)}
                </span>
              </div>
              <Meter used={v.used_bytes} reserved={v.reserved_bytes} budget={v.budget_bytes} />
              <p className="muted small">
                {bytes(v.available_bytes)} left in the budget
                {v.reserved_bytes > 0 && `, ${bytes(v.reserved_bytes)} reserved for work in progress`}
                {v.probe?.available_bytes != null && `, ${bytes(v.probe.available_bytes)} free on disk`}
                {v.probe && !v.probe.ok && `. Not usable: ${v.probe.error ?? "unknown error"}`}
              </p>
            </li>
          ))}
        </ul>
      </section>

      <section className="card" aria-labelledby="contribution-heading">
        <h2 id="contribution-heading">Contribution</h2>
        {stats.error && <p className="error">{stats.error}</p>}
        {stats.data && <Contribution stats={stats.data} />}
      </section>

      <section className="card" aria-labelledby="moving-heading">
        <h2 id="moving-heading">Moving</h2>
        {stats.data && (
          <>
            <Moves title="Between volumes" rows={stats.data.moves} empty="No moves in progress." />
            <Moves
              title="Larger than a download volume"
              rows={stats.data.rolling}
              empty="Nothing is being fetched a few files at a time."
            />
          </>
        )}
      </section>

      <section className="card" aria-labelledby="engine-heading">
        <h2 id="engine-heading">Torrent engine</h2>
        {engine.error && <p className="error">{engine.error}</p>}
        {engine.data && (
          <dl className="facts">
            <dt>State</dt>
            <dd>{words(engine.data.state)}</dd>
            {engine.data.libtorrent && (
              <>
                <dt>libtorrent</dt>
                <dd>{engine.data.libtorrent}</dd>
              </>
            )}
            <dt>Listening on</dt>
            <dd>{engine.data.listening.length ? engine.data.listening.join(", ") : "nothing yet"}</dd>
            {engine.data.last_error && (
              <>
                <dt>Last error</dt>
                <dd>{engine.data.last_error}</dd>
              </>
            )}
          </dl>
        )}
      </section>

      <section className="card" aria-labelledby="vpn-heading">
        <h2 id="vpn-heading">VPN</h2>
        {vpn.error && <p className="error">{vpn.error}</p>}
        {vpn.data && !vpn.data.configured && (
          <p className="muted">No VPN is configured. Traffic goes out through the container's own network.</p>
        )}
        {vpn.data?.held && (
          <p className="notice" role="status">
            Transfers are paused until the VPN is running again.
          </p>
        )}
        {vpn.data?.configured && (
          <dl className="facts">
            <dt>Status</dt>
            <dd>{vpn.data.vpn ?? "unknown"}</dd>
            <dt>Forwarded port</dt>
            <dd>{vpn.data.forwarded_port ?? "none"}</dd>
            <dt>Engine port</dt>
            <dd>{vpn.data.engine_port ?? "from the config file"}</dd>
            <dt>Checked</dt>
            <dd>{when(vpn.data.checked_at)}</dd>
            {vpn.data.error && (
              <>
                <dt>Error</dt>
                <dd>{vpn.data.error}</dd>
              </>
            )}
          </dl>
        )}
      </section>

      <section className="card wide" aria-labelledby="providers-heading">
        <h2 id="providers-heading">Providers</h2>
        {providers.error && <p className="error">{providers.error}</p>}
        <div className="table-scroll">
          <table>
            <thead>
              <tr>
                <th>Provider</th>
                <th className="num">Listings</th>
                <th>Last sync</th>
                <th>Last error</th>
              </tr>
            </thead>
            <tbody>
              {providers.data?.map((p) => (
                <tr key={p.name}>
                  <td>{p.name}</td>
                  <td className="num">
                    {p.listings.toLocaleString()}
                    {p.stale_listings > 0 && <span className="muted"> ({p.stale_listings.toLocaleString()} gone)</span>}
                  </td>
                  <td className="nowrap">{when(p.last_sync_at)}</td>
                  <td>{p.last_error ?? ""}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        {providers.data?.length === 0 && <p className="muted">No provider has synced yet.</p>}
      </section>
    </div>
  );
}
