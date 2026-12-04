CREATE INDEX IF NOT EXISTS idx_pairs_unclaimed_sweep
    ON pairs (created_at)
    WHERE claimed_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_pairs_claimed_sweep
    ON pairs (last_seen_at)
    WHERE claimed_at IS NOT NULL;
