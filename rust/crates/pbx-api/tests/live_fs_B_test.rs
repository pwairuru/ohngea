//! Live B-core suite: extensions, dialplans, sofia gateways, vars, CDR.
//!
//! Per-feature DB -> xml_curl XML -> ESL proof against a REAL FreeSWITCH.
//! Isolated domain `live-b.local`, per-fn DELETE cleanup; never prod.
//!
//! Run: `FS_ESL_HOST=127.0.0.1 FS_ESL_PORT=8022 cargo test -p pbx-api
//! --test live_fs_B_test -- --ignored --nocapture`
//! (or `bash rust/tests/live_fs_B.sh` from the repo root).
//! Requires: live stack (`rust/live-compose.yml`) with ESL reachable.
//! Fails loudly when FS is absent (no silent mock pass).
//!
//! Follow-ups ADD `ivr_B`, `ring_group_B`, `time_condition_B`,
//! `call_center_B`, `conference_B`, `voicemail_dir_B`, `moh_B`, `acl_B`,
//! `call_flow_B`, `destination_B` fns here — keep the helpers below
//! generic and this file easy to extend.

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use tower::ServiceExt;

/// Isolated B-suite domain. Every B fn seeds under this tenant and
/// deletes what it seeded; the per-process test DB is discarded anyway.
const LIVE_DOMAIN: &str = "live-b.local";

fn b64_encode(raw: &str) -> String {
    const ALPH: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b = raw.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        let b0 = b[i] as u32;
        let b1 = if i + 1 < b.len() { b[i + 1] as u32 } else { 0 };
        let b2 = if i + 2 < b.len() { b[i + 2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPH[((n >> 18) & 63) as usize] as char);
        out.push(ALPH[((n >> 12) & 63) as usize] as char);
        out.push(if i + 1 < b.len() {
            ALPH[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if i + 2 < b.len() {
            ALPH[(n & 63) as usize] as char
        } else {
            '='
        });
        i += 3;
    }
    out
}

/// Basic `FS_XML_USER:FS_XML_PASSWORD` (what mod_xml_curl / mod_xml_cdr
/// send; defaults match the stock FS conf).
fn basic_header() -> String {
    let user = std::env::var("FS_XML_USER").unwrap_or_else(|_| "freeswitch".to_owned());
    let pass = std::env::var("FS_XML_PASSWORD").unwrap_or_else(|_| "ClueCon".to_owned());
    format!("Basic {}", b64_encode(&format!("{user}:{pass}")))
}

/// Loud-fail gate: real ESL `status` must look like a live FS reply.
/// `try_api` returns `None` when FS is down — never a mock fallback here.
fn require_live_esl() -> pbx_fs::esl::RealEs {
    let esl = pbx_fs::esl::RealEs::from_env();
    let status = esl.try_api("status");
    assert!(
        status.is_some(),
        "live FS required: ESL {}:{} unreachable (start `docker compose -f rust/live-compose.yml up -d`)",
        esl.host,
        esl.port
    );
    let body = pbx_fs::esl::strip_esl_body(status.as_deref().unwrap_or(""));
    assert!(
        pbx_fs::esl::is_connected_body(body),
        "ESL answered but not a live FS status: {body:?}"
    );
    esl
}

async fn login_token() -> String {
    let res = pbx_api::test_app()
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

fn bearer(req: Request<Body>, token: &str) -> Request<Body> {
    let (mut parts, body) = req.into_parts();
    parts
        .headers
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    Request::from_parts(parts, body)
}

async fn post_json(
    token: &str,
    path: &str,
    payload: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let res = pbx_api::test_app()
        .oneshot(bearer(
            Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
            token,
        ))
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 64)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, v)
}

async fn delete_bearer(token: &str, path: &str) -> StatusCode {
    let res = pbx_api::test_app()
        .oneshot(bearer(
            Request::delete(path).body(Body::empty()).unwrap(),
            token,
        ))
        .await
        .unwrap();
    res.status()
}

/// Bearer xml_curl fetch (dialplan / configuration sections).
async fn get_xml_bearer(token: &str, path: &str) -> (StatusCode, String) {
    let res = pbx_api::test_app()
        .oneshot(bearer(
            Request::get(path).body(Body::empty()).unwrap(),
            token,
        ))
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 256)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

/// Basic-auth xml_curl fetch (directory REGISTER path, CDR import leg).
async fn get_xml_basic(path: &str) -> (StatusCode, String) {
    let res = pbx_api::test_app()
        .oneshot(
            Request::get(path)
                .header(
                    "authorization",
                    basic_header().parse::<axum::http::HeaderValue>().unwrap(),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 256)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

/// ext_B: seed `9001` (dial_string labels it `live-b.local`) -> Basic
/// directory fetch `9001@live-b.local` contains `<user id="9001"` +
/// `extension_uuid`; `reloadxml` applied on live FS. Cleanup: DELETE ext.
///
/// NOTE: the row lives under the caller tenant on purpose — extension
/// CRUD scopes strictly to the caller tenant (even superadmin), and the
/// stub login mints a static domain-"default" access token, so a row
/// under a separate `domains` row could not be DELETEd via the API.
/// The `dial_string` label routes `single_user_document` (compat shim)
/// while keeping same-tenant cleanup working. Isolation: per-process
/// test DB + unique `9001` + DELETE.
#[allow(non_snake_case)]
async fn ext_B(token: &str, esl: &pbx_fs::esl::RealEs) {
    let t0 = std::time::Instant::now();
    let (s, b) = post_json(
        token,
        "/api/v1/extensions",
        serde_json::json!({"extension":"9001","password":"1234","dial_string":LIVE_DOMAIN}),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "seed ext 9001: {b}");
    let ext_uuid = b["extension_uuid"].as_str().unwrap().to_string();
    eprintln!("[ext_B] seed ext: {:?}", t0.elapsed());

    let reloaded = esl.try_api("reloadxml").unwrap_or_default();
    assert!(
        reloaded.contains("+OK"),
        "live FS must accept reloadxml, got {reloaded:?}"
    );
    eprintln!("[ext_B] reloadxml: {:?}", t0.elapsed());

    let (s, xml) =
        get_xml_basic("/api/internal/freeswitch/xml?section=directory&key_value=9001@live-b.local")
            .await;
    assert_eq!(s, StatusCode::OK, "Basic directory fetch");
    assert!(
        xml.contains("<user id=\"9001\""),
        "directory must contain user 9001: {xml}"
    );
    assert!(
        xml.contains(&ext_uuid),
        "directory must carry extension_uuid: {xml}"
    );
    eprintln!("[ext_B] directory fetch: {:?}", t0.elapsed());

    let s = delete_bearer(token, &format!("/api/v1/extensions/{ext_uuid}")).await;
    assert!(
        s == StatusCode::NO_CONTENT || s == StatusCode::OK,
        "delete ext 9001: {s}"
    );
}

/// dialplan_B: seed a bridge dialplan -> Bearer dialplan XML contains
/// `bridge`. Cleanup: DELETE dialplan.
#[allow(non_snake_case)]
async fn dialplan_B(token: &str) {
    let t0 = std::time::Instant::now();
    let (s, b) = post_json(
        token,
        "/api/v1/dialplans",
        serde_json::json!({
            "name": "live-b-bridge-9001",
            "context": "default",
            "enabled": true,
            "dialplan_number": "9001",
            "dialplan_order": 100,
            "details": [
                {"tag": "condition", "type": "destination_number", "data": "^9001$", "order": 10, "group": 0},
                {"tag": "action", "type": "bridge", "data": "user/9001@live-b.local", "order": 20, "group": 0},
            ],
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "seed dialplan: {b}");
    let dp_uuid = b["dialplan_uuid"].as_str().unwrap().to_string();
    eprintln!("[dialplan_B] seed dialplan: {:?}", t0.elapsed());

    let (s, xml) = get_xml_bearer(
        token,
        "/api/internal/freeswitch/xml?section=dialplan&key_value=default",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "dialplan fetch");
    assert!(
        xml.contains("bridge"),
        "dialplan must contain a bridge action: {xml}"
    );

    let s = delete_bearer(token, &format!("/api/v1/dialplans/{dp_uuid}")).await;
    assert!(
        s == StatusCode::NO_CONTENT || s == StatusCode::OK,
        "delete dialplan: {s}"
    );
}

/// sofia_gateway_B: seed sip_profile + gateway -> `sofia.conf` contains
/// the profile and the uuid-lowercased gateway; live `sofia status`
/// shows RUNNING. Cleanup: DELETE gateway + profile.
#[allow(non_snake_case)]
async fn sofia_gateway_B(token: &str, esl: &pbx_fs::esl::RealEs) {
    let (s, b) = post_json(
        token,
        "/api/v1/sip_profiles",
        serde_json::json!({"name": "live-b-prof"}),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "seed sip profile: {b}");
    let prof_uuid = b["sip_profile_uuid"].as_str().unwrap().to_string();

    let (s, b) = post_json(
        token,
        "/api/v1/gateways",
        serde_json::json!({
            "gateway": "live-b-gw",
            "profile": "live-b-prof",
            "username": "live-b-user",
            "password": "live-b-pw",
            "proxy": "sip.live-b.local",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "seed gateway: {b}");
    let gw_uuid = b["gateway_uuid"].as_str().unwrap().to_string();

    let (s, xml) = get_xml_bearer(
        token,
        "/api/internal/freeswitch/xml?section=configuration&key_value=sofia.conf",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "sofia.conf fetch");
    assert!(
        xml.contains("<profile name=\"live-b-prof\">"),
        "sofia.conf must serve the profile: {xml}"
    );
    assert!(
        xml.contains(&format!("<gateway name=\"{}\">", gw_uuid.to_lowercase())),
        "sofia.conf must serve the gateway: {xml}"
    );

    let sofia = esl
        .try_api("sofia status")
        .expect("live FS must answer sofia status");
    let parsed = pbx_fs::esl::parse_sofia_status(&sofia);
    assert!(
        parsed.values().any(|st| st == "RUNNING"),
        "sofia profile RUNNING required, got {parsed:?} raw={sofia:.300}"
    );

    let s = delete_bearer(token, &format!("/api/v1/gateways/{gw_uuid}")).await;
    assert!(
        s == StatusCode::NO_CONTENT || s == StatusCode::OK,
        "delete gateway: {s}"
    );
    let s = delete_bearer(token, &format!("/api/v1/sip_profiles/{prof_uuid}")).await;
    assert!(
        s == StatusCode::NO_CONTENT || s == StatusCode::OK,
        "delete sip profile: {s}"
    );
}

/// vars_B: seed a var -> `vars.xml` round-trips it as
/// `<X-PRE-PROCESS cmd="set" data="name=value" />`.
/// Cleanup: DELETE var.
#[allow(non_snake_case)]
async fn vars_B(token: &str) {
    let (s, b) = post_json(
        token,
        "/api/v1/vars",
        serde_json::json!({
            "var_category": "live-b",
            "var_name": "live_b_var",
            "var_value": "live-b-val",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "seed var: {b}");
    let var_uuid = b["var_uuid"].as_str().unwrap().to_string();

    let (s, xml) = get_xml_bearer(
        token,
        "/api/internal/freeswitch/xml?section=configuration&key_value=vars.xml",
    )
    .await;
    assert_eq!(s, StatusCode::OK, "vars.xml fetch");
    assert!(
        xml.contains("<X-PRE-PROCESS cmd=\"set\" data=\"live_b_var=live-b-val\""),
        "vars.xml must serve the seeded var: {xml}"
    );

    let s = delete_bearer(token, &format!("/api/v1/vars/{var_uuid}")).await;
    assert!(
        s == StatusCode::NO_CONTENT || s == StatusCode::OK,
        "delete var: {s}"
    );
}

/// cdr_B: Basic JSON import (the mod_xml_cdr leg) -> 201 + `cdr_uuid`;
/// Bearer GET polls `NORMAL_CLEARING`.
/// (`?key_value=call@default`: Basic has no tenant claim, so the domain
/// resolves via `fs_domain_id` exactly like a mod_xml_curl hunt; the
/// stub login guarantees the `default` domains row. A bare import URL
/// would attribute the row to the nil tenant and the Bearer GET 404s.
/// CDR rows are append-only — no DELETE endpoint; the per-process test
/// DB is discarded.)
#[allow(non_snake_case)]
async fn cdr_B(token: &str) {
    let payload = serde_json::json!({
        "caller_id_number": "9001",
        "destination_number": "9002",
        "hangup_cause": "NORMAL_CLEARING",
        "direction": "inbound",
        "billsec": 5,
        "duration": 8,
        "context": "default",
    });
    let res = pbx_api::test_app()
        .oneshot(
            Request::post("/api/v1/cdr/import?key_value=call@default")
                .header("content-type", "application/json")
                .header(
                    "authorization",
                    basic_header().parse::<axum::http::HeaderValue>().unwrap(),
                )
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED, "cdr import (Basic)");
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 16)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let cdr_uuid = v
        .get("cdr_uuid")
        .and_then(|c| c.as_str())
        .expect("cdr import must return cdr_uuid")
        .to_string();

    let mut found = false;
    for _ in 0..5 {
        let res = pbx_api::test_app()
            .oneshot(bearer(
                Request::get(format!("/api/v1/cdr/{cdr_uuid}"))
                    .body(Body::empty())
                    .unwrap(),
                token,
            ))
            .await
            .unwrap();
        if res.status() == StatusCode::OK {
            let bytes = axum::body::to_bytes(res.into_body(), 1024 * 16)
                .await
                .unwrap();
            let full: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let cause = full
                .get("hangup_cause")
                .and_then(|c| c.as_str())
                .unwrap_or("");
            let billsec = full.get("billsec").and_then(|x| x.as_u64()).unwrap_or(0);
            if cause == "NORMAL_CLEARING" && billsec >= 1 {
                found = true;
                break;
            }
        }
    }
    assert!(found, "CDR {cdr_uuid} must poll NORMAL_CLEARING billsec>=1");
}

/// B-core entry: extensions -> dialplan -> sofia/gateway -> vars -> CDR.
#[tokio::test]
#[ignore]
#[allow(non_snake_case)]
async fn live_B_core() {
    let t0 = std::time::Instant::now();
    let esl = require_live_esl();
    eprintln!("[live_B] esl gate: {:?}", t0.elapsed());
    let token = login_token().await;
    eprintln!("[live_B] login: {:?}", t0.elapsed());
    ext_B(&token, &esl).await;
    eprintln!("[live_B] ext_B done: {:?}", t0.elapsed());
    dialplan_B(&token).await;
    eprintln!("[live_B] dialplan_B done: {:?}", t0.elapsed());
    sofia_gateway_B(&token, &esl).await;
    eprintln!("[live_B] sofia_gateway_B done: {:?}", t0.elapsed());
    vars_B(&token).await;
    eprintln!("[live_B] vars_B done: {:?}", t0.elapsed());
    cdr_B(&token).await;
    eprintln!("[live_B] cdr_B done (total): {:?}", t0.elapsed());
}
