# Nunatak

**Open-source server-side AI model archive manager**

## Goal

Build a server-side daemon + modern web UI that unifies OpenFace, Pirate Face, and future providers. It maintains a library of open-weight models and datasets under a configurable storage budget, prioritizes according to OpenFace tier lists and user preferences, performs zero-copy cross-seeding across providers, automatically cleans obsolete models, and lets users manually add or follow models that are not on any tier list.

The system must be efficient enough to handle ~1000 concurrent seeding torrents and very large (~2 TB) models/datasets with complex file structures. Local users (e.g., on a MacBook) interact primarily through the web interface and expect to download selected models or files to their own machines.

## Deployment context

The application runs on a VM. Primary storage lives on a separate TrueNAS machine and is accessed over NFS (similar to a typical Plex/Servarr setup). All file operations must work cleanly over NFS.

## Tech stack constraints

- Core written in **Rust** wherever possible (daemon, provider adapters, catalog sync, prioritization engine, cleanup, verification, seeding orchestration, local API, torrent management, large-file handling, storage migration).
- Prefer established Rust crates: `tokio` for async, `axum` for the local HTTP API, `sqlx` + SQLite for metadata, `serde` for data. For BitTorrent, use a performant pure-Rust client or tightly integrate with an efficient external client; design for low overhead with large numbers of torrents and multi-terabyte payloads.
- Frontend is a modern web UI (React, Svelte, Solid, or similar) talking to the Rust backend. Emphasize clean, contemporary design: responsive, accessible, dark-mode friendly, low visual noise, fast interactions, and polished component quality. Avoid dated or heavy admin-template aesthetics.
- Docker-first packaging with a recommended Compose stack. Primary deployment is a server (Linux); clients access via browser.

## Key capabilities

### 1. Provider adapters

Pluggable Rust traits/interfaces:

- **OpenFace**: catalog snapshot / API consumption, tiers (Tier-0, Endangered, Vulnerable, Immortal), health, manifests, and integration with its cross-seed / seeder capabilities.
- **Pirate Face**: search, magnets, checksum verification against upstream.
- Extensible for future providers.
- Unified model identity based on SHA-256 of weight files + upstream repo/commit.

### 2. Cross-posting / cross-seeding

- Detect matching weights across local caches and providers by exact SHA-256 (with size pre-filter).
- Zero-copy registration so one on-disk copy can seed multiple networks (hardlinks/reflinks or equivalent registration).
- When adding or following a model, optionally ensure it is cross-posted (seeded or submitted) to supported providers.
- Prefer existing local copies; fall back to the healthiest available source.

### 3. Tier-driven prioritization

- Ingest and refresh OpenFace tier/health data.
- Scoring that weights OpenFace endangered/Tier-0 status highly, then user follows/pins, then usage signals, then size/utility.
- Configurable strategies (endangered-first, user-priority hybrid, etc.) that rebalance within the storage budget.

### 4. Storage cleanup

- Enforce a hard storage budget (across both staging and archive locations).
- Automatically remove or de-seed obsolete, superseded, low-priority, or inactive models while protecting pinned, followed, and high-tier items the user wants to keep.
- Dry-run mode, audit log, and manual override.

### 5. Two-tier storage with staging → archive migration

- Explicit support for downloading to a fast staging location (e.g., SSD) and then moving the completed, verified model to a slower bulk archive location (e.g., HDD ZFS RAID on TrueNAS).
- Configurable staging path and archive path. Both may be NFS mounts.
- After successful verification, automatically (or on schedule/manual trigger) migrate the model from staging to archive.
- Prefer atomic rename when on the same filesystem; otherwise perform efficient copy + verify + delete (with progress, resume, and integrity checks) suitable for large multi-TB transfers over NFS.
- Seeding can continue from either location; update torrent/seed registrations after migration.
- UI and API visibility into staging vs archive status, migration progress, and any failures.
- Cleanup policies must respect both locations and avoid thrashing large files across the network.

### 6. Modern web UI (server + client download focus)

- Dashboard (storage vs budget for both tiers, seeding status, contribution overview, health summary, active torrent count, large-model status, migration queue).
- Unified catalog browser with search and filters (provider, tier, health, format, license, size).
- Model detail views with sources, verification status, seeder counts, local presence (staging/archive), file tree for complex structures, and cross-seed opportunities.
- Follow / pin / priority / cleanup-policy controls.
- Manual add flow (HF repo, magnet, local path, or SHA-256).
- Seeding queue, background jobs, migration status, and logs.
- Settings for providers, budgets, strategies, intervals, VPN status, and storage paths.
- **Client downloads**: Authenticated or token-based download of full models, selected files/quants, or directory trees from the web UI. Support resume, progress, and selective downloads so a MacBook user does not have to pull an entire 2 TB archive. Range requests, streaming, and browser-friendly packaging (or clear multi-file guidance) are required.
- Contemporary, responsive design with good information hierarchy and low cognitive load.

### 7. Manual additions & following

- Add any model not on a tier list.
- Follow models (or families) so new versions/important quants are preferred or auto-pulled (configurable), the model is protected from cleanup, and cross-seeding is maintained.

### 8. Efficient multi-torrent seeding

- Design and implement for sustained operation with ~1000 concurrent seeding torrents.
- Minimize memory and CPU overhead per torrent; use efficient data structures, connection management, and piece handling.
- Support polite upload caps, prioritization of which torrents are active, and graceful handling of large swarm counts.
- Background rebalancing and health checks must not degrade with scale.
- Seeding must work correctly whether the data is still on staging or has been moved to the archive location.

### 9. HTTP/HTTPS downloads

- Full support for downloading model weights and metadata over plain HTTP and HTTPS (in addition to BitTorrent / WebSeeds).
- Prefer verified sources; fall back cleanly between P2P, WebSeeds, and direct HTTP/HTTPS.
- Respect rate limits and support resume.
- Efficient handling of multi-gigabyte and multi-terabyte transfers (streaming, chunking, parallel pieces where beneficial).
- Downloads land on the staging location by default.

### 10. Large models and complex file structures (~2 TB)

- Optimize for very large models and datasets (up to ~2 TB and beyond) with potentially complex file trees (many files, nested directories, mixed formats such as GGUF quants, safetensors shards, datasets).
- Support selective download/seeding of individual files or prefixes rather than always requiring the full archive.
- Efficient on-disk layout, sparse handling where appropriate, and fast file-tree browsing in the UI.
- Streaming verification and progressive availability so partial downloads remain usable where possible.
- Migration of multi-TB trees over NFS must be reliable, resumable, and verifiable.

### 11. Censorship resistance & VPN integration

- Anticipate network restrictions. Integrate tightly with **gluetun** as a first-class part of the recommended Docker Compose stack so all outbound traffic (torrent, HTTP/HTTPS, provider APIs) can be routed through a VPN.
- Provide clear configuration for gluetun (or equivalent) alongside the Nunatak container.
- Support operation both with and without the VPN; surface VPN status in the UI and logs.
- Graceful degradation if the VPN is down or misconfigured.

## Non-functional requirements

- MIT license.
- Server-first deployment on a VM with remote NFS storage; privacy-respecting; no required external accounts or telemetry.
- Efficient at scale: background processing, zero-copy preference where possible, low idle resource use, designed for ~1000 torrents and multi-TB payloads over NFS.
- Verifiable: SHA-256 (and provider-specific witness/checksum) checks on pulls, after migration, and periodically.
- Resilient: failover across mirrors, offline operation with local catalog snapshots, graceful degradation when providers, the VPN, or NFS are unreachable.
- Extensible without core changes for new providers.
- Docker Compose example that includes gluetun for censorship resistance and documents expected NFS mounts.
- Web UI enables straightforward client-side downloads (including selective) to machines such as a MacBook.
- Two-tier storage (staging SSD → archive HDD) is a first-class, reliable workflow.

## Deliverables

- Architecture overview and data model (Rust-centric, efficiency-focused, large-file and two-tier storage aware).
- Provider adapter trait definitions.
- Priority scoring and cleanup policy specification.
- Core daemon behavior (catalog sync, pull over HTTP/HTTPS + P2P to staging, seed registration, rebalance at scale, large-file handling, staging-to-archive migration).
- Local API surface (including authenticated or tokenized download endpoints with range/resume support, and migration controls).
- Web UI page/flow outline and design direction (including client download flows, file-tree views, and migration status).
- CLI surface for key operations.
- Docker Compose example with gluetun integration and NFS considerations.
- Configuration examples and recommended storage layout for multi-TB models (staging vs archive paths).
- Security/privacy notes, including VPN, NFS, and client-download considerations.

## Design focus

Focus on elegance, zero-copy efficiency at the scale of ~1000 seeding torrents and ~2 TB models with complex structures, reliable staging-to-archive migration over NFS, a genuinely modern interface that supports browser-based client downloads, seamless multi-provider experience, reliable HTTP/HTTPS fallback, and censorship-resistant server operation via gluetun.
