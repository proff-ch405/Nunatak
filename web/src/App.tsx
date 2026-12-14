import { useEffect, useState } from "react";
import lockup from "../../branding/svg/lockup-horizontal.svg";
import lockupReversed from "../../branding/svg/lockup-horizontal-reversed.svg";
import { ApiError, api, errorText, setCsrfToken } from "./api";
import { DaemonStatus } from "./DaemonStatus";
import { Login } from "./Login";
import type { AuthStatus } from "./types";
import { Audit } from "./views/Audit";
import { Catalog } from "./views/Catalog";
import { Jobs } from "./views/Jobs";
import { Links } from "./views/Links";
import { Overview } from "./views/Overview";
import { Plan } from "./views/Plan";
import { Settings } from "./views/Settings";
import { Snapshot } from "./views/Snapshot";
import { Torrents } from "./views/Torrents";

const SECTIONS = [
  { id: "overview", label: "Overview", view: Overview },
  { id: "catalog", label: "Catalog", view: Catalog },
  { id: "torrents", label: "Torrents", view: Torrents },
  { id: "jobs", label: "Jobs", view: Jobs },
  { id: "plan", label: "Planner", view: Plan },
  { id: "links", label: "Download links", view: Links },
  { id: "settings", label: "Settings", view: Settings },
  { id: "audit", label: "Audit log", view: Audit },
] as const;

type Auth = { kind: "checking" } | { kind: "error"; message: string } | { kind: "login"; setup: boolean } | { kind: "in" };

type Route = { section: string; snapshot: number | null };

/** "#/catalog" → catalog; "#/snapshot/12" → the page of snapshot 12, under Catalog. */
function routeFromHash(): Route {
  const path = window.location.hash.replace(/^#\/?/, "");
  const item = /^snapshot\/(\d+)$/.exec(path);
  if (item) return { section: "catalog", snapshot: Number(item[1]) };
  return { section: SECTIONS.some((s) => s.id === path) ? path : "overview", snapshot: null };
}

export function App() {
  const [auth, setAuth] = useState<Auth>({ kind: "checking" });
  const [route, setRoute] = useState(routeFromHash);
  const section = route.section;

  useEffect(() => {
    const controller = new AbortController();
    api<AuthStatus>("/auth/status", { signal: controller.signal })
      .then((s) => {
        setCsrfToken(s.csrf_token);
        setAuth(s.authenticated ? { kind: "in" } : { kind: "login", setup: s.setup_required });
      })
      .catch((err: unknown) => {
        if (!controller.signal.aborted) {
          const message = err instanceof ApiError ? `The daemon answered with an error: ${err.message}` : errorText(err);
          setAuth({ kind: "error", message });
        }
      });
    const onHash = () => {
      setRoute(routeFromHash());
      window.scrollTo(0, 0);
    };
    window.addEventListener("hashchange", onHash);
    return () => {
      controller.abort();
      window.removeEventListener("hashchange", onHash);
    };
  }, []);

  const logOut = async () => {
    try {
      await api("/auth/logout", { method: "POST" });
    } finally {
      setCsrfToken(null);
      setAuth({ kind: "login", setup: false });
    }
  };

  const View = SECTIONS.find((s) => s.id === section)?.view ?? Overview;
  return (
    <div className="page">
      <header className="site-header">
        <picture className="lockup">
          <source media="(prefers-color-scheme: dark)" srcSet={lockupReversed} />
          <img src={lockup} alt="Nunatak" width={1478} height={200} />
        </picture>
        {auth.kind === "in" && (
          <nav aria-label="Sections" className="nav">
            {SECTIONS.map((s) => (
              <a key={s.id} href={`#/${s.id}`} aria-current={s.id === section ? (route.snapshot === null ? "page" : "true") : undefined}>
                {s.label}
              </a>
            ))}
            <button type="button" className="link-button" onClick={() => void logOut()}>
              Log out
            </button>
          </nav>
        )}
      </header>

      <main className="content">
        {auth.kind === "checking" && <p className="muted">Loading…</p>}
        {auth.kind === "error" && (
          <>
            <p className="error">{auth.message}</p>
            <DaemonStatus />
          </>
        )}
        {auth.kind === "login" && (
          <>
            <h1>A seed vault for open intelligence.</h1>
            <Login
              setup={auth.setup}
              onDone={(csrf) => {
                setCsrfToken(csrf);
                setAuth({ kind: "in" });
              }}
            />
          </>
        )}
        {auth.kind === "in" && (route.snapshot !== null ? <Snapshot key={route.snapshot} id={route.snapshot} /> : <View />)}
      </main>

      <footer className="site-footer">
        <a href="https://github.com/proff-ch405/nunatak">Source code</a>
        <span aria-hidden="true">·</span>
        <span>MIT license</span>
      </footer>
    </div>
  );
}
