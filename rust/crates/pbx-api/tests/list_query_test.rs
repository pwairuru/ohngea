//! Integration coverage for shared list query parsing, search/filter/sort,
//! safe pagination, Link query preservation, password policy config, fax
//! frontend aliases, and xml_cdr row serialization.

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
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

fn mint_token(domain: &str, perms: &[&str]) -> String {
    let owned: Vec<String> = perms.iter().map(|s| s.to_string()).collect();
    pbx_core::auth::encode_claims(
        &format!("tester-{}", uuid::Uuid::now_v7()),
        domain,
        "tester",
        &owned,
    )
}

async fn req(
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> (StatusCode, HeaderMap, serde_json::Value) {
    let app = pbx_api::test_app();
    let mut builder = match method {
        "POST" => Request::post(path),
        "PATCH" => Request::patch(path),
        "DELETE" => Request::delete(path),
        _ => Request::get(path),
    };
    if let Some(tok) = token {
        builder = builder.header("authorization", format!("Bearer {tok}"));
    }
    let body = body.unwrap_or_else(|| serde_json::json!({}));
    let res = app
        .oneshot(
            builder
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 256)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, headers, json)
}

fn get<'a>(
    path: &'a str,
    token: &'a str,
) -> impl std::future::Future<Output = (StatusCode, HeaderMap, serde_json::Value)> + 'a {
    req("GET", path, Some(token), None)
}

fn post<'a>(
    path: &'a str,
    token: &'a str,
    body: serde_json::Value,
) -> impl std::future::Future<Output = (StatusCode, HeaderMap, serde_json::Value)> + 'a {
    req("POST", path, Some(token), Some(body))
}

fn uniq(prefix: &str) -> String {
    let id = uuid::Uuid::now_v7().simple().to_string();
    format!("{}_{}", prefix, &id[..10])
}

fn unique_mac() -> String {
    // v4: v7's leading timestamp bytes collide across back-to-back calls.
    let id = uuid::Uuid::new_v4();
    let b = id.as_bytes();
    format!(
        "02:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        b[0], b[1], b[2], b[3], b[4]
    )
}

fn link_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("link")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

#[tokio::test]
async fn devices_data_table_query_filters_sorts_paginates() {
    let token = login_token().await;
    let prefix = uniq("devlq");
    for (letter, vendor) in [("a", "acme"), ("b", "acme"), ("c", "yealink")] {
        let (s, _, v) = post(
            "/api/v1/devices",
            &token,
            serde_json::json!({
                "mac": unique_mac(),
                "vendor": vendor,
                "label": format!("{prefix}-{letter}"),
                "model": "model-x",
                "device_description": format!("probe {prefix}")
            }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "create device {letter}: {v}");
    }

    let (s, headers, v) = get(
        &format!("/api/v1/devices?q={prefix}&page=1&per_page=2&sort=label&order=asc"),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 3);
    assert_eq!(v["page"], 1);
    assert_eq!(v["per_page"], 2);
    assert_eq!(v["data"].as_array().unwrap().len(), 2);
    assert_eq!(
        headers.get("x-total-count").and_then(|h| h.to_str().ok()),
        Some("3")
    );
    let link = link_header(&headers).expect("next link");
    assert!(link.contains("q="), "{link}");
    assert!(link.contains("page=2"), "{link}");
    assert!(link.contains("sort=label"), "{link}");
    assert!(link.contains("order=asc"), "{link}");

    let (s, _, v) = get(
        &format!("/api/v1/devices?q={prefix}&page=2&per_page=2&sort=label&order=asc"),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["data"].as_array().unwrap().len(), 1);
    assert!(v["data"][0]["label"].as_str().unwrap().ends_with("-c"));

    // Desc order + filter[field] exact (case-insensitive) + Link preserves filter.
    let (s, headers, v) = get(
        &format!(
            "/api/v1/devices?q={prefix}&filter[vendor]=ACME&sort=label&order=desc&page=1&per_page=1"
        ),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "{v}");
    assert!(v["data"][0]["label"].as_str().unwrap().ends_with("-b"));
    let link = link_header(&headers).expect("link with filter");
    assert!(link.contains("filter[vendor]=ACME"), "{link}");
    assert!(link.contains("q="), "{link}");

    // filter[enabled] boolean allowlist.
    let (s, _, v) = get(
        &format!("/api/v1/devices?q={prefix}&filter[enabled]=true&filter[model]=model-x"),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 3);

    // Invalid sort key / order must fall back, not error.
    let (s, _, v) = get(
        &format!("/api/v1/devices?q={prefix}&sort=not_a_column&order=sideways"),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 3);

    // Huge page must not panic or overflow offset arithmetic.
    let (s, _, v) = get(
        "/api/v1/devices?page=18446744073709551615&per_page=100",
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["data"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn gateways_and_dialplans_data_table_query() {
    let token = login_token().await;
    let gw_prefix = uniq("gwlq");
    for letter in ["a", "b"] {
        let (s, _, v) = post(
            "/api/v1/gateways",
            &token,
            serde_json::json!({
                "gateway": format!("{gw_prefix}-{letter}"),
                "proxy": format!("10.0.0.{}", if letter == "a" { "1" } else { "2" }),
                "description": format!("gateway {gw_prefix}")
            }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "create gateway {letter}: {v}");
    }
    let (s, headers, v) = get(
        &format!(
            "/api/v1/gateways?q={gw_prefix}&sort=gateway&order=desc&filter[enabled]=true&page=1&per_page=1"
        ),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "{v}");
    assert!(v["data"][0]["gateway"].as_str().unwrap().ends_with("-b"));
    let link = link_header(&headers).expect("gateway next link");
    assert!(link.contains("filter[enabled]=true"), "{link}");
    assert!(link.contains("q="), "{link}");
    assert!(link.contains("page=2"), "{link}");
    let (s, _, v) = get(
        &format!("/api/v1/gateways?q={gw_prefix}&sort=bogus&order=asc"),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2);
    let (s, _, v) = get(
        "/api/v1/gateways?page=18446744073709551615&per_page=100",
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["data"].as_array().unwrap().len(), 0);

    let dp_prefix = uniq("dplq");
    let number = format!("9{}", &dp_prefix[dp_prefix.len().saturating_sub(5)..]);
    for (letter, ctx) in [("a", "public"), ("b", "internal")] {
        let (s, _, v) = post(
            "/api/v1/dialplans",
            &token,
            serde_json::json!({
                "name": format!("{dp_prefix}-{letter}"),
                "context": ctx,
                "dialplan_number": format!("{number}{letter}"),
                "description": format!("dialplan {dp_prefix}")
            }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "create dialplan {letter}: {v}");
    }
    let (s, headers, v) = get(
        &format!(
            "/api/v1/dialplans?search={dp_prefix}&sort=name&order=desc&filter[enabled]=true&page=1&per_page=1"
        ),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "{v}");
    assert!(v["data"][0]["name"].as_str().unwrap().ends_with("-b"));
    let link = link_header(&headers).expect("dialplan next link");
    assert!(link.contains("search="), "{link}");
    assert!(link.contains("filter[enabled]=true"), "{link}");
    assert!(link.contains("page=2"), "{link}");
    // Search also matches dialplan number.
    let (s, _, v) = get(&format!("/api/v1/dialplans?q={number}"), &token).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "{v}");
    let (s, _, v) = get(
        "/api/v1/dialplans?page=18446744073709551615&per_page=100",
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["data"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn users_search_sort_filter_pagination_and_tenant_scope() {
    let prefix = uniq("usrlq");
    let a_domain = format!("lq-tenant-a-{}", uuid::Uuid::now_v7().simple());
    let b_domain = format!("lq-tenant-b-{}", uuid::Uuid::now_v7().simple());
    let a = mint_token(
        &a_domain,
        &["user_add", "user_view", "user_edit", "domain_setting_add"],
    );
    let b = mint_token(&b_domain, &["user_add", "user_view"]);

    for (letter, token) in [("a", &a), ("b", &a), ("c", &b)] {
        let (s, _, v) = post(
            "/api/v1/users",
            token,
            serde_json::json!({
                "username": format!("{prefix}-{letter}"),
                "email": format!("{prefix}-{letter}@example.com"),
                "password": "Secret123!",
                "contact_organization": format!("Org {prefix}"),
                "enabled": true
            }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "create user {letter}: {v}");
    }

    let (s, headers, v) = get(
        &format!("/api/v1/users?search={prefix}&order_by=username&order=desc&page=1&per_page=1"),
        &a,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "tenant A sees only its users: {v}");
    assert_eq!(v["data"].as_array().unwrap().len(), 1);
    assert!(v["data"][0]["username"].as_str().unwrap().ends_with("-b"));
    let link = link_header(&headers).expect("users next link");
    assert!(link.contains("search="), "{link}");
    assert!(link.contains("order_by=username"), "{link}");
    assert!(link.contains("page=2"), "{link}");

    let (s, _, v) = get(
        &format!("/api/v1/users?q={prefix}&filter[enabled]=true&filter[username]={prefix}-a"),
        &a,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 1, "{v}");

    let (s, _, v) = get(
        &format!("/api/v1/users?q={prefix}&filter[organization]=Org%20{prefix}"),
        &a,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "{v}");

    let (s, _, v) = get(
        &format!("/api/v1/users?search={prefix}&sort=bogus&order=weird"),
        &a,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2);

    let (s, _, v) = get(&format!("/api/v1/users?q={prefix}"), &b).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 1, "tenant B isolated: {v}");
    assert_eq!(v["data"][0]["username"], format!("{prefix}-c"));

    let (s, _, v) = get("/api/v1/users?page=18446744073709551615&per_page=100", &a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["data"].as_array().unwrap().len(), 0);

    // Password policy config: any authenticated user (no dedicated perm).
    let reader_a = mint_token(&a_domain, &["extension_view"]);
    let (s, _, v) = get("/api/v1/users/password-config", &reader_a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["min_length"], 12);
    assert_eq!(v["require_number"], true);
    assert_eq!(v["require_lower"], true);
    assert_eq!(v["require_upper"], true);
    assert_eq!(v["require_special"], false);

    // Per-tenant domain_settings override wins over compiled defaults.
    let (s, _, v) = post(
        "/api/v1/domain_settings",
        &a,
        serde_json::json!({
            "category": "users",
            "subcategory": "password_length",
            "name": "numeric",
            "value": "16"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create password_length: {v}");
    let (s, _, v) = post(
        "/api/v1/domain_settings",
        &a,
        serde_json::json!({
            "category": "users",
            "subcategory": "password_special",
            "name": "boolean",
            "value": "true"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create password_special: {v}");
    let (s, _, v) = get("/api/v1/users/password-config", &reader_a).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["min_length"], 16);
    assert_eq!(v["require_special"], true);
    let (s, _, v) = get("/api/v1/users/password-config", &b).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["min_length"], 12, "other tenant keeps defaults: {v}");

    let (s, _, _) = get("/api/v1/users/password-config", "").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "anonymous rejected");
}

#[tokio::test]
async fn contacts_data_table_query_pagination_and_scope() {
    let token = login_token().await;
    let prefix = uniq("ctlq");
    for (letter, org) in [("a", "Acme"), ("b", "Acme"), ("c", "Other")] {
        let (s, _, v) = post(
            "/api/v1/contacts",
            &token,
            serde_json::json!({
                "name": format!("{prefix} {letter}"),
                "number": format!("{prefix}-{letter}"),
                "email": format!("{prefix}-{letter}@example.com"),
                "contact_organization": org,
                "contact_name_given": letter
            }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "create contact {letter}: {v}");
    }

    let (s, headers, v) = get(
        &format!(
            "/api/v1/contacts?search={prefix}&sort=name&order=desc&filter[organization]=acme&page=1&per_page=1"
        ),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "{v}");
    assert!(v["data"][0]["name"].as_str().unwrap().ends_with(" b"));
    let link = link_header(&headers).expect("contacts link");
    assert!(link.contains("search="), "{link}");
    assert!(link.contains("filter[organization]=acme"), "{link}");
    assert!(link.contains("sort=name"), "{link}");
    assert!(link.contains("page=2"), "{link}");
    assert_eq!(
        headers.get("x-total-count").and_then(|h| h.to_str().ok()),
        Some("2")
    );

    let (s, _, v) = get(
        &format!("/api/v1/contacts?q={prefix}&filter[email]={prefix}-a@example.com"),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 1, "{v}");

    let (s, _, v) = get(
        &format!("/api/v1/contacts?q={prefix}&sort=unknown&order=desc"),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 3);

    let (s, _, v) = get(
        "/api/v1/contacts?page=18446744073709551615&per_page=100",
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["data"].as_array().unwrap().len(), 0);

    // Child endpoints keep working.
    let cid = get(&format!("/api/v1/contacts?q={prefix}"), &token).await.2["data"][0]
        ["contact_uuid"]
        .as_str()
        .unwrap()
        .to_string();
    let (s, _, v) = get(&format!("/api/v1/contacts/{cid}/phones"), &token).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v.get("data").and_then(|d| d.as_array()).is_some());
}

#[tokio::test]
async fn fax_aliases_and_query() {
    let token = login_token().await;
    let prefix = uniq("faxlq");
    let ext = format!("8{}", &uuid::Uuid::now_v7().simple().to_string()[..5]);
    let (s, _, v) = post(
        "/api/v1/fax",
        &token,
        serde_json::json!({
            "fax_extension": ext,
            "fax_name": format!("{prefix} fax"),
            "description": format!("probe {prefix}")
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create fax: {v}");
    let fid = v["fax_uuid"].as_str().unwrap().to_string();

    let (s, headers, v) = get(
        &format!(
            "/api/v1/fax?q={prefix}&sort=fax_name&order=asc&filter[enabled]=true&page=1&per_page=1"
        ),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 1, "{v}");
    assert!(v["data"][0]["fax_name"].as_str().unwrap().contains(&prefix));
    assert!(headers.contains_key("x-total-count"));
    assert_eq!(v["page"], 1);
    assert_eq!(v["per_page"], 1);

    // Frontend send alias: fax_number instead of destination.
    let dest = format!("1555{}", &uuid::Uuid::now_v7().simple().to_string()[..7]);
    let (s, _, v) = post(
        &format!("/api/v1/fax/{fid}/send"),
        &token,
        serde_json::json!({"fax_number": dest}),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "send via fax_number alias: {v}");
    assert_eq!(v["destination"], dest.as_str());

    // Frontend upload alias: file_base64 / file_name.
    let (s, _, v) = post(
        &format!("/api/v1/fax/{fid}/files"),
        &token,
        serde_json::json!({"file_name": "alias-probe.tif", "file_base64": "aGVsbG8="}),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "upload via file_base64 alias: {v}");
    let (s, _, v) = get(&format!("/api/v1/fax/{fid}/files"), &token).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 1);
    assert_eq!(v["data"][0]["fax_file_path"], "alias-probe.tif");

    // Queue search/sort/filter.
    let (s, headers, v) = get(
        &format!(
            "/api/v1/fax_queue?q={dest}&sort=destination&order=desc&filter[status]=waiting&page=1&per_page=5"
        ),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 1, "{v}");
    assert_eq!(v["data"][0]["destination"], dest.as_str());
    assert!(headers.contains_key("x-total-count"));
}

#[tokio::test]
async fn settings_and_services_search_sort_headers() {
    let token = login_token().await;
    let prefix = uniq("setlq");
    for (letter, value) in [("a", "va"), ("b", "vb")] {
        let (s, _, v) = post(
            "/api/v1/default_settings",
            &token,
            serde_json::json!({
                "default_setting_category": prefix,
                "default_setting_subcategory": "probe",
                "default_setting_name": format!("{prefix}-{letter}"),
                "default_setting_value": value,
                "default_setting_order": if letter == "a" { 2 } else { 1 }
            }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "create default setting: {v}");
    }
    let (s, headers, v) = get(
        &format!(
            "/api/v1/default_settings?search={prefix}&sort=name&order=desc&filter[category]={prefix}&page=1&per_page=1"
        ),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "{v}");
    assert!(v["data"][0]["default_setting_name"]
        .as_str()
        .unwrap()
        .ends_with("-b"));
    let link = link_header(&headers).expect("default_settings link");
    assert!(link.contains("search="), "{link}");
    assert!(link.contains("filter[category]="), "{link}");
    assert!(link.contains("sort=name"), "{link}");
    assert!(link.contains("page=2"), "{link}");

    // order_by alias + filter[enabled]
    let (s, _, v) = get(
        &format!(
            "/api/v1/default_settings?q={prefix}&order_by=order&order=desc&filter[enabled]=true"
        ),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "{v}");
    let orders: Vec<i64> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["default_setting_order"].as_i64())
        .collect();
    assert_eq!(orders, vec![2, 1], "sorted desc by order: {v}");

    let (s, _, v) = get(
        "/api/v1/default_settings?page=18446744073709551615&per_page=100",
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["data"].as_array().unwrap().len(), 0);

    // domain_settings scoped + query.
    let domain = format!("setlq-{}", uuid::Uuid::now_v7().simple());
    let dtok = mint_token(&domain, &["domain_setting_add", "domain_setting_view"]);
    for (letter, value) in [("a", "one"), ("b", "two")] {
        let (s, _, v) = post(
            "/api/v1/domain_settings",
            &dtok,
            serde_json::json!({
                "category": prefix,
                "subcategory": "probe",
                "name": format!("{prefix}-{letter}"),
                "value": value
            }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "create domain setting: {v}");
    }
    let (s, headers, v) = get(
        &format!(
            "/api/v1/domain_settings?q={prefix}&sort=key&order=desc&filter[enabled]=true&page=1&per_page=1"
        ),
        &dtok,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "{v}");
    assert!(v["data"][0]["key"].as_str().unwrap().ends_with("-b"));
    let link = link_header(&headers).expect("domain_settings link");
    assert!(link.contains("q="), "{link}");
    assert!(link.contains("filter[enabled]=true"), "{link}");
    assert!(link.contains("page=2"), "{link}");

    // services
    let svc_prefix = uniq("svclq");
    let (s, _, v) = post(
        "/api/v1/services",
        &token,
        serde_json::json!({
            "service_name": format!("{svc_prefix}-a"),
            "service_category": "switch",
            "service_file": "freeswitch.service",
            "service_description": format!("probe {svc_prefix}")
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create service: {v}");
    let (s, headers, v) = get(
        &format!(
            "/api/v1/services?search={svc_prefix}&sort=service_name&order=desc&filter[enabled]=true&page=1&per_page=1"
        ),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 1, "{v}");
    assert!(headers.contains_key("x-total-count"));
    let (s, _, v) = get(
        &format!("/api/v1/services?q={svc_prefix}&filter[category]=switch"),
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 1, "{v}");
    let (s, _, v) = get(
        "/api/v1/services?page=18446744073709551615&per_page=100",
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["data"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn missing_tables_xml_cdr_lists_return_actual_rows() {
    let token = login_token().await;
    // Ensure the default domain row exists before FK-backed inserts.
    let (s, _, v) = post(
        "/api/v1/contacts",
        &token,
        serde_json::json!({"name": uniq("xmldom"), "number": "5550001"}),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");

    let domain = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, b"default");
    let id = uuid::Uuid::now_v7().to_string();
    let cdr = uuid::Uuid::now_v7().to_string();
    let now = pbx_api::routing_db::now();
    let db = pbx_api::routing_db::conn().await;
    use sea_orm::{ActiveModelTrait, Set};
    // Entity inserts keep Uuid columns in sqlx-sqlite's blob encoding so
    // the list handlers can hydrate them (raw text UUIDs would not match).
    pbx_db::entities::xml_cdr_extensions::ActiveModel {
        xml_cdr_extension_uuid: Set(id.clone()),
        domain_id: Set(domain),
        xml_cdr_uuid: Set(cdr.clone()),
        extension_uuid: Set(Some("1001".to_owned())),
        start_stamp: Set(None),
        end_stamp: Set(None),
        duration: Set(Some(7)),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(db)
    .await
    .expect("insert xml_cdr_extensions");
    pbx_db::entities::xml_cdr_json::ActiveModel {
        xml_cdr_json_uuid: Set(id.clone()),
        xml_cdr_uuid: Set(cdr.clone()),
        domain_id: Set(domain),
        start_stamp: Set(None),
        json: Set(Some("{\"probe\":true}".to_owned())),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(db)
    .await
    .expect("insert xml_cdr_json");
    pbx_db::entities::xml_cdr_flow::ActiveModel {
        xml_cdr_flow_uuid: Set(id.clone()),
        xml_cdr_uuid: Set(cdr.clone()),
        domain_id: Set(domain),
        call_flow: Set(Some("flow-probe".to_owned())),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(db)
    .await
    .expect("insert xml_cdr_flow");
    pbx_db::entities::xml_cdr_logs::ActiveModel {
        xml_cdr_log_uuid: Set(id.clone()),
        xml_cdr_uuid: Set(cdr.clone()),
        domain_id: Set(domain),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(db)
    .await
    .expect("insert xml_cdr_logs");
    pbx_db::entities::xml_cdr_transcripts::ActiveModel {
        xml_cdr_transcript_uuid: Set(id.clone()),
        xml_cdr_uuid: Set(cdr.clone()),
        domain_id: Set(domain),
        transcript_json: Set(Some("{\"text\":\"hi\"}".to_owned())),
        transcript_summary: Set(Some("summary-probe".to_owned())),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(db)
    .await
    .expect("insert xml_cdr_transcripts");

    let cases = [
        ("/api/v1/xml_cdr_extensions", "xml_cdr_extension_uuid"),
        ("/api/v1/xml_cdr_json", "xml_cdr_json_uuid"),
        ("/api/v1/xml_cdr_flow", "xml_cdr_flow_uuid"),
        ("/api/v1/xml_cdr_logs", "xml_cdr_log_uuid"),
        ("/api/v1/xml_cdr_transcripts", "xml_cdr_transcript_uuid"),
    ];
    for (path, key) in cases {
        let (s, headers, v) = get(&format!("{path}?q={cdr}"), &token).await;
        assert_eq!(s, StatusCode::OK, "{path}: {v}");
        let data = v["data"]
            .as_array()
            .unwrap_or_else(|| panic!("{path} data array: {v}"));
        assert_eq!(data.len(), 1, "{path} row: {v}");
        assert_eq!(data[0][key], id.as_str(), "{path} row field {key}: {v}");
        assert!(v["total"].as_u64().unwrap_or(0) >= 1, "{path} total: {v}");
        assert!(headers.contains_key("x-total-count"), "{path} header");
        assert_eq!(v["page"], 1, "{path} page");
    }

    let (s, _, v) = get(
        "/api/v1/xml_cdr_extensions?page=18446744073709551615&per_page=100",
        &token,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["data"].as_array().unwrap().len(), 0);
}

#[test]
fn paged_headers_overflow_safe() {
    let headers = pbx_api::paged_headers("/api/v1/demo", u64::MAX, 100, u64::MAX);
    let expected = u64::MAX.to_string();
    assert_eq!(
        headers.get("x-total-count").and_then(|v| v.to_str().ok()),
        Some(expected.as_str())
    );
    assert!(headers.get("link").is_none());
}
