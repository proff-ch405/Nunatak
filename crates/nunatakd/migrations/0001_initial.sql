-- Initial schema. See docs/architecture.md, section 2.
--
-- Conventions:
-- * Tables are STRICT, so column types are enforced.
-- * Times are UTC text in RFC 3339 form with milliseconds, written by SQLite.
-- * Hashes are lowercase hex text.
-- * Booleans are INTEGER 0 or 1.

-- Providers: OpenFace, Hugging Face, Pirate Face and any added later.
CREATE TABLE provider (
    id            INTEGER PRIMARY KEY,
    kind          TEXT    NOT NULL,
    name          TEXT    NOT NULL UNIQUE,
    enabled       INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    config_json   TEXT    NOT NULL DEFAULT '{}',
    sync_token    TEXT,
    last_sync_at  TEXT
) STRICT;

-- Content, identified by SHA-256 and size.
CREATE TABLE blob (
    id      INTEGER PRIMARY KEY,
    sha256  TEXT    NOT NULL CHECK (length(sha256) = 64),
    size    INTEGER NOT NULL CHECK (size >= 0),
    UNIQUE (sha256, size)
) STRICT;
CREATE INDEX blob_size ON blob (size);

-- A repository at a commit. The revision is NULL when it is not known,
-- for example for a magnet added by hand.
CREATE TABLE snapshot (
    id             INTEGER PRIMARY KEY,
    repo_type      TEXT    NOT NULL CHECK (repo_type IN ('model', 'dataset')),
    repo_id        TEXT    NOT NULL,
    revision       TEXT,
    license        TEXT,
    total_size     INTEGER CHECK (total_size >= 0),
    first_seen_at  TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
) STRICT;
CREATE UNIQUE INDEX snapshot_identity ON snapshot (repo_type, repo_id, revision)
    WHERE revision IS NOT NULL;
CREATE INDEX snapshot_repo ON snapshot (repo_id);

-- The file tree of a snapshot. blob_id is NULL until the file's hash is known.
CREATE TABLE snapshot_file (
    snapshot_id  INTEGER NOT NULL REFERENCES snapshot (id) ON DELETE CASCADE,
    path         TEXT    NOT NULL,
    size         INTEGER NOT NULL CHECK (size >= 0),
    blob_id      INTEGER REFERENCES blob (id),
    format       TEXT,
    PRIMARY KEY (snapshot_id, path)
) STRICT;
CREATE INDEX snapshot_file_blob ON snapshot_file (blob_id);

-- One provider's view of a snapshot, refreshed on every catalog sync.
CREATE TABLE listing (
    id                  INTEGER PRIMARY KEY,
    provider_id         INTEGER NOT NULL REFERENCES provider (id),
    snapshot_id         INTEGER REFERENCES snapshot (id),
    external_id         TEXT    NOT NULL,
    tier                INTEGER,
    health              TEXT,
    seeders             INTEGER,
    leechers            INTEGER,
    verified_witnesses  INTEGER,
    security_status     TEXT,
    stale_count         INTEGER NOT NULL DEFAULT 0 CHECK (stale_count >= 0),
    raw_json            TEXT,
    updated_at          TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (provider_id, external_id)
) STRICT;
CREATE INDEX listing_snapshot ON listing (snapshot_id);

-- A torrent covering all or part of a snapshot.
CREATE TABLE torrent (
    id             INTEGER PRIMARY KEY,
    listing_id     INTEGER REFERENCES listing (id),
    infohash_v1    TEXT UNIQUE CHECK (infohash_v1 IS NULL OR length(infohash_v1) = 40),
    infohash_v2    TEXT UNIQUE CHECK (infohash_v2 IS NULL OR length(infohash_v2) = 64),
    name           TEXT,
    piece_length   INTEGER CHECK (piece_length > 0),
    metainfo       BLOB,
    magnet         TEXT,
    webseeds_json  TEXT,
    superseded_by  INTEGER REFERENCES torrent (id),
    CHECK (infohash_v1 IS NOT NULL OR infohash_v2 IS NOT NULL)
) STRICT;

-- Files inside a torrent, in the torrent's own order.
CREATE TABLE torrent_file (
    torrent_id   INTEGER NOT NULL REFERENCES torrent (id) ON DELETE CASCADE,
    file_index   INTEGER NOT NULL CHECK (file_index >= 0),
    path         TEXT    NOT NULL,
    size         INTEGER NOT NULL CHECK (size >= 0),
    blob_id      INTEGER REFERENCES blob (id),
    pieces_root  TEXT CHECK (pieces_root IS NULL OR length(pieces_root) = 64),
    PRIMARY KEY (torrent_id, file_index)
) STRICT;
CREATE INDEX torrent_file_blob ON torrent_file (blob_id);

-- Storage volumes. Rows are kept when a volume leaves the configuration
-- (active = 0), because replicas and history refer to them.
CREATE TABLE volume (
    id               INTEGER PRIMARY KEY,
    name             TEXT    NOT NULL UNIQUE,
    path             TEXT    NOT NULL,
    role_download    INTEGER NOT NULL CHECK (role_download IN (0, 1)),
    role_archive     INTEGER NOT NULL CHECK (role_archive IN (0, 1)),
    budget_bytes     INTEGER NOT NULL CHECK (budget_bytes > 0),
    active           INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0, 1)),
    used_bytes       INTEGER NOT NULL DEFAULT 0 CHECK (used_bytes >= 0),
    used_scanned_at  TEXT,
    write_bps        REAL,
    read_bps         REAL,
    CHECK (role_download = 1 OR role_archive = 1)
) STRICT;

-- A verified (or in-progress) copy of a blob at a path on a volume.
CREATE TABLE replica (
    id           INTEGER PRIMARY KEY,
    blob_id      INTEGER NOT NULL REFERENCES blob (id),
    volume_id    INTEGER NOT NULL REFERENCES volume (id),
    rel_path     TEXT    NOT NULL,
    state        TEXT    NOT NULL CHECK (state IN
                     ('pending', 'writing', 'present', 'verified', 'corrupt', 'deleting')),
    dev          INTEGER,
    ino          INTEGER,
    verified_at  TEXT,
    UNIQUE (volume_id, rel_path)
) STRICT;
CREATE INDEX replica_blob ON replica (blob_id);

-- Where the engine holds a torrent.
CREATE TABLE placement (
    torrent_id           INTEGER PRIMARY KEY REFERENCES torrent (id) ON DELETE CASCADE,
    volume_id            INTEGER NOT NULL REFERENCES volume (id),
    save_path            TEXT    NOT NULL,
    engine_state         TEXT,
    selected_files_json  TEXT
) STRICT;

-- Why the user wants a snapshot kept.
CREATE TABLE intent (
    id           INTEGER PRIMARY KEY,
    snapshot_id  INTEGER NOT NULL REFERENCES snapshot (id) ON DELETE CASCADE,
    kind         TEXT    NOT NULL CHECK (kind IN ('follow', 'pin', 'manual', 'tier')),
    file_filter  TEXT,
    priority     INTEGER NOT NULL DEFAULT 0,
    created_at   TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (snapshot_id, kind)
) STRICT;

-- Long-running work that survives restarts.
CREATE TABLE job (
    id             INTEGER PRIMARY KEY,
    kind           TEXT    NOT NULL,
    target_json    TEXT    NOT NULL DEFAULT '{}',
    state          TEXT    NOT NULL DEFAULT 'queued' CHECK (state IN
                       ('queued', 'running', 'succeeded', 'failed', 'cancelled')),
    progress_json  TEXT,
    attempts       INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    error          TEXT,
    created_at     TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at     TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
) STRICT;
CREATE INDEX job_state ON job (state);

-- Space set aside on a volume for work that is about to write data.
-- A job lowers its reservation as it writes, so written bytes are not
-- counted twice (once in used_bytes, once here).
CREATE TABLE reservation (
    id          INTEGER PRIMARY KEY,
    volume_id   INTEGER NOT NULL REFERENCES volume (id),
    bytes       INTEGER NOT NULL CHECK (bytes >= 0),
    reason      TEXT    NOT NULL,
    job_id      INTEGER REFERENCES job (id) ON DELETE CASCADE,
    created_at  TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    expires_at  TEXT
) STRICT;
CREATE INDEX reservation_volume ON reservation (volume_id);

-- Every executed (or dry-run) action and its reason.
CREATE TABLE audit_log (
    id           INTEGER PRIMARY KEY,
    at           TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    actor        TEXT    NOT NULL,
    action       TEXT    NOT NULL,
    target       TEXT,
    detail_json  TEXT,
    dry_run      INTEGER NOT NULL DEFAULT 0 CHECK (dry_run IN (0, 1))
) STRICT;

-- Expiring download links. Only a hash of each token is stored.
CREATE TABLE download_token (
    id          INTEGER PRIMARY KEY,
    token_hash  TEXT    NOT NULL UNIQUE,
    scope_json  TEXT    NOT NULL,
    created_at  TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    expires_at  TEXT    NOT NULL,
    revoked_at  TEXT
) STRICT;
