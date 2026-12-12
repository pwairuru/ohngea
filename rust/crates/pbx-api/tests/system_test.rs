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
    let app = pbx_api::test_app();
    let res = app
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

async fn get_json(token: &str, path: &str) -> (StatusCode, serde_json::Value) {
    let app = pbx_api::test_app();
    let res = app
        .oneshot(auth(Request::get(path).body(Body::empty()).unwrap(), token))
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 64)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

// (1) users CRUD + groups assign
#[tokio::test]
async fn users_crud_and_groups_assign() {
    let token = login_token().await;
    let uname = format!("u{}", &uuid::Uuid::now_v7().to_string()[..8]);
    let (s, b) = post_json(
        &token,
        "/api/v1/users",
        serde_json::json!({"username": uname, "email": "a@b.c", "password": "secret123"}),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create user: {b}");
    let uid = b
        .get("user_uuid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    assert!(!uid.is_empty(), "user_uuid missing: {b}");

    let (s, b) = get_json(&token, "/api/v1/users").await;
    assert_eq!(s, StatusCode::OK, "list users: {b}");
    assert!(
        b.get("data").and_then(|d| d.as_array()).is_some(),
        "envelope {{data,total}}: {b}"
    );
    assert!(b.get("total").and_then(|t| t.as_u64()).unwrap_or(0) >= 1);

    let gname = format!(
        "g{}",
        uuid::Uuid::now_v7().to_string()[..8].replace('-', "")
    );
    let (s, b) = post_json(&token, "/api/v1/groups", serde_json::json!({"name": gname})).await;
    assert_eq!(s, StatusCode::CREATED, "create group: {b}");
    let gid = b
        .get("group_uuid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    assert!(!gid.is_empty(), "group_uuid missing: {b}");

    let (s, b) = post_json(
        &token,
        &format!("/api/v1/groups/{gid}/members"),
        serde_json::json!({"user_uuid": uid}),
    )
    .await;
    assert!(
        s == StatusCode::CREATED || s == StatusCode::OK,
        "assign member: {b}"
    );

    let (s, b) = get_json(&token, &format!("/api/v1/groups/{gid}")).await;
    assert_eq!(s, StatusCode::OK, "get group: {b}");
    let body = b.to_string();
    assert!(body.contains(&uid), "group must list member {uid}: {b}");
}

// (2) domains bootstrap/status
#[tokio::test]
async fn domains_bootstrap_and_status() {
    // public status (no auth)
    let app = pbx_api::test_app();
    let res = app
        .oneshot(
            Request::get("/api/v1/domains/bootstrap/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 16)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        v.get("needs_setup").is_some() || v.get("has_domains").is_some(),
        "status shape: {v}"
    );

    let token = login_token().await;
    let (s, b) = get_json(&token, "/api/v1/domains").await;
    assert_eq!(s, StatusCode::OK, "list domains: {b}");
    assert!(
        b.get("data").is_some() || b.get("domains").is_some() || b.as_array().is_some(),
        "domains envelope: {b}"
    );
}

// (3) permissions list
#[tokio::test]
async fn permissions_list() {
    let token = login_token().await;
    let (s, b) = get_json(&token, "/api/v1/permissions").await;
    assert_eq!(s, StatusCode::OK, "list permissions: {b}");
    let data = b
        .get("data")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();
    assert!(!data.is_empty(), "permissions must be non-empty: {b}");
    assert!(b.get("total").and_then(|t| t.as_u64()).unwrap_or(0) >= 1);
}

// (4) contacts CRUD
#[tokio::test]
async fn contacts_crud() {
    let token = login_token().await;
    let (s, b) = post_json(
        &token,
        "/api/v1/contacts",
        serde_json::json!({"name": "Alice", "number": "1001"}),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create contact: {b}");
    let cid = b
        .get("contact_uuid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    assert!(!cid.is_empty(), "contact_uuid missing: {b}");

    let (s, b) = get_json(&token, "/api/v1/contacts").await;
    assert_eq!(s, StatusCode::OK, "list contacts: {b}");
    assert!(
        b.get("data").and_then(|d| d.as_array()).is_some(),
        "envelope: {b}"
    );

    let (s, b) = get_json(&token, &format!("/api/v1/contacts/{cid}")).await;
    assert_eq!(s, StatusCode::OK, "get contact: {b}");
    assert!(b.to_string().contains("Alice"), "contact body: {b}");
}

// (5) devices CRUD + provision render (yealink)
#[tokio::test]
async fn devices_crud_and_provision_render() {
    let token = login_token().await;
    let mac = "00:11:22:33:44:55";
    let (s, b) = post_json(
        &token,
        "/api/v1/devices",
        serde_json::json!({"mac": mac, "vendor": "yealink", "extension": "1001", "domain": "example.com"}),
    )
    .await;
    assert!(
        s == StatusCode::CREATED || s == StatusCode::OK || s == StatusCode::CONFLICT,
        "create device: {b}"
    );

    let (s, b) = get_json(&token, "/api/v1/devices").await;
    assert_eq!(s, StatusCode::OK, "list devices: {b}");
    assert!(
        b.get("data").and_then(|d| d.as_array()).is_some(),
        "envelope: {b}"
    );

    // public provision fetch
    let app = pbx_api::test_app();
    let res = app
        .oneshot(
            Request::get(format!("/provision/{mac}.cfg"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "provision status");
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 64)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();
    assert!(
        text.contains(mac) || text.contains("00-11-22"),
        "provision must contain MAC: {text}"
    );
    assert!(
        text.to_lowercase().contains("example.com") || text.to_lowercase().contains("domain"),
        "provision must contain domain: {text}"
    );
    assert!(
        text.to_lowercase().contains("yealink") || text.contains("account.1"),
        "yealink render expected: {text}"
    );
}

// (6) email_queue submit
#[tokio::test]
async fn email_queue_submit() {
    let token = login_token().await;
    let (s, b) = post_json(
        &token,
        "/api/v1/email_queue",
        serde_json::json!({"email_from": "a@x.y", "email_to": "b@x.y", "email_subject": "hi"}),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "submit email: {b}");
    assert!(
        b.get("email_queue_uuid").is_some() || b.get("id").is_some(),
        "queue id missing: {b}"
    );

    let (s, b) = get_json(&token, "/api/v1/email_queue").await;
    assert_eq!(s, StatusCode::OK, "list queue: {b}");
    assert!(
        b.get("data").and_then(|d| d.as_array()).is_some(),
        "envelope: {b}"
    );
}

// RED: system/info carries version (crate versions + uptime)
#[tokio::test]
async fn system_info_has_version() {
    let token = login_token().await;
    let (s, b) = get_json(&token, "/api/v1/system/info").await;
    assert_eq!(s, StatusCode::OK, "system info: {b}");
    assert!(
        b.get("version").and_then(|v| v.as_str()).is_some(),
        "version: {b}"
    );
}

// RED: system/status is live (freeswitch + system keys, not static stub)
#[tokio::test]
async fn system_status_is_live() {
    let token = login_token().await;
    let (s, b) = get_json(&token, "/api/v1/system/status").await;
    assert_eq!(s, StatusCode::OK, "system status: {b}");
    assert!(b.get("freeswitch").is_some(), "freeswitch key: {b}");
    assert!(b.get("system").is_some(), "system key: {b}");
}

// RED: freeswitch status + logs endpoints exist (RealEs->mock fallback)
#[tokio::test]
async fn freeswitch_status_and_logs_exist() {
    let token = login_token().await;
    let (s, b) = get_json(&token, "/api/v1/freeswitch/status").await;
    assert_eq!(s, StatusCode::OK, "fs status: {b}");
    assert!(
        b.get("connected").and_then(|c| c.as_bool()).is_some(),
        "connected: {b}"
    );
    let (s, b) = get_json(&token, "/api/v1/logs").await;
    assert_eq!(s, StatusCode::OK, "logs: {b}");
    let (s, b) = get_json(&token, "/api/v1/logs/freeswitch").await;
    assert_eq!(s, StatusCode::OK, "fs logs: {b}");
    assert!(b.get("fs_status").is_some(), "fs_status: {b}");
}

// Contract: load_avg must be a 3-element [1m,5m,15m] array (frontend System.tsx does .map).
// Never a bare number, never null-when-possible (fallback [0,0,0]).
#[tokio::test]
async fn load_avg_is_triple_array() {
    let token = login_token().await;
    for path in ["/api/v1/system/metrics", "/api/v1/system/info"] {
        let (s, b) = get_json(&token, path).await;
        assert_eq!(s, StatusCode::OK, "{path}: {b}");
        let arr = b
            .get("load_avg")
            .and_then(|v| v.as_array())
            .unwrap_or_else(|| panic!("{path} load_avg must be array, got: {b}"));
        assert_eq!(arr.len(), 3, "{path} load_avg len 3: {b}");
        for (i, v) in arr.iter().enumerate() {
            assert!(v.is_number(), "{path} load_avg[{i}] must be number: {b}");
        }
    }
}

// ---- T7 monitoring honesty ----

async fn get_public(path: &str) -> (StatusCode, serde_json::Value, String) {
    let app = pbx_api::test_app();
    let res = app
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let ctype = res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 256)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    (status, json, ctype)
}

// (T7.1) /api/v1/readyz mirrors DB+FS truth: status matches `ready`, and
// /health liveness semantics are unchanged (always 200).
#[tokio::test]
async fn readyz_is_honest_and_health_unchanged() {
    let (s, b, _) = get_public("/api/v1/readyz").await;
    let ready = b
        .get("ready")
        .and_then(|v| v.as_bool())
        .expect("ready bool");
    assert_eq!(
        s,
        if ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        "status must match ready flag: {b}"
    );
    assert_eq!(
        b.get("db")
            .and_then(|d| d.get("ok"))
            .and_then(|v| v.as_bool()),
        Some(true),
        "test DB must be ok: {b}"
    );
    assert!(
        b.get("freeswitch")
            .and_then(|f| f.get("connected"))
            .is_some(),
        "fs probe shape: {b}"
    );
    // /health untouched: always 200 even with FS down.
    let (s, b, _) = get_public("/health").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b.get("status").and_then(|v| v.as_str()), Some("ok"));
}

// (T7.2) /metrics exposes every T7 gauge/counter as Prometheus text.
#[tokio::test]
async fn metrics_exposes_t7_series() {
    let (s, _, ctype) = get_public("/metrics").await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        ctype.contains("text/plain"),
        "prometheus content type: {ctype}"
    );
    // Re-fetch raw text (get_public parses JSON; metrics is text).
    let app = pbx_api::test_app();
    let res = app
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 256)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&bytes).to_string();
    for series in [
        "pbx_fs_connected",
        "pbx_db_connected",
        "pbx_registrations",
        "pbx_channels",
        "pbx_cdr_lag_secs",
        "pbx_http_5xx_total",
        "pbx_login_rejected_total",
        "process_uptime_secs",
    ] {
        assert!(body.contains(series), "missing series {series}:\n{body}");
    }
}

// (T7.4) /api/v1/cdr/lag reflects a fresh ingest (lag small, imports_15m>=1).
#[tokio::test]
async fn cdr_lag_reports_fresh_ingest() {
    let token = login_token().await;
    let (s, b) = post_json(
        &token,
        "/api/v1/cdr",
        serde_json::json!({
            "caller_id_number": "1001",
            "destination_number": "1002",
            "hangup_cause": "NORMAL_CLEARING",
            "billsec": 5,
            "duration": 8,
            "direction": "inbound",
        }),
    )
    .await;
    assert!(
        s == StatusCode::CREATED || s == StatusCode::OK,
        "cdr create: {b}"
    );
    let (s, b) = get_json(&token, "/api/v1/cdr/lag").await;
    assert_eq!(s, StatusCode::OK, "cdr lag: {b}");
    assert!(
        b.get("total").and_then(|v| v.as_u64()).unwrap_or(0) >= 1,
        "total: {b}"
    );
    assert!(
        b.get("lag_secs").and_then(|v| v.as_i64()).is_some(),
        "lag_secs present: {b}"
    );
    assert!(
        b.get("imports_15m").and_then(|v| v.as_u64()).unwrap_or(0) >= 1,
        "imports_15m: {b}"
    );
    assert!(
        b.get("malformed_share").and_then(|v| v.as_f64()).is_some(),
        "malformed_share: {b}"
    );
    assert!(
        b.get("timestamp_source").and_then(|v| v.as_str()).is_some(),
        "timestamp_source: {b}"
    );
}

// (T7.5) /api/v1/auth/failures counts recorded rejections by user+IP.
#[tokio::test]
async fn auth_failures_counts_recorded_rejections() {
    let user = format!("t7sys{}", &uuid::Uuid::now_v7().to_string()[..8]);
    pbx_api::metrics::record_login_rejection(&user, "9.9.9.9");
    pbx_api::metrics::record_login_rejection(&user, "9.9.9.9");
    let token = login_token().await;
    let (s, b) = get_json(&token, "/api/v1/auth/failures").await;
    assert_eq!(s, StatusCode::OK, "auth failures: {b}");
    assert!(
        b.get("window_5m").and_then(|v| v.as_u64()).unwrap_or(0) >= 2,
        "window_5m: {b}"
    );
    assert!(
        b.get("by_username_1h")
            .and_then(|v| v.get(&user))
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            >= 2,
        "by user: {b}"
    );
    assert!(
        b.get("by_ip_1h")
            .and_then(|v| v.get("9.9.9.9"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            >= 2,
        "by ip: {b}"
    );
    assert!(
        b.get("note")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .contains("restart"),
        "restart note: {b}"
    );
}

// (T7.6) /api/v1/gateways/status lists gateways with honest reg state.
#[tokio::test]
async fn gateways_status_lists_with_unknown_when_fs_down() {
    let token = login_token().await;
    let gw = format!("t7gw{}", uuid::Uuid::now_v7().to_string()[..8].to_owned());
    let (s, b) = post_json(
        &token,
        "/api/v1/gateways",
        serde_json::json!({"gateway": gw}),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create gateway: {b}");
    let (s, b) = get_json(&token, "/api/v1/gateways/status").await;
    assert_eq!(s, StatusCode::OK, "gateways status: {b}");
    assert!(
        b.get("data").and_then(|d| d.as_array()).is_some(),
        "data array: {b}"
    );
    assert!(
        b.get("connected").and_then(|v| v.as_bool()).is_some(),
        "connected flag: {b}"
    );
    let found = b["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g.get("gateway").and_then(|v| v.as_str()) == Some(gw.as_str()));
    assert!(found, "created gateway present: {b}");
    for g in b["data"].as_array().unwrap() {
        assert!(
            g.get("reg_state").and_then(|v| v.as_str()).is_some(),
            "reg_state: {g}"
        );
    }
}

// (T7.3) live paths stay backward-compatible and labeled; ?mock=1 is mock-only.
#[tokio::test]
async fn live_paths_are_labeled_and_mock_gated() {
    let token = login_token().await;
    let (s, b) = get_json(&token, "/api/v1/registrations?mock=1").await;
    assert_eq!(s, StatusCode::OK, "registrations mock: {b}");
    assert_eq!(b.get("source").and_then(|v| v.as_str()), Some("mock"));
    assert!(b.get("by_profile").is_some(), "by_profile: {b}");
    assert!(
        b.get("stale").and_then(|v| v.as_bool()).is_some(),
        "stale flag: {b}"
    );

    let (s, b) = post_json(
        &token,
        "/api/v1/click_to_call",
        serde_json::json!({"extension": "1001", "number": "1002"}),
    )
    .await;
    assert!(
        s == StatusCode::CREATED || s == StatusCode::OK,
        "originate: {b}"
    );
    let call_id = b
        .get("call_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    assert!(!call_id.is_empty(), "call_id: {b}");
    let (s, b) = get_json(&token, "/api/v1/active_calls").await;
    assert_eq!(s, StatusCode::OK, "active_calls: {b}");
    assert!(
        b.get("connected").and_then(|v| v.as_bool()).is_some(),
        "connected: {b}"
    );
    assert!(
        b.get("source").and_then(|v| v.as_str()).is_some(),
        "source: {b}"
    );
    assert!(
        b.get("oldest_leg_age_secs").is_some(),
        "oldest leg age: {b}"
    );
    assert!(
        b.to_string().contains(&call_id),
        "must contain originated leg: {b}"
    );
}

// (T7.8b) DB-down honesty: counts paths 503 {detail}, never silent 0.
// In-process by dropping the `cdr` + `extensions` tables in THIS test
// process only, then restoring via idempotent `create_schema` (and
// re-asserting 200s after restore). #[ignore]: runs ALONE —
//   cargo test -p pbx-api --test system_test db_down_counts_503 \
//     -- --exact --nocapture
// (a dropped table would break parallel suites sharing the pool, and the
// shared pool cannot be pointed at a dead DB per-test: `conn()` inits
// once per process). sqlite-only: `DROP TABLE` is the portable breaker;
// on postgres the FK graph needs CASCADE.
#[tokio::test]
#[ignore]
async fn db_down_counts_503() {
    use sea_orm::ConnectionTrait;
    if std::env::var("DATABASE_URL")
        .map(|u| u.contains("postgres"))
        .unwrap_or(false)
    {
        panic!("db_down_counts_503 is sqlite-only; use the manual PG-down probe in docs/ops.md");
    }
    let token = login_token().await;
    let db = pbx_api::routing_db::conn().await;

    async fn metric_5xx() -> u64 {
        let app = pbx_api::test_app();
        let res = app
            .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(res.into_body(), 1024 * 256)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&bytes).to_string();
        body.lines()
            .find(|l| l.starts_with("pbx_http_5xx_total "))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }
    let five_xx_before = metric_5xx().await;

    for t in ["cdr", "extensions"] {
        db.execute_unprepared(&format!("DROP TABLE IF EXISTS {t}"))
            .await
            .expect("drop table");
    }
    for path in [
        "/api/v1/cdr/stats",
        "/api/v1/system/metrics",
        "/api/v1/analytics/system_counts",
    ] {
        let (s, b) = get_json(&token, path).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{path}: {b}");
        assert!(
            b.get("detail").and_then(|v| v.as_str()).is_some(),
            "{path} must carry {{detail}}: {b}"
        );
    }
    // Owned 503s feed the series (lower-bound coverage, see metrics.rs).
    let five_xx_after = metric_5xx().await;
    assert!(
        five_xx_after >= five_xx_before + 3,
        "5xx counter must grow by the 3 forced 503s: {five_xx_before} -> {five_xx_after}"
    );

    // Restore + prove the paths go 200 again (no residue for later runs).
    pbx_db::create_schema(db).await.expect("restore schema");
    for path in [
        "/api/v1/cdr/stats",
        "/api/v1/system/metrics",
        "/api/v1/analytics/system_counts",
    ] {
        let (s, b) = get_json(&token, path).await;
        assert_eq!(s, StatusCode::OK, "{path} after restore: {b}");
    }
}
// (T7.8) counts are live, not silent zeros: a created extension shows up.
#[tokio::test]
async fn system_counts_reflect_created_rows() {
    let token = login_token().await;
    let digits: String = uuid::Uuid::now_v7()
        .to_string()
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    let ext = format!("77{:0<6}", &digits[..digits.len().min(6)]);
    let (s, b) = post_json(
        &token,
        "/api/v1/extensions",
        serde_json::json!({"extension": ext, "password": "pw123456"}),
    )
    .await;
    assert!(
        s == StatusCode::CREATED || s == StatusCode::OK || s == StatusCode::CONFLICT,
        "create ext: {b}"
    );
    let (s, b) = get_json(&token, "/api/v1/system/metrics").await;
    assert_eq!(s, StatusCode::OK, "system metrics: {b}");
    assert!(
        b.get("tables")
            .and_then(|t| t.get("extensions"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            >= 1,
        "live count: {b}"
    );
    let (s, b) = get_json(&token, "/api/v1/analytics/system_counts").await;
    assert_eq!(s, StatusCode::OK, "system_counts: {b}");
    assert!(
        b.get("extensions").and_then(|v| v.as_u64()).unwrap_or(0) >= 1,
        "live count: {b}"
    );
}
