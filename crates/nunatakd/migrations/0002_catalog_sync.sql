-- Fields needed by catalog sync.

-- Sync status per provider.
ALTER TABLE provider ADD COLUMN last_attempt_at TEXT;
ALTER TABLE provider ADD COLUMN last_error TEXT;
-- Incremented by every full sync. A listing seen in that sync records the
-- number; listings with an older number were missing from it.
ALTER TABLE provider ADD COLUMN sync_generation INTEGER NOT NULL DEFAULT 0;

-- A listing can cover part of a snapshot (OpenFace splits large datasets
-- into parts). size_bytes and file_count describe the listing, not the
-- whole snapshot.
ALTER TABLE listing ADD COLUMN subset TEXT;
ALTER TABLE listing ADD COLUMN size_bytes INTEGER CHECK (size_bytes >= 0);
ALTER TABLE listing ADD COLUMN file_count INTEGER CHECK (file_count >= 0);
-- 0 while the provider lists an item it cannot serve yet (no file list or
-- no torrent).
ALTER TABLE listing ADD COLUMN ready INTEGER NOT NULL DEFAULT 1 CHECK (ready IN (0, 1));
-- Lowest seeder count across the listing's slices, where the provider reports it.
ALTER TABLE listing ADD COLUMN slice_min_seeders INTEGER;
-- The provider's own last-changed time, used to skip unchanged file lists.
ALTER TABLE listing ADD COLUMN provider_updated_at TEXT;
ALTER TABLE listing ADD COLUMN seen_generation INTEGER NOT NULL DEFAULT 0;

CREATE INDEX listing_provider_seen ON listing (provider_id, seen_generation);
