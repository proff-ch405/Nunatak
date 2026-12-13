# Nunatak architecture

Status: draft for review. Nothing here is implemented yet. `SPEC.md` sets the scope; this document proposes how to meet it.

Facts about OpenFace below were read from its public repository (`openface-ai/openface`, December 2026). Facts about qBittorrent come from its Web API and from libtorrent behaviour; they are marked **[server test]** where they must be confirmed on the Linux server before we rely on them.

## 1. Shape of the system

```
            browser (admin UI, token downloads)
                          │ HTTPS (reverse proxy, optional)
┌─────────────────────────┴──────────────────────────────────────┐
│ network namespace shared with gluetun (when the VPN is on)     │
│                                                                 │
│  nunatakd (Rust)                       qBittorrent (engine)     │
│   ├ axum HTTP API + static web UI       ├ libtorrent 2.x        │
│   ├ scheduler / job runner   ── Web API ─┤ v1+v2 hybrid, WebSeeds│
│   ├ provider adapters                    └ data on staging/archive│
│   ├ planner (scoring, budgets)                                   │
│   ├ verifier, migrator, cleaner                                  │
│   └ SQLite (local volume, never NFS)                             │
└─────────────────────────────────────────────────────────────────┘
          │ NFS                                   │ NFS
   staging mount (fast)                    archive mount (bulk)
```

- **nunatakd** owns all decisions and all state. qBittorrent is treated as a stateless worker that can be wiped and rebuilt from Nunatak's database.
- **SQLite lives on a local Docker volume.** SQLite file locking is not reliable over NFS. The database holds metadata only, so it stays small (well under 1 GB at the target scale).
- The web UI is a static build served by nunatakd. One process, one port.
- Both containers join gluetun's network namespace when the VPN is enabled (`network_mode: service:gluetun`). Nunatak reads gluetun's control server for status and the forwarded port, and pushes the port to the torrent engine.
- Forwarded ports can change. Some VPN providers assign a port dynamically (NAT-PMP) and change it on reconnect; others give a fixed port set in the account. Nunatak watches gluetun for port changes and updates the engine's listen port without a restart. **[server test]**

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
volume          (id, role {staging|archive}, mount_path, fs_id, budget_bytes)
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
- `volume.fs_id` is the filesystem identity used to decide whether a hardlink is possible (see §5). It is probed at start-up by creating a test hardlink, not inferred from mount paths.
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
- **Slices:** large archives are split into deterministic file-range slices (8 GB, 64 GB or 250 GB buckets by archive size) with per-slice seeder counts. This maps directly onto selective download: a budget-limited node can hold the least-covered slices of a 2 TB dataset.
- **Seeding reports:** `POST /api/v1/swarm/heartbeat` registers a peer ID and the infohashes it seeds. This sends our IP and holdings to OpenFace, so it is **off by default** and labelled as such in settings.

**Signature caveat.** The signed digest is SHA-256 over Go's `json.Marshal` of the manifest with `attestations`, `summary` and `tier` cleared. Two consequences:
1. **Tier is not covered by any signature.** It is catalog metadata we trust only as far as we trust the catalog server. The scorer must not treat tier as verified.
2. Verifying attestations in Rust means reproducing Go's encoder byte for byte (struct field order, `omitempty`, HTML escaping of `<>&`, time format). We will do this with golden fixtures generated from OpenFace's own Go code and fail closed: an attestation we cannot reproduce counts as unverified, not invalid. Per-file SHA-256 checks do not depend on this and always run.

### Hugging Face

- Used for manual adds and as the HTTP fallback for any snapshot whose `repo_id@revision` is known.
- Tree listing gives the LFS SHA-256 for large files. Small non-LFS files carry only a Git blob SHA-1, so those are hashed on arrival and checked against the Git blob ID.
- Gated repositories need the user's own token and accepted terms. Unauthenticated by default.

### Pirate Face

Corrected after reading Flotilla (`nickmontag/flotilla-face`), an independent seeding tool that uses Pirate Face's API the way Pirate Face's own CLI and seeding agents do. Pirate Face's `robots.txt` disallows `/api` for crawlers, but the API is in active use by clients, so a polite client is reasonable. Endpoints Flotilla uses:

- `GET /api/feeds/new-torrents.xml`: RSS of new torrents that need seeders (repo, infohash, size, seeders). The machine-readable list Pirate Face's own agents follow.
- `GET /api/torrents?repo=&quant=`: the listing for one repo. `GET /api/torrents/{infohash_v1}.torrent` and `GET /api/torrents/{infohash_v1}` (status, `supersededBy` for repacks).
- `GET /api/files/{pieces_root}`: per-file swarm by BEP 52 pieces root, with a per-file `.torrent`.
- `GET /api/licenses`: licences, with an `acceptFirst` flag for those needing acceptance.
- `POST /api/rescue` with `{"repoId"}`: asks Pirate Face to build a torrent for a model it lacks. No account.
- `GET /api/trackers` with a Bearer key: the account's own seeding tracker. Optional.

**Bulk catalog.** Pirate Face publishes every model's magnet as a torrent of its own, `pirateface/magnet-index` (about 10 MB, rebuilt weekly): dated shards of magnets, one per line, plus removal lists of v1 infohashes. Reading it needs no API calls, and seeding it keeps the catalog alive when the site is down. This is the adapter's catalog source; the API is used per item.

**WebSeeds.** Pirate Face's WebSeeds redirect to Hugging Face URLs that expire after an hour, and libtorrent does not re-request a redirected WebSeed, so large files stall. Nunatak should not rely on those WebSeeds and should fetch from Hugging Face directly over HTTPS instead (§6).

Rules for the adapter: slow polling with backoff, a descriptive generic user agent, a local `.torrent` cache, and treating a listing as gone only after several consecutive refreshes say so. Licences flagged `acceptFirst` surface as `NeedsUserAction`. Submit and seed reporting need a key and stay optional.

Pirate Face could not be reached from the cloud session used to write this, so these endpoints are from Flotilla's code, not Pirate Face's own documentation.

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

Implementation one is qBittorrent's Web API (v2). Implementation two is an in-memory fake for tests. A `librqbit` implementation can follow once it supports BEP 52 and BEP 19.

Points to confirm **[server test]**:
- **Incremental sync at 1000 torrents.** Use `/api/v2/sync/maindata` with the `rid` cursor so each poll returns only changes. Measure CPU and response size at 1000 seeding torrents.
- **Disk I/O mode over NFS.** libtorrent 2.x defaults to memory-mapped I/O. qBittorrent exposes a "POSIX-compliant" disk I/O option, which is expected to behave better on NFS. Compare both for memory use and throughput.
- **Adding already-verified data.** Add with `skip_checking=true` only after Nunatak has verified every file itself; otherwise let the engine recheck.
- **Relocation after migration.** Plan: stop the torrent, let Nunatak copy and verify (§6), then remove it from the engine without deleting data and re-add it at the new path with `skip_checking=true`. This avoids qBittorrent's own `setLocation` move, whose behaviour with an already-populated destination needs testing before we use it.
- **Queueing.** Disable or raise qBittorrent's active-torrent limits so Nunatak, not the engine, decides which torrents are active. Nunatak applies upload caps and an "active seeding set" itself.
- **Hybrid torrents and pad files.** libtorrent 2.x handles BEP 47 pad files without writing them to disk. Confirm that a canonical-packed snapshot laid out by Nunatak passes an engine recheck.

## 5. Storage, zero-copy and budgets

### Layout

```
<staging>/nunatak/
    torrents/<infohash_v2>/<torrent name>/...     engine save paths
    incoming/<job id>/...                         HTTP downloads in progress
<archive>/nunatak/
    torrents/<infohash_v2>/<torrent name>/...
```

- Each torrent gets its own save path, so torrents from different providers never collide, even with different names or layouts.
- When two torrents on the same filesystem contain the same blob, the second gets a **hardlink** to the first replica. No copy, no second download.
- OpenFace canonical torrents and an HTTP-fetched snapshot of the same `repo@revision` share one layout, so they are the same files.
- **Zero-copy is guaranteed only within one filesystem.** Hardlinks cannot span staging and archive. Reflinks are not assumed over NFS. If a blob is needed on a volume where it has no replica, it is copied like any other migration.
- Hardlinks are probed per volume at start-up. TrueNAS datasets exported separately are different filesystems even under one parent mount.

### Budgets

- Each volume has its own hard budget. Usage counts every replica once per inode, so hardlinks are not double-counted.
- A job that writes data first takes a **reservation** for its full expected size. Planning uses `used + reserved`, never just `used`.
- A cross-filesystem migration reserves the full size on the destination and keeps the source until verification finishes. For that window the snapshot is counted on both volumes.
- Partial downloads reserve the size of the selected files only.

## 6. Pipelines

All long work runs as **jobs** in the database, so it survives restarts and shows in the UI. Each job is idempotent and resumable from its last checkpoint.

### Catalog sync
Per provider, on its own interval. Upsert listings, snapshots, blobs and torrents. Never delete local state because a provider dropped an entry; mark the listing stale instead.

### Plan
The planner runs after every sync and on a timer. It is a pure function from (catalog, intents, local state, budgets, strategy) to a list of desired actions: fetch, select files, seed, migrate, de-seed, delete. In dry-run mode the list is shown and logged, not executed. The audit log records every executed action and its reason.

### Acquire
1. Reserve space on staging.
2. Pick sources in order: local replica (hardlink) → P2P with WebSeeds → plain HTTPS (Hugging Face or provider URLs). Fall back on stall or failure, with per-host rate limits.
3. HTTP downloads use ranged, resumable requests into `incoming/`, then are moved into the torrent layout with a same-filesystem rename.
4. Hash every file with SHA-256 while it streams in, so verification does not need a second read over NFS.

### Verify
- Per-file SHA-256 against the manifest. For v2 torrents, `pieces_root` also lets the engine isolate corruption to one file.
- Witness attestations checked where the encoder can be reproduced (§3).
- A periodic background re-verify reads a small daily slice of the archive at a low I/O priority, so every file is rechecked over a configurable cycle (default 90 days).

### Seed
Register verified torrents with the engine. Keep the active set within configured limits, ordered by score. A torrent seeds from whichever volume holds it; seeding is not tied to staging or archive.

### Migrate (staging → archive)
1. If both volumes are the same filesystem, `rename` and update the save path. Done.
2. Otherwise reserve space on archive, then copy file by file into `<archive>/.../<name>.partial/`. Record the byte offset per file in the job row, so a restart resumes mid-file.
3. `fsync` each file, re-hash the archive copy, and compare to the expected SHA-256.
4. Rename `.partial` into place, re-register the torrent at the archive path (§4), confirm the engine sees it complete, then delete the staging copy and release the staging reservation.
5. Any failure leaves the staging copy seeding and the job in `failed` with a reason. Nothing is deleted until the archive copy is verified and registered.

Copy throughput and memory are bounded: fixed-size buffers, one large file at a time per volume pair by default, configurable concurrency.

### Clean up
Candidates are ranked by lowest score. The cleaner never removes anything that is pinned, followed, `manual`, or above the protected-tier threshold, and never deletes a blob that another kept torrent still references. It prefers de-seeding to deleting, and deleting from staging (when an archive copy exists) to deleting from the archive. A hysteresis band (default 5% of budget) stops add/delete thrashing.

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
- **Strategies** are named weight presets: `endangered-first`, `user-first`, `balanced`. Weights are editable in settings and shown next to each item's score in the UI, so a user can see why something was kept or dropped.

## 8. Local API

JSON over HTTP under `/api/v1`, served by axum. The admin is authenticated by a session cookie; every state-changing request needs CSRF protection.

- `GET /catalog`, `GET /snapshots/{id}`, `GET /snapshots/{id}/tree?path=` (paged, for trees with many files)
- `POST /snapshots` (manual add: HF repo, magnet, torrent upload, local path or SHA-256)
- `PUT /snapshots/{id}/intent` (follow, pin, priority, file filter)
- `GET /plan`, `POST /plan/apply` (dry-run then apply)
- `GET /jobs`, `POST /jobs/{id}/retry|cancel`, `GET /events` (server-sent events for live progress)
- `GET /storage` (budgets, usage, reservations per volume), `POST /migrations`
- `GET /engine`, `GET /vpn`
- `GET /settings`, `PUT /settings`, `GET /audit`

### Client downloads
- `POST /downloads/tokens` creates an expiring token scoped to a snapshot and optional path prefix. Only a hash of the token is stored.
- `GET /dl/{token}/{path}` serves one file with `Range`, `ETag` and `Last-Modified`, so browsers and `curl -C -` can resume.
- `GET /dl/{token}/manifest.txt` lists every file URL in scope, for `aria2c -i` or `wget -i`. For multi-file trees this is the recommended path; a browser cannot resume a streamed archive.
- `GET /dl/{token}.zip` streams an uncompressed ZIP for small selections, with a size cap.
- Files are read with ranged I/O; nothing is buffered in memory. Downloads have their own bandwidth cap so they do not starve seeding.

## 9. CLI

`nunatak` talks to the local API, so it works the same in the container and remotely.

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
- With the VPN enabled, a kill switch is gluetun's job; Nunatak also refuses to start torrent and provider traffic while gluetun reports down, unless the user has chosen "run without VPN".
- NFS: run containers with a fixed UID/GID that matches the export's ownership. Hardlinks and renames need the staging and archive trees to be writable by that ID.

## 11. Needs testing on the server

None of this can be tested in a cloud session or CI:
- qBittorrent at 1000 seeding torrents: sync cost, memory, announce load.
- libtorrent disk I/O mode over NFS, mmap versus POSIX.
- Hardlink and rename behaviour on the real NFS exports, and whether staging and archive are one filesystem.
- Multi-TB migration throughput, resume after interruption, and verify time.
- gluetun port forwarding with the chosen VPN provider.
- Canonical-packed HTTP download passing an engine recheck against the OpenFace torrent.

## 12. Open questions

1. VM details: CPU architecture, NFS version, whether staging is local or NFS, VPN provider and port forwarding.
2. Pirate Face: confirm the endpoints above against its own documentation when it can be reached.
3. Whether to verify OpenFace attestations at all in the first release, given the encoder-matching work.
4. Whether `SPEC.md` should stay public.
