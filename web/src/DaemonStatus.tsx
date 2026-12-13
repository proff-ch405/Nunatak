import { useEffect, useState } from "react";
import { fetchDaemonState, type DaemonState } from "./health";

const POLL_INTERVAL_MS = 15_000;

export function DaemonStatus() {
  const [state, setState] = useState<DaemonState>({ kind: "loading" });

  useEffect(() => {
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;

    const poll = async () => {
      try {
        setState(await fetchDaemonState(controller.signal));
      } catch {
        return; // aborted on unmount
      }
      timer = setTimeout(poll, POLL_INTERVAL_MS);
    };
    void poll();

    return () => {
      controller.abort();
      clearTimeout(timer);
    };
  }, []);

  return (
    <section className="card status" aria-labelledby="status-heading">
      <h2 id="status-heading">Daemon</h2>
      <p className="status-line" role="status" data-state={state.kind}>
        <span className="status-dot" aria-hidden="true" />
        {state.kind === "loading" && "Checking…"}
        {state.kind === "ok" && (
          <>
            Running <span className="status-version">version {state.version}</span>
          </>
        )}
        {state.kind === "unreachable" && "Not reachable"}
      </p>
    </section>
  );
}
