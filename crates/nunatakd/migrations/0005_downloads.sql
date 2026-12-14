-- Where each torrent file sits under the placement's save path, as the
-- engine laid it out. Client downloads serve files from here.
ALTER TABLE torrent_file ADD COLUMN disk_path TEXT;
