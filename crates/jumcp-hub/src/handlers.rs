use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{ConnectInfo, DefaultBodyLimit, Query, State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use jumcp_wire::{
    is_id, is_token, random_hex, PairChallengeResponse, PairResponse, RotateResponse, SERVER_NAME,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tower_http::cors::{Any, CorsLayer};
use tower_http::set_header::SetResponseHeaderLayer;

use crate::config::Config;
use crate::guard::{chrono_now_ms, client_ip, family_bucket, PairGuard};
use crate::mcp::{extract_bearer, handle_mcp_bearer, handle_mcp_path, QUOTA_HARD_GRACE_BYTES};
use crate::metrics::Metrics;
use crate::relay::Relay;
use crate::store::CachedPairStore;

pub struct AppState {
    pub cfg: Arc<Config>,
    pub guard: Arc<PairGuard>,
    pub store: Arc<CachedPairStore>,
    pub relay: Arc<Relay>,
    pub metrics: Arc<Metrics>,
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let cors = build_cors(&state.cfg.cors_origins);

    let pair_routes = Router::new()
        .route("/pair/challenge", post(handle_challenge))
        .route("/pair", post(handle_pair))
        .route("/pair/revoke", post(handle_revoke))
        .route("/pair/rotate", post(handle_rotate))
        .layer(DefaultBodyLimit::max(16 * 1024));

    let mcp_routes = Router::new()
        .route("/mcp/{pair}", post(handle_mcp_bearer))
        .route("/mcp/{pair}/{token}", post(handle_mcp_path))
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024));

    Router::new()
        .route("/health", get(handle_health))
        .route("/run", get(handle_run))
        .merge(pair_routes)
        .merge(mcp_routes)
        .fallback(handle_not_found)
        .with_state(state)
        .layer(cors)
        .layer(SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ))
}

pub fn build_metrics_router(metrics: Arc<Metrics>) -> Router {
    Router::new().route(
        "/metrics",
        get(move || {
            let m = Arc::clone(&metrics);
            async move {
                (
                    [(
                        header::CONTENT_TYPE,
                        "text/plain; version=0.0.4; charset=utf-8",
                    )],
                    m.render_prometheus(),
                )
            }
        }),
    )
}

fn build_cors(origins: &str) -> CorsLayer {
    let base = CorsLayer::new()
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION]);

    let trimmed = origins.trim();
    if trimmed.is_empty() || trimmed == "*" {
        return base.allow_origin(Any);
    }
    let parsed: Vec<HeaderValue> = trimmed
        .split(',')
        .filter_map(|o| HeaderValue::from_str(o.trim()).ok())
        .collect();
    if parsed.is_empty() {
        base.allow_origin(Any)
    } else {
        base.allow_origin(parsed)
    }
}

async fn handle_not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

async fn handle_health() -> impl IntoResponse {
    Json(json!({
        "ok": true,
        "now": chrono_now_ms(),
        "service": SERVER_NAME,
    }))
}

#[derive(Deserialize, Default)]
struct ChallengeBody {
    #[serde(default)]
    bits: Option<u32>,
}

async fn handle_challenge(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Option<Json<ChallengeBody>>,
) -> Response {
    if state.cfg.challenge_rate > 0 {
        let ip = client_ip(peer.ip(), &headers, &state.cfg.trusted_proxies);
        let bucket = family_bucket(ip);
        if let Err(retry_after) = state.guard.check_rate(
            "challenge",
            &bucket,
            state.cfg.challenge_rate,
            Duration::from_secs(3600),
        ) {
            state.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
            return rate_limit_response(retry_after);
        }
    }

    let requested = body.and_then(|b| b.bits).unwrap_or(0);
    let bits = if state.cfg.pow_bits == 0 {
        0
    } else if requested > state.cfg.pow_bits && requested <= 24 {
        requested
    } else {
        state.cfg.pow_bits
    };

    if bits == 0 {
        return (
            StatusCode::OK,
            Json(PairChallengeResponse {
                nonce: None,
                bits: 0,
                expires: None,
            }),
        )
            .into_response();
    }

    let Some((nonce, expires)) = state.guard.challenge(bits) else {
        state.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "5")],
            Json(json!({ "error": "server_busy" })),
        )
            .into_response();
    };
    (
        StatusCode::OK,
        Json(PairChallengeResponse {
            nonce: Some(nonce),
            bits,
            expires: Some(expires),
        }),
    )
        .into_response()
}

#[derive(Deserialize)]
struct PairBody {
    #[serde(default)]
    label: String,
    #[serde(default)]
    nonce: String,
    #[serde(default)]
    solution: String,
}

async fn handle_pair(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<PairBody>,
) -> Response {
    if state.cfg.pair_rate > 0 {
        let ip = client_ip(peer.ip(), &headers, &state.cfg.trusted_proxies);
        let bucket = family_bucket(ip);
        if let Err(retry_after) = state.guard.check_rate(
            "pair",
            &bucket,
            state.cfg.pair_rate,
            Duration::from_secs(3600),
        ) {
            state.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
            return rate_limit_response(retry_after);
        }
    }

    if state.cfg.pow_bits > 0 {
        if body.nonce.is_empty() || body.solution.is_empty() {
            state.metrics.pow_rejected.fetch_add(1, Ordering::Relaxed);
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "proof_of_work_required" })),
            )
                .into_response();
        }
        if let Err(reason) = state
            .guard
            .spend(&body.nonce, &body.solution, state.cfg.pow_bits)
        {
            state.metrics.pow_rejected.fetch_add(1, Ordering::Relaxed);
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "proof_of_work_failed", "reason": reason })),
            )
                .into_response();
        }
    }

    let label: String = body.label.chars().take(128).collect();
    let pair_id = format!("{}_{}", state.cfg.shard_id, random_hex(8));
    let runner_token = random_hex(32);
    let mcp_token = random_hex(32);

    match state
        .store
        .create(&pair_id, &runner_token, &mcp_token, &label)
        .await
    {
        Ok(true) => {}
        _ => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "pair_init_failed" })),
            )
                .into_response();
        }
    }

    state.metrics.pairs_created.fetch_add(1, Ordering::Relaxed);
    let origin = &state.cfg.public_url;
    let ws_origin = ws_scheme(origin);

    (
        StatusCode::CREATED,
        Json(PairResponse {
            mcp_url: format!("{origin}/mcp/{pair_id}/{mcp_token}"),
            mcp_url_bearer: format!("{origin}/mcp/{pair_id}"),
            runner_ws: format!("{ws_origin}/run?pair={pair_id}"),
            runner_url: state.cfg.runner_url.clone(),
            pair_id,
            runner_token,
            mcp_token,
        }),
    )
        .into_response()
}

#[derive(Deserialize, Default)]
struct PairRef {
    #[serde(default)]
    pair_id: String,
    #[serde(default)]
    pair: String,
}

async fn handle_revoke(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<PairRef>,
    body: Option<Json<PairRef>>,
) -> Response {
    if state.cfg.challenge_rate > 0 {
        let ip = client_ip(peer.ip(), &headers, &state.cfg.trusted_proxies);
        let bucket = family_bucket(ip);
        if let Err(retry_after) = state.guard.check_rate(
            "manage",
            &bucket,
            state.cfg.challenge_rate,
            Duration::from_secs(3600),
        ) {
            state.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
            return rate_limit_response(retry_after);
        }
    }
    let Some((pair_id, token)) = extract_pair_auth(&headers, &query, body.as_ref().map(|b| &b.0)) else {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))).into_response();
    };
    if !state.store.verify_runner(&pair_id, &token).await.unwrap_or(false) {
        state.metrics.auth_failed.fetch_add(1, Ordering::Relaxed);
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))).into_response();
    }

    match state.store.revoke(&pair_id).await {
        Ok(true) => {
            state.metrics.pairs_revoked.fetch_add(1, Ordering::Relaxed);
            state.relay.revoke_pair_connections(&pair_id);
            (StatusCode::OK, Json(json!({ "ok": true, "pair_id": pair_id }))).into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, Json(json!({ "error": "not_found" }))).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "internal_error" })),
        )
            .into_response(),
    }
}

async fn handle_rotate(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<PairRef>,
    body: Option<Json<PairRef>>,
) -> Response {
    if state.cfg.challenge_rate > 0 {
        let ip = client_ip(peer.ip(), &headers, &state.cfg.trusted_proxies);
        let bucket = family_bucket(ip);
        if let Err(retry_after) = state.guard.check_rate(
            "manage",
            &bucket,
            state.cfg.challenge_rate,
            Duration::from_secs(3600),
        ) {
            state.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
            return rate_limit_response(retry_after);
        }
    }
    let Some((pair_id, token)) = extract_pair_auth(&headers, &query, body.as_ref().map(|b| &b.0)) else {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))).into_response();
    };
    if !state.store.verify_runner(&pair_id, &token).await.unwrap_or(false) {
        state.metrics.auth_failed.fetch_add(1, Ordering::Relaxed);
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))).into_response();
    }

    let new_mcp_token = random_hex(32);
    match state.store.rotate_mcp_token(&pair_id, &new_mcp_token).await {
        Ok(true) => {
            state.metrics.pairs_rotated.fetch_add(1, Ordering::Relaxed);
            let origin = &state.cfg.public_url;
            let resp = RotateResponse {
                mcp_url: format!("{origin}/mcp/{pair_id}/{new_mcp_token}"),
                mcp_url_bearer: format!("{origin}/mcp/{pair_id}"),
                mcp_token: new_mcp_token,
            };
            if let Ok(bytes) = serde_json::to_vec(&resp) {
                let n = bytes.len() as u64;
                state.store.record_egress(&pair_id, n);
                state.metrics.egress_bytes.fetch_add(n, Ordering::Relaxed);
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/json")],
                    bytes,
                )
                    .into_response()
            } else {
                (StatusCode::OK, Json(resp)).into_response()
            }
        }
        Ok(false) => (StatusCode::NOT_FOUND, Json(json!({ "error": "not_found" }))).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "internal_error" })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct RunQuery {
    #[serde(default)]
    pair: String,
}

async fn handle_run(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<RunQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if !is_id(&q.pair) {
        return (StatusCode::BAD_REQUEST, "bad pair").into_response();
    }
    let ip = client_ip(peer.ip(), &headers, &state.cfg.trusted_proxies);
    if state.cfg.challenge_rate > 0 {
        let bucket = family_bucket(ip);
        let run_limit = state.cfg.challenge_rate.saturating_mul(2).max(120);
        if let Err(retry_after) = state
            .guard
            .check_rate("run", &bucket, run_limit, Duration::from_secs(3600))
        {
            state.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
            return rate_limit_response(retry_after);
        }
    }
    let exists = matches!(state.store.get(&q.pair).await, Ok(Some(rec)) if rec.revoked_at.is_none());
    if !exists {
        return (StatusCode::UNAUTHORIZED, "unknown pair").into_response();
    }
    let limit = state.cfg.max_pair_egress_bytes;
    if limit > 0
        && state.store.egress_bytes(&q.pair) >= limit.saturating_add(QUOTA_HARD_GRACE_BYTES)
    {
        state.metrics.quota_rejected.fetch_add(1, Ordering::Relaxed);
        return (StatusCode::TOO_MANY_REQUESTS, "pair egress quota exceeded").into_response();
    }

    let Some(slot) = state.relay.try_acquire_unauthed_slot(ip) else {
        return (StatusCode::TOO_MANY_REQUESTS, "too many pending connections").into_response();
    };

    let relay = Arc::clone(&state.relay);
    let store = Arc::clone(&state.store);
    let pair_id = q.pair;
    let max_frame = state.cfg.max_ws_frame_bytes;

    ws.max_message_size(max_frame)
        .max_frame_size(max_frame)
        .on_upgrade(move |socket| async move {
            relay.serve_runner(store, socket, pair_id, slot).await;
        })
}

fn extract_pair_auth(
    headers: &HeaderMap,
    query: &PairRef,
    body: Option<&PairRef>,
) -> Option<(String, String)> {
    let token = extract_bearer(headers).unwrap_or("");
    if !is_token(token) {
        return None;
    }
    let pair_id = body
        .map(|b| {
            if !b.pair_id.is_empty() {
                b.pair_id.as_str()
            } else {
                b.pair.as_str()
            }
        })
        .filter(|s| !s.is_empty())
        .or({
            if !query.pair_id.is_empty() {
                Some(query.pair_id.as_str())
            } else if !query.pair.is_empty() {
                Some(query.pair.as_str())
            } else {
                None
            }
        })?;
    if !is_id(pair_id) {
        return None;
    }
    Some((pair_id.to_string(), token.to_string()))
}

fn rate_limit_response(retry_after: u64) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, retry_after.to_string())],
        Json(Value::Object(
            [
                ("error".to_string(), json!("rate_limited")),
                ("retry_after".to_string(), json!(retry_after)),
            ]
            .into_iter()
            .collect(),
        )),
    )
        .into_response()
}

fn ws_scheme(origin: &str) -> String {
    if let Some(rest) = origin.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = origin.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        format!("ws://{origin}")
    }
}
