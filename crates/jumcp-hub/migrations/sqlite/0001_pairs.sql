CREATE TABLE IF NOT EXISTS pairs (
    pair_id TEXT PRIMARY KEY NOT NULL,
    runner_token_hash BLOB NOT NULL,
    mcp_token_hash BLOB NOT NULL,
    label TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    claimed_at INTEGER,
    last_seen_at INTEGER NOT NULL,
    revoked_at INTEGER
);

CREATE INDEX IF NOT EXISTS idx_pairs_unclaimed_created
    ON pairs (created_at)
    WHERE claimed_at IS NULL AND revoked_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_pairs_last_seen
    ON pairs (last_seen_at)
    WHERE revoked_at IS NULL;
