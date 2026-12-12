//! Calls router — ESL originate/kill over live FS with mock fallback.
//!
//! Types → validation → handlers → esl. Uses `RealEs::from_env`:
//! originate threads the tenant domain
//! (`originate user/from@domain &bridge(user/to@domain)` when available,
//! e2e parity); channels returns the union of live FS
//! (`show channels as json`) and mock legs (dedupe by uuid) so
//! mock-fallback legs stay visible while FS is up; kill uses
//! `uuid_kill <fs-uuid>` for real ids and the mock transport for `call-…` ids.

use crate::fs_xml::{effective_call_timeout, enforce_fraud_caps, FraudDeny, FraudPolicy};
use axum::{
    http::StatusCode, response::IntoResponse, routing::post, Extension as AxExtension, Json, Router,
};
use pbx_fs::esl::{EsClient, RealEs};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct OriginateReq {
    from: String,
    to: String,
    /// Optional explicit domain; defaults to the caller's tenant domain
    /// (`domains.domain_name`, falling back to the claims display name).
    #[serde(default)]
    domain: Option<String>,
}

fn client() -> RealEs {
    RealEs::from_env()
}

/// Tenant domain name for originate legs (PHP `$_SESSION['domain_name']`
/// parity): `domains.domain_name` for the caller's tenant, falling back to
/// the claims display name (`default` in tests) when no row exists.
async fn tenant_domain_name(claims: &pbx_core::auth::Claims) -> String {
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(claims);
    let fallback = crate::routing_db::tenant_display_name(claims);
    crate::ring_groups::resolve_domain_name(db, domain, &fallback).await
}

/// Fraud policy for an originate leg: the `from` extension's row within
/// the CALLER's tenant domain (directory `toll_allow`/`limit_max`/
/// `limit_destination`/`call_timeout` parity). Scoping to claims (not the
/// user-supplied `domain` param) keeps the gate bypass-proof: naming an
/// empty/foreign domain cannot dodge your own extension's policy.
/// Unknown extension → empty policy → fail open (today's routing,
/// byte-identical).
async fn fraud_policy_for(claims: &pbx_core::auth::Claims, from: &str) -> FraudPolicy {
    let user = from
        .split('@')
        .next()
        .unwrap_or("")
        .trim()
        .trim_start_matches("sip:")
        .trim_start_matches("user/")
        .trim()
        .to_owned();
    if user.is_empty() {
        return FraudPolicy::default();
    }
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let did = crate::routing_db::domain(claims);
    let db = crate::routing_db::conn().await;
    let row = pbx_db::entities::extensions::Entity::find()
        .filter(pbx_db::entities::extensions::Column::DomainId.eq(did))
        .filter(
            sea_orm::Condition::any()
                .add(pbx_db::entities::extensions::Column::Extension.eq(user.clone()))
                .add(pbx_db::entities::extensions::Column::NumberAlias.eq(user)),
        )
        .filter(pbx_db::entities::extensions::Column::Enabled.eq(true))
        .one(db)
        .await
        .unwrap_or(None);
    match row {
        Some(r) => FraudPolicy {
            toll_allow: r.toll_allow,
            limit_max: r.limit_max,
            limit_destination: r.limit_destination,
            call_timeout: r.call_timeout,
        },
        None => FraudPolicy::default(),
    }
}

/// Count channels belonging to `domain`: legs carrying `@domain` as a
/// full domain suffix (so `fraud.example.com` never matches a
/// `...@fraud.example.com.evil` leg). Union of live FS channels
/// and the mock transport, deduped by uuid — the same union [`channels`]
/// serves. Unknown/blank domain → 0 (fail open).
/// Pure filter over a snapshot so it is unit-testable; the snapshot comes
/// from [`domain_channel_snapshot`].
fn leg_belongs_to_domain(leg: &str, needle: &str) -> bool {
    let mut rest = leg;
    while let Some(i) = rest.find(needle) {
        let after = &rest[i + needle.len()..];
        if after.is_empty()
            || after
                .chars()
                .next()
                .is_some_and(|c| c == ':' || c == '/' || c == ';' || c == '>' || c.is_whitespace())
        {
            return true;
        }
        rest = &rest[i + needle.len()..];
    }
    false
}

fn count_domain_channels(channels: &[pbx_fs::esl::MockChannel], domain: &str) -> usize {
    let needle = format!("@{domain}");
    channels
        .iter()
        .filter(|c| {
            leg_belongs_to_domain(&c.from, &needle) || leg_belongs_to_domain(&c.to, &needle)
        })
        .count()
}

fn domain_channel_snapshot() -> Vec<pbx_fs::esl::MockChannel> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    if let Some(live) = pbx_fs::esl::live_channels(&client()) {
        out.extend(live);
    }
    out.extend(pbx_fs::esl::mock_channels());
    out.retain(|c| seen.insert(c.uuid.clone()));
    out
}

/// HTTP status for a fraud deny: toll violations are 403 (policy forbids),
/// concurrent-cap breaches are 486 Busy Here (SIP parity — fail2ban
/// `ohngea-api` access-line shape carries it as `status=486`).
fn fraud_deny_status(deny: &FraudDeny) -> StatusCode {
    match deny {
        FraudDeny::Toll { .. } => StatusCode::FORBIDDEN,
        FraudDeny::Concurrent { .. } => StatusCode::from_u16(486).unwrap_or(StatusCode::FORBIDDEN),
    }
}

/// Originate with an explicit per-leg timeout (only used when the caller's
/// extension sets `call_timeout`): mirrors
/// [`pbx_fs::esl::originate_command`] with `{originate_timeout,leg_timeout}`
/// vars clamped by [`effective_call_timeout`]. The no-policy path keeps
/// using `originate_with_domain` untouched (byte-identical commands).
fn originate_with_timeout(
    esl: &RealEs,
    from: &str,
    to: &str,
    domain: Option<&str>,
    timeout: u32,
) -> String {
    let d = domain.map(str::trim).filter(|s| !s.is_empty());
    let qualify = |leg: &str| match d {
        Some(dom) if !leg.contains('@') => format!("{leg}@{dom}"),
        _ => leg.to_owned(),
    };
    let cmd = format!(
        "originate {{originate_timeout={timeout},leg_timeout={timeout}}}user/{f} &bridge(user/{t})",
        f = qualify(from),
        t = qualify(to),
    );
    if let Some(resp) = esl.try_api(&cmd) {
        if resp.contains("+OK") {
            if let Some(uuid) = pbx_fs::esl::parse_originate_uuid(&resp) {
                return uuid;
            }
            return format!("real-{from}-{to}");
        }
    }
    pbx_fs::esl::mock_originate(&qualify(from), &qualify(to))
}

#[tracing::instrument(skip(payload))]
async fn originate(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
    Json(payload): Json<OriginateReq>,
) -> impl IntoResponse {
    if payload.from.trim().is_empty() || payload.to.trim().is_empty() {
        tracing::warn!("call originate rejected: from/to required");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "from/to required"})),
        );
    }
    let explicit = payload
        .domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let domain = match explicit {
        Some(d) => Some(d.to_owned()),
        None => {
            let name = tenant_domain_name(&claims).await;
            (!name.trim().is_empty()).then_some(name)
        }
    };
    // T-fraud: gate the bridge on the caller's per-domain policy before
    // emitting anything. No policy rows → `enforce_fraud_caps` is `Ok` and
    // the originate below is byte-identical to before.
    let from_trim = payload.from.trim();
    let mut to_eff = payload.to.trim().to_owned();
    let policy = fraud_policy_for(&claims, from_trim).await;
    let live = match domain.as_deref() {
        Some(d) => {
            let snap = domain_channel_snapshot();
            count_domain_channels(&snap, d)
        }
        None => 0,
    };
    match enforce_fraud_caps(&policy, &to_eff, live) {
        Ok(()) => {}
        Err(FraudDeny::Toll { dest_class }) => {
            tracing::warn!(
                method = "POST",
                path = "/api/v1/calls/originate",
                status = 403,
                from = from_trim,
                to = to_eff.as_str(),
                dest_class,
                "fraud denied: toll allowlist violation"
            );
            return (
                StatusCode::FORBIDDEN,
                Json(
                    serde_json::json!({"detail": format!("toll denied: {dest_class} destinations not permitted")}),
                ),
            );
        }
        Err(FraudDeny::Concurrent { route_to }) => match route_to {
            Some(dest) => {
                tracing::warn!(
                    method = "POST",
                    path = "/api/v1/calls/originate",
                    status = 201,
                    from = from_trim,
                    to = to_eff.as_str(),
                    limit_destination = dest.as_str(),
                    live_count = live,
                    "fraud denied: concurrent cap reached, routing to limit_destination"
                );
                to_eff = dest;
            }
            None => {
                let status = fraud_deny_status(&FraudDeny::Concurrent { route_to: None });
                tracing::warn!(
                    method = "POST",
                    path = "/api/v1/calls/originate",
                    status = status.as_u16(),
                    from = from_trim,
                    to = to_eff.as_str(),
                    live_count = live,
                    "fraud denied: concurrent cap reached"
                );
                return (
                    status,
                    Json(
                        serde_json::json!({"detail": "concurrent call cap reached", "sip_cause": 486}),
                    ),
                );
            }
        },
    }
    let rerouted = to_eff != payload.to.trim();
    let call_id = match effective_call_timeout(&policy) {
        Some(t) => {
            originate_with_timeout(&client(), from_trim, to_eff.trim(), domain.as_deref(), t)
        }
        None => client().originate_with_domain(from_trim, to_eff.trim(), domain.as_deref()),
    };
    let mut body = serde_json::json!({"call_id": call_id, "from": payload.from, "to": to_eff});
    if rerouted {
        body["via_limit_destination"] = serde_json::json!(true);
    }
    (StatusCode::CREATED, Json(body))
}

async fn channels() -> impl IntoResponse {
    // Union of live FS channels and the mock transport (dedupe by uuid):
    // a live FS answers `show channels` even when the originated leg fell
    // back to mock (e.g. SUBSCRIBER_ABSENT with no registered phones), and
    // returning live-only would hide the mock leg. FS-down → mock only.
    let mut seen = std::collections::HashSet::new();
    let mut data: Vec<serde_json::Value> = Vec::new();
    if let Some(live) = pbx_fs::esl::live_channels(&client()) {
        for c in &live {
            seen.insert(c.uuid.clone());
            data.push(serde_json::json!({"call_id": c.uuid, "from": c.from, "to": c.to, "state": c.state}));
        }
    }
    for c in pbx_fs::esl::mock_channels() {
        if seen.insert(c.uuid.clone()) {
            data.push(serde_json::json!({"call_id": c.uuid, "from": c.from, "to": c.to, "state": c.state}));
        }
    }
    let total = data.len();
    Json(serde_json::json!({"data": data, "total": total}))
}

#[tracing::instrument(fields(call_id = %call_id))]
async fn kill(axum::extract::Path(call_id): axum::extract::Path<String>) -> impl IntoResponse {
    if client().kill(&call_id) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "call not found"})),
        )
            .into_response()
    }
}

pub fn calls_router() -> Router {
    Router::new()
        .route("/api/v1/calls/originate", post(originate))
        .route("/api/v1/calls/channels", axum::routing::get(channels))
        .route("/api/v1/calls/{id}", axum::routing::delete(kill))
        .layer(axum::middleware::from_fn(crate::require_tenant))
}

/// T-fraud pure-function tests: per-domain channel counting and
/// deny→status mapping (the 486 path shape). DB/ESL-touching helpers
/// (`fraud_policy_for`, `domain_channel_snapshot`, the `originate`
/// handler itself) are covered by `tests/fraud_caps_test.rs`.
#[cfg(test)]
mod calls_fraud_tests {
    use super::*;

    fn chan(uuid: &str, from: &str, to: &str) -> pbx_fs::esl::MockChannel {
        pbx_fs::esl::MockChannel {
            uuid: uuid.to_owned(),
            from: from.to_owned(),
            to: to.to_owned(),
            state: "ACTIVE".to_owned(),
        }
    }

    #[test]
    fn count_scopes_to_domain_legs() {
        let snap = vec![
            chan(
                "a",
                "7401@fraud.example.com",
                "bridge:7402@fraud.example.com",
            ),
            chan(
                "b",
                "7403@fraud.example.com",
                "bridge:999@other.example.com",
            ),
            chan(
                "c",
                "1001@other.example.com",
                "bridge:1002@other.example.com",
            ),
            // Live-FS style legs carry no domain: they count toward no
            // single domain (fail open) rather than blocking everyone.
            chan("d", "14155551212", "bridge:15551234567"),
        ];
        assert_eq!(count_domain_channels(&snap, "fraud.example.com"), 2);
        assert_eq!(count_domain_channels(&snap, "other.example.com"), 2);
        assert_eq!(count_domain_channels(&snap, "nobody.example.com"), 0);
        assert_eq!(count_domain_channels(&snap, "fraud.example.com.evil"), 0);
        // Sibling-domain legs must not inflate this domain's count.
        let evil = vec![chan(
            "e",
            "7401@fraud.example.com.evil",
            "bridge:7402@fraud.example.com.evil",
        )];
        assert_eq!(count_domain_channels(&evil, "fraud.example.com"), 0);
        assert_eq!(count_domain_channels(&evil, "fraud.example.com.evil"), 1);
    }

    #[test]
    fn deny_maps_to_expected_status() {
        assert_eq!(
            fraud_deny_status(&FraudDeny::Toll {
                dest_class: "international"
            }),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            fraud_deny_status(&FraudDeny::Concurrent { route_to: None }),
            StatusCode::from_u16(486).unwrap()
        );
        // 486 is a real u16 on the wire for the handler test to assert.
        assert_eq!(
            fraud_deny_status(&FraudDeny::Concurrent { route_to: None }).as_u16(),
            486
        );
    }
}
