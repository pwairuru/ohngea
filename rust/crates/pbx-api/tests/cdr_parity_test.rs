//! CDR parity tests: PHP-compatible filters, deterministic sorting, CSV
//! export columns/filename, tolerant ingest, and import-domain trust.

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
};
use tower::ServiceExt;

fn mint_token(domain_id: &str, username: &str, perms: &[&str]) -> String {
    let owned: Vec<String> = perms.iter().map(|s| (*s).to_owned()).collect();
    pbx_core::auth::encode_claims(
        &uuid::Uuid::now_v7().to_string(),
        domain_id,
        username,
        &owned,
    )
}

fn uniq_num(prefix: &str) -> String {
    let s = uuid::Uuid::now_v7().simple().to_string();
    format!("{prefix}{}", &s[..6])
}

fn tenant() -> (String, String) {
    let id = uuid::Uuid::now_v7().to_string();
    let token = mint_token(&id, "tester", &["superadmin"]);
    (id, token)
}

async fn send(
    method: &str,
    uri: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: Option<String>,
) -> (StatusCode, HeaderMap, String) {
    let app = pbx_api::test_app();
    let mut req = match method {
        "POST" => Request::post(uri),
        "PUT" => Request::put(uri),
        _ => Request::get(uri),
    };
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    if let Some(ct) = content_type {
        req = req.header("content-type", ct);
    }
    let req = req
        .body(body.map(Body::from).unwrap_or_else(Body::empty))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 256)
        .await
        .unwrap();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

async fn post_json(
    token: &str,
    uri: &str,
    payload: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let (s, _, text) = send(
        "POST",
        uri,
        Some(token),
        Some("application/json"),
        Some(payload.to_string()),
    )
    .await;
    let v = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    (s, v)
}

async fn get_json(token: &str, uri: &str) -> (StatusCode, HeaderMap, serde_json::Value) {
    let (s, h, text) = send("GET", uri, Some(token), None, None).await;
    let v = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    (s, h, v)
}

async fn create_cdr(token: &str, payload: serde_json::Value) -> String {
    let (s, v) = post_json(token, "/api/v1/cdr", payload).await;
    assert_eq!(s, StatusCode::CREATED, "create cdr: {v}");
    v.get("cdr_uuid")
        .and_then(|u| u.as_str())
        .expect("cdr_uuid")
        .to_owned()
}

fn data_rows(v: &serde_json::Value) -> &[serde_json::Value] {
    v.get("data")
        .and_then(|d| d.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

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

fn basic_header() -> String {
    let user = std::env::var("FS_XML_USER").unwrap_or_else(|_| "freeswitch".to_owned());
    let pass = std::env::var("FS_XML_PASSWORD").unwrap_or_else(|_| "ClueCon".to_owned());
    format!("Basic {}", b64_encode(&format!("{user}:{pass}")))
}

#[tokio::test]
async fn cdr_filters_sorting_and_pagination_headers() {
    let (_domain, token) = tenant();
    let ext1 = uniq_num("81");
    let ext2 = uniq_num("82");
    let dest1 = uniq_num("91");
    let dest2 = uniq_num("92");
    let dest3 = uniq_num("93");
    let ext_uuid = uuid::Uuid::now_v7().to_string();

    let id_a = create_cdr(
        &token,
        serde_json::json!({
            "caller_id_number": ext1,
            "caller_id_name": "Alice Filter",
            "destination_number": dest1,
            "caller_extension": ext1,
            "direction": "inbound",
            "status": "answered",
            "hangup_cause": "NORMAL_CLEARING",
            "start_stamp": "2026-01-10T10:00:00Z",
            "answer_stamp": "2026-01-10T10:00:05Z",
            "end_stamp": "2026-01-10T10:00:17Z",
            "billsec": 12,
            "duration": 15,
            "record_path": "/var/lib/freeswitch/recordings/a.wav",
            "record_name": "a.wav",
            "context": "sales",
            "accountcode": "acct-alpha",
            "sip_call_id": "call-alpha"
        }),
    )
    .await;
    let _id_b = create_cdr(
        &token,
        serde_json::json!({
            "caller_id_number": ext2,
            "caller_id_name": "Bob Filter",
            "destination_number": dest2,
            "caller_extension": ext2,
            "direction": "outbound",
            "status": "missed",
            "hangup_cause": "NO_ANSWER",
            "start_stamp": "2026-02-15T12:00:00Z",
            "billsec": 0,
            "duration": 0,
            "context": "support",
            "accountcode": "acct-beta",
            "sip_call_id": "call-beta"
        }),
    )
    .await;
    let id_c = create_cdr(
        &token,
        serde_json::json!({
            "caller_id_number": ext1,
            "caller_id_name": "Carol Filter",
            "destination_number": dest3,
            "caller_extension": ext1,
            "extension_uuid": ext_uuid,
            "direction": "inbound",
            "status": "answered",
            "hangup_cause": "NORMAL_CLEARING",
            "start_stamp": "2026-01-15T09:00:00Z",
            "billsec": 40,
            "duration": 45
        }),
    )
    .await;

    // extension / filter[extension]
    let (s, h, v) = get_json(&token, &format!("/api/v1/cdr?filter%5Bextension%5D={ext1}")).await;
    assert_eq!(s, StatusCode::OK, "filter extension: {v}");
    assert_eq!(v["total"], 2, "extension matches 2 rows: {v}");
    assert_eq!(v["page"], 1);
    assert_eq!(v["per_page"], 20);
    assert!(data_rows(&v)
        .iter()
        .all(|r| r["caller_extension"] == ext1.as_str()));
    assert!(!data_rows(&v)
        .iter()
        .any(|r| r["cdr_uuid"] == _id_b.as_str()));
    assert_eq!(
        h.get("x-total-count").and_then(|x| x.to_str().ok()),
        Some("2")
    );

    // extension_uuids[] matches extension_uuid
    let (s, _, v) = get_json(
        &token,
        &format!("/api/v1/cdr?extension_uuids%5B%5D={ext_uuid}"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "extension_uuids: {v}");
    assert_eq!(v["total"], 1);
    assert_eq!(data_rows(&v)[0]["cdr_uuid"], id_c.as_str());

    // direction / status / hangup / recording / q / date range
    let cases: Vec<(String, u64)> = vec![
        ("direction=outbound".to_owned(), 1),
        ("status=missed".to_owned(), 1),
        ("hangup_cause=NO_ANSWER".to_owned(), 1),
        ("recording=true".to_owned(), 1),
        ("recording=false".to_owned(), 2),
        ("q=Alice%20Filter".to_owned(), 1),
        ("search=acct-beta".to_owned(), 1),
        (
            "start_stamp_begin=2026-01-01&start_stamp_end=2026-01-31".to_owned(),
            2,
        ),
        (
            "billsec_min=10&duration_min=10&duration_max=20".to_owned(),
            1,
        ),
    ];
    for (qs, expected) in cases {
        let (s, _, v) = get_json(&token, &format!("/api/v1/cdr?{qs}")).await;
        assert_eq!(s, StatusCode::OK, "filter {qs}: {v}");
        assert_eq!(v["total"], expected, "filter {qs}: {v}");
    }

    // sorting: billsec asc/desc; also order_by alias
    let (s, _, v) = get_json(&token, "/api/v1/cdr?sort=billsec&order=asc").await;
    assert_eq!(s, StatusCode::OK, "sort asc: {v}");
    let bills: Vec<i64> = data_rows(&v)
        .iter()
        .map(|r| r["billsec"].as_i64().unwrap_or(-1))
        .collect();
    assert_eq!(bills, vec![0, 12, 40], "ascending billsec: {v}");
    let (s, _, v) = get_json(&token, "/api/v1/cdr?order_by=billsec&order=desc&per_page=2").await;
    assert_eq!(s, StatusCode::OK, "order_by desc: {v}");
    let rows = data_rows(&v);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["billsec"], 40);
    assert_eq!(rows[1]["billsec"], 12);

    // invalid sort key must not 500
    let (s, _, v) = get_json(&token, "/api/v1/cdr?sort=not_a_column&order=sideways").await;
    assert_eq!(s, StatusCode::OK, "invalid sort tolerated: {v}");
    assert_eq!(v["total"], 3);

    // pagination Link preserves filter query params
    let (s, h, v) = get_json(
        &token,
        &format!("/api/v1/cdr?filter%5Bextension%5D={ext1}&per_page=1&page=1"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "paged filter: {v}");
    assert_eq!(v["total"], 2);
    let link = h.get("link").and_then(|x| x.to_str().ok()).unwrap_or("");
    assert!(link.contains("page=2"), "next link: {link}");
    assert!(
        link.contains("filter[extension]") && link.contains(&ext1),
        "link preserves filter: {link}"
    );
    assert!(link.contains("rel=\"next\""), "next rel: {link}");

    // full list response fields
    let (s, _, v) = get_json(&token, &format!("/api/v1/cdr?xml_cdr_uuid={id_a}")).await;
    assert_eq!(s, StatusCode::OK, "get by xml_cdr_uuid filter: {v}");
    assert_eq!(v["total"], 1);
    let row = &data_rows(&v)[0];
    assert_eq!(row["xml_cdr_uuid"], id_a.as_str());
    assert!(row.get("domain_id").and_then(|x| x.as_str()).is_some());
    assert!(
        row.get("tta").and_then(|x| x.as_i64()).is_some(),
        "tta: {row}"
    );
    assert_eq!(row["start_epoch"], 1768039200_i64);
    assert_eq!(row["wait"], row["waitsec"]);
}

#[tokio::test]
async fn cdr_export_has_php_columns_filters_and_filename() {
    let (_domain, token) = tenant();
    let ext_match = uniq_num("83");
    let ext_other = uniq_num("84");
    let dest_match = uniq_num("95");
    let dest_other = uniq_num("96");
    let sip_match = uniq_num("77");
    let _ = create_cdr(
        &token,
        serde_json::json!({
            "caller_id_number": ext_match,
            "caller_id_name": "Alice, \"Al\"",
            "destination_number": dest_match,
            "caller_destination": dest_match,
            "source_number": ext_match,
            "caller_extension": ext_match,
            "direction": "inbound",
            "status": "answered",
            "hangup_cause": "NORMAL_CLEARING",
            "start_stamp": "2026-03-05T14:30:00Z",
            "answer_stamp": "2026-03-05T14:30:02Z",
            "end_stamp": "2026-03-05T14:30:20Z",
            "billsec": 18,
            "duration": 22,
            "billmsec": 18000,
            "record_path": "/rec/path.wav",
            "record_name": "path.wav",
            "read_codec": "PCMU",
            "write_codec": "PCMA",
            "accountcode": "acct-export",
            "context": "export-ctx",
            "sip_call_id": sip_match
        }),
    )
    .await;
    let _ = create_cdr(
        &token,
        serde_json::json!({
            "caller_id_number": ext_other,
            "caller_id_name": "Other Person",
            "destination_number": dest_other,
            "caller_extension": ext_other,
            "direction": "outbound",
            "hangup_cause": "NO_ANSWER",
            "start_stamp": "2026-03-06T14:30:00Z",
            "billsec": 0
        }),
    )
    .await;

    let (s, h, csv) = send(
        "GET",
        &format!("/api/v1/cdr/export?filter%5Bextension%5D={ext_match}"),
        Some(&token),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "export csv: {csv}");
    let ctype = h
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ctype.contains("text/csv"), "content-type: {ctype}");
    let disposition = h
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        disposition.starts_with("attachment"),
        "disposition: {disposition}"
    );
    assert!(
        disposition.contains("filename=cdr_"),
        "filename: {disposition}"
    );
    assert!(disposition.ends_with(".csv"), "filename ext: {disposition}");

    let header_line = csv.lines().next().unwrap_or("");
    let expected = [
        "domain_uuid",
        "sip_call_id",
        "extension",
        "extension_name",
        "start_stamp",
        "end_stamp",
        "start_date_formatted",
        "start_time_formatted",
        "start_epoch",
        "hangup_cause",
        "duration",
        "billmsec",
        "missed_call",
        "record_path",
        "record_name",
        "xml_cdr_uuid",
        "bridge_uuid",
        "direction",
        "billsec",
        "caller_id_name",
        "caller_id_number",
        "caller_destination",
        "source_number",
        "destination_number",
        "leg",
        "read_codec",
        "write_codec",
        "cc_side",
        "accountcode",
        "answer_stamp",
        "status",
        "sip_hangup_disposition",
        "call_disposition",
        "pdd_ms",
        "rtp_audio_in_mos",
        "wait",
        "tta",
        "domain_name",
    ]
    .iter()
    .map(|c| format!("\"{c}\""))
    .collect::<Vec<_>>()
    .join(",");
    assert_eq!(header_line, expected, "PHP column order");
    assert!(!header_line.contains("\"cdr_uuid\""));

    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines.len(), 2, "header + one filtered row:\n{csv}");
    assert!(csv.contains(&dest_match), "matching row present");
    assert!(csv.contains(&sip_match), "sip call id present");
    assert!(csv.contains("Alice, \"\"Al\"\""), "escaped name: {csv}");
    assert!(csv.contains("05 Mar 2026"), "formatted date: {csv}");
    assert!(csv.contains("14:30"), "formatted time: {csv}");
    assert!(!csv.contains(&dest_other), "unfiltered row excluded");
    assert!(!csv.contains("Other Person"), "other caller excluded");
}

#[tokio::test]
async fn cdr_import_empty_json_is_422_and_malformed_xml_still_200() {
    let (_domain, token) = tenant();
    let _ = create_cdr(
        &token,
        serde_json::json!({"destination_number": "100", "caller_id_number": "101"}),
    )
    .await;
    let (_, _, before) = get_json(&token, "/api/v1/cdr").await;
    let total_before = before["total"].as_u64().unwrap_or(0);

    let (s, _, text) = send(
        "POST",
        "/api/v1/cdr/import",
        Some(&token),
        Some("application/json"),
        Some("{}".to_owned()),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "empty import: {text}");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    assert!(
        v.get("detail").and_then(|d| d.as_str()).is_some(),
        "detail: {v}"
    );
    let (_, _, after) = get_json(&token, "/api/v1/cdr").await;
    assert_eq!(after["total"].as_u64().unwrap_or(0), total_before);

    let (s, _, text) = send(
        "POST",
        "/api/v1/cdr/import",
        Some(&token),
        Some("application/xml"),
        Some("<cdr><broken><unclosed>".to_owned()),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "malformed xml tolerant: {text}");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    assert_eq!(v["malformed"], true);

    // Tolerant XML ingest populates timestamps/epochs/status/missed_call.
    let caller = uniq_num("70");
    let xml = format!(
        "<cdr><variables>\
         <variable name=\"caller_id_number\" value=\"{caller}\"/>\
         <variable name=\"destination_number\" value=\"79\"/>\
         <variable name=\"start_stamp\" value=\"2026-10-28T15:18:00+00:00\"/>\
         <variable name=\"answer_stamp\" value=\"2026-10-28T15:18:05Z\"/>\
         <variable name=\"end_stamp\" value=\"2026-10-28T15:18:17+00:00\"/>\
         <variable name=\"billsec\" value=\"12\"/>\
         <variable name=\"status\" value=\"answered\"/>\
         <variable name=\"leg\" value=\"a\"/>\
         <variable name=\"missed_call\" value=\"false\"/>\
         <variable name=\"hangup_cause\" value=\"NORMAL_CLEARING\"/>\
         </variables></cdr>"
    );
    let (s, _, text) = send(
        "POST",
        "/api/v1/cdr/import",
        Some(&token),
        Some("application/xml"),
        Some(xml),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "xml stamp import: {text}");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    assert_eq!(v["malformed"], false);
    let (s, _, list) = get_json(&token, &format!("/api/v1/cdr?q={caller}")).await;
    assert_eq!(s, StatusCode::OK, "list imported: {list}");
    assert_eq!(list["total"], 1, "imported row found: {list}");
    let row = &data_rows(&list)[0];
    assert!(row["start_stamp"].is_string(), "start_stamp stored: {row}");
    assert_eq!(row["start_epoch"], 1793200680_i64);
    assert_eq!(row["status"], "answered");
    assert_eq!(row["leg"], "a");
    assert_eq!(row["missed_call"], false);
    assert_eq!(row["tta"], 5);
}

#[tokio::test]
async fn cdr_import_domain_only_trusted_for_basic_fs_identity() {
    // Tenant A user literally named freeswitch (even with wildcard perm)
    // must NOT select tenant B from payload domain_uuid.
    let domain_a = uuid::Uuid::now_v7().to_string();
    let domain_b = uuid::Uuid::now_v7().to_string();
    let token_a = mint_token(&domain_a, "freeswitch", &["superadmin", "*"]);
    let token_b = mint_token(&domain_b, "tester", &["superadmin"]);
    let _ = create_cdr(
        &token_a,
        serde_json::json!({"destination_number": "seed-a"}),
    )
    .await;
    let _ = create_cdr(
        &token_b,
        serde_json::json!({"destination_number": "seed-b"}),
    )
    .await;

    let caller = uniq_num("60");
    let xml = format!(
        "<cdr><variables>\
         <variable name=\"domain_uuid\" value=\"{domain_b}\"/>\
         <variable name=\"caller_id_number\" value=\"{caller}\"/>\
         <variable name=\"destination_number\" value=\"61\"/>\
         <variable name=\"hangup_cause\" value=\"NORMAL_CLEARING\"/>\
         </variables></cdr>"
    );
    let (s, _, text) = send(
        "POST",
        "/api/v1/cdr/import",
        Some(&token_a),
        Some("application/xml"),
        Some(xml),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "jwt freeswitch import: {text}");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    let uuid = v["cdr_uuid"].as_str().expect("uuid").to_owned();
    let (s, _, _) = get_json(&token_a, &format!("/api/v1/cdr/{uuid}")).await;
    assert_eq!(s, StatusCode::OK, "stored under caller's own tenant");
    let (s, _, _) = get_json(&token_b, &format!("/api/v1/cdr/{uuid}")).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "not stored in payload tenant");
    let (s, _, list_b) = get_json(&token_b, &format!("/api/v1/cdr?q={caller}")).await;
    assert_eq!(s, StatusCode::OK, "tenant b list: {list_b}");
    assert_eq!(list_b["total"], 0, "tenant b poisoned: {list_b}");

    // Basic FS service path (nil tenant claim) still resolves payload domain.
    let domain_c = uuid::Uuid::now_v7().to_string();
    let token_c = mint_token(&domain_c, "tester", &["superadmin"]);
    let _ = create_cdr(
        &token_c,
        serde_json::json!({"destination_number": "seed-c"}),
    )
    .await;
    let caller_c = uniq_num("62");
    let xml_c = format!(
        "<cdr><variables>\
         <variable name=\"domain_uuid\" value=\"{domain_c}\"/>\
         <variable name=\"caller_id_number\" value=\"{caller_c}\"/>\
         <variable name=\"destination_number\" value=\"63\"/>\
         <variable name=\"hangup_cause\" value=\"NORMAL_CLEARING\"/>\
         </variables></cdr>"
    );
    let app = pbx_api::test_app();
    let res = app
        .oneshot(
            Request::post("/api/v1/cdr/import")
                .header("authorization", basic_header())
                .header("content-type", "application/xml")
                .body(Body::from(xml_c))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 64)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let uuid_c = v["cdr_uuid"].as_str().expect("uuid_c").to_owned();
    let (s, _, _) = get_json(&token_c, &format!("/api/v1/cdr/{uuid_c}")).await;
    assert_eq!(s, StatusCode::OK, "basic FS payload domain resolved");
}
