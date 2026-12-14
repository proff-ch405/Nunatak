import { useEffect, useState } from "react";
import lockup from "../../branding/svg/lockup-horizontal.svg";
import lockupReversed from "../../branding/svg/lockup-horizontal-reversed.svg";
import { ApiError, api, errorText, setCsrfToken } from "./api";
import { DaemonStatus } from "./DaemonStatus";
import { Login } from "./Login";
import type { AuthStatus } from "./types";
import { Catalog } from "./views/Catalog";
import { Jobs } from "./views/Jobs";
import { Links } from "./views/Links";
import { Overview } from "./views/Overview";
import { Plan } from "./views/Plan";
import { Torrents } from "./views/Torrents";

const SECTIONS = [
  { id: "overview", label: "Overview", view: Overview },
  { id: "catalog", label: "Catalog", view: Catalog },
  { id: "torrents", label: "Torrents", view: Torrents },
  { id: "jobs", label: "Jobs", view: Jobs },
  { id: "plan", label: "Planner", view: Plan },
  { id: "links", label: "Download links", view: Links },
] as const;

type Auth = { kind: "checking" } | { kind: "error"; message: string } | { kind: "login"; setup: boolean } | { kind: "in" };

function sectionFromHash(): string {
  const id = window.location.hash.replace(/^#\/?/, "");
  return SECTIONS.some((s) => s.id === id) ? id : "overview";
}

export function App() {
  const [auth, setAuth] = useState<Auth>({ kind: "checking" });
  const [section, setSection] = useState(sectionFromHash);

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
    const onHash = () => setSection(sectionFromHash());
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
              <a key={s.id} href={`#/${s.id}`} aria-current={s.id === section ? "page" : undefined}>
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
        {auth.kind === "in" && <View />}
      </main>

      <footer className="site-footer">
        <a href="https://github.com/proff-ch405/nunatak">Source code</a>
        <span aria-hidden="true">·</span>
        <span>MIT license</span>
      </footer>
    </div>
  );
}
