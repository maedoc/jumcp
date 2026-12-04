use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};

use super::{DbPairStore, PairRecord};

pub struct SqlitePairStore {
    pool: SqlitePool,
}

impl SqlitePairStore {
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        let is_memory = url == "sqlite::memory:" || url.contains(":memory:");
        let mut opts = SqliteConnectOptions::from_str(url)?
            .create_if_missing(true)
            .busy_timeout(Duration::from_secs(5));
        if !is_memory {
            opts = opts
                .journal_mode(SqliteJournalMode::Wal)
                .synchronous(SqliteSynchronous::Normal);
        }
        let pool = SqlitePoolOptions::new()
            .max_connections(if is_memory { 1 } else { 8 })
            .connect_with(opts)
            .await?;

        sqlx::migrate!("migrations/sqlite").run(&pool).await?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl DbPairStore for SqlitePairStore {
    async fn create(&self, rec: &PairRecord) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "INSERT OR IGNORE INTO pairs
             (pair_id, runner_token_hash, mcp_token_hash, label, created_at, claimed_at, last_seen_at, revoked_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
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
             FROM pairs WHERE pair_id = ?",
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
            "UPDATE pairs SET claimed_at = COALESCE(claimed_at, ?), last_seen_at = ? WHERE pair_id = ?",
        )
        .bind(now_ms)
        .bind(now_ms)
        .bind(pair_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn touch_last_seen(&self, pair_id: &str, now_ms: i64) -> anyhow::Result<()> {
        sqlx::query("UPDATE pairs SET last_seen_at = ? WHERE pair_id = ?")
            .bind(now_ms)
            .bind(pair_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn revoke(&self, pair_id: &str, now_ms: i64) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "UPDATE pairs SET revoked_at = COALESCE(revoked_at, ?) WHERE pair_id = ? AND revoked_at IS NULL",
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
            "UPDATE pairs SET mcp_token_hash = ?, last_seen_at = ? WHERE pair_id = ? AND revoked_at IS NULL",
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
                "DELETE FROM pairs WHERE claimed_at IS NULL AND created_at < ? RETURNING pair_id",
            )
            .bind(cutoff)
            .fetch_all(&self.pool)
            .await?;
            deleted.extend(rows.into_iter().map(|r| r.get::<String, _>("pair_id")));
        }
        if let Some(ttl) = claimed_ttl_ms {
            let cutoff = now_ms - ttl;
            let rows = sqlx::query(
                "DELETE FROM pairs WHERE claimed_at IS NOT NULL AND last_seen_at < ? RETURNING pair_id",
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
        sqlx::query("UPDATE pairs SET egress_bytes = egress_bytes + ? WHERE pair_id = ?")
            .bind(delta_i64)
            .bind(pair_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
