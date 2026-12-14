import { useState, type FormEvent } from "react";
import { api, errorText } from "../api";
import { bytes, when } from "../format";
import type { Follow, PlannerSettings, PlannerSettingsView, Provider, Storage, Transfers, TransfersView, VpnStatus } from "../types";
import { useLoad } from "../useLoad";

const WEIGHTS = ["tier", "scarcity", "intent", "usage", "size"] as const;

/** Planner settings and followed repositories. */
export function Settings() {
  return (
    <div className="stack">
      <TransfersForm />
      <PlannerForm />
      <Follows />
      <Configuration />
    </div>
  );
}

const MB = 1_000_000;
/** Rate fields, shown in MB/s. */
const RATES: { key: keyof Transfers; label: string; hint: string }[] = [
  { key: "download_rate_limit", label: "Torrent downloads (MB/s)", hint: "All torrents together." },
  { key: "upload_rate_limit", label: "Torrent uploads (MB/s)", hint: "Seeding, all torrents together." },
  { key: "client_max_rate", label: "Client downloads (MB/s)", hint: "Files served to download links, together." },
];

/** Speed limits and the active seeding set, applied at once. */
export function TransfersForm() {
  const view = useLoad((s) => api<TransfersView>("/settings/transfers", { signal: s }));
  const [draft, setDraft] = useState<Transfers | null>(null);
  const [notice, setNotice] = useState<{ text: string; error: boolean } | null>(null);
  const [busy, setBusy] = useState(false);

  if (view.error) return <p className="error">{view.error}</p>;
  if (!view.data) return <p className="muted">Loading…</p>;
  const current = draft ?? view.data.settings;
  const set = (key: keyof Transfers, value: number) => setDraft({ ...current, [key]: value });
  const complete = Object.values(current).every((n) => Number.isFinite(n) && n >= 0);

  const send = async (method: "PUT" | "DELETE", body?: Transfers) => {
    setBusy(true);
    setNotice(null);
    try {
      await api<TransfersView>("/settings/transfers", body ? { method, body } : { method });
      setDraft(null);
      view.reload();
      setNotice({ text: method === "PUT" ? "Saved and applied." : "Back to the config file's values.", error: false });
    } catch (err) {
      setNotice({ text: errorText(err), error: true });
    } finally {
      setBusy(false);
    }
  };

  return (
    <section className="card wide" aria-labelledby="transfers-heading">
      <h2 id="transfers-heading">Transfers</h2>
      <p className="muted small">
        0 means no limit. Changes apply at once.{" "}
        {view.data.saved ? "These values replace the config file's until you reset them." : "These values come from the config file."}
      </p>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          void send("PUT", current);
        }}
      >
        <div className="form-grid">
          {RATES.map((r) => (
            <label key={r.key}>
              {r.label}
              <input
                type="number"
                min={0}
                step="any"
                value={Number.isFinite(current[r.key]) ? current[r.key] / MB : ""}
                onChange={(e) => set(r.key, e.target.value.trim() === "" ? NaN : Math.round(Number(e.target.value) * MB))}
              />
              <span className="hint">{r.hint}</span>
            </label>
          ))}
          <label>
            Torrents seeding at once
            <input
              type="number"
              min={0}
              value={Number.isFinite(current.max_active_seeds) ? current.max_active_seeds : ""}
              onChange={(e) => set("max_active_seeds", e.target.value.trim() === "" ? NaN : Number(e.target.value))}
            />
            <span className="hint">The rest pause; those with the fewest seeders elsewhere run first.</span>
          </label>
        </div>
        {notice && (
          <p className={notice.error ? "error" : "notice"} role="status">
            {notice.text}
          </p>
        )}
        <div className="inline">
          <button type="submit" disabled={busy || draft === null || !complete}>
            Save
          </button>
          {draft !== null && (
            <button type="button" className="quiet" disabled={busy} onClick={() => setDraft(null)}>
              Discard changes
            </button>
          )}
          {view.data.saved && (
            <button type="button" className="quiet" disabled={busy} onClick={() => void send("DELETE")}>
              Reset to the config file
            </button>
          )}
        </div>
      </form>
    </section>
  );
}

/** What the config file sets up, which only it can change. */
function Configuration() {
  const storage = useLoad((s) => api<Storage>("/storage", { signal: s }));
  const providers = useLoad((s) => api<Provider[]>("/providers", { signal: s }));
  const vpn = useLoad((s) => api<VpnStatus>("/vpn", { signal: s }));
  return (
    <section className="card wide" aria-labelledby="config-heading">
      <h2 id="config-heading">Configuration</h2>
      <p className="muted small">Set in the config file. Restart Nunatak after changing it.</p>
      <h3 className="small">Volumes</h3>
      <ul className="plain">
        {(storage.data?.volumes ?? []).map((v) => (
          <li key={v.name}>
            <strong>{v.name}</strong> <span className="muted">{v.path}</span>: {v.roles.join(" and ")}, budget {bytes(v.budget_bytes)}
          </li>
        ))}
        {storage.data && storage.data.volumes.length === 0 && <li className="muted">None configured.</li>}
      </ul>
      <h3 className="small">Providers</h3>
      <ul className="plain">
        {(providers.data ?? []).map((p) => (
          <li key={p.name}>
            <strong>{p.name}</strong>: {p.enabled ? "syncing" : "off"}
            {p.last_sync_at && <span className="muted">, last synced {when(p.last_sync_at)}</span>}
          </li>
        ))}
      </ul>
      <h3 className="small">VPN</h3>
      <p>{vpn.data ? (vpn.data.configured ? `Through ${vpn.data.vpn ?? "gluetun"}.` : "Not configured.") : "…"}</p>
    </section>
  );
}

function PlannerForm() {
  const view = useLoad((s) => api<PlannerSettingsView>("/settings/planner", { signal: s }));
  // The form edits a copy; null means "not edited yet, show what is saved".
  const [draft, setDraft] = useState<PlannerSettings | null>(null);
  const [notice, setNotice] = useState<{ text: string; error: boolean } | null>(null);
  const [busy, setBusy] = useState(false);

  if (view.error) return <p className="error">{view.error}</p>;
  if (!view.data) return <p className="muted">Loading…</p>;
  const current = draft ?? view.data.settings;
  const set = <K extends keyof PlannerSettings>(key: K, value: PlannerSettings[K]) => setDraft({ ...current, [key]: value });
  const num = (v: string) => (v.trim() === "" ? NaN : Number(v));

  const send = async (method: "PUT" | "DELETE", body?: PlannerSettings) => {
    setBusy(true);
    setNotice(null);
    try {
      await api<PlannerSettingsView>("/settings/planner", body ? { method, body } : { method });
      setDraft(null);
      view.reload();
      setNotice({ text: method === "PUT" ? "Saved. The next plan uses these settings." : "Back to the config file's settings.", error: false });
    } catch (err) {
      setNotice({ text: errorText(err), error: true });
    } finally {
      setBusy(false);
    }
  };
  const numbers = [current.interval_minutes, current.max_active_downloads, current.fill_percent, current.hysteresis_percent, current.min_score];
  const complete = numbers.every((n) => Number.isFinite(n)) && Object.values(current.weights).every((w) => w === null || w === undefined || Number.isFinite(w));
  const save = (e: FormEvent) => {
    e.preventDefault();
    void send("PUT", current);
  };

  return (
    <section className="card wide" aria-labelledby="planner-settings-heading">
      <h2 id="planner-settings-heading">Planner</h2>
      <p className="muted small">
        {view.data.saved
          ? "These settings were saved here and replace the [planner] section of the config file until you reset them."
          : "These settings come from the config file. Saving here replaces them until you reset."}
      </p>
      <form onSubmit={save}>
        <div className="form-grid">
          <label>
            Mode
            <select value={current.mode} onChange={(e) => set("mode", e.target.value as PlannerSettings["mode"])}>
              <option value="off">off</option>
              <option value="dry_run">dry run (shows plans only)</option>
              <option value="on">on (downloads and removes)</option>
            </select>
          </label>
          <label>
            Strategy
            <select value={current.strategy} onChange={(e) => set("strategy", e.target.value as PlannerSettings["strategy"])}>
              <option value="balanced">balanced</option>
              <option value="endangered-first">endangered first</option>
              <option value="user-first">user first</option>
            </select>
          </label>
          <label>
            Plan every (minutes)
            <input type="number" min={1} value={current.interval_minutes} onChange={(e) => set("interval_minutes", num(e.target.value))} />
          </label>
          <label>
            Downloads at once
            <input type="number" min={0} value={current.max_active_downloads} onChange={(e) => set("max_active_downloads", num(e.target.value))} />
          </label>
          <label>
            Fill volumes to (%)
            <input type="number" min={1} max={100} value={current.fill_percent} onChange={(e) => set("fill_percent", num(e.target.value))} />
          </label>
          <label>
            Clean up by a further (%)
            <input type="number" min={0} max={99} value={current.hysteresis_percent} onChange={(e) => set("hysteresis_percent", num(e.target.value))} />
          </label>
          <label>
            Lowest score to fetch
            <input type="number" step="any" value={current.min_score} onChange={(e) => set("min_score", num(e.target.value))} />
          </label>
          <label>
            Never remove tiers up to
            <select
              value={current.protected_max_tier ?? -1}
              onChange={(e) => set("protected_max_tier", Number(e.target.value) < 0 ? null : Number(e.target.value))}
            >
              <option value={-1}>none protected</option>
              <option value={0}>tier 0</option>
              <option value={1}>tiers 0 and 1</option>
              <option value={2}>tiers 0 to 2</option>
            </select>
          </label>
          <label>
            Replace held data only for a score this much better
            <input
              type="number"
              step="any"
              min={0}
              value={current.swap_margin ?? ""}
              placeholder="never"
              onChange={(e) => set("swap_margin", e.target.value.trim() === "" ? null : num(e.target.value))}
            />
          </label>
          <label>
            Allowed security statuses
            <input
              value={current.allowed_security.join(", ")}
              onChange={(e) =>
                set(
                  "allowed_security",
                  e.target.value
                    .split(",")
                    .map((x) => x.trim())
                    .filter(Boolean),
                )
              }
            />
            <span className="hint">OpenFace listings with any other status are skipped.</span>
          </label>
        </div>
        <fieldset className="plain">
          <legend className="small">Weights (empty uses the strategy's value)</legend>
          <div className="form-grid">
            {WEIGHTS.map((w) => (
              <label key={w}>
                {w}
                <input
                  type="number"
                  step="any"
                  min={0}
                  value={current.weights[w] ?? ""}
                  onChange={(e) => set("weights", { ...current.weights, [w]: e.target.value.trim() === "" ? null : num(e.target.value) })}
                />
              </label>
            ))}
          </div>
        </fieldset>
        {notice && (
          <p className={notice.error ? "error" : "notice"} role="status">
            {notice.text}
          </p>
        )}
        <div className="inline">
          <button type="submit" disabled={busy || draft === null || !complete}>
            Save
          </button>
          {draft !== null && (
            <button type="button" className="quiet" disabled={busy} onClick={() => setDraft(null)}>
              Discard changes
            </button>
          )}
          {view.data.saved && (
            <button type="button" className="quiet" disabled={busy} onClick={() => void send("DELETE")}>
              Reset to the config file
            </button>
          )}
        </div>
      </form>
    </section>
  );
}

function Follows() {
  const follows = useLoad((s) => api<Follow[]>("/follows", { signal: s }));
  const [error, setError] = useState<string | null>(null);
  const change = async (f: Follow, remove: boolean) => {
    setError(null);
    try {
      if (remove) {
        const key = new URLSearchParams({ repo_type: f.repo_type, repo_id: f.repo_id });
        await api(`/follows?${key}`, { method: "DELETE" });
      } else {
        await api("/follows", { method: "PUT", body: { repo_type: f.repo_type, repo_id: f.repo_id, auto_fetch: !f.auto_fetch } });
      }
      follows.reload();
    } catch (err) {
      setError(errorText(err));
    }
  };

  return (
    <section className="card wide" aria-labelledby="follows-heading">
      <h2 id="follows-heading">Followed repositories</h2>
      <p className="muted small">Every revision of a followed repository is kept. Follow one from its page in the catalog.</p>
      {follows.error && <p className="error">{follows.error}</p>}
      {error && <p className="error">{error}</p>}
      <ul className="rows">
        {follows.data?.map((f) => (
          <li key={`${f.repo_type}/${f.repo_id}`}>
            <div className="row-head">
              <strong className="repo">{f.repo_id}</strong>
              <span className="muted small">{f.repo_type}</span>
              <span className="spacer" />
              <label className="small">
                <input type="checkbox" checked={f.auto_fetch} onChange={() => void change(f, false)} /> Download new revisions
              </label>
              <button type="button" className="small-button quiet" onClick={() => void change(f, true)}>
                Unfollow
              </button>
            </div>
            <p className="muted small">since {when(f.created_at)}</p>
          </li>
        ))}
      </ul>
      {follows.data?.length === 0 && <p className="muted">Nothing is followed.</p>}
    </section>
  );
}
