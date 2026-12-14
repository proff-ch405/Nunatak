-- Fields needed to download, verify and seed torrents.

-- The torrent a job works on. At most one queued or running job of a kind
-- per torrent, so the same torrent is never fetched twice at once.
ALTER TABLE job ADD COLUMN torrent_id INTEGER REFERENCES torrent (id);
CREATE UNIQUE INDEX job_active_torrent ON job (kind, torrent_id)
    WHERE state IN ('queued', 'running') AND torrent_id IS NOT NULL;

-- The name the engine gave the torrent when it was added.
ALTER TABLE placement ADD COLUMN engine_name TEXT;
