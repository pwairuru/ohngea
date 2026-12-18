//! Tenant-isolation security regression tests:
//! - calls/originate permission gate + cross-tenant domain/extension spoofing
//! - backups restricted to superadmin/*
//! - domains patch/delete isolation
//! - sip profile child routes parent-scoped by caller tenant

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower::ServiceExt;

async fn login_token() -> String {
    let res = pbx_api::test_app()
        .oneshot(
            Request::post("/api/v1/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"username":"admin","password":"x"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 16)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    v["access_token"].as_str().unwrap().to_owned()
}

fn mint_token(domain_id: &str, perms: &[&str]) -> String {
    let owned: Vec<String> = perms.iter().map(|s| (*s).to_owned()).collect();
    pbx_core::auth::encode_claims(
        &uuid::Uuid::now_v7().to_string(),
        domain_id,
        "security-tester",
        &owned,
    )
}

async fn request(
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(t) = token {
        builder = builder.header("authorization", format!("Bearer {t}"));
    }
    let req = match body {
        Some(v) => builder
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let res = pbx_api::test_app().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 128)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

fn uniq(tag: &str) -> String {
    format!("sec-{tag}-{}", uuid::Uuid::now_v7().simple())
}

async fn create_domain(admin: &str, tag: &str) -> (String, String) {
    let name = uniq(tag);
    let (s, v) = request(
        "POST",
        "/api/v1/domains",
        Some(admin),
        Some(json!({"domain_name": name})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create domain {name}: {v}");
    let id = v["domain_id"].as_str().unwrap().to_owned();
    (id, name)
}

fn unique_ext(prefix: &str) -> String {
    let n = uuid::Uuid::now_v7().as_u128() % 1_000_000;
    format!("{prefix}{n:06}")
}

async fn create_extension(token: &str, ext: &str) {
    let (s, b) = request(
        "POST",
        "/api/v1/extensions",
        Some(token),
        Some(json!({"extension": ext, "password": "1234"})),
    )
    .await;
    assert!(
        s == StatusCode::CREATED || s == StatusCode::OK || s == StatusCode::CONFLICT,
        "create extension {ext}: {s} {b}"
    );
}

#[tokio::test]
async fn originate_requires_permission_and_blocks_cross_tenant_spoofing() {
    let admin = login_token().await;
    let (domain_a_id, domain_a) = create_domain(&admin, "orig-a").await;
    let (domain_b_id, domain_b) = create_domain(&admin, "orig-b").await;

    let token_a = mint_token(&domain_a_id, &["extension_add", "operator_panel_originate"]);
    let token_b = mint_token(&domain_b_id, &["extension_add", "operator_panel_originate"]);
    let ext_a = unique_ext("81");
    let ext_b = unique_ext("82");
    create_extension(&token_a, &ext_a).await;
    create_extension(&token_b, &ext_b).await;

    // No originate permission → 403 even with valid payload.
    let token_noperm = mint_token(&domain_b_id, &["domain_view"]);
    let (s, b) = request(
        "POST",
        "/api/v1/calls/originate",
        Some(&token_noperm),
        Some(json!({"from": "15550100001", "to": "1002"})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "missing permission: {b}");

    // B cannot spoof A's domains row.
    for foreign in [domain_a.clone(), domain_a.to_uppercase()] {
        let (s, b) = request(
            "POST",
            "/api/v1/calls/originate",
            Some(&token_b),
            Some(json!({"from": "15550100002", "to": "1002", "domain": foreign})),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "foreign domain {foreign}: {b}");
        assert!(
            b["detail"]
                .as_str()
                .unwrap_or("")
                .contains("cross-tenant domain"),
            "detail: {b}"
        );
    }

    // B cannot borrow A's extension as caller ID.
    let (s, b) = request(
        "POST",
        "/api/v1/calls/originate",
        Some(&token_b),
        Some(json!({"from": ext_a, "to": "1002"})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "foreign extension: {b}");
    assert!(
        b["detail"]
            .as_str()
            .unwrap_or("")
            .contains("cross-tenant extension"),
        "detail: {b}"
    );

    // Unknown external caller ID with no extension row still fails open.
    let (s, b) = request(
        "POST",
        "/api/v1/calls/originate",
        Some(&token_b),
        Some(json!({"from": "15550100999", "to": "1002"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "external caller id: {b}");

    // Own extension + own explicit domain is allowed.
    let (s, b) = request(
        "POST",
        "/api/v1/calls/originate",
        Some(&token_b),
        Some(json!({"from": ext_b, "to": "1002", "domain": domain_b})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "own extension/domain: {b}");
    assert!(b["call_id"].as_str().is_some_and(|c| !c.is_empty()));

    // Superadmin stub still passes the permission gate.
    let (s, b) = request(
        "POST",
        "/api/v1/calls/originate",
        Some(&admin),
        Some(json!({"from": "15550100888", "to": "1002"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "superadmin originate: {b}");
}

#[tokio::test]
async fn backup_routes_require_superadmin() {
    let admin = login_token().await;
    // Superadmin (stub login) can list backups.
    let (s, b) = request("GET", "/api/v1/backups", Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK, "superadmin list: {b}");

    // `*` holds the same global bypass.
    let wildcard = mint_token(&uuid::Uuid::now_v7().to_string(), &["*"]);
    let (s, b) = request("GET", "/api/v1/backups", Some(&wildcard), None).await;
    assert_eq!(s, StatusCode::OK, "wildcard list: {b}");

    // Tenant-scoped backup_view holder is denied (backups dump whole DB).
    let scoped = mint_token(&uuid::Uuid::now_v7().to_string(), &["backup_view"]);
    let (s, b) = request("GET", "/api/v1/backups", Some(&scoped), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "scoped list denied: {b}");
    assert!(
        b["detail"].as_str().unwrap_or("").contains("superadmin"),
        "detail: {b}"
    );

    let scoped_add = mint_token(&uuid::Uuid::now_v7().to_string(), &["backup_add"]);
    let (s, b) = request("POST", "/api/v1/backups/db", Some(&scoped_add), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "scoped db backup denied: {b}");

    let scoped_delete = mint_token(&uuid::Uuid::now_v7().to_string(), &["backup_delete"]);
    let (s, b) = request(
        "DELETE",
        "/api/v1/backups/db-00000000-0000-0000-0000-000000000000-1.sql",
        Some(&scoped_delete),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "scoped delete denied: {b}");
}

#[tokio::test]
async fn domains_patch_and_delete_isolated_to_caller_tenant() {
    let admin = login_token().await;
    let (domain_a_id, domain_a) = create_domain(&admin, "dom-a").await;
    let (domain_b_id, _domain_b) = create_domain(&admin, "dom-b").await;

    let token_b = mint_token(
        &domain_b_id,
        &["domain_view", "domain_edit", "domain_delete"],
    );

    // Cannot rename foreign domain A.
    let (s, b) = request(
        "PATCH",
        &format!("/api/v1/domains/{domain_a_id}"),
        Some(&token_b),
        Some(json!({"domain_name": uniq("hijacked")})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "foreign patch denied: {b}");
    let (s, b) = request(
        "GET",
        &format!("/api/v1/domains/{domain_a_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["domain_name"].as_str(), Some(domain_a.as_str()));

    // Cannot delete foreign domain A.
    let (s, b) = request(
        "DELETE",
        &format!("/api/v1/domains/{domain_a_id}"),
        Some(&token_b),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "foreign delete denied: {b}");
    let (s, _) = request(
        "GET",
        &format!("/api/v1/domains/{domain_a_id}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "domain A must still exist");

    // Own domain edit succeeds.
    let (s, b) = request(
        "PATCH",
        &format!("/api/v1/domains/{domain_b_id}"),
        Some(&token_b),
        Some(json!({"description": "tenant b"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "own patch: {b}");
    assert_eq!(b["domain_id"].as_str(), Some(domain_b_id.as_str()));
}

fn sip_perms() -> Vec<&'static str> {
    vec![
        "sip_profile_add",
        "sip_profile_view",
        "sip_profile_edit",
        "sip_profile_delete",
        "sip_profile_domain_add",
        "sip_profile_domain_view",
        "sip_profile_domain_edit",
        "sip_profile_domain_delete",
        "sip_profile_setting_add",
        "sip_profile_setting_view",
        "sip_profile_setting_edit",
        "sip_profile_setting_delete",
    ]
}

async fn create_profile(token: &str, tag: &str) -> String {
    let (s, b) = request(
        "POST",
        "/api/v1/sip_profiles",
        Some(token),
        Some(json!({"name": uniq(tag)})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create profile: {b}");
    b["sip_profile_uuid"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn sip_profile_children_scoped_to_parent_tenant() {
    let admin = login_token().await;
    let (domain_a_id, domain_a) = create_domain(&admin, "sip-a").await;
    let (domain_b_id, domain_b) = create_domain(&admin, "sip-b").await;

    let perms = sip_perms();
    let token_a = mint_token(&domain_a_id, &perms);
    let token_b = mint_token(&domain_b_id, &perms);

    let profile_a = create_profile(&token_a, "prof-a").await;
    let profile_b = create_profile(&token_b, "prof-b").await;

    // Own children create + list.
    let (s, b) = request(
        "POST",
        &format!("/api/v1/sip_profiles/{profile_a}/domains"),
        Some(&token_a),
        Some(json!({"domain_name": domain_a})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "own profile domain: {b}");
    let child_a_domain = b["sip_profile_domain_uuid"].as_str().unwrap().to_owned();

    let (s, b) = request(
        "POST",
        &format!("/api/v1/sip_profiles/{profile_a}/settings"),
        Some(&token_a),
        Some(json!({"setting_name": "sec", "setting_value": "v1"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "own profile setting: {b}");
    let child_a_setting = b["sip_profile_setting_uuid"].as_str().unwrap().to_owned();

    // B cannot list A's children.
    let (s, b) = request(
        "GET",
        &format!("/api/v1/sip_profiles/{profile_a}/domains"),
        Some(&token_b),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "foreign domains list: {b}");
    let (s, b) = request(
        "GET",
        &format!("/api/v1/sip_profiles/{profile_a}/settings"),
        Some(&token_b),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "foreign settings list: {b}");

    // B cannot inject children under A's profile.
    let (s, b) = request(
        "POST",
        &format!("/api/v1/sip_profiles/{profile_a}/domains"),
        Some(&token_b),
        Some(json!({"domain_name": domain_b})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "foreign domain inject: {b}");
    let (s, b) = request(
        "POST",
        &format!("/api/v1/sip_profiles/{profile_a}/settings"),
        Some(&token_b),
        Some(json!({"setting_name": "evil", "setting_value": "x"})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "foreign setting inject: {b}");

    // B cannot patch/delete A's child rows even with their UUIDs.
    let (s, b) = request(
        "PATCH",
        &format!("/api/v1/sip_profiles/{profile_a}/domains/{child_a_domain}"),
        Some(&token_b),
        Some(json!({"domain_name": domain_b})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "foreign domain patch: {b}");
    let (s, b) = request(
        "DELETE",
        &format!("/api/v1/sip_profiles/{profile_a}/domains/{child_a_domain}"),
        Some(&token_b),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "foreign domain delete: {b}");
    let (s, b) = request(
        "PATCH",
        &format!("/api/v1/sip_profiles/{profile_a}/settings/{child_a_setting}"),
        Some(&token_b),
        Some(json!({"setting_value": "pwn"})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "foreign setting patch: {b}");
    let (s, b) = request(
        "DELETE",
        &format!("/api/v1/sip_profiles/{profile_a}/settings/{child_a_setting}"),
        Some(&token_b),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "foreign setting delete: {b}");

    // A's children are intact and no injection landed.
    let (s, b) = request(
        "GET",
        &format!("/api/v1/sip_profiles/{profile_a}/domains"),
        Some(&token_a),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "A domains: {b}");
    assert_eq!(b["total"].as_u64(), Some(1), "no cross-tenant inject: {b}");
    let (s, b) = request(
        "GET",
        &format!("/api/v1/sip_profiles/{profile_a}/settings"),
        Some(&token_a),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "A settings: {b}");
    assert_eq!(b["total"].as_u64(), Some(1), "no cross-tenant inject: {b}");

    // B's own profile children still work and only list own rows.
    let (s, b) = request(
        "POST",
        &format!("/api/v1/sip_profiles/{profile_b}/domains"),
        Some(&token_b),
        Some(json!({"domain_name": domain_b})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "B own domain: {b}");
    let (s, b) = request(
        "POST",
        &format!("/api/v1/sip_profiles/{profile_b}/settings"),
        Some(&token_b),
        Some(json!({"setting_name": "own", "setting_value": "ok"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "B own setting: {b}");
    let (s, b) = request(
        "GET",
        &format!("/api/v1/sip_profiles/{profile_b}/domains"),
        Some(&token_b),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "B domains: {b}");
    assert_eq!(b["total"].as_u64(), Some(1));
    let (s, b) = request(
        "GET",
        &format!("/api/v1/sip_profiles/{profile_b}/settings"),
        Some(&token_b),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "B settings: {b}");
    assert_eq!(b["total"].as_u64(), Some(1));
}
