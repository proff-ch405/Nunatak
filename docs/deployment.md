# Deployment notes

Optional advice for common setups. Nunatak does not require any of these; it probes storage and measures throughput itself (see `architecture.md` §5). Items marked **[test]** have not yet been confirmed on real hardware.

## Volumes and mounts

- Hardlinks and atomic renames fail across mount points, even when both lead to the same filesystem. If you want zero-copy between two folders, mount their common parent into the container once (for example `/data`) and point both volumes at paths under it. This is the usual advice for Servarr apps too.
- If downloads and the archive are on different storage, put the download volume on storage that handles scattered writes well (an SSD, or a local disk). BitTorrent writes pieces in random order; spinning-disk RAID, especially over a network share, handles that much worse than large sequential copies.
- Run the container with a fixed UID and GID that owns every volume.

## Network storage (NFS)

- Use `hard` mounts. Soft mounts can turn a network blip into silent write errors.
- NFS 4.1 or 4.2, large `rsize`/`wsize`, and `nconnect` where supported generally help. **[test]**
- Keep Nunatak's database on local storage, never on a network share. SQLite locking is not reliable over NFS.

## ZFS

- `recordsize=1M` suits archive datasets: model files are large and written once.
- `compression=lz4` costs little; model weights barely compress and lz4 gives up early.
- Over NFS, `sync=standard` without a separate log device can slow writes to an HDD pool sharply. Nunatak reads every archive copy back before deleting the original, so `sync=disabled` on a dataset used only by Nunatak is a reasonable trade: a crash loses at most the last seconds of a copy, which the migration redoes. **[test]**

## Docker inside an LXC container (Proxmox and similar)

- An unprivileged LXC container cannot mount NFS itself. Mount the share on the host and bind-mount it into the container, then into Docker.
- Unprivileged containers shift user IDs (container 1000 is host 101000 by default). The share must allow the shifted ID, or the container needs a matching ID map.
- A VPN container needs `/dev/net/tun` passed through and `NET_ADMIN`. WireGuard needs its module loaded on the host kernel.

## BitTorrent port

- Peers reach the engine on `listen_port` (6881 by default), TCP and UDP. Publish both on the container, and forward the port on your router if you want incoming connections without a VPN. Without incoming connections Nunatak still downloads, but it reaches fewer peers and seeds less.
- Give the container time to stop: `stop_grace_period: 60s` in Compose. The engine saves resume data at shutdown so the next start does not recheck every torrent. Docker's default of 10 seconds can cut that short.

## VPN (gluetun)

- Put Nunatak in gluetun's network namespace and publish Nunatak's UI port on the gluetun service.
- To get a forwarded port, enable port forwarding in gluetun for providers that support it, and point Nunatak at gluetun's control server with `gluetun_url` in `[vpn]` (in the shared namespace that is `http://127.0.0.1:8000`). Nunatak checks it every minute and moves the engine's listen port when the forwarded port changes, without a restart. **[test]**
- gluetun requires authentication on its control server. Give it an API key (`docker run --rm qmcgaw/gluetun genkey` makes one) for at least `GET /v1/vpn/status` and `GET /v1/portforward`, and pass the same key to Nunatak as `GLUETUN_API_KEY`. `GLUETUN_USERNAME` and `GLUETUN_PASSWORD` work for basic authentication instead. Keep these in an env file that is not committed.
- `/api/v1/vpn` shows what Nunatak last read. Without `gluetun_url` it reports `configured: false`, and traffic goes out however the container's network sends it.
- If replies to your LAN or private network are blocked, list those ranges in `FIREWALL_OUTBOUND_SUBNETS`.

## macOS with Docker Desktop

Docker Desktop runs Linux containers in a small virtual machine, so Nunatak runs on a Mac as it does on a Linux server. It suits trying Nunatak out and a modest library. A Mac that sleeps, or a laptop's disk, is a poor home for a large archive that should seed all the time.

- The published image has Intel (`amd64`) and ARM (`arm64`) builds; Docker picks the one for your Mac. Building it yourself with `docker compose build` also gives a native build.
- Folders mounted from macOS pass through Docker Desktop's file sharing. It is slower than a disk inside the virtual machine, but hardlinks and renames work between folders under one mount, so zero-copy migration still applies. **[test]**
- An external drive under `/Volumes` must be listed in Docker Desktop's settings (Resources, File sharing) before a container can see it.
- Nunatak's database is in the `config` folder next to the Compose file. If the log ever shows `database is locked` or `disk I/O error` there, keep the database in a Docker volume instead: replace `./config:/var/lib/nunatak` with a named volume such as `nunatak-data:/var/lib/nunatak` (declared under a top-level `volumes:` key), and put the config file into it with `docker compose cp`. **[test]**
- Docker Desktop caps the memory and CPUs containers may use (Settings, Resources). The defaults are enough for a few hundred torrents. **[test]**
- Incoming peer connections need port 6881 (TCP and UDP) forwarded on your router to the Mac, and allowed by the macOS firewall if it is on. UPnP and NAT-PMP from inside Docker Desktop's virtual machine cannot reach your router. Without incoming connections Nunatak still downloads; it reaches fewer peers.
- Transfers stop while the Mac sleeps. To keep seeding, stop the Mac sleeping while on power: on a laptop, System Settings, Battery, Options; on a desktop, System Settings, Energy.
- gluetun works on Docker Desktop: it needs `/dev/net/tun` and `NET_ADMIN`, which the Compose file already gives it. **[test]**

## Reaching the UI from elsewhere

- Prefer a private network (a tailnet or other VPN into your LAN) or a reverse proxy with TLS to exposing a port to the internet.
- Behind a reverse proxy with TLS, set `NUNATAK_COOKIE_SECURE=true` so the login cookie is only sent over HTTPS.
- Download links are capability URLs. Anyone with a link can download until it expires, so share them only over channels you trust.
