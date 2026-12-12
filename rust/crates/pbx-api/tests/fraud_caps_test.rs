//! T-fraud handler tests: per-domain fraud caps on the originate path
//! (mock transport, no live FS). Each test mints its own domain so the
//! shared in-process mock channel table never leaks counts across tests.
//!
//! - toll `403` on allowlist violation, `201` for permitted classes
//! - concurrent cap `486` (+ `sip_cause`) at `limit_max`, refill after kill
//! - `limit_destination` reroute instead of refusing
//! - `call_timeout` / no-policy originates keep the `201` response shape

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use tower::ServiceExt;

async fn login_token() -> String {
    let app = pbx_api::test_app();
    let res = app
        .oneshot(
            Request::post("/api/v1/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"username":"admin","password":"x"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 16)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    v["access_token"].as_str().unwrap().to_string()
}

fn auth(req: Request<Body>, token: &str) -> Request<Body> {
    let (mut parts, body) = req.into_parts();
    parts
        .headers
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    Request::from_parts(parts, body)
}

async fn post_json(
    token: &str,
    path: &str,
    v: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let res = pbx_api::test_app()
        .oneshot(auth(
            Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            token,
        ))
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 64)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

async fn delete_req(token: &str, path: &str) -> StatusCode {
    let res = pbx_api::test_app()
        .oneshot(auth(
            Request::delete(path).body(Body::empty()).unwrap(),
            token,
        ))
        .await
        .unwrap();
    res.status()
}

fn uniq_domain(tag: &str) -> String {
    format!("fraud-{tag}-{}.example.com", uuid::Uuid::now_v7().simple())
}

async fn create_ext(token: &str, domain: &str, ext: &str, extra: serde_json::Value) -> String {
    let mut v = serde_json::json!({"extension": ext, "password": "1234", "domain": domain});
    for (k, val) in extra.as_object().cloned().unwrap_or_default() {
        v[k] = val;
    }
    let (s, b) = post_json(token, "/api/v1/extensions", v).await;
    assert!(
        s == StatusCode::CREATED || s == StatusCode::OK || s == StatusCode::CONFLICT,
        "create {ext}: {s} {b}"
    );
    b.get("extension_uuid")
        .and_then(|u| u.as_str())
        .unwrap_or("")
        .to_owned()
}

async fn cleanup(token: &str, ext_uuids: &[String], call_ids: &[String]) {
    for id in call_ids {
        if !id.is_empty() {
            delete_req(token, &format!("/api/v1/calls/{id}")).await;
        }
    }
    for id in ext_uuids {
        if !id.is_empty() {
            delete_req(token, &format!("/api/v1/extensions/{id}")).await;
        }
    }
}

async fn originate(
    token: &str,
    from: &str,
    to: &str,
    domain: &str,
) -> (StatusCode, serde_json::Value) {
    post_json(
        token,
        "/api/v1/calls/originate",
        serde_json::json!({"from": from, "to": to, "domain": domain}),
    )
    .await
}

#[tokio::test]
async fn toll_violation_is_403_and_local_passes() {
    let token = login_token().await;
    let domain = uniq_domain("toll");
    let uuid = create_ext(
        &token,
        &domain,
        "7411",
        serde_json::json!({"toll_allow": "local"}),
    )
    .await;

    // Domestic destination outside the allowlist → 403.
    let (s, b) = originate(&token, "7411", "14155551212", &domain).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "toll deny: {b}");
    assert!(
        b.get("detail")
            .and_then(|d| d.as_str())
            .unwrap_or("")
            .contains("toll denied"),
        "toll detail: {b}"
    );

    // International too.
    let (s, b) = originate(&token, "7411", "+442071234567", &domain).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "toll deny intl: {b}");

    // Local extension-to-extension still routes (201, unchanged shape).
    let (s, b) = originate(&token, "7411", "7412", &domain).await;
    assert_eq!(s, StatusCode::CREATED, "local allowed: {b}");
    assert!(b.get("via_limit_destination").is_none());
    let call_id = b
        .get("call_id")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_owned();

    cleanup(&token, &[uuid], &[call_id]).await;
}

#[tokio::test]
async fn concurrent_cap_returns_486_and_refills_after_kill() {
    let token = login_token().await;
    let domain = uniq_domain("cap");
    let uuid = create_ext(
        &token,
        &domain,
        "7421",
        serde_json::json!({"limit_max": "1"}),
    )
    .await;

    let (s, b) = originate(&token, "7421", "7422", &domain).await;
    assert_eq!(s, StatusCode::CREATED, "first call: {b}");
    let first = b
        .get("call_id")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_owned();
    assert!(!first.is_empty());

    // At cap → 486 Busy with sip_cause, no bridge emitted.
    let (s, b) = originate(&token, "7421", "7423", &domain).await;
    assert_eq!(s.as_u16(), 486, "cap breach is 486: {s} {b}");
    assert_eq!(
        b.get("sip_cause").and_then(|c| c.as_u64()),
        Some(486),
        "sip_cause: {b}"
    );

    // Kill frees the slot → next originate routes again.
    assert_eq!(
        delete_req(&token, &format!("/api/v1/calls/{first}")).await,
        StatusCode::NO_CONTENT,
        "kill first"
    );
    let (s, b) = originate(&token, "7421", "7423", &domain).await;
    assert_eq!(s, StatusCode::CREATED, "refill after kill: {b}");
    let third = b
        .get("call_id")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_owned();

    cleanup(&token, &[uuid], &[third]).await;
}

#[tokio::test]
async fn over_limit_routes_to_limit_destination() {
    let token = login_token().await;
    let domain = uniq_domain("reroute");
    let uuid = create_ext(
        &token,
        &domain,
        "7431",
        serde_json::json!({"limit_max": "1", "limit_destination": "7499"}),
    )
    .await;

    let (s, b) = originate(&token, "7431", "7432", &domain).await;
    assert_eq!(s, StatusCode::CREATED, "first call: {b}");
    let first = b
        .get("call_id")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_owned();

    // Over cap with a destination configured → 201 rerouted, not 486.
    let (s, b) = originate(&token, "7431", "7432", &domain).await;
    assert_eq!(s, StatusCode::CREATED, "rerouted, not refused: {b}");
    assert_eq!(
        b.get("to").and_then(|t| t.as_str()),
        Some("7499"),
        "routed to limit_destination: {b}"
    );
    assert_eq!(
        b.get("via_limit_destination"),
        Some(&serde_json::Value::Bool(true)),
        "reroute marker: {b}"
    );
    let second = b
        .get("call_id")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_owned();

    cleanup(&token, &[uuid], &[first, second]).await;
}

#[tokio::test]
async fn call_timeout_and_no_policy_keep_201_shape() {
    let token = login_token().await;
    let domain = uniq_domain("shape");

    // Explicit call_timeout → still 201, unchanged response keys.
    let uuid = create_ext(
        &token,
        &domain,
        "7441",
        serde_json::json!({"call_timeout": 30}),
    )
    .await;
    let (s, b) = originate(&token, "7441", "7442", &domain).await;
    assert_eq!(s, StatusCode::CREATED, "timeout policy routes: {b}");
    assert_eq!(b.get("to").and_then(|t| t.as_str()), Some("7442"));
    let one = b
        .get("call_id")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_owned();

    // Unknown extension (no policy row at all) → fail open, same shape.
    let (s, b) = originate(&token, "7498", "7497", &domain).await;
    assert_eq!(s, StatusCode::CREATED, "no policy fail-open: {b}");
    assert!(b.get("via_limit_destination").is_none());
    let two = b
        .get("call_id")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_owned();

    cleanup(&token, &[uuid], &[one, two]).await;
}
