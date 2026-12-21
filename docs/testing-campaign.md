# Testing campaign

What CI cannot check, to run on a real server before relying on Nunatak. Unit and integration tests in CI use mocks, small fixtures and two engines on one machine; everything below needs real storage, real networks or live providers.

Work top to bottom: each stage builds on the one before. For each item, write down **pass**, **fail** (with the log lines and what you saw) or **skipped** (and why). Keep notes free of hostnames, IP addresses, paths and keys from your deployment if they are going into the public repository.

Useful while testing:

- `docker compose logs -f nunatak` follows the daemon's log.
- `nunatak status`, `nunatak jobs --watch` and `nunatak torrents` from a shell in the container.
- The Overview, Jobs and Audit pages in the web UI.

## 0. Before you start

- [ ] Pull the image: `docker pull ghcr.io/proff-ch405/nunatak:main` (or build with `docker compose build`). If the pull is refused, the package is private: make it public in the repository's package settings, or `docker login ghcr.io` on the server.
- [ ] Copy `deploy/env.example` to `.env` and `deploy/nunatak.example.toml` to your config, and fill them in. Keep both out of git.
- [ ] Start with **one small volume** and **no VPN** (`compose.novpn.yaml`). Add the rest later.
- [ ] **On a Mac with Docker Desktop:** read the macOS section of `docs/deployment.md` first. Stages 1 to 8 and 10 to 13 can run there, with small budgets. Stage 9 (scale) and anything on NFS belong on the server. Check `docker image inspect -f '{{.Architecture}}' ghcr.io/proff-ch405/nunatak:main` says `arm64` on Apple Silicon.

## 1. First start

- [ ] The daemon starts and logs a one-time setup code. The web UI asks for it, and a password can be set.
- [ ] Logging out and in works. Five wrong passwords slow further attempts.
- [ ] Overview shows each volume with its budget, the probe results (hardlink, rename), the engine as running and each provider's last sync.
- [ ] Brand fonts load with the browser's network tab showing no request to Google.
- [ ] Dark mode: switch the OS to dark and check every page is readable.

## 2. Catalogs (live providers)

- [ ] **OpenFace:** the catalog syncs within a few minutes of start-up. Its size on the Overview roughly matches the live catalog. A second sync an hour later is quick.
- [ ] **Pirate Face feed:** the RSS feed syncs and listings show sizes and seeder counts.
- [ ] **Pirate Face index:** the `pirateface/magnet-index` torrent downloads into the data directory and keeps seeding; index-only listings appear. Restart the container: the index is not downloaded again.
- [ ] **Catalog page:** search, every filter (type, tier, health, format, size) and every sort order give sensible results. Paging works on large result sets.
- [ ] **Add box:** paste a Hugging Face URL, a magnet, an info hash and a SHA-256. Each finds the right item or says plainly that nothing matched.

## 3. One small download, start to finish

Pick an OpenFace model of a few GB with several seeders.

- [ ] Download from the catalog. The job reserves space, the torrent appears, progress moves.
- [ ] When it completes every file is hashed and the job ends with all files verified. The torrent seeds.
- [ ] Download links: make one for the torrent and fetch a file with a browser, then with `curl -C -` interrupted half way. The resumed file's SHA-256 matches.
- [ ] Fetch the `manifest.txt` with `aria2c -i` and the ZIP (for a selection under 4 GB). Both match.
- [ ] Overview's Contribution card shows the upload growing over a day of seeding, and the download count went up by one.
- [ ] Restart the container. The torrent is seeding again without a full recheck, and the upload total did not drop.

## 4. Selective download

- [ ] On a model with many quantisations, tick one file (or add a pattern such as `*Q4_K_M*`) and download. Only that file is fetched, reserved and verified.
- [ ] Download a second file of the same model later. Both end up in one torrent, both verified.

## 5. HTTP fallback (Hugging Face)

- [ ] Find a listing with no seeders (OpenFace endangered with 0 seeders). Set `stall_minutes = 5` for the test. After the stall the job switches to HTTPS, fetches from Hugging Face at the pinned commit, verifies, and seeds.
- [ ] Interrupt the container part way through a large file. On restart the fetch resumes from where it stopped.
- [ ] A gated repository without `HF_TOKEN` fails with a message saying so. With a token whose account accepted the terms, it works.
- [ ] Rate limits: start several fallback jobs at once. No more than `downloads_per_host` (default 4) fetch at the same time. If Hugging Face answers 429, the log shows the jobs waiting and then resuming.

## 6. Add from Hugging Face and imports

- [ ] `nunatak add <hf-repo> --hf`: the files download, a torrent is made, and it seeds. The torrent's info hashes are stable if you repeat it on a copy.
- [ ] **Canonical packing:** for a repository OpenFace also lists, check whether the torrent Nunatak makes has the same v2 info hash as OpenFace's. (It is expected to differ unless the layout matches OpenFace's canonical packing; note what you find.)
- [ ] Import a `.torrent` file from the Catalog page. Import an unknown magnet. Import a folder already on a volume: its files are hardlinked, not copied (check free space before and after), and the originals stay.

## 7. Two volumes: migration and backpressure

Add a second volume: one download-only, one archive-only.

- [ ] **Same filesystem** (two folders under one mount): a finished download migrates by hardlink. Free space does not change. The job says zero-copy.
- [ ] **Different filesystems** (for example local SSD to NFS): the copy runs, is read back, and the download copy is deleted only after the engine seeds from the archive. Note the throughput shown on the Moving card.
- [ ] Stop the container half way through a large copy. On restart the copy resumes from the partial file.
- [ ] Two migrations at once to the same archive run one file at a time (`copies_per_pair = 1`). Try 2 and see if the total rate improves on your storage.
- [ ] Fill the download volume past `high_water_percent`. New downloads wait, the engine's download rate drops to about the archive's write rate, and Overview says so. It resumes below `low_water_percent`.
- [ ] `nunatak migrate` and `nunatak verify` from the CLI queue the jobs they say.

## 8. Rolling migration (a model larger than the download volume)

The riskiest feature: it relies on how libtorrent moves single files across filesystems.

- [ ] Set the download volume's budget well below a model's size. Download it. Files arrive in batches, move to the archive one by one, and the download volume never passes its high-water mark.
- [ ] Watch with `ls` on both volumes while it runs: each moved file exists only on the archive afterwards, and the engine still reports it complete.
- [ ] When it finishes, the torrent's save path is the archive folder and a forced recheck (`nunatak engine rebuild`, or a restart) finds every piece.
- [ ] Repeat with the archive on NFS. Note any errors from the engine about moving files.
- [ ] If any of this fails, set `rolling = false` and note what happened. Such torrents then download straight onto the archive.

## 9. Scale

- [ ] Let the planner run in dry-run mode for a day. Does its plan look sensible? Set `mode = "on"` with a small budget.
- [ ] Grow towards 1000 seeding torrents. Record the engine's memory and CPU, the daemon's memory, and how long a container restart takes until everything seeds again.
- [ ] Set `max_active_seeds` low (for example 50) from the Settings page. The number of active torrents follows within five minutes, without a restart. Set it back to 0: everything resumes.
- [ ] Change the upload and download limits on the Settings page. The engine follows within seconds.
- [ ] Background re-verify: after a few days the Audit log shows slices checked. Corrupt a file on purpose (change one byte of a copy you can lose): the next pass marks it corrupt and the engine repairs it.
- [ ] A multi-TB migration between volumes: throughput, total time, and the verify time afterwards.

## 10. VPN (gluetun)

Switch to `compose.yaml` with your VPN provider's settings.

- [ ] Nunatak's traffic leaves through the VPN (check the external IP from inside the container).
- [ ] With port forwarding, Overview shows the forwarded port and the engine listens on it. When gluetun changes the port (reconnect it), the engine follows without a restart.
- [ ] Stop the VPN: Overview shows the hold, torrents pause, no HTTPS fallback starts. Start it again: everything resumes.
- [ ] Incoming peers connect (the torrent page shows peers that are not from your own connections).

## 11. Pirate Face key (optional)

Set `PIRATEFACE_KEY` in `.env`.

- [ ] `/api/v1/pirateface/account` reports that a key is set. The key itself appears nowhere: not in the UI, the log, the audit log or that reply.
- [ ] **Seeding tracker:** within ten minutes every held Pirate Face torrent lists the account's tracker (on its tracker list in the engine). Your points on Pirate Face go up after a day of seeding. The tracker URL appears nowhere in the log.
- [ ] **Licence terms:** find a model whose licence needs acceptance. Downloading it shows the terms panel with a link to the model's page. Download is impossible until the box is ticked. After accepting, it downloads and the Audit log records the acceptance.
- [ ] Note the exact error Pirate Face returned before acceptance (from the log). The UI guesses the licence list; if Pirate Face names the licence, this can be made simpler.
- [ ] Remove the key and restart: everything still works except the two features above, and the terms panel says a key is needed.

## 12. OpenFace seeding reports (optional)

Set `heartbeat = true` under `[openface]`.

- [ ] Within five minutes the log shows a report accepted with a number of matched entries equal to the OpenFace torrents held.
- [ ] Seeder counts on OpenFace's site for those models go up by one.
- [ ] The peer ID stays the same across restarts.
- [ ] Turn the VPN off with the hold on: no report is sent until it is back.

## 13. Clients

- [ ] From a MacBook on the LAN: browse, make a link, download a large file in Safari and in a terminal; open a ZIP with Archive Utility.
- [ ] Behind a reverse proxy with TLS and `NUNATAK_COOKIE_SECURE=true`: login works and download links use the public address.
- [ ] Phone-sized screen: every page is usable.

## After the campaign

Open an issue per failure with the log lines (with private details removed). Note anything that worked but was confusing: wording and defaults are cheap to change.
