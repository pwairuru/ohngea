//! Media playback/read-state parity tests:
//! real audio bytes + Range for recordings/messages/greetings, presign local
//! URL fallback, download disposition, cross-tenant 404, and voicemail message
//! read/unread PATCH semantics.

use std::sync::atomic::{AtomicU64, Ordering};

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
};
use serde_json::{json, Value};
use tower::ServiceExt;

const WAV: &[u8] = b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x40\x1f\x00\x00\x80\x3e\x00\x00\x02\x00\x10\x00data\x00\x00\x00\x00";

fn b64(data: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        s.push(A[((n >> 18) & 63) as usize] as char);
        s.push(A[((n >> 12) & 63) as usize] as char);
        s.push(if chunk.len() > 1 {
            A[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        s.push(if chunk.len() > 2 {
            A[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    s
}

async fn login_token() -> String {
    let app = pbx_api::test_app();
    let res = app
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
    v["access_token"].as_str().unwrap().to_string()
}

fn other_tenant_token(perms: &[&str]) -> String {
    pbx_core::auth::encode_claims(
        "other-user",
        "tenant-media-other",
        "other",
        &perms.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
    )
}

async fn call(
    method: &str,
    path: &str,
    token: &str,
    body: Option<Value>,
    range: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let app = pbx_api::test_app();
    let mut builder = match method {
        "GET" => Request::get(path),
        "POST" => Request::post(path),
        "PATCH" => Request::patch(path),
        "DELETE" => Request::delete(path),
        _ => Request::post(path),
    };
    builder = builder.header("authorization", format!("Bearer {token}"));
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    if let Some(r) = range {
        builder = builder.header("range", r);
    }
    let req_body = body
        .map(|v| Body::from(v.to_string()))
        .unwrap_or_else(Body::empty);
    let res = app.oneshot(builder.body(req_body).unwrap()).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 1024)
        .await
        .unwrap();
    (status, headers, bytes.to_vec())
}

fn as_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or(Value::Null)
}

static MAILBOX_SEQ: AtomicU64 = AtomicU64::new(0);

fn uniq_mailbox() -> String {
    let seq = MAILBOX_SEQ.fetch_add(1, Ordering::SeqCst);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    format!("9{:09}", (nanos % 900_000_000) + seq)
}

#[tokio::test]
async fn recording_playback_range_presign_download_and_tenant_scope() {
    let token = login_token().await;
    let (status, _, bytes) = call(
        "POST",
        "/api/v1/recordings",
        &token,
        Some(json!({
            "name": "test clip",
            "file_path": "test-clip.wav",
            "recording_base64": b64(WAV),
        })),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let created = as_json(&bytes);
    let id = created["recording_uuid"].as_str().unwrap().to_string();
    assert!(!id.is_empty());

    // Full playback serves exact audio bytes with inline disposition.
    let (status, headers, body) = call(
        "GET",
        &format!("/api/v1/recordings/{id}/playback"),
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, WAV);
    assert_eq!(headers.get("content-type").unwrap(), "audio/wav");
    assert_eq!(headers.get("cache-control").unwrap(), "private, no-store");
    assert_eq!(headers.get("accept-ranges").unwrap(), "bytes");
    let disp = headers
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(disp.starts_with("inline;"));
    assert!(disp.contains("test-clip.wav"));

    // Range request returns 206 with Content-Range and exact slice.
    let (status, headers, body) = call(
        "GET",
        &format!("/api/v1/recordings/{id}/playback"),
        &token,
        None,
        Some("bytes=0-3"),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"RIFF");
    assert_eq!(
        headers.get("content-range").unwrap(),
        &format!("bytes 0-3/{}", WAV.len())
    );
    assert_eq!(headers.get("content-length").unwrap(), "4");

    // Suffix range works too; malformed range is 416.
    let (status, headers, body) = call(
        "GET",
        &format!("/api/v1/recordings/{id}/playback"),
        &token,
        None,
        Some("bytes=-4"),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &WAV[WAV.len() - 4..]);
    assert_eq!(
        headers.get("content-range").unwrap(),
        &format!("bytes {}-{}/{}", WAV.len() - 4, WAV.len() - 1, WAV.len())
    );
    let (status, headers, body) = call(
        "GET",
        &format!("/api/v1/recordings/{id}/playback"),
        &token,
        None,
        Some("bytes=9999-10000"),
    )
    .await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert!(body.is_empty());
    assert_eq!(
        headers.get("content-range").unwrap(),
        &format!("bytes */{}", WAV.len())
    );

    // Presign is an honest local playback URL, never the old s3:// stub.
    let (status, _, bytes) = call(
        "GET",
        &format!("/api/v1/recordings/{id}/presign"),
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let p = as_json(&bytes);
    let expected_url = format!("/api/v1/recordings/{id}/playback");
    assert_eq!(p["recording_uuid"], id);
    assert_eq!(p["url"], expected_url);
    assert_eq!(p["playback_url"], expected_url);
    assert!(p["storage_backend"].is_string(), "{p}");
    assert!(
        !String::from_utf8_lossy(&bytes).contains("s3://"),
        "presign must not return fake s3 URL: {p}"
    );

    // Download route (and ?download=1 on playback) uses attachment disposition.
    let (status, headers, body) = call(
        "GET",
        &format!("/api/v1/recordings/{id}/download"),
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, WAV);
    assert!(headers
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("attachment;"));
    let (status, headers, body) = call(
        "GET",
        &format!("/api/v1/recordings/{id}/playback?download=1"),
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, WAV);
    assert!(headers
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("attachment;"));

    // Missing media is a JSON 404 rather than empty/fake audio.
    let (status, _, bytes) = call(
        "POST",
        "/api/v1/recordings",
        &token,
        Some(json!({
            "name": "no media",
            "file_path": format!("missing-{}.wav", uuid::Uuid::now_v7()),
        })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let missing_id = as_json(&bytes)["recording_uuid"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, headers, bytes) = call(
        "GET",
        &format!("/api/v1/recordings/{missing_id}/playback"),
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(headers
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("application/json"));
    assert!(as_json(&bytes)["detail"].is_string());

    // Cross-tenant playback/download/presign are 404.
    let other = other_tenant_token(&["recording_view"]);
    for suffix in ["playback", "download", "presign"] {
        let (status, _, bytes) = call(
            "GET",
            &format!("/api/v1/recordings/{id}/{suffix}"),
            &other,
            None,
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{suffix}: {}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(as_json(&bytes)["detail"], "not found");
    }
}

#[tokio::test]
async fn voicemail_message_playback_read_state_and_greeting_audio() {
    let token = login_token().await;
    let mailbox = uniq_mailbox();
    let (status, _, bytes) = call(
        "POST",
        "/api/v1/voicemails",
        &token,
        Some(json!({"voicemail_id": mailbox, "voicemail_password": "1234"})),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let vm = as_json(&bytes)["voicemail_uuid"]
        .as_str()
        .unwrap()
        .to_string();

    // Message with base64 audio.
    let (status, _, bytes) = call(
        "POST",
        &format!("/api/v1/voicemails/{vm}/messages"),
        &token,
        Some(json!({
            "file_name": "message.wav",
            "message_length": 2,
            "caller_id_name": "Alice",
            "caller_id_number": "1001",
            "message_base64": b64(WAV),
        })),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let msg = as_json(&bytes)["voicemail_message_uuid"]
        .as_str()
        .unwrap()
        .to_string();

    let msg_path = format!("/api/v1/voicemails/{vm}/messages/{msg}");
    let (status, headers, body) =
        call("GET", &format!("{msg_path}/playback"), &token, None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, WAV);
    assert_eq!(headers.get("content-type").unwrap(), "audio/wav");
    let (status, headers, body) = call(
        "GET",
        &format!("{msg_path}/playback"),
        &token,
        None,
        Some("bytes=0-3"),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"RIFF");
    assert_eq!(
        headers.get("content-range").unwrap(),
        &format!("bytes 0-3/{}", WAV.len())
    );
    let (status, headers, body) =
        call("GET", &format!("{msg_path}/download"), &token, None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, WAV);
    assert!(headers
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("attachment;"));

    // PATCH read: persists status + stamps read_epoch, and all metadata fields apply.
    let (status, _, bytes) = call(
        "PATCH",
        &msg_path,
        &token,
        Some(json!({
            "message_status": "read",
            "message_priority": "high",
            "message_transcription": "hello world",
            "caller_id_name": "Bob",
            "caller_id_number": "5551212",
            "file_name": "renamed.wav",
            "message_length": 42,
        })),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let patched = as_json(&bytes);
    assert_eq!(patched["message_status"], "read");
    assert!(patched["read_epoch"].as_i64().unwrap_or(0) > 0, "{patched}");
    assert_eq!(patched["message_priority"], "high");
    assert_eq!(patched["message_transcription"], "hello world");
    assert_eq!(patched["caller_id_name"], "Bob");
    assert_eq!(patched["caller_id_number"], "5551212");
    assert_eq!(patched["file_name"], "renamed.wav");
    assert_eq!(patched["message_length"], 42);
    let read_epoch = patched["read_epoch"].as_i64().unwrap();

    // Persisted in single GET and list.
    let (status, _, bytes) = call("GET", &msg_path, &token, None, None).await;
    assert_eq!(status, StatusCode::OK);
    let got = as_json(&bytes);
    assert_eq!(got["message_status"], "read");
    assert_eq!(got["read_epoch"], read_epoch);
    assert_eq!(got["message_priority"], "high");
    let (status, _, bytes) = call(
        "GET",
        &format!("/api/v1/voicemails/{vm}/messages"),
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let list = as_json(&bytes);
    let row = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["voicemail_message_uuid"] == msg.as_str())
        .expect("message in list");
    assert_eq!(row["message_status"], "read");
    assert_eq!(row["read_epoch"], read_epoch);
    assert_eq!(row["caller_id_name"], "Bob");

    // Saved/unread clear read_epoch; read sets it again.
    let (status, _, bytes) = call(
        "PATCH",
        &msg_path,
        &token,
        Some(json!({"message_status": "saved"})),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let saved = as_json(&bytes);
    assert_eq!(saved["message_status"], "saved");
    assert!(saved["read_epoch"].is_null(), "{saved}");
    let (status, _, bytes) = call(
        "PATCH",
        &msg_path,
        &token,
        Some(json!({"message_status": "unread"})),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let unread = as_json(&bytes);
    assert_eq!(unread["message_status"], "unread");
    assert!(unread["read_epoch"].is_null(), "{unread}");
    let (status, _, bytes) = call(
        "PATCH",
        &msg_path,
        &token,
        Some(json!({"message_status": "read"})),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let reread = as_json(&bytes);
    assert_eq!(reread["message_status"], "read");
    assert!(reread["read_epoch"].as_i64().unwrap_or(0) > 0);

    // Metadata-only message without bytes keeps the 200 JSON fallback on
    // playback (gaps2 compatibility) but 404s on download.
    let (status, _, bytes) = call(
        "POST",
        &format!("/api/v1/voicemails/{vm}/messages"),
        &token,
        Some(json!({"file_name": "ghost.wav", "message_length": 1})),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let ghost = as_json(&bytes)["voicemail_message_uuid"]
        .as_str()
        .unwrap()
        .to_string();
    let ghost_path = format!("/api/v1/voicemails/{vm}/messages/{ghost}");
    let (status, _, bytes) =
        call("GET", &format!("{ghost_path}/playback"), &token, None, None).await;
    assert_eq!(status, StatusCode::OK);
    let fallback = as_json(&bytes);
    assert_eq!(fallback["file_name"], "ghost.wav");
    assert_eq!(fallback["playback_url"], format!("{ghost_path}/playback"));
    let (status, _, bytes) =
        call("GET", &format!("{ghost_path}/download"), &token, None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(as_json(&bytes)["detail"].is_string());

    // Cross-tenant message playback/download are 404.
    let other = other_tenant_token(&["voicemail_view"]);
    for suffix in ["playback", "download"] {
        let (status, _, _) = call("GET", &format!("{msg_path}/{suffix}"), &other, None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "other tenant {suffix}");
    }

    // Greeting base64 audio: playback + Range + download; missing media 404 JSON.
    let (status, _, bytes) = call(
        "POST",
        "/api/v1/voicemail_greetings",
        &token,
        Some(json!({
            "voicemail_uuid": vm,
            "greeting_name": "busy",
            "greeting_filename": "busy.wav",
            "greeting_base64": b64(WAV),
        })),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let gid = as_json(&bytes)["voicemail_greeting_uuid"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, headers, body) = call(
        "GET",
        &format!("/api/v1/voicemail_greetings/{gid}/playback"),
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, WAV);
    assert_eq!(headers.get("content-type").unwrap(), "audio/wav");
    let (status, headers, body) = call(
        "GET",
        &format!("/api/v1/voicemail_greetings/{gid}/playback"),
        &token,
        None,
        Some("bytes=0-3"),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"RIFF");
    assert_eq!(
        headers.get("content-range").unwrap(),
        &format!("bytes 0-3/{}", WAV.len())
    );
    let (status, headers, body) = call(
        "GET",
        &format!("/api/v1/voicemail_greetings/{gid}/download"),
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, WAV);
    assert!(headers
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("attachment;"));
    let (status, _, _) = call(
        "GET",
        &format!("/api/v1/voicemail_greetings/{gid}/playback"),
        &other,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "other tenant greeting");

    let (status, _, bytes) = call(
        "POST",
        "/api/v1/voicemail_greetings",
        &token,
        Some(json!({
            "voicemail_uuid": vm,
            "greeting_name": "no audio",
            "greeting_filename": format!("missing-{}.wav", uuid::Uuid::now_v7()),
        })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let empty_gid = as_json(&bytes)["voicemail_greeting_uuid"]
        .as_str()
        .unwrap()
        .to_string();
    for suffix in ["playback", "download"] {
        let (status, headers, bytes) = call(
            "GET",
            &format!("/api/v1/voicemail_greetings/{empty_gid}/{suffix}"),
            &token,
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{suffix}");
        assert!(headers
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/json"));
        assert!(as_json(&bytes)["detail"].is_string());
    }
}
