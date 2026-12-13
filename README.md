<picture>
  <source media="(prefers-color-scheme: dark)" srcset="branding/svg/lockup-horizontal-reversed.svg">
  <img alt="Nunatak" src="branding/svg/lockup-horizontal.svg" width="360">
</picture>

*A seed vault for open intelligence.*

Nunatak is a self-hosted archive manager for open-weight AI models and datasets. It is designed to keep a library within a storage budget, prioritize what is most at risk, seed it across multiple networks from one copy on disk, and let people on your network download what they need through a web interface.

## Status

Early design. There is no working software yet.

## Planned

- A Rust daemon with a web interface, deployed with Docker Compose
- Provider adapters for OpenFace and Pirate Face, with room for others
- Downloads over BitTorrent, WebSeeds and HTTP(S), verified by SHA-256
- Fast staging storage, with verified migration to a bulk archive over NFS
- Optional VPN routing through gluetun

See [SPEC.md](SPEC.md) for the full specification and [branding/](branding/README.md) for the brand kit.

## License

[MIT](LICENSE). Archived models and datasets keep their own licenses.
