use axum::{
    extract::rejection::JsonRejection,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

// ---- schemas (parity with app/auth/schemas.py) ----
#[derive(Debug, Deserialize)]
struct LoginRequest {
    username: String,
    password: String,
    domain: Option<String>,
    #[serde(default, alias = "domain_name")]
    domain_name: Option<String>,
    /// TOTP code for the second-factor step (PHP totp.php parity: password
    /// + `authentication_code` in one login when the user already knows it).
    #[serde(default)]
    code: Option<String>,
}

#[derive(Debug, Serialize)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    expires_in: u32,
    /// Present on login + refresh-token rotation; absent (`None`) on the
    /// legacy stateless access-token re-mint path.
    refresh_token: Option<String>,
}

/// Refresh-token lifetime: 30 days (access tokens stay 1h).
const REFRESH_TTL_SECS: u64 = 30 * 24 * 3600;

/// Ensure the tenant `domains` row exists (idempotent) so rotation
/// family rows satisfy their FK on fresh/stub tenants.
async fn ensure_domain_row<C>(db: &C, did: uuid::Uuid, dname: &str)
where
    C: sea_orm::ConnectionTrait,
{
    use sea_orm::EntityTrait;
    if pbx_db::entities::domains::Entity::find_by_id(did)
        .one(db)
        .await
        .unwrap_or(None)
        .is_some()
    {
        return;
    }
    let now = crate::routing_db::now();
    let am = pbx_db::entities::domains::ActiveModel {
        domain_id: sea_orm::Set(did),
        domain_name: sea_orm::Set(dname.to_owned()),
        enabled: sea_orm::Set(true),
        description: sea_orm::Set(None),
        created_at: sea_orm::Set(now),
        updated_at: sea_orm::Set(now),
    };
    let _ = pbx_db::entities::domains::Entity::insert(am).exec(db).await;
}

/// Tenant-scoped transaction for login-time writes (no claims exist yet).
/// Mirrors `routing_db::tenant_txn` with an explicit domain.
async fn scoped_txn(domain: uuid::Uuid) -> Result<sea_orm::DatabaseTransaction, ()> {
    use sea_orm::TransactionTrait;
    let db = crate::routing_db::conn().await;
    let txn = db.begin().await.map_err(|_| ())?;
    pbx_db::set_tenant(&txn, &domain.to_string())
        .await
        .map_err(|_| ())?;
    Ok(txn)
}

/// Login pair: short-lived access + rotation family, falling back to a
/// stateless access token if the family row cannot be stored.
async fn login_pair_for(
    user: &pbx_db::entities::users::Model,
    perms: &[String],
) -> (HeaderMap, Json<TokenResponse>) {
    let access = full_token_for(user, perms);
    let refresh = match scoped_txn(user.domain_id).await {
        Ok(txn) => {
            ensure_domain_row(&txn, user.domain_id, &user.domain_id.to_string()).await;
            let r =
                mint_refresh_family(&txn, user.user_uuid, user.domain_id, &user.username, perms)
                    .await;
            let _ = txn.commit().await;
            r
        }
        Err(_) => None,
    };
    token_pair_response(access, refresh)
}

/// Mint a refresh-token family row + signed refresh JWT (rotation root).
/// The caller owns the transaction (tenant-scoped so Postgres RLS sees
/// the insert); on failure returns `None` and login falls back to a
/// stateless access token rather than failing the login.
async fn mint_refresh_family<C>(
    db: &C,
    user_uuid: uuid::Uuid,
    domain: uuid::Uuid,
    username: &str,
    permissions: &[String],
) -> Option<String>
where
    C: sea_orm::ConnectionTrait,
{
    use pbx_db::entities::refresh_tokens;
    use sea_orm::{ActiveModelTrait, Set};
    let jti = uuid::Uuid::now_v7();
    let now = crate::routing_db::now();
    let am = refresh_tokens::ActiveModel {
        token_uuid: Set(jti),
        domain_id: Set(domain),
        user_uuid: Set(user_uuid),
        family_id: Set(uuid::Uuid::now_v7()),
        replaced_by: Set(None),
        revoked: Set(false),
        expires_at: Set(now + chrono::Duration::seconds(REFRESH_TTL_SECS as i64)),
        created_at: Set(now),
        updated_at: Set(now),
    };
    if am.insert(db).await.is_err() {
        return None;
    }
    Some(pbx_core::auth::encode_refresh_claims(
        &user_uuid.to_string(),
        &domain.to_string(),
        username,
        permissions,
        REFRESH_TTL_SECS,
        &jti.to_string(),
    ))
}

/// Revoke a whole rotation family (reuse detection). Returns the DB error so
/// callers can log best-effort failures without changing response codes.
async fn revoke_family<C>(db: &C, family_id: uuid::Uuid) -> Result<(), sea_orm::DbErr>
where
    C: sea_orm::ConnectionTrait,
{
    use pbx_db::entities::refresh_tokens;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    refresh_tokens::Entity::update_many()
        .col_expr(
            refresh_tokens::Column::Revoked,
            sea_orm::sea_query::Expr::value(true),
        )
        .filter(refresh_tokens::Column::FamilyId.eq(family_id))
        .exec(db)
        .await?;
    Ok(())
}

/// Revoke every refresh-token family belonging to `user_uuid` in `domain`.
/// Used by logout and password reset so all sessions die server-side.
async fn revoke_all_for_user<C>(
    db: &C,
    user_uuid: uuid::Uuid,
    domain: uuid::Uuid,
) -> Result<u64, sea_orm::DbErr>
where
    C: sea_orm::ConnectionTrait,
{
    use pbx_db::entities::refresh_tokens;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let res = refresh_tokens::Entity::update_many()
        .col_expr(
            refresh_tokens::Column::Revoked,
            sea_orm::sea_query::Expr::value(true),
        )
        .col_expr(
            refresh_tokens::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(crate::routing_db::now()),
        )
        .filter(refresh_tokens::Column::UserUuid.eq(user_uuid))
        .filter(refresh_tokens::Column::DomainId.eq(domain))
        .exec(db)
        .await?;
    Ok(res.rows_affected)
}

/// Rotation path: validate the presented refresh `jti`, mint the successor
/// pair in the same family, revoke the presented row. Any other outcome
/// (unknown/rotated/revoked/expired/bound-mismatch row) revokes the claimed
/// family and answers 401 — a stolen token is single-use.
#[tracing::instrument(skip(claims))]
async fn rotate_refresh(
    claims: &pbx_core::auth::Claims,
    jti: uuid::Uuid,
    client: &str,
) -> Result<(HeaderMap, Json<TokenResponse>), StatusCode> {
    use pbx_db::entities::refresh_tokens;
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(claims);
    let txn = crate::routing_db::tenant_txn(db, claims)
        .await
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    let row = refresh_tokens::Entity::find_by_id(jti)
        .filter(refresh_tokens::Column::DomainId.eq(domain))
        .one(&txn)
        .await
        .unwrap_or(None);
    let now = crate::routing_db::now();
    let valid = match &row {
        Some(r) => {
            !r.revoked
                && r.replaced_by.is_none()
                && r.expires_at > now
                && r.user_uuid.to_string() == claims.sub
                && r.domain_id == domain
        }
        None => false,
    };
    if !valid {
        if let Some(r) = row {
            if let Err(e) = revoke_family(&txn, r.family_id).await {
                tracing::warn!(error = %e, family_id = %r.family_id, "refresh reuse: family revoke failed");
            }
            if let Err(e) = txn.commit().await {
                tracing::warn!(error = %e, "refresh reuse: commit failed");
            }
        }
        tracing::warn!(username = %claims.username, client = %client, "refresh rejected: token reuse or expiry");
        return Err(StatusCode::UNAUTHORIZED);
    }
    let r = row.unwrap_or_else(|| unreachable!("checked above"));
    // Fresh permissions from the user row when it exists; otherwise the
    // presented claims (stub/test logins have no DB user — same trust as
    // the legacy stateless path).
    let uid = r.user_uuid;
    let family = r.family_id;
    let (username, perms) = match pbx_db::entities::users::Entity::find_by_id(uid)
        .one(&txn)
        .await
        .unwrap_or(None)
    {
        Some(u) if u.enabled => (u.username, user_permissions(&txn, uid).await),
        Some(u) => (u.username, Vec::new()),
        None => (claims.username.clone(), claims.permissions.clone()),
    };
    let access =
        pbx_core::auth::encode_claims(&uid.to_string(), &domain.to_string(), &username, &perms);
    let jti2 = uuid::Uuid::now_v7();
    let refresh = pbx_core::auth::encode_refresh_claims(
        &uid.to_string(),
        &domain.to_string(),
        &username,
        &perms,
        REFRESH_TTL_SECS,
        &jti2.to_string(),
    );
    let mut am: refresh_tokens::ActiveModel = r.into();
    am.revoked = Set(true);
    am.replaced_by = Set(Some(jti2));
    am.updated_at = Set(now);
    if let Err(e) = am.update(&txn).await {
        tracing::warn!(error = %e, "refresh rotation: revoke old token failed");
        return Err(StatusCode::UNAUTHORIZED);
    }
    let am2 = refresh_tokens::ActiveModel {
        token_uuid: Set(jti2),
        domain_id: Set(domain),
        user_uuid: Set(uid),
        family_id: Set(family),
        replaced_by: Set(None),
        revoked: Set(false),
        expires_at: Set(now + chrono::Duration::seconds(REFRESH_TTL_SECS as i64)),
        created_at: Set(now),
        updated_at: Set(now),
    };
    if let Err(e) = am2.insert(&txn).await {
        tracing::warn!(error = %e, "refresh rotation: successor insert failed");
        return Err(StatusCode::UNAUTHORIZED);
    }
    if let Err(e) = txn.commit().await {
        tracing::warn!(error = %e, "refresh rotation: commit failed");
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(token_pair_response(access, Some(refresh)))
}

// UserRead parity: app/auth/schemas.py::UserRead
// {user_uuid, username, email, domain_id, enabled} — NO `sub` alias.
// NOTE: test/stub tokens carry opaque domain strings ("default"); prod tokens
// carry real UUIDs. `domain_id` serializes as the raw claim string.
#[derive(Debug, Serialize)]
struct UserRead {
    user_uuid: String,
    username: String,
    email: Option<String>,
    domain_id: String,
    enabled: bool,
}

fn unauthorized() -> (StatusCode, &'static str) {
    (StatusCode::UNAUTHORIZED, "Invalid credentials")
}

// ---- auth throttle (track A4: in-house fixed-window, std-only) ----
//
// No new crates: a process-local `HashMap<key, (count, window_expiry)>`
// behind a `Mutex`. Each anonymous auth endpoint gets its own key space,
// limit, and window (see `auth_throttle`). Outer edge layers (nginx
// `limit_req`, fail2ban in `docker/fail2ban`) sit in front of the API;
// this is the last-resort backstop for traffic that reaches axum directly.
//
// Keying is per-account/per-token (not only per-IP) so the shared-process
// test suites — which carry no forwarding headers and therefore share the
// `direct` IP key — stay deterministic: suites use unique usernames,
// tokens, and emails, so legitimate test traffic never trips these
// limits. Per-IP spraying above these rates is caught by nginx (5r/m on
// login) + fail2ban in front of the API.
//
// Login semantics (brute-force control): ONLY failed logins consume the
// per-(ip,user) budget, and one success clears that key's failure counter.
// Successful logins — however many, however fast — must never trip the
// limiter (a 12-login burst in one process deterministically 429'd under
// count-all-attempts). The middleware therefore only PROBES the login
// buckets; `login_handler` records failures (`note_login_failure`) and
// clears on success (`note_login_success`). mfa_verify / reset buckets
// count every hit at the middleware: a verify success consumes its
// challenge token anyway, so probe-then-record would add nothing.
const LOGIN_PER_ACCOUNT_LIMIT: u32 = 10; // per (ip, username) per minute
const LOGIN_PER_IP_LIMIT: u32 = 60; // per ip per minute (spray backstop)
const MFA_VERIFY_LIMIT: u32 = 5; // per (ip, mfa_token) per minute
const MFA_CONFIRM_LIMIT: u32 = 5; // per (ip, user) per minute
const RESET_REQUEST_LIMIT: u32 = 5; // per (ip, email) per 5 minutes
const RESET_REQUEST_IP_LIMIT: u32 = 20; // per ip per 5 minutes (rotation backstop)
const RESET_CONFIRM_LIMIT: u32 = 10; // per ip per 5 minutes
const WINDOW_MIN_SECS: u64 = 60;
const WINDOW_5MIN_SECS: u64 = 300;

/// Window for the two login failure buckets. Each login costs ~2-6s here
/// (bcrypt cost-12 under box contention), so 11 sequential test logins can
/// span longer than the prod 60s window and the window would expire
/// mid-test — a timing flake, not a logic bug. Test builds therefore use a
/// long window so the trip/reset unit tests are load-independent; the
/// prod binary keeps the 60s window.
#[cfg(test)]
const LOGIN_WINDOW_SECS: u64 = 3600;
#[cfg(not(test))]
const LOGIN_WINDOW_SECS: u64 = WINDOW_MIN_SECS;

/// One fixed-window bucket map for all auth endpoints.
static AUTH_WINDOWS: OnceLock<Mutex<HashMap<String, (u32, std::time::Instant)>>> = OnceLock::new();

fn auth_windows() -> &'static Mutex<HashMap<String, (u32, std::time::Instant)>> {
    AUTH_WINDOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Fixed-window check: allow up to `limit` hits per `window_secs` for
/// `key`. Returns `true` when the hit is allowed (and records it).
fn throttle_check(key: &str, limit: u32, window_secs: u64) -> bool {
    let now = std::time::Instant::now();
    let window = std::time::Duration::from_secs(window_secs.max(1));
    let mut map = auth_windows().lock().unwrap_or_else(|e| e.into_inner());
    // Opportunistic prune so scanner sweeps can't grow the map unbounded.
    if map.len() > 4096 {
        map.retain(|_, (_, exp)| *exp > now);
    }
    match map.get_mut(key) {
        Some((count, exp)) if now < *exp => {
            if *count < limit {
                *count += 1;
                true
            } else {
                false
            }
        }
        _ => {
            map.insert(key.to_owned(), (1, now + window));
            true
        }
    }
}

/// Peek at a bucket WITHOUT recording: `true` when `key` is currently
/// under `limit` (missing or expired buckets are under). Login uses this
/// in the middleware so successes never consume budget; failures are
/// recorded later by `note_login_failure`.
fn throttle_allowed(key: &str, limit: u32) -> bool {
    let map = auth_windows().lock().unwrap_or_else(|e| e.into_inner());
    match map.get(key) {
        Some((count, exp)) if std::time::Instant::now() < *exp => *count < limit,
        _ => true,
    }
}

/// Drop a bucket outright (login success clears the (ip,user) failures).
fn throttle_reset(key: &str) {
    auth_windows()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(key);
}

/// Canonical per-account login bucket. Normalization matches the
/// middleware (`trim` + lowercase) so probe and record hit one key.
fn login_account_key(ip: &str, username_raw: &str) -> String {
    format!("login:{ip}:{}", username_raw.trim().to_lowercase())
}

/// Coarser per-IP spray backstop for login.
fn login_ip_key(ip: &str) -> String {
    format!("login-ip:{ip}")
}

/// Per-challenge mfa_verify bucket key. Keys on the TRAILING 32 chars of
/// the token (the signature tail): the leading chars are the constant JWT
/// header/prefix, so taking the head would collapse every challenge from
/// one IP into a single bucket and defeat per-token isolation.
fn mfa_verify_key(ip: &str, token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    let start = chars.len().saturating_sub(32);
    let tk: String = chars[start..].iter().collect();
    format!("mfa_verify:{ip}:{tk}")
}

/// Per-(ip,user) mfa_confirm bucket: pending enrolments live 10 minutes,
/// so guesses against one session must be throttled in-app.
fn mfa_confirm_key(ip: &str, user_id: &str) -> String {
    format!("mfa_confirm:{ip}:{user_id}")
}

/// Record ONE failed login against both login buckets. Returns `true`
/// when still under both limits (caller answers 401), `false` when a
/// bucket just tripped (caller answers 429). The window is
/// `LOGIN_WINDOW_SECS` (test builds use a long window; see its docs).
fn note_login_failure(ip: &str, username_raw: &str) -> bool {
    let ok_acct = throttle_check(
        &login_account_key(ip, username_raw),
        LOGIN_PER_ACCOUNT_LIMIT,
        LOGIN_WINDOW_SECS,
    );
    let ok_ip = throttle_check(&login_ip_key(ip), LOGIN_PER_IP_LIMIT, LOGIN_WINDOW_SECS);
    ok_acct && ok_ip
}

/// A successful login clears the per-(ip,user) failure counter. The
/// per-IP spray bucket is aggregate across users, so one user's success
/// must not clear other users' failures — it is left alone (and since
/// only failures increment it, successes never trip it either).
fn note_login_success(ip: &str, username_raw: &str) {
    throttle_reset(&login_account_key(ip, username_raw));
}

/// Failed-login outcome: records the failure and answers 401, or 429 when
/// the failure just tripped a login bucket. Trips keep the
/// `login rejected: throttled` prefix so the fail2ban filter counts them.
fn login_rejected(ip: &str, username_raw: &str) -> (StatusCode, &'static str) {
    // Feed the T7 counters (`/api/v1/auth/failures`,
    // `pbx_login_rejected_total`): every handler-side login failure lands
    // here, including the 429 trip below. Throttle state untouched.
    crate::metrics::record_login_rejection(username_raw, ip);
    if note_login_failure(ip, username_raw) {
        unauthorized()
    } else {
        tracing::warn!(endpoint = "login", client = %ip, "login rejected: throttled");
        (StatusCode::TOO_MANY_REQUESTS, "rate limited, retry later")
    }
}

/// Best-effort client key: first `X-Forwarded-For` hop, else `X-Real-IP`,
/// else `direct` (tests + direct-to-API traffic carry no forwarding headers).
fn throttle_client(headers: &HeaderMap) -> String {
    if let Some(fwd) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(first) = fwd
            .split(',')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return first.to_owned();
        }
    }
    if let Some(real) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()) {
        let t = real.trim();
        if !t.is_empty() {
            return t.to_owned();
        }
    }
    "direct".to_owned()
}

fn throttled(endpoint: &str, client: &str) -> (StatusCode, Json<serde_json::Value>) {
    // Middleware-side trip: the request never reached the handler, so
    // `login_rejected` didn't fire. Feed the T7 counters for the login
    // surface too (no account key is plumbed here — tag by endpoint).
    // Reset-request/confirm trips are reset abuse, not login rejections,
    // so they stay out of the login series. Throttle state untouched.
    if endpoint == "login" || endpoint == "mfa_verify" {
        crate::metrics::record_login_rejection(endpoint, client);
    }
    // Message keeps the `login rejected` prefix so the fail2ban
    // `ohngea-api` filter counts throttle trips as auth attacks.
    tracing::warn!(endpoint, client = %client, "login rejected: throttled");
    (
        StatusCode::TOO_MANY_REQUESTS,
        Json(serde_json::json!({"detail": "rate limited, retry later"})),
    )
}

/// Route-layer throttle for the four anonymous auth endpoints (wired in
/// `auth_router`). Reads the JSON body to build per-account/per-token keys,
/// then rebuilds the request (the body is consumed by the read).
async fn auth_throttle(
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path().to_owned();
    let is_login = path.ends_with("/auth/login");
    let is_verify = path.ends_with("/auth/mfa/verify");
    let is_reset_req = path.ends_with("/password-reset/request");
    let is_reset_confirm = path.ends_with("/password-reset/confirm");
    if !(is_login || is_verify || is_reset_req || is_reset_confirm) {
        return next.run(req).await;
    }
    let (parts, body) = req.into_parts();
    let ip = throttle_client(&parts.headers);
    let bytes = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(b) => b,
        Err(_) => return throttled("body", &ip).into_response(),
    };
    // Unparseable bodies still count against the key on the
    // count-at-middleware endpoints (mfa_verify/reset): attackers sending
    // garbage must not bypass those windows. Login instead probes here and
    // records the failure in the handler (where the outcome is known), so
    // garbage logins fall into the empty-username account bucket there.
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    let endpoint = if is_login {
        "login"
    } else if is_verify {
        "mfa_verify"
    } else if is_reset_req {
        "reset_request"
    } else {
        "reset_confirm"
    };
    let allowed = if is_login {
        // Probe only: successes must never consume budget (see
        // `note_login_failure` / `note_login_success`). Normalization here
        // matches `login_account_key` so probe and record hit one key.
        let user = v
            .get("username")
            .and_then(|u| u.as_str())
            .unwrap_or("")
            .trim()
            .to_lowercase();
        throttle_allowed(&login_account_key(&ip, &user), LOGIN_PER_ACCOUNT_LIMIT)
            && throttle_allowed(&login_ip_key(&ip), LOGIN_PER_IP_LIMIT)
    } else if is_verify {
        let tok = v.get("mfa_token").and_then(|t| t.as_str()).unwrap_or("");
        // Signature-tail key (see `mfa_verify_key`): the JWT head is
        // constant, so head-keying would merge all of one IP's challenges.
        throttle_check(&mfa_verify_key(&ip, tok), MFA_VERIFY_LIMIT, WINDOW_MIN_SECS)
    } else if is_reset_req {
        let email = v
            .get("email")
            .and_then(|e| e.as_str())
            .unwrap_or("")
            .trim()
            .to_lowercase();
        // Per-(ip,email) alone is rotated away by varying the email; the
        // per-IP aggregate backstop catches that.
        throttle_check(
            &format!("reset_req:{ip}:{email}"),
            RESET_REQUEST_LIMIT,
            WINDOW_5MIN_SECS,
        ) && throttle_check(
            &format!("reset_req_ip:{ip}"),
            RESET_REQUEST_IP_LIMIT,
            WINDOW_5MIN_SECS,
        )
    } else {
        throttle_check(
            &format!("reset_confirm:{ip}"),
            RESET_CONFIRM_LIMIT,
            WINDOW_5MIN_SECS,
        )
    };
    if !allowed {
        return throttled(endpoint, &ip).into_response();
    }
    let req = axum::http::Request::from_parts(parts, axum::body::Body::from(bytes));
    next.run(req).await
}

// ---- TOTP pending enrolment (track A4) ----
//
// `mfa_enroll` no longer activates the secret on write: it stages a pending
// secret in this process-local map (10-minute TTL) and returns it with the
// `otpauth://` URL. `mfa_confirm` verifies a code against the pending secret
// and only then persists `user_totp_secret`. Until confirmed, password login
// keeps working WITHOUT an MFA challenge (the account is not yet
// second-factor-gated).
//
// Single-instance caveat: pending state is process-local. Behind multiple
// API replicas, pin enrol+confirm to one replica (sticky sessions) or
// promote this to a shared store (follow-up; needs a migration, deliberately
// out of A4 scope — no live-tested conf or schema is touched here).
static MFA_PENDING: OnceLock<Mutex<HashMap<String, (String, std::time::Instant)>>> =
    OnceLock::new();

/// Pending enrolments: user_uuid -> (secret, expires_at).
fn mfa_pending() -> &'static Mutex<HashMap<String, (String, std::time::Instant)>> {
    MFA_PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Stage a pending secret with a 10-minute TTL.
fn stage_pending_enrol(user_id: &uuid::Uuid, secret: String) {
    let exp = std::time::Instant::now() + std::time::Duration::from_secs(600);
    let mut map = mfa_pending().lock().unwrap_or_else(|e| e.into_inner());
    if map.len() > 1024 {
        let now = std::time::Instant::now();
        map.retain(|_, (_, e)| *e > now);
    }
    map.insert(user_id.to_string(), (secret, exp));
}

/// Fetch the live pending secret (pruning expired entries). Wrong codes keep
/// the entry until expiry so the user can retry; the 10-minute TTL plus the
/// already-authenticated-session requirement bounds guessing. Consumed only
/// via `clear_pending_enrol` after a successful confirm.
fn take_pending_enrol(user_id: &str) -> Option<String> {
    let mut map = mfa_pending().lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    map.retain(|_, (_, e)| *e > now);
    map.get(user_id).map(|(s, _)| s.clone())
}

fn clear_pending_enrol(user_id: &str) {
    if let Ok(mut map) = mfa_pending().lock() {
        map.remove(user_id);
    }
}

fn cookie_secure_suffix() -> &'static str {
    match std::env::var("COOKIE_SECURE") {
        Ok(v) if matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes") => {
            "; Secure"
        }
        _ => "",
    }
}

fn set_auth_cookie(headers: &mut HeaderMap, token: &str) {
    let cookie = format!(
        "access_token={token}; HttpOnly; Path=/; SameSite=Lax; Max-Age=3600{}",
        cookie_secure_suffix()
    );
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        headers.insert(header::SET_COOKIE, v);
    }
}

fn token_response(token: String) -> (HeaderMap, Json<TokenResponse>) {
    token_pair_response(token, None)
}

fn token_pair_response(
    access: String,
    refresh: Option<String>,
) -> (HeaderMap, Json<TokenResponse>) {
    let mut headers = HeaderMap::new();
    set_auth_cookie(&mut headers, &access);
    (
        headers,
        Json(TokenResponse {
            access_token: access,
            token_type: "Bearer".to_string(),
            expires_in: 3600,
            refresh_token: refresh,
        }),
    )
}

// bcrypt wiring (parity with app/auth/service.py::authenticate): the user row
// is looked up scoped to the resolved domain and verified against the
// stored hash. Debug keeps the historical stub fallback (empty test DB,
// unit tests, fresh boots); release returns None → 401 unless a real user
// verifies.
//
// Domain resolution: explicit `domain`/`domain_name` wins; otherwise a
// `user@domain` suffix is split off. The scope accepts a UUID or a
// domain_name; unknown → None (callers answer 401, never stub).
// No global username-only lookup happens once a scope was requested.
//
// Second factor (PHP `core/authentication/resources/classes/plugins/totp.php`
// parity): when `user_totp_secret` is set the password step returns a
// short-lived `mfa:pending` challenge instead of a session token; the client
// completes login via `POST /auth/mfa/verify` (or single-step with `code`).
async fn resolve_domain_id(db: &sea_orm::DatabaseConnection, domain: &str) -> Option<uuid::Uuid> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let t = domain.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(id) = t.parse::<uuid::Uuid>() {
        // UUID scope must exist, otherwise the domain is unknown → 401.
        if pbx_db::entities::domains::Entity::find_by_id(id)
            .one(db)
            .await
            .unwrap_or(None)
            .is_some()
        {
            return Some(id);
        }
        return None;
    }
    if let Ok(Some(r)) = pbx_db::entities::domains::Entity::find()
        .filter(pbx_db::entities::domains::Column::DomainName.eq(t.to_owned()))
        .one(db)
        .await
    {
        return Some(r.domain_id);
    }
    // Legacy opaque test scope ("default"): deterministic UUIDv5 mapping
    // (routing_db::domain parity) so stub logins keep working pre-bootstrap.
    if t == "default" {
        return Some(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, t.as_bytes()));
    }
    None
}

/// Real permissions for `user` (Python
/// `app/auth/service.py::get_user_permissions` parity): permission names via
/// `user_groups` → `group_permissions` → `permissions`, plus group names so
/// a `superadmin` group grants the bypass.
async fn user_permissions<C>(db: &C, user_uuid: uuid::Uuid) -> Vec<String>
where
    C: sea_orm::ConnectionTrait,
{
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let mems = pbx_db::entities::user_groups::Entity::find()
        .filter(pbx_db::entities::user_groups::Column::UserUuid.eq(user_uuid))
        .all(db)
        .await
        .unwrap_or_default();
    if mems.is_empty() {
        return Vec::new();
    }
    let gids: Vec<uuid::Uuid> = mems.iter().map(|m| m.group_uuid).collect();
    let gps = pbx_db::entities::group_permissions::Entity::find()
        .filter(pbx_db::entities::group_permissions::Column::GroupUuid.is_in(gids))
        .all(db)
        .await
        .unwrap_or_default();
    if gps.is_empty() {
        return Vec::new();
    }
    let pids: Vec<uuid::Uuid> = gps.iter().map(|gp| gp.permission_uuid).collect();
    let perms = pbx_db::entities::permissions::Entity::find()
        .filter(pbx_db::entities::permissions::Column::PermissionUuid.is_in(pids))
        .all(db)
        .await
        .unwrap_or_default();
    let mut out: Vec<String> = perms.into_iter().map(|p| p.name).collect();
    out.sort();
    out.dedup();
    out
}

async fn find_user_scoped(
    db: &sea_orm::DatabaseConnection,
    bare: &str,
    domain_id: uuid::Uuid,
) -> Option<pbx_db::entities::users::Model> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    pbx_db::entities::users::Entity::find()
        .filter(pbx_db::entities::users::Column::Username.eq(bare.to_owned()))
        .filter(pbx_db::entities::users::Column::DomainId.eq(domain_id))
        .one(db)
        .await
        .unwrap_or(None)
}

async fn user_exists_global(db: &sea_orm::DatabaseConnection, bare: &str) -> bool {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    pbx_db::entities::users::Entity::find()
        .filter(pbx_db::entities::users::Column::Username.eq(bare.to_owned()))
        .one(db)
        .await
        .unwrap_or(None)
        .is_some()
}

fn full_token_for(user: &pbx_db::entities::users::Model, perms: &[String]) -> String {
    pbx_core::auth::encode_claims(
        &user.user_uuid.to_string(),
        &user.domain_id.to_string(),
        &user.username,
        perms,
    )
}

#[tracing::instrument(skip(payload))]
async fn login_handler(
    headers: HeaderMap,
    payload: Result<Json<LoginRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, &'static str)> {
    let client = throttle_client(&headers);
    // Unparseable login bodies fail closed AND consume failure budget
    // (empty-username account bucket + per-IP), matching the middleware
    // probe keys so garbage floods still trip the limiter.
    let Json(req) = payload.map_err(|_| login_rejected(&client, ""))?;
    // domain / domain_name accepted but optional (parity with Python schema).
    let domain = req.domain.or(req.domain_name);
    if req.username.trim().is_empty() || req.password.trim().is_empty() {
        tracing::warn!(
            username = req.username.trim(),
            client = %client,
            "login rejected: empty credentials"
        );
        return Err(login_rejected(&client, &req.username));
    }
    let username_raw = req.username.trim().to_owned();
    // Explicit domain wins; otherwise split `user@domain`. (No split when
    // explicit is present so email-shaped usernames keep working.)
    let (bare, suffix) = match domain.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(_) => (username_raw.clone(), None),
        None => match username_raw.rsplit_once('@') {
            Some((b, s)) if !b.is_empty() && !s.trim().is_empty() => {
                (b.to_owned(), Some(s.trim().to_owned()))
            }
            _ => (username_raw.clone(), None),
        },
    };
    let domain_str: Option<String> = domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned())
        .or(suffix);
    let db = crate::routing_db::conn().await;
    // Unknown scope → 401 outright (never stub): the caller named a domain
    // that does not exist.
    let scope: Option<uuid::Uuid> = match domain_str {
        Some(ref d) => match resolve_domain_id(db, d).await {
            Some(id) => Some(id),
            None => {
                tracing::warn!(username = %bare, client = %client, "login rejected: unknown domain");
                return Err(login_rejected(&client, &username_raw));
            }
        },
        None => None,
    };
    // Scoped query once a scope was requested — never a global username-only
    // lookup followed by a post-filter (cross-tenant first-row leak).
    // Without any scope, keep the historical global lookup (single-tenant
    // logins, empty-DB boots).
    let found = match scope {
        Some(id) => find_user_scoped(db, &bare, id).await,
        None => {
            use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
            pbx_db::entities::users::Entity::find()
                .filter(pbx_db::entities::users::Column::Username.eq(bare.clone()))
                .one(db)
                .await
                .unwrap_or(None)
        }
    };
    // Real-user path (enforces enabled + domain scope + TOTP second factor).
    if let Some(u) = found {
        if !u.enabled || !pbx_core::auth::verify_password(&req.password, &u.password_hash) {
            tracing::warn!(username = %bare, client = %client, "login rejected: bad credentials");
            return Err(login_rejected(&client, &username_raw));
        }
        let perms = user_permissions(db, u.user_uuid).await;
        // Second factor enrolled: single-step when `code` verifies,
        // otherwise issue the 202 challenge for `/auth/mfa/verify`.
        if let Some(secret) = u.user_totp_secret.as_deref().filter(|s| !s.is_empty()) {
            if let Some(code) = req.code.as_deref() {
                if pbx_core::mfa::verify_current(secret, code) {
                    note_login_success(&client, &username_raw);
                    return Ok((StatusCode::OK, login_pair_for(&u, &perms).await).into_response());
                }
                tracing::warn!(username = %bare, client = %client, "login rejected: bad totp code");
                return Err(login_rejected(&client, &username_raw));
            }
            let mfa_token = pbx_core::auth::encode_mfa_token(
                &u.user_uuid.to_string(),
                &u.domain_id.to_string(),
                &u.username,
            );
            // Password verified: first factor success clears failures even
            // though the session still needs the second factor.
            note_login_success(&client, &username_raw);
            return Ok((
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "mfa_required": true,
                    "mfa_token": mfa_token,
                    "expires_in": 300,
                })),
            )
                .into_response());
        }
        note_login_success(&client, &username_raw);
        return Ok((StatusCode::OK, login_pair_for(&u, &perms).await).into_response());
    }
    // Scoped miss for a username that lives in another tenant → 401 (no
    // stub leak across tenants). Unscoped misses fall through to stub.
    if scope.is_some() && user_exists_global(db, &bare).await {
        tracing::warn!(username = %bare, client = %client, "login rejected: cross-tenant miss");
        return Err(login_rejected(&client, &username_raw));
    }
    // Stub fallback (debug only): historical empty-DB login. Mints a
    // rotation family too so refresh rotation is testable without a DB
    // user; the family binds a fresh id to the derived tenant scope.
    #[cfg(debug_assertions)]
    {
        let access = pbx_core::auth::encode_test_token();
        let dname = domain.unwrap_or_else(|| "default".to_owned());
        let did = dname
            .parse::<uuid::Uuid>()
            .unwrap_or_else(|_| uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, dname.as_bytes()));
        let uid = uuid::Uuid::now_v7();
        let perms = vec!["superadmin".to_string()];
        let refresh = match scoped_txn(did).await {
            Ok(txn) => {
                ensure_domain_row(&txn, did, &dname).await;
                let r = mint_refresh_family(&txn, uid, did, &username_raw, &perms).await;
                let _ = txn.commit().await;
                r
            }
            Err(_) => None,
        };
        note_login_success(&client, &username_raw);
        return Ok((StatusCode::OK, token_pair_response(access, refresh)).into_response());
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = domain;
        tracing::warn!(username = %username_raw, client = %client, "login rejected");
        return Err(login_rejected(&client, &username_raw));
    }
}

fn bearer_or_cookie_token(headers: &HeaderMap) -> Option<String> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        // Scheme is case-insensitive per RFC 7235; accept `bearer`/`Bearer`.
        if auth.len() > 7 && auth[..7].eq_ignore_ascii_case("bearer ") {
            let token = auth[7..].trim();
            if !token.is_empty() {
                return Some(token.to_string());
            }
        }
    }
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix("access_token=") {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Reload the live user row for a session token: deleted or disabled users
/// fail closed (None). Stale cross-tenant tokens (UUID scope mismatch) also
/// fail. Callers fall back to the legacy claim echo only for opaque test
/// scopes, which have no DB row by design.
async fn load_live_user(claims: &pbx_core::auth::Claims) -> Option<pbx_db::entities::users::Model> {
    use sea_orm::EntityTrait;
    let uid = claims.sub.parse::<uuid::Uuid>().ok()?;
    let db = crate::routing_db::conn().await;
    let u = pbx_db::entities::users::Entity::find_by_id(uid)
        .one(db)
        .await
        .unwrap_or(None)?;
    if !u.enabled {
        return None;
    }
    if let Ok(scope) = claims.domain_id.parse::<uuid::Uuid>() {
        if scope != u.domain_id {
            return None;
        }
    }
    Some(u)
}

async fn me_handler(headers: HeaderMap) -> Result<Json<UserRead>, StatusCode> {
    let token = bearer_or_cookie_token(&headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let claims = pbx_core::auth::decode_test_token(&token).map_err(|_| StatusCode::UNAUTHORIZED)?;
    // Pre-auth MFA challenge is not a session.
    if pbx_core::auth::is_mfa_pending(&claims) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if let Some(u) = load_live_user(&claims).await {
        return Ok(Json(UserRead {
            user_uuid: u.user_uuid.to_string(),
            username: u.username,
            email: u.email.clone().or(u.user_email.clone()),
            domain_id: u.domain_id.to_string(),
            enabled: u.enabled,
        }));
    }
    // No row: real-UUID scopes are deleted/disabled users → 401. Legacy
    // opaque test tokens (no DB row) keep echoing claims.
    if claims.domain_id.parse::<uuid::Uuid>().is_ok() {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(Json(UserRead {
        user_uuid: claims.sub,
        username: claims.username,
        email: None,
        domain_id: claims.domain_id,
        enabled: true,
    }))
}

#[tracing::instrument(skip(headers))]
async fn refresh_handler(headers: HeaderMap) -> Result<impl IntoResponse, StatusCode> {
    let client = throttle_client(&headers);
    let token = bearer_or_cookie_token(&headers).ok_or(StatusCode::UNAUTHORIZED)?;
    // Refresh tokens are audience-isolated (`aud=refresh`) and must carry a
    // rotation `jti`; a refresh-audience token without a `jti` is rejected
    // outright (never downgraded to the legacy access path).
    if let Ok(claims) = pbx_core::auth::decode_refresh_token(&token) {
        if pbx_core::auth::is_mfa_pending(&claims) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let jti = claims.jti.clone().ok_or(StatusCode::UNAUTHORIZED)?;
        let uid = jti
            .parse::<uuid::Uuid>()
            .map_err(|_| StatusCode::UNAUTHORIZED)?;
        return rotate_refresh(&claims, uid, &client).await;
    }
    // Legacy path: jti-less access tokens keep the stateless re-mint.
    // `decode_test_token` rejects refresh-audience and jti-bearing tokens.
    let claims = pbx_core::auth::decode_test_token(&token).map_err(|_| StatusCode::UNAUTHORIZED)?;
    if pbx_core::auth::is_mfa_pending(&claims) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    // Fresh permissions from the DB (never trust stale claim perms), same
    // fail-closed rule as `me_handler`.
    if let Some(u) = load_live_user(&claims).await {
        let db = crate::routing_db::conn().await;
        let perms = user_permissions(db, u.user_uuid).await;
        let fresh = pbx_core::auth::encode_claims(
            &u.user_uuid.to_string(),
            &u.domain_id.to_string(),
            &u.username,
            &perms,
        );
        return Ok(token_response(fresh));
    }
    if claims.domain_id.parse::<uuid::Uuid>().is_ok() {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let fresh = pbx_core::auth::encode_claims(
        &claims.sub,
        &claims.domain_id,
        &claims.username,
        &claims.permissions,
    );
    Ok(token_response(fresh))
}

#[tracing::instrument(skip(headers))]
async fn logout_handler(headers: HeaderMap) -> impl IntoResponse {
    // Best-effort: logout revokes ALL refresh families for the presented
    // user (not only a jti-bound family), plus the presented refresh family
    // when `jti` is present. Accept both access and refresh tokens.
    if let Some(token) = bearer_or_cookie_token(&headers) {
        let claims = pbx_core::auth::decode_test_token(&token)
            .or_else(|_| pbx_core::auth::decode_refresh_token(&token))
            .ok();
        if let Some(claims) = claims {
            if !pbx_core::auth::is_mfa_pending(&claims) {
                let db = crate::routing_db::conn().await;
                match crate::routing_db::tenant_txn(db, &claims).await {
                    Ok(txn) => {
                        let domain = crate::routing_db::domain(&claims);
                        if let Ok(uid) = claims.sub.parse::<uuid::Uuid>() {
                            if let Err(e) = revoke_all_for_user(&txn, uid, domain).await {
                                tracing::warn!(
                                    error = %e,
                                    user_id = %uid,
                                    "logout: revoke all refresh tokens failed"
                                );
                            }
                        }
                        if let Some(jti) = claims.jti.as_deref() {
                            if let Ok(jti) = jti.parse::<uuid::Uuid>() {
                                use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
                                match pbx_db::entities::refresh_tokens::Entity::find_by_id(jti)
                                    .filter(
                                        pbx_db::entities::refresh_tokens::Column::DomainId
                                            .eq(domain),
                                    )
                                    .one(&txn)
                                    .await
                                {
                                    Ok(Some(r)) => {
                                        if let Err(e) = revoke_family(&txn, r.family_id).await {
                                            tracing::warn!(
                                                error = %e,
                                                family_id = %r.family_id,
                                                "logout: revoke presenting family failed"
                                            );
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(e) => tracing::warn!(
                                        error = %e,
                                        "logout: refresh token lookup failed"
                                    ),
                                }
                            }
                        }
                        if let Err(e) = txn.commit().await {
                            tracing::warn!(error = %e, "logout: refresh revocation commit failed");
                        }
                    }
                    Err(e) => tracing::warn!(
                        error = %e,
                        "logout: tenant transaction failed; refresh revocation skipped"
                    ),
                }
            }
        }
    }
    let mut headers = HeaderMap::new();
    let clear_cookie = format!(
        "access_token=; HttpOnly; Path=/; SameSite=Lax; Max-Age=0{}",
        cookie_secure_suffix()
    );
    if let Ok(v) = HeaderValue::from_str(&clear_cookie) {
        headers.insert(header::SET_COOKIE, v);
    }
    (headers, Json(serde_json::json!({"status": "logged out"})))
}

// ---- TOTP enrolment ----
//
// Parity with PHP totp.php: the secret is stored base32 on the user row and
// the client enrols via an `otpauth://totp/...` URL (QR). Self-enrolment is
// always allowed (authenticated); enrolling another user requires
// `user_edit` (same self-or-perm shape as `PUT /users/{id}/settings`).
#[derive(Debug, Deserialize)]
struct EnrollRequest {
    #[serde(default)]
    user_id: Option<uuid::Uuid>,
}

#[tracing::instrument(skip(headers, payload))]
async fn mfa_enroll_handler(
    headers: HeaderMap,
    payload: Result<Json<EnrollRequest>, JsonRejection>,
) -> impl IntoResponse {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let client = throttle_client(&headers);
    let token = match bearer_or_cookie_token(&headers) {
        Some(t) => t,
        None => return StatusCode::UNAUTHORIZED.into_response(),
    };
    let claims = match pbx_core::auth::decode_test_token(&token) {
        Ok(c) => c,
        Err(_) => return StatusCode::UNAUTHORIZED.into_response(),
    };
    if pbx_core::auth::is_mfa_pending(&claims) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Json(body) = match payload {
        Ok(b) => b,
        Err(_) => {
            tracing::warn!(client = %client, "mfa enroll operation rejected: invalid request");
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({"detail": "invalid request"})),
            )
                .into_response();
        }
    };
    // Resolve target: explicit user_id, else the caller themself.
    let target_id: uuid::Uuid = match body.user_id {
        Some(id) => id,
        None => match claims.sub.parse::<uuid::Uuid>() {
            Ok(id) => id,
            Err(_) => {
                tracing::warn!(client = %client, "mfa enroll operation rejected: user_id required for this token");
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(serde_json::json!({"detail": "user_id required for this token"})),
                )
                    .into_response();
            }
        },
    };
    // Managing another user requires `user_edit` (admin/superadmin/* bypass).
    if target_id.to_string() != claims.sub {
        if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "user_edit") {
            return (s, j).into_response();
        }
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::tenant_domain(db, &claims).await;
    let user = pbx_db::entities::users::Entity::find_by_id(target_id)
        .filter(pbx_db::entities::users::Column::DomainId.eq(domain))
        .one(db)
        .await
        .unwrap_or(None);
    let Some(u) = user else {
        tracing::warn!(target_id = %target_id, client = %client, "mfa enroll rejected: user not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    };
    let secret = pbx_core::mfa::generate_secret();
    let issuer = pbx_db::entities::domains::Entity::find_by_id(domain)
        .one(db)
        .await
        .unwrap_or(None)
        .map(|d| d.domain_name)
        .unwrap_or_else(|| claims.domain_id.clone());
    // Pending-secret activation: the secret is staged, NOT written to the
    // user row. It becomes active only after `mfa_confirm` verifies a code
    // against it (10-minute TTL). A re-enrol simply replaces the pending
    // entry; any already-active secret keeps gating login until confirm.
    stage_pending_enrol(&u.user_uuid, secret.clone());
    tracing::info!(target_id = %target_id, client = %client, "mfa enroll pending issued");
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "secret": secret,
            "otpauth_url": pbx_core::mfa::otpauth_url(&target_id.to_string(), &issuer, &secret),
            "pending": true,
            "expires_in": 600,
        })),
    )
        .into_response()
}

// ---- TOTP enrolment confirmation (pending-secret activation) ----
#[derive(Debug, Deserialize)]
struct ConfirmRequest {
    code: String,
}

/// Activates a pending enrolment: caller presents their full session token
/// (an `mfa:pending` challenge token is NOT a session) plus a code from the
/// staged secret. Only on success is `user_totp_secret` persisted.
#[tracing::instrument(skip(headers, payload))]
async fn mfa_confirm_handler(
    headers: HeaderMap,
    payload: Result<Json<ConfirmRequest>, JsonRejection>,
) -> impl IntoResponse {
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
    let client = throttle_client(&headers);
    let token = match bearer_or_cookie_token(&headers) {
        Some(t) => t,
        None => return StatusCode::UNAUTHORIZED.into_response(),
    };
    let claims = match pbx_core::auth::decode_test_token(&token) {
        Ok(c) => c,
        Err(_) => return StatusCode::UNAUTHORIZED.into_response(),
    };
    if pbx_core::auth::is_mfa_pending(&claims) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    // Throttle guesses per (ip,user): the pending secret lives 10 minutes
    // and every code submission is cheap, so an unthrottled session could
    // be brute-forced. Trips warn with the `mfa confirm rejected` prefix so
    // fail2ban counts them (see `ohngea-api.conf`).
    if !throttle_check(
        &mfa_confirm_key(&client, &claims.sub),
        MFA_CONFIRM_LIMIT,
        WINDOW_MIN_SECS,
    ) {
        tracing::warn!(user_id = %claims.sub, client = %client, "mfa confirm rejected: throttled");
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({"detail": "rate limited, retry later"})),
        )
            .into_response();
    }
    let Json(body) = match payload {
        Ok(b) => b,
        Err(_) => {
            tracing::warn!(client = %client, "mfa confirm operation rejected: invalid request");
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({"detail": "invalid request"})),
            )
                .into_response();
        }
    };
    let user_id = claims.sub.clone();
    let Some(secret) = take_pending_enrol(&user_id) else {
        tracing::warn!(client = %client, "mfa confirm rejected: no pending enrolment");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "no pending enrolment"})),
        )
            .into_response();
    };
    if !pbx_core::mfa::verify_current(&secret, &body.code) {
        tracing::warn!(user_id = %user_id, client = %client, "mfa confirm rejected: bad code");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "invalid code"})),
        )
            .into_response();
    }
    let Ok(uid) = user_id.parse::<uuid::Uuid>() else {
        clear_pending_enrol(&user_id);
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::tenant_domain(db, &claims).await;
    let user = pbx_db::entities::users::Entity::find_by_id(uid)
        .filter(pbx_db::entities::users::Column::DomainId.eq(domain))
        .one(db)
        .await
        .unwrap_or(None);
    let Some(u) = user else {
        clear_pending_enrol(&user_id);
        tracing::warn!(user_id = %user_id, client = %client, "mfa confirm rejected: user not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    };
    let mut am: pbx_db::entities::users::ActiveModel = u.into();
    am.user_totp_secret = Set(Some(secret));
    am.updated_at = Set(crate::routing_db::now());
    if am.update(db).await.is_err() {
        tracing::error!(user_id = %user_id, client = %client, "mfa confirm failed: db update");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"detail": "confirm failed"})),
        )
            .into_response();
    }
    clear_pending_enrol(&user_id);
    tracing::info!(user_id = %user_id, client = %client, "mfa enrolled");
    (
        StatusCode::OK,
        Json(serde_json::json!({"status": "mfa enrolled"})),
    )
        .into_response()
}

// ---- TOTP second-factor verification ----
#[derive(Debug, Deserialize)]
struct VerifyRequest {
    mfa_token: String,
    code: String,
}

#[tracing::instrument(skip(payload))]
async fn mfa_verify_handler(
    headers: HeaderMap,
    payload: Result<Json<VerifyRequest>, JsonRejection>,
) -> impl IntoResponse {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let client = throttle_client(&headers);
    let Json(body) = match payload {
        Ok(b) => b,
        Err(_) => {
            tracing::warn!("mfa verify operation rejected: invalid request");
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({"detail": "invalid request"})),
            )
                .into_response();
        }
    };
    let claims = match pbx_core::auth::decode_test_token(&body.mfa_token) {
        Ok(c) => c,
        Err(_) => {
            crate::metrics::record_login_rejection("mfa_verify", &client);
            tracing::warn!(client = %client, "mfa verify rejected: bad token");
            return StatusCode::UNAUTHORIZED.into_response();
        }
    };
    if !pbx_core::auth::is_mfa_pending(&claims) {
        crate::metrics::record_login_rejection(&claims.sub, &client);
        tracing::warn!(client = %client, "mfa verify rejected: not a challenge token");
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (Ok(user_id), Ok(domain_id)) = (
        claims.sub.parse::<uuid::Uuid>(),
        claims.domain_id.parse::<uuid::Uuid>(),
    ) else {
        crate::metrics::record_login_rejection(&claims.sub, &client);
        tracing::warn!(client = %client, "mfa verify rejected: bad subject");
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let db = crate::routing_db::conn().await;
    let user = pbx_db::entities::users::Entity::find_by_id(user_id)
        .filter(pbx_db::entities::users::Column::DomainId.eq(domain_id))
        .one(db)
        .await
        .unwrap_or(None);
    let secret = user
        .as_ref()
        .and_then(|u| u.user_totp_secret.clone())
        .unwrap_or_default();
    let user = match user {
        Some(u) if u.enabled && pbx_core::mfa::verify_current(&secret, &body.code) => u,
        _ => {
            crate::metrics::record_login_rejection(&user_id.to_string(), &client);
            tracing::warn!(user_id = %user_id, client = %client, "mfa verify rejected");
            return StatusCode::UNAUTHORIZED.into_response();
        }
    };
    // Audit log: every successful second-factor step is recorded (failures
    // warn above; throttle trips warn in `auth_throttle`). The fail2ban
    // `ohngea-api` filter keys on `mfa verify rejected` + 401/403 lines.
    tracing::info!(user_id = %user_id, client = %client, "mfa verify ok");
    let perms = user_permissions(db, user.user_uuid).await;
    let token = full_token_for(&user, &perms);
    let mut headers = HeaderMap::new();
    set_auth_cookie(&mut headers, &token);
    (
        StatusCode::OK,
        headers,
        Json(serde_json::json!({
            "access_token": token,
            "token_type": "Bearer",
            "expires_in": 3600,
        })),
    )
        .into_response()
}

// ---- password reset ----
//
// PHP ground truth `fusionpbx/resources/login.php`: request by email, link
// carries an encrypted `username|domain|password|timestamp` payload, 60-minute
// expiry, single-use via password-hash comparison, mailed through the
// `password_reset` email template. Rust port: same shape with a signed JWT
// (`sub|domain_id|marker|exp`, marker = SHA1 of the live password hash)
// enqueued through `email_queue` (waiting row, minijinja template render).
// Both endpoints are public; request always answers 200 so addresses cannot
// be enumerated.
#[derive(Debug, Deserialize)]
struct ResetRequest {
    email: String,
    #[serde(default)]
    domain: Option<String>,
}

#[tracing::instrument(skip(payload))]
async fn reset_request_handler(
    payload: Result<Json<ResetRequest>, JsonRejection>,
) -> impl IntoResponse {
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
    let generic = || (StatusCode::OK, Json(serde_json::json!({"status": "ok"}))).into_response();
    let Json(body) = match payload {
        Ok(b) => b,
        Err(_) => return generic(),
    };
    let email = body.email.trim().to_owned();
    if email.is_empty() || !email.contains('@') {
        return generic();
    }
    let db = crate::routing_db::conn().await;
    // Optional domain scope (tenant.rs pattern: UUID or domain_name).
    let scope: Option<uuid::Uuid> = match body.domain.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(d) => {
            if let Ok(id) = d.parse::<uuid::Uuid>() {
                Some(id)
            } else {
                match pbx_db::entities::domains::Entity::find()
                    .filter(pbx_db::entities::domains::Column::DomainName.eq(d.to_owned()))
                    .one(db)
                    .await
                    .unwrap_or(None)
                {
                    Some(r) => Some(r.domain_id),
                    None => return generic(),
                }
            }
        }
    };
    let mut q = pbx_db::entities::users::Entity::find()
        .filter(pbx_db::entities::users::Column::Email.eq(email.clone()))
        .filter(pbx_db::entities::users::Column::Enabled.eq(true));
    if let Some(d) = scope {
        q = q.filter(pbx_db::entities::users::Column::DomainId.eq(d));
    }
    let user = q.one(db).await.unwrap_or(None);
    let Some(u) = user else {
        return generic();
    };
    let marker = pbx_core::mfa::reset_marker(&u.password_hash);
    let token = pbx_core::mfa::encode_reset_token(
        &u.user_uuid.to_string(),
        &u.domain_id.to_string(),
        &marker,
        3600,
    );
    let domain_name = pbx_db::entities::domains::Entity::find_by_id(u.domain_id)
        .one(db)
        .await
        .unwrap_or(None)
        .map(|d| d.domain_name)
        .unwrap_or_else(|| "localhost".to_owned());
    let reset_link =
        format!("https://{domain_name}/api/v1/auth/password-reset/confirm?token={token}");
    let (subject, text_body) =
        crate::email_queue::render_password_reset_email(&reset_link, &domain_name);
    let body_with_link = format!("{text_body}\nReset link: {reset_link}\ntoken={token}\n");
    let am = pbx_db::entities::email_queue::ActiveModel {
        email_queue_uuid: Set(uuid::Uuid::now_v7()),
        domain_id: Set(u.domain_id),
        email_from: Set("pbx@localhost".to_owned()),
        email_to: Set(email),
        email_subject: Set(Some(subject)),
        email_body: Set(Some(body_with_link)),
        email_status: Set("waiting".to_owned()),
        created_at: Set(crate::routing_db::now()),
        ..Default::default()
    };
    let _ = am.insert(db).await;
    generic()
}

#[derive(Debug, Deserialize)]
struct ResetConfirm {
    token: String,
    new_password: String,
}

#[tracing::instrument(skip(payload))]
async fn reset_confirm_handler(
    headers: HeaderMap,
    payload: Result<Json<ResetConfirm>, JsonRejection>,
) -> impl IntoResponse {
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
    let client = throttle_client(&headers);
    let invalid = || {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"detail": "invalid or expired token"})),
        )
            .into_response()
    };
    let Json(body) = match payload {
        Ok(b) => b,
        Err(_) => return invalid(),
    };
    if body.new_password.len() < 8 {
        tracing::warn!(
            client = %client,
            "reset confirm operation rejected: new_password must be at least 8 characters"
        );
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "new_password must be at least 8 characters"})),
        )
            .into_response();
    }
    let rc = match pbx_core::mfa::decode_reset_token(&body.token) {
        Ok(c) => c,
        Err(_) => {
            tracing::warn!(client = %client, "reset confirm rejected: bad token");
            return invalid();
        }
    };
    let (Ok(user_id), Ok(domain_id)) = (
        rc.sub.parse::<uuid::Uuid>(),
        rc.domain_id.parse::<uuid::Uuid>(),
    ) else {
        return invalid();
    };
    let db = crate::routing_db::conn().await;
    let user = pbx_db::entities::users::Entity::find_by_id(user_id)
        .filter(pbx_db::entities::users::Column::DomainId.eq(domain_id))
        .one(db)
        .await
        .unwrap_or(None);
    let Some(u) = user else {
        return invalid();
    };
    // Single-use: the marker binds the token to the password hash at request
    // time; any intervening reset rotates the hash and fails closed here.
    if pbx_core::mfa::reset_marker(&u.password_hash) != rc.marker {
        tracing::warn!(user_id = %user_id, client = %client, "reset confirm rejected: token reuse");
        return invalid();
    }
    let mut am: pbx_db::entities::users::ActiveModel = u.into();
    am.password_hash = Set(pbx_core::auth::hash_password(&body.new_password));
    am.updated_at = Set(crate::routing_db::now());
    if am.update(db).await.is_err() {
        tracing::error!(user_id = %user_id, "password reset failed: db update");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"detail": "reset failed"})),
        )
            .into_response();
    }
    // Revoke every refresh family for this user after a password change.
    // Best-effort (password change already committed); response stays 200.
    match scoped_txn(domain_id).await {
        Ok(txn) => {
            if let Err(e) = revoke_all_for_user(&txn, user_id, domain_id).await {
                tracing::warn!(
                    error = %e,
                    user_id = %user_id,
                    "password reset: revoke all refresh tokens failed"
                );
            }
            if let Err(e) = txn.commit().await {
                tracing::warn!(
                    error = %e,
                    user_id = %user_id,
                    "password reset: refresh revocation commit failed"
                );
            }
        }
        Err(()) => tracing::warn!(
            user_id = %user_id,
            "password reset: tenant transaction failed; refresh revocation skipped"
        ),
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({"status": "password reset"})),
    )
        .into_response()
}

async fn docs_redirect() -> impl IntoResponse {
    Redirect::temporary("/api/v1/openapi.json")
}

pub fn auth_router() -> Router {
    Router::new()
        .route("/auth/login", post(login_handler))
        .route("/api/v1/auth/login", post(login_handler))
        .route("/auth/me", get(me_handler))
        .route("/api/v1/auth/me", get(me_handler))
        .route("/auth/refresh", post(refresh_handler))
        .route("/api/v1/auth/refresh", post(refresh_handler))
        .route("/auth/logout", post(logout_handler))
        .route("/api/v1/auth/logout", post(logout_handler))
        .route("/auth/mfa/enroll", post(mfa_enroll_handler))
        .route("/api/v1/auth/mfa/enroll", post(mfa_enroll_handler))
        .route("/auth/mfa/confirm", post(mfa_confirm_handler))
        .route("/api/v1/auth/mfa/confirm", post(mfa_confirm_handler))
        .route("/auth/mfa/verify", post(mfa_verify_handler))
        .route("/api/v1/auth/mfa/verify", post(mfa_verify_handler))
        .route("/auth/password-reset/request", post(reset_request_handler))
        .route(
            "/api/v1/auth/password-reset/request",
            post(reset_request_handler),
        )
        .route("/auth/password-reset/confirm", post(reset_confirm_handler))
        .route(
            "/api/v1/auth/password-reset/confirm",
            post(reset_confirm_handler),
        )
        .route("/docs", get(docs_redirect))
        .route("/redoc", get(docs_redirect))
        // In-house fixed-window throttle for the anonymous auth endpoints.
        // `route_layer` runs post-routing, so `auth_throttle` sees the real
        // path and no-ops for every non-auth route. (lib.rs is NOT track-A4
        // owned: the one-line `warn!` on 401/403 inside
        // `request_log_middleware` there is documented as a follow-up in the
        // A4 report instead of edited here.)
        .route_layer(axum::middleware::from_fn(auth_throttle))
}

#[cfg(test)]
mod tests {
    use super::{mfa_confirm_key, mfa_verify_key, throttle_check, throttle_client};
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    async fn req(
        method: &str,
        path: &str,
        token: Option<&str>,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let mut b = match method {
            "POST" => Request::post(path),
            "GET" => Request::get(path),
            _ => Request::post(path),
        };
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        let res = crate::test_app()
            .oneshot(
                b.header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1024 * 64)
            .await
            .unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    async fn admin_token() -> String {
        let (s, v) = req(
            "POST",
            "/api/v1/auth/login",
            None,
            serde_json::json!({"username":"admin","password":"x"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "stub admin login: {v}");
        v["access_token"].as_str().unwrap().to_owned()
    }

    fn uniq(prefix: &str) -> String {
        format!("{prefix}_{}", uuid::Uuid::now_v7().simple())
    }

    async fn create_user(
        token: &str,
        username: &str,
        password: &str,
        email: Option<&str>,
    ) -> String {
        let (s, v) = req(
            "POST",
            "/api/v1/users",
            Some(token),
            serde_json::json!({"username": username, "password": password, "email": email}),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "create user {username}: {v}");
        v["user_uuid"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn mfa_enroll_confirm_verify_roundtrip() {
        let admin = admin_token().await;
        let username = uniq("mfa");
        let uid = create_user(&admin, &username, "Secret123!", None).await;

        // enroll stages a PENDING secret (does not activate it)
        let (s, v) = req(
            "POST",
            "/api/v1/auth/mfa/enroll",
            Some(&admin),
            serde_json::json!({"user_id": uid}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "enroll: {v}");
        assert_eq!(v["pending"], serde_json::json!(true));
        let secret = v["secret"].as_str().expect("secret").to_owned();
        assert!(v["otpauth_url"]
            .as_str()
            .unwrap()
            .starts_with("otpauth://totp/"));

        // pre-confirm login still succeeds WITHOUT an MFA challenge: the
        // secret is not active until confirmed.
        let (s, v) = req(
            "POST",
            "/api/v1/auth/login",
            None,
            serde_json::json!({"username": username, "password": "Secret123!"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "pre-confirm login has no challenge: {v}");
        let user_token = v["access_token"].as_str().unwrap().to_owned();

        // wrong code cannot confirm
        let (s, _) = req(
            "POST",
            "/api/v1/auth/mfa/confirm",
            Some(&user_token),
            serde_json::json!({"code": "000000"}),
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

        // correct code activates the secret
        let code = pbx_core::mfa::current_code(&secret).unwrap();
        let (s, v) = req(
            "POST",
            "/api/v1/auth/mfa/confirm",
            Some(&user_token),
            serde_json::json!({"code": code}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "confirm: {v}");

        // pending entry is consumed: a second confirm finds nothing
        let (s, _) = req(
            "POST",
            "/api/v1/auth/mfa/confirm",
            Some(&user_token),
            serde_json::json!({"code": code}),
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);

        // password-only login now challenges with 202 + mfa_token
        let (s, v) = req(
            "POST",
            "/api/v1/auth/login",
            None,
            serde_json::json!({"username": username, "password": "Secret123!"}),
        )
        .await;
        assert_eq!(s, StatusCode::ACCEPTED, "mfa challenge: {v}");
        assert_eq!(v["mfa_required"], serde_json::json!(true));
        let mfa_token = v["mfa_token"].as_str().unwrap().to_owned();

        // pending token must not access /me
        let (s, _) = req(
            "GET",
            "/api/v1/auth/me",
            Some(&mfa_token),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        // wrong code rejected
        let (s, _) = req(
            "POST",
            "/api/v1/auth/mfa/verify",
            None,
            serde_json::json!({"mfa_token": mfa_token, "code": "000000"}),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        // correct code yields a full token
        let code = pbx_core::mfa::current_code(&secret).unwrap();
        let (s, v) = req(
            "POST",
            "/api/v1/auth/mfa/verify",
            None,
            serde_json::json!({"mfa_token": mfa_token, "code": code}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "verify: {v}");
        let full = v["access_token"].as_str().unwrap().to_owned();
        let (s, _) = req("GET", "/api/v1/auth/me", Some(&full), serde_json::json!({})).await;
        assert_eq!(s, StatusCode::OK);
    }

    #[tokio::test]
    async fn mfa_login_single_step_with_code() {
        let admin = admin_token().await;
        let username = uniq("mfa1");
        let uid = create_user(&admin, &username, "Secret123!", None).await;
        let (s, v) = req(
            "POST",
            "/api/v1/auth/mfa/enroll",
            Some(&admin),
            serde_json::json!({"user_id": uid}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "enroll: {v}");
        let secret = v["secret"].as_str().unwrap().to_owned();

        // activate via confirm (self-service with the user's own token)
        let (s, v) = req(
            "POST",
            "/api/v1/auth/login",
            None,
            serde_json::json!({"username": username, "password": "Secret123!"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "pre-confirm login: {v}");
        let user_token = v["access_token"].as_str().unwrap().to_owned();
        let code = pbx_core::mfa::current_code(&secret).unwrap();
        let (s, _) = req(
            "POST",
            "/api/v1/auth/mfa/confirm",
            Some(&user_token),
            serde_json::json!({"code": code}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);

        let code = pbx_core::mfa::current_code(&secret).unwrap();
        let (s, v) = req(
            "POST",
            "/api/v1/auth/login",
            None,
            serde_json::json!({"username": username, "password": "Secret123!", "code": code}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "single-step login: {v}");
        assert!(v["access_token"].as_str().is_some());
    }

    #[tokio::test]
    async fn throttle_window_trips_and_isolates_keys() {
        let base = format!("unit:{}", uuid::Uuid::now_v7().simple());
        let k = format!("{base}:login");
        for _ in 0..5 {
            assert!(throttle_check(&k, 5, 60));
        }
        assert!(!throttle_check(&k, 5, 60));
        // a different key is unaffected
        assert!(throttle_check(&format!("{base}:other"), 5, 60));
    }

    #[tokio::test]
    async fn throttle_window_expires() {
        let k = format!("unitexp:{}", uuid::Uuid::now_v7().simple());
        assert!(throttle_check(&k, 1, 1));
        assert!(!throttle_check(&k, 1, 1));
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        assert!(throttle_check(&k, 1, 1));
    }

    #[tokio::test]
    async fn login_success_burst_never_throttles() {
        // gaps2 regression: N rapid successful logins for one (ip,user)
        // must all be 200 — only failures consume throttle budget.
        // Debug stub logins need no DB row, so this holds even on an
        // empty database.
        let username = uniq("fok");
        for i in 0..12 {
            let (s, v) = req(
                "POST",
                "/api/v1/auth/login",
                None,
                serde_json::json!({"username": username, "password": "x"}),
            )
            .await;
            assert_eq!(s, StatusCode::OK, "success {i} of 12: {v}");
        }
    }

    #[tokio::test]
    async fn login_failures_trip_throttle() {
        // 10 rapid wrong-password logins stay 401; the 11th trips 429.
        // Load-independent: slow bcrypt logins span tens of seconds, but
        // test builds use the long LOGIN_WINDOW_SECS so the window cannot
        // expire mid-test (prod keeps the 60s window).
        let admin = admin_token().await;
        let username = uniq("flock");
        create_user(&admin, &username, "Secret123!", None).await;
        for i in 0..10 {
            let (s, v) = req(
                "POST",
                "/api/v1/auth/login",
                None,
                serde_json::json!({"username": username, "password": "wrong!"}),
            )
            .await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "failure {i} of 10: {v}");
        }
        let (s, v) = req(
            "POST",
            "/api/v1/auth/login",
            None,
            serde_json::json!({"username": username, "password": "wrong!"}),
        )
        .await;
        assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "11th failure trips: {v}");
    }

    #[tokio::test]
    async fn login_success_resets_failure_counter() {
        // 9 failures, then a success clears the counter: the next failure
        // (11th attempt overall) is 401, not 429. Load-independent per the
        // LOGIN_WINDOW_SECS note on `login_failures_trip_throttle`.
        let admin = admin_token().await;
        let username = uniq("freset");
        create_user(&admin, &username, "Secret123!", None).await;
        for i in 0..9 {
            let (s, v) = req(
                "POST",
                "/api/v1/auth/login",
                None,
                serde_json::json!({"username": username, "password": "wrong!"}),
            )
            .await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "failure {i} of 9: {v}");
        }
        let (s, v) = req(
            "POST",
            "/api/v1/auth/login",
            None,
            serde_json::json!({"username": username, "password": "Secret123!"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "success after 9 failures: {v}");
        // Counter was reset: this 11th attempt is allowed (401, not 429).
        let (s, v) = req(
            "POST",
            "/api/v1/auth/login",
            None,
            serde_json::json!({"username": username, "password": "wrong!"}),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::UNAUTHORIZED,
            "post-reset failure allowed: {v}"
        );
        // A fresh run of 9 more failures fills the new window (10 total);
        // the one after trips 429 again.
        for i in 0..9 {
            let (s, v) = req(
                "POST",
                "/api/v1/auth/login",
                None,
                serde_json::json!({"username": username, "password": "wrong!"}),
            )
            .await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "refill {i} of 9: {v}");
        }
        let (s, v) = req(
            "POST",
            "/api/v1/auth/login",
            None,
            serde_json::json!({"username": username, "password": "wrong!"}),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::TOO_MANY_REQUESTS,
            "refilled window trips: {v}"
        );
    }

    #[test]
    fn throttle_client_prefers_forwarded_for() {
        use axum::http::HeaderMap;
        let mut h = HeaderMap::new();
        h.insert(
            "x-forwarded-for",
            "203.0.113.7, 70.41.3.18".parse().unwrap(),
        );
        h.insert("x-real-ip", "198.51.100.9".parse().unwrap());
        assert_eq!(throttle_client(&h), "203.0.113.7");
        let mut h2 = HeaderMap::new();
        h2.insert("x-real-ip", "198.51.100.9".parse().unwrap());
        assert_eq!(throttle_client(&h2), "198.51.100.9");
        assert_eq!(throttle_client(&HeaderMap::new()), "direct");
    }

    #[test]
    fn mfa_verify_key_isolates_tokens() {
        // Every HS256 JWT opens with the same constant header segment, so a
        // head-prefix key would collapse all of one IP's challenges into a
        // single bucket. Tail keys must isolate per token.
        let head = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxIn0";
        let a = format!("{head}.{}", "a".repeat(43));
        let b = format!("{head}.{}", "b".repeat(43));
        assert_ne!(
            mfa_verify_key("direct", &a),
            mfa_verify_key("direct", &b),
            "distinct challenges must not share a bucket"
        );
        assert_eq!(
            mfa_verify_key("direct", &a),
            mfa_verify_key("direct", &a),
            "same challenge must hit the same bucket"
        );
        // Degenerate inputs still key without panicking.
        assert_eq!(mfa_verify_key("direct", ""), mfa_verify_key("direct", ""));
    }

    #[test]
    fn mfa_confirm_key_isolates_users() {
        assert_ne!(
            mfa_confirm_key("direct", "user-a"),
            mfa_confirm_key("direct", "user-b")
        );
        assert_eq!(
            mfa_confirm_key("direct", "user-a"),
            mfa_confirm_key("direct", "user-a")
        );
    }

    #[tokio::test]
    async fn mfa_confirm_throttle_trips() {
        // 5 wrong-code confirms stay 422 (the pending entry survives bad
        // guesses); the 6th trips the per-(ip,user) 5/min bucket → 429.
        // Unique username isolates this from parallel tests.
        let admin = admin_token().await;
        let username = uniq("mconf");
        let uid = create_user(&admin, &username, "Secret123!", None).await;
        let (s, v) = req(
            "POST",
            "/api/v1/auth/mfa/enroll",
            Some(&admin),
            serde_json::json!({"user_id": uid}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "enroll: {v}");
        let (s, v) = req(
            "POST",
            "/api/v1/auth/login",
            None,
            serde_json::json!({"username": username, "password": "Secret123!"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "login: {v}");
        let user_token = v["access_token"].as_str().unwrap().to_owned();
        for i in 0..5 {
            let (s, v) = req(
                "POST",
                "/api/v1/auth/mfa/confirm",
                Some(&user_token),
                serde_json::json!({"code": "000000"}),
            )
            .await;
            assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "guess {i}: {v}");
        }
        let (s, v) = req(
            "POST",
            "/api/v1/auth/mfa/confirm",
            Some(&user_token),
            serde_json::json!({"code": "000000"}),
        )
        .await;
        assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "6th guess trips: {v}");
    }

    #[tokio::test]
    async fn reset_request_per_ip_backstop_trips() {
        // Rotating the email defeats the per-(ip,email) 5/5min bucket, so
        // the per-IP 20/5min aggregate must trip instead: 20 distinct
        // emails → 200, the 21st → 429. A unique X-Forwarded-For IP keeps
        // this off the shared `direct` key other tests use.
        let ip = uniq("rstip");
        for i in 0..20 {
            let res = crate::test_app()
                .oneshot(
                    Request::post("/api/v1/auth/password-reset/request")
                        .header("content-type", "application/json")
                        .header("x-forwarded-for", &ip)
                        .body(Body::from(
                            serde_json::json!({"email": format!("nobody{i}-{ip}@example.com")})
                                .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "request {i}");
        }
        let res = crate::test_app()
            .oneshot(
                Request::post("/api/v1/auth/password-reset/request")
                    .header("content-type", "application/json")
                    .header("x-forwarded-for", &ip)
                    .body(Body::from(
                        serde_json::json!({"email": format!("nobody-final-{ip}@example.com")})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn password_reset_request_confirm_single_use() {
        let admin = admin_token().await;
        let username = uniq("rst");
        let email = format!("{username}@example.com");
        create_user(&admin, &username, "OldPass123!", Some(&email)).await;

        // unknown email still returns generic ok (no enumeration oracle)
        let (s, v) = req(
            "POST",
            "/api/v1/auth/password-reset/request",
            None,
            serde_json::json!({"email": "nobody@example.com"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "unknown email: {v}");

        let (s, _) = req(
            "POST",
            "/api/v1/auth/password-reset/request",
            None,
            serde_json::json!({"email": email}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);

        // request enqueues a reset email (token is server-side only now:
        // track A2 scrubs `token=<jwt>` from queue API bodies, so the test
        // pins the redaction and mints the confirm token from the live row
        // exactly the way `reset_request_handler` does).
        let (s, v) = req(
            "GET",
            "/api/v1/email_queue",
            Some(&admin),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "list queue: {v}");
        let rows: Vec<&serde_json::Value> = v["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["email_to"] == email)
            .collect();
        assert!(!rows.is_empty(), "reset email enqueued");
        assert!(rows.iter().any(|r| r["email_subject"]
            .as_str()
            .unwrap()
            .contains("Password Reset")));
        assert!(
            rows.iter()
                .all(|r| !r["email_body"].as_str().unwrap_or("").contains("token=eyJ")),
            "no live reset JWT may leak through the queue API"
        );

        // mint the confirm token from the live row (same inputs as the
        // handler: sub/domain_id/marker over the current password hash).
        use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};
        let db = crate::routing_db::conn().await;
        let u = pbx_db::entities::users::Entity::find()
            .filter(pbx_db::entities::users::Column::Username.eq(username.clone()))
            .one(db)
            .await
            .unwrap()
            .expect("user row");
        let marker = pbx_core::mfa::reset_marker(&u.password_hash);
        let token = pbx_core::mfa::encode_reset_token(
            &u.user_uuid.to_string(),
            &u.domain_id.to_string(),
            &marker,
            3600,
        );

        // confirm sets the new password
        let (s, v) = req(
            "POST",
            "/api/v1/auth/password-reset/confirm",
            None,
            serde_json::json!({"token": token, "new_password": "NewPass123!"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "confirm: {v}");

        // new password logs in, old does not
        let (s, _) = req(
            "POST",
            "/api/v1/auth/login",
            None,
            serde_json::json!({"username": username, "password": "NewPass123!"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = req(
            "POST",
            "/api/v1/auth/login",
            None,
            serde_json::json!({"username": username, "password": "OldPass123!"}),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        // single-use: replay rejected
        let (s, _) = req(
            "POST",
            "/api/v1/auth/password-reset/confirm",
            None,
            serde_json::json!({"token": token, "new_password": "NewPass123!"}),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        // garbage token rejected
        let (s, _) = req(
            "POST",
            "/api/v1/auth/password-reset/confirm",
            None,
            serde_json::json!({"token": "garbage.token.here", "new_password": "NewPass123!"}),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn password_reset_expired_token_rejected() {
        // craft an already-expired token bound to a dummy marker
        let token = pbx_core::mfa::encode_reset_token(
            "00000000-0000-0000-0000-000000000000",
            "default",
            "deadbeef",
            -10,
        );
        let (s, _) = req(
            "POST",
            "/api/v1/auth/password-reset/confirm",
            None,
            serde_json::json!({"token": token, "new_password": "NewPass123!"}),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }
}
