<picture>
  <source media="(prefers-color-scheme: dark)" srcset="branding/svg/lockup-horizontal-reversed.svg">
  <img alt="Nunatak" src="branding/svg/lockup-horizontal.svg" width="360">
</picture>

*A seed vault for open intelligence.*

Nunatak is a self-hosted archive manager for open-weight AI models and datasets. It is designed to keep a library within a storage budget, prioritize what is most at risk, seed it across multiple networks from one copy on disk, and let people on your network download what they need through a web interface.

## Status

Early development. The daemon serves a health check, a placeholder web page and a read-only JSON API. It checks the configured storage volumes and records budgets, usage and space reservations, and it syncs the OpenFace catalog hourly and Pirate Face's feed of new torrents every six hours into its database. It does not download, seed or archive anything yet.

## Planned

- A Rust daemon with a web interface, deployed with Docker Compose
- Provider adapters for OpenFace and Pirate Face, with room for others
- Downloads over BitTorrent, WebSeeds and HTTP(S), verified by SHA-256
- Fast download storage, with verified migration to bulk archive storage, local or networked
- Optional VPN routing through gluetun

See [SPEC.md](SPEC.md) for the full specification, [docs/architecture.md](docs/architecture.md) for the design, and [branding/](branding/README.md) for the brand kit.

## Development

You need Rust (the version is pinned in `rust-toolchain.toml`; `rustup` installs it on first use), Node.js 22 with npm, and Docker for the image.

Build and test the daemon:

```bash
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Build and test the web UI:

```bash
cd web
npm ci
npm run lint
npm run typecheck
npm test
npm run build
```

Run the daemon from the repository root. It serves the built UI from `web/dist` and listens on `127.0.0.1:8080`:

```bash
cargo run -p nunatakd
```

For UI work, run the Vite dev server alongside the daemon. It proxies `/healthz` and `/api` to the daemon:

```bash
cd web && npm run dev
```

Build and run the image:

```bash
docker build --platform linux/amd64 -t nunatak:dev .
docker run --rm -p 8080:8080 nunatak:dev
```

Then open http://localhost:8080. The health check is at http://localhost:8080/healthz. The API has `/api/v1/storage`, `/api/v1/providers` and `/api/v1/catalog` (filters: `q`, `repo_type`, `tier`, `health`, `include_stale`, `limit`, `offset`).

## Configuration

Process settings are environment variables:

| Variable | Default | Image default | Meaning |
|---|---|---|---|
| `NUNATAK_BIND` | `127.0.0.1:8080` | `0.0.0.0:8080` | Address the HTTP server listens on |
| `NUNATAK_WEB_DIR` | `web/dist` | `/usr/share/nunatak/web` | Directory of the built web UI |
| `NUNATAK_DATA_DIR` | `data` | `/var/lib/nunatak` | Database and default config file. Use local storage, not a network share |
| `NUNATAK_CONFIG` | `<data dir>/nunatak.toml` | same | Config file |
| `RUST_LOG` | `info` | `info` | Log filter, in `tracing-subscriber` syntax |

Storage volumes go in the config file. Each volume is a folder with a budget and one or both roles: `download` (new data lands here) and `archive` (verified data is kept and seeded from here). One volume with both roles is the simplest setup. Budgets take a number of bytes or a size with a unit (`GB`, `TB`, `GiB`, `TiB`).

```toml
[[volume]]
name = "fast"
path = "/data/fast"
roles = ["download"]
budget = "800 GB"

[[volume]]
name = "bulk"
path = "/data/bulk"
roles = ["archive"]
budget = "40 TB"
```

Nunatak creates and uses only a `nunatak/` folder inside each volume's path. At start-up it checks that each folder is writable and whether files can be hardlinked and renamed between volumes, which decides whether data can move without copying. An unmounted path is reported, never created. See [docs/deployment.md](docs/deployment.md) for advice on mounts and network storage.

Provider settings are optional. These are the defaults:

```toml
[openface]
enabled = true
url = "https://openface.co"
interval_minutes = 60   # at least 10

[pirateface]
enabled = true
url = "https://pirateface.co"
interval_hours = 6      # at least 6, as Pirate Face asks
```

## License

[MIT](LICENSE). Archived models and datasets keep their own licenses.
