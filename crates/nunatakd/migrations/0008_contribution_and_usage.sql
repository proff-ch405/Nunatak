-- What Nunatak has given back, and how much each snapshot is used.

-- Payload bytes uploaded and downloaded for each torrent, added up across
-- engine restarts and re-adds. engine_* hold the engine's last report, so
-- only the growth since then is added.
ALTER TABLE torrent ADD COLUMN uploaded_bytes INTEGER NOT NULL DEFAULT 0;
ALTER TABLE torrent ADD COLUMN downloaded_bytes INTEGER NOT NULL DEFAULT 0;
ALTER TABLE torrent ADD COLUMN engine_uploaded INTEGER NOT NULL DEFAULT 0;
ALTER TABLE torrent ADD COLUMN engine_downloaded INTEGER NOT NULL DEFAULT 0;

-- How much a snapshot is used here: files served through download links,
-- and how often its page was opened. The planner's usage term reads it.
CREATE TABLE snapshot_usage (
    snapshot_id   INTEGER PRIMARY KEY REFERENCES snapshot (id) ON DELETE CASCADE,
    served_count  INTEGER NOT NULL DEFAULT 0,
    served_bytes  INTEGER NOT NULL DEFAULT 0,
    views         INTEGER NOT NULL DEFAULT 0,
    last_used_at  TEXT
) STRICT;
