-- Where each torrent file sits under the placement's save path, as the
-- engine laid it out. Client downloads serve files from here.
ALTER TABLE torrent_file ADD COLUMN disk_path TEXT;

-- Torrents Nunatak keeps for its own use, such as Pirate Face's catalog
-- index. They are not catalog downloads, so they have no placement.
CREATE TABLE system_torrent (
    purpose     TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    magnet      TEXT NOT NULL,
    save_path   TEXT NOT NULL,
    build       TEXT,
    updated_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
) STRICT;
