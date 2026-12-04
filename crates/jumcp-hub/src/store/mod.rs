pub mod postgres;
pub mod sqlite;

use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dashmap::DashMap;
use jumcp_wire::sha256_bytes;
use moka::future::Cache;
use subtle::ConstantTimeEq;
use tokio::sync::Notify;

use crate::guard::chrono_now_ms;

const TOUCH_INTERVAL_MS: i64 = 60 * 60 * 1_000;
const EGRESS_FLUSH_THRESHOLD_BYTES: u64 = 1024 * 1024;
const MAX_EGRESS_ENTRIES: usize = 100_000;
const IDLE_EGRESS_EVICT_MS: i64 = 60 * 60 * 1_000;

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
    pub egress_bytes: u64,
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
    ) -> anyhow::Result<Vec<String>>;
    async fn add_egress_bytes(&self, pair_id: &str, delta: u64) -> anyhow::Result<()>;
}

struct PairEgress {
    total: AtomicU64,
    pending: AtomicU64,
    last_touch_ms: AtomicI64,
}

impl PairEgress {
    fn new(initial: u64) -> Self {
        Self {
            total: AtomicU64::new(initial),
            pending: AtomicU64::new(0),
            last_touch_ms: AtomicI64::new(chrono_now_ms()),
        }
    }
}

struct InflightGuard {
    counter: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if self.counter.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.notify.notify_waiters();
        }
    }
}

pub struct CachedPairStore {
    db: Arc<dyn DbPairStore>,
    cache: Cache<String, PairRecord>,
    neg_cache: Cache<String, ()>,
    egress: Arc<DashMap<String, PairEgress>>,
    inflight_flushes: Arc<AtomicUsize>,
    flush_done: Arc<Notify>,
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
        let neg_cache = Cache::builder()
            .max_capacity(100_000)
            .time_to_live(Duration::from_secs(30))
            .build();
        Self {
            db,
            cache,
            neg_cache,
            egress: Arc::new(DashMap::new()),
            inflight_flushes: Arc::new(AtomicUsize::new(0)),
            flush_done: Arc::new(Notify::new()),
        }
    }

    fn seed_egress_from_db(&self, pair_id: &str, db_bytes: u64) {
        let now = chrono_now_ms();
        match self.egress.get(pair_id) {
            Some(existing) => {
                existing.total.fetch_max(db_bytes, Ordering::Relaxed);
                existing.last_touch_ms.store(now, Ordering::Relaxed);
            }
            None => {
                let entry = self
                    .egress
                    .entry(pair_id.to_string())
                    .or_insert_with(|| PairEgress::new(db_bytes));
                entry.total.fetch_max(db_bytes, Ordering::Relaxed);
                entry.last_touch_ms.store(now, Ordering::Relaxed);
            }
        }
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
            egress_bytes: 0,
        };
        let ok = self.db.create(&rec).await?;
        if ok {
            self.neg_cache.invalidate(pair_id).await;
            self.seed_egress_from_db(&rec.pair_id, 0);
            self.cache.insert(rec.pair_id.clone(), rec).await;
        }
        Ok(ok)
    }

    pub async fn get(&self, pair_id: &str) -> anyhow::Result<Option<PairRecord>> {
        if self.neg_cache.get(pair_id).await.is_some() {
            return Ok(None);
        }
        // Only serve a cached hit when authoritative egress state is also resident in RAM;
        // otherwise fetch from DB so egress_bytes is never seeded from a stale moka snapshot.
        if let Some(rec) = self.cache.get(pair_id).await {
            if self.egress.contains_key(pair_id) {
                return Ok(Some(rec));
            }
        }
        let Some(rec) = self.db.get(pair_id).await? else {
            self.neg_cache.insert(pair_id.to_string(), ()).await;
            return Ok(None);
        };
        self.seed_egress_from_db(pair_id, rec.egress_bytes);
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
        if let Some((_, entry)) = self.egress.remove(pair_id) {
            let pending = entry.pending.swap(0, Ordering::Relaxed);
            if pending > 0 {
                let _ = self.db.add_egress_bytes(pair_id, pending).await;
            }
        }
        Ok(ok)
    }

    pub async fn rotate_mcp_token(&self, pair_id: &str, new_mcp_token: &str) -> anyhow::Result<bool> {
        let now = chrono_now_ms();
        let hash = sha256_bytes(new_mcp_token);
        let ok = self.db.rotate_mcp_token(pair_id, &hash, now).await?;
        self.cache.invalidate(pair_id).await;
        Ok(ok)
    }

    pub fn egress_bytes(&self, pair_id: &str) -> u64 {
        self.egress
            .get(pair_id)
            .map(|e| e.total.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// Atomically record `bytes` only if the pair's current egress total is strictly below `limit`.
    /// Prevents concurrent responses from simultaneously slipping past the soft quota.
    pub fn try_record_egress_within(
        &self,
        pair_id: &str,
        bytes: u64,
        limit: u64,
    ) -> Result<u64, u64> {
        if limit == 0 || bytes == 0 {
            return Ok(self.record_egress(pair_id, bytes));
        }
        let Some(entry) = self.egress.get(pair_id) else {
            return Ok(0);
        };
        let mut cur = entry.total.load(Ordering::Relaxed);
        loop {
            if cur >= limit {
                return Err(cur);
            }
            let next = cur.saturating_add(bytes);
            match entry.total.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    let pending = entry.pending.fetch_add(bytes, Ordering::Relaxed) + bytes;
                    entry.last_touch_ms.store(chrono_now_ms(), Ordering::Relaxed);
                    let flush_delta = if pending >= EGRESS_FLUSH_THRESHOLD_BYTES {
                        entry.pending.swap(0, Ordering::Relaxed)
                    } else {
                        0
                    };
                    drop(entry);
                    if flush_delta > 0 {
                        self.spawn_flush(pair_id, flush_delta);
                    }
                    return Ok(next);
                }
                Err(actual) => cur = actual,
            }
        }
    }

    fn spawn_flush(&self, pair_id: &str, flush_delta: u64) {
        let db = Arc::clone(&self.db);
        let egress = Arc::clone(&self.egress);
        let pid = pair_id.to_string();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            self.inflight_flushes.fetch_add(1, Ordering::AcqRel);
            let guard = InflightGuard {
                counter: Arc::clone(&self.inflight_flushes),
                notify: Arc::clone(&self.flush_done),
            };
            handle.spawn(async move {
                let _guard = guard;
                if db.add_egress_bytes(&pid, flush_delta).await.is_err() {
                    if let Some(e) = egress.get(&pid) {
                        e.pending.fetch_add(flush_delta, Ordering::Relaxed);
                    }
                }
            });
        } else if let Some(e) = self.egress.get(pair_id) {
            e.pending.fetch_add(flush_delta, Ordering::Relaxed);
        }
    }

    /// Record outbound bytes for a tracked pair and trigger a tracked async DB flush once the
    /// pair accumulates at least 1 MiB of unflushed egress. Never creates a zero-seeded entry
    /// for an evicted/revoked pair.
    pub fn record_egress(&self, pair_id: &str, bytes: u64) -> u64 {
        if bytes == 0 {
            return self.egress_bytes(pair_id);
        }
        let Some(entry) = self.egress.get(pair_id) else {
            return 0;
        };
        let total = entry.total.fetch_add(bytes, Ordering::Relaxed) + bytes;
        let pending = entry.pending.fetch_add(bytes, Ordering::Relaxed) + bytes;
        entry.last_touch_ms.store(chrono_now_ms(), Ordering::Relaxed);
        let flush_delta = if pending >= EGRESS_FLUSH_THRESHOLD_BYTES {
            entry.pending.swap(0, Ordering::Relaxed)
        } else {
            0
        };
        drop(entry);

        if flush_delta > 0 {
            self.spawn_flush(pair_id, flush_delta);
        }
        total
    }

    /// Flush all pending per-pair egress deltas to the database and wait for any already-spawned
    /// threshold flushes to finish committing.
    pub async fn flush_egress(&self) {
        let mut to_flush: Vec<(String, u64)> = Vec::new();
        for item in self.egress.iter() {
            let delta = item.value().pending.swap(0, Ordering::Relaxed);
            if delta > 0 {
                to_flush.push((item.key().clone(), delta));
            }
        }
        for (pair_id, delta) in to_flush {
            if self.db.add_egress_bytes(&pair_id, delta).await.is_err() {
                if let Some(e) = self.egress.get(&pair_id) {
                    e.pending.fetch_add(delta, Ordering::Relaxed);
                }
            }
        }
        while self.inflight_flushes.load(Ordering::Acquire) > 0 {
            let notified = self.flush_done.notified();
            if self.inflight_flushes.load(Ordering::Acquire) == 0 {
                break;
            }
            notified.await;
        }
    }

    pub async fn sweep(&self, unclaimed_ttl: Duration, claimed_ttl: Duration) -> anyhow::Result<u64> {
        let now = chrono_now_ms();
        let unclaimed_ms = (!unclaimed_ttl.is_zero()).then_some(unclaimed_ttl.as_millis() as i64);
        let claimed_ms = (!claimed_ttl.is_zero()).then_some(claimed_ttl.as_millis() as i64);
        let deleted_ids = self.db.sweep(now, unclaimed_ms, claimed_ms).await?;
        let count = deleted_ids.len() as u64;
        for pid in deleted_ids {
            self.cache.invalidate(&pid).await;
            self.egress.remove(&pid);
        }
        // Bound in-memory egress map only when very large, evicting only idle flushed entries.
        // Subsequent get() calls automatically re-seed from authoritative DB on miss.
        if self.egress.len() > MAX_EGRESS_ENTRIES
            && self.inflight_flushes.load(Ordering::Acquire) == 0
        {
            let cutoff = now - IDLE_EGRESS_EVICT_MS;
            self.egress.retain(|_, v| {
                v.pending.load(Ordering::Relaxed) > 0
                    || v.last_touch_ms.load(Ordering::Relaxed) >= cutoff
            });
        }
        Ok(count)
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
            egress_bytes: 0,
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
            egress_bytes: 0,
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
            egress_bytes: 0,
        })
        .await
        .unwrap();

        let swept = db.sweep(now, Some(500_000), Some(1_000_000)).await.unwrap();
        assert_eq!(swept.len(), 2);
        assert!(db.get("s1_unclaimed").await.unwrap().is_none());
        assert!(db.get("s1_inactive").await.unwrap().is_none());
        assert!(db.get("s1_active").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn sqlite_egress_bytes_accumulate_persist_and_survive_sweep() {
        let db = Arc::new(sqlite::SqlitePairStore::connect("sqlite::memory:").await.unwrap());
        let store = CachedPairStore::from_db(Arc::clone(&db) as Arc<dyn DbPairStore>);

        // Insert an already-expired unrelated pair directly into DB
        db.create(&PairRecord {
            pair_id: "s1_expired".into(),
            runner_token_hash: vec![9; 32],
            mcp_token_hash: vec![8; 32],
            label: "exp".into(),
            created_at: 1_000,
            claimed_at: None,
            last_seen_at: 1_000,
            revoked_at: None,
            egress_bytes: 0,
        })
        .await
        .unwrap();

        assert!(store
            .create("s1_egress", "runner_tok_0123456789", "mcp_tok_0123456789", "eg")
            .await
            .unwrap());

        assert_eq!(store.egress_bytes("s1_egress"), 0);
        assert_eq!(store.record_egress("s1_egress", 4096), 4096);
        assert_eq!(store.record_egress("s1_egress", 2048), 6144);
        store.flush_egress().await;

        // Sweep deletes s1_expired; active s1_egress MUST keep its 6144-byte counter!
        let deleted = store
            .sweep(Duration::from_secs(60), Duration::from_secs(3600))
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(store.egress_bytes("s1_egress"), 6144);
        assert_eq!(store.record_egress("s1_egress", 100), 6244);
        store.flush_egress().await;

        // Fresh CachedPairStore backed by same DB seeds persisted egress_bytes
        let store2 = CachedPairStore::from_db(db);
        let rec = store2.get("s1_egress").await.unwrap().unwrap();
        assert_eq!(rec.egress_bytes, 6244);
        assert_eq!(store2.egress_bytes("s1_egress"), 6244);

        // Negative cache caches missing pair and is invalidated on create
        assert!(store2.get("s1_new_later").await.unwrap().is_none());
        assert!(store2
            .create("s1_new_later", "runner_tok_0123456789", "mcp_tok_0123456789", "n")
            .await
            .unwrap());
        assert!(store2.get("s1_new_later").await.unwrap().is_some());
    }
}
