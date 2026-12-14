-- Repositories the admin follows. Every revision of a followed repository
-- counts as followed, so clean-up keeps it. With auto_fetch, the planner
-- downloads the newest revision when a provider lists it.
CREATE TABLE follow (
    repo_type   TEXT    NOT NULL CHECK (repo_type IN ('model', 'dataset')),
    repo_id     TEXT    NOT NULL,
    auto_fetch  INTEGER NOT NULL DEFAULT 0 CHECK (auto_fetch IN (0, 1)),
    created_at  TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (repo_type, repo_id)
) STRICT;

-- Settings changed in the web UI. Each replaces its section of the config
-- file until it is reset.
CREATE TABLE setting (
    key         TEXT PRIMARY KEY,
    value_json  TEXT NOT NULL,
    updated_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
) STRICT;
