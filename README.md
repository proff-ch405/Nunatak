<picture>
  <source media="(prefers-color-scheme: dark)" srcset="branding/svg/lockup-horizontal-reversed.svg">
  <img alt="Nunatak" src="branding/svg/lockup-horizontal.svg" width="360">
</picture>

*A seed vault for open intelligence.*

Nunatak is a self-hosted archive manager for open-weight AI models and datasets. It is designed to keep a library within a storage budget, prioritize what is most at risk, seed it across multiple networks from one copy on disk, and let people on your network download what they need through a web interface.

## Status

Early development. The daemon serves a health check, a web UI and a JSON API behind an admin login. It checks the configured storage volumes and records budgets, usage and space reservations, and it syncs the OpenFace catalog hourly and Pirate Face's feed of new torrents every six hours into its database. It runs the torrent engine, a helper process that embeds libtorrent, and restarts it if it exits.

A catalog listing can be downloaded by hand through the API: Nunatak reserves space on a download volume, fetches the torrent, checks every file against the provider's SHA-256 and keeps seeding it. A planner scores the catalog and shows what it would download; it starts downloads itself only when turned on. When there is a separate archive volume, each verified torrent is then moved there and keeps seeding from it: by hardlink when the two volumes share a filesystem, otherwise by a copy that is read back and checked before the original is deleted. A file already held elsewhere with the same hash is hardlinked rather than downloaded again. When a torrent makes no progress for 30 minutes, Nunatak fetches its files from Hugging Face over HTTPS at the pinned commit, checks them against the provider's SHA-256 and seeds them. Files can be fetched to your own computer with expiring download links (see below). It can follow a gluetun VPN's forwarded port and reads Pirate Face's full catalog from its index torrent. The web UI covers storage, the engine and VPN, the catalog with downloads, an Add box that finds a pasted repository, link or hash (and can download a repository straight from Hugging Face, seeding it as a torrent of its own), a page per item with its sources and file tree, pins and follows (a followed repository can download new revisions by itself), held torrents with download links, jobs, the planner's plan and settings, and the audit log. A model larger than the download volume is fetched a few files at a time, each moved to the archive as it completes, and a download can be limited to chosen files or patterns. Torrents, magnets no catalog lists and folders already on a volume can be imported. Transfer limits can be changed from the Settings page, and Overview shows how much has been uploaded and what is moving between volumes. An optional Pirate Face key adds the account's seeding tracker and lets you accept licence terms from the UI; OpenFace seeding reports are opt-in. When the download volume fills faster than the archive takes data, new downloads wait and the engine is slowed to the archive's measured rate. Stored files are re-checked in the background, the web UI updates live, and a `nunatak` command line covers the common tasks.

## Planned

- A Rust daemon with a web interface, deployed with Docker Compose
- Provider adapters for OpenFace and Pirate Face, with room for others
- Downloads over BitTorrent, WebSeeds and HTTP(S), verified by SHA-256
- Fast download storage, with verified migration to bulk archive storage, local or networked
- Optional VPN routing through gluetun

See [SPEC.md](SPEC.md) for the full specification, [docs/architecture.md](docs/architecture.md) for the design, and [branding/](branding/README.md) for the brand kit.

## Development

You need Rust (the version is pinned in `rust-toolchain.toml`; `rustup` installs it on first use), Node.js 22 with npm, and Docker for the image. The torrent engine also needs a C++ compiler, `pkg-config` and libtorrent 2.x. On Debian or Ubuntu:

```bash
sudo apt-get install g++ pkg-config libtorrent-rasterbar-dev
```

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

Run the daemon from the repository root. It serves the built UI from `web/dist` and listens on `127.0.0.1:8080`. It looks for the engine helper next to its own binary, so build both:

```bash
cargo build -p nunatak-engine && cargo run -p nunatakd
```

For UI work, run the Vite dev server alongside the daemon. It proxies `/healthz` and `/api` to the daemon:

```bash
cd web && npm run dev
```

Build and run the image:

```bash
docker build --platform linux/amd64 -t nunatak:dev .
docker run --rm -p 8080:8080 -p 6881:6881/tcp -p 6881:6881/udp nunatak:dev
```

Then open http://localhost:8080. The health check is at http://localhost:8080/healthz. The API has `/api/v1/storage`, `/api/v1/providers`, `/api/v1/engine` and `/api/v1/catalog` (filters: `q`, `repo_type`, `tier`, `health`, `include_stale`, `limit`, `offset`).

To download a listing, send `POST /api/v1/acquire` with `{"provider": "...", "external_id": "..."}` as the catalog shows them. That creates a job; follow it at `/api/v1/jobs/{id}`, and cancel or retry it with `POST /api/v1/jobs/{id}/cancel` or `/retry`. `/api/v1/jobs` lists jobs (filter: `state`) and `/api/v1/torrents` lists what Nunatak holds, with live figures from the engine. A job that fails or is cancelled removes its partial download.

## Running with Docker Compose

`deploy/` has two Compose files: `compose.yaml` runs Nunatak inside a gluetun VPN container, and `compose.novpn.yaml` runs it on its own. Copy `env.example` to `.env` and `nunatak.example.toml` to `config/nunatak.toml` next to them, fill in the values marked CHANGE, then run `docker compose up -d` (or `docker compose -f compose.novpn.yaml up -d`). With gluetun, also copy `gluetun-auth.example.toml` to `gluetun/auth/config.toml` and set its key. `.env` holds secrets: never commit it. See [docs/deployment.md](docs/deployment.md) for storage and VPN advice. Instead of building on the server, set `NUNATAK_IMAGE` in `.env` to the image CI publishes for every change to `main`, `ghcr.io/<owner>/<repository>:main` in lower case, and run `docker compose pull`. The image is built for Intel and ARM (`amd64` and `arm64`), so it runs natively on Apple Silicon Macs with Docker Desktop and on ARM servers; see [docs/deployment.md](docs/deployment.md) for notes on macOS.

## Logging in

Nunatak has one admin account. On first start there is no password: the daemon logs a one-time setup code, for example with `docker logs nunatak`:

```
no admin password is set; open the web UI and enter this setup code with a new password: ABCD-EFGH-JKLM-NPQR-STUV
```

Enter it with a password of at least 12 characters. A new code is made at each start until a password is set. Everything under `/api/v1` except `/api/v1/auth/*` then needs the login cookie, and requests that change something also need the `X-CSRF-Token` header returned by `/api/v1/auth/login`. Repeated wrong passwords make further attempts wait. To reset a forgotten password, stop Nunatak, delete the `admin` row from the database (`sqlite3 nunatak.db 'DELETE FROM admin'`) and start it again for a new setup code.

## Command line

`nunatak` drives a running server through the same API, from inside the container or another machine:

```
nunatak --url http://nas:8080 login     # asks for the admin password; kept for 30 days
nunatak status                          # volumes, engine, VPN
nunatak add allenai/OLMo-2-1124-13B --pin
nunatak add https://huggingface.co/org/model --hf   # fetch from Hugging Face even if listed
nunatak jobs --watch
nunatak link 12 --path onnx --hours 48  # a download link for one folder of a held torrent
```

`nunatak --help` lists the rest. Inside the container: `docker exec -it nunatak nunatak login`.

## Configuration

Process settings are environment variables:

| Variable | Default | Image default | Meaning |
|---|---|---|---|
| `NUNATAK_BIND` | `127.0.0.1:8080` | `0.0.0.0:8080` | Address the HTTP server listens on |
| `NUNATAK_WEB_DIR` | `web/dist` | `/usr/share/nunatak/web` | Directory of the built web UI |
| `NUNATAK_DATA_DIR` | `data` | `/var/lib/nunatak` | Database and default config file. Use local storage, not a network share |
| `NUNATAK_CONFIG` | `<data dir>/nunatak.toml` | same | Config file |
| `NUNATAK_COOKIE_SECURE` | `false` | `false` | Set to `true` when the UI is only reached over HTTPS, so the login cookie is never sent in the clear |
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
heartbeat = false       # report what you seed to OpenFace; off by default
region = ""             # optional, sent with the report

[pirateface]
enabled = true
url = "https://pirateface.co"
interval_hours = 6      # at least 6, as Pirate Face asks
index = true            # download and seed Pirate Face's full catalog (needs the engine)
```

With `heartbeat = true`, Nunatak tells OpenFace every five minutes which of its torrents you seed, under a random peer ID, as OpenFace's own seeder does. That shares your address and holdings with OpenFace, so it is off unless you turn it on. Nothing is sent while the VPN is down.

A Pirate Face account key is optional. Put it in the environment variable `PIRATEFACE_KEY` (it starts with `pfct_`, from https://pirateface.co/settings), never in this file. With it, Nunatak adds your account's seeding tracker to the Pirate Face torrents it seeds, so the seeding counts for your account, and you can accept a licence's terms from the web UI when Pirate Face withholds a model until they are accepted. The key is sent only to pirateface.co and never logged. Nunatak never accepts terms on its own.

With `index = true` and the engine on, Nunatak downloads Pirate Face's catalog torrent, `pirateface/magnet-index`, once a day into the data folder and keeps seeding it. Every model in it appears in the catalog. Their file lists and checksums are fetched from Pirate Face only when you ask to download one.

Torrent engine settings are optional too. These are the defaults:

```toml
[engine]
enabled = true
listen_port = 6881          # for incoming peers, TCP and UDP
# listen_interfaces = "0.0.0.0:6881"   # replaces listen_port: libtorrent's own syntax
outgoing_interface = ""     # a device such as "tun0" to pin peer traffic to; empty means any
dht = true
lsd = true                  # local peer discovery
upnp = false
natpmp = false
download_rate_limit = 0     # per second, such as "50 MB"; 0 means no limit
upload_rate_limit = 0
connections_limit = 0       # 0 keeps libtorrent's default
posix_disk_io = false       # plain reads and writes instead of memory-mapped files
max_active_seeds = 0        # finished torrents seeding at once, rarest first; 0 means all
# binary = "/path/to/nunatak-engine"   # default: next to nunatakd, then PATH
```

Behind gluetun, Nunatak can follow the VPN's forwarded port, and pauses all transfers while gluetun reports the VPN down (see `docs/deployment.md`). The API key goes in the environment variable `GLUETUN_API_KEY`, not in this file:

```toml
[vpn]
gluetun_url = "http://127.0.0.1:8000"   # unset: no VPN managed by Nunatak
follow_forwarded_port = true
hold_when_down = true
poll_seconds = 60
```

Stored files are checked again in the background: a small slice every hour, so each file is read once per cycle. A file that no longer matches is marked corrupt, recorded in the audit log, and its torrent is rechecked so the engine fetches the damaged pieces again.

```toml
[verify]
enabled = true
cycle_days = 90
every_minutes = 60
max_read_mib_s = 64          # read throttle while checking
```

The engine keeps its resume data in `<data dir>/engine`. When it stops it saves resume data, which can take several seconds with many torrents, so give the container time to stop (`stop_grace_period: 60s` in Compose).

The planner decides what to download and what to remove on its own, within each volume's budget. A volume above its fill limit has its lowest-scoring torrents removed until it is a few percent below, and a clearly better new item can replace low-scoring held data when space is short. Anything you pinned, followed or downloaded by hand, and tier 0 by default, is never removed. It starts in dry-run mode: it works out a plan every hour and shows it at `/api/v1/plan` (each item's score is broken down by signal), but downloads nothing until `mode = "on"`. `POST /api/v1/plan` plans now. These are the defaults:

```toml
[planner]
mode = "dry_run"              # "off", "dry_run" or "on"
strategy = "balanced"         # "endangered-first", "user-first" or "balanced"
interval_minutes = 60
max_active_downloads = 2
fill_percent = 90             # high-water mark, of each volume's budget
hysteresis_percent = 5        # clean-up goes down to fill_percent minus this
min_score = 0.0
allowed_security = ["safe"]   # OpenFace listings with another security status are skipped
protected_max_tier = 0        # never remove tiers at or below this; -1 for none
swap_margin = 1.0             # how much better a new item must score to replace held data

[planner.weights]             # optional: replaces the strategy's weight for a signal
# tier = 2.0
# scarcity = 2.0
# intent = 2.0
# usage = 1.0
# size = 1.0
```

Hugging Face is the fallback when a torrent stalls. These are the defaults:

```toml
[huggingface]
url = "https://huggingface.co"
fallback = true               # fetch over HTTPS when a torrent stalls
stall_minutes = 30            # no progress for this long counts as stalled
downloads_per_host = 4        # files fetched from one host at once; a 429 makes them all wait
```

Gated repositories need you to accept their terms on the Hugging Face website first; Nunatak never does it for you. Then set the environment variable `HF_TOKEN` to an access token from your Hugging Face account. Without it, a stalled download of a gated repository fails and says so.

Downloads the planner starts can be removed by it later. Downloads you start by hand with `/api/v1/acquire` are kept until you remove them with `DELETE /api/v1/torrents/{id}`.

With a separate download volume and archive volume, these control how data moves between them. These are the defaults:

```toml
[backpressure]
high_water_percent = 80       # a download volume this full takes no new downloads
low_water_percent = 60        # and resumes below this
rolling = true                # fetch torrents larger than the download volume a few files at a time
copies_per_pair = 1           # files copied at once from one volume to another
```

## Downloading to your own computer

A download link gives anyone who has it access to the files of one torrent Nunatak holds, or one folder inside it, until it expires. No login is needed to use it, so treat it like a password. Create one with the admin API:

```sh
POST /api/v1/downloads/tokens
{"torrent_id": 3, "prefix": "onnx", "expires_hours": 48}
```

`prefix` is optional (default: every file) and `expires_hours` defaults to 168 (a week). The answer holds the token once; only a hash of it is stored. `GET /api/v1/torrents/{id}/files` lists what a link could serve, `GET /api/v1/downloads/tokens` lists links, and `DELETE /api/v1/downloads/tokens/{id}` revokes one.

With a token:

- `/dl/<token>/manifest.txt` lists every file. `aria2c -i manifest.txt` fetches them all, keeps the folder layout, resumes, and checks each file's SHA-256. `wget -i` also works, without the layout or checks.
- `/dl/<token>/files/<path>` is one file. Browsers and `curl -C -` can resume it.
- `/dl/<token>/archive.zip` is every file as one ZIP, when they come to less than 4 GB. It cannot be resumed.

All download links together can be held to a speed, so they do not crowd out seeding:

```toml
[downloads]
max_rate = "30 MB"   # per second; 0 (the default) means no limit
```

The links in the manifest use the address you reached Nunatak on. Behind a reverse proxy, have it pass `X-Forwarded-Host` and `X-Forwarded-Proto`.

## License

[MIT](LICENSE). Archived models and datasets keep their own licenses.
