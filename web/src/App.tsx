import lockup from "../../branding/svg/lockup-horizontal.svg";
import lockupReversed from "../../branding/svg/lockup-horizontal-reversed.svg";
import { DaemonStatus } from "./DaemonStatus";

export function App() {
  return (
    <div className="page">
      <header className="site-header">
        <picture className="lockup">
          <source media="(prefers-color-scheme: dark)" srcSet={lockupReversed} />
          <img src={lockup} alt="Nunatak" width={1478} height={200} />
        </picture>
      </header>

      <main className="content">
        <h1>A seed vault for open intelligence.</h1>
        <p className="lede">
          Nunatak keeps a library of open-weight models and datasets within a storage budget, seeds it across
          networks from one copy on disk, and lets people on your network download what they need.
        </p>
        <p className="lede">This is an early build. The daemon runs, but it does not archive anything yet.</p>

        <DaemonStatus />
      </main>

      <footer className="site-footer">
        <a href="https://github.com/proff-ch405/nunatak">Source code</a>
        <span aria-hidden="true">·</span>
        <span>MIT license</span>
      </footer>
    </div>
  );
}
