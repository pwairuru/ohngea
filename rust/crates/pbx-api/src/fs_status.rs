//! FreeSWITCH + SIP-profile status — mirrors
//! `app/freeswitch/status_router.py` (`/freeswitch/status`,
//! `/sip_profiles/status`).
//!
//! Order: models → schemas → handlers → esl.
//!
//! esl: `RealEs::from_env` with graceful mock fallback. `connected` is
//! honest: true only when a real ESL round-trip succeeds, false otherwise.
//! Probes are live on every call (no cache — same no-cache rule as
//! `/metrics`; keep scrapes/polls >= 15s apart).

use axum::{http::StatusCode, response::IntoResponse, Extension as AxExtension, Json, Router};
use pbx_fs::esl::{is_connected_body, strip_esl_body, truncate_head, EsClient, RealEs};
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter};

fn esl() -> RealEs {
    RealEs::from_env()
}

/// Honest connectivity probe: real TCP round-trip only. `latency_ms` is the
/// measured `try_api("status")` wall time (never a hardcoded 0); `None`
/// when FS is unreachable or answered garbage.
fn probe_connected() -> (bool, Option<u64>, Option<String>) {
    let client = esl();
    let start = std::time::Instant::now();
    let resp = client.try_api("status");
    let elapsed_ms = start.elapsed().as_millis() as u64;
    match resp {
        Some(body) => {
            let body = strip_esl_body(&body);
            if is_connected_body(body) {
                (true, Some(elapsed_ms), None)
            } else {
                (false, None, Some(truncate_head(body, 300)))
            }
        }
        None => (
            false,
            None,
            Some(format!(
                "ESL {}:{} unreachable (mock fallback)",
                client.host, client.port
            )),
        ),
    }
}

pub(crate) fn fs_status_probe() -> serde_json::Value {
    fs_status_body()
}

fn fs_status_body() -> serde_json::Value {
    let client = esl();
    let (connected, latency_ms, error) = probe_connected();
    serde_json::json!({
        "connected": connected,
        "host": client.host,
        "port": client.port,
        "latency_ms": latency_ms,
        "error": error,
        "timestamp": chrono::Utc::now().to_rfc3339(),
    })
}

async fn freeswitch_status(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "system_status_sofia_status",
            "operator_panel_view",
            "system_view_info",
        ],
    ) {
        return (s, j).into_response();
    }
    Json(fs_status_body()).into_response()
}

async fn sip_profiles_status(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "sip_profile_view",
            "system_status_sofia_status",
            "operator_panel_view",
        ],
    ) {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let profiles = pbx_db::entities::sip_profiles::Entity::find()
        .filter(pbx_db::entities::sip_profiles::Column::DomainId.eq(domain))
        .all(db)
        .await
        .unwrap_or_default();

    let client = esl();
    let (connected, _, err) = probe_connected();
    // Parse sofia map only when FS is really up (mock transport yields no
    // profiles → everything UNKNOWN, matching Python's FS-down branch).
    let sofia_map = if connected {
        client.sofia_status()
    } else {
        std::collections::HashMap::new()
    };

    // Lowercase index built once: per-profile fallback was O(P*S).
    let sofia_lower: std::collections::HashMap<String, &String> = sofia_map
        .iter()
        .map(|(k, v)| (k.to_lowercase(), v))
        .collect();
    let data: Vec<serde_json::Value> = profiles
        .iter()
        .map(|p| {
            let state = sofia_map.get(&p.name).cloned().or_else(|| {
                sofia_lower
                    .get(&p.name.to_lowercase())
                    .map(|v| (*v).clone())
            });
            let fs_state = state.unwrap_or_else(|| "UNKNOWN".to_owned());
            let running = fs_state == "RUNNING";
            serde_json::json!({
                "sip_profile_uuid": p.sip_profile_uuid.to_string(),
                "name": p.name,
                "sip_port": p.sip_port,
                "enabled": p.enabled,
                "fs_state": fs_state,
                "running": running,
            })
        })
        .collect();

    Json(serde_json::json!({
        "connected": connected,
        "error": if connected { None } else { err },
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "profiles": data,
    }))
    .into_response()
}

pub fn fs_status_router() -> Router {
    Router::new()
        .route(
            "/api/v1/freeswitch/status",
            axum::routing::get(freeswitch_status),
        )
        .route(
            "/api/v1/sip_profiles/status",
            axum::routing::get(sip_profiles_status),
        )
        .route(
            "/api/v1/gateways/status",
            axum::routing::get(gateways_status),
        )
        .layer(axum::middleware::from_fn(crate::require_tenant))
}

/// Parse a `sofia status gateway <name>` reply into a reg-state token.
/// Tolerant + case-insensitive: prefers an explicit `State:` line, falls
/// back to a whole-body scan. Mock-fallback replies (`+OK(mock-fallback)`)
/// carry no state → `UNKNOWN`, never a fake `REGISTERED`.
pub(crate) fn parse_gateway_state(reply: &str) -> &'static str {
    if reply.contains("mock-fallback") {
        return "UNKNOWN";
    }
    fn scan(s: &str) -> Option<&'static str> {
        // Order matters: `unregistered` contains `registered`/`reged`.
        if s.contains("unreg") || s.contains("noreg") || s.contains("expired") {
            return Some("UNREGISTERED");
        }
        if s.contains("fail") {
            return Some("FAILED");
        }
        if s.contains("down") {
            return Some("DOWN");
        }
        if s.contains("registering") || s.contains("trying") || s.contains("progress") {
            return Some("REGISTERING");
        }
        if s.contains("reged") || s.contains("registered") {
            return Some("REGISTERED");
        }
        None
    }
    let lower = reply.to_lowercase();
    if let Some(line) = lower.lines().find(|l| l.contains("state")) {
        if let Some(st) = scan(line) {
            return st;
        }
    }
    scan(&lower).unwrap_or("UNKNOWN")
}

/// GET /api/v1/gateways/status — per-gateway reg state via read-only
/// `sofia status gateway <name>` over ESL (never reload/rescan/kill).
/// DB failure → 503 `{detail}` (never silent empty); FS down → every row
/// `UNKNOWN` with top-level `connected: false`.
/// Fleet note: gateway probes run SEQUENTIALLY, one `try_api` per row —
/// each bounded by the ESL TCP timeouts (~1s connect + ~2.5s read, see
/// pbx-fs `esl`), so a large fleet adds ~3.5s worst case per gateway.
/// Keep gateway counts small or poll sparingly; a timeout degrades that
/// row to `UNKNOWN`, never the whole response.
async fn gateways_status(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "gateway_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(e) => {
            crate::metrics::record_http_status(503);
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"detail": format!("db unavailable: {e}")})),
            )
                .into_response();
        }
    };
    // Same scope as the gateways list: own tenant rows, plus global
    // (NULL-domain) rows for `gateway_domain` holders.
    let domain = crate::routing_db::domain(&claims);
    let mut sel = pbx_db::entities::gateways::Entity::find();
    if crate::tenant::sees_domain_nulls(&claims, "gateway_domain") {
        sel = sel.filter(
            Condition::any()
                .add(pbx_db::entities::gateways::Column::DomainId.eq(domain))
                .add(pbx_db::entities::gateways::Column::DomainId.is_null()),
        );
    } else {
        sel = sel.filter(pbx_db::entities::gateways::Column::DomainId.eq(domain));
    }
    let rows = match sel.all(&txn).await {
        Ok(r) => r,
        Err(e) => {
            crate::metrics::record_http_status(503);
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"detail": format!("gateways query failed: {e}")})),
            )
                .into_response();
        }
    };
    let _ = txn.commit().await;
    let client = esl();
    let (connected, _, _) = probe_connected();
    let data: Vec<serde_json::Value> = rows
        .iter()
        .map(|g| {
            let reg_state = if connected {
                match client.try_api(&format!("sofia status gateway {}", g.gateway)) {
                    Some(reply) => parse_gateway_state(&reply).to_owned(),
                    None => "UNKNOWN".to_owned(),
                }
            } else {
                "UNKNOWN".to_owned()
            };
            serde_json::json!({
                "gateway": g.gateway,
                "gateway_uuid": g.gateway_uuid.to_string(),
                "profile": g.profile,
                "enabled": g.enabled,
                "reg_state": reg_state,
            })
        })
        .collect();
    let total = data.len();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "data": data,
            "total": total,
            "connected": connected,
            "timestamp": chrono::Utc::now().to_rfc3339(),
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::parse_gateway_state;

    #[test]
    fn gateway_state_parses_reged_line() {
        let reply = "Gateway foo\nState: REGED\n";
        assert_eq!(parse_gateway_state(reply), "REGISTERED");
    }

    #[test]
    fn gateway_state_unregistered_wins_over_registered_substring() {
        let reply = "State: UNREGISTERED (expired)";
        assert_eq!(parse_gateway_state(reply), "UNREGISTERED");
    }

    #[test]
    fn gateway_state_mock_fallback_is_unknown() {
        assert_eq!(
            parse_gateway_state("+OK(mock-fallback) sofia status gateway x"),
            "UNKNOWN"
        );
    }

    #[test]
    fn gateway_state_garbage_is_unknown() {
        assert_eq!(parse_gateway_state("-ERR no such gateway"), "UNKNOWN");
    }
}
