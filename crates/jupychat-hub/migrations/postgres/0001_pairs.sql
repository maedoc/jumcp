CREATE TABLE IF NOT EXISTS pairs (
    pair_id TEXT PRIMARY KEY NOT NULL,
    runner_token_hash BYTEA NOT NULL,
    mcp_token_hash BYTEA NOT NULL,
    label TEXT NOT NULL DEFAULT '',
    created_at BIGINT NOT NULL,
    claimed_at BIGINT,
    last_seen_at BIGINT NOT NULL,
    revoked_at BIGINT
);

CREATE INDEX IF NOT EXISTS idx_pairs_unclaimed_created
    ON pairs (created_at)
    WHERE claimed_at IS NULL AND revoked_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_pairs_last_seen
    ON pairs (last_seen_at)
    WHERE revoked_at IS NULL;
