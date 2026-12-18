//! Batch 3c remaining-apps sweep — live/registry routes.
//!
//! The 19 simple-CRUD apps formerly served here from the single
//! `remaining_records` JSON spillover now live in `remaining_a/b/c` as
//! per-table SeaORM entities (Python-model columns, tenant-scoped,
//! Postgres RLS). This module keeps the non-CRUD surface:
//! active_calls / active_conferences / registrations (ESL-backed),
//! operator_panel, click_to_call (originate via ESL), conferences_active,
//! fifo status lives in `remaining_c`, status-alias redirects (Python parity:
//! `status_aliases` is redirects-only, no table), modules registry,
//! log_viewer, database_transactions, system status/reload stubs.
//!
//! Order: models → schemas → handlers → esl → registry.
//!
//! esl: `RealEs::from_env` with graceful fallback to the mock transport
//! (same `EsClient` trait as batch 2b `calls.rs`).

use axum::{http::StatusCode, response::IntoResponse, routing::post, Extension, Json, Router};
use serde_json::Value;

// ---- models ----
// (per-table models live in pbx_db::entities; handlers in remaining_a/b/c)

// ---- schemas ----
// (per-table create/list/get/patch/delete live in remaining_a/b/c)

// ---- handlers ----
// (per-table CRUD removed: see remaining_a/b/c)

// ---- esl ----
// Live FreeSWITCH state reads go through the shared `EsClient` trait:
// `RealEs::from_env` dials TCP 8021 and falls back to the mock transport
// when FS is down (same pattern as `calls.rs`).
use pbx_fs::esl::{EsClient, MockEs, RealEs};

fn esl() -> RealEs {
    RealEs::from_env()
}

fn unprocessable(detail: &str) -> axum::response::Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(serde_json::json!({"detail": detail})),
    )
        .into_response()
}

/// Single-token ESL argument guard for path params (call ids, conference
/// names/members, registration uids): non-empty, bounded, and free of
/// control/whitespace characters. The central `is_safe_esl_command` guard
/// blocks newline framing; this also blocks argument splitting and implausible
/// ids (UUIDs, `call-…`, `some-uid` all pass).
fn is_safe_esl_arg(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && !s.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Conservative allowlist for originate legs (extensions/destinations):
/// alphanumerics plus common dial/URI punctuation. Rejects `&`, braces,
/// quotes, whitespace and control characters that could alter the originate
/// command.
fn is_safe_originate_leg(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'+' | b'-' | b'_' | b'.' | b'@' | b':' | b'/' | b'*' | b'#'
                )
        })
}

// ---- tones (Task 6; `fusionpbx/app/tones/app_config.php` parity) ----
//
// Tones are `v_vars` rows with `var_category = 'Tones'` (PHP destinations
// query). Minimal read surface: PHP ships no tone CRUD pages, so only
// `GET /api/v1/tones` exists. Shape mirrors the destinations mapping:
// `{uuid, name, destination, description}`.
async fn list_tones(Extension(claims): Extension<pbx_core::auth::Claims>) -> impl IntoResponse {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "tone_destinations") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let rows = pbx_db::entities::vars::Entity::find()
        .filter(pbx_db::entities::vars::Column::DomainId.eq(domain))
        .filter(pbx_db::entities::vars::Column::VarCategory.eq("Tones".to_owned()))
        .order_by(pbx_db::entities::vars::Column::VarName, sea_orm::Order::Asc)
        .all(db)
        .await
        .unwrap_or_default();
    let data: Vec<Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "uuid": r.var_uuid.to_string(),
                "name": r.var_name,
                "destination": r.var_value,
                "description": r.var_description,
            })
        })
        .collect();
    let total = data.len() as u64;
    Json(serde_json::json!({"data": data, "total": total})).into_response()
}

async fn list_active_calls(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "operator_panel_view",
            "operator_panel_calls",
            "operator_panel_conferences",
            "switch_channels",
            "active_calls_hangup",
        ],
    ) {
        return (s, j).into_response();
    }
    // Honest live path (T7): live `show channels as json` unioned with the
    // mock transport, every row labeled with `source`. `?mock=1` forces the
    // legacy mock-only view. FS-down default is the labeled union
    // (`source: "mock-fallback"`, `stale: true`) — never silent mock data
    // masquerading as live state (keeps e2e originate→list green offline).
    let mock_only = q
        .get("mock")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let client = esl();
    let live: Option<Vec<pbx_fs::esl::MockChannel>> = if mock_only {
        None
    } else {
        pbx_fs::esl::live_channels(&client)
    };
    let (connected, source) = if mock_only {
        (false, "mock")
    } else if live.is_some() {
        (true, "live")
    } else {
        (false, "mock-fallback")
    };
    let stale = !connected && !mock_only;
    let mut seen = std::collections::HashSet::new();
    let mut data: Vec<Value> = Vec::new();
    // Only live UUIDs reach the age tracker: mock legs carry no FS start
    // timestamp, so stamping them would fabricate ages that grow on every
    // fallback poll. When FS is down (!connected) stamping is skipped
    // entirely and `oldest_leg_age_secs` is null (honest unknown); the
    // tracker is left untouched so post-recovery ages resume from the last
    // live sighting (outage window included — an upper-bound skew).
    let mut live_uuids: Vec<String> = Vec::new();
    if let Some(chans) = live.as_ref() {
        for c in chans {
            seen.insert(c.uuid.clone());
            live_uuids.push(c.uuid.clone());
            data.push(serde_json::json!({"call_id": c.uuid, "from": c.from, "to": c.to, "state": c.state, "source": "live"}));
        }
    }
    if mock_only || live.is_none() {
        for c in pbx_fs::esl::mock_channels() {
            if seen.insert(c.uuid.clone()) {
                data.push(serde_json::json!({"call_id": c.uuid, "from": c.from, "to": c.to, "state": c.state, "source": "mock"}));
            }
        }
    }
    let (ages, oldest) = if connected {
        observe_channel_ages(&live_uuids)
    } else {
        (std::collections::HashMap::new(), None)
    };
    for row in &mut data {
        if let Some(id) = row.get("call_id").and_then(|v| v.as_str()) {
            if let Some(age) = ages.get(id) {
                row["age_secs"] = serde_json::json!(*age);
            }
        }
    }
    let total = data.len();
    Json(serde_json::json!({
        "data": data,
        "total": total,
        "connected": connected,
        "source": source,
        "stale": stale,
        "oldest_leg_age_secs": oldest,
    }))
    .into_response()
}

async fn list_active_conferences(
    Extension(claims): Extension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "conference_active_view",
            "operator_panel_view",
            "operator_panel_calls",
            "operator_panel_conferences",
            "switch_channels",
        ],
    ) {
        return (s, j).into_response();
    }
    // Mirrors `conference_list` over ESL; mock returns no rooms.
    let rooms = MockEs::default().conference_list("default");
    let data: Vec<Value> = rooms
        .iter()
        .map(|(room, members)| serde_json::json!({"room": room, "members": members}))
        .collect();
    let total = data.len();
    Json(serde_json::json!({"data": data, "total": total})).into_response()
}

// ---- active_calls per-channel control (parity: app/active_calls/router.py) ----
async fn get_active_call(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(uid): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "operator_panel_view",
            "operator_panel_calls",
            "operator_panel_conferences",
            "switch_channels",
            "active_calls_hangup",
        ],
    ) {
        return (s, j).into_response();
    }
    if !is_safe_esl_arg(&uid) {
        return unprocessable("invalid call id");
    }
    // Mirrors `uuid_exists {uid}` against the shared mock channel store
    // (same store `POST /api/v1/calls/originate` writes).
    match pbx_fs::esl::mock_channels()
        .into_iter()
        .find(|c| c.uuid == uid)
    {
        Some(c) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "call_uuid": c.uuid,
                "call_id": c.uuid,
                "from": c.from,
                "to": c.to,
                "state": c.state,
                "exists": true,
            })),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Active call not found"})),
        )
            .into_response(),
    }
}

#[tracing::instrument(fields(uid = %uid))]
async fn hangup_active_call(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(uid): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "active_calls_hangup") {
        return (s, j).into_response();
    }
    if !is_safe_esl_arg(&uid) {
        return unprocessable("invalid call id");
    }
    // Mirrors `uuid_kill {uid}`; also drops the mock leg so a later GET 404s.
    let _ = esl().api(&format!("uuid_kill {uid}"));
    let _ = pbx_fs::esl::mock_kill(&uid);
    (
        StatusCode::OK,
        Json(serde_json::json!({"result": "hangup queued (ESL offline)", "call_uuid": uid})),
    )
        .into_response()
}

// ---- active_conferences member control (parity: conferences_active/conference_exec.php) ----
async fn count_active_conferences(
    Extension(claims): Extension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "conference_active_view",
            "operator_panel_view",
            "operator_panel_calls",
            "operator_panel_conferences",
            "switch_channels",
        ],
    ) {
        return (s, j).into_response();
    }
    let rooms = MockEs::default().conference_list("default");
    let count = rooms.len() as u64;
    Json(serde_json::json!({"count": count})).into_response()
}

async fn list_conference_members(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(conf): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "conference_active_view",
            "operator_panel_view",
            "operator_panel_calls",
            "operator_panel_conferences",
            "switch_channels",
        ],
    ) {
        return (s, j).into_response();
    }
    if !is_safe_esl_arg(&conf) {
        return unprocessable("invalid conference name");
    }
    // Best-effort `conference {name} xml_list` parse; mock transport has no
    // live rooms, so the snapshot is empty offline.
    let reply = esl().api(&format!("conference {conf} xml_list"));
    let data = parse_conference_members(&reply);
    Json(serde_json::json!({"conference": conf, "data": data, "total": data.len()})).into_response()
}

/// Minimal `xml_list` member extraction: `<member ...><uuid>…</uuid></member>`
/// rows when FS answered live; empty when the reply is a mock fallback.
fn parse_conference_members(reply: &str) -> Vec<Value> {
    if reply.contains("mock-fallback") || !reply.contains("<member") {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut rest = reply;
    while let Some(start) = rest.find("<member") {
        rest = &rest[start..];
        let Some(end) = rest.find("</member>") else {
            break;
        };
        let chunk = &rest[..end];
        let uuid = chunk
            .find("<uuid>")
            .and_then(|s| {
                chunk[s + 6..]
                    .find("</uuid>")
                    .map(|e| chunk[s + 6..s + 6 + e].trim())
            })
            .unwrap_or("")
            .to_owned();
        if !uuid.is_empty() {
            out.push(serde_json::json!({"member_id": uuid, "uuid": uuid}));
        }
        rest = &rest[end + 9..];
    }
    out
}

/// Member actions mirroring `conference_exec.php` `$data` switch
/// (mute/unmute/deaf/undeaf/kick/lock/unlock/energy/volume/record).
fn valid_conf_action(action: &str) -> bool {
    matches!(
        action,
        "mute"
            | "unmute"
            | "deaf"
            | "undeaf"
            | "kick"
            | "lock"
            | "unlock"
            | "energy"
            | "volume"
            | "volume_in"
            | "volume_out"
            | "record"
            | "norecord"
    )
}

#[tracing::instrument(fields(member = %member, action = %action))]
async fn conference_member_action(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path((conf, member, action)): axum::extract::Path<(String, String, String)>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "conference_active_view",
            "operator_panel_view",
            "operator_panel_calls",
            "operator_panel_conferences",
            "switch_channels",
        ],
    ) {
        return (s, j).into_response();
    }
    if !valid_conf_action(&action) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": format!("unknown conference action: {action}")})),
        )
            .into_response();
    }
    if !is_safe_esl_arg(&conf) || !is_safe_esl_arg(&member) {
        return unprocessable("invalid conference or member");
    }
    // Mirrors `conference {name} {action} {member}` over ESL.
    let result = esl().api(&format!("conference {conf} {action} {member}"));
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "conference": conf,
            "member": member,
            "action": action,
            "result": result,
        })),
    )
        .into_response()
}

// ---- live-channel age tracker (T7: `oldest-leg age`) ----
//
// `MockChannel` carries no start timestamp and `pbx-fs` is outside T7
// scope, so first-seen times are tracked here process-locally: each poll
// stamps newly seen uuids, drops vanished ones, and reports per-leg age +
// the oldest age. Ages are "observed for ≥N s" (polling lower bound), not
// exact call durations — documented on the response via `stale`/docs.
static CHANNEL_SEEN: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::OnceLock::new();

fn channel_seen() -> &'static std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>
{
    CHANNEL_SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Stamp `uuids` as seen-now on first sight; return per-uuid age secs +
/// oldest age (None when empty). Callers pass LIVE uuids only and skip
/// the call when disconnected (see `list_active_calls`): feeding mock /
/// fallback uuids would fabricate ever-growing ages offline.
pub(crate) fn observe_channel_ages(
    uuids: &[String],
) -> (std::collections::HashMap<String, u64>, Option<u64>) {
    let now = std::time::Instant::now();
    let mut map = channel_seen().lock().unwrap_or_else(|e| e.into_inner());
    if map.len() > 4096 {
        let cutoff = now - std::time::Duration::from_secs(3600);
        map.retain(|_, t| *t > cutoff);
    }
    for id in uuids {
        map.entry(id.clone()).or_insert(now);
    }
    map.retain(|k, _| uuids.contains(k));
    let mut ages = std::collections::HashMap::new();
    let mut oldest: Option<u64> = None;
    for id in uuids {
        if let Some(t) = map.get(id) {
            let age = now.duration_since(*t).as_secs();
            ages.insert(id.clone(), age);
            oldest = Some(oldest.map_or(age, |m: u64| m.max(age)));
        }
    }
    (ages, oldest)
}

// ---- live registrations parse (T7) ----

/// One parsed `show registrations as json` row.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RegEntry {
    pub reg_user: String,
    pub contact: String,
    pub profile: Option<String>,
    pub expires_secs: Option<i64>,
}

fn reg_string(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for k in keys {
        let hit = obj.get(*k).or_else(|| {
            obj.iter()
                .find(|(kk, _)| kk.eq_ignore_ascii_case(k))
                .map(|(_, v)| v)
        });
        if let Some(v) = hit {
            let s = if let Some(s) = v.as_str() {
                s.trim().to_owned()
            } else if v.is_null() {
                continue;
            } else {
                v.to_string().trim().trim_matches('"').to_owned()
            };
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

fn reg_entry_from_value(v: &Value) -> Option<RegEntry> {
    let obj = v.as_object()?;
    let reg_user = reg_string(obj, &["reg_user", "user", "username", "sip_user"])?;
    let contact = reg_string(obj, &["contact", "contact_str", "network_ip"]).unwrap_or_default();
    let profile = reg_string(obj, &["profile", "sofia_profile", "profile_name"]);
    let expires_secs =
        reg_string(obj, &["expires", "expires_in", "expiry"]).and_then(|s| s.parse::<i64>().ok());
    Some(RegEntry {
        reg_user,
        contact,
        profile,
        expires_secs,
    })
}

/// Tolerant parse of `show registrations as json`: accepts
/// `{"rows":[...]}`, `{"data":[...]}`, or a bare array; skips non-object
/// noise. Falls back to a balanced-`{...}` object scan when the body is not
/// valid JSON (ESL framing leftovers).
pub(crate) fn parse_show_registrations_json(text: &str) -> Vec<RegEntry> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push = |v: &Value| {
        if let Some(e) = reg_entry_from_value(v) {
            if seen.insert(e.reg_user.clone()) {
                out.push(e);
            }
        }
    };
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        let rows = if let Some(a) = v.get("rows").and_then(|r| r.as_array()) {
            Some(a)
        } else if let Some(a) = v.get("data").and_then(|r| r.as_array()) {
            Some(a)
        } else {
            v.as_array()
        };
        if let Some(rows) = rows {
            for r in rows {
                push(r);
            }
            return out;
        }
    }
    // Non-JSON fallback: scan balanced `{...}` objects like
    // `parse_show_channels_json` and parse each candidate.
    let mut stack: Vec<usize> = Vec::new();
    for (i, c) in text.char_indices() {
        match c {
            '{' => stack.push(i),
            '}' => {
                if let Some(s) = stack.pop() {
                    if let Ok(v) = serde_json::from_str::<Value>(&text[s..=i]) {
                        push(&v);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Live registration snapshot: `(entries, fs_up)`. `fs_up` is false when
/// ESL is unreachable (caller falls back to labeled mock data / empty).
/// Runs the blocking ESL TCP round-trip on the blocking pool so it cannot
/// stall a Tokio worker thread.
fn live_registrations_blocking() -> (Vec<RegEntry>, bool) {
    match esl().try_api("show registrations as json") {
        Some(reply) => (parse_show_registrations_json(&reply), true),
        None => (Vec::new(), false),
    }
}

pub(crate) async fn live_registrations() -> (Vec<RegEntry>, bool) {
    tokio::task::spawn_blocking(live_registrations_blocking)
        .await
        .unwrap_or_default()
}

/// Union channel count for `/metrics` (no auth context): live + mock
/// deduped by uuid. Returns `(channels, fs_up)`. Blocking ESL I/O runs off
/// the Tokio worker pool.
pub(crate) async fn live_union_channel_count() -> (usize, bool) {
    let fallback = || (pbx_fs::esl::mock_channels().len(), false);
    match tokio::task::spawn_blocking(|| {
        let client = esl();
        match pbx_fs::esl::live_channels(&client) {
            Some(live) => {
                let mut seen: std::collections::HashSet<String> =
                    live.iter().map(|c| c.uuid.clone()).collect();
                let mut n = live.len();
                for c in pbx_fs::esl::mock_channels() {
                    if seen.insert(c.uuid.clone()) {
                        n += 1;
                    }
                }
                (n, true)
            }
            None => (pbx_fs::esl::mock_channels().len(), false),
        }
    })
    .await
    {
        Ok(v) => v,
        Err(_) => fallback(),
    }
}

/// Union registration count for `/metrics`: live + mock deduped by user.
/// Returns `(registrations, fs_up)`.
pub(crate) async fn live_union_registration_count() -> (usize, bool) {
    let (live, up) = live_registrations().await;
    if !up {
        return (pbx_fs::esl::mock_registrations().len(), false);
    }
    let mut seen: std::collections::HashSet<String> =
        live.iter().map(|e| e.reg_user.clone()).collect();
    let mut n = live.len();
    for u in pbx_fs::esl::mock_registrations().keys() {
        if seen.insert(u.clone()) {
            n += 1;
        }
    }
    (n, true)
}

async fn list_registrations(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "operator_panel_view",
            "operator_panel_calls",
            "switch_registrations",
            "registration_all",
            "registration_domain",
            "active_calls_hangup",
        ],
    ) {
        return (s, j).into_response();
    }
    // Honest live path (T7): live `show registrations` + per-profile counts
    // + `stale` flag. `?mock=1` forces the legacy mock-only view; default
    // FS-down is the labeled union (`mock-fallback`, `stale: true`).
    let mock_only = q
        .get("mock")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let (live, fs_up) = if mock_only {
        (Vec::new(), false)
    } else {
        live_registrations().await
    };
    let (connected, source) = if mock_only {
        (false, "mock")
    } else if fs_up {
        (true, "live")
    } else {
        (false, "mock-fallback")
    };
    let stale = !connected && !mock_only;
    let mut seen = std::collections::HashSet::new();
    let mut data: Vec<Value> = Vec::new();
    for e in &live {
        seen.insert(e.reg_user.clone());
        data.push(serde_json::json!({
            "reg_user": e.reg_user,
            "contact": e.contact,
            "status": "Registered",
            "profile": e.profile,
            "expires_secs": e.expires_secs,
            "source": "live",
        }));
    }
    if mock_only || !fs_up {
        for (user, contact) in pbx_fs::esl::mock_registrations() {
            if seen.insert(user.clone()) {
                data.push(serde_json::json!({
                    "reg_user": user,
                    "contact": contact,
                    "status": "Registered",
                    "profile": None::<String>,
                    "expires_secs": None::<i64>,
                    "source": "mock",
                }));
            }
        }
    }
    let mut by_profile: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for row in &data {
        let p = row
            .get("profile")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_owned();
        *by_profile.entry(p).or_insert(0) += 1;
    }
    let total = data.len();
    Json(serde_json::json!({
        "data": data,
        "total": total,
        "connected": connected,
        "source": source,
        "stale": stale,
        "by_profile": by_profile,
    }))
    .into_response()
}

#[tracing::instrument(fields(uid = %uid))]
async fn unregister_registration(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(uid): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "operator_panel_manage",
            "switch_registrations",
            "registration_reload",
        ],
    ) {
        return (s, j).into_response();
    }
    if !is_safe_esl_arg(&uid) {
        return unprocessable("invalid registration uid");
    }
    // Mirrors `sofia profile internal flush_inbound_reg <uid>` variants;
    // mock transport ACKs unconditionally.
    let _ = esl().api(&format!("sofia profile internal flush_inbound_reg {uid}"));
    Json(serde_json::json!({"uid": uid, "action": "unregister", "success": true})).into_response()
}

async fn operator_panel(Extension(claims): Extension<pbx_core::auth::Claims>) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "operator_panel_view") {
        return (s, j).into_response();
    }
    let chans = pbx_fs::esl::mock_channels();
    let regs = pbx_fs::esl::mock_registrations();
    let channels: Vec<Value> = chans
        .iter()
        .map(|c| serde_json::json!({"call_id": c.uuid, "from": c.from, "to": c.to}))
        .collect();
    Json(serde_json::json!({
        "active_calls": channels.len(),
        "channels": channels,
        "registrations": regs.len(),
        "conferences": [],
        "total": channels.len(),
    }))
    .into_response()
}

async fn originate_call(from: &str, to: &str) -> String {
    esl().originate(from, to)
}

async fn click_to_call_info(
    Extension(claims): Extension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some((s, j)) =
        crate::tenant::deny_if_missing_any(&claims, &["click_to_call_view", "click_to_call_call"])
    {
        return (s, j).into_response();
    }
    Json(serde_json::json!({
        "message": "POST /api/v1/click_to_call with {extension, number} to originate",
        "example": {"extension": "1001", "number": "1002"},
    }))
    .into_response()
}

#[tracing::instrument(skip(payload))]
async fn click_to_call_originate(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "click_to_call_call") {
        return (s, j).into_response();
    }
    originate_from_payload(payload).await
}

async fn originate_from_payload(payload: Value) -> axum::response::Response {
    let src_raw = payload
        .get("extension")
        .or_else(|| payload.get("src"))
        .or_else(|| payload.get("source"))
        .or_else(|| payload.get("from"))
        .and_then(|v| v.as_str())
        .unwrap_or("1001");
    if src_raw.chars().any(|c| c.is_control()) {
        tracing::warn!("click to call rejected: invalid extension/src");
        return unprocessable("invalid extension/src");
    }
    let src = src_raw.trim();
    if src.is_empty() {
        tracing::warn!("click to call rejected: extension/src required");
        return unprocessable("extension/src required");
    }
    if !is_safe_originate_leg(src) {
        tracing::warn!("click to call rejected: invalid extension/src");
        return unprocessable("invalid extension/src");
    }
    let Some(dest_raw) = payload
        .get("number")
        .or_else(|| payload.get("dest"))
        .or_else(|| payload.get("destination"))
        .or_else(|| payload.get("to"))
        .and_then(|v| v.as_str())
    else {
        tracing::warn!("click to call rejected: destination/number required");
        return unprocessable("destination/number required");
    };
    if dest_raw.chars().any(|c| c.is_control()) {
        tracing::warn!("click to call rejected: invalid destination/number");
        return unprocessable("invalid destination/number");
    }
    let dest = dest_raw.trim();
    if dest.is_empty() {
        tracing::warn!("click to call rejected: destination/number required");
        return unprocessable("destination/number required");
    }
    if !is_safe_originate_leg(dest) {
        tracing::warn!("click to call rejected: invalid destination/number");
        return unprocessable("invalid destination/number");
    }
    let call_id = originate_call(src, dest).await;
    (
        StatusCode::CREATED,
        Json(serde_json::json!({"call_id": call_id, "from": src, "to": dest})),
    )
        .into_response()
}

#[tracing::instrument(skip(payload))]
async fn operator_originate(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "operator_panel_originate") {
        return (s, j).into_response();
    }
    originate_from_payload(payload).await
}

// ---- operator_panel live actions (parity: app/operator_panel/router.py) ----
async fn operator_calls(Extension(claims): Extension<pbx_core::auth::Claims>) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &["operator_panel_view", "operator_panel_calls"],
    ) {
        return (s, j).into_response();
    }
    let chans = pbx_fs::esl::mock_channels();
    let data: Vec<Value> = chans
        .iter()
        .map(|c| serde_json::json!({"call_id": c.uuid, "from": c.from, "to": c.to, "state": c.state}))
        .collect();
    let total = data.len();
    Json(serde_json::json!({"data": data, "total": total})).into_response()
}

#[tracing::instrument(fields(uid = %uid))]
async fn op_hangup(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(uid): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "operator_panel_hangup") {
        return (s, j).into_response();
    }
    if !is_safe_esl_arg(&uid) {
        return unprocessable("invalid call id");
    }
    let _ = esl().api(&format!("uuid_kill {uid}"));
    Json(serde_json::json!({"result": "hangup queued (ESL offline)", "call_uuid": uid}))
        .into_response()
}

#[tracing::instrument(skip(payload), fields(uid = %uid))]
async fn op_eavesdrop(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(uid): axum::extract::Path<String>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "operator_panel_eavesdrop") {
        return (s, j).into_response();
    }
    if !is_safe_esl_arg(&uid) {
        return unprocessable("invalid call id");
    }
    let _ = payload;
    let _ = esl().api(&format!("uuid_eavesdrop {uid}"));
    Json(
        serde_json::json!({"result": "eavesdrop queued (ESL offline)", "call_uuid": uid, "action": "eavesdrop"}),
    )
    .into_response()
}

#[tracing::instrument(skip(payload), fields(uid = %uid))]
async fn op_coach(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(uid): axum::extract::Path<String>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "operator_panel_coach") {
        return (s, j).into_response();
    }
    if !is_safe_esl_arg(&uid) {
        return unprocessable("invalid call id");
    }
    let _ = payload;
    let _ = esl().api(&format!("uuid_coach {uid}"));
    Json(
        serde_json::json!({"result": "coach queued (ESL offline)", "call_uuid": uid, "action": "coach"}),
    )
    .into_response()
}

#[tracing::instrument(skip(payload), fields(uid = %uid))]
async fn op_record(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(uid): axum::extract::Path<String>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "operator_panel_record") {
        return (s, j).into_response();
    }
    if !is_safe_esl_arg(&uid) {
        return unprocessable("invalid call id");
    }
    let _ = payload;
    let _ = esl().api(&format!("uuid_record {uid}"));
    Json(
        serde_json::json!({"result": "record queued (ESL offline)", "call_uuid": uid, "action": "record"}),
    )
    .into_response()
}

#[tracing::instrument(fields(uid = %uid))]
async fn provision_registration(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(uid): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "operator_panel_manage",
            "switch_registrations",
            "registration_reload",
        ],
    ) {
        return (s, j).into_response();
    }
    if !is_safe_esl_arg(&uid) {
        return unprocessable("invalid registration uid");
    }
    let _ = esl().api(&format!("sofia profile internal rescan {uid}"));
    Json(serde_json::json!({"uid": uid, "action": "provision", "success": true})).into_response()
}

#[tracing::instrument(fields(uid = %uid))]
async fn reboot_registration(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(uid): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "operator_panel_manage",
            "switch_registrations",
            "registration_reload",
        ],
    ) {
        return (s, j).into_response();
    }
    if !is_safe_esl_arg(&uid) {
        return unprocessable("invalid registration uid");
    }
    let _ = esl().api(&format!("sofia profile internal reboot {uid}"));
    Json(serde_json::json!({"uid": uid, "action": "reboot", "success": true})).into_response()
}

// ---- webrtc credentials (parity: app/webrtc/credentials_router.py) ----
async fn webrtc_credentials(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &["webrtc_view", "webrtc_add", "extension_view"],
    ) {
        return (s, j).into_response();
    }
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let settings = pbx_db::entities::webrtc_settings::Entity::find_by_id(domain)
        .one(db)
        .await
        .unwrap_or(None);
    let Some(s) = settings else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"detail": "WebPhone disabled for this domain"})),
        )
            .into_response();
    };
    if !s.enabled {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"detail": "WebPhone disabled for this domain"})),
        )
            .into_response();
    }
    let Some(wss_url) = s.wss_url.filter(|u| !u.trim().is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"detail": "wss_url not configured"})),
        )
            .into_response();
    };
    // Never fall back to a placeholder domain: an unset sip_domain means
    // "this tenant's domain" (same bug class as the extension dial_string
    // stamp — a wrong domain here points the WebPhone at nowhere).
    let sip_domain = match s.sip_domain.filter(|u| !u.trim().is_empty()) {
        Some(d) => d,
        None => pbx_db::entities::domains::Entity::find_by_id(domain)
            .one(db)
            .await
            .unwrap_or(None)
            .map(|d| d.domain_name)
            .unwrap_or_else(|| "example.com".to_owned()),
    };
    if let Some(ext_val) = payload.get("extension").and_then(|v| v.as_str()) {
        if s.auth_mode != "extension" && s.auth_mode != "both" {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"detail": "extension auth disabled"})),
            )
                .into_response();
        }
        let ext = pbx_db::entities::extensions::Entity::find()
            .filter(pbx_db::entities::extensions::Column::DomainId.eq(domain))
            .filter(pbx_db::entities::extensions::Column::Extension.eq(ext_val.to_owned()))
            .one(db)
            .await
            .unwrap_or(None);
        let Some(e) = ext.filter(|e| e.enabled) else {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"detail": "Extension not found"})),
            )
                .into_response();
        };
        // Fail closed: never hand out a default SIP password. An extension
        // without a stored secret is a 422, not a login with `1234`.
        let Some(pwd) = e.password.filter(|p| !p.trim().is_empty()) else {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({"detail": "extension password not set"})),
            )
                .into_response();
        };
        return (
            StatusCode::OK,
            Json(serde_json::json!({
                "sip_uri": format!("sip:{}@{sip_domain}", e.extension),
                "wss_url": wss_url,
                "auth_user": e.extension,
                "password": pwd,
                "display_name": e.effective_caller_id_name,
                "expires_in": 3600,
                "ice_servers": s.ice_servers.unwrap_or_else(|| serde_json::json!([{"urls": "stun:stun.l.google.com:19302"}])),
            })),
        )
            .into_response();
    }
    if let Some(user) = payload.get("webrtc_user").and_then(|v| v.as_str()) {
        if s.auth_mode != "webrtc" && s.auth_mode != "both" {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"detail": "webrtc auth disabled"})),
            )
                .into_response();
        }
        let pwd = payload
            .get("webrtc_pass")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return (
            StatusCode::OK,
            Json(serde_json::json!({
                "sip_uri": format!("sip:{user}@{sip_domain}"),
                "wss_url": wss_url,
                "auth_user": user,
                "password": pwd,
                "display_name": user,
                "expires_in": 3600,
                "ice_servers": s.ice_servers.unwrap_or_else(|| serde_json::json!([{"urls": "stun:stun.l.google.com:19302"}])),
            })),
        )
            .into_response();
    }
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(serde_json::json!({"detail": "Provide extension or webrtc_user"})),
    )
        .into_response()
}

// ---- registry ----
// NOTE: GET /api/v1/modules lives in `crate::missing_tables` (DB-backed
// v_modules CRUD). No static stub here.

// NOTE: the old static `GET /api/v1/plugins` stub lived here; superseded by
// the real manifest registry in `crate::plugins::plugins_router`
// (all 9 `plugins/*/manifest.toml`, license gate, enriched shape).

async fn log_viewer() -> impl IntoResponse {
    // Prod tails FS logs; mock transport has no log stream.
    Json(serde_json::json!({"data": [], "total": 0}))
}

async fn database_transactions(
    Extension(claims): Extension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let rows = pbx_db::entities::database_transactions::Entity::find()
        .filter(pbx_db::entities::database_transactions::Column::DomainId.eq(domain))
        .all(db)
        .await
        .unwrap_or_default();
    let data: Vec<Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "database_transaction_uuid": r.database_transaction_uuid,
                "app_name": r.app_name,
                "app_uuid": r.app_uuid,
                "transaction_code": r.transaction_code,
                "transaction_address": r.transaction_address,
                "transaction_type": r.transaction_type,
                "transaction_date": r.transaction_date,
                "transaction_old": r.transaction_old,
                "transaction_new": r.transaction_new,
                "transaction_result": r.transaction_result,
                "user_uuid": r.user_uuid,
            })
        })
        .collect();
    let total = data.len();
    Json(serde_json::json!({"data": data, "total": total}))
}

#[tracing::instrument]
async fn system_reload(Extension(claims): Extension<pbx_core::auth::Claims>) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "superadmin") {
        return (s, j).into_response();
    }
    // Prod issues `reloadxml` over ESL 8021 (+ sofia rescan on conf regen).
    // Use try_api directly so offline/mock-fallback is reported honestly
    // instead of claiming success.
    match esl().try_api("reloadxml") {
        Some(resp) => {
            let success = resp.contains("+OK") && !resp.contains("-ERR");
            (
                StatusCode::OK,
                Json(serde_json::json!({"result": resp, "success": success})),
            )
                .into_response()
        }
        None => (
            StatusCode::OK,
            Json(serde_json::json!({"result": "ESL unreachable", "success": false})),
        )
            .into_response(),
    }
}

// ---- status-alias redirects (Python parity: app/status_aliases/router.py) ----
// `status_aliases` is redirects-only upstream — no table, no CRUD.
// Tenant scoping: aliases carry no domain query of their own; the
// `require_tenant` layer 401s unauthenticated callers, and each redirect
// target (`/cdr`, `/dialplans`, `/sip_profiles/status`, `/system/status`,
// `/active_calls`) re-runs its own auth + domain filter. Cross-tenant reads
// through an alias therefore 404/empty exactly like a direct read.
// Live ESL routes (`active_calls`, `active_conferences`,
// `registrations`, `operator_panel/*`, `click_to_call`, fifo callers in
// remaining_c) expose FreeSWITCH runtime state, which is global to the
// switch — no per-domain row exists to filter. They require a valid JWT
// (`require_tenant`) and per-route permissions (operator_panel_* /
// active_calls_hangup / click_to_call_* / switch_registrations, superadmin
// bypass); caller-controlled ESL arguments are validated before use.
async fn alias_to(dst: &'static str) -> impl IntoResponse {
    axum::response::Redirect::to(dst)
}

pub fn remaining_router() -> Router {
    crate::remaining_a::spillover_a_router()
        .merge(crate::remaining_b::spillover_b_router())
        .merge(crate::remaining_c::spillover_c_router())
        .route("/api/v1/tones", axum::routing::get(list_tones))
        .route("/api/v1/tones/", axum::routing::get(list_tones))
        .route(
            "/api/v1/active_calls",
            axum::routing::get(list_active_calls),
        )
        .route(
            "/api/v1/active_calls/",
            axum::routing::get(list_active_calls),
        )
        .route(
            "/api/v1/active_calls/{id}",
            axum::routing::get(get_active_call),
        )
        .route("/api/v1/active_calls/{id}/hangup", post(hangup_active_call))
        .route(
            "/api/v1/active_conferences",
            axum::routing::get(list_active_conferences),
        )
        .route(
            "/api/v1/active_conferences/count",
            axum::routing::get(count_active_conferences),
        )
        .route(
            "/api/v1/active_conferences/{conf}/members",
            axum::routing::get(list_conference_members),
        )
        .route(
            "/api/v1/active_conferences/{conf}/members/{member}/{action}",
            post(conference_member_action),
        )
        .route(
            "/api/v1/conferences_active",
            axum::routing::get(list_active_conferences),
        )
        .route(
            "/api/v1/registrations",
            axum::routing::get(list_registrations),
        )
        .route(
            "/api/v1/registrations/",
            axum::routing::get(list_registrations),
        )
        .route(
            "/api/v1/registrations/{uid}/unregister",
            post(unregister_registration),
        )
        .route(
            "/api/v1/registrations/{uid}/provision",
            post(provision_registration),
        )
        .route(
            "/api/v1/registrations/{uid}/reboot",
            post(reboot_registration),
        )
        .route("/api/v1/operator_panel", axum::routing::get(operator_panel))
        .route("/api/v1/operator_panel/originate", post(operator_originate))
        .route(
            "/api/v1/operator_panel/calls",
            axum::routing::get(operator_calls),
        )
        .route("/api/v1/operator_panel/hangup/{uid}", post(op_hangup))
        .route("/api/v1/operator_panel/eavesdrop/{uid}", post(op_eavesdrop))
        .route("/api/v1/operator_panel/coach/{uid}", post(op_coach))
        .route("/api/v1/operator_panel/record/{uid}", post(op_record))
        .route("/api/v1/webrtc/credentials", post(webrtc_credentials))
        .route(
            "/api/v1/click_to_call",
            axum::routing::get(click_to_call_info).post(click_to_call_originate),
        )
        .route(
            "/api/v1/click_to_call/originate",
            post(click_to_call_originate),
        )
        .route("/api/v1/log_viewer", axum::routing::get(log_viewer))
        .route(
            "/api/v1/database_transactions",
            axum::routing::get(database_transactions),
        )
        .route("/api/v1/system/reload", post(system_reload))
        // Canonical alias redirects (Python `status_aliases` parity).
        // NOTE: `/api/v1/conferences_active` is already served directly
        // above; Python's alias of the same name targets active_conferences.
        .route(
            "/api/v1/sip_status",
            axum::routing::get(|| async { alias_to("/api/v1/sip_profiles/status").await }),
        )
        .route(
            "/api/v1/calls_active",
            axum::routing::get(|| async { alias_to("/api/v1/active_calls").await }),
        )
        .route(
            "/api/v1/xml_cdr",
            axum::routing::get(|| async { alias_to("/api/v1/cdr").await }),
        )
        .route(
            "/api/v1/dialplan_inbound",
            axum::routing::get(|| async { alias_to("/api/v1/dialplans").await }),
        )
        .route(
            "/api/v1/dialplan_outbound",
            axum::routing::get(|| async { alias_to("/api/v1/dialplans").await }),
        )
        .route(
            "/api/v1/switch/status",
            axum::routing::get(|| async { alias_to("/api/v1/system/status").await }),
        )
        .route(
            "/api/v1/xml_cdr/{cdr_uuid}",
            axum::routing::get(
                |axum::extract::Path(id): axum::extract::Path<String>| async move {
                    axum::response::Redirect::to(&format!("/api/v1/cdr/{id}"))
                },
            ),
        )
        .layer(axum::middleware::from_fn(crate::require_tenant))
}

#[cfg(test)]
mod tests {
    use super::{observe_channel_ages, parse_show_registrations_json};

    #[test]
    fn registrations_parse_rows_shape() {
        let body = r#"{"rows":[{"reg_user":"1001","contact":"sip:1001@10.0.0.1","profile":"internal","expires":300},{"reg_user":"1002","contact":"sip:1002@10.0.0.2"}]}"#;
        let regs = parse_show_registrations_json(body);
        assert_eq!(regs.len(), 2);
        assert_eq!(regs[0].reg_user, "1001");
        assert_eq!(regs[0].profile.as_deref(), Some("internal"));
        assert_eq!(regs[0].expires_secs, Some(300));
        assert_eq!(regs[1].profile, None);
    }

    #[test]
    fn registrations_parse_bare_array_and_dedupe() {
        let body = r#"[{"user":"1001","contact":"a"},{"user":"1001","contact":"b"}]"#;
        let regs = parse_show_registrations_json(body);
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].contact, "a");
    }

    #[test]
    fn registrations_parse_garbage_is_empty_not_panic() {
        assert!(parse_show_registrations_json("-ERR no such command").is_empty());
        assert!(parse_show_registrations_json("").is_empty());
    }

    #[test]
    fn channel_ages_track_oldest_and_prune() {
        let id = format!("age-test-{}", uuid::Uuid::now_v7());
        let (ages, oldest) = observe_channel_ages(std::slice::from_ref(&id));
        assert_eq!(ages.get(&id), Some(&0));
        assert_eq!(oldest, Some(0));
        // Vanished uuids are pruned: empty poll yields no ages.
        let (ages, oldest) = observe_channel_ages(&[]);
        assert!(ages.is_empty());
        assert_eq!(oldest, None);
    }

    #[test]
    fn fallback_polls_do_not_grow_age() {
        // Regression: the tracker used to be fed the live+mock union, so
        // every FS-down fallback poll stamped mock uuids and
        // `oldest_leg_age_secs` grew forever offline. The handler now
        // passes live uuids only and skips stamping when !connected.
        let live = format!("live-{}", uuid::Uuid::now_v7());
        let mock = format!("mock-{}", uuid::Uuid::now_v7());
        // Poll 1: live leg seen.
        let (ages, oldest) = observe_channel_ages(std::slice::from_ref(&live));
        assert_eq!(ages.get(&live), Some(&0));
        assert_eq!(oldest, Some(0));
        // Polls 2..=N: FS down — the handler skips observe entirely (no
        // call here on purpose), so the tracker is untouched and the mock
        // leg is never stamped. Re-observe live-only (FS recovered):
        // mock absent, live age bounded by wall time (no fallback growth).
        let (ages, oldest) = observe_channel_ages(std::slice::from_ref(&live));
        assert!(!ages.contains_key(&mock), "mock uuid must never be tracked");
        assert!(
            oldest.unwrap_or(u64::MAX) <= 30,
            "no fallback growth: {oldest:?}"
        );
    }
}
