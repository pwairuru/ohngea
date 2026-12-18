//! Kubernetes / load-balancer readiness probe (T7 monitoring honesty).
//!
//! GET /api/v1/readyz: DB `SELECT 1` + the FreeSWITCH ESL probe combined.
//! 200 only when **both** are healthy, else 503 — so the LB stops sending
//! traffic when the API cannot serve. Unauthenticated (like `/health`);
//! safe to scrape: no tenant data, no row reads.
//!
//! `/health` semantics are deliberately unchanged (always 200 liveness):
//! liveness = "process alive", readiness = "can serve".
//!
//! Rollout: keep existing `/health` LB checks until every replica serves
//! `/api/v1/readyz`, then switch LB readiness to readyz — never use
//! readyz for auto-restart (it 503s when FS is down even though the API
//! process itself is healthy; that means "stop routing here", not
//! "restart me").

use axum::{http::StatusCode, response::IntoResponse, Json, Router};
use sea_orm::ConnectionTrait;

/// DB liveness: a bare `SELECT 1` (no tables, works on sqlite + postgres;
/// fails on a dead pool / refused connection — never a faked "ok").
async fn db_ok() -> bool {
    let db = crate::routing_db::conn().await;
    db.execute_unprepared("SELECT 1").await.is_ok()
}

async fn readyz() -> impl IntoResponse {
    let db_healthy = db_ok().await;
    // Run the blocking ESL probe off the Tokio worker and bound it so a hung
    // switch cannot stall readiness beyond 3s; timeout reports not-ready.
    let fs = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::task::spawn_blocking(crate::fs_status_probe),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or_else(|| serde_json::json!({"connected": false, "error": "ESL probe timeout"}));
    let fs_healthy = fs
        .get("connected")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let ready = db_healthy && fs_healthy;
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(serde_json::json!({
            "ready": ready,
            "db": {"ok": db_healthy},
            "freeswitch": fs,
        })),
    )
        .into_response()
}

pub fn readiness_router() -> Router {
    Router::new().route("/api/v1/readyz", axum::routing::get(readyz))
}

#[cfg(test)]
mod tests {
    use super::db_ok;

    #[tokio::test]
    async fn db_select_1_succeeds_on_test_db() {
        assert!(db_ok().await, "SELECT 1 must succeed on the test DB");
    }
}
