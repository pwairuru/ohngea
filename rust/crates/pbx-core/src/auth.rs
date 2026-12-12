use serde::{Deserialize, Serialize};

// ---- Claims (parity with app/auth/service.py::create_token) ----
// Python payload: {sub=user_uuid, domain_id, username, permissions (plural),
// exp, iat}. `perms` alias accepts legacy test tokens on decode; serialize
// always emits `permissions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub domain_id: String,
    #[serde(default = "default_username")]
    pub username: String,
    #[serde(default, alias = "perms")]
    pub permissions: Vec<String>,
    pub exp: usize,
    #[serde(default = "default_iat")]
    pub iat: usize,
    /// Refresh-token binding: `jti` of the rotation family row. Absent on
    /// legacy access tokens (stateless re-mint path) and MFA challenges.
    #[serde(default)]
    pub jti: Option<String>,
    /// Token-type isolation: access tokens carry `aud = "access"`;
    /// password-reset tokens carry `aud = "password-reset"`. Both decoders
    /// enforce their expected value so a reset link can never double as a
    /// session (and vice versa), even though both are HMAC'd with the same
    /// `JWT_SECRET`. A missing `aud` falls back to `"access"` via the serde
    /// default (jsonwebtoken 11 only checks `aud` when present), so pre-`aud`
    /// session tokens still decode — the upgrade's forced re-login comes
    /// from the required `JWT_SECRET` rotation, not this check. Reset links
    /// are stricter: `ResetClaims.aud` has no default, so pre-`aud` reset
    /// tokens fail closed at deserialization.
    #[serde(default = "default_access_aud")]
    pub aud: String,
}

/// Expected `aud` for session / MFA-challenge tokens.
pub const ACCESS_AUD: &str = "access";

/// Expected `aud` for password-reset tokens (see `pbx_core::mfa`).
pub const RESET_AUD: &str = "password-reset";

fn default_access_aud() -> String {
    ACCESS_AUD.to_string()
}

fn default_username() -> String {
    "admin".to_string()
}

fn default_iat() -> usize {
    1700000000
}

fn jwt_secret() -> Vec<u8> {
    if let Ok(s) = std::env::var("JWT_SECRET") {
        let t = s.trim().to_owned();
        if !t.is_empty() {
            // Release must never run on well-known values: the binary
            // refuses to boot without a real secret (see pbx-api::main),
            // this is defense-in-depth at the decode site. Mirrors the
            // production gate exactly (empty/missing/test-secret/
            // dev-secret-change/CHANGE_ME all panic in release).
            #[cfg(not(debug_assertions))]
            if t == "test-secret" || t == "dev-secret-change" || t == "CHANGE_ME" {
                panic!("FATAL: JWT_SECRET must be set to a strong random value in release builds");
            }
            return t.into_bytes();
        }
    }
    // Debug/test fallback keeps `cargo test` and local boots working
    // without env. Release builds panic above instead of defaulting.
    #[cfg(debug_assertions)]
    {
        "test-secret".to_string().into_bytes()
    }
    #[cfg(not(debug_assertions))]
    {
        panic!("FATAL: JWT_SECRET must be set to a strong random value in release builds");
    }
}

fn now_secs() -> usize {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as usize)
        .unwrap_or(1700000000)
}

pub fn encode_claims(sub: &str, domain_id: &str, username: &str, permissions: &[String]) -> String {
    encode_claims_with_exp(sub, domain_id, username, permissions, 3600)
}

/// Same as [`encode_claims`] with an explicit TTL (seconds). Used for the
/// short-lived MFA challenge token (300s).
pub fn encode_claims_with_exp(
    sub: &str,
    domain_id: &str,
    username: &str,
    permissions: &[String],
    ttl_secs: u64,
) -> String {
    encode_claims_full(sub, domain_id, username, permissions, ttl_secs, None)
}

/// Access/refresh pair mint with a `jti` binding the token to a server-side
/// rotation row (`refresh_tokens`). `None` preserves legacy stateless tokens.
pub fn encode_claims_full(
    sub: &str,
    domain_id: &str,
    username: &str,
    permissions: &[String],
    ttl_secs: u64,
    jti: Option<&str>,
) -> String {
    let now = now_secs();
    let claims = Claims {
        sub: sub.to_owned(),
        domain_id: domain_id.to_owned(),
        username: username.to_owned(),
        permissions: permissions.to_vec(),
        exp: now + ttl_secs as usize,
        iat: now,
        jti: jti.map(str::to_owned),
        aud: ACCESS_AUD.to_owned(),
    };
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(&jwt_secret()),
    )
    .unwrap()
}

/// Pre-auth challenge token for the TOTP second step: carries only the
/// `mfa:pending` permission so tenant guards (which require real perms)
/// reject it, and `/auth/me` + `/auth/refresh` refuse it explicitly.
pub fn encode_mfa_token(sub: &str, domain_id: &str, username: &str) -> String {
    encode_claims_with_exp(sub, domain_id, username, &["mfa:pending".to_string()], 300)
}

/// True when `claims` is a pre-auth MFA challenge, not a full session.
#[must_use]
pub fn is_mfa_pending(claims: &Claims) -> bool {
    claims.permissions == ["mfa:pending".to_string()]
}

pub fn encode_test_token() -> String {
    encode_claims(
        "00000000-0000-0000-0000-000000000001",
        "default",
        "admin",
        &["superadmin".to_string()],
    )
}

pub fn decode_test_token(token: &str) -> Result<Claims, jsonwebtoken::errors::Error> {
    // jsonwebtoken 11 `Validation::default()` has `validate_aud: true` with
    // no expected audience, which rejects ANY token carrying `aud` — since
    // we now stamp `aud = "access"` on every session token, the expected
    // audience must be configured or every authed endpoint 401s.
    let mut validation = jsonwebtoken::Validation::default();
    validation.set_audience(&["access"]);
    let data = jsonwebtoken::decode::<Claims>(
        token,
        &jsonwebtoken::DecodingKey::from_secret(&jwt_secret()),
        &validation,
    )?;
    // Token-type isolation: a password-reset link (aud=password-reset, or a
    // crafted token with reset purpose) must never decode as a session.
    if data.claims.aud != ACCESS_AUD {
        return Err(jsonwebtoken::errors::ErrorKind::InvalidAudience.into());
    }
    Ok(data.claims)
}

// ---- bcrypt (parity with app/auth/service.py hash_password/verify_password) ----

/// bcrypt silently truncates past 72 bytes; fail closed instead of hashing
/// a prefix the user didn't type. Cost 12 (`DEFAULT_COST`) is kept.
pub const MAX_PASSWORD_BYTES: usize = 72;

pub fn hash_password(password: &str) -> String {
    // Never persist plaintext: on bcrypt failure (or over-long input, which
    // bcrypt would truncate) store an unverifiable random marker
    // (verify_password always returns false for it).
    if password.len() > MAX_PASSWORD_BYTES {
        return format!("unverifiable:{}:{}", now_secs(), uuid_fallback());
    }
    bcrypt::hash(password, bcrypt::DEFAULT_COST)
        .unwrap_or_else(|_| format!("unverifiable:{}:{}", now_secs(), uuid_fallback()))
}

fn uuid_fallback() -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    // No uuid dep in pbx-core: hash time + thread id for uniqueness. Only used
    // for the failure marker, never as an identifier.
    let mut h = DefaultHasher::new();
    (now_secs(), std::thread::current().id()).hash(&mut h);
    format!("{:016x}", h.finish())
}

pub fn verify_password(plain: &str, hashed: &str) -> bool {
    // Reject over-long candidates up front: the stored hash could only ever
    // cover the first 72 bytes, so a longer input must never verify.
    if plain.len() > MAX_PASSWORD_BYTES {
        return false;
    }
    bcrypt::verify(plain, hashed).unwrap_or(false)
}
