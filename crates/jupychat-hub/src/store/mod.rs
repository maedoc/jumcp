pub mod postgres;
pub mod sqlite;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jupychat_wire::sha256_bytes;
use moka::future::Cache;
use subtle::ConstantTimeEq;

use crate::guard::chrono_now_ms;

const TOUCH_INTERVAL_MS: i64 = 60 * 60 * 1_000;

#[derive(Debug, Clone)]
pub struct PairRecord {
    pub pair_id: String,
    pub runner_token_hash: Vec<u8>,
    pub mcp_token_hash: Vec<u8>,
    pub label: String,
    pub created_at: i64,
    pub claimed_at: Option<i64>,
    pub last_seen_at: i64,
    pub revoked_at: Option<i64>,
}

#[async_trait]
pub trait DbPairStore: Send + Sync {
    async fn create(&self, rec: &PairRecord) -> anyhow::Result<bool>;
    async fn get(&self, pair_id: &str) -> anyhow::Result<Option<PairRecord>>;
    async fn mark_claimed(&self, pair_id: &str, now_ms: i64) -> anyhow::Result<()>;
    async fn touch_last_seen(&self, pair_id: &str, now_ms: i64) -> anyhow::Result<()>;
    async fn revoke(&self, pair_id: &str, now_ms: i64) -> anyhow::Result<bool>;
    async fn rotate_mcp_token(
        &self,
        pair_id: &str,
        new_mcp_hash: &[u8],
        now_ms: i64,
    ) -> anyhow::Result<bool>;
    async fn sweep(
        &self,
        now_ms: i64,
        unclaimed_ttl_ms: Option<i64>,
        claimed_ttl_ms: Option<i64>,
    ) -> anyhow::Result<u64>;
}

pub struct CachedPairStore {
    db: Arc<dyn DbPairStore>,
    cache: Cache<String, PairRecord>,
}

impl CachedPairStore {
    pub async fn connect(database_url: &str) -> anyhow::Result<Self> {
        let db: Arc<dyn DbPairStore> = if database_url.starts_with("postgres://")
            || database_url.starts_with("postgresql://")
        {
            Arc::new(postgres::PostgresPairStore::connect(database_url).await?)
        } else {
            Arc::new(sqlite::SqlitePairStore::connect(database_url).await?)
        };
        Ok(Self::from_db(db))
    }

    pub fn from_db(db: Arc<dyn DbPairStore>) -> Self {
        let cache = Cache::builder()
            .max_capacity(100_000)
            .time_to_live(Duration::from_secs(5 * 60))
            .build();
        Self { db, cache }
    }

    pub async fn create(
        &self,
        pair_id: &str,
        runner_token: &str,
        mcp_token: &str,
        label: &str,
    ) -> anyhow::Result<bool> {
        let now = chrono_now_ms();
        let rec = PairRecord {
            pair_id: pair_id.to_string(),
            runner_token_hash: sha256_bytes(runner_token).to_vec(),
            mcp_token_hash: sha256_bytes(mcp_token).to_vec(),
            label: label.to_string(),
            created_at: now,
            claimed_at: None,
            last_seen_at: now,
            revoked_at: None,
        };
        let ok = self.db.create(&rec).await?;
        if ok {
            self.cache.insert(rec.pair_id.clone(), rec).await;
        }
        Ok(ok)
    }

    pub async fn get(&self, pair_id: &str) -> anyhow::Result<Option<PairRecord>> {
        if let Some(rec) = self.cache.get(pair_id).await {
            return Ok(Some(rec));
        }
        let Some(rec) = self.db.get(pair_id).await? else {
            return Ok(None);
        };
        self.cache.insert(pair_id.to_string(), rec.clone()).await;
        Ok(Some(rec))
    }

    pub async fn verify_runner(&self, pair_id: &str, token: &str) -> anyhow::Result<bool> {
        let Some(mut rec) = self.get(pair_id).await? else {
            return Ok(false);
        };
        if rec.revoked_at.is_some() {
            return Ok(false);
        }
        let hash = sha256_bytes(token);
        if !ct_eq_hash(&rec.runner_token_hash, &hash) {
            return Ok(false);
        }
        let now = chrono_now_ms();
        let mut dirty = false;
        if rec.claimed_at.is_none() {
            self.db.mark_claimed(pair_id, now).await?;
            rec.claimed_at = Some(now);
            rec.last_seen_at = now;
            dirty = true;
        } else if now - rec.last_seen_at >= TOUCH_INTERVAL_MS {
            self.db.touch_last_seen(pair_id, now).await?;
            rec.last_seen_at = now;
            dirty = true;
        }
        if dirty {
            self.cache.insert(pair_id.to_string(), rec).await;
        }
        Ok(true)
    }

    pub async fn verify_mcp(&self, pair_id: &str, token: &str) -> anyhow::Result<bool> {
        let Some(mut rec) = self.get(pair_id).await? else {
            return Ok(false);
        };
        if rec.revoked_at.is_some() {
            return Ok(false);
        }
        let hash = sha256_bytes(token);
        if !ct_eq_hash(&rec.mcp_token_hash, &hash) {
            return Ok(false);
        }
        let now = chrono_now_ms();
        if now - rec.last_seen_at >= TOUCH_INTERVAL_MS {
            self.db.touch_last_seen(pair_id, now).await?;
            rec.last_seen_at = now;
            self.cache.insert(pair_id.to_string(), rec).await;
        }
        Ok(true)
    }

    pub async fn revoke(&self, pair_id: &str) -> anyhow::Result<bool> {
        let now = chrono_now_ms();
        let ok = self.db.revoke(pair_id, now).await?;
        self.cache.invalidate(pair_id).await;
        Ok(ok)
    }

    pub async fn rotate_mcp_token(&self, pair_id: &str, new_mcp_token: &str) -> anyhow::Result<bool> {
        let now = chrono_now_ms();
        let hash = sha256_bytes(new_mcp_token);
        let ok = self.db.rotate_mcp_token(pair_id, &hash, now).await?;
        self.cache.invalidate(pair_id).await;
        Ok(ok)
    }

    pub async fn sweep(&self, unclaimed_ttl: Duration, claimed_ttl: Duration) -> anyhow::Result<u64> {
        let now = chrono_now_ms();
        let unclaimed_ms = (!unclaimed_ttl.is_zero()).then_some(unclaimed_ttl.as_millis() as i64);
        let claimed_ms = (!claimed_ttl.is_zero()).then_some(claimed_ttl.as_millis() as i64);
        let deleted = self.db.sweep(now, unclaimed_ms, claimed_ms).await?;
        if deleted > 0 {
            self.cache.invalidate_all();
        }
        Ok(deleted)
    }
}

fn ct_eq_hash(stored: &[u8], candidate: &[u8; 32]) -> bool {
    stored.len() == 32 && bool::from(stored.ct_eq(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sqlite_store_lifecycle_and_cache_invalidation() {
        let store = CachedPairStore::connect("sqlite::memory:").await.unwrap();
        assert!(store
            .create("s1_testpair", "runner_tok_0123456789", "mcp_tok_0123456789", "test")
            .await
            .unwrap());

        // Split token isolation
        assert!(store.verify_runner("s1_testpair", "runner_tok_0123456789").await.unwrap());
        assert!(!store.verify_runner("s1_testpair", "mcp_tok_0123456789").await.unwrap());
        assert!(store.verify_mcp("s1_testpair", "mcp_tok_0123456789").await.unwrap());
        assert!(!store.verify_mcp("s1_testpair", "runner_tok_0123456789").await.unwrap());

        // Claimed timestamp set on first runner verify
        let rec = store.get("s1_testpair").await.unwrap().unwrap();
        assert!(rec.claimed_at.is_some());

        // Rotate MCP token immediately invalidates cache & old token
        assert!(store
            .rotate_mcp_token("s1_testpair", "mcp_tok_rotated_0123")
            .await
            .unwrap());
        assert!(!store.verify_mcp("s1_testpair", "mcp_tok_0123456789").await.unwrap());
        assert!(store.verify_mcp("s1_testpair", "mcp_tok_rotated_0123").await.unwrap());
        assert!(store.verify_runner("s1_testpair", "runner_tok_0123456789").await.unwrap());

        // Revoke kills both tokens immediately
        assert!(store.revoke("s1_testpair").await.unwrap());
        assert!(!store.verify_runner("s1_testpair", "runner_tok_0123456789").await.unwrap());
        assert!(!store.verify_mcp("s1_testpair", "mcp_tok_rotated_0123").await.unwrap());
    }

    #[tokio::test]
    async fn sqlite_sweep_removes_unclaimed_and_inactive_pairs() {
        let db = Arc::new(sqlite::SqlitePairStore::connect("sqlite::memory:").await.unwrap());
        let old = 1_000_000i64;
        let now = 10_000_000i64;

        // Unclaimed old pair -> should be swept
        db.create(&PairRecord {
            pair_id: "s1_unclaimed".into(),
            runner_token_hash: vec![1; 32],
            mcp_token_hash: vec![2; 32],
            label: "u".into(),
            created_at: old,
            claimed_at: None,
            last_seen_at: old,
            revoked_at: None,
        })
        .await
        .unwrap();

        // Claimed inactive pair -> should be swept
        db.create(&PairRecord {
            pair_id: "s1_inactive".into(),
            runner_token_hash: vec![3; 32],
            mcp_token_hash: vec![4; 32],
            label: "i".into(),
            created_at: old,
            claimed_at: Some(old),
            last_seen_at: old,
            revoked_at: None,
        })
        .await
        .unwrap();

        // Active claimed pair -> should stay
        db.create(&PairRecord {
            pair_id: "s1_active".into(),
            runner_token_hash: vec![5; 32],
            mcp_token_hash: vec![6; 32],
            label: "a".into(),
            created_at: old,
            claimed_at: Some(old),
            last_seen_at: now - 1000,
            revoked_at: None,
        })
        .await
        .unwrap();

        let swept = db.sweep(now, Some(500_000), Some(1_000_000)).await.unwrap();
        assert_eq!(swept, 2);
        assert!(db.get("s1_unclaimed").await.unwrap().is_none());
        assert!(db.get("s1_inactive").await.unwrap().is_none());
        assert!(db.get("s1_active").await.unwrap().is_some());
    }
}
