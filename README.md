<picture>
  <source media="(prefers-color-scheme: dark)" srcset="branding/svg/lockup-horizontal-reversed.svg">
  <img alt="Nunatak" src="branding/svg/lockup-horizontal.svg" width="360">
</picture>

*A seed vault for open intelligence.*

Nunatak is a self-hosted archive manager for open-weight AI models and datasets. It is designed to keep a library within a storage budget, prioritize what is most at risk, seed it across multiple networks from one copy on disk, and let people on your network download what they need through a web interface.

## Status

Early development. The repository holds a skeleton: a daemon that serves a health check and a placeholder web page, a Docker image, and CI. It does not download, seed or archive anything yet.

## Planned

- A Rust daemon with a web interface, deployed with Docker Compose
- Provider adapters for OpenFace and Pirate Face, with room for others
- Downloads over BitTorrent, WebSeeds and HTTP(S), verified by SHA-256
- Fast download storage, with verified migration to bulk archive storage, local or networked
- Optional VPN routing through gluetun

See [SPEC.md](SPEC.md) for the full specification and [branding/](branding/README.md) for the brand kit.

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

For UI work, run the Vite dev server alongside the daemon. It proxies `/healthz` to the daemon:

```bash
cd web && npm run dev
```

Build and run the image:

```bash
docker build --platform linux/amd64 -t nunatak:dev .
docker run --rm -p 8080:8080 nunatak:dev
```

Then open http://localhost:8080. The health check is at http://localhost:8080/healthz.

Configuration is read from environment variables for now:

| Variable | Default | Image default | Meaning |
|---|---|---|---|
| `NUNATAK_BIND` | `127.0.0.1:8080` | `0.0.0.0:8080` | Address the HTTP server listens on |
| `NUNATAK_WEB_DIR` | `web/dist` | `/usr/share/nunatak/web` | Directory of the built web UI |
| `RUST_LOG` | `info` | `info` | Log filter, in `tracing-subscriber` syntax |

## License

[MIT](LICENSE). Archived models and datasets keep their own licenses.
