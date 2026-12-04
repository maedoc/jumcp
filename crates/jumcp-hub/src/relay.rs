use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use jumcp_wire::{
    is_id, random_hex, HubToRunner, JobError, RunnerProfile, RunnerToHub, ToolDefinition,
    CLOSE_AUTH_TIMEOUT, CLOSE_BAD_TOKEN, CLOSE_GOING_AWAY, CLOSE_REVOKED,
};
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot, Notify, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::guard::chrono_now_ms;
use crate::mcp::QUOTA_HARD_GRACE_BYTES;
use crate::metrics::Metrics;
use crate::store::CachedPairStore;

static NEXT_RUNNER_ID: AtomicU64 = AtomicU64::new(1);
const RESERVED_LOCAL_TOOLS: &[&str] = &["site_info", "job_result", "job_cancel"];
const MAX_ADVERTISED_TOOLS: usize = 64;
const MAX_ADVERTISED_TOOLS_BYTES: usize = 256 * 1024;
const MAX_IDEM_PER_PAIR: usize = 256;
const MAX_RUNNING_JOBS_PER_PAIR: usize = 64;
const MAX_CONCURRENT_MCP_PER_PAIR: usize = 64;
const MAX_RUNNER_LABEL_CHARS: usize = 128;
const CLOSE_QUOTA_EXCEEDED: u16 = 4005;
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Ok,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobStatus::Running => "running",
            JobStatus::Ok => "ok",
            JobStatus::Failed => "error",
            JobStatus::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CallOutcome {
    pub status: String, // "offline" | "running" | "ok" | "error" | "cancelled"
    pub job_id: String,
    pub kind: String,
    pub content: Option<Vec<Value>>,
    pub structured: Option<Map<String, Value>>,
    pub err: Option<JobError>,
}

impl CallOutcome {
    pub fn offline() -> Self {
        Self {
            status: "offline".into(),
            job_id: String::new(),
            kind: String::new(),
            content: None,
            structured: None,
            err: None,
        }
    }

    pub fn running(job_id: String, kind: String) -> Self {
        Self {
            status: "running".into(),
            job_id,
            kind,
            content: None,
            structured: None,
            err: None,
        }
    }

    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: "error".into(),
            job_id: String::new(),
            kind: String::new(),
            content: None,
            structured: None,
            err: Some(JobError::new(code, message)),
        }
    }
}

struct JobState {
    status: JobStatus,
    updated_at: Instant,
    content: Option<Vec<Value>>,
    structured: Option<Map<String, Value>>,
    err: Option<JobError>,
    payload_bytes: usize,
}

pub struct JobRecord {
    pub id: String,
    pub kind: String,
    pub created_at: Instant,
    state: Mutex<JobState>,
    notify: Notify,
}

impl JobRecord {
    fn new(id: String, kind: String) -> Self {
        let now = Instant::now();
        Self {
            id,
            kind,
            created_at: now,
            state: Mutex::new(JobState {
                status: JobStatus::Running,
                updated_at: now,
                content: None,
                structured: None,
                err: None,
                payload_bytes: 0,
            }),
            notify: Notify::new(),
        }
    }

    pub fn is_finished(&self) -> bool {
        let g = self.state.lock().expect("job mutex poisoned");
        g.status != JobStatus::Running
    }

    pub fn finish(
        &self,
        status: JobStatus,
        content: Option<Vec<Value>>,
        structured: Option<Map<String, Value>>,
        err: Option<JobError>,
        relay: &Relay,
    ) {
        let payload_bytes = estimate_payload_bytes(
            content.as_deref(),
            structured.as_ref(),
            err.as_ref(),
        );
        let transitioned = {
            let mut g = self.state.lock().expect("job mutex poisoned");
            if g.status != JobStatus::Running {
                false
            } else {
                g.status = status;
                g.content = content;
                g.structured = structured;
                g.err = err;
                g.updated_at = Instant::now();
                g.payload_bytes = payload_bytes;
                true
            }
        };

        if transitioned {
            relay.add_cache_bytes(payload_bytes);
            relay.metrics.jobs_in_flight.fetch_sub(1, Ordering::Relaxed);
            relay.metrics.observe_job_duration(self.created_at.elapsed());
            match status {
                JobStatus::Ok => {
                    relay.metrics.jobs_completed.fetch_add(1, Ordering::Relaxed);
                }
                JobStatus::Failed => {
                    relay.metrics.jobs_failed.fetch_add(1, Ordering::Relaxed);
                }
                JobStatus::Cancelled => {
                    relay.metrics.jobs_cancelled.fetch_add(1, Ordering::Relaxed);
                }
                JobStatus::Running => {}
            }
            self.notify.notify_waiters();
        }
    }

    pub fn mark_stale(&self, now: Instant, stale_after: Duration, relay: &Relay) -> bool {
        let transitioned = {
            let mut g = self.state.lock().expect("job mutex poisoned");
            if g.status != JobStatus::Running || now.duration_since(self.created_at) <= stale_after {
                false
            } else {
                g.status = JobStatus::Failed;
                g.err = Some(JobError::with_hint(
                    "job_stale",
                    "the runner never reported completion (tab closed or kernel wedged?)",
                    "call kernel_restart and re-run the cell",
                ));
                g.updated_at = now;
                g.payload_bytes = 256;
                true
            }
        };
        if transitioned {
            relay.add_cache_bytes(256);
            relay.metrics.jobs_in_flight.fetch_sub(1, Ordering::Relaxed);
            relay.metrics.jobs_failed.fetch_add(1, Ordering::Relaxed);
            self.notify.notify_waiters();
        }
        transitioned
    }

    fn take_payload_bytes(&self) -> usize {
        let mut g = self.state.lock().expect("job mutex poisoned");
        let b = g.payload_bytes;
        g.payload_bytes = 0;
        b
    }

    pub fn outcome(&self, stale_after: Duration, relay: &Relay) -> CallOutcome {
        let _ = self.mark_stale(Instant::now(), stale_after, relay);
        let g = self.state.lock().expect("job mutex poisoned");
        CallOutcome {
            status: g.status.as_str().to_string(),
            job_id: self.id.clone(),
            kind: self.kind.clone(),
            content: g.content.clone(),
            structured: g.structured.clone(),
            err: g.err.clone(),
        }
    }
}

fn estimate_payload_bytes(
    content: Option<&[Value]>,
    structured: Option<&Map<String, Value>>,
    err: Option<&JobError>,
) -> usize {
    let mut size = 0usize;
    if let Some(c) = content {
        size += serde_json::to_vec(c).map(|v| v.len()).unwrap_or(0);
    }
    if let Some(s) = structured {
        size += serde_json::to_vec(s).map(|v| v.len()).unwrap_or(0);
    }
    if let Some(e) = err {
        size += e.code.len() + e.message.len() + e.hint.as_ref().map(|h| h.len()).unwrap_or(0);
    }
    size
}

struct IdemRecord {
    job_id: String,
    at: Instant,
}

#[derive(Default)]
struct PairJobs {
    jobs: HashMap<String, Arc<JobRecord>>,
    idem: HashMap<String, IdemRecord>,
}

pub struct RunnerHandle {
    pub id: u64,
    pub label: String,
    pub profile: RunnerProfile,
    pub tools: Vec<ToolDefinition>,
    pub last_seen_ms: AtomicI64,
    tx: mpsc::Sender<HubToRunner>,
    close_tx: Mutex<Option<oneshot::Sender<(u16, String)>>>,
}

impl RunnerHandle {
    pub fn touch(&self) {
        self.last_seen_ms.store(chrono_now_ms(), Ordering::Relaxed);
    }

    pub fn request_close(&self, code: u16, reason: impl Into<String>) {
        if let Some(tx) = self.close_tx.lock().expect("close_tx poisoned").take() {
            let _ = tx.send((code, reason.into()));
        }
    }
}

pub struct PairSession {
    runners: RwLock<Vec<Arc<RunnerHandle>>>,
    jobs: Mutex<PairJobs>,
    mcp_inflight: Arc<Semaphore>,
}

impl Default for PairSession {
    fn default() -> Self {
        Self {
            runners: RwLock::new(Vec::new()),
            jobs: Mutex::new(PairJobs::default()),
            mcp_inflight: Arc::new(Semaphore::new(MAX_CONCURRENT_MCP_PER_PAIR)),
        }
    }
}

impl PairSession {
    fn authed_runners(&self) -> Vec<Arc<RunnerHandle>> {
        let mut list = self.runners.read().expect("runners rwlock poisoned").clone();
        list.sort_by(|a, b| {
            b.last_seen_ms
                .load(Ordering::Relaxed)
                .cmp(&a.last_seen_ms.load(Ordering::Relaxed))
        });
        list
    }

    fn is_empty(&self) -> bool {
        self.runners.read().expect("runners rwlock poisoned").is_empty()
            && self.jobs.lock().expect("jobs mutex poisoned").jobs.is_empty()
            && self.mcp_inflight.available_permits() == MAX_CONCURRENT_MCP_PER_PAIR
    }
}

pub struct RunnerStatus {
    pub online: bool,
    pub label: String,
    pub last_seen_ms: Option<i64>,
    pub count: usize,
    pub profile: RunnerProfile,
    pub tools: Vec<ToolDefinition>,
}

pub struct Relay {
    pub sessions: DashMap<String, Arc<PairSession>>,
    unauthed_ws_by_ip: DashMap<IpAddr, AtomicUsize>,
    pub total_job_cache_bytes: AtomicUsize,
    pub shutdown: CancellationToken,
    pub metrics: Arc<Metrics>,
    pub cfg: Arc<Config>,
}

impl Relay {
    pub fn new(cfg: Arc<Config>, metrics: Arc<Metrics>, shutdown: CancellationToken) -> Self {
        Self {
            sessions: DashMap::new(),
            unauthed_ws_by_ip: DashMap::new(),
            total_job_cache_bytes: AtomicUsize::new(0),
            shutdown,
            metrics,
            cfg,
        }
    }

    fn add_cache_bytes(&self, bytes: usize) {
        let total = self.total_job_cache_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
        self.metrics
            .job_cache_bytes
            .store(total as i64, Ordering::Relaxed);
    }

    fn sub_cache_bytes(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut cur = self.total_job_cache_bytes.load(Ordering::Relaxed);
        loop {
            let next = cur.saturating_sub(bytes);
            match self.total_job_cache_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.metrics
                        .job_cache_bytes
                        .store(next as i64, Ordering::Relaxed);
                    break;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn try_acquire_mcp_permit(&self, pair_id: &str) -> Option<OwnedSemaphorePermit> {
        // Hold DashMap entry lock while acquiring permit so prune() cannot detach an empty session.
        let entry = self
            .sessions
            .entry(pair_id.to_string())
            .or_insert_with(|| {
                self.metrics.active_sessions.fetch_add(1, Ordering::Relaxed);
                Arc::new(PairSession::default())
            });
        Arc::clone(&entry.value().mcp_inflight)
            .try_acquire_owned()
            .ok()
    }

    pub fn try_acquire_unauthed_slot(self: &Arc<Self>, ip: IpAddr) -> Option<UnauthedSlot> {
        let counter = self
            .unauthed_ws_by_ip
            .entry(ip)
            .or_insert_with(|| AtomicUsize::new(0));
        let mut cur = counter.load(Ordering::Relaxed);
        loop {
            if cur >= self.cfg.max_unauthed_ws_per_ip {
                return None;
            }
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => {
                    return Some(UnauthedSlot {
                        relay: Arc::clone(self),
                        ip,
                        released: false,
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn runner_status(&self, pair_id: &str) -> RunnerStatus {
        let Some(session) = self.sessions.get(pair_id) else {
            return RunnerStatus {
                online: false,
                label: String::new(),
                last_seen_ms: None,
                count: 0,
                profile: RunnerProfile::Jupyter,
                tools: Vec::new(),
            };
        };
        let runners = session.authed_runners();
        if let Some(primary) = runners.first() {
            RunnerStatus {
                online: true,
                label: primary.label.clone(),
                last_seen_ms: Some(primary.last_seen_ms.load(Ordering::Relaxed)),
                count: runners.len(),
                profile: primary.profile,
                tools: primary.tools.clone(),
            }
        } else {
            RunnerStatus {
                online: false,
                label: String::new(),
                last_seen_ms: None,
                count: 0,
                profile: RunnerProfile::Jupyter,
                tools: Vec::new(),
            }
        }
    }

    pub fn pending_count(&self, pair_id: &str) -> usize {
        let Some(session) = self.sessions.get(pair_id) else {
            return 0;
        };
        let jobs = session.jobs.lock().expect("jobs mutex poisoned");
        jobs.jobs.values().filter(|j| !j.is_finished()).count()
    }

    pub fn get_job(&self, pair_id: &str, job_id: &str) -> Option<Arc<JobRecord>> {
        if !job_id.starts_with(&format!("{pair_id}:")) {
            return None;
        }
        let session = self.sessions.get(pair_id)?;
        let jobs = session.jobs.lock().expect("jobs mutex poisoned");
        jobs.jobs.get(job_id).cloned()
    }

    pub fn cancel_job(&self, pair_id: &str, job_id: &str) -> bool {
        let Some(job) = self.get_job(pair_id, job_id) else {
            return false;
        };
        let mut structured = Map::new();
        structured.insert("ok".into(), Value::Bool(false));
        job.finish(
            JobStatus::Cancelled,
            None,
            Some(structured),
            Some(JobError::new(
                "cancelled",
                "the job was cancelled; the cell or process may still be winding down on the runner",
            )),
            self,
        );
        if let Some(session) = self.sessions.get(pair_id) {
            let runners = session.authed_runners();
            for r in runners {
                let _ = r.tx.try_send(HubToRunner::Cancel {
                    id: job_id.to_string(),
                });
            }
        }
        true
    }

    pub fn revoke_pair_connections(&self, pair_id: &str) {
        if let Some(session) = self.sessions.get(pair_id) {
            let drained = {
                let mut g = session.runners.write().expect("runners rwlock poisoned");
                std::mem::take(&mut *g)
            };
            let count = drained.len() as i64;
            if count > 0 {
                self.metrics.active_runners.fetch_sub(count, Ordering::Relaxed);
            }
            for r in drained {
                r.request_close(CLOSE_REVOKED, "pair revoked");
            }
        }
    }

    pub async fn call(
        &self,
        pair_id: &str,
        kind: &str,
        args: Map<String, Value>,
        wait_ms: u64,
        idem_key: &str,
        cancel_token: CancellationToken,
    ) -> CallOutcome {
        let now = Instant::now();

        enum Prep {
            Prior(Arc<JobRecord>),
            Offline,
            TooManyJobs,
            Dispatch {
                job_id: String,
                job: Arc<JobRecord>,
                runners: Vec<Arc<RunnerHandle>>,
            },
        }

        // Hold DashMap entry guard while checking/inserting into the session so prune() cannot
        // detach the PairSession concurrently. Guard is dropped before any `.await`.
        let prep = {
            let entry = self
                .sessions
                .entry(pair_id.to_string())
                .or_insert_with(|| {
                    self.metrics.active_sessions.fetch_add(1, Ordering::Relaxed);
                    Arc::new(PairSession::default())
                });
            let session = entry.value();

            let prior = if !idem_key.is_empty() {
                let scoped_key = format!("{kind}:{idem_key}");
                let jobs = session.jobs.lock().expect("jobs mutex poisoned");
                jobs.idem.get(&scoped_key).and_then(|rec| {
                    if now.duration_since(rec.at) <= self.cfg.idem_ttl {
                        jobs.jobs.get(&rec.job_id).cloned()
                    } else {
                        None
                    }
                })
            } else {
                None
            };

            if let Some(job) = prior {
                Prep::Prior(job)
            } else {
                let runners = session.authed_runners();
                if runners.is_empty() {
                    Prep::Offline
                } else {
                    let mut jobs = session.jobs.lock().expect("jobs mutex poisoned");
                    let running_count = jobs.jobs.values().filter(|j| !j.is_finished()).count();
                    if running_count >= MAX_RUNNING_JOBS_PER_PAIR {
                        Prep::TooManyJobs
                    } else {
                        let job_id = format!("{pair_id}:{}", random_hex(12));
                        let job = Arc::new(JobRecord::new(job_id.clone(), kind.to_string()));
                        jobs.jobs.insert(job_id.clone(), Arc::clone(&job));
                        if !idem_key.is_empty() {
                            if jobs.idem.len() >= MAX_IDEM_PER_PAIR {
                                jobs.idem
                                    .retain(|_, rec| now.duration_since(rec.at) <= self.cfg.idem_ttl);
                                if jobs.idem.len() >= MAX_IDEM_PER_PAIR {
                                    if let Some(oldest_key) = jobs
                                        .idem
                                        .iter()
                                        .min_by_key(|(_, rec)| rec.at)
                                        .map(|(k, _)| k.clone())
                                    {
                                        jobs.idem.remove(&oldest_key);
                                    }
                                }
                            }
                            jobs.idem.insert(
                                format!("{kind}:{idem_key}"),
                                IdemRecord {
                                    job_id: job_id.clone(),
                                    at: now,
                                },
                            );
                        }
                        Prep::Dispatch {
                            job_id,
                            job,
                            runners,
                        }
                    }
                }
            }
        };

        let (job_id, job, runners) = match prep {
            Prep::Prior(job) => return self.await_job(job, wait_ms, cancel_token).await,
            Prep::Offline => return CallOutcome::offline(),
            Prep::TooManyJobs => {
                return CallOutcome::error(
                    "too_many_jobs",
                    "too many concurrent running jobs for this pair; wait or cancel existing jobs",
                );
            }
            Prep::Dispatch {
                job_id,
                job,
                runners,
            } => (job_id, job, runners),
        };
        self.metrics.jobs_in_flight.fetch_add(1, Ordering::Relaxed);

        let frame = HubToRunner::Job {
            id: job_id.clone(),
            kind: kind.to_string(),
            args,
        };

        let mut sent = false;
        let mut cur_frame = Some(frame);
        for runner in &runners {
            if let Some(f) = cur_frame.take() {
                match runner.tx.try_send(f) {
                    Ok(()) => {
                        runner.touch();
                        self.metrics.jobs_dispatched.fetch_add(1, Ordering::Relaxed);
                        sent = true;
                        break;
                    }
                    Err(mpsc::error::TrySendError::Full(returned)) => {
                        self.metrics.jobs_dropped_write.fetch_add(1, Ordering::Relaxed);
                        cur_frame = Some(returned);
                    }
                    Err(mpsc::error::TrySendError::Closed(returned)) => {
                        self.metrics.jobs_dropped_write.fetch_add(1, Ordering::Relaxed);
                        cur_frame = Some(returned);
                    }
                }
            }
        }

        if !sent {
            job.finish(
                JobStatus::Failed,
                None,
                None,
                Some(JobError::new(
                    "runner_unreachable",
                    "the runner socket closed or saturated before the job was sent",
                )),
                self,
            );
            return CallOutcome::offline();
        }

        if wait_ms == 0 {
            return CallOutcome::running(job_id, kind.to_string());
        }

        self.await_job(job, wait_ms, cancel_token).await
    }

    pub async fn await_job(
        &self,
        job: Arc<JobRecord>,
        wait_ms: u64,
        cancel_token: CancellationToken,
    ) -> CallOutcome {
        if !job.is_finished() && wait_ms > 0 {
            let dur = Duration::from_millis(wait_ms);
            // Register notified future before re-checking `is_finished` to avoid lost wakeup.
            let notified = job.notify.notified();
            if !job.is_finished() {
                tokio::select! {
                    _ = notified => {}
                    _ = tokio::time::sleep(dur) => {}
                    _ = cancel_token.cancelled() => {}
                }
            }
        }
        job.outcome(self.cfg.job_stale, self)
    }

    pub fn prune(&self) {
        let now = Instant::now();
        let mut empty_pairs = Vec::new();
        let mut finished_candidates: Vec<(Instant, String, String, usize)> = Vec::new();

        for entry in self.sessions.iter() {
            let pair_id = entry.key();
            let session = entry.value();
            let mut jobs = session.jobs.lock().expect("jobs mutex poisoned");

            jobs.idem
                .retain(|_, rec| now.duration_since(rec.at) <= self.cfg.idem_ttl);

            for job in jobs.jobs.values() {
                job.mark_stale(now, self.cfg.job_stale, self);
            }

            // Collect finished jobs for TTL / per-pair cap eviction (never evict running jobs!).
            let mut finished: Vec<(Instant, String)> = Vec::new();
            let mut expired_ids = Vec::new();
            for (id, job) in jobs.jobs.iter() {
                let g = job.state.lock().expect("job mutex poisoned");
                if g.status != JobStatus::Running {
                    if now.duration_since(g.updated_at) > self.cfg.finished_job_ttl {
                        expired_ids.push(id.clone());
                    } else {
                        finished.push((g.updated_at, id.clone()));
                    }
                }
            }
            for id in expired_ids {
                if let Some(j) = jobs.jobs.remove(&id) {
                    self.sub_cache_bytes(j.take_payload_bytes());
                }
            }

            if finished.len() > self.cfg.max_finished_jobs_per_pair {
                finished.sort_by_key(|b| std::cmp::Reverse(b.0));
                for (_, id) in finished.drain(self.cfg.max_finished_jobs_per_pair..) {
                    if let Some(j) = jobs.jobs.remove(&id) {
                        self.sub_cache_bytes(j.take_payload_bytes());
                    }
                }
            }

            for (updated_at, id) in finished {
                if let Some(j) = jobs.jobs.get(&id) {
                    let bytes = j.state.lock().expect("job mutex poisoned").payload_bytes;
                    if bytes > 0 {
                        finished_candidates.push((updated_at, pair_id.clone(), id, bytes));
                    }
                }
            }

            drop(jobs);
            if session.is_empty() {
                empty_pairs.push(pair_id.clone());
            }
        }

        // Enforce global memory budget across finished job outputs (oldest first).
        if self.total_job_cache_bytes.load(Ordering::Relaxed) > self.cfg.max_job_cache_bytes {
            finished_candidates.sort_by_key(|a| a.0);
            for (_, pair_id, job_id, _) in finished_candidates {
                if self.total_job_cache_bytes.load(Ordering::Relaxed) <= self.cfg.max_job_cache_bytes
                {
                    break;
                }
                if let Some(session) = self.sessions.get(&pair_id) {
                    let mut jobs = session.jobs.lock().expect("jobs mutex poisoned");
                    if let Some(j) = jobs.jobs.remove(&job_id) {
                        self.sub_cache_bytes(j.take_payload_bytes());
                    }
                }
            }
        }

        for pair_id in empty_pairs {
            if let Some((_, session)) =
                self.sessions.remove_if(&pair_id, |_, s| s.is_empty())
            {
                let _ = session;
                self.metrics.active_sessions.fetch_sub(1, Ordering::Relaxed);
            }
        }

        self.unauthed_ws_by_ip
            .retain(|_, cnt| cnt.load(Ordering::Relaxed) > 0);
    }

    pub async fn serve_runner(
        self: Arc<Self>,
        store: Arc<CachedPairStore>,
        mut ws: WebSocket,
        pair_id: String,
        mut unauthed_slot: UnauthedSlot,
    ) {
        let auth_msg = tokio::time::timeout(self.cfg.auth_timeout, ws.recv()).await;
        let auth_frame = match auth_msg {
            Ok(Some(Ok(Message::Text(txt)))) => serde_json::from_str::<RunnerToHub>(&txt).ok(),
            _ => None,
        };

        let Some(RunnerToHub::Auth {
            token,
            label,
            profile,
            tools,
        }) = auth_frame
        else {
            let _ = ws
                .send(Message::Close(Some(CloseFrame {
                    code: CLOSE_AUTH_TIMEOUT,
                    reason: "auth timeout".into(),
                })))
                .await;
            return;
        };

        let verified = store.verify_runner(&pair_id, &token).await.unwrap_or(false);
        if !verified {
            self.metrics.auth_failed.fetch_add(1, Ordering::Relaxed);
            let _ = ws
                .send(Message::Close(Some(CloseFrame {
                    code: CLOSE_BAD_TOKEN,
                    reason: "bad token".into(),
                })))
                .await;
            return;
        }

        if let Err(reason) = validate_advertised_tools(&tools) {
            self.metrics.auth_failed.fetch_add(1, Ordering::Relaxed);
            let _ = ws
                .send(Message::Close(Some(CloseFrame {
                    code: CLOSE_BAD_TOKEN,
                    reason: reason.into(),
                })))
                .await;
            return;
        }

        unauthed_slot.release();

        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::channel::<HubToRunner>(64);
        let (close_tx, mut close_rx) = oneshot::channel::<(u16, String)>();

        // Enqueue `hello` BEFORE making the runner visible in `session.runners`
        // so no dispatched job can ever arrive ahead of `hello`.
        tx.try_send(HubToRunner::Hello {
            pair: true,
            pair_id: pair_id.clone(),
        })
        .expect("fresh bounded channel accepts hello");

        let runner_id = NEXT_RUNNER_ID.fetch_add(1, Ordering::Relaxed);
        let label: String = label.chars().take(MAX_RUNNER_LABEL_CHARS).collect();
        let handle = Arc::new(RunnerHandle {
            id: runner_id,
            label,
            profile,
            tools,
            last_seen_ms: AtomicI64::new(chrono_now_ms()),
            tx,
            close_tx: Mutex::new(Some(close_tx)),
        });

        // Attach runner while holding the DashMap entry lock so prune() cannot remove an empty
        // session between creation and runner registration.
        let session = {
            let entry = self
                .sessions
                .entry(pair_id.clone())
                .or_insert_with(|| {
                    self.metrics.active_sessions.fetch_add(1, Ordering::Relaxed);
                    Arc::new(PairSession::default())
                });
            let session = Arc::clone(entry.value());
            let mut runners = session.runners.write().expect("runners rwlock poisoned");
            runners.push(Arc::clone(&handle));
            self.metrics.active_runners.fetch_add(1, Ordering::Relaxed);

            while runners.len() > self.cfg.max_runners_per_pair {
                // Evict oldest seen runner
                if let Some((idx, _)) = runners
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, r)| r.last_seen_ms.load(Ordering::Relaxed))
                {
                    let evicted = runners.remove(idx);
                    self.metrics.active_runners.fetch_sub(1, Ordering::Relaxed);
                    evicted.request_close(1000, "runner connection limit exceeded");
                }
            }
            drop(runners);
            session
        };

        let ping_interval = self.cfg.ping_interval;
        let shutdown = self.shutdown.clone();
        let writer_store = Arc::clone(&store);
        let writer_metrics = Arc::clone(&self.metrics);
        let writer_pair_id = pair_id.clone();
        let writer_hard_limit = if self.cfg.max_pair_egress_bytes > 0 {
            Some(
                self.cfg
                    .max_pair_egress_bytes
                    .saturating_add(QUOTA_HARD_GRACE_BYTES),
            )
        } else {
            None
        };
        let writer_task = tokio::spawn(async move {
            let mut ping_tick = tokio::time::interval(ping_interval);
            ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ping_tick.tick().await;

            loop {
                tokio::select! {
                    maybe_frame = rx.recv() => {
                        let Some(frame) = maybe_frame else {
                            break;
                        };
                        if let Some(hard_limit) = writer_hard_limit {
                            if writer_store.egress_bytes(&writer_pair_id) >= hard_limit {
                                writer_metrics.quota_rejected.fetch_add(1, Ordering::Relaxed);
                                let _ = tokio::time::timeout(
                                    WRITE_TIMEOUT,
                                    sink.send(Message::Close(Some(CloseFrame {
                                        code: CLOSE_QUOTA_EXCEEDED,
                                        reason: "pair egress quota exceeded".into(),
                                    }))),
                                ).await;
                                let _ = sink.close().await;
                                break;
                            }
                        }
                        let Ok(json) = serde_json::to_string(&frame) else {
                            continue;
                        };
                        let frame_bytes = json.len() as u64;
                        if tokio::time::timeout(WRITE_TIMEOUT, sink.send(Message::Text(json.into())))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        writer_store.record_egress(&writer_pair_id, frame_bytes);
                        writer_metrics
                            .egress_bytes
                            .fetch_add(frame_bytes, Ordering::Relaxed);
                    }
                    _ = ping_tick.tick() => {
                        if tokio::time::timeout(WRITE_TIMEOUT, sink.send(Message::Ping(Vec::new().into())))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    res = &mut close_rx => {
                        if let Ok((code, reason)) = res {
                            let _ = tokio::time::timeout(
                                WRITE_TIMEOUT,
                                sink.send(Message::Close(Some(CloseFrame {
                                    code,
                                    reason: reason.into(),
                                }))),
                            ).await;
                        }
                        let _ = sink.close().await;
                        break;
                    }
                    _ = shutdown.cancelled() => {
                        let _ = tokio::time::timeout(
                            WRITE_TIMEOUT,
                            sink.send(Message::Close(Some(CloseFrame {
                                code: CLOSE_GOING_AWAY,
                                reason: "server shutting down".into(),
                            }))),
                        ).await;
                        let _ = sink.close().await;
                        break;
                    }
                }
            }
        });

        let expected_prefix = format!("{pair_id}:");
        loop {
            let next = tokio::select! {
                _ = self.shutdown.cancelled() => break,
                res = tokio::time::timeout(self.cfg.pong_timeout, stream.next()) => res,
            };

            let msg = match next {
                Ok(Some(Ok(msg))) => msg,
                _ => break,
            };

            handle.touch();
            match msg {
                Message::Text(txt) => {
                    let Ok(frame) = serde_json::from_str::<RunnerToHub>(&txt) else {
                        continue;
                    };
                    match frame {
                        RunnerToHub::Result {
                            id,
                            ok,
                            content,
                            structured,
                            error,
                        } => {
                            if !id.starts_with(&expected_prefix) {
                                continue;
                            }
                            if let Some(job) = self.get_job(&pair_id, &id) {
                                let status = if ok {
                                    JobStatus::Ok
                                } else {
                                    JobStatus::Failed
                                };
                                job.finish(status, content, structured, error, self.as_ref());
                                if self.total_job_cache_bytes.load(Ordering::Relaxed)
                                    > self.cfg.max_job_cache_bytes
                                {
                                    self.prune();
                                }
                            }
                        }
                        RunnerToHub::Cancel { id } => {
                            if !id.starts_with(&expected_prefix) {
                                continue;
                            }
                            if let Some(job) = self.get_job(&pair_id, &id) {
                                let mut structured = Map::new();
                                structured.insert("ok".into(), Value::Bool(false));
                                job.finish(
                                    JobStatus::Cancelled,
                                    None,
                                    Some(structured),
                                    Some(JobError::new(
                                        "cancelled",
                                        "the job was cancelled; the cell may still be computing",
                                    )),
                                    self.as_ref(),
                                );
                            }
                        }
                        RunnerToHub::Progress { .. } | RunnerToHub::Auth { .. } => {}
                    }
                }
                Message::Close(_) => break,
                Message::Pong(_) | Message::Ping(_) | Message::Binary(_) => {}
            }
        }

        // Remove this runner from the session (if not already removed by revoke).
        let removed = {
            let mut runners = session.runners.write().expect("runners rwlock poisoned");
            let before = runners.len();
            runners.retain(|r| r.id != runner_id);
            runners.len() < before
        };
        if removed {
            self.metrics.active_runners.fetch_sub(1, Ordering::Relaxed);
        }
        if !self.shutdown.is_cancelled() {
            handle.request_close(1000, "connection closed");
        }
        drop(handle);
        let _ = writer_task.await;

        if session.is_empty()
            && self
                .sessions
                .remove_if(&pair_id, |_, s| s.is_empty())
                .is_some()
        {
            self.metrics.active_sessions.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

pub struct UnauthedSlot {
    relay: Arc<Relay>,
    ip: IpAddr,
    released: bool,
}

impl UnauthedSlot {
    pub fn release(&mut self) {
        if !self.released {
            self.released = true;
            if let Some(cnt) = self.relay.unauthed_ws_by_ip.get(&self.ip) {
                cnt.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
}

impl Drop for UnauthedSlot {
    fn drop(&mut self) {
        self.release();
    }
}

fn validate_advertised_tools(tools: &[ToolDefinition]) -> Result<(), &'static str> {
    if tools.len() > MAX_ADVERTISED_TOOLS {
        return Err("too many advertised tools");
    }
    let total_bytes = serde_json::to_vec(tools).map(|v| v.len()).unwrap_or(usize::MAX);
    if total_bytes > MAX_ADVERTISED_TOOLS_BYTES {
        return Err("advertised tool schema too large");
    }
    for t in tools {
        if !is_id(&t.name) || RESERVED_LOCAL_TOOLS.contains(&t.name.as_str()) {
            return Err("invalid advertised tool name");
        }
    }
    Ok(())
}
