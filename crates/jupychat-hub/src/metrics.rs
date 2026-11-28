use std::fmt::Write;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

#[derive(Default)]
pub struct Metrics {
    pub active_runners: AtomicI64,
    pub active_sessions: AtomicI64,
    pub jobs_in_flight: AtomicI64,
    pub job_cache_bytes: AtomicI64,

    pub pairs_created: AtomicU64,
    pub pairs_revoked: AtomicU64,
    pub pairs_rotated: AtomicU64,
    pub pow_rejected: AtomicU64,
    pub rate_limited: AtomicU64,
    pub auth_failed: AtomicU64,
    pub jobs_dispatched: AtomicU64,
    pub jobs_completed: AtomicU64,
    pub jobs_failed: AtomicU64,
    pub jobs_cancelled: AtomicU64,
    pub jobs_dropped_write: AtomicU64,

    // Simple duration buckets (ms): <=50, <=250, <=1000, <=5000, <=20000, +Inf
    pub job_dur_le_50ms: AtomicU64,
    pub job_dur_le_250ms: AtomicU64,
    pub job_dur_le_1s: AtomicU64,
    pub job_dur_le_5s: AtomicU64,
    pub job_dur_le_20s: AtomicU64,
    pub job_dur_inf: AtomicU64,
}

impl Metrics {
    pub fn observe_job_duration(&self, d: Duration) {
        let ms = d.as_millis();
        if ms <= 50 {
            self.job_dur_le_50ms.fetch_add(1, Ordering::Relaxed);
        }
        if ms <= 250 {
            self.job_dur_le_250ms.fetch_add(1, Ordering::Relaxed);
        }
        if ms <= 1_000 {
            self.job_dur_le_1s.fetch_add(1, Ordering::Relaxed);
        }
        if ms <= 5_000 {
            self.job_dur_le_5s.fetch_add(1, Ordering::Relaxed);
        }
        if ms <= 20_000 {
            self.job_dur_le_20s.fetch_add(1, Ordering::Relaxed);
        }
        self.job_dur_inf.fetch_add(1, Ordering::Relaxed);
    }

    pub fn render_prometheus(&self) -> String {
        let mut s = String::with_capacity(1024);
        let _ = writeln!(s, "# TYPE jupychat_active_runners gauge");
        let _ = writeln!(
            s,
            "jupychat_active_runners {}",
            self.active_runners.load(Ordering::Relaxed)
        );
        let _ = writeln!(s, "# TYPE jupychat_active_sessions gauge");
        let _ = writeln!(
            s,
            "jupychat_active_sessions {}",
            self.active_sessions.load(Ordering::Relaxed)
        );
        let _ = writeln!(s, "# TYPE jupychat_jobs_in_flight gauge");
        let _ = writeln!(
            s,
            "jupychat_jobs_in_flight {}",
            self.jobs_in_flight.load(Ordering::Relaxed)
        );
        let _ = writeln!(s, "# TYPE jupychat_job_cache_bytes gauge");
        let _ = writeln!(
            s,
            "jupychat_job_cache_bytes {}",
            self.job_cache_bytes.load(Ordering::Relaxed)
        );

        let counters = [
            ("jupychat_pairs_created_total", &self.pairs_created),
            ("jupychat_pairs_revoked_total", &self.pairs_revoked),
            ("jupychat_pairs_rotated_total", &self.pairs_rotated),
            ("jupychat_pow_rejected_total", &self.pow_rejected),
            ("jupychat_rate_limited_total", &self.rate_limited),
            ("jupychat_auth_failed_total", &self.auth_failed),
            ("jupychat_jobs_dispatched_total", &self.jobs_dispatched),
            ("jupychat_jobs_completed_total", &self.jobs_completed),
            ("jupychat_jobs_failed_total", &self.jobs_failed),
            ("jupychat_jobs_cancelled_total", &self.jobs_cancelled),
            ("jupychat_jobs_dropped_write_total", &self.jobs_dropped_write),
        ];
        for (name, c) in counters {
            let _ = writeln!(s, "# TYPE {name} counter");
            let _ = writeln!(s, "{name} {}", c.load(Ordering::Relaxed));
        }

        let _ = writeln!(s, "# TYPE jupychat_job_duration_ms histogram");
        let _ = writeln!(
            s,
            "jupychat_job_duration_ms_bucket{{le=\"50\"}} {}",
            self.job_dur_le_50ms.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            s,
            "jupychat_job_duration_ms_bucket{{le=\"250\"}} {}",
            self.job_dur_le_250ms.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            s,
            "jupychat_job_duration_ms_bucket{{le=\"1000\"}} {}",
            self.job_dur_le_1s.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            s,
            "jupychat_job_duration_ms_bucket{{le=\"5000\"}} {}",
            self.job_dur_le_5s.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            s,
            "jupychat_job_duration_ms_bucket{{le=\"20000\"}} {}",
            self.job_dur_le_20s.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            s,
            "jupychat_job_duration_ms_bucket{{le=\"+Inf\"}} {}",
            self.job_dur_inf.load(Ordering::Relaxed)
        );
        s
    }
}
