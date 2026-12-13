# syntax=docker/dockerfile:1

# Base images are pinned by digest. Update the tag and digest together.
ARG NODE_IMAGE=node:22-trixie-slim@sha256:8aab0e10f343ab58893adc2250a47ec2bd1d3bf0d255e2d971a3045abbaea4e1
ARG RUST_IMAGE=rust:1.100.1-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd

# --- Web UI -----------------------------------------------------------------
FROM ${NODE_IMAGE} AS web
WORKDIR /src/web
COPY web/package.json web/package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci --no-audit --no-fund
COPY branding/ /src/branding/
COPY web/ ./
RUN npm run build

# --- Daemon -----------------------------------------------------------------
# rust-toolchain.toml is left out on purpose: the image tag already pins the
# same Rust version, and the file's rustfmt and clippy components are not
# needed to build. Keep the tag in step with rust-toolchain.toml.
FROM ${RUST_IMAGE} AS daemon
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p nunatakd \
    && install -D target/release/nunatakd /out/nunatakd \
    && install -d -o 65532 -g 65532 /out/data

# --- Runtime ----------------------------------------------------------------
FROM ${RUNTIME_IMAGE}
LABEL org.opencontainers.image.title="Nunatak" \
      org.opencontainers.image.description="Self-hosted archive manager for open-weight models and datasets" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.source="https://github.com/proff-ch405/nunatak"

COPY --from=daemon /out/nunatakd /usr/local/bin/nunatakd
COPY --from=web /src/web/dist /usr/share/nunatak/web
# Database and config. Mount a local volume here, not a network share.
COPY --from=daemon --chown=65532:65532 /out/data /var/lib/nunatak

ENV NUNATAK_BIND=0.0.0.0:8080 \
    NUNATAK_WEB_DIR=/usr/share/nunatak/web \
    NUNATAK_DATA_DIR=/var/lib/nunatak \
    RUST_LOG=info

# The distroless "nonroot" user (65532), named numerically so that
# runtimes can verify it is not root.
USER 65532:65532
EXPOSE 8080
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/nunatakd"]
