import { useState } from "react";
import { ApiError, api, errorText } from "../api";
import { bytes, when, words } from "../format";
import type { Plan as PlanReport } from "../types";
import { useLoad } from "../useLoad";

async function loadPlan(signal: AbortSignal): Promise<PlanReport | null> {
  try {
    return await api<PlanReport>("/plan", { signal });
  } catch (err) {
    if (err instanceof ApiError && err.status === 404) return null;
    throw err;
  }
}

const MODES: Record<string, string> = {
  off: "Off. The planner does not run.",
  dry_run: "Dry run. The plan is shown here and nothing is downloaded or removed.",
  on: "On. The planner starts the downloads and removals below.",
};

export function Plan() {
  const plan = useLoad(loadPlan, "", 60_000);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const planNow = async () => {
    setBusy(true);
    setError(null);
    try {
      await api("/plan", { method: "POST" });
      plan.reload();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  const p = plan.data;
  return (
    <section className="card wide" aria-labelledby="plan-heading">
      <h2 id="plan-heading">Planner</h2>
      <div className="inline">
        <p className="grow">{p ? MODES[p.mode] : "No plan has been made yet."}</p>
        <button type="button" onClick={() => void planNow()} disabled={busy}>
          Plan now
        </button>
      </div>
      {plan.error && <p className="error">{plan.error}</p>}
      {error && <p className="error">{error}</p>}
      {p && (
        <>
          <p className="muted small">
            Made {when(p.generated_at)} with the {words(p.strategy)} strategy.{" "}
            {Object.entries(p.counts)
              .map(([k, v]) => `${v} ${words(k)}`)
              .join(", ")}
          </p>
          <h3>Actions</h3>
          {p.actions.length === 0 && <p className="muted">Nothing to do.</p>}
          {p.actions.length > 0 && (
            <div className="table-scroll">
              <table>
                <thead>
                  <tr>
                    <th>Action</th>
                    <th>Repository</th>
                    <th className="num">Size</th>
                    <th>Volume</th>
                    <th className="num">Score</th>
                    <th>Result</th>
                  </tr>
                </thead>
                <tbody>
                  {p.actions.map((a, i) => (
                    <tr key={i}>
                      <td>
                        {a.kind}
                        {a.reason && <span className="muted"> ({words(a.reason)})</span>}
                      </td>
                      <td className="repo">{a.repo_id ?? a.external_id}</td>
                      <td className="num">{bytes(a.size)}</td>
                      <td>{a.volume ?? ""}</td>
                      <td className="num">{a.score.total.toFixed(2)}</td>
                      <td>{a.error ?? (a.done ? "done" : p.mode === "on" ? "pending" : "not run")}</td>
                    </tr>
                  ))}
                </tbody>
            </table>
            </div>
          )}
          <h3>Best candidates</h3>
          <div className="table-scroll">
            <table>
              <thead>
                <tr>
                  <th>Repository</th>
                  <th className="num">Size</th>
                  <th className="num">Score</th>
                  <th>Decision</th>
                </tr>
              </thead>
              <tbody>
                {p.top.map((c) => (
                  <tr key={`${c.provider}/${c.external_id}`}>
                    <td className="repo">
                      {c.repo_id}
                      {c.subset && <span className="muted"> ({c.subset})</span>}
                    </td>
                    <td className="num">{bytes(c.size)}</td>
                    <td className="num">{c.score.total.toFixed(2)}</td>
                    <td>{words(c.decision)}</td>
                  </tr>
                ))}
              </tbody>
          </table>
          </div>
        </>
      )}
    </section>
  );
}
