-- Selective downloads and rolling migration.

-- Whether a file of a held torrent was chosen for download. Files left out
-- of a selection are never written, served, moved or counted.
ALTER TABLE torrent_file ADD COLUMN wanted INTEGER NOT NULL DEFAULT 1 CHECK (wanted IN (0, 1));

-- Where a file is in a rolling migration (a torrent larger than the
-- download volume, fetched a few files at a time and moved to the archive
-- one by one). NULL outside one.
ALTER TABLE torrent_file ADD COLUMN roll TEXT
    CHECK (roll IS NULL OR roll IN ('pending', 'active', 'moving', 'done'));

-- File patterns for a followed repository's automatic downloads: a JSON
-- array such as ["*Q4_K_M*", "config.json"]. NULL means every file.
ALTER TABLE follow ADD COLUMN file_filter TEXT;
