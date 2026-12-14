import { useState } from "react";
import { api, errorText } from "../api";
import { bytes, percent, when, words } from "../format";
import type { Job } from "../types";
import { useLoad } from "../useLoad";

const STATES = ["", "queued", "running", "succeeded", "failed", "cancelled"];

function num(v: unknown): number {
  return typeof v === "number" ? v : 0;
}

/** Bytes done for the progress bar: the HTTPS count while fetching over HTTPS. */
export function doneBytes(job: Job): number {
  const p = job.progress ?? {};
  return p.stage === "http" ? num(p.http_bytes) : num(p.bytes_done);
}

/** One line on where a job is. */
export function summary(job: Job): string {
  const p = job.progress ?? {};
  const fetching = p.stage === "http";
  const stage = fetching ? "fetching over HTTPS" : typeof p.stage === "string" ? words(p.stage) : "";
  const total = num(p.bytes_total);
  const parts = [stage];
  if (total > 0 && job.kind === "acquire") parts.push(`${bytes(doneBytes(job))} of ${bytes(total)}`);
  if (p.http === true && !fetching) parts.push(`${bytes(num(p.http_bytes))} fetched over HTTPS`);
  if (num(p.files_total) > 0 && job.kind === "migrate") parts.push(`${num(p.files_done)} of ${num(p.files_total)} files`);
  return parts.filter(Boolean).join(" · ");
}

export function Jobs() {
  const [state, setState] = useState("");
  const jobs = useLoad((s) => api<Job[]>(`/jobs${state ? `?state=${state}` : ""}`, { signal: s }), state, 15_000, ["jobs"]);
  const [error, setError] = useState<string | null>(null);

  const act = async (id: number, action: "cancel" | "retry") => {
    setError(null);
    try {
      await api(`/jobs/${id}/${action}`, { method: "POST" });
      jobs.reload();
    } catch (err) {
      setError(errorText(err));
    }
  };

  return (
    <section className="card wide" aria-labelledby="jobs-heading">
      <h2 id="jobs-heading">Jobs</h2>
      <div className="inline">
        <label>
          Show
          <select value={state} onChange={(e) => setState(e.target.value)}>
            {STATES.map((s) => (
              <option key={s} value={s}>
                {s ? words(s) : "all"}
              </option>
            ))}
          </select>
        </label>
      </div>
      {jobs.error && <p className="error">{jobs.error}</p>}
      {error && <p className="error">{error}</p>}
      <ul className="rows">
        {jobs.data?.map((j) => {
          const p = j.progress ?? {};
          const total = num(p.bytes_total);
          const done = percent(doneBytes(j), total);
          const label = j.target.external_id ?? (j.torrent_id ? `torrent ${j.torrent_id}` : "");
          return (
            <li key={j.id}>
              <div className="row-head">
                <strong>
                  {j.kind} {j.id}
                </strong>
                <span className="muted">{words(j.state)}</span>
                <span className="muted small repo">{label}</span>
                <span className="spacer" />
                {(j.state === "queued" || j.state === "running") && (
                  <button type="button" className="small-button quiet" onClick={() => void act(j.id, "cancel")}>
                    Cancel
                  </button>
                )}
                {(j.state === "failed" || j.state === "cancelled") && (
                  <button type="button" className="small-button" onClick={() => void act(j.id, "retry")}>
                    Retry
                  </button>
                )}
              </div>
              {j.state === "running" && total > 0 && (
                <div className="meter" role="progressbar" aria-valuenow={Math.round(done)} aria-valuemin={0} aria-valuemax={100}>
                  <span className="meter-used" style={{ width: `${done}%` }} />
                </div>
              )}
              <p className="muted small">
                {summary(j)}
                {summary(j) && " · "}updated {when(j.updated_at)}
              </p>
              {j.error && <p className="error small">{j.error}</p>}
            </li>
          );
        })}
      </ul>
      {jobs.data?.length === 0 && <p className="muted">No jobs.</p>}
    </section>
  );
}
