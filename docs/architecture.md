# Nunatak architecture

Status: draft for review. Nothing here is implemented yet. `SPEC.md` sets the scope; this document proposes how to meet it.

Facts about OpenFace below were read from its public repository (`openface-ai/openface`, December 2026). Facts about libtorrent come from its documentation and from other projects that use it; they are marked **[server test]** where they must be confirmed on the Linux server before we rely on them.

## 1. Shape of the system

```
            browser (admin UI, token downloads)
                          │ HTTPS (reverse proxy, optional)
┌─────────────────────────┴──────────────────────────────────────┐
│ optional: network namespace shared with a VPN container        │
│                                                                 │
│  nunatakd (Rust)                       nunatak-engine (child)   │
│   ├ axum HTTP API + static web UI       ├ libtorrent 2.x        │
│   ├ scheduler / job runner ─ stdin/stdout┤ v1+v2 hybrid, WebSeeds│
│   ├ provider adapters                    └ data on volumes        │
│   ├ planner (scoring, budgets)                                   │
│   ├ verifier, migrator, cleaner                                  │
│   └ SQLite (local volume, never NFS)                             │
└─────────────────────────────────────────────────────────────────┘
          │                                       │
   download volume                         archive volume(s)
   (any local or network folder)           (may be the same folder)
```

- **nunatakd** owns all decisions and all state. **nunatak-engine** is a small helper process in the same container that embeds libtorrent. nunatakd starts and supervises it, and can rebuild its torrent list from the database at any time. A libtorrent crash restarts the helper, not the daemon or the UI.
- There is one web UI, Nunatak's. The engine has no UI and no network-facing control port.
- **SQLite lives on a local Docker volume.** SQLite file locking is not reliable over NFS. The database holds metadata only, so it stays small (well under 1 GB at the target scale).
- The web UI is a static build served by nunatakd. One process, one port.
- **The VPN is optional.** Nunatak runs the same with no VPN, behind gluetun, or behind any other setup that routes its traffic. gluetun is the documented option: Nunatak joins its network namespace (`network_mode: service:gluetun`) and, if given gluetun's control address, reads VPN status and the forwarded port from it.
- **The listen port comes from one of three places:** gluetun's forwarded port, a fixed port in settings, or UPnP/NAT-PMP on the local router when no VPN is used. Forwarded ports can change (some VPN providers reassign them on reconnect), so Nunatak watches for changes and updates the engine without a restart. **[server test]** Built (first cut): `[vpn] gluetun_url` turns on a poller of `GET /v1/vpn/status` and `GET /v1/portforward` (API key or basic auth from the environment). A new forwarded port is sent to the running engine as a fresh `Configure`; every address in `listen_interfaces` gets the new port, and restarts use it too. `GET /api/v1/vpn` reports the last reading. While gluetun reports any state other than `running`, Nunatak pauses the whole libtorrent session and holds the HTTPS fallback (`[vpn] hold_when_down`, on by default); if gluetun cannot be read, the previous hold stays. A hold restarts the stall timer, so it never sends a download to HTTPS. Overview shows the hold. gluetun's firewall remains the kill switch.

## 2. Identity and data model

Three identities, kept separate on purpose:

| Concept | Identity | Why |
|---|---|---|
| **Blob** | `sha256` + `size` | Content. The unit of deduplication, cross-seeding and verification. |
| **Snapshot** | `(repo_type, repo_id, revision)` | What a user means by "this model at this commit". A tree of paths pointing to blobs. |
| **Torrent** | `infohash_v2` (and `infohash_v1`) per provider | How a snapshot (or part of one) is shared on a network. Several torrents can cover one snapshot. |

A **replica** is a blob that is present and verified at a path on disk. Zero-copy means one replica serves several torrents.

### Tables (first cut)

```
provider        (id, kind, name, enabled, config_json, last_sync_at, etag)
snapshot        (id, repo_type, repo_id, revision, license, total_size, first_seen_at)
snapshot_file   (snapshot_id, path, blob_id, format)          -- path is relative, '/'-separated
blob            (id, sha256, size)                            -- unique (sha256, size)
listing         (id, provider_id, snapshot_id, external_id,   -- one provider's view of a snapshot
                 tier, health, seeders, leechers, verified_witnesses,
                 security_status, raw_json, updated_at)
torrent         (id, listing_id, infohash_v1, infohash_v2, name, piece_length,
                 metainfo BLOB, magnet, webseeds_json)
torrent_file    (torrent_id, file_index, path, blob_id)       -- engine path → blob
volume          (id, name, path, role_download, role_archive, budget_bytes, active,
                 used_bytes, used_scanned_at, write_bps, read_bps)
replica         (id, blob_id, volume_id, rel_path, state, verified_at, inode)
placement       (torrent_id, volume_id, save_path, engine_state, selected_files_json)
intent          (snapshot_id, kind {follow|pin|manual|tier}, file_filter, priority, created_at)
reservation     (id, volume_id, bytes, reason, job_id, expires_at)
job             (id, kind, target_json, state, progress_json, attempts, error, created_at, updated_at)
audit_log       (id, at, actor, action, target, detail_json, dry_run)
download_token  (id, hash, scope_json, expires_at, created_at, revoked_at)
```

Notes:
- `replica.state` is one of `pending`, `writing`, `present`, `verified`, `corrupt`, `deleting`. Only `verified` replicas can be seeded or served.
- The schema is in `crates/nunatakd/migrations/`. Volume rows are kept (inactive) when a volume leaves the config, because replicas and history refer to them.
- Filesystem relations come from probes at start-up and are held in memory; throughputs come from real transfers (§5). Neither comes from the user describing their hardware.
- `listing.raw_json` keeps the provider's record as received, so a schema change upstream does not lose data.

## 3. Provider adapters

```rust
#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> ProviderId;
    fn capabilities(&self) -> Capabilities; // catalog, search, magnets, http_files, submit, seed_report

    /// Incremental catalog sync. Returns None when unchanged (ETag / If-None-Match).
    async fn sync_catalog(&self, since: Option<&SyncToken>) -> Result<Option<CatalogDelta>>;

    async fn search(&self, query: &SearchQuery) -> Result<Vec<Listing>>;
    async fn manifest(&self, listing: &ListingRef) -> Result<Manifest>;

    /// Ways to fetch content, best first. May include torrents, WebSeeds and plain HTTPS URLs.
    async fn sources(&self, listing: &ListingRef) -> Result<Vec<Source>>;

    /// Optional. Default implementations return Unsupported.
    async fn submit(&self, _snapshot: &SnapshotRef) -> Result<SubmitOutcome> { Err(Unsupported) }
    async fn report_seeding(&self, _held: &[TorrentRef]) -> Result<()> { Err(Unsupported) }
}
```

- Adapters are compiled in for now (OpenFace, Hugging Face, Pirate Face). "Extensible without core changes" is met by keeping the trait the only coupling; a plugin ABI is not worth its cost yet.
- Every adapter has a recorded-fixture test suite. No test talks to a live provider.
- Capabilities that need a key or an accepted licence (Pirate Face submit and seed, gated licences) return a typed `NeedsUserAction` error that the UI turns into a prompt. The daemon never accepts terms on its own.

### OpenFace

- **Catalog:** `GET /api/v1/snapshot/catalog.jsonl`, one entry per line with `manifest`, `seeder_count`, `tracker_seeders`, `health`, `verified_witnesses`, `slice_health` and more. It is ETag-cached and rate-limited, so we poll with `If-None-Match` on a slow interval (default 1 hour) and never on a page load.
- **Per repo:** `GET /api/v1/repos/{model|dataset}/{org/repo}`. **Torrent file:** `GET /api/v1/torrents/{infohash_v2}.torrent`.
- **Manifest** (`openface.manifest.v1`): pinned `revision`, per-file `sha256` and BEP 52 `pieces_root`, `piece_length`, both infohashes, magnet, WebSeeds, `security.status` (`safe`, `caution_pickle`, `unknown`), and Ed25519 `attestations`.
- **Canonical packing** (`spec/CANONICAL_PACKING.md`): any node packing the same `repo@revision` produces the same infohashes. This is the most useful property for us: a snapshot fetched over plain HTTPS from Hugging Face, laid out with OpenFace's canonical name and paths, can be added to the engine as the OpenFace torrent and seeded with no second download.
- **Parts and placeholders** (seen in the live catalog, December 2026): very large datasets are split into several entries with the same `repo@revision`, each with its own torrent and a `subset`, `part_index`, `part_total` and `include_prefixes`. Nunatak stores one snapshot and one listing per part, keyed by `infohash_v2`. A few curated entries are placeholders with revision `main`, no files and no torrent file; they are stored as not ready. Security status has values beyond the schema's enum (`caution_python_code`, `caution_pickle_and_code`).
- **ETags** change whenever seeder counts change, so a conditional request rarely returns 304. Each sync re-reads the catalog (about 20 MB uncompressed, sent gzipped) but rewrites a listing's file list only when the entry's `updated_at` changes.
- **Slices:** large archives are split into deterministic file-range slices (8 GB, 64 GB or 250 GB buckets by archive size) with per-slice seeder counts. This maps directly onto selective download: a budget-limited node can hold the least-covered slices of a 2 TB dataset.
- **Seeding reports:** `POST /api/v1/swarm/heartbeat` registers a peer ID and the infohashes it seeds. This sends our IP and holdings to OpenFace, so it is **off by default** and labelled as such in settings. **Built (first cut):** `[openface] heartbeat = true` (and an optional `region`) sends, every five minutes, the v2 info hashes of held torrents that match an OpenFace listing: seeding ones as `infohashes`, unfinished ones as `syncing_infohashes`, at most 5000. The peer ID is `nunatak-` and 12 random hex digits, made once and kept in the `setting` table. Nothing is sent while the VPN hold is on. The live endpoint is untested here **[server test]**.

**Signature caveat.** The signed digest is SHA-256 over Go's `json.Marshal` of the manifest with `attestations`, `summary` and `tier` cleared. Two consequences:
1. **Tier is not covered by any signature.** It is catalog metadata we trust only as far as we trust the catalog server. The scorer must not treat tier as verified.
2. Verifying attestations in Rust means reproducing Go's encoder byte for byte (struct field order, `omitempty`, HTML escaping of `<>&`, time format). This is deferred past the first release. When added, it will use golden fixtures generated from OpenFace's own Go code and fail closed: an attestation we cannot reproduce counts as unverified, not invalid.

**First release.** Attestations are stored as received but not checked. This stays deferred on purpose: besides the encoder problem, Nunatak has no list of witness keys to trust, so a valid signature by an unknown key would prove only that someone signed. The catalog's own `verified_witnesses` count is shown as OpenFace reports it. Per-file SHA-256 checks always run. While a model is still on Hugging Face, Nunatak also compares the manifest's hashes with Hugging Face's own LFS SHA-256 values; any mismatch is flagged and blocks the download.

### Hugging Face

- Used for manual adds and as the HTTP fallback for any snapshot whose `repo_id@revision` is known.
- Tree listing gives the LFS SHA-256 for large files. Small non-LFS files carry only a Git blob SHA-1, so those are hashed on arrival and checked against the Git blob ID.
- Gated repositories need the user's own token and accepted terms. Unauthenticated by default.
- **Cross-check.** Before Nunatak trusts another provider's manifest (OpenFace's or Pirate Face's per-file SHA-256), it compares it with Hugging Face's tree at the same commit: same paths, same sizes, and the same SHA-256 wherever Hugging Face has one. A listing that covers part of a snapshot may leave Hugging Face files out; that is not a mismatch. A mismatch or a file missing upstream stops the download until the user decides.
- **Built so far:** the client (commit resolution, paged tree listing, download URLs, optional token) and the cross-check, tested against a mock server. Downloads are limited per host (`[huggingface] downloads_per_host`, default 4, shared by every job), and a 429 or 503 answer makes every download to that host wait for its `Retry-After` (a minute when none is given) before the job retries. The acquire job uses the client for its HTTP fallback. Hugging Face is not reachable from the cloud sessions this is developed in, so the client has not yet run against the live service **[server test]**.

### Pirate Face

Pirate Face documents its API for agents and tools in `https://pirateface.co/skill.md`, `heartbeat.md` and the community-seeding skill, and third-party tools such as Flotilla (`nickmontag/flotilla-face`) use it. Its `robots.txt` disallows `/api` for crawlers; a client that follows the documented cadence is within what Pirate Face asks of its own agents. Endpoints:

- `GET /api/feeds/new-torrents.xml`: RSS of the 50 newest torrents with a web seed and at most one seeder (`?max_seeders=N` to change). Pirate Face's heartbeat reads it **every 6 hours**; Nunatak uses the same interval by default.
- `GET /api/torrents?repo=&quant=`: the listing for one repo, including terms links for licences that need acceptance. `GET /api/torrents/{infohash_v1}.torrent`, and `GET /api/torrents/{infohash_v1}` for status and `supersededBy` when Pirate Face replaces a torrent.
- `GET /api/files/{pieces_root}`: per-file swarm by BEP 52 pieces root, with a per-file `.torrent`.
- `GET /api/licenses`: allowed licences. Those with `acceptFirst` withhold the magnet until the user accepts; the magnet is then fetched with `&accept_terms=<license>` and the account key, and Pirate Face records the acceptance. Only the user can do this, from the UI.
- `POST /api/rescue` with `{"repoId"}`: asks Pirate Face to build a torrent for a model it lacks. No account.
- `GET /api/trackers` with the key: the account's own seeding tracker, which is how seeding earns points. Optional.

**Bulk catalog.** Pirate Face publishes every model's magnet as a torrent of its own, `pirateface/magnet-index` (about 10 MB, rebuilt weekly): dated shards of magnets, one per line, plus removal lists of v1 infohashes. It is the adapter's catalog source, and seeding it keeps the catalog alive when the site is down.

**DHT pointers.** `pf keep` publishes a BEP 44 mutable item on the DHT, keyed by a value derived from the repo ID, pointing at up to four torrents. Anyone can write it, so it is for finding a torrent, not proof of origin. A later Nunatak release could resolve and refresh these pointers for models it holds.

**WebSeeds.** Pirate Face's WebSeeds redirect to Hugging Face links that expire after an hour, and libtorrent does not re-request a redirected WebSeed, so large files stall (reported by Flotilla). Nunatak fetches from Hugging Face directly over HTTPS instead (§6).

Adapter rules: the documented cadence with backoff, a generic user agent, a local `.torrent` cache, and treating a listing as gone only after several consecutive refreshes say so. The key is optional and never sent anywhere but Pirate Face.

**Built so far:** the RSS feed every 6 hours (at least), and for each torrent not yet stored, `/api/torrents?repo=` for per-file SHA-256 (trying each quant until one has the feed's info hash) and the `.torrent` for sizes, v2 pieces roots and piece length. Requests for one feed are spaced a second apart, and a rate limit stops the run and is honoured. Known torrents only get their seeder counts updated. Web seeds are removed from stored magnets. Nothing is marked stale from the feed, which lists only recent torrents.

**Index, built (first cut):** once a day, `/api/torrents?repo=pirateface/magnet-index` names the current build's magnet and each shard's SHA-256. The engine downloads it into `<data dir>/pirateface-index` and keeps seeding it; the build is recorded in a `system_torrent` table, which the engine reconciler re-adds and never removes. A new build is added over the same folder (it holds every earlier shard byte for byte) and the old one is dropped from the engine. When the site is unreachable, the last known build is used. Shards are read the way Pirate Face's own `pf` tool reads them: builds in date order, last line per repository wins, each build's removals applied after its shard, exactly one web seed on the site's own host naming a plain repository, and an unreadable removals file disables the whole index. Shards that do not match their SHA-256 are treated as unreadable. Entries not yet stored become listings with `ready = 0` (magnet, info hashes, repository and commit only). Listings whose torrent was taken down get `stale_count = 1`. The full details of an index-only listing are fetched when it is acquired (one `/api/torrents` call and the `.torrent`), or when the feed next mentions it; the planner cannot rank such listings until then, because it has no size or seeder count. Pirate Face datasets are still stored as models. Live behaviour of the index torrent is untested here **[server test]**.

**Without a key** everything works: catalog, search, download, verify and seed. A model whose licence needs terms accepted cannot be downloaded.

**With a key (built, first cut).** `PIRATEFACE_KEY` comes from the environment only; it must start with `pfct_`, is never logged or shown, and is only sent to `https://pirateface.co` (redirects are not followed with it). It turns on two things:
- **Licence terms.** When a download is refused for terms, the UI links the model's page on Pirate Face, lists the licences that need acceptance, and asks the user to tick "I have read these terms and accept them". Only then does `POST /pirateface/accept` fetch the listing with `accept_terms=<licence>`; the acceptance is written to the audit log. Nunatak never accepts terms on its own. The exact refusal Pirate Face sends for such a model is unconfirmed **[server test]**.
- **Seeding tracker.** The account's tracker (last line of `/api/trackers`, checked to be an `http(s)` URL on port 6970 ending `/announce`) is fetched every 6 hours, kept in memory only, and added to every held Pirate Face torrent every 10 minutes. The engine announces to all trackers. **[server test]**

Submitting torrents is not built.

## 4. Torrent engine

```rust
#[async_trait]
pub trait TorrentEngine: Send + Sync {
    async fn add(&self, req: AddTorrent) -> Result<()>;           // metainfo, save_path, file selection, skip_check
    async fn remove(&self, ih: &InfoHash, delete_data: bool) -> Result<()>;
    async fn set_files(&self, ih: &InfoHash, selection: &FileSelection) -> Result<()>;
    async fn pause(&self, ih: &InfoHash) -> Result<()>;
    async fn resume(&self, ih: &InfoHash) -> Result<()>;
    async fn recheck(&self, ih: &InfoHash) -> Result<()>;
    async fn sync(&self, since: Option<SyncCursor>) -> Result<(EngineDelta, SyncCursor)>;
    async fn set_limits(&self, limits: &EngineLimits) -> Result<()>;
    async fn set_listen_port(&self, port: u16) -> Result<()>;
}
```

Implementation one is **libtorrent 2.x**, embedded in `nunatak-engine`:

- A thin C++ shim over libtorrent's API (`crates/nunatak-engine/cpp`), called from Rust through `cxx`. It covers only what Nunatak uses: session settings, add/remove, file priorities, pause/resume, recheck, connecting a peer, resume data, listen interfaces and the alert queue. libtorrent is linked from the distribution package (`libtorrent-rasterbar-dev` to build; the shared library is copied into the Docker image).
- nunatakd starts the helper as a child process and talks to it over the child's standard input and output, one JSON message per line (`crates/nunatak-engine-proto`). There is no socket, so nothing else can reach the engine. Every request gets one reply; engine state reaches nunatakd as pushed events from libtorrent's alerts, not by polling. The helper's logs go to standard error and appear in nunatakd's log.
- If the helper exits, nunatakd restarts it with a backoff of 1 s doubling to 60 s and reports the restarts at `GET /api/v1/engine`. If nunatakd dies, the helper sees its input close and shuts down by itself.
- Resume data is written by the helper to `<data dir>/engine/resume`, on local storage, so a restart does not recheck 1000 torrents. It is saved every five minutes for torrents that changed, and at shutdown. Give the container time to stop (§11).
- Torrents are named by their v2 info hash in hex when they have one, else their v1 hash. The name is fixed when the torrent is added.
- **Built so far:** the helper, the protocol and client, and the supervisor in nunatakd. Tests run two real engines on 127.0.0.1 (download, file selection, magnet metadata, resume after restart). The trait above, and an in-memory fake for pipeline tests, come with the pipelines. The trait is kept so that a pure-Rust engine (for example `librqbit` once it supports BEP 52 and BEP 19, or our own) can replace libtorrent later without touching the rest of the daemon.

Points to confirm **[server test]**:
- **Scale.** 1000 seeding torrents in one session: memory, CPU, alert volume, tracker and DHT announce load. Nunatak decides the active set; libtorrent's own queueing limits are raised so they do not interfere.
- **Disk I/O over NFS.** libtorrent 2.x defaults to memory-mapped I/O. It also offers a POSIX disk I/O backend, which is expected to behave better on network storage. It is the `posix_disk_io` setting in `[engine]`, off by default; pick the default after comparing both for memory use and throughput.
- **Listening in a container.** The default listens on `0.0.0.0` and `[::]`. Confirm both behave when the container has no IPv6, and behind gluetun.
- **Adding already-verified data.** Add with resume data or the "seed mode" flag only after Nunatak has verified every file itself; otherwise let the engine recheck.
- **Relocation after migration.** After Nunatak copies and verifies (§6), point the torrent at the new path with `move_storage` in "reset save path" mode, so libtorrent does not move files itself. Confirm it resumes seeding without a recheck.
- **Hybrid torrents and pad files.** libtorrent 2.x handles BEP 47 pad files without writing them to disk. Confirm that a canonical-packed snapshot laid out by Nunatak passes a recheck.
- **WebSeeds that redirect to expiring links** stall in libtorrent (§3, Pirate Face). Nunatak removes such WebSeeds and fetches those files over HTTPS itself.

## 5. Storage, zero-copy and budgets

### Volumes

Storage is a list of **volumes**: folders the container can see, each with a budget and one or both roles.

- **download**: where new data lands. Should handle BitTorrent's scattered writes well.
- **archive**: where verified data is kept long-term and seeded from.

Supported shapes, all with the same code:

| Setup | Volumes | Behaviour |
|---|---|---|
| Single disk or share | one volume with both roles | No migration. Simplest setup. |
| Fast download tier + bulk archive | one download, one archive | The spec's staging → archive workflow (§6). |
| Several archive pools | one download, several archives | Placement picks an archive by free budget, then by the user's per-volume preference. |

Volumes are listed in the config file (`nunatak.toml`; see the README). Nunatak creates and uses only a `nunatak/` folder inside each path, and never creates a missing path, so an unmounted share is reported instead of being filled on the wrong disk.

Nunatak never asks what the hardware is (SSD, HDD, NAS, NFS, ZFS). It works it out:

- **Filesystem relations**, probed at start-up and on change: a test hardlink and a test rename between every pair of volumes. Pairs that pass can move data with zero copies.
- **Throughput**, measured from real migrations and downloads as a moving average per volume, and shown in the UI. Backpressure and scheduling use these figures, not presets.

The UI may call the roles "staging" and "archive"; they are labels, not assumptions about speed.

### Layout

```
<volume>/nunatak/
    torrents/<infohash_v2>/<torrent name>/...     engine save paths
    incoming/<job id>/...                         HTTP downloads in progress (download volumes)
```

- Each torrent gets its own save path, so torrents from different providers never collide, even with different names or layouts.
- When two torrents on the same filesystem contain the same blob, the second gets a **hardlink** to the first replica. No copy, no second download.
- OpenFace canonical torrents and an HTTP-fetched snapshot of the same `repo@revision` share one layout, so they are the same files.
- **Zero-copy is guaranteed only within one filesystem.** Reflinks are not assumed. If a blob is needed on a volume where it has no replica, it is copied like any other migration.
- Two mount points are two filesystems for this purpose, even when they lead to the same disk. The probe shows the user which pairs can hardlink.

### Budgets

- Each volume has its own hard budget. Usage counts every replica once per inode, so hardlinks are not double-counted.
- A job that writes data first takes a **reservation** for its full expected size. Planning uses `used + reserved`, never just `used`.
- A cross-filesystem migration reserves the full size on the destination and keeps the source until verification finishes. For that window the data is counted on both volumes.
- Partial downloads reserve the size of the selected files only.

## 6. Pipelines

All long work runs as **jobs** in the database, so it survives restarts and shows in the UI. Each job is idempotent and resumable from its last checkpoint.

### Catalog sync
Per provider, on its own interval. Upsert listings, snapshots, blobs and torrents. Never delete local state because a provider dropped an entry; mark the listing stale instead.

### Plan
**Built (first cut):** fetch actions only, single pass on a timer (default hourly), `dry_run` by default. It skips held, in-progress, not-ready, stale and size-unknown listings and security statuses outside an allow-list, then fetches best score first while a download slot is free and a download volume has room under its fill limit. Planned fetches do not mark the snapshot `manual`. Migration, de-seed and delete actions come with those steps.

The planner runs after every sync and on a timer. It is a pure function from (catalog, intents, local state, budgets, strategy) to a list of desired actions: fetch, select files, seed, migrate, de-seed, delete. In dry-run mode the list is shown and logged, not executed. The audit log records every executed action and its reason.

### Acquire
**Built (first cut):** a manual acquire of one catalog listing by BitTorrent. The job reserves the listing's size on the download volume with the most room, adds the torrent to the engine, waits for it to complete, hashes every file against the provider's SHA-256, then releases the reservation and leaves the torrent seeding. Files with no published hash are counted as unverified (the engine has still checked their pieces). A torrent larger than its listing, a full budget or a hash mismatch fails the job, and a failed or cancelled job removes the torrent and its files. When the engine (re)starts, seeding torrents it lost are added back in seed mode and torrents Nunatak does not hold are removed. **HTTP fallback (built, first cut):** when a torrent's downloaded bytes have not grown for `stall_minutes` (default 30), the job removes it from the engine, fetches each file from Hugging Face at the listing's pinned commit with resumable ranged requests into `<volume>/nunatak/incoming/<job>/`, hashes it while it streams, compares it with the provider's SHA-256 and renames it into the torrent's layout. The torrent is then added back in seed mode and the usual Verify step skips files already verified. A gated repository (401/403) or a missing file fails the job with a message; network errors retry and resume. Without metadata, the layout is worked out only for a whole snapshot with a known torrent name. The live service is untested here **[server test]**. **Local replicas (built, first cut):** before adding a torrent, each file already held and verified elsewhere with the same SHA-256 and size is hardlinked into the new layout, on the same volume or a volume pair the probe says can hardlink; when every file is linked, the torrent is added in seed mode. Nothing is copied. Not built yet: per-host rate limits, provider HTTP URLs other than Hugging Face, and hashing while BitTorrent data streams in.

1. Reserve space on a download volume.
2. Pick sources in order: local replica (hardlink) → P2P with WebSeeds → plain HTTPS (Hugging Face or provider URLs). Fall back on stall or failure, with per-host rate limits.
3. HTTP downloads use ranged, resumable requests into `incoming/`, then are moved into the torrent layout with a same-filesystem rename.
4. Hash every file with SHA-256 while it streams in, so verification does not need a second read.

### Verify
- Per-file SHA-256 against the manifest. For v2 torrents, `pieces_root` also lets the engine isolate corruption to one file.
- Witness attestations checked where the encoder can be reproduced (§3).
- A periodic background re-verify reads a small daily slice of the archive at a low I/O priority, so every file is rechecked over a configurable cycle (default 90 days). **Built (first cut):** `[verify]` hashes a slice every hour (corrupt files first, then the longest unchecked), with reads throttled to `max_read_mib_s`. A mismatch or missing file marks the replica corrupt, writes `verify.corrupt` to the audit log and asks the engine to recheck the torrents holding it, which fetches the damaged pieces again; the next pass marks it verified (`verify.repaired`). A volume whose `nunatak/` folder is missing, such as an unmounted share, is skipped. The throttle stands in for an I/O priority class.

### Seed
Register verified torrents with the engine. Keep the active set within configured limits, ordered by score. A torrent seeds from whichever volume holds it, whatever its role.

**Built (first cut):** `[engine] max_active_seeds` (0, the default, means all). Every five minutes, finished torrents beyond the limit are paused, those whose swarms have the fewest seeders in the catalog (unknown first) running first, then those uploading now. Downloads are not counted. Upload rate and connection limits are engine settings. **[server test]** at scale.

### Migrate (download → archive)
Skipped entirely when one volume has both roles.

**Built (first cut):** a `migrate` job is queued when an acquire finishes on a download-only volume, and at start-up for any torrent still on one. It reserves the size on the archive volume with the most room (a full archive leaves the torrent seeding where it is and retries later), hardlinks each file when the probe says the pair can, otherwise copies it with resume from the partial file's length, `fsync`s it and reads it back against the SHA-256 (or against the original when no hash was published). The engine is pointed at the new folder with libtorrent's `move_storage(…, reset_save_path)`, and the download copy is deleted only after the engine reports the new save path. Resume is per file, not per byte offset within a job row. Copies between one pair of volumes run `[backpressure] copies_per_pair` at a time (default 1), and each copy's rate is measured and stored for backpressure. `POST /migrations` (and `nunatak migrate`) queues migrations by hand.

1. If both volumes are the same filesystem, `rename` and update the save path. Done.
2. Otherwise reserve space on archive, then copy file by file into `<archive>/.../<name>.partial/`. Record the byte offset per file in the job row, so a restart resumes mid-file.
3. `fsync` each file, re-hash the archive copy, and compare to the expected SHA-256.
4. Rename `.partial` into place, re-register the torrent at the archive path (§4), confirm the engine sees it complete, then delete the download-volume copy and release its reservation.
5. Any failure leaves the original copy seeding and the job in `failed` with a reason. Nothing is deleted until the archive copy is verified and registered.

Copy throughput and memory are bounded: fixed-size buffers and configurable concurrency per volume pair (default: one large file at a time, which suits most storage).

### Rolling migration (snapshots larger than the download volume)
**Built (first cut),** on by default (`[backpressure] rolling = true`; off sends such torrents straight to an archive volume, as before). It follows the plan below. Per-file relocation relies on how libtorrent's `rename_file` behaves across filesystems (it moves the file itself, copying when a rename fails), which still has to be measured on the server over NFS **[server test]**.

**Selective download (built).** A download can name the files it wants as patterns (folders, wildcards or exact paths); other files stay at priority 0 and are not reserved or verified. The snapshot page's file tree has checkboxes for this.

The download volume only has to hold data in flight, not whole models. When a snapshot is larger than its free budget, it is fetched in batches of files:

1. The planner sizes each batch automatically: it starts as many files as fit below the download volume's high-water mark (see Backpressure) and adds more as migrations free space. There is no batch-size setting. Selection uses engine file priorities (or per-file HTTP jobs); other files stay at priority 0. A single file larger than the whole download volume is written straight to the archive volume instead.
2. As each file completes and its SHA-256 matches, it is copied to its final place on the archive volume and verified there, using the same steps as above.
3. The engine is told the file's new location (libtorrent `rename_file` with an absolute path), so it keeps seeding that file from the archive. The download copy is then deleted and the space released for the next batch.
4. When every file is in the archive, the torrent's save path is reset to the archive folder and the per-file overrides are cleared.

A model much larger than the download volume can therefore still be fetched. If per-file relocation proves unreliable, the fallback is to hold each batch until the whole snapshot is complete, which needs the full size on the download volume. **[server test]**

### Backpressure
If an archive volume accepts data more slowly than downloads arrive, the download volume fills. Nunatak compares the measured rates and acts on two thresholds of the download volume's budget, both configurable:

- **High-water mark** (default 80%): no new files are selected, and active downloads are limited to the measured migration rate.
- **Low-water mark** (default 60%): normal selection resumes.

When the archive keeps up, or there is only one volume, this never triggers.

**Built (first cut):** `[backpressure] high_water_percent` (80) and `low_water_percent` (60), checked every 30 seconds for each download-only volume when an archive-only volume exists. A volume under pressure takes no new downloads (an acquire waits with "waiting for migrations to free space"; the planner starts none while every download volume is under pressure), and the engine's download rate is held to the fastest archive volume's measured rate, at least 1 MB/s. The rate is a moving average of migration copies (copy plus read-back) of files of 1 MiB or more, stored in `volume.write_bps`. Overview says when it is on. **[server test]** Read-back verification after each copy doubles archive I/O. It is on by default, because it is the only proof the archive copy is correct before the original is deleted, and can be deferred to the periodic re-verify for users who accept that risk.

### Clean up
**Built (first cut),** as passes of the planner: a volume whose used plus reserved bytes pass the high-water mark has held torrents removed (obsolete first, then lowest score) until it is under the low-water mark; and a candidate that does not fit where its data ends up may replace held torrents that score at least `swap_margin` lower. Space on a download volume is never made by removing data, since migrations free it. De-seeding without deleting is not used yet: it saves bandwidth, not space. Blob sharing between torrents (hardlinks) is not built, so no blob check is needed yet.

Candidates are ranked by lowest score. The cleaner never removes anything that is pinned, followed, `manual`, or above the protected-tier threshold, and never deletes a blob that another kept torrent still references. It prefers de-seeding to deleting, and deleting a download-volume copy (when an archive copy exists) to deleting from the archive. A hysteresis band (default 5% of budget) stops add/delete thrashing.

## 7. Priority scoring

Score per snapshot, or per slice for sliced archives:

```
score = w_tier    * tier_weight(tier)                  # Tier 0 highest; unsigned, see §3
      + w_scarcity* scarcity(seeders, slice_min_seeders)  # continuous, not the 3-way health label
      + w_intent  * intent_weight(pin | follow | manual)
      + w_usage   * usage(local downloads, recent views)
      - w_size    * size_cost(bytes still to fetch, not bytes held)
```

- About 94% of OpenFace is "endangered", so the label separates little. `scarcity` uses the actual seeder count (for example `1 / (1 + seeders)`), and the slice minimum where slices exist.
- Bytes already held cost nothing to keep, which stops the planner from swapping large held models for small new ones.
- **Built:** every term is scaled to 0..1 before weighting. Tier 0/1/2 → 1.0/0.6/0.3. Intent pin/follow/manual → 1.0/0.7/0.5. Size cost grows with the logarithm of bytes to fetch (1 GB ≈ 0.1, 1 TB ≈ 1.0). Usage counts client downloads (a whole file, or a ZIP) and item-page views: `usage = ln(1 + downloads + views / 10) / ln(101)`, capped at 1, so a hundred downloads score full.
- **Strategies** are named weight presets: `endangered-first`, `user-first`, `balanced`. Weights are editable in settings and shown next to each item's score in the UI, so a user can see why something was kept or dropped.

## 8. Local API

JSON over HTTP under `/api/v1`, served by axum. The admin is authenticated by a session cookie; every state-changing request needs CSRF protection.

- **Built:** `/auth/status`, `/auth/setup`, `/auth/login`, `/auth/logout`, `/auth/password`. The first password is set with a one-time code that the daemon logs at start-up, so only someone who can read its logs can claim the account. Passwords are hashed with Argon2id. Sessions last 30 days; only a SHA-256 of the token is stored. The cookie is HttpOnly and SameSite=Strict, and `Secure` when `NUNATAK_COOKIE_SECURE=true`. State-changing requests must echo the session's CSRF token in `X-CSRF-Token`. After five wrong passwords or setup codes, each further attempt waits longer, up to five minutes. Changing the password ends every other session.

- **Built:** `GET /snapshots/{id}` (listings, what is held, other revisions), `GET /snapshots/{id}/tree?path=` (one folder at a time with folder sizes, paged), `PUT`/`DELETE /snapshots/{id}/pin`, `DELETE /snapshots/{id}/manual`, `GET`/`PUT`/`DELETE /follows` (a follow covers every revision of a repository; with `auto_fetch` the planner fetches the newest revision, one listing per part, in dry-run mode too, within the download slots), `GET /find?q=` (a repository name or Hugging Face URL, magnet link, info hash or SHA-256, matched against the catalog), `GET /audit`, and `GET`/`PUT`/`DELETE /settings/planner` (saved in the `setting` table, replacing the config file's `[planner]` section until reset, applied at the next plan without a restart). Catalog filters: `provider`, `license`, `held`, `repo`, `revision`, `infohash`, `sha256`. `POST /snapshots` with `{repo_type, repo_id, revision}` adds a Hugging Face repository on its own (built, first cut): an `hf_add` job resolves the commit, downloads every file over HTTPS into `incoming/`, checks LFS files against their SHA-256 and the rest against their git object hash (recording a SHA-256 for them), asks the engine to make a hybrid torrent of the folder (`create_torrent` command, hashed on its own thread so the session keeps running), moves it into `torrents/<info hash>/`, and hands over to an acquire job, which adds it from the stored `.torrent` and verifies and seeds it as usual. The torrent is Nunatak's own; no one else seeds it. Acquire now adds any torrent whose `.torrent` is stored from that file rather than a magnet. **Imports (built, first cut):** `POST /imports` takes exactly one of a magnet no catalog lists (fetched to metadata first, then acquired), an uploaded `.torrent`, or a folder already on a volume (`volume` plus `path`), which is walked, hashed and made into a torrent; its files are hardlinked into Nunatak's layout and the originals stay. Such items are listed under a `manual` provider. Also built: `GET /stats` (upload and download totals that survive engine restarts, ratio, the most-used items, migrations in progress), `GET`/`PUT`/`DELETE /settings/transfers` (rate limits and active seeds, applied at once), `POST /migrations`, `POST /verify` and `POST /engine/rebuild`. Catalog filters also take `format`, `min_size`, `max_size`, `tier`, `health` and a sort order.
- `GET /catalog`, `GET /snapshots/{id}`, `GET /snapshots/{id}/tree?path=` (paged, for trees with many files)
- `POST /snapshots` (manual add: HF repo, magnet, torrent upload, local path or SHA-256)
- `PUT /snapshots/{id}/intent` (follow, pin, priority, file filter)
- `GET /plan`, `POST /plan/apply` (dry-run then apply)
- `GET /jobs`, `POST /jobs/{id}/retry|cancel`, `GET /events` (server-sent events for live progress)
- `GET /storage` (budgets, usage, reservations per volume), `POST /migrations`
- `GET /engine`, `GET /vpn`
- `GET /settings`, `PUT /settings`, `GET /audit`

### Client downloads
- **Built (first cut):** tokens are scoped to one held torrent and an optional folder, because a torrent is what Nunatak holds on disk; a snapshot split into parts needs one token per part for now.
- `POST /downloads/tokens` creates an expiring token (default a week, at most a year). Only a hash of the token is stored. `GET /downloads/tokens` lists them, `DELETE /downloads/tokens/{id}` revokes one, and `GET /torrents/{id}/files` lists what a token could serve.
- `GET /dl/{token}/files/{path}` serves one file with `Range`, `ETag` and `Last-Modified` (tower-http's `ServeFile`), so browsers and `curl -C -` can resume. The path is looked up in the database, never joined onto a directory. Only a seeding torrent's files are served.
- `GET /dl/{token}/manifest.txt` lists every file URL in scope in aria2c's input format, with `out=` for the folder layout and `checksum=sha-256=` where the hash is known; `wget -i` reads the URLs. For multi-file trees this is the recommended path; a browser cannot resume a streamed archive. URLs are built from `X-Forwarded-Host`/`Host` and `X-Forwarded-Proto`.
- **Built (first cut):** `GET /dl/{token}/archive.zip` streams every file in scope as one uncompressed ZIP with its length announced up front, when the archive stays under 4 GB, so it needs no ZIP64 (which macOS's Archive Utility handles badly). The token's reply carries a `zip` link when that holds; larger selections use the manifest. A file that changed size ends the stream with an error.
- Files are read with ranged I/O; nothing is buffered in memory. Downloads have their own bandwidth cap so they do not starve seeding: **built** as `[downloads] max_rate`, one cap shared by every file and ZIP download.

### Web UI
- **Built (first cut):** a React app with no router or state library, served by nunatakd from `web/dist`. It checks `/auth/status` and shows first-time setup (with the setup code from the log) or login, then six sections: Overview (volumes with budget meters, engine, VPN, providers), Catalog (search, paging, download), Torrents (state and engine figures, file list, download links limited to a folder, remove), Jobs (progress, cancel, retry), Planner (mode, actions and best candidates, plan now) and Download links (list, revoke). **Built:** `GET /events` (server-sent events) names an area (`jobs`, `torrents`, `storage`, `audit`, `vpn`, `engine`) when a cheap summary of it changes, checked once a second per connection; views reload what they show at once. Polling remains as a slower fallback.
- Only brand tokens are used. Dark mode keeps the approach of the placeholder page (Granite ground, on-dark text, bordered cards) until dark surface tokens are reviewed; `docs/dark-mode-tokens.md` proposes them. There are no status colors: states are words, errors are marked with text and a border, and Lichen is used only for focus and the current section.
- **Built:** an item page per snapshot (sources, pin, follow with automatic download of new revisions, a folder-by-folder file tree with what is held here, other revisions), an Add box on the Catalog page that looks up a pasted repository, link or hash, a Settings page (planner settings and followed repositories) and an Audit log page. Wide tables scroll inside their card on narrow screens.
- **Built:** transfer settings on the Settings page (rates and active seeds) and a read-only view of the rest of the configuration, catalog filters, a Contribution card (uploaded, downloaded, ratio, most used) and a Moving card on Overview, import of a `.torrent`, an unknown magnet or a folder on a volume, and the licence-terms panel for Pirate Face. Volumes, providers and VPN settings stay in the config file.

## 9. CLI

`nunatak` talks to the local API, so it works the same in the container and remotely.

**Built (first cut):** `nunatak login` (the admin password, from `NUNATAK_PASSWORD` or a prompt; the session is kept in `~/.config/nunatak/session.json`, mode 0600, for the server it came from), `logout`, `status`, `find`, `add <query> [--hf] [--pin] [--follow]` (the best-seeded listing that is not held, else the repository from Hugging Face), `torrents`, `jobs [--watch]`, `cancel`, `retry`, `plan [--now]` and `link <torrent> [--path] [--hours]`. It ships in the container image. Also built: `migrate`, `verify`, `engine rebuild`, and `import --torrent FILE` or `import --volume V PATH`; `add` with a magnet no catalog lists imports it.

```
nunatak status
nunatak add <hf-repo|magnet|path|sha256> [--files GLOB] [--pin|--follow]
nunatak plan [--apply]
nunatak migrate <snapshot|--all> [--dry-run]
nunatak verify <snapshot|--all>
nunatak jobs [--watch]
nunatak token create <snapshot> [--path PREFIX] [--expires 7d]
nunatak engine rebuild        # re-register every torrent from the database
```

## 10. Security and privacy

- No telemetry. OpenFace seeding reports are opt-in.
- One admin account; download tokens are the only other credential. Token links are capability URLs and should be treated as secrets.
- Provider keys (Pirate Face, Hugging Face) live in the settings database or environment, never in logs.
- `security.status = caution_pickle` and Python code in a snapshot are shown prominently. Nunatak never loads or executes model files.
- When a VPN is configured, its kill switch is the VPN container's job. If Nunatak can read the VPN's status (gluetun), it also holds torrent and provider traffic while the VPN reports down. With no VPN configured, Nunatak says so plainly in the UI.
- Storage permissions: run the container with a fixed UID and GID that can write every volume.

## 11. Supported setups

Nunatak ships as one Compose file that works with plain `docker compose` and Compose managers. The VPN service is an optional part of it. Everything else adapts at run time (§5):

- one volume or several, local or network storage, any filesystem;
- with or without a VPN;
- UI reached on the LAN, through a reverse proxy, or over a private network such as a tailnet.

Platform-specific advice (network storage, ZFS, containers inside LXC, VPN containers, remote access) lives in `docs/deployment.md`, not in the design. None of it is required.

## 12. Needs testing on real hardware

None of this can be tested in a cloud session or CI:
- libtorrent at 1000 seeding torrents: memory, CPU, announce load, alert volume.
- libtorrent disk I/O modes (memory-mapped and POSIX) on local and network storage.
- Hardlink and rename probes on network storage.
- Multi-TB migration between volumes: throughput, resume after interruption, verify time, rolling migration.
- VPN port forwarding through gluetun, including port changes.
- Canonical-packed HTTP download passing an engine recheck against the OpenFace torrent.
- Live provider features: Pirate Face terms and seeding tracker, OpenFace heartbeat, Hugging Face rate limits.

`docs/testing-campaign.md` is the checklist.
