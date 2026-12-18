use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use serde_json::{json, Value};
use tower::ServiceExt;

fn superadmin_token() -> String {
    pbx_core::auth::encode_test_token()
}

fn limited_token(perms: &[&str]) -> String {
    let owned: Vec<String> = perms.iter().map(|p| (*p).to_string()).collect();
    pbx_core::auth::encode_claims(
        "00000000-0000-0000-0000-000000000099",
        "default",
        "limited",
        &owned,
    )
}

fn auth(req: Request<Body>, token: &str) -> Request<Body> {
    let (mut parts, body) = req.into_parts();
    parts
        .headers
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    Request::from_parts(parts, body)
}

async fn send_json(
    app: axum::Router,
    token: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path);
    let body = match body {
        Some(v) => {
            req = req.header("content-type", "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let res = app
        .oneshot(auth(req.body(body).unwrap(), token))
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 64)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

async fn get_json(app: axum::Router, token: &str, path: &str) -> (StatusCode, Value) {
    send_json(app, token, Method::GET, path, None).await
}

async fn post_json(app: axum::Router, token: &str, path: &str, body: Value) -> (StatusCode, Value) {
    send_json(app, token, Method::POST, path, Some(body)).await
}

async fn patch_json(
    app: axum::Router,
    token: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    send_json(app, token, Method::PATCH, path, Some(body)).await
}

#[tokio::test]
async fn live_routes_deny_limited_token() {
    let token = limited_token(&["var_view"]);
    let checks: Vec<(Method, &str, Option<Value>)> = vec![
        (Method::GET, "/api/v1/operator_panel", None),
        (Method::GET, "/api/v1/operator_panel/calls", None),
        (
            Method::POST,
            "/api/v1/operator_panel/originate",
            Some(json!({"extension": "1001", "number": "1002"})),
        ),
        (Method::GET, "/api/v1/click_to_call", None),
        (
            Method::POST,
            "/api/v1/click_to_call",
            Some(json!({"extension": "1001", "number": "1002"})),
        ),
        (Method::GET, "/api/v1/active_calls", None),
        (Method::GET, "/api/v1/active_calls/call-1", None),
        (
            Method::POST,
            "/api/v1/active_calls/call-1/hangup",
            Some(json!({})),
        ),
        (Method::GET, "/api/v1/active_conferences", None),
        (Method::GET, "/api/v1/active_conferences/count", None),
        (Method::GET, "/api/v1/active_conferences/demo/members", None),
        (
            Method::POST,
            "/api/v1/active_conferences/demo/members/1/mute",
            Some(json!({})),
        ),
        (Method::GET, "/api/v1/conferences_active", None),
        (Method::GET, "/api/v1/registrations", None),
        (
            Method::POST,
            "/api/v1/registrations/some-uid/unregister",
            Some(json!({})),
        ),
        (
            Method::POST,
            "/api/v1/registrations/some-uid/provision",
            Some(json!({})),
        ),
        (
            Method::POST,
            "/api/v1/registrations/some-uid/reboot",
            Some(json!({})),
        ),
        (
            Method::POST,
            "/api/v1/operator_panel/hangup/some-uid",
            Some(json!({})),
        ),
        (
            Method::POST,
            "/api/v1/operator_panel/eavesdrop/some-uid",
            Some(json!({})),
        ),
        (
            Method::POST,
            "/api/v1/operator_panel/coach/some-uid",
            Some(json!({})),
        ),
        (
            Method::POST,
            "/api/v1/operator_panel/record/some-uid",
            Some(json!({})),
        ),
        (
            Method::POST,
            "/api/v1/webrtc/credentials",
            Some(json!({"extension": "1001"})),
        ),
        (Method::POST, "/api/v1/system/reload", Some(json!({}))),
    ];
    for (method, path, body) in checks {
        let (status, resp) = send_json(pbx_api::test_app(), &token, method, path, body).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{path} must require permission: {resp}"
        );
    }
}

#[tokio::test]
async fn permission_gates_allow_matching_scoped_permissions() {
    let panel = limited_token(&["operator_panel_view"]);
    let (s, b) = get_json(pbx_api::test_app(), &panel, "/api/v1/operator_panel").await;
    assert_eq!(s, StatusCode::OK, "operator_panel_view: {b}");

    let c2c = limited_token(&["click_to_call_view"]);
    let (s, b) = get_json(pbx_api::test_app(), &c2c, "/api/v1/click_to_call").await;
    assert_eq!(s, StatusCode::OK, "click_to_call_view: {b}");

    let regs = limited_token(&["switch_registrations"]);
    let (s, b) = get_json(pbx_api::test_app(), &regs, "/api/v1/registrations?mock=1").await;
    assert_eq!(s, StatusCode::OK, "switch_registrations: {b}");

    let webrtc = limited_token(&["webrtc_view"]);
    let (s, b) = post_json(
        pbx_api::test_app(),
        &webrtc,
        "/api/v1/webrtc/credentials",
        json!({"extension": "1001"}),
    )
    .await;
    assert_ne!(s, StatusCode::FORBIDDEN, "webrtc_view must pass gate: {b}");
}

#[tokio::test]
async fn newline_and_control_inputs_rejected_on_live_routes() {
    let token = superadmin_token();

    for body in [
        json!({"extension": "1001", "number": "1002\napi status"}),
        json!({"extension": "1001\napi status", "number": "1002"}),
        json!({"extension": "1001", "number": "1002\r\n"}),
        json!({"extension": "1001", "number": "1002\0api status"}),
        json!({"extension": "1001&park()", "number": "1002"}),
    ] {
        let (s, b) = post_json(
            pbx_api::test_app(),
            &token,
            "/api/v1/click_to_call",
            body.clone(),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::UNPROCESSABLE_ENTITY,
            "click_to_call unsafe body: {b}"
        );
        let (s, b) = post_json(
            pbx_api::test_app(),
            &token,
            "/api/v1/operator_panel/originate",
            body,
        )
        .await;
        assert_eq!(
            s,
            StatusCode::UNPROCESSABLE_ENTITY,
            "operator_panel/originate unsafe body: {b}"
        );
    }

    let unsafe_paths = [
        ("/api/v1/operator_panel/hangup/abc%0Aapi%20status", true),
        ("/api/v1/operator_panel/eavesdrop/abc%0Aapi%20status", true),
        ("/api/v1/operator_panel/coach/abc%0Aapi%20status", true),
        ("/api/v1/operator_panel/record/abc%0Aapi%20status", true),
        ("/api/v1/registrations/abc%0Aapi%20status/unregister", true),
        ("/api/v1/registrations/abc%0Dapi%20status/provision", true),
        ("/api/v1/registrations/abc%0Aapi%20status/reboot", true),
        (
            "/api/v1/active_conferences/demo/members/1%0Aapi%20status/mute",
            true,
        ),
        (
            "/api/v1/active_conferences/call-1%0Aapi%20status/members",
            false,
        ),
        ("/api/v1/active_calls/call-1%0Aapi%20status/hangup", true),
        ("/api/v1/active_calls/call-1%0Aapi%20status", false),
    ];
    for (path, is_post) in unsafe_paths {
        let (s, b) = if is_post {
            post_json(pbx_api::test_app(), &token, path, json!({})).await
        } else {
            get_json(pbx_api::test_app(), &token, path).await
        };
        assert_eq!(
            s,
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsafe path {path} must be rejected: {b}"
        );
    }
}

#[tokio::test]
async fn vars_reject_exec_set_and_control_chars() {
    let token = superadmin_token();
    let suffix = uuid::Uuid::now_v7();
    for payload in [
        json!({"var_category": "Exec-Set", "var_name": "x", "var_value": "id"}),
        json!({"var_category": "exec-set", "var_name": "x", "var_value": "id"}),
        json!({"var_category": "Tones<!--", "var_name": "x", "var_value": "v"}),
        json!({"var_category": "Tones-->", "var_name": "x", "var_value": "v"}),
        json!({"var_category": "bad--cat", "var_name": "x", "var_value": "v"}),
        json!({"var_category": "cat\nnewline", "var_name": "x", "var_value": "v"}),
        json!({"var_category": "default", "var_name": "x\ny", "var_value": "v"}),
        json!({"var_category": "default", "var_name": "x", "var_value": "v\napi"}),
        json!({"var_category": "default", "var_name": "x", "var_value": "v\x00"}),
        json!({
            "var_category": "default",
            "var_name": "x",
            "var_value": "v",
            "var_command": "exec-set"
        }),
        json!({
            "var_category": "default",
            "var_name": "x",
            "var_value": "v",
            "var_command": "set\napi status"
        }),
    ] {
        let (s, b) = post_json(pbx_api::test_app(), &token, "/api/v1/vars", payload).await;
        assert_eq!(
            s,
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsafe var create must be 422: {b}"
        );
    }

    // Normal create with var_command=set succeeds, and PATCH hardening holds.
    let (s, created) = post_json(
        pbx_api::test_app(),
        &token,
        "/api/v1/vars",
        json!({
            "var_category": format!("SecTest{suffix}"),
            "var_name": format!("sec_var_{suffix}"),
            "var_value": "initial",
            "var_command": "set"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "normal var create: {created}");
    let id = created
        .get("var_uuid")
        .and_then(|v| v.as_str())
        .expect("var_uuid")
        .to_string();

    for patch in [
        json!({"var_value": "v\napi status"}),
        json!({"var_category": "Exec-Set"}),
        json!({"var_category": "a--b"}),
        json!({"var_name": "bad\nname"}),
        json!({"var_command": "exec-set"}),
    ] {
        let (s, b) = patch_json(
            pbx_api::test_app(),
            &token,
            &format!("/api/v1/vars/{id}"),
            patch,
        )
        .await;
        assert_eq!(
            s,
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsafe var patch must be 422: {b}"
        );
    }
}

#[tokio::test]
async fn system_reload_is_superadmin_only_and_honest_shape() {
    let token = superadmin_token();
    let (s, b) = post_json(
        pbx_api::test_app(),
        &token,
        "/api/v1/system/reload",
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "superadmin reload: {b}");
    assert!(b.get("result").is_some(), "result field: {b}");
    assert!(
        b.get("success").and_then(|v| v.as_bool()).is_some(),
        "success bool: {b}"
    );
}
