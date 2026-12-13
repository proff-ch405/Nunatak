# Nunatak

Self-hosted archive manager for open-weight models and datasets: a Rust daemon plus a web UI. `SPEC.md` is the source of truth for scope. Read it before planning work. `docs/architecture.md` is the proposed design (draft, under review).

## Development workflow

- Code is written in cloud sessions and reaches `main` through pull requests.
- Unit and integration tests must run without live providers, a VPN or NFS. Use mocks and small fixtures.
- BitTorrent, gluetun, NFS and scale testing happen on the project's Linux server, not in cloud sessions or CI. Say plainly when something still needs testing there.
- The deployment target is Linux in Docker. Keep the design general: no hardware, storage layout or VPN is required. Platform advice goes in `docs/deployment.md`.
- This repository is public. Never commit credentials, hostnames, IP addresses, NFS paths or VPN details from a real deployment.

## Design decisions

Items 1 to 5 are confirmed by the maintainer. Design so they can change, and flag anything that depends heavily on one.

1. **Torrent engine:** libtorrent 2.x embedded in a helper process (`nunatak-engine`) behind a Rust trait, with Nunatak's own UI as the only UI. A pure-Rust engine may replace it later. OpenFace uses hybrid v1+v2 torrents with WebSeeds. As of December 2026, `librqbit` does not list BEP 52 or BEP 19 support; pull requests for both are open.
2. **Storage:** one or more volumes, each with a hard budget and a role (download, archive, or both). Space is reserved before a migration; a cross-filesystem move needs room for both copies until verification finishes. Behaviour comes from probes and measured throughput, not from assumptions about one deployment.
3. **Zero-copy:** guaranteed only within one filesystem. Hardlinks cannot span filesystems or mount points.
4. **Users:** one admin, plus expiring download tokens.
5. **Hugging Face:** a provider in its own right, used for manual adds and HTTP fallback.

## Provider facts (checked 2026-12-13)

**OpenFace** (https://github.com/openface-ai/openface)
- Public read API and an ETag-cached catalog at `/api/v1/snapshot/catalog.jsonl`.
- Manifests pin the upstream commit, list per-file SHA-256 and carry Ed25519 attestations.
- Tier (0, 1, 2) and health are separate fields. Health follows seeder count: endangered 0-2, vulnerable 3-9, immortal 10 or more.
- Very large datasets are split into parts: several entries share `repo@revision`, each with its own torrent and a `subset`. A few curated entries are placeholders (revision `main`, no files).
- About 94% of the catalog is endangered, so that label alone is a weak ranking signal. Use seeder count and tier too.

**Pirate Face** (https://pirateface.co/skill.md)
- `robots.txt` disallows `/api` for crawlers, but `skill.md` and `heartbeat.md` document the API for agents and tools. Follow its cadence (the RSS feed every 6 hours), cache, and back off.
- The full catalog is published as a torrent, `pirateface/magnet-index` (weekly shards of magnets). Use it instead of crawling.
- Its WebSeeds redirect to Hugging Face links that expire after an hour; fetch from Hugging Face directly instead.
- Downloads need no account. Submitting, and seeding through its `pf` tool, need a key, so those features must be optional.
- Some licenses require accepting terms before a magnet is released. Only the user can accept them, never the daemon on its own.

## Brand and UI

- Follow `branding/README.md`. Use logo files as they are and take values from `branding/tokens/`.
- The folder is `branding/`; the `brand/` paths in that README's GitHub header snippet are out of date.
- Self-host Archivo and Inter. Do not load them from Google Fonts.
- Lichen is an accent only and is too low in contrast for small text on Glacier.
- The kit has no dark-mode surface or border tokens and no status colors. Propose additions for review before using them.
- Copy is plain and serious: no hype, no exclamation marks.
