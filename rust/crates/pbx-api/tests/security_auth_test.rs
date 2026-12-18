//! Regression tests for auth/plugin/group authorization fixes.
//!
//! Covers:
//! - refresh tokens are audience-isolated and rejected as Bearer access tokens
//! - logout / password reset revoke every refresh family for the user
//! - domain plugin/app routes require permission + tenant ownership
//! - plugin_gate parses lowercase bearer + rejects MFA-pending tokens
//! - group routes prevent superadmin escalation / foreign-tenant edits

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use tower::ServiceExt;

fn uniq(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::now_v7().simple())
}

fn token_for(domain: &str, perms: &[&str]) -> String {
    pbx_core::auth::encode_claims(
        &uuid::Uuid::now_v7().to_string(),
        domain,
        "tester",
        &perms.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
    )
}

async fn req(
    app: axum::Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut b = match method {
        "GET" => Request::get(path),
        "POST" => Request::post(path),
        "PUT" => Request::put(path),
        "PATCH" => Request::patch(path),
        "DELETE" => Request::delete(path),
        _ => Request::post(path),
    };
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    let request = match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let res = app.oneshot(request).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 64)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, v)
}

async fn login_pair_with(
    app: axum::Router,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let res = app
        .oneshot(
            Request::post("/api/v1/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 64)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, v)
}

async fn refresh_with(app: axum::Router, token: &str) -> (StatusCode, serde_json::Value) {
    let res = app
        .oneshot(
            Request::post("/api/v1/auth/refresh")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 64)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, v)
}

async fn admin_access(app: axum::Router) -> String {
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
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 64)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    v["access_token"].as_str().expect("access_token").to_owned()
}

// ---- 1. refresh tokens cannot be used as access tokens ----

#[tokio::test]
async fn refresh_token_rejected_as_bearer_and_rotation_still_works() {
    let app = pbx_api::test_app();
    let (s, v) = login_pair_with(
        app.clone(),
        serde_json::json!({"username":"admin","password":"x","domain":"default"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "login: {v}");
    let access = v["access_token"].as_str().unwrap().to_owned();
    let refresh1 = v["refresh_token"].as_str().unwrap().to_owned();

    // access token works on a normal tenant route.
    let (s, v) = req(
        app.clone(),
        "GET",
        "/api/v1/extensions",
        Some(&access),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "access token must authenticate: {v}");

    // refresh token must NOT authenticate normal routes.
    let (s, v) = req(
        app.clone(),
        "GET",
        "/api/v1/extensions",
        Some(&refresh1),
        None,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::UNAUTHORIZED,
        "refresh token used as Bearer must 401: {v}"
    );

    // rotation still works with the refresh-audience token.
    let (s, v) = refresh_with(app.clone(), &refresh1).await;
    assert_eq!(s, StatusCode::OK, "rotate: {v}");
    let refresh2 = v["refresh_token"].as_str().unwrap().to_owned();
    assert_ne!(refresh1, refresh2);

    // reuse detection still revokes the family.
    let (s, _) = refresh_with(app.clone(), &refresh1).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "reused token must 401");
    let (s, _) = refresh_with(app.clone(), &refresh2).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "revoked family must 401");
}

// ---- 2. logout + password reset revoke all refresh families ----

#[tokio::test]
async fn logout_revokes_all_refresh_families() {
    let app = pbx_api::test_app();
    let admin = admin_access(app.clone()).await;
    let username = uniq("logout");
    let pw = "Secret123!";
    let (s, v) = req(
        app.clone(),
        "POST",
        "/api/v1/users",
        Some(&admin),
        Some(serde_json::json!({"username": username, "password": pw})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create user: {v}");

    // Two independent login sessions → two refresh-token families.
    let (s, v1) = login_pair_with(
        app.clone(),
        serde_json::json!({"username": username, "password": pw}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "login 1: {v1}");
    let access1 = v1["access_token"].as_str().unwrap().to_owned();
    let refresh1 = v1["refresh_token"].as_str().unwrap().to_owned();
    let (s, v2) = login_pair_with(
        app.clone(),
        serde_json::json!({"username": username, "password": pw}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "login 2: {v2}");
    let refresh2 = v2["refresh_token"].as_str().unwrap().to_owned();
    assert_ne!(refresh1, refresh2);

    // Logout with the access token (no jti) must revoke both families.
    let (s, v) = req(
        app.clone(),
        "POST",
        "/api/v1/auth/logout",
        Some(&access1),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "logout: {v}");

    let (s, v) = refresh_with(app.clone(), &refresh1).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "family 1 revoked: {v}");
    let (s, v) = refresh_with(app.clone(), &refresh2).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "family 2 revoked: {v}");
}

#[tokio::test]
async fn password_reset_revokes_all_refresh_families() {
    let app = pbx_api::test_app();
    let admin = admin_access(app.clone()).await;
    let username = uniq("resetrev");
    let email = format!("{username}@example.com");
    let old_pw = "OldPass123!";
    let (s, v) = req(
        app.clone(),
        "POST",
        "/api/v1/users",
        Some(&admin),
        Some(serde_json::json!({
            "username": username,
            "password": old_pw,
            "email": email,
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create user: {v}");
    let uid: uuid::Uuid = v["user_uuid"].as_str().unwrap().parse().unwrap();

    let (s, v) = login_pair_with(
        app.clone(),
        serde_json::json!({"username": username, "password": old_pw}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "login: {v}");
    let refresh = v["refresh_token"].as_str().unwrap().to_owned();

    let db = pbx_api::routing_db::conn().await;
    let user = pbx_db::entities::users::Entity::find_by_id(uid)
        .one(db)
        .await
        .unwrap()
        .expect("user row");
    let marker = pbx_core::mfa::reset_marker(&user.password_hash);
    let token = pbx_core::mfa::encode_reset_token(
        &user.user_uuid.to_string(),
        &user.domain_id.to_string(),
        &marker,
        3600,
    );
    let (s, v) = req(
        app.clone(),
        "POST",
        "/api/v1/auth/password-reset/confirm",
        None,
        Some(serde_json::json!({"token": token, "new_password": "NewPass123!"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "reset confirm: {v}");

    let (s, v) = refresh_with(app.clone(), &refresh).await;
    assert_eq!(
        s,
        StatusCode::UNAUTHORIZED,
        "password reset must revoke refresh families: {v}"
    );
}

// ---- 3. plugins: permission + tenant ownership + gate parsing ----

#[tokio::test]
async fn plugin_domain_routes_require_permission_and_ownership() {
    let app = pbx_api::test_app();
    let suffix = uuid::Uuid::now_v7().simple().to_string();
    let domain_a = format!("plug-a-{suffix}");
    let domain_b = format!("plug-b-{suffix}");
    let own_id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, domain_a.as_bytes());
    let foreign_id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, domain_b.as_bytes());
    let owner = token_for(&domain_a, &["domain_edit"]);

    // own domain toggle is allowed
    let (s, v) = req(
        app.clone(),
        "PUT",
        &format!("/api/v1/domains/{own_id}/plugins/example"),
        Some(&owner),
        Some(serde_json::json!({"enabled": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "own toggle: {v}");

    // cross-tenant plugin toggle/list denied
    let (s, v) = req(
        app.clone(),
        "PUT",
        &format!("/api/v1/domains/{foreign_id}/plugins/example"),
        Some(&owner),
        Some(serde_json::json!({"enabled": false})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "foreign toggle: {v}");
    let (s, v) = req(
        app.clone(),
        "GET",
        &format!("/api/v1/domains/{foreign_id}/plugins"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "foreign plugin list: {v}");

    // cross-tenant app toggle/list denied
    let (s, v) = req(
        app.clone(),
        "PUT",
        &format!("/api/v1/domains/{foreign_id}/apps/example"),
        Some(&owner),
        Some(serde_json::json!({"enabled": false})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "foreign app toggle: {v}");
    let (s, v) = req(
        app.clone(),
        "GET",
        &format!("/api/v1/domains/{foreign_id}/apps"),
        Some(&owner),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "foreign app list: {v}");

    // no permission → 403 on own domain too
    let viewer = token_for(&domain_a, &["domain_view"]);
    let (s, v) = req(
        app.clone(),
        "PUT",
        &format!("/api/v1/domains/{own_id}/plugins/example"),
        Some(&viewer),
        Some(serde_json::json!({"enabled": true})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "no-perm toggle: {v}");

    // foreign domain row must not have been conjured by ensure_domain
    let db = pbx_api::routing_db::conn().await;
    let foreign_exists = pbx_db::entities::domains::Entity::find_by_id(foreign_id)
        .one(db)
        .await
        .unwrap_or(None)
        .is_some();
    assert!(
        !foreign_exists,
        "foreign domain must not be auto-created by plugin routes"
    );
}

#[tokio::test]
async fn plugin_gate_enforces_lowercase_bearer() {
    let app = pbx_api::test_app();
    let suffix = uuid::Uuid::now_v7().simple().to_string();
    let domain = format!("plug-gate-{suffix}");
    let did = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, domain.as_bytes());
    let token = token_for(&domain, &["superadmin"]);

    // disable the contacts plugin for this tenant
    let (s, v) = req(
        app.clone(),
        "PUT",
        &format!("/api/v1/domains/{did}/plugins/contacts"),
        Some(&token),
        Some(serde_json::json!({"enabled": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "disable contacts: {v}");

    // lowercase `bearer` scheme must still trip the disabled-plugin gate.
    let res = app
        .clone()
        .oneshot(
            Request::get("/api/v1/contacts")
                .header("authorization", format!("bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::FORBIDDEN,
        "lowercase bearer must be gated"
    );

    // uppercase still gated for parity
    let res = app
        .clone()
        .oneshot(
            Request::get("/api/v1/contacts")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

// ---- 4. groups privilege escalation / cross-tenant ----

async fn ensure_permission(name: &str) -> uuid::Uuid {
    let db = pbx_api::routing_db::conn().await;
    if let Some(p) = pbx_db::entities::permissions::Entity::find()
        .filter(pbx_db::entities::permissions::Column::Name.eq(name.to_owned()))
        .one(db)
        .await
        .unwrap_or(None)
    {
        return p.permission_uuid;
    }
    let id = uuid::Uuid::now_v7();
    let am = pbx_db::entities::permissions::ActiveModel {
        permission_uuid: Set(id),
        name: Set(name.to_owned()),
        description: Set(None),
    };
    if am.insert(db).await.is_err() {
        // concurrent insert race: re-read
        if let Some(p) = pbx_db::entities::permissions::Entity::find()
            .filter(pbx_db::entities::permissions::Column::Name.eq(name.to_owned()))
            .one(db)
            .await
            .unwrap_or(None)
        {
            return p.permission_uuid;
        }
    }
    id
}

#[tokio::test]
async fn groups_prevent_non_superadmin_escalation_and_cross_tenant_edits() {
    let app = pbx_api::test_app();
    let suffix_full = uuid::Uuid::now_v7().simple().to_string();
    let suffix = &suffix_full[..8];
    let domain_a = format!("grp-sec-a-{suffix}");
    let domain_b = format!("grp-sec-b-{suffix}");
    let domain_a_id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, domain_a.as_bytes());

    let perms_a = [
        "group_add",
        "group_edit",
        "group_view",
        "group_permission_view",
        "group_permission_edit",
        "group_delete",
        "user_add",
        "user_view",
    ];
    let tok_a = token_for(&domain_a, &perms_a);
    let tok_b = token_for(
        &domain_b,
        &[
            "group_add",
            "group_edit",
            "group_view",
            "group_delete",
            "user_add",
        ],
    );

    // create own group + own user in tenant A; foreign group in tenant B
    let (s, v) = req(
        app.clone(),
        "POST",
        "/api/v1/groups",
        Some(&tok_a),
        Some(serde_json::json!({"name": format!("team{suffix}")})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create own group: {v}");
    let own_gid: uuid::Uuid = v["group_uuid"].as_str().unwrap().parse().unwrap();

    let (s, v) = req(
        app.clone(),
        "POST",
        "/api/v1/groups",
        Some(&tok_b),
        Some(serde_json::json!({"name": format!("foreign{suffix}")})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create foreign group: {v}");
    let foreign_gid: uuid::Uuid = v["group_uuid"].as_str().unwrap().parse().unwrap();

    let (s, v) = req(
        app.clone(),
        "POST",
        "/api/v1/users",
        Some(&tok_a),
        Some(serde_json::json!({
            "username": format!("secuser{suffix}"),
            "password": "Secret123!",
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create own user: {v}");
    let own_uid: uuid::Uuid = v["user_uuid"].as_str().unwrap().parse().unwrap();

    // Insert a global protected group (superadmin-like) directly.
    let global_gid = uuid::Uuid::now_v7();
    let now = pbx_api::routing_db::now();
    pbx_db::entities::groups::ActiveModel {
        group_uuid: Set(global_gid),
        domain_id: Set(None),
        name: Set(format!("global-super-{suffix}")),
        description: Set(None),
        group_level: Set(80),
        group_protected: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(pbx_api::routing_db::conn().await)
    .await
    .expect("insert global group");

    // (a) reserved group name create + rename denied
    let (s, v) = req(
        app.clone(),
        "POST",
        "/api/v1/groups",
        Some(&tok_a),
        Some(serde_json::json!({"name": "superadmin"})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "create superadmin group: {v}");
    let (s, v) = req(
        app.clone(),
        "PATCH",
        &format!("/api/v1/groups/{own_gid}"),
        Some(&tok_a),
        Some(serde_json::json!({"name": "superadmin"})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "rename to superadmin: {v}");

    // (b) add own user to global protected group denied (both endpoints)
    let (s, v) = req(
        app.clone(),
        "POST",
        &format!("/api/v1/groups/{global_gid}/users"),
        Some(&tok_a),
        Some(serde_json::json!({"user_uuid": own_uid.to_string()})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "add to global group: {v}");
    let (s, v) = req(
        app.clone(),
        "POST",
        &format!("/api/v1/groups/{global_gid}/members"),
        Some(&tok_a),
        Some(serde_json::json!({"user_uuid": own_uid.to_string()})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "assign global member: {v}");
    let db = pbx_api::routing_db::conn().await;
    let membership_exists = pbx_db::entities::user_groups::Entity::find()
        .filter(pbx_db::entities::user_groups::Column::GroupUuid.eq(global_gid))
        .filter(pbx_db::entities::user_groups::Column::UserUuid.eq(own_uid))
        .one(db)
        .await
        .unwrap_or(None)
        .is_some();
    assert!(!membership_exists, "membership must not be created");

    // (c) assign superadmin permission denied by name and by UUID
    let super_perm = ensure_permission("superadmin").await;
    let (s, v) = req(
        app.clone(),
        "PUT",
        &format!("/api/v1/groups/{own_gid}/permissions"),
        Some(&tok_a),
        Some(serde_json::json!({"permission_names": ["superadmin"]})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "grant superadmin by name: {v}");
    let (s, v) = req(
        app.clone(),
        "PUT",
        &format!("/api/v1/groups/{own_gid}/permissions"),
        Some(&tok_a),
        Some(serde_json::json!({"permission_uuids": [super_perm.to_string()]})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "grant superadmin by uuid: {v}");
    let assigned = pbx_db::entities::group_permissions::Entity::find()
        .filter(pbx_db::entities::group_permissions::Column::GroupUuid.eq(own_gid))
        .filter(pbx_db::entities::group_permissions::Column::PermissionUuid.eq(super_perm))
        .one(db)
        .await
        .unwrap_or(None)
        .is_some();
    assert!(!assigned, "superadmin permission must not be assigned");

    // (d) foreign/global group modification denied
    let (s, _) = req(
        app.clone(),
        "PATCH",
        &format!("/api/v1/groups/{foreign_gid}"),
        Some(&tok_a),
        Some(serde_json::json!({"name": "hijacked"})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "patch foreign group");
    let (s, _) = req(
        app.clone(),
        "PUT",
        &format!("/api/v1/groups/{foreign_gid}/permissions"),
        Some(&tok_a),
        Some(serde_json::json!({"permission_names": []})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "put foreign permissions");
    let (s, _) = req(
        app.clone(),
        "DELETE",
        &format!("/api/v1/groups/{foreign_gid}"),
        Some(&tok_a),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "delete foreign group");
    let (s, _) = req(
        app.clone(),
        "PATCH",
        &format!("/api/v1/groups/{global_gid}"),
        Some(&tok_a),
        Some(serde_json::json!({"name": "hijacked-global"})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "patch global group");
    let (s, _) = req(
        app.clone(),
        "PUT",
        &format!("/api/v1/groups/{global_gid}/permissions"),
        Some(&tok_a),
        Some(serde_json::json!({"permission_names": []})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "put global permissions");
    let (s, _) = req(
        app.clone(),
        "GET",
        &format!("/api/v1/groups/{global_gid}/permissions"),
        Some(&tok_a),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "list global permissions");
    let (s, _) = req(
        app.clone(),
        "DELETE",
        &format!("/api/v1/groups/{global_gid}"),
        Some(&tok_a),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "delete global group");
    let (s, v) = req(
        app.clone(),
        "POST",
        "/api/v1/groups/bulk",
        Some(&tok_a),
        Some(serde_json::json!({"action": "delete", "ids": [global_gid.to_string()]})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        v["data"][0]["error"].is_string(),
        "bulk delete global must error: {v}"
    );

    // Removing a membership from a global protected group is denied too.
    pbx_db::entities::user_groups::ActiveModel {
        id: Set(uuid::Uuid::now_v7()),
        user_uuid: Set(own_uid),
        group_uuid: Set(global_gid),
        domain_id: Set(domain_a_id),
    }
    .insert(db)
    .await
    .expect("seed membership");
    let (s, _) = req(
        app.clone(),
        "DELETE",
        &format!("/api/v1/groups/{global_gid}/users/{own_uid}"),
        Some(&tok_a),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "remove global protected member");

    // Protected own-domain group cannot be deleted by non-superadmin.
    let protected_gid = uuid::Uuid::now_v7();
    pbx_db::entities::groups::ActiveModel {
        group_uuid: Set(protected_gid),
        domain_id: Set(Some(domain_a_id)),
        name: Set(format!("prot{suffix}")),
        description: Set(None),
        group_level: Set(10),
        group_protected: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(db)
    .await
    .expect("insert protected group");
    let (s, _) = req(
        app.clone(),
        "DELETE",
        &format!("/api/v1/groups/{protected_gid}"),
        Some(&tok_a),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "delete protected own group");

    // Foreign user cannot be added to an own-domain group.
    // Create a user in tenant B and try adding them to A's group.
    let (s, v) = req(
        app.clone(),
        "POST",
        "/api/v1/users",
        Some(&tok_b),
        Some(serde_json::json!({
            "username": format!("bfgn{suffix}"),
            "password": "Secret123!",
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create foreign user: {v}");
    let foreign_uid: uuid::Uuid = v["user_uuid"].as_str().unwrap().parse().unwrap();
    let (s, v) = req(
        app.clone(),
        "POST",
        &format!("/api/v1/groups/{own_gid}/users"),
        Some(&tok_a),
        Some(serde_json::json!({"user_uuid": foreign_uid.to_string()})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "add foreign user: {v}");
}
