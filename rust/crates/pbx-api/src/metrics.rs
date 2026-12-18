//! Prometheus metrics + login-rejection counters (T7 monitoring honesty).
//!
//! - GET /metrics (public, Prometheus text exposition): `pbx_fs_connected`,
//!   `pbx_registrations`, `pbx_channels`, `pbx_cdr_lag_secs`,
//!   `pbx_http_5xx_total`, `pbx_login_rejected_total`, `process_uptime_secs`
//!   (+ `pbx_db_connected` so scrapes stay 200 and stay honest when the DB
//!   is down: `pbx_cdr_lag_secs` reports `-1` = unknown, never a fake 0).
//! - GET /api/v1/auth/failures (tenant-authed): in-memory 5m/1h login
//!   rejection counters by username + IP. Process-local: resets on restart
//!   (single-replica caveat documented on the response + in docs/ops.md).
//!
//! Counter wiring and honest scope: [`record_http_status`] /
//! [`record_login_rejection`] are the choke points. Owned 503 paths
//! (system/cdr/analytics/gateways) call `record_http_status`; handler tests
//! drive the record fns directly, so the counters are covered without
//! coupling to A4 internals.
//!
//! SCOPE (not global yet): `pbx_http_5xx_total` counts *recorded* 5xx from
//! the owned 503 choke points above (+ tests) — it is a lower bound, NOT a
//! full 5xx tally. Full coverage needs one line in the final-response layer
//! (`request_log_middleware` in lib.rs — cross-track, not T7-owned):
//! `crate::metrics::record_http_status(res.status().as_u16());`
//! Likewise `pbx_login_rejected_total` counts *recorded* rejections: A4's
//! login + mfa_verify paths (auth.rs `login_rejected`, `throttled`, and the
//! `mfa_verify` handler 401s) feed `record_login_rejection`, so the series
//! is wired — but reset-abuse trips are excluded by design, so dashboard
//! alerts must still treat it as a lower bound (as with the 5xx series
//! until its middleware hook lands).

use axum::{http::StatusCode, response::IntoResponse, Extension, Json, Router};
use sea_orm::TransactionTrait;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex, OnceLock,
};

fn boot_instant() -> &'static std::time::Instant {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now)
}

static HTTP_5XX_TOTAL: AtomicU64 = AtomicU64::new(0);
static LOGIN_REJECTED_TOTAL: AtomicU64 = AtomicU64::new(0);

/// Record an HTTP response status for `pbx_http_5xx_total`. Call on every
/// final response for full coverage; current callers are the owned 503
/// choke points + tests (the global one-line hook in the request-log layer
/// is a cross-track follow-up — see module docs). Until that lands the
/// series counts owned-503-only and is a lower bound.
pub fn record_http_status(status: u16) {
    if status >= 500 {
        HTTP_5XX_TOTAL.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct FailureEvent {
    username: String,
    ip: String,
    at: std::time::Instant,
}

static FAILURES: OnceLock<Mutex<Vec<FailureEvent>>> = OnceLock::new();

fn failures() -> &'static Mutex<Vec<FailureEvent>> {
    FAILURES.get_or_init(|| Mutex::new(Vec::new()))
}

fn prune_locked(events: &mut Vec<FailureEvent>) {
    let hour_ago = std::time::Instant::now() - std::time::Duration::from_secs(3600);
    events.retain(|e| e.at > hour_ago);
    if events.len() > 4096 {
        let drop = events.len() - 4096;
        events.drain(..drop);
    }
}

/// Record one rejected login (throttled 429, bad credentials 401, cross-
/// tenant miss, unknown domain). Read by A4's `login_rejected` path and by
/// handler tests; never touches auth throttle state.
pub fn record_login_rejection(username: &str, ip: &str) {
    let mut events = failures().lock().unwrap_or_else(|e| e.into_inner());
    prune_locked(&mut events);
    events.push(FailureEvent {
        username: username.trim().to_lowercase(),
        ip: ip.to_owned(),
        at: std::time::Instant::now(),
    });
    LOGIN_REJECTED_TOTAL.fetch_add(1, Ordering::Relaxed);
}

/// (5m count, 1h count, per-username 1h, per-IP 1h, all-time total).
fn failure_windows() -> (
    usize,
    usize,
    std::collections::HashMap<String, u64>,
    std::collections::HashMap<String, u64>,
) {
    let now = std::time::Instant::now();
    let five = now - std::time::Duration::from_secs(300);
    let mut events = failures().lock().unwrap_or_else(|e| e.into_inner());
    prune_locked(&mut events);
    let mut n5m = 0usize;
    let mut by_user: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut by_ip: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for e in events.iter() {
        if e.at > five {
            n5m += 1;
        }
        *by_user.entry(e.username.clone()).or_insert(0) += 1;
        *by_ip.entry(e.ip.clone()).or_insert(0) += 1;
    }
    (n5m, events.len(), by_user, by_ip)
}

/// GET /api/v1/auth/failures — process-local rejection counters.
/// Intentionally tenant-authed with NO dedicated perm (observe-only
/// aggregates: 5m/1h counts by username + IP, all-time total; no
/// credentials or throttle state exposed). Global per-replica view, not
/// per-tenant — operators who need it gated can add a `deny_if_missing`
/// perm arm without changing the shape.
async fn auth_failures(Extension(claims): Extension<pbx_core::auth::Claims>) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &["system_view_info", "log_view", "operator_panel_view"],
    ) {
        return (s, j).into_response();
    }
    let (n5m, n1h, by_user, by_ip) = failure_windows();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "window_5m": n5m,
            "window_1h": n1h,
            "total_recorded": LOGIN_REJECTED_TOTAL.load(Ordering::Relaxed),
            "by_username_1h": by_user,
            "by_ip_1h": by_ip,
            "note": "process-local in-memory counters; reset on restart (single-replica view)",
        })),
    )
        .into_response()
}

pub fn auth_failures_router() -> Router {
    Router::new()
        .route("/api/v1/auth/failures", axum::routing::get(auth_failures))
        .layer(axum::middleware::from_fn(crate::require_tenant))
}

/// Prometheus text exposition. Always 200 (scrape must not flap):
/// degradation is expressed *in* the metrics (`pbx_db_connected 0`,
/// `pbx_cdr_lag_secs -1`, `pbx_fs_connected 0`).
///
/// No scrape cache (deliberate): every GET performs live ESL + DB probes
/// so scrapes stay honest. Keep the Prometheus `scrape_interval >= 15s`;
/// per-probe cost is bounded by the ESL TCP timeouts (~1s connect +
/// ~2.5s read per probe, see pbx-fs `esl`).
async fn metrics_text() -> impl IntoResponse {
    // Blocking ESL TCP probes must not stall a Tokio worker thread; bound
    // them with a short timeout so a scrape still answers 200 honestly.
    let fs = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::task::spawn_blocking(crate::fs_status_probe),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or_else(|| serde_json::json!({"connected": false, "error": "ESL probe timeout"}));
    let fs_connected = fs
        .get("connected")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let (regs, _) = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        crate::remaining::live_union_registration_count(),
    )
    .await
    .unwrap_or((pbx_fs::esl::mock_registrations().len(), false));
    let (channels, _) = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        crate::remaining::live_union_channel_count(),
    )
    .await
    .unwrap_or((pbx_fs::esl::mock_channels().len(), false));

    // Global (cross-tenant) CDR snapshot behind `app.domain_all` so FORCE
    // RLS on postgres does not silently zero the metric.
    let db = crate::routing_db::conn().await;
    let (db_connected, lag_secs) = match db.begin().await {
        Ok(txn) => {
            crate::routing_db::set_tenant_all(&txn).await;
            let out = match crate::cdr::cdr_lag_snapshot(&txn, None).await {
                Ok(lag) => {
                    let secs = lag
                        .latest
                        .map(|t| (chrono::Utc::now() - t).num_seconds().max(0))
                        .unwrap_or(-1);
                    (true, secs)
                }
                Err(_) => (false, -1),
            };
            let _ = txn.commit().await;
            out
        }
        Err(_) => (false, -1),
    };
    // Owned-503-only until the middleware hook lands (see module docs):
    // 503-bearing owned paths report via record_http_status at the call
    // site; this read is side-effect free.
    let body = format!(
        "# HELP pbx_fs_connected FreeSWITCH ESL connectivity (1 up, 0 down).\n\
         # TYPE pbx_fs_connected gauge\n\
         pbx_fs_connected {}\n\
         # HELP pbx_db_connected Database reachability for the API (1 up, 0 down).\n\
         # TYPE pbx_db_connected gauge\n\
         pbx_db_connected {}\n\
         # HELP pbx_registrations Live SIP registrations (live+mock union).\n\
         # TYPE pbx_registrations gauge\n\
         pbx_registrations {}\n\
         # HELP pbx_channels Live channels (live+mock union).\n\
         # TYPE pbx_channels gauge\n\
         pbx_channels {}\n\
         # HELP pbx_cdr_lag_secs Seconds since newest CDR ingested (-1 unknown/empty).\n\
         # TYPE pbx_cdr_lag_secs gauge\n\
         pbx_cdr_lag_secs {}\n\
         # HELP pbx_http_5xx_total Total recorded HTTP 5xx from owned 503 choke points (lower bound until middleware wiring lands).\n\
         # TYPE pbx_http_5xx_total counter\n\
         pbx_http_5xx_total {}\n\
         # HELP pbx_login_rejected_total Total recorded rejected logins (login + mfa_verify rejections; reset abuse excluded by design).\n\
         # TYPE pbx_login_rejected_total counter\n\
         pbx_login_rejected_total {}\n\
         # HELP process_uptime_secs API process uptime in seconds.\n\
         # TYPE process_uptime_secs gauge\n\
         process_uptime_secs {}\n",
        if fs_connected { 1 } else { 0 },
        if db_connected { 1 } else { 0 },
        regs,
        channels,
        lag_secs,
        HTTP_5XX_TOTAL.load(Ordering::Relaxed),
        LOGIN_REJECTED_TOTAL.load(Ordering::Relaxed),
        boot_instant().elapsed().as_secs(),
    );
    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        body,
    )
        .into_response()
}

pub fn metrics_router() -> Router {
    Router::new().route("/metrics", axum::routing::get(metrics_text))
}

#[cfg(test)]
mod tests {
    use super::{failure_windows, record_http_status, record_login_rejection};
    use std::sync::atomic::Ordering;

    #[test]
    fn http_5xx_counter_ignores_non_5xx() {
        let before = super::HTTP_5XX_TOTAL.load(Ordering::Relaxed);
        record_http_status(200);
        record_http_status(503);
        assert_eq!(super::HTTP_5XX_TOTAL.load(Ordering::Relaxed), before + 1);
    }

    #[test]
    fn login_rejection_windows_count_by_user_and_ip() {
        let tag = format!("t7-{}", uuid::Uuid::now_v7());
        record_login_rejection(&tag, "10.9.9.9");
        record_login_rejection(&tag, "10.9.9.9");
        let (n5m, _n1h, by_user, by_ip) = failure_windows();
        assert!(n5m >= 2);
        assert!(by_user.get(&tag).copied().unwrap_or(0) >= 2);
        assert!(by_ip.get("10.9.9.9").copied().unwrap_or(0) >= 2);
    }
}
