//! System info/metrics — mirrors `app/system/router.py`
//! (`/system/status`, `/system/info`, `/system/metrics`).
//!
//! Order: models → schemas → handlers.
//!
//! Live data only: hostname/load from std + /proc, process uptime from a
//! boot `Instant`, table counts from SeaORM. No static stubs.

use axum::response::IntoResponse;
use axum::{Extension as AxExtension, Json, Router};
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
use std::sync::OnceLock;
use std::time::Instant;

fn boot_instant() -> &'static Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now)
}

fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_owned())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| std::env::var("HOSTNAME").unwrap_or_else(|_| "pbx".to_owned()))
}

fn load_avg() -> Vec<f64> {
    // Parity with Python os.getloadavg() triple [1m,5m,15m] (app/system/service.py).
    // Frontend System.tsx does loadAvg.map — never return bare number or null.
    // Fallback [0,0,0] when /proc/loadavg unreadable.
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| {
            let vals: Vec<f64> = s
                .split_whitespace()
                .take(3)
                .filter_map(|p| p.parse().ok())
                .collect();
            if vals.len() == 3 {
                Some(vals)
            } else {
                None
            }
        })
        .unwrap_or(vec![0.0, 0.0, 0.0])
}

fn mem_kb() -> Option<(u64, u64)> {
    // (total_kb, available_kb) from /proc/meminfo.
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mut total = None;
    let mut avail = None;
    for line in s.lines() {
        if let Some(v) = line.strip_prefix("MemTotal:") {
            total = v.split_whitespace().next()?.parse().ok();
        } else if let Some(v) = line.strip_prefix("MemAvailable:") {
            avail = v.split_whitespace().next()?.parse().ok();
        }
    }
    Some((total?, avail?))
}

async fn metrics_body(claims: &pbx_core::auth::Claims) -> Result<serde_json::Value, String> {
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(claims);
    // Concrete per-table counts (sqlite + postgres portable). No silent
    // zeros: any DB failure surfaces as 503 `{detail}` (T7 honesty).
    let extensions_n = pbx_db::entities::extensions::Entity::find()
        .filter(pbx_db::entities::extensions::Column::DomainId.eq(domain))
        .count(db)
        .await
        .map_err(|e| format!("extensions count failed: {e}"))?;
    let devices_n = pbx_db::entities::devices::Entity::find()
        .filter(pbx_db::entities::devices::Column::DomainId.eq(domain))
        .count(db)
        .await
        .map_err(|e| format!("devices count failed: {e}"))?;
    let gateways_n = pbx_db::entities::gateways::Entity::find()
        .filter(pbx_db::entities::gateways::Column::DomainId.eq(domain))
        .count(db)
        .await
        .map_err(|e| format!("gateways count failed: {e}"))?;
    let sip_n = pbx_db::entities::sip_profiles::Entity::find()
        .filter(pbx_db::entities::sip_profiles::Column::DomainId.eq(domain))
        .count(db)
        .await
        .map_err(|e| format!("sip_profiles count failed: {e}"))?;
    let cdr_n = pbx_db::entities::cdr::Entity::find()
        .filter(pbx_db::entities::cdr::Column::DomainId.eq(domain))
        .count(db)
        .await
        .map_err(|e| format!("cdr count failed: {e}"))?;
    let (mem_total, mem_avail) = mem_kb().unwrap_or((0, 0));
    Ok(serde_json::json!({
        "hostname": hostname(),
        "load_avg": load_avg(),
        "uptime_secs": boot_instant().elapsed().as_secs(),
        "memory_kb": {"total": mem_total, "available": mem_avail},
        "tables": {
            "extensions": extensions_n,
            "devices": devices_n,
            "gateways": gateways_n,
            "sip_profiles": sip_n,
            "cdr": cdr_n,
        },
    }))
}

fn db_unavailable(detail: String) -> axum::response::Response {
    crate::metrics::record_http_status(503);
    (
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({"detail": detail})),
    )
        .into_response()
}

fn deny_system(claims: &pbx_core::auth::Claims) -> Option<axum::response::Response> {
    crate::tenant::deny_if_missing_any(
        claims,
        &[
            "system_view_info",
            "system_view_cpu",
            "system_view_ram",
            "system_view_database",
            "operator_panel_view",
        ],
    )
    .map(|(s, j)| (s, j).into_response())
}

async fn system_metrics(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some(r) = deny_system(&claims) {
        return r;
    }
    let mut body = match metrics_body(&claims).await {
        Ok(b) => b,
        Err(detail) => return db_unavailable(detail),
    };
    body["_links"] = serde_json::json!({
        "self": {"href": "/api/v1/system/metrics"},
        "info": {"href": "/api/v1/system/info"},
    });
    Json(body).into_response()
}

async fn system_info(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some(r) = deny_system(&claims) {
        return r;
    }
    let mut body = match metrics_body(&claims).await {
        Ok(b) => b,
        Err(detail) => return db_unavailable(detail),
    };
    body["version"] = serde_json::json!(env!("CARGO_PKG_VERSION"));
    body["crates"] = serde_json::json!({
        "pbx-api": env!("CARGO_PKG_VERSION"),
        "pbx-db": "0.1.0",
        "pbx-fs": "0.1.0",
        "pbx-core": "0.1.0",
    });
    body["os"] = serde_json::json!(std::env::consts::OS);
    body["arch"] = serde_json::json!(std::env::consts::ARCH);
    body["_links"] = serde_json::json!({
        "self": {"href": "/api/v1/system/info"},
        "metrics": {"href": "/api/v1/system/metrics"},
        "status": {"href": "/api/v1/system/status"},
    });
    Json(body).into_response()
}

async fn system_status(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some(r) = deny_system(&claims) {
        return r;
    }
    // Reuse the honest FS probe shape (connected flag, never stubbed "ok").
    let fs = crate::fs_status_probe();
    let metrics = match metrics_body(&claims).await {
        Ok(b) => b,
        Err(detail) => return db_unavailable(detail),
    };
    Json(serde_json::json!({
        "freeswitch": fs,
        "system": {
            "hostname": metrics.get("hostname"),
            "load_avg": metrics.get("load_avg"),
            "uptime_secs": metrics.get("uptime_secs"),
            "memory_kb": metrics.get("memory_kb"),
        },
        "tables": metrics.get("tables"),
        "_links": {
            "self": {"href": "/api/v1/system/status"},
            "info": {"href": "/api/v1/system/info"},
            "metrics": {"href": "/api/v1/system/metrics"},
        },
    }))
    .into_response()
}

pub fn system_router() -> Router {
    Router::new()
        .route("/api/v1/system/status", axum::routing::get(system_status))
        .route("/api/v1/system/info", axum::routing::get(system_info))
        .route("/api/v1/system/metrics", axum::routing::get(system_metrics))
        .route("/api/v1/system/upgrade", axum::routing::get(system_upgrade))
        .route("/api/v1/system/events", axum::routing::get(system_events))
        .layer(axum::middleware::from_fn(crate::require_tenant))
}

/// Upgrade status (core:upgrade parity): the Rust port migrates on boot
/// (`migrate_on_boot`), so there are no pending `upgrade/*.php` steps.
/// Reports the running crate version as the schema baseline.
#[tracing::instrument]
async fn system_upgrade(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some((s, j)) =
        crate::tenant::deny_if_missing_any(&claims, &["upgrade_schema", "system_view_info"])
    {
        return (s, j).into_response();
    }
    Json(serde_json::json!({
        "boot_migrate": true,
        "pending": false,
        "version": env!("CARGO_PKG_VERSION"),
        "note": "schema migrates on boot; legacy upgrade/*.php scripts have no REST equivalent",
        "_links": {"self": {"href": "/api/v1/system/upgrade"}},
    }))
    .into_response()
}

/// Events status (core:events parity): live FreeSWITCH event-socket
/// reachability plus the recent `event_guard_logs` volume. No stubbed "ok".
async fn system_events(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some((s, j)) =
        crate::tenant::deny_if_missing_any(&claims, &["event_guard_view", "system_view_info"])
    {
        return (s, j).into_response();
    }
    let fs = crate::fs_status_probe();
    let db = crate::routing_db::conn().await;
    let guard_n = match pbx_db::entities::event_guard_logs::Entity::find()
        .count(db)
        .await
    {
        Ok(n) => n,
        Err(e) => return db_unavailable(format!("event_guard_logs count failed: {e}")),
    };
    Json(serde_json::json!({
        "transport": "esl",
        "freeswitch": fs,
        "event_guard_logs": guard_n,
        "_links": {"self": {"href": "/api/v1/system/events"}},
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::db_unavailable;
    use axum::response::IntoResponse;

    #[test]
    fn db_unavailable_is_503() {
        let res = db_unavailable("extensions count failed: boom".to_owned());
        assert_eq!(
            res.into_response().status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
