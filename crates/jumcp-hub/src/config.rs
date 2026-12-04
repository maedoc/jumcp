use std::net::SocketAddr;
use std::time::Duration;

use clap::Parser;
use ipnet::IpNet;
use jumcp_wire::is_id;

#[derive(Debug, Clone, Parser)]
#[command(name = "jumcp-hub", about = "jumcp.xyz MCP relay hub")]
pub struct CliArgs {
    #[arg(long, env = "JUMCP_LISTEN", default_value = "127.0.0.1:8787")]
    pub listen: SocketAddr,

    /// Canonical public base URL (e.g. https://jumcp.xyz). Prevents Host/X-Forwarded-Proto spoofing.
    #[arg(long, env = "JUMCP_PUBLIC_URL", default_value = "")]
    pub public_url: String,

    /// Database connection string (sqlite://... or postgres://...).
    #[arg(long, env = "JUMCP_DATABASE_URL", default_value = "sqlite://jumcp.db")]
    pub database_url: String,

    /// Shard prefix embedded in minted pair_id values (<shard>_<hex>) for sticky multi-node routing.
    #[arg(long, env = "JUMCP_SHARD_ID", default_value = "s1")]
    pub shard_id: String,

    /// SHA-256 leading zero bits required for POST /pair (0 disables PoW).
    #[arg(long, env = "JUMCP_POW_BITS", default_value_t = 15)]
    pub pow_bits: u32,

    /// Maximum POST /pair requests per hour per /24 (IPv4) or /64 (IPv6) bucket (0 disables).
    #[arg(long, env = "JUMCP_PAIR_RATE", default_value_t = 6)]
    pub pair_rate: u32,

    /// Maximum POST /pair/challenge requests per hour per /24 or /64 bucket (0 disables).
    #[arg(long, env = "JUMCP_CHALLENGE_RATE", default_value_t = 60)]
    pub challenge_rate: u32,

    /// Seconds before an unclaimed pair is deleted.
    #[arg(long, env = "JUMCP_PAIR_TTL", default_value_t = 86_400)]
    pub pair_ttl: u64,

    /// Seconds of inactivity before a claimed pair is deleted (0 disables).
    #[arg(long, env = "JUMCP_CLAIMED_TTL", default_value_t = 2_592_000)]
    pub claimed_ttl: u64,

    /// Runner page URL reported by site_info.
    #[arg(long, env = "JUMCP_RUNNER_URL", default_value = "")]
    pub runner_url: String,

    /// Comma-separated CIDRs trusted to set X-Real-IP / X-Forwarded-For.
    #[arg(
        long,
        env = "JUMCP_TRUSTED_PROXIES",
        default_value = "127.0.0.1/32,::1/128"
    )]
    pub trusted_proxies: String,

    /// Comma-separated allowed CORS origins (or '*').
    #[arg(long, env = "JUMCP_CORS_ORIGINS", default_value = "*")]
    pub cors_origins: String,

    /// Optional separate HTTP listen address for Prometheus /metrics (e.g. 127.0.0.1:9090).
    #[arg(long, env = "JUMCP_METRICS_LISTEN")]
    pub metrics_listen: Option<SocketAddr>,

    /// Maximum WebSocket frame size in bytes from runners.
    #[arg(long, env = "JUMCP_MAX_WS_FRAME_BYTES", default_value_t = 8 * 1024 * 1024)]
    pub max_ws_frame_bytes: usize,

    /// Global memory budget in bytes for finished job outputs cached in RAM.
    #[arg(long, env = "JUMCP_MAX_JOB_CACHE_BYTES", default_value_t = 256 * 1024 * 1024)]
    pub max_job_cache_bytes: usize,

    /// Maximum cumulative outbound (egress) bytes per unique pair_id across MCP HTTP responses
    /// and outbound runner WebSocket frames (0 disables).
    #[arg(long, env = "JUMCP_MAX_PAIR_EGRESS_BYTES", default_value_t = 0)]
    pub max_pair_egress_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    pub public_url: String,
    pub database_url: String,
    pub shard_id: String,
    pub pow_bits: u32,
    pub pair_rate: u32,
    pub challenge_rate: u32,
    pub pair_ttl: Duration,
    pub claimed_ttl: Duration,
    pub runner_url: String,
    pub trusted_proxies: Vec<IpNet>,
    pub cors_origins: String,
    pub metrics_listen: Option<SocketAddr>,
    pub max_ws_frame_bytes: usize,
    pub max_job_cache_bytes: usize,
    pub max_pair_egress_bytes: u64,

    // Internal operational limits (exposed cleanly for unit/integration tests)
    pub auth_timeout: Duration,
    pub ping_interval: Duration,
    pub pong_timeout: Duration,
    pub default_wait_ms: u64,
    pub run_wait_ms: u64,
    pub max_wait_ms: u64,
    pub job_stale: Duration,
    pub finished_job_ttl: Duration,
    pub idem_ttl: Duration,
    pub max_runners_per_pair: usize,
    pub max_unauthed_ws_per_ip: usize,
    pub max_finished_jobs_per_pair: usize,
    pub sweep_interval: Duration,
}

impl Config {
    pub fn from_cli(args: CliArgs) -> anyhow::Result<Self> {
        let shard = if args.shard_id.is_empty() {
            "s1".to_string()
        } else {
            args.shard_id
        };
        if !is_id(&shard) || shard.len() > 8 {
            anyhow::bail!("invalid shard_id: must be 1..=8 [A-Za-z0-9_-] characters");
        }

        let public_url = if args.public_url.trim().is_empty() {
            format!("http://{}", args.listen)
        } else {
            args.public_url.trim_end_matches('/').to_string()
        };

        let mut trusted_proxies = Vec::new();
        for part in args.trusted_proxies.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                trusted_proxies.push(trimmed.parse::<IpNet>()?);
            }
        }

        Ok(Self {
            listen: args.listen,
            public_url,
            database_url: args.database_url,
            shard_id: shard,
            pow_bits: args.pow_bits.min(24),
            pair_rate: args.pair_rate,
            challenge_rate: args.challenge_rate,
            pair_ttl: Duration::from_secs(args.pair_ttl),
            claimed_ttl: Duration::from_secs(args.claimed_ttl),
            runner_url: args.runner_url,
            trusted_proxies,
            cors_origins: args.cors_origins,
            metrics_listen: args.metrics_listen,
            max_ws_frame_bytes: args.max_ws_frame_bytes,
            max_job_cache_bytes: args.max_job_cache_bytes,
            max_pair_egress_bytes: args.max_pair_egress_bytes,
            auth_timeout: Duration::from_secs(10),
            ping_interval: Duration::from_secs(30),
            pong_timeout: Duration::from_secs(70),
            default_wait_ms: 8_000,
            run_wait_ms: 20_000,
            max_wait_ms: 120_000,
            job_stale: Duration::from_secs(15 * 60),
            finished_job_ttl: Duration::from_secs(5 * 60),
            idem_ttl: Duration::from_secs(10 * 60),
            max_runners_per_pair: 4,
            max_unauthed_ws_per_ip: 16,
            max_finished_jobs_per_pair: 50,
            sweep_interval: Duration::from_secs(60),
        })
    }

    pub fn test_default(public_url: impl Into<String>) -> Self {
        Self {
            listen: "127.0.0.1:0".parse().unwrap(),
            public_url: public_url.into(),
            database_url: "sqlite::memory:".into(),
            shard_id: "s1".into(),
            pow_bits: 8,
            pair_rate: 60,
            challenge_rate: 120,
            pair_ttl: Duration::from_secs(86_400),
            claimed_ttl: Duration::from_secs(2_592_000),
            runner_url: String::new(),
            trusted_proxies: vec!["127.0.0.1/32".parse().unwrap(), "::1/128".parse().unwrap()],
            cors_origins: "*".into(),
            metrics_listen: None,
            max_ws_frame_bytes: 8 * 1024 * 1024,
            max_job_cache_bytes: 32 * 1024 * 1024,
            max_pair_egress_bytes: 0,
            auth_timeout: Duration::from_secs(5),
            ping_interval: Duration::from_secs(30),
            pong_timeout: Duration::from_secs(70),
            default_wait_ms: 8_000,
            run_wait_ms: 20_000,
            max_wait_ms: 120_000,
            job_stale: Duration::from_secs(15 * 60),
            finished_job_ttl: Duration::from_secs(5 * 60),
            idem_ttl: Duration::from_secs(10 * 60),
            max_runners_per_pair: 4,
            max_unauthed_ws_per_ip: 16,
            max_finished_jobs_per_pair: 50,
            sweep_interval: Duration::from_secs(60),
        }
    }
}
