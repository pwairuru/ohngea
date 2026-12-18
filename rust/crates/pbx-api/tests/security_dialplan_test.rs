//! Security + parity regression tests:
//! - cross-tenant dialplan_uuid hijack rejection (create + patch)
//! - call center live join/leave endpoints
//! - PATCH /software/{id} + PATCH /call_recordings/{id}

use std::sync::atomic::{AtomicU32, Ordering};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use tower::ServiceExt;

static NEXT_EXT: AtomicU32 = AtomicU32::new(1000);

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

fn token(domain: &str, perms: &[&str]) -> String {
    pbx_core::auth::encode_claims(
        &format!("tester-{domain}"),
        domain,
        "tester",
        &perms.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
    )
}

fn auth(req: Request<Body>, token: &str) -> Request<Body> {
    let (mut parts, body) = req.into_parts();
    parts
        .headers
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    Request::from_parts(parts, body)
}

async fn call(
    app: axum::Router,
    token: &str,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let b = body.map(|v| v.to_string()).unwrap_or_default();
    let req = match method {
        "POST" => Request::post(path),
        "PATCH" => Request::patch(path),
        "DELETE" => Request::delete(path),
        _ => Request::get(path),
    };
    let res = app
        .oneshot(auth(
            req.header("content-type", "application/json")
                .body(Body::from(b))
                .unwrap(),
            token,
        ))
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 256)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

fn uniq(prefix: &str) -> String {
    format!("{}_{}", prefix, uuid::Uuid::now_v7().simple())
}

async fn ensure_tenant(domain: &str) {
    let ext = format!("7{:04}", NEXT_EXT.fetch_add(1, Ordering::Relaxed) % 10000);
    let t = token(domain, &["extension_add"]);
    let (s, v) = call(
        pbx_api::test_app(),
        &t,
        "POST",
        "/api/v1/extensions",
        Some(serde_json::json!({"extension": ext, "password": "pw123456"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "bootstrap tenant {domain}: {v}");
}

async fn dialplan_snapshot(
    dp_id: &str,
) -> (
    Option<pbx_db::entities::dialplans::Model>,
    Vec<pbx_db::entities::dialplan_details::Model>,
) {
    let db = pbx_api::routing_db::conn().await;
    let id: uuid::Uuid = dp_id.parse().expect("dialplan uuid");
    let row = pbx_db::entities::dialplans::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("dialplan lookup");
    let details = pbx_db::entities::dialplan_details::Entity::find()
        .filter(pbx_db::entities::dialplan_details::Column::DialplanUuid.eq(id))
        .order_by(
            pbx_db::entities::dialplan_details::Column::Order,
            sea_orm::Order::Asc,
        )
        .all(db)
        .await
        .expect("details lookup");
    (row, details)
}

#[tokio::test]
async fn tenant_cannot_hijack_foreign_dialplan_uuid() {
    let domain_a = format!("sec-dp-a-{}", uuid::Uuid::now_v7().simple());
    let domain_b = format!("sec-dp-b-{}", uuid::Uuid::now_v7().simple());
    ensure_tenant(&domain_a).await;
    ensure_tenant(&domain_b).await;
    let perms = [
        "ring_group_add",
        "ring_group_view",
        "ring_group_edit",
        "destination_add",
        "destination_view",
        "destination_edit",
        "destination_domain",
    ];
    let a = token(&domain_a, &perms);
    let b = token(&domain_b, &perms);

    let ext_a = format!("8{:04}", NEXT_EXT.fetch_add(1, Ordering::Relaxed) % 10000);
    let (s, rg) = call(
        pbx_api::test_app(),
        &a,
        "POST",
        "/api/v1/ring_groups",
        Some(serde_json::json!({"name": uniq("sec-rg"), "extension": ext_a})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "A create ring group: {rg}");
    let rg_id = rg["ring_group_uuid"].as_str().unwrap().to_string();
    let (s, rg_get) = call(
        pbx_api::test_app(),
        &a,
        "GET",
        &format!("/api/v1/ring_groups/{rg_id}"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "A get ring group: {rg_get}");
    let dp_id = rg_get["dialplan_uuid"].as_str().unwrap().to_string();
    assert!(!dp_id.is_empty(), "ring group has dialplan: {rg_get}");
    let (before_row, before_details) = dialplan_snapshot(&dp_id).await;
    assert!(before_row.is_some(), "dialplan row exists");
    assert!(!before_details.is_empty(), "dialplan details exist");

    // B tries to create a destination pointing at A's dialplan UUID.
    let (s, body) = call(
        pbx_api::test_app(),
        &b,
        "POST",
        "/api/v1/destinations",
        Some(serde_json::json!({
            "destination_number": format!("91{}", NEXT_EXT.fetch_add(1, Ordering::Relaxed) % 10000),
            "destination_app": "transfer",
            "destination_data": "999 XML public",
            "dialplan_uuid": dp_id,
        })),
    )
    .await;
    assert!(
        matches!(
            s,
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY
        ),
        "B create destination with A dialplan must fail, got {s}: {body}"
    );
    let (after_row, after_details) = dialplan_snapshot(&dp_id).await;
    assert_eq!(before_row, after_row, "A dialplan row must be unchanged");
    assert_eq!(
        before_details, after_details,
        "A dialplan details must be unchanged after B create"
    );

    // B tries to create a ring group with A's dialplan UUID too.
    let (s, body) = call(
        pbx_api::test_app(),
        &b,
        "POST",
        "/api/v1/ring_groups",
        Some(serde_json::json!({
            "name": uniq("sec-rg-b"),
            "extension": format!("8{:04}", NEXT_EXT.fetch_add(1, Ordering::Relaxed) % 10000),
            "dialplan_uuid": dp_id,
        })),
    )
    .await;
    assert!(
        matches!(
            s,
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY
        ),
        "B create ring group with A dialplan must fail, got {s}: {body}"
    );

    // B owns a destination with its own dialplan, then tries to PATCH it to
    // point at A's dialplan UUID.
    let (s, dest) = call(
        pbx_api::test_app(),
        &b,
        "POST",
        "/api/v1/destinations",
        Some(serde_json::json!({
            "destination_number": format!("92{}", NEXT_EXT.fetch_add(1, Ordering::Relaxed) % 10000),
            "destination_app": "transfer",
            "destination_data": "999 XML public",
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "B create destination: {dest}");
    let dest_id = dest["destination_uuid"].as_str().unwrap().to_string();
    let b_dp = dest["dialplan_uuid"].as_str().unwrap_or("").to_string();
    let (s, body) = call(
        pbx_api::test_app(),
        &b,
        "PATCH",
        &format!("/api/v1/destinations/{dest_id}"),
        Some(serde_json::json!({
            "dialplan_uuid": dp_id,
            "destination_number": format!("93{}", NEXT_EXT.fetch_add(1, Ordering::Relaxed) % 10000),
        })),
    )
    .await;
    assert!(
        matches!(
            s,
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY
        ),
        "B patch destination with A dialplan must fail, got {s}: {body}"
    );
    let (after_row, after_details) = dialplan_snapshot(&dp_id).await;
    assert_eq!(
        before_row, after_row,
        "A dialplan row unchanged after B patch"
    );
    assert_eq!(
        before_details, after_details,
        "A dialplan details unchanged after B patch"
    );
    let (s, dest_after) = call(
        pbx_api::test_app(),
        &b,
        "GET",
        &format!("/api/v1/destinations/{dest_id}"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "B get destination: {dest_after}");
    assert_ne!(
        dest_after["dialplan_uuid"].as_str().unwrap_or(""),
        dp_id,
        "B destination must not be re-pointed at A dialplan"
    );
    assert_eq!(
        dest_after["dialplan_uuid"].as_str().unwrap_or(""),
        b_dp,
        "B destination keeps its own dialplan"
    );
}

#[tokio::test]
async fn call_center_join_leave_endpoints() {
    let admin = login_token().await;
    let qname = uniq("sec-cc-q");
    let (s, q) = call(
        pbx_api::test_app(),
        &admin,
        "POST",
        "/api/v1/call_centers",
        Some(serde_json::json!({
            "queue_name": qname,
            "queue_extension": format!("62{:02}", NEXT_EXT.fetch_add(1, Ordering::Relaxed) % 100),
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create queue: {q}");
    let qid = q["call_center_queue_uuid"].as_str().unwrap().to_string();

    let (s, a) = call(
        pbx_api::test_app(),
        &admin,
        "POST",
        &format!("/api/v1/call_centers/{qid}/agents"),
        Some(serde_json::json!({"agent_name": "alice", "agent_contact": "1001"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create agent: {a}");

    // join
    let (s, j) = call(
        pbx_api::test_app(),
        &admin,
        "POST",
        &format!("/api/v1/call_centers/{qid}/join"),
        Some(serde_json::json!({"agent_name": "alice"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "join: {j}");
    assert_eq!(j["status"], "joined");
    assert_eq!(j["queue_id"], qid);
    assert_eq!(j["agent_name"], "alice");

    // leave
    let (s, l) = call(
        pbx_api::test_app(),
        &admin,
        "POST",
        &format!("/api/v1/call_centers/{qid}/leave"),
        Some(serde_json::json!({"agent_name": "alice"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "leave: {l}");
    assert_eq!(l["status"], "left");
    assert_eq!(l["queue_id"], qid);
    assert_eq!(l["agent_name"], "alice");

    // status persisted in DB/read API
    let (s, agents) = call(
        pbx_api::test_app(),
        &admin,
        "GET",
        &format!("/api/v1/call_centers/{qid}/agents"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "list agents: {agents}");
    let rows = agents["data"].as_array().cloned().unwrap_or_default();
    let alice = rows
        .iter()
        .find(|r| r["agent_name"].as_str() == Some("alice"))
        .expect("alice agent row");
    assert_eq!(alice["agent_status"], "logged_out");

    // unknown queue / unknown agent
    let missing_q = uuid::Uuid::now_v7().to_string();
    let (s, _) = call(
        pbx_api::test_app(),
        &admin,
        "POST",
        &format!("/api/v1/call_centers/{missing_q}/leave"),
        Some(serde_json::json!({"agent_name": "alice"})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "leave unknown queue");
    let (s, _) = call(
        pbx_api::test_app(),
        &admin,
        "POST",
        &format!("/api/v1/call_centers/{qid}/leave"),
        Some(serde_json::json!({"agent_name": "nobody"})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "leave unknown agent");
    let (s, _) = call(
        pbx_api::test_app(),
        &admin,
        "POST",
        &format!("/api/v1/call_centers/{missing_q}/join"),
        Some(serde_json::json!({"agent_name": "alice"})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "join unknown queue");
    let (s, _) = call(
        pbx_api::test_app(),
        &admin,
        "POST",
        &format!("/api/v1/call_centers/{qid}/join"),
        Some(serde_json::json!({"agent_name": "nobody"})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "join unknown agent");

    // newline/control injection rejected before DB/ESL
    let (s, _) = call(
        pbx_api::test_app(),
        &admin,
        "POST",
        &format!("/api/v1/call_centers/{qid}/join"),
        Some(serde_json::json!({"agent_name": "alice\napi quit"})),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "join injection rejected"
    );

    // missing permission -> 403 on join and leave
    let no_perm = token("default", &["call_center_view"]);
    let (s, _) = call(
        pbx_api::test_app(),
        &no_perm,
        "POST",
        &format!("/api/v1/call_centers/{qid}/join"),
        Some(serde_json::json!({"agent_name": "alice"})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "join missing perm");
    let (s, _) = call(
        pbx_api::test_app(),
        &no_perm,
        "POST",
        &format!("/api/v1/call_centers/{qid}/leave"),
        Some(serde_json::json!({"agent_name": "alice"})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "leave missing perm");
}

#[tokio::test]
async fn software_and_call_recordings_patch() {
    let admin = login_token().await;

    // software PATCH
    let (s, sw) = call(
        pbx_api::test_app(),
        &admin,
        "POST",
        "/api/v1/software",
        Some(serde_json::json!({"software_name": uniq("sw"), "software_version": "1.0"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "software create: {sw}");
    let sw_id = sw["software_uuid"].as_str().unwrap().to_string();
    let (s, swp) = call(
        pbx_api::test_app(),
        &admin,
        "PATCH",
        &format!("/api/v1/software/{sw_id}"),
        Some(serde_json::json!({
            "software_name": "renamed",
            "software_url": "https://example.test/sw",
            "software_version": "2.0",
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "software patch: {swp}");
    assert_eq!(swp["software_name"], "renamed");
    assert_eq!(swp["software_url"], "https://example.test/sw");
    assert_eq!(swp["software_version"], "2.0");
    let (s, _) = call(
        pbx_api::test_app(),
        &admin,
        "PATCH",
        &format!("/api/v1/software/{}", uuid::Uuid::now_v7()),
        Some(serde_json::json!({"software_name": "x"})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "software patch missing");
    let no_sw_edit = token("default", &["software_view"]);
    let (s, _) = call(
        pbx_api::test_app(),
        &no_sw_edit,
        "PATCH",
        &format!("/api/v1/software/{sw_id}"),
        Some(serde_json::json!({"software_name": "x"})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "software patch missing perm");
    let (s, _) = call(
        pbx_api::test_app(),
        &admin,
        "PATCH",
        &format!("/api/v1/software/{sw_id}"),
        Some(serde_json::json!({"software_name": 123})),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "software patch bad body"
    );

    // call_recordings PATCH
    let (s, rec) = call(
        pbx_api::test_app(),
        &admin,
        "POST",
        "/api/v1/call_recordings",
        Some(serde_json::json!({
            "cdr_uuid": uniq("cdr"),
            "recording_path": "/old.wav",
            "recording_name": "old",
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "rec create: {rec}");
    let rec_id = rec["call_recording_uuid"].as_str().unwrap().to_string();
    let cdr_new = uniq("cdr2");
    let (s, recp) = call(
        pbx_api::test_app(),
        &admin,
        "PATCH",
        &format!("/api/v1/call_recordings/{rec_id}"),
        Some(serde_json::json!({
            "cdr_uuid": cdr_new,
            "recording_path": "/new.wav",
            "recording_name": "new",
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "rec patch: {recp}");
    assert_eq!(recp["cdr_uuid"], cdr_new);
    assert_eq!(recp["recording_path"], "/new.wav");
    assert_eq!(recp["recording_name"], "new");
    let (s, _) = call(
        pbx_api::test_app(),
        &admin,
        "PATCH",
        &format!("/api/v1/call_recordings/{}", uuid::Uuid::now_v7()),
        Some(serde_json::json!({"recording_path": "/x.wav"})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "rec patch missing");
    let no_rec_edit = token("default", &["recording_view"]);
    let (s, _) = call(
        pbx_api::test_app(),
        &no_rec_edit,
        "PATCH",
        &format!("/api/v1/call_recordings/{rec_id}"),
        Some(serde_json::json!({"recording_path": "/x.wav"})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "rec patch missing perm");
    let (s, _) = call(
        pbx_api::test_app(),
        &admin,
        "PATCH",
        &format!("/api/v1/call_recordings/{rec_id}"),
        Some(serde_json::json!([])),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "rec patch bad body");
}
