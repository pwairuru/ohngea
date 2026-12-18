//! Calls router — ESL originate/kill over live FS with mock fallback.
//!
//! Types → validation → handlers → esl. Uses `RealEs::from_env`:
//! originate threads the tenant domain
//! (`originate user/from@domain &bridge(user/to@domain)` when available,
//! e2e parity); channels returns the union of live FS
//! (`show channels as json`) and mock legs (dedupe by uuid) so
//! mock-fallback legs stay visible while FS is up; kill uses
//! `uuid_kill <fs-uuid>` for real ids and the mock transport for `call-…` ids.

use crate::fs_xml::{
    effective_call_timeout, enforce_fraud_caps, parse_limit_max, toll_denied, FraudDeny,
    FraudPolicy,
};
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

/// Normalize the `from` leg to the extension/user part used for fraud-policy
/// and tenant-ownership lookups (`user/1001@domain` → `1001`).
fn originate_user(from: &str) -> &str {
    from.split('@')
        .next()
        .unwrap_or("")
        .trim()
        .trim_start_matches("sip:")
        .trim_start_matches("user/")
        .trim()
}

/// True only for the superadmin bypass (`superadmin` or `*`).
fn is_superadmin(claims: &pbx_core::auth::Claims) -> bool {
    crate::tenant::has_permission(claims, "superadmin")
}

/// Reject a caller-supplied `domain` naming another tenant's `domains` row,
/// and reject a `from` extension owned by another tenant (when the caller
/// owns none with that number). Unknown domains/caller IDs (external numbers
/// with no extension row) fail open so outbound caller IDs keep working.
async fn cross_tenant_originate_reason(
    claims: &pbx_core::auth::Claims,
    from: &str,
    explicit_domain: Option<&str>,
) -> Option<&'static str> {
    if is_superadmin(claims) {
        return None;
    }
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let tenant_id = crate::routing_db::domain(claims);
    let db = crate::routing_db::conn().await;
    if let Some(d) = explicit_domain {
        // DNS names are case-insensitive: match a domains row regardless of
        // case so `VICTIM.EXAMPLE.COM` cannot bypass the tenant check.
        let rows = pbx_db::entities::domains::Entity::find()
            .all(db)
            .await
            .unwrap_or_default();
        if rows
            .iter()
            .any(|r| r.domain_name.eq_ignore_ascii_case(d) && r.domain_id != tenant_id)
        {
            return Some("cross-tenant domain not permitted");
        }
    }
    let user = originate_user(from);
    if !user.is_empty() {
        let owned = pbx_db::entities::extensions::Entity::find()
            .filter(pbx_db::entities::extensions::Column::DomainId.eq(tenant_id))
            .filter(
                sea_orm::Condition::any()
                    .add(pbx_db::entities::extensions::Column::Extension.eq(user.to_owned()))
                    .add(pbx_db::entities::extensions::Column::NumberAlias.eq(user.to_owned())),
            )
            .one(db)
            .await
            .unwrap_or(None);
        if owned.is_none() {
            let foreign = pbx_db::entities::extensions::Entity::find()
                .filter(
                    sea_orm::Condition::any()
                        .add(pbx_db::entities::extensions::Column::Extension.eq(user.to_owned()))
                        .add(pbx_db::entities::extensions::Column::NumberAlias.eq(user.to_owned())),
                )
                .one(db)
                .await
                .unwrap_or(None);
            if foreign.is_some() {
                return Some("cross-tenant extension not permitted");
            }
        }
    }
    None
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
    let user = originate_user(from).to_owned();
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
///
/// Honest limitation (Important 3): live-FS rows carry bare user parts
/// (`cid_num`/`destination_number` with NO `@domain` — see
/// `parse_show_channels_json`), so live legs count toward NO domain and
/// the cap only sees API-originated (domain-qualified) legs in prod.
/// Matching them against tenant extension numbers was rejected: the same
/// extension number exists across tenants, so attribution would be wrong
/// (false 486s). The fail-open direction is deliberate: never block a
/// call we cannot attribute. Pure filter over a snapshot so it is
/// unit-testable; the snapshot comes from [`domain_channel_snapshot`].
fn leg_belongs_to_domain(leg: &str, needle: &str) -> bool {
    // DNS names are case-insensitive: compare lowercase so
    // `user@EXAMPLE.com` still counts (only ever widens toward the
    // correct domain — never toward a sibling, the suffix check holds).
    let leg = leg.to_lowercase();
    let needle = needle.to_lowercase();
    let mut rest = leg.as_str();
    let needle = needle.as_str();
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

/// Pure plan for [`originate_with_timeout`]: the ESL `originate` command
/// plus the qualified fallback legs. Split out so the timeout-var wiring
/// (`{originate_timeout,leg_timeout}`) is unit-testable without ESL.
fn originate_timeout_plan(
    from: &str,
    to: &str,
    domain: Option<&str>,
    timeout: u32,
) -> (String, String, String) {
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
    let fallback = (qualify(from), qualify(to));
    (cmd, fallback.0, fallback.1)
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
    let (cmd, qfrom, qto) = originate_timeout_plan(from, to, domain, timeout);
    if let Some(resp) = esl.try_api(&cmd) {
        if resp.contains("+OK") {
            if let Some(uuid) = pbx_fs::esl::parse_originate_uuid(&resp) {
                return uuid;
            }
            return format!("real-{from}-{to}");
        }
    }
    pbx_fs::esl::mock_originate(&qfrom, &qto)
}

#[tracing::instrument(skip(payload))]
async fn originate(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
    Json(payload): Json<OriginateReq>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &["operator_panel_originate", "event_channel_originate"],
    ) {
        return (s, j);
    }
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
    // Cross-tenant spoofing guard: explicit domain must not name another
    // tenant's domains row, and `from` must not borrow another tenant's
    // extension number. Fail-open when no row exists (legacy label/external
    // caller-ID cases).
    if let Some(reason) =
        cross_tenant_originate_reason(&claims, payload.from.trim(), explicit).await
    {
        tracing::warn!(
            method = "POST",
            path = "/api/v1/calls/originate",
            status = 403,
            from = payload.from.trim(),
            domain = explicit.unwrap_or(""),
            reason,
            "originate rejected: cross-tenant spoof"
        );
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"detail": reason})),
        );
    }
    // Tenant name is resolved unconditionally now: the cap counts usage in
    // BOTH the effective domain and the caller-tenant domain (max), so a
    // foreign `domain` param cannot dodge the caller's own cap.
    let tenant_name = tenant_domain_name(&claims).await;
    let tenant_name = (!tenant_name.trim().is_empty()).then_some(tenant_name);
    let domain = match explicit {
        Some(d) => Some(d.to_owned()),
        None => tenant_name.clone(),
    };
    // T-fraud: gate the bridge on the caller's per-domain policy before
    // emitting anything. No policy rows → `enforce_fraud_caps` is `Ok` and
    // the originate below is byte-identical to before.
    let from_trim = payload.from.trim();
    let mut to_eff = payload.to.trim().to_owned();
    let policy = fraud_policy_for(&claims, from_trim).await;
    // Snapshot only when a cap is actually configured (no `limit_max` → no
    // ESL `show channels` call, no behavior change, no wasted round-trip).
    let live = match policy.limit_max.as_deref().and_then(parse_limit_max) {
        Some(_) => {
            let snap = domain_channel_snapshot();
            // Live-FS rows without `@domain` attribute to nothing (fail
            // open); surfaced at debug so the boundary stays observable.
            tracing::debug!(
                live_total = snap.len(),
                "fraud channel snapshot (bare live legs count toward no domain)"
            );
            let mut live = 0;
            if let Some(d) = domain.as_deref() {
                live = live.max(count_domain_channels(&snap, d));
            }
            // Critical 2: the caller's own domain always counts, even when
            // the `domain` param names somewhere else.
            if let Some(t) = tenant_name.as_deref() {
                if domain.as_deref() != Some(t) {
                    live = live.max(count_domain_channels(&snap, t));
                }
            }
            live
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
                // The reroute target is itself a destination: re-check the
                // toll gate so an over-limit call cannot land somewhere the
                // caller may not dial.
                if let Some(re_class) = toll_denied(&policy, &dest) {
                    tracing::warn!(
                        method = "POST",
                        path = "/api/v1/calls/originate",
                        status = 403,
                        from = from_trim,
                        to = to_eff.as_str(),
                        limit_destination = dest.as_str(),
                        dest_class = re_class,
                        "fraud denied: limit_destination fails toll allowlist"
                    );
                    return (
                        StatusCode::FORBIDDEN,
                        Json(
                            serde_json::json!({"detail": format!("toll denied: {re_class} destinations not permitted")}),
                        ),
                    );
                }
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
    // Raw `to` echoes byte-identical when nothing rerouted; only a
    // `limit_destination` reroute rewrites it (flagged explicitly).
    let to_out = if rerouted {
        to_eff.clone()
    } else {
        payload.to.clone()
    };
    let mut body = serde_json::json!({"call_id": call_id, "from": payload.from, "to": to_out});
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

/// T-fraud tests (all in-file): per-domain channel counting (incl. the
/// Important-3 live-leg boundary and case-insensitivity), deny→status
/// mapping, timeout-var wire plan, and direct-`originate` handler tests
/// (Critical-2 foreign-domain bypass, reroute toll re-check).
/// Handler tests call `originate` directly with hand-built claims (no
/// router/auth middleware, like `fs_xml`'s A3 tests); each mints a fresh
/// tenant UUID + extension numbers so the shared mock table and sqlite
/// file never leak counts across tests.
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
    fn live_style_legs_are_unattributable_by_design() {
        // Important 3 boundary: bare live-FS legs (no `@domain`, as
        // `parse_show_channels_json` yields) MUST count toward no domain.
        // They never 486 anyone (fail open); only domain-qualified legs
        // (API-originated) feed the cap.
        let live_style = vec![
            chan("l1", "1001", "1002"),
            chan("l2", "14155551212", "bridge:15551234567"),
            chan("l3", "user/1001", "user/1002"),
        ];
        assert_eq!(count_domain_channels(&live_style, "tenant-abc"), 0);
        assert_eq!(count_domain_channels(&live_style, ""), 0);
    }

    #[test]
    fn domain_suffix_match_is_case_insensitive() {
        // DNS names are case-insensitive: mixed-case legs still count.
        let snap = vec![chan(
            "u",
            "7401@FRAUD.Example.COM",
            "bridge:7402@fraud.example.com",
        )];
        assert_eq!(count_domain_channels(&snap, "fraud.example.com"), 1);
        assert_eq!(count_domain_channels(&snap, "FRAUD.EXAMPLE.COM"), 1);
        // Suffix guard still holds regardless of case.
        assert_eq!(count_domain_channels(&snap, "raud.example.com"), 0);
    }

    #[test]
    fn timeout_plan_threads_clamped_vars() {
        // Wire-test for the timeout vars without touching ESL.
        let (cmd, qf, qt) = originate_timeout_plan("1001", "1002", Some("example.com"), 30);
        assert_eq!(
            cmd,
            "originate {originate_timeout=30,leg_timeout=30}user/1001@example.com &bridge(user/1002@example.com)"
        );
        assert_eq!(qf, "1001@example.com");
        assert_eq!(qt, "1002@example.com");
        // Pre-qualified legs pass through untouched.
        let (cmd, _, _) =
            originate_timeout_plan("1001@a.com", "1002@b.com", Some("example.com"), 60);
        assert_eq!(
            cmd,
            "originate {originate_timeout=60,leg_timeout=60}user/1001@a.com &bridge(user/1002@b.com)"
        );
        // No domain → legacy bare legs with vars still threaded.
        let (cmd, _, _) = originate_timeout_plan("1001", "1002", None, 5);
        assert_eq!(
            cmd,
            "originate {originate_timeout=5,leg_timeout=5}user/1001 &bridge(user/1002)"
        );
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

    // ---- Direct-handler tests (DB-backed, mock transport) ----

    fn fix_claims() -> pbx_core::auth::Claims {
        pbx_core::auth::Claims {
            sub: "fraud-fix-test".to_owned(),
            // Fresh tenant per test: isolates sqlite rows AND mock legs
            // (legs carry the tenant domain name).
            domain_id: uuid::Uuid::now_v7().to_string(),
            username: "fraud-fix".to_owned(),
            permissions: vec!["*".to_owned()],
            exp: 9_999_999_999,
            iat: 1_700_000_000,
            jti: None,
            aud: pbx_core::auth::ACCESS_AUD.to_owned(),
        }
    }

    async fn seed_extension(
        claims: &pbx_core::auth::Claims,
        ext: &str,
        limit_max: Option<&str>,
        toll_allow: Option<&str>,
        limit_destination: Option<&str>,
    ) {
        use sea_orm::{ActiveModelTrait, EntityTrait, Set};
        let db = crate::routing_db::conn().await;
        let now = chrono::Utc::now();
        // Parent `domains` row first (FK target; Task-2 write-path rule).
        let did = crate::routing_db::domain(claims);
        if pbx_db::entities::domains::Entity::find_by_id(did)
            .one(db)
            .await
            .unwrap_or(None)
            .is_none()
        {
            pbx_db::entities::domains::ActiveModel {
                domain_id: Set(did),
                domain_name: Set(crate::routing_db::tenant_display_name(claims)),
                enabled: Set(true),
                description: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            }
            .insert(db)
            .await
            .expect("seed fraud domain");
        }
        pbx_db::entities::extensions::ActiveModel {
            extension_uuid: Set(uuid::Uuid::now_v7()),
            domain_id: Set(crate::routing_db::domain(claims)),
            extension: Set(ext.to_owned()),
            password: Set(Some("1234".to_owned())),
            effective_caller_id_name: Set(ext.to_owned()),
            directory_visible: Set(false),
            directory_exten_visible: Set(false),
            call_screen_enabled: Set(false),
            force_ping: Set(false),
            do_not_disturb: Set(false),
            follow_me_enabled: Set(false),
            enabled: Set(true),
            limit_max: Set(limit_max.map(str::to_owned)),
            toll_allow: Set(toll_allow.map(str::to_owned)),
            limit_destination: Set(limit_destination.map(str::to_owned)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("seed fraud extension");
    }

    async fn delete_extension(claims: &pbx_core::auth::Claims, ext: &str) {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let db = crate::routing_db::conn().await;
        let _ = pbx_db::entities::extensions::Entity::delete_many()
            .filter(
                pbx_db::entities::extensions::Column::DomainId
                    .eq(crate::routing_db::domain(claims)),
            )
            .filter(pbx_db::entities::extensions::Column::Extension.eq(ext.to_owned()))
            .exec(db)
            .await;
    }

    async fn call_originate(
        claims: &pbx_core::auth::Claims,
        from: &str,
        to: &str,
        domain: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let resp = originate(
            axum::Extension(claims.clone()),
            Json(OriginateReq {
                from: from.to_owned(),
                to: to.to_owned(),
                domain: domain.map(str::to_owned),
            }),
        )
        .await
        .into_response();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// Critical 2: a foreign `domain` param must not dodge the caller's own
    /// cap — the tenant-domain usage counts via max(tenant, explicit).
    #[tokio::test]
    async fn foreign_domain_param_still_trips_own_cap() {
        let claims = fix_claims();
        seed_extension(&claims, "7511", Some("1"), None, None).await;
        let tenant = tenant_domain_name(&claims).await;
        // One live leg in the TENANT domain (API-originated, qualified).
        let planted =
            pbx_fs::esl::mock_originate(&format!("7511@{tenant}"), &format!("7512@{tenant}"));

        // Attacker names an empty-usage domain: own cap must still trip.
        let (s, b) = call_originate(&claims, "7511", "7513", Some("foreign.example.com")).await;
        assert_eq!(s.as_u16(), 486, "foreign domain must not dodge cap: {b}");
        assert_eq!(
            b.get("sip_cause").and_then(|c| c.as_u64()),
            Some(486),
            "sip_cause: {b}"
        );

        // Tenant domain itself is capped too (max is symmetric).
        let (s, _) = call_originate(&claims, "7511", "7513", None).await;
        assert_eq!(s.as_u16(), 486, "tenant domain capped");

        pbx_fs::esl::mock_kill(&planted);
        // Slot freed → routes again (cap is live-count, not latch).
        let (s, b) = call_originate(&claims, "7511", "7513", Some("foreign.example.com")).await;
        assert_eq!(s, StatusCode::CREATED, "refill after kill: {b}");
        let cid = b
            .get("call_id")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_owned();
        pbx_fs::esl::mock_kill(&cid);
        delete_extension(&claims, "7511").await;
    }

    /// Reroute targets re-check toll: an over-limit call must not land
    /// somewhere the caller may not dial.
    #[tokio::test]
    async fn reroute_target_must_pass_toll() {
        let claims = fix_claims();
        seed_extension(
            &claims,
            "7521",
            Some("1"),
            Some("local"),
            Some("+442071234567"),
        )
        .await;
        let tenant = tenant_domain_name(&claims).await;
        let planted =
            pbx_fs::esl::mock_originate(&format!("7521@{tenant}"), &format!("7522@{tenant}"));

        // Over cap → reroute target is international, caller is local-only.
        let (s, b) = call_originate(&claims, "7521", "7523", None).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "reroute must re-check toll: {b}");
        assert!(
            b.get("detail")
                .and_then(|d| d.as_str())
                .unwrap_or("")
                .contains("toll denied"),
            "toll detail: {b}"
        );

        pbx_fs::esl::mock_kill(&planted);
        delete_extension(&claims, "7521").await;
    }
}
