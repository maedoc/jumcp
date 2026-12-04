use async_trait::async_trait;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};

use super::{DbPairStore, PairRecord};

pub struct PostgresPairStore {
    pool: PgPool,
}

impl PostgresPairStore {
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        let pool = PgPoolOptions::new().max_connections(16).connect(url).await?;
        sqlx::migrate!("migrations/postgres").run(&pool).await?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl DbPairStore for PostgresPairStore {
    async fn create(&self, rec: &PairRecord) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "INSERT INTO pairs
             (pair_id, runner_token_hash, mcp_token_hash, label, created_at, claimed_at, last_seen_at, revoked_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (pair_id) DO NOTHING",
        )
        .bind(&rec.pair_id)
        .bind(&rec.runner_token_hash)
        .bind(&rec.mcp_token_hash)
        .bind(&rec.label)
        .bind(rec.created_at)
        .bind(rec.claimed_at)
        .bind(rec.last_seen_at)
        .bind(rec.revoked_at)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    async fn get(&self, pair_id: &str) -> anyhow::Result<Option<PairRecord>> {
        let row = sqlx::query(
            "SELECT pair_id, runner_token_hash, mcp_token_hash, label, created_at, claimed_at, last_seen_at, revoked_at, egress_bytes
             FROM pairs WHERE pair_id = $1",
        )
        .bind(pair_id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| PairRecord {
            pair_id: r.get("pair_id"),
            runner_token_hash: r.get("runner_token_hash"),
            mcp_token_hash: r.get("mcp_token_hash"),
            label: r.get("label"),
            created_at: r.get("created_at"),
            claimed_at: r.get("claimed_at"),
            last_seen_at: r.get("last_seen_at"),
            revoked_at: r.get("revoked_at"),
            egress_bytes: r.get::<i64, _>("egress_bytes").max(0) as u64,
        }))
    }

    async fn mark_claimed(&self, pair_id: &str, now_ms: i64) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE pairs SET claimed_at = COALESCE(claimed_at, $1), last_seen_at = $1 WHERE pair_id = $2",
        )
        .bind(now_ms)
        .bind(pair_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn touch_last_seen(&self, pair_id: &str, now_ms: i64) -> anyhow::Result<()> {
        sqlx::query("UPDATE pairs SET last_seen_at = $1 WHERE pair_id = $2")
            .bind(now_ms)
            .bind(pair_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn revoke(&self, pair_id: &str, now_ms: i64) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "UPDATE pairs SET revoked_at = COALESCE(revoked_at, $1) WHERE pair_id = $2 AND revoked_at IS NULL",
        )
        .bind(now_ms)
        .bind(pair_id)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn rotate_mcp_token(
        &self,
        pair_id: &str,
        new_mcp_hash: &[u8],
        now_ms: i64,
    ) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "UPDATE pairs SET mcp_token_hash = $1, last_seen_at = $2 WHERE pair_id = $3 AND revoked_at IS NULL",
        )
        .bind(new_mcp_hash)
        .bind(now_ms)
        .bind(pair_id)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn sweep(
        &self,
        now_ms: i64,
        unclaimed_ttl_ms: Option<i64>,
        claimed_ttl_ms: Option<i64>,
    ) -> anyhow::Result<Vec<String>> {
        let mut deleted = Vec::new();
        if let Some(ttl) = unclaimed_ttl_ms {
            let cutoff = now_ms - ttl;
            let rows = sqlx::query(
                "DELETE FROM pairs WHERE claimed_at IS NULL AND created_at < $1 RETURNING pair_id",
            )
            .bind(cutoff)
            .fetch_all(&self.pool)
            .await?;
            deleted.extend(rows.into_iter().map(|r| r.get::<String, _>("pair_id")));
        }
        if let Some(ttl) = claimed_ttl_ms {
            let cutoff = now_ms - ttl;
            let rows = sqlx::query(
                "DELETE FROM pairs WHERE claimed_at IS NOT NULL AND last_seen_at < $1 RETURNING pair_id",
            )
            .bind(cutoff)
            .fetch_all(&self.pool)
            .await?;
            deleted.extend(rows.into_iter().map(|r| r.get::<String, _>("pair_id")));
        }
        Ok(deleted)
    }

    async fn add_egress_bytes(&self, pair_id: &str, delta: u64) -> anyhow::Result<()> {
        let delta_i64 = delta.min(i64::MAX as u64) as i64;
        sqlx::query("UPDATE pairs SET egress_bytes = egress_bytes + $1 WHERE pair_id = $2")
            .bind(delta_i64)
            .bind(pair_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
