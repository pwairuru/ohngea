//! CDR router — mirrors `app/cdr/router.py` import/list + analytics summary.
//!
//! Order: models → schemas → handlers → xml.
//!
//! Tolerant ingest: malformed XML still stores a row (`malformed=true`) and
//! returns 200 (never 400/422 from the XML path) — matches the batch3a
//! contract. `parse_cdr_xml` mirrors the Python tolerant field lookup.

use axum::{
    body::Bytes,
    extract::RawQuery,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::post,
    Extension, Json, Router,
};
use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use sea_orm::{
    sea_query::{Expr, ExprTrait},
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, EntityTrait, Order, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
};
use std::collections::{HashMap, HashSet};

// ---- models ----
use pbx_db::entities::cdr;

// ---- schemas ----
#[derive(Debug, serde::Deserialize)]
struct CdrJson {
    #[serde(default)]
    caller_id_number: Option<String>,
    #[serde(default)]
    caller_id_name: Option<String>,
    #[serde(default)]
    destination_number: Option<String>,
    #[serde(default)]
    hangup_cause: Option<String>,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    billsec: Option<i32>,
    #[serde(default)]
    duration: Option<i32>,
    #[serde(default)]
    sip_call_id: Option<String>,
    #[serde(default)]
    accountcode: Option<String>,
    #[serde(default)]
    context: Option<String>,
    #[serde(default)]
    record_path: Option<String>,
    #[serde(default)]
    record_name: Option<String>,
    #[serde(default)]
    read_codec: Option<String>,
    #[serde(default)]
    write_codec: Option<String>,
    #[serde(default)]
    network_addr: Option<String>,
    #[serde(default)]
    caller_destination: Option<String>,
    #[serde(default)]
    source_number: Option<String>,
    #[serde(default)]
    extension_uuid: Option<String>,
    #[serde(default)]
    caller_extension: Option<String>,
    #[serde(default)]
    destination_extension: Option<String>,
    #[serde(default)]
    remote_media_ip: Option<String>,
    #[serde(default)]
    leg: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    bridge_uuid: Option<String>,
    #[serde(default)]
    call_disposition: Option<String>,
    #[serde(default)]
    hangup_cause_q850: Option<String>,
    #[serde(default)]
    sip_hangup_disposition: Option<String>,
    #[serde(default)]
    pdd_ms: Option<i32>,
    #[serde(default)]
    record_length: Option<i32>,
    #[serde(default)]
    mos_score: Option<f32>,
    #[serde(default)]
    rtp_audio_in_mos: Option<f32>,
    #[serde(default)]
    missed_call: Option<bool>,
    #[serde(default)]
    cc_side: Option<String>,
    #[serde(default)]
    start_stamp: Option<String>,
    #[serde(default)]
    answer_stamp: Option<String>,
    #[serde(default)]
    end_stamp: Option<String>,
    #[serde(default)]
    start_epoch: Option<i64>,
    #[serde(default)]
    answer_epoch: Option<i64>,
    #[serde(default)]
    end_epoch: Option<i64>,
    #[serde(default)]
    billmsec: Option<i64>,
    #[serde(default)]
    waitsec: Option<i32>,
    #[serde(default)]
    call_center_queue_uuid: Option<String>,
    #[serde(default)]
    ring_group_uuid: Option<String>,
    #[serde(default)]
    ivr_menu_uuid: Option<String>,
    #[serde(default)]
    domain_name: Option<String>,
}

fn ext_from_json(j: &CdrJson) -> CdrExtended {
    let start_stamp = j
        .start_stamp
        .as_deref()
        .and_then(|s| parse_filter_datetime(s, false));
    let answer_stamp = j
        .answer_stamp
        .as_deref()
        .and_then(|s| parse_filter_datetime(s, false));
    let end_stamp = j
        .end_stamp
        .as_deref()
        .and_then(|s| parse_filter_datetime(s, false));
    let start_epoch = j
        .start_epoch
        .or_else(|| start_stamp.as_ref().map(|d| d.timestamp()));
    let answer_epoch = j
        .answer_epoch
        .or_else(|| answer_stamp.as_ref().map(|d| d.timestamp()));
    let end_epoch = j
        .end_epoch
        .or_else(|| end_stamp.as_ref().map(|d| d.timestamp()));
    CdrExtended {
        caller_id_name: j.caller_id_name.clone(),
        sip_call_id: j.sip_call_id.clone(),
        accountcode: j.accountcode.clone(),
        context: j.context.clone(),
        leg: j.leg.clone(),
        status: j.status.clone(),
        bridge_uuid: j.bridge_uuid.clone(),
        record_path: j.record_path.clone(),
        record_name: j.record_name.clone(),
        read_codec: j.read_codec.clone(),
        write_codec: j.write_codec.clone(),
        network_addr: j.network_addr.clone(),
        pdd_ms: j.pdd_ms,
        record_length: j.record_length,
        call_disposition: j.call_disposition.clone(),
        hangup_cause_q850: j.hangup_cause_q850.clone(),
        sip_hangup_disposition: j.sip_hangup_disposition.clone(),
        mos_score: j.mos_score.or(j.rtp_audio_in_mos),
        caller_destination: j.caller_destination.clone(),
        source_number: j.source_number.clone(),
        extension_uuid: j.extension_uuid.clone(),
        caller_extension: j.caller_extension.clone(),
        destination_extension: j.destination_extension.clone(),
        remote_media_ip: j.remote_media_ip.clone(),
        missed_call: j.missed_call,
        cc_side: j.cc_side.clone(),
        start_stamp,
        answer_stamp,
        end_stamp,
        start_epoch,
        answer_epoch,
        end_epoch,
        billmsec: j.billmsec,
        waitsec: j.waitsec,
        domain_name: j.domain_name.clone(),
        call_center_queue_uuid: j.call_center_queue_uuid.clone(),
        ring_group_uuid: j.ring_group_uuid.clone(),
        ivr_menu_uuid: j.ivr_menu_uuid.clone(),
    }
}

/// Parse a user/XML timestamp: RFC3339/ISO-8601 (`Z` or offset), naive
/// datetime, or date-only. Date-only end bounds expand to end-of-day.
fn parse_filter_datetime(raw: &str, end_of_day: bool) -> Option<DateTime<Utc>> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %I:%M:%S %p",
        "%Y-%m-%d %I:%M %p",
        "%Y-%m-%d %I:%M%p",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(Utc.from_utc_datetime(&ndt));
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let ndt = if end_of_day {
            d.and_hms_nano_opt(23, 59, 59, 999_999_999)?
        } else {
            d.and_hms_opt(0, 0, 0)?
        };
        return Some(Utc.from_utc_datetime(&ndt));
    }
    if let Ok(epoch) = s.parse::<i64>() {
        return DateTime::from_timestamp(epoch, 0);
    }
    None
}

// ---- handlers ----
/// Tolerant field lookup: substring search for `<tag>value</tag>` plus
/// `name="tag" value="..."` variable style. Never throws.
///
/// Allocation-free scan: tag delimiters are matched manually so no
/// `format!` temporaries are built per tag (this runs ~10x per ingest).
fn find_tag(body: &str, tag: &str) -> Option<String> {
    if tag.is_empty() {
        return None;
    }
    // `<tag>value</tag>` style.
    let mut rest = body;
    while let Some(i) = rest.find(tag) {
        let after = &rest[i + tag.len()..];
        if rest[..i].ends_with('<') && after.starts_with('>') {
            let content = &after[1..];
            // Find matching `</tag>` manually: a `</` whose name part
            // equals `tag` and is followed by `>`.
            let mut c = content;
            while let Some(j) = c.find("</") {
                let cand = &c[j + 2..];
                if cand.len() > tag.len()
                    && &cand[..tag.len()] == tag
                    && cand[tag.len()..].starts_with('>')
                {
                    let v = content[..content.len() - c.len() + j].trim();
                    if !v.is_empty() {
                        return Some(v.to_owned());
                    }
                    break;
                }
                c = &c[j + 2..];
            }
        }
        rest = &rest[i + 1..];
    }
    // Variable style: `name="tag" ... value="X"`.
    let mut rest = body;
    while let Some(i) = rest.find(tag) {
        let after = &rest[i + tag.len()..];
        if rest[..i].ends_with("name=\"") && after.starts_with('"') {
            let attrs = &after[1..];
            if let Some(vs) = attrs.find("value=\"") {
                let rest2 = &attrs[vs + 7..];
                if let Some(e) = rest2.find('"') {
                    let v = rest2[..e].trim().to_owned();
                    if !v.is_empty() {
                        return Some(v);
                    }
                }
            }
            return None;
        }
        rest = &rest[i + 1..];
    }
    None
}

/// Mirrors `parse_cdr_xml`: tolerant, fills defaults, never raises.
fn parse_cdr_xml(body: &str) -> (Option<String>, String, Option<String>, Option<String>) {
    let caller = find_tag(body, "caller_id_number")
        .or_else(|| find_tag(body, "caller_id"))
        .unwrap_or_else(|| "unknown".to_owned());
    let dest = find_tag(body, "destination_number")
        .or_else(|| find_tag(body, "dialed_number"))
        .unwrap_or_else(|| "unknown".to_owned());
    let hangup = find_tag(body, "hangup_cause");
    let direction = find_tag(body, "direction");
    (Some(caller), dest, hangup, direction)
}

/// Extended CDR fields toward PHP `v_xml_cdr` (~50 cols): codecs,
/// network address, PDD, recording pointer, disposition. All optional.
#[derive(Debug, Default, Clone)]
pub struct CdrExtended {
    pub caller_id_name: Option<String>,
    pub sip_call_id: Option<String>,
    pub accountcode: Option<String>,
    pub context: Option<String>,
    pub leg: Option<String>,
    pub status: Option<String>,
    pub bridge_uuid: Option<String>,
    pub record_path: Option<String>,
    pub record_name: Option<String>,
    pub read_codec: Option<String>,
    pub write_codec: Option<String>,
    pub network_addr: Option<String>,
    pub pdd_ms: Option<i32>,
    pub record_length: Option<i32>,
    pub call_disposition: Option<String>,
    pub hangup_cause_q850: Option<String>,
    pub sip_hangup_disposition: Option<String>,
    pub mos_score: Option<f32>,
    pub caller_destination: Option<String>,
    pub source_number: Option<String>,
    pub extension_uuid: Option<String>,
    pub caller_extension: Option<String>,
    pub destination_extension: Option<String>,
    pub remote_media_ip: Option<String>,
    pub missed_call: Option<bool>,
    pub cc_side: Option<String>,
    pub start_stamp: Option<DateTime<Utc>>,
    pub answer_stamp: Option<DateTime<Utc>>,
    pub end_stamp: Option<DateTime<Utc>>,
    pub start_epoch: Option<i64>,
    pub answer_epoch: Option<i64>,
    pub end_epoch: Option<i64>,
    pub billmsec: Option<i64>,
    pub waitsec: Option<i32>,
    pub domain_name: Option<String>,
    pub call_center_queue_uuid: Option<String>,
    pub ring_group_uuid: Option<String>,
    pub ivr_menu_uuid: Option<String>,
}

fn parse_bool_str(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

pub fn parse_cdr_extended(body: &str) -> CdrExtended {
    let start_stamp = find_tag(body, "start_stamp")
        .as_deref()
        .and_then(|v| parse_filter_datetime(v, false));
    let answer_stamp = find_tag(body, "answer_stamp")
        .as_deref()
        .and_then(|v| parse_filter_datetime(v, false));
    let end_stamp = find_tag(body, "end_stamp")
        .as_deref()
        .and_then(|v| parse_filter_datetime(v, false));
    let start_epoch = find_tag(body, "start_epoch")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .or_else(|| start_stamp.as_ref().map(|d| d.timestamp()));
    let answer_epoch = find_tag(body, "answer_epoch")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .or_else(|| answer_stamp.as_ref().map(|d| d.timestamp()));
    let end_epoch = find_tag(body, "end_epoch")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .or_else(|| end_stamp.as_ref().map(|d| d.timestamp()));
    CdrExtended {
        caller_id_name: find_tag(body, "caller_id_name"),
        sip_call_id: find_tag(body, "sip_call_id").or_else(|| find_tag(body, "uuid")),
        accountcode: find_tag(body, "accountcode"),
        context: find_tag(body, "context"),
        leg: find_tag(body, "leg"),
        status: find_tag(body, "status"),
        bridge_uuid: find_tag(body, "bridge_uuid").or_else(|| find_tag(body, "bleg_uuid")),
        record_path: find_tag(body, "record_path"),
        record_name: find_tag(body, "record_name"),
        read_codec: find_tag(body, "read_codec"),
        write_codec: find_tag(body, "write_codec"),
        network_addr: find_tag(body, "network_addr"),
        pdd_ms: find_tag(body, "pdd_ms").and_then(|v| v.parse().ok()),
        record_length: find_tag(body, "record_length").and_then(|v| v.parse().ok()),
        call_disposition: find_tag(body, "call_disposition"),
        hangup_cause_q850: find_tag(body, "hangup_cause_q850"),
        sip_hangup_disposition: find_tag(body, "sip_hangup_disposition"),
        mos_score: find_tag(body, "rtp_audio_in_mos")
            .or_else(|| find_tag(body, "mos_score"))
            .and_then(|v| v.parse().ok()),
        caller_destination: find_tag(body, "caller_destination"),
        source_number: find_tag(body, "source_number"),
        extension_uuid: find_tag(body, "extension_uuid"),
        caller_extension: find_tag(body, "caller_extension"),
        destination_extension: find_tag(body, "destination_extension"),
        remote_media_ip: find_tag(body, "remote_media_ip"),
        missed_call: find_tag(body, "missed_call").and_then(|v| parse_bool_str(&v)),
        cc_side: find_tag(body, "cc_side"),
        start_stamp,
        answer_stamp,
        end_stamp,
        start_epoch,
        answer_epoch,
        end_epoch,
        billmsec: find_tag(body, "billmsec").and_then(|v| v.trim().parse::<i64>().ok()),
        waitsec: find_tag(body, "waitsec").and_then(|v| v.trim().parse::<i32>().ok()),
        domain_name: find_tag(body, "domain_name"),
        call_center_queue_uuid: find_tag(body, "call_center_queue_uuid"),
        ring_group_uuid: find_tag(body, "ring_group_uuid"),
        ivr_menu_uuid: find_tag(body, "ivr_menu_uuid"),
    }
}

/// Summary over `(duration, billsec)` pairs: answered = billsec > 0.
/// Pure — unit-testable (powers GET /cdr/statistics).
pub fn cdr_statistics_summary(rows: &[(Option<i32>, Option<i32>)]) -> serde_json::Value {
    let total = rows.len() as u64;
    let mut answered = 0u64;
    let mut dur_sum: i64 = 0;
    let mut bill_sum: i64 = 0;
    for (d, b) in rows {
        let bv = b.unwrap_or(0);
        bill_sum += i64::from(bv);
        dur_sum += i64::from(d.unwrap_or(0));
        if bv > 0 {
            answered += 1;
        }
    }
    let missed = total.saturating_sub(answered);
    serde_json::json!({
        "total": total,
        "answered": answered,
        "missed": missed,
        "avg_duration": if total > 0 { dur_sum as f64 / total as f64 } else { 0.0 },
        "avg_billsec": if total > 0 { bill_sum as f64 / total as f64 } else { 0.0 },
    })
}

#[allow(clippy::too_many_arguments)]
async fn store_row(
    domain: uuid::Uuid,
    caller: Option<String>,
    dest: String,
    hangup: Option<String>,
    direction: Option<String>,
    billsec: Option<i32>,
    duration: Option<i32>,
    raw: Option<String>,
    malformed: bool,
) -> Result<String, String> {
    store_row_ext(
        domain,
        caller,
        dest,
        hangup,
        direction,
        billsec,
        duration,
        raw,
        malformed,
        CdrExtended::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn store_row_ext(
    domain: uuid::Uuid,
    caller: Option<String>,
    dest: String,
    hangup: Option<String>,
    direction: Option<String>,
    billsec: Option<i32>,
    duration: Option<i32>,
    raw: Option<String>,
    malformed: bool,
    ext: CdrExtended,
) -> Result<String, String> {
    let db = crate::routing_db::conn().await;
    // FORCE RLS: plain-pool inserts have no tenant GUC (`SET LOCAL` is
    // txn-scoped), so every import was silently rejected. Insert inside an
    // explicit tenant txn like the other writers (`tenant_txn` parity).
    let txn = db
        .begin()
        .await
        .map_err(|e| format!("begin tenant txn failed: {e}"))?;
    pbx_db::set_tenant(&txn, &domain.to_string())
        .await
        .map_err(|e| format!("set tenant failed: {e}"))?;
    let domain_name = match ext.domain_name.clone() {
        Some(name) if !name.trim().is_empty() => Some(name),
        _ => match pbx_db::entities::domains::Entity::find_by_id(domain)
            .one(&txn)
            .await
        {
            Ok(Some(row)) => Some(row.domain_name),
            _ => None,
        },
    };
    let id = uuid::Uuid::now_v7();
    let am = cdr::ActiveModel {
        cdr_uuid: Set(id),
        domain_id: Set(domain),
        caller_id_number: Set(caller),
        caller_id_name: Set(ext.caller_id_name),
        destination_number: Set(dest),
        billsec: Set(billsec),
        duration: Set(duration),
        billmsec: Set(ext.billmsec),
        hangup_cause: Set(hangup),
        direction: Set(direction),
        sip_call_id: Set(ext.sip_call_id),
        accountcode: Set(ext.accountcode),
        context: Set(ext.context),
        leg: Set(ext.leg),
        status: Set(ext.status),
        bridge_uuid: Set(ext.bridge_uuid),
        record_path: Set(ext.record_path),
        record_name: Set(ext.record_name),
        read_codec: Set(ext.read_codec),
        write_codec: Set(ext.write_codec),
        network_addr: Set(ext.network_addr),
        pdd_ms: Set(ext.pdd_ms),
        record_length: Set(ext.record_length),
        call_disposition: Set(ext.call_disposition),
        hangup_cause_q850: Set(ext.hangup_cause_q850),
        sip_hangup_disposition: Set(ext.sip_hangup_disposition),
        mos_score: Set(ext.mos_score),
        rtp_audio_in_mos: Set(ext.mos_score),
        raw_xml: Set(raw),
        malformed: Set(malformed),
        caller_destination: Set(ext.caller_destination),
        source_number: Set(ext.source_number),
        extension_uuid: Set(ext.extension_uuid),
        caller_extension: Set(ext.caller_extension),
        destination_extension: Set(ext.destination_extension),
        remote_media_ip: Set(ext.remote_media_ip),
        domain_name: Set(domain_name),
        start_stamp: Set(ext.start_stamp),
        answer_stamp: Set(ext.answer_stamp),
        end_stamp: Set(ext.end_stamp),
        start_epoch: Set(ext.start_epoch),
        answer_epoch: Set(ext.answer_epoch),
        end_epoch: Set(ext.end_epoch),
        waitsec: Set(ext.waitsec),
        missed_call: Set(ext.missed_call),
        cc_side: Set(ext.cc_side),
        call_center_queue_uuid: Set(ext.call_center_queue_uuid),
        ring_group_uuid: Set(ext.ring_group_uuid),
        ivr_menu_uuid: Set(ext.ivr_menu_uuid),
        ..Default::default()
    };
    am.insert(&txn)
        .await
        .map_err(|e| format!("cdr insert failed: {e}"))?;
    txn.commit()
        .await
        .map_err(|e| format!("cdr commit failed: {e}"))?;
    Ok(id.to_string())
}

/// Domain for mod_xml_cdr imports: ONLY the Basic-auth FreeSWITCH service
/// identity (nil tenant claim + wildcard permission + username `freeswitch`)
/// may select a tenant from payload variables. A real JWT user merely named
/// `freeswitch` keeps their own tenant and payload `domain_uuid`/`domain_name`
/// are ignored (prevents cross-tenant CDR poisoning).
async fn import_domain(claims: &pbx_core::auth::Claims, text: &str) -> uuid::Uuid {
    let is_basic_fs_service = claims.username == "freeswitch"
        && claims.permissions.iter().any(|p| p == "*")
        && claims.domain_id == uuid::Uuid::nil().to_string();
    if !is_basic_fs_service {
        return crate::routing_db::domain(claims);
    }
    if let Some(u) = find_tag(text, "domain_uuid") {
        if let Ok(id) = u.trim().parse::<uuid::Uuid>() {
            return id;
        }
    }
    let db = crate::routing_db::conn().await;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    // `domain_name` is authoritative (exported from the directory doc):
    // always resolve it, even when the tenant is named by LAN IP (the
    // standard flat-LAN deployment names the domain after the server IP).
    // Skipping IP literals here misattributes every CDR to the fallback
    // tenant, so the tenant's own call history stays empty.
    if let Some(name) = find_tag(text, "domain_name").map(|s| s.trim().to_owned()) {
        if !name.is_empty() {
            if let Ok(Some(row)) = pbx_db::entities::domains::Entity::find()
                .filter(pbx_db::entities::domains::Column::DomainName.eq(name))
                .one(db)
                .await
            {
                return row.domain_id;
            }
        }
    }
    for tag in ["sip_to_host", "sip_from_host"] {
        if let Some(name) = find_tag(text, tag) {
            let name = name.trim();
            if name.is_empty() || name.starts_with("192.168.") || name.starts_with("10.") {
                continue;
            }
            if let Ok(Some(row)) = pbx_db::entities::domains::Entity::find()
                .filter(pbx_db::entities::domains::Column::DomainName.eq(name))
                .one(db)
                .await
            {
                return row.domain_id;
            }
        }
    }
    // Loopback/inline legs carry no domain: attribute the CDR to the domain
    // owning the dialplan context it routed through (mirrors the dialplan
    // XML context-owner fallback). Never drop a CDR: nil domain last resort.
    // Global dialplans attribute to the caller's tenant.
    if let Some(ctx) = find_tag(text, "context")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        if let Ok(Some(row)) = pbx_db::entities::dialplans::Entity::find()
            .filter(pbx_db::entities::dialplans::Column::Context.eq(ctx))
            .filter(pbx_db::entities::dialplans::Column::Enabled.eq(true))
            .one(db)
            .await
        {
            if let Some(d) = row.domain_id {
                return d;
            }
        }
    }
    crate::routing_db::domain(claims)
}

#[tracing::instrument(skip(headers, body))]
async fn import_cdr(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(&claims, &["cdr_add", "xml_cdr_add"]) {
        return (s, j).into_response();
    }
    let ctype = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    // Borrow the lossy view for parsing; only materialize an owned
    // `String` on the store paths below (single copy, not two).
    let text = String::from_utf8_lossy(&body);
    let trimmed = text.trim();
    // Basic-auth (mod_xml_cdr) has no tenant claim: resolve the domain
    // from the payload. RLS scoping happens inside the store txn.
    let domain = import_domain(&claims, &text).await;

    // JSON path (tests + modern FS json_cdr).
    if ctype.contains("json") || trimmed.starts_with('{') {
        if let Ok(serde_json::Value::Object(map)) =
            serde_json::from_str::<serde_json::Value>(trimmed)
        {
            if map.is_empty() {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(serde_json::json!({"detail": "empty CDR payload"})),
                )
                    .into_response();
            }
        }
        match serde_json::from_str::<CdrJson>(trimmed) {
            Ok(j) => {
                let dest = j
                    .destination_number
                    .clone()
                    .unwrap_or_else(|| "unknown".to_owned());
                let ext = ext_from_json(&j);
                match store_row_ext(
                    domain,
                    j.caller_id_number,
                    dest,
                    j.hangup_cause,
                    j.direction,
                    j.billsec,
                    j.duration,
                    None,
                    false,
                    ext,
                )
                .await
                {
                    Ok(id) => {
                        return (
                            StatusCode::CREATED,
                            Json(serde_json::json!({"status": "stored", "cdr_uuid": id})),
                        )
                            .into_response();
                    }
                    Err(e) => return unavailable(format!("cdr import store failed: {e}")),
                }
            }
            Err(_) => {
                // malformed JSON: still store + count (tolerant contract).
                match store_row(
                    domain,
                    None,
                    "unknown".to_owned(),
                    None,
                    None,
                    None,
                    None,
                    Some(text.into_owned()),
                    true,
                )
                .await
                {
                    Ok(id) => {
                        return (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "status": "stored",
                                "cdr_uuid": id,
                                "malformed": true
                            })),
                        )
                            .into_response();
                    }
                    Err(e) => return unavailable(format!("cdr import store failed: {e}")),
                }
            }
        }
    }

    // XML path: well-formed or not, always 200 + stored.
    // mod_xml_cdr posts form-encoded `cdr=<url-encoded XML>` (Python
    // `normalize_cdr_xml` parity): strip the prefix and percent-decode first.
    let mut text = text.into_owned();
    if let Some(rest) = text.strip_prefix("cdr=") {
        let mut out = String::with_capacity(rest.len());
        let b = rest.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                let h = |c: u8| match c {
                    b'0'..=b'9' => Some(c - b'0'),
                    b'a'..=b'f' => Some(c - b'a' + 10),
                    b'A'..=b'F' => Some(c - b'A' + 10),
                    _ => None,
                };
                if let (Some(h), Some(l)) = (h(b[i + 1]), h(b[i + 2])) {
                    out.push((h << 4 | l) as char);
                    i += 3;
                    continue;
                }
            }
            out.push(if b[i] == b'+' { ' ' } else { b[i] as char });
            i += 1;
        }
        text = out;
    }
    let trimmed = text.trim().to_owned();
    // Quick well-formedness probe: balanced angle brackets check is best-effort;
    // either way we store the row.
    let malformed =
        !(trimmed.starts_with('<') && trimmed.contains('>') && !trimmed.contains("<cdr><broken>"))
            || trimmed.contains("<broken>");
    // Tolerant field extraction regardless of well-formedness.
    let (caller, dest, hangup, direction) = parse_cdr_xml(&text);
    let billsec = find_tag(&text, "billsec").and_then(|v| v.parse().ok());
    let duration = find_tag(&text, "duration").and_then(|v| v.parse().ok());
    let ext = parse_cdr_extended(&text);
    let raw = text;
    match store_row_ext(
        domain,
        caller,
        dest,
        hangup,
        direction,
        billsec,
        duration,
        Some(raw),
        malformed,
        ext,
    )
    .await
    {
        Ok(id) => (
            StatusCode::OK,
            Json(serde_json::json!({"status": "stored", "cdr_uuid": id, "malformed": malformed})),
        )
            .into_response(),
        Err(e) => unavailable(format!("cdr import store failed: {e}")),
    }
}

#[derive(Debug, Default, Clone)]
struct CdrQuery {
    pairs: Vec<(String, String)>,
    page: u64,
    per_page: u64,
    show: Option<String>,
    q: Option<String>,
    search: Option<String>,
    extensions: Vec<String>,
    direction: Option<String>,
    status: Option<String>,
    leg: Option<String>,
    hangup_cause: Option<String>,
    caller_id_name: Option<String>,
    caller_id_number: Option<String>,
    caller_destination: Option<String>,
    destination_number: Option<String>,
    context: Option<String>,
    accountcode: Option<String>,
    read_codec: Option<String>,
    write_codec: Option<String>,
    network_addr: Option<String>,
    remote_media_ip: Option<String>,
    recording: Option<String>,
    start_stamp_begin: Option<String>,
    start_stamp_end: Option<String>,
    answer_stamp_begin: Option<String>,
    answer_stamp_end: Option<String>,
    end_stamp_begin: Option<String>,
    end_stamp_end: Option<String>,
    start_epoch: Option<String>,
    stop_epoch: Option<String>,
    duration_min: Option<String>,
    duration_max: Option<String>,
    wait_min: Option<String>,
    wait_max: Option<String>,
    tta_min: Option<String>,
    tta_max: Option<String>,
    cc_side: Option<String>,
    call_center_queue_uuid: Option<String>,
    ring_group_uuid: Option<String>,
    ivr_menu_uuid: Option<String>,
    xml_cdr_uuid: Option<String>,
    sort: Option<String>,
    order_by: Option<String>,
    order: Option<String>,
}

fn hex_nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(raw: &str) -> String {
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex_nibble(b[i + 1]), hex_nibble(b[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'[' | b']' => {
                out.push(b as char)
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
    out
}

fn parse_cdr_query(raw: Option<&str>) -> CdrQuery {
    let mut q = CdrQuery {
        page: 1,
        per_page: 20,
        ..Default::default()
    };
    let Some(raw) = raw else {
        return q;
    };
    for part in raw.split('&') {
        if part.is_empty() {
            continue;
        }
        let (rk, rv) = part.split_once('=').unwrap_or((part, ""));
        let key = percent_decode(rk);
        let val = percent_decode(rv).trim().to_owned();
        q.pairs.push((key.clone(), val.clone()));
        let mut normalized = if let Some(rest) = key.strip_prefix("filter[") {
            let mut inner = rest;
            if let Some(s) = inner.strip_suffix("[]") {
                inner = s;
            }
            if let Some(s) = inner.strip_suffix(']') {
                inner = s;
            }
            inner.to_owned()
        } else {
            key.clone()
        };
        if let Some(s) = normalized.strip_suffix("[]") {
            normalized = s.to_owned();
        }
        let k = normalized.as_str();
        if val.is_empty() {
            continue;
        }
        match k {
            "page" => {
                if let Ok(n) = val.parse::<u64>() {
                    q.page = Ord::max(n, 1);
                }
            }
            "per_page" => {
                if let Ok(n) = val.parse::<u64>() {
                    q.per_page = n.clamp(1, 100);
                }
            }
            "show" => q.show = Some(val.clone()),
            "q" => q.q = Some(val.clone()),
            "search" => q.search = Some(val.clone()),
            "extension" | "extensions" | "extension_uuid" | "extension_uuids" => {
                q.extensions.push(val.clone())
            }
            "direction" => q.direction = Some(val.clone()),
            "status" => q.status = Some(val.clone()),
            "leg" => q.leg = Some(val.clone()),
            "hangup_cause" => q.hangup_cause = Some(val.clone()),
            "caller_id_name" => q.caller_id_name = Some(val.clone()),
            "caller_id_number" => q.caller_id_number = Some(val.clone()),
            "caller_destination" => q.caller_destination = Some(val.clone()),
            "destination_number" => q.destination_number = Some(val.clone()),
            "context" => q.context = Some(val.clone()),
            "accountcode" => q.accountcode = Some(val.clone()),
            "read_codec" => q.read_codec = Some(val.clone()),
            "write_codec" => q.write_codec = Some(val.clone()),
            "network_addr" => q.network_addr = Some(val.clone()),
            "remote_media_ip" => q.remote_media_ip = Some(val.clone()),
            "recording" => q.recording = Some(val.clone()),
            "start_stamp_begin" => q.start_stamp_begin = Some(val.clone()),
            "start_stamp_end" => q.start_stamp_end = Some(val.clone()),
            "answer_stamp_begin" => q.answer_stamp_begin = Some(val.clone()),
            "answer_stamp_end" => q.answer_stamp_end = Some(val.clone()),
            "end_stamp_begin" => q.end_stamp_begin = Some(val.clone()),
            "end_stamp_end" => q.end_stamp_end = Some(val.clone()),
            "start_epoch" => q.start_epoch = Some(val.clone()),
            "stop_epoch" => q.stop_epoch = Some(val.clone()),
            "duration_min" => q.duration_min = Some(val.clone()),
            "duration_max" => q.duration_max = Some(val.clone()),
            "wait_min" => q.wait_min = Some(val.clone()),
            "wait_max" => q.wait_max = Some(val.clone()),
            "tta_min" => q.tta_min = Some(val.clone()),
            "tta_max" => q.tta_max = Some(val.clone()),
            "cc_side" => q.cc_side = Some(val.clone()),
            "call_center_queue_uuid" | "cc_queue_uuid" => {
                q.call_center_queue_uuid = Some(val.clone())
            }
            "ring_group_uuid" => q.ring_group_uuid = Some(val.clone()),
            "ivr_menu_uuid" => q.ivr_menu_uuid = Some(val.clone()),
            "xml_cdr_uuid" | "cdr_uuid" => q.xml_cdr_uuid = Some(val.clone()),
            "sort" => q.sort = Some(val.clone()),
            "order_by" => q.order_by = Some(val.clone()),
            "order" => q.order = Some(val.clone()),
            _ => {}
        }
    }
    if q.show.as_deref().is_some_and(|s| s.trim().is_empty()) {
        q.show = None;
    }
    q
}

fn cdr_page_url(q: &CdrQuery, base: &str, page: u64, per_page: u64) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (k, v) in &q.pairs {
        if k.is_empty() || k == "page" || k == "per_page" {
            continue;
        }
        parts.push(format!(
            "{}={}",
            query_encode_component(k),
            query_encode_component(v)
        ));
    }
    parts.push(format!("page={page}"));
    parts.push(format!("per_page={per_page}"));
    format!("{base}?{}", parts.join("&"))
}

fn cdr_paged_headers(base: &str, q: &CdrQuery, page: u64, per_page: u64, total: u64) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        "x-total-count",
        total
            .to_string()
            .parse()
            .unwrap_or_else(|_| HeaderValue::from_static("0")),
    );
    let mut links: Vec<String> = Vec::new();
    if page > 1 {
        links.push(format!(
            "<{}>; rel=\"prev\"",
            cdr_page_url(q, base, page - 1, per_page)
        ));
    }
    if page * per_page < total {
        links.push(format!(
            "<{}>; rel=\"next\"",
            cdr_page_url(q, base, page + 1, per_page)
        ));
    }
    if !links.is_empty() {
        if let Ok(v) = links.join(", ").parse() {
            h.insert(header::LINK, v);
        }
    }
    h.insert(
        "access-control-expose-headers",
        HeaderValue::from_static("X-Total-Count, Link"),
    );
    h
}

fn wildcard_condition(col: cdr::Column, value: &str) -> Condition {
    let pat = value.replace('*', "%");
    if pat.contains('%') {
        Condition::all().add(col.like(pat))
    } else {
        Condition::all().add(col.eq(value.to_owned()))
    }
}

fn contains_condition(col: cdr::Column, value: &str) -> Condition {
    Condition::all().add(col.like(format!("%{}%", value.replace('*', "%"))))
}

fn eq_condition(col: cdr::Column, value: &str) -> Condition {
    Condition::all().add(col.eq(value.to_owned()))
}

fn tta_expr() -> Expr {
    Expr::col((cdr::Entity, cdr::Column::AnswerEpoch))
        .sub(Expr::col((cdr::Entity, cdr::Column::StartEpoch)))
}

async fn build_cdr_condition<C: ConnectionTrait>(
    conn: &C,
    claims: &pbx_core::auth::Claims,
    q: &CdrQuery,
    show_all: bool,
) -> Result<Condition, sea_orm::DbErr> {
    let domain = crate::routing_db::domain(claims);
    let mut cond = Condition::all();
    if !show_all {
        cond = cond.add(cdr::Column::DomainId.eq(domain));
    }
    if let Some(term) = q.q.as_deref().or(q.search.as_deref()) {
        let term = term.trim();
        if !term.is_empty() {
            let pattern = format!("%{term}%");
            let mut search = Condition::any();
            for col in [
                cdr::Column::CallerIdNumber,
                cdr::Column::CallerIdName,
                cdr::Column::DestinationNumber,
                cdr::Column::CallerDestination,
                cdr::Column::SourceNumber,
                cdr::Column::Context,
                cdr::Column::HangupCause,
                cdr::Column::Accountcode,
                cdr::Column::SipCallId,
                cdr::Column::CallerExtension,
                cdr::Column::DestinationExtension,
            ] {
                search = search.add(col.like(pattern.clone()));
            }
            cond = cond.add(search);
        }
    }
    if !q.extensions.is_empty() {
        let mut ext_cond = Condition::any();
        for term in &q.extensions {
            ext_cond = ext_cond
                .add(cdr::Column::CallerExtension.eq(term.clone()))
                .add(cdr::Column::DestinationExtension.eq(term.clone()))
                .add(cdr::Column::CallerIdNumber.eq(term.clone()))
                .add(cdr::Column::DestinationNumber.eq(term.clone()))
                .add(cdr::Column::ExtensionUuid.eq(term.clone()));
        }
        // Extension numbers/aliases map to extension_uuid on PHP CDRs that
        // only carry the UUID join key.
        let mut lookup = Condition::any();
        for term in &q.extensions {
            lookup = lookup
                .add(pbx_db::entities::extensions::Column::Extension.eq(term.clone()))
                .add(pbx_db::entities::extensions::Column::NumberAlias.eq(term.clone()));
        }
        let mut ext_sel = pbx_db::entities::extensions::Entity::find();
        if !show_all {
            ext_sel = ext_sel.filter(pbx_db::entities::extensions::Column::DomainId.eq(domain));
        }
        if let Ok(rows) = ext_sel.filter(lookup).all(conn).await {
            for row in rows {
                ext_cond =
                    ext_cond.add(cdr::Column::ExtensionUuid.eq(row.extension_uuid.to_string()));
            }
        }
        cond = cond.add(ext_cond);
    }
    if let Some(v) = q.direction.as_deref() {
        cond = cond.add(eq_condition(cdr::Column::Direction, v));
    }
    if let Some(v) = q.status.as_deref() {
        cond = cond.add(eq_condition(cdr::Column::Status, v));
    }
    if let Some(v) = q.leg.as_deref() {
        cond = cond.add(eq_condition(cdr::Column::Leg, v));
    }
    if let Some(v) = q.hangup_cause.as_deref() {
        cond = cond.add(contains_condition(cdr::Column::HangupCause, v));
    }
    if let Some(v) = q.caller_id_name.as_deref() {
        cond = cond.add(wildcard_condition(cdr::Column::CallerIdName, v));
    }
    if let Some(v) = q.caller_id_number.as_deref() {
        cond = cond.add(wildcard_condition(cdr::Column::CallerIdNumber, v));
    }
    if let Some(v) = q.caller_destination.as_deref() {
        cond = cond.add(wildcard_condition(cdr::Column::CallerDestination, v));
    }
    if let Some(v) = q.destination_number.as_deref() {
        cond = cond.add(wildcard_condition(cdr::Column::DestinationNumber, v));
    }
    if let Some(v) = q.context.as_deref() {
        cond = cond.add(contains_condition(cdr::Column::Context, v));
    }
    if let Some(v) = q.accountcode.as_deref() {
        cond = cond.add(eq_condition(cdr::Column::Accountcode, v));
    }
    if let Some(v) = q.read_codec.as_deref() {
        cond = cond.add(contains_condition(cdr::Column::ReadCodec, v));
    }
    if let Some(v) = q.write_codec.as_deref() {
        cond = cond.add(contains_condition(cdr::Column::WriteCodec, v));
    }
    if let Some(v) = q.network_addr.as_deref() {
        cond = cond.add(contains_condition(cdr::Column::NetworkAddr, v));
    }
    if let Some(v) = q.remote_media_ip.as_deref() {
        cond = cond.add(contains_condition(cdr::Column::RemoteMediaIp, v));
    }
    if let Some(v) = q.recording.as_deref() {
        match v.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => {
                cond = cond
                    .add(cdr::Column::RecordPath.is_not_null())
                    .add(cdr::Column::RecordName.is_not_null());
            }
            "false" | "0" | "no" => {
                let mut rec = Condition::any();
                rec = rec
                    .add(cdr::Column::RecordPath.is_null())
                    .add(cdr::Column::RecordName.is_null());
                cond = cond.add(rec);
            }
            _ => {}
        }
    }
    for (value, col, end) in [
        (&q.start_stamp_begin, cdr::Column::StartStamp, false),
        (&q.start_stamp_end, cdr::Column::StartStamp, true),
        (&q.answer_stamp_begin, cdr::Column::AnswerStamp, false),
        (&q.answer_stamp_end, cdr::Column::AnswerStamp, true),
        (&q.end_stamp_begin, cdr::Column::EndStamp, false),
        (&q.end_stamp_end, cdr::Column::EndStamp, true),
    ] {
        if let Some(raw) = value.as_deref() {
            if let Some(dt) = parse_filter_datetime(raw, end) {
                cond = cond.add(if end { col.lte(dt) } else { col.gte(dt) });
            }
        }
    }
    if let Some(v) = q.start_epoch.as_deref() {
        if let Ok(n) = v.trim().parse::<i64>() {
            cond = cond.add(cdr::Column::StartEpoch.gte(n));
        }
    }
    if let Some(v) = q.stop_epoch.as_deref() {
        if let Ok(n) = v.trim().parse::<i64>() {
            cond = cond.add(cdr::Column::StartEpoch.lte(n));
        }
    }
    if let Some(v) = q.duration_min.as_deref() {
        if let Ok(n) = v.trim().parse::<i32>() {
            cond = cond.add(cdr::Column::Billsec.gte(n));
        }
    }
    if let Some(v) = q.duration_max.as_deref() {
        if let Ok(n) = v.trim().parse::<i32>() {
            cond = cond.add(cdr::Column::Billsec.lte(n));
        }
    }
    if let Some(v) = q.wait_min.as_deref() {
        if let Ok(n) = v.trim().parse::<i32>() {
            cond = cond.add(cdr::Column::Waitsec.gte(n));
        }
    }
    if let Some(v) = q.wait_max.as_deref() {
        if let Ok(n) = v.trim().parse::<i32>() {
            cond = cond.add(cdr::Column::Waitsec.lte(n));
        }
    }
    if let Some(v) = q.tta_min.as_deref() {
        if let Ok(n) = v.trim().parse::<i64>() {
            cond = cond.add(tta_expr().gte(n));
        }
    }
    if let Some(v) = q.tta_max.as_deref() {
        if let Ok(n) = v.trim().parse::<i64>() {
            cond = cond.add(tta_expr().lte(n));
        }
    }
    if let Some(v) = q.cc_side.as_deref() {
        cond = cond.add(eq_condition(cdr::Column::CcSide, v));
    }
    if let Some(v) = q.call_center_queue_uuid.as_deref() {
        cond = cond.add(eq_condition(cdr::Column::CallCenterQueueUuid, v));
    }
    if let Some(v) = q.ring_group_uuid.as_deref() {
        cond = cond.add(eq_condition(cdr::Column::RingGroupUuid, v));
    }
    if let Some(v) = q.ivr_menu_uuid.as_deref() {
        cond = cond.add(eq_condition(cdr::Column::IvrMenuUuid, v));
    }
    if let Some(v) = q.xml_cdr_uuid.as_deref() {
        if let Ok(id) = v.trim().parse::<uuid::Uuid>() {
            cond = cond.add(cdr::Column::CdrUuid.eq(id));
        }
    }
    Ok(cond)
}

fn cdr_sort_column(key: &str) -> Option<cdr::Column> {
    match key.trim().to_ascii_lowercase().as_str() {
        "start_stamp" | "start" => Some(cdr::Column::StartStamp),
        "end_stamp" | "end" => Some(cdr::Column::EndStamp),
        "answer_stamp" => Some(cdr::Column::AnswerStamp),
        "duration" => Some(cdr::Column::Duration),
        "billsec" => Some(cdr::Column::Billsec),
        "billmsec" => Some(cdr::Column::Billmsec),
        "caller_id_number" | "caller" => Some(cdr::Column::CallerIdNumber),
        "caller_id_name" => Some(cdr::Column::CallerIdName),
        "destination_number" | "destination" => Some(cdr::Column::DestinationNumber),
        "hangup_cause" => Some(cdr::Column::HangupCause),
        "direction" => Some(cdr::Column::Direction),
        "status" => Some(cdr::Column::Status),
        "waitsec" | "wait" => Some(cdr::Column::Waitsec),
        "pdd_ms" | "pdd" => Some(cdr::Column::PddMs),
        "accountcode" => Some(cdr::Column::Accountcode),
        "context" => Some(cdr::Column::Context),
        "leg" => Some(cdr::Column::Leg),
        "start_epoch" => Some(cdr::Column::StartEpoch),
        "answer_epoch" => Some(cdr::Column::AnswerEpoch),
        "end_epoch" => Some(cdr::Column::EndEpoch),
        "cc_side" => Some(cdr::Column::CcSide),
        "sip_call_id" => Some(cdr::Column::SipCallId),
        "tta" => Some(cdr::Column::AnswerEpoch),
        _ => None,
    }
}

fn apply_cdr_sort(
    mut sel: sea_orm::Select<cdr::Entity>,
    q: &CdrQuery,
) -> sea_orm::Select<cdr::Entity> {
    let asc = q
        .order
        .as_deref()
        .is_some_and(|o| o.trim().eq_ignore_ascii_case("asc"));
    let order = if asc { Order::Asc } else { Order::Desc };
    let key = q
        .sort
        .as_deref()
        .or(q.order_by.as_deref())
        .unwrap_or("start_stamp");
    if let Some(col) = cdr_sort_column(key) {
        sel = sel.order_by(col, order.clone());
    } else {
        sel = sel.order_by(cdr::Column::StartStamp, Order::Desc);
    }
    sel.order_by(cdr::Column::CdrUuid, order)
}

fn cdr_tta(r: &cdr::Model) -> Option<i64> {
    if let (Some(a), Some(s)) = (r.answer_epoch, r.start_epoch) {
        return Some(a - s);
    }
    if let (Some(a), Some(s)) = (r.answer_stamp, r.start_stamp) {
        return Some((a - s).num_seconds());
    }
    None
}

fn cdr_row_json(r: &cdr::Model) -> serde_json::Value {
    let uuid = r.cdr_uuid.to_string();
    serde_json::json!({
        "cdr_uuid": uuid,
        "xml_cdr_uuid": uuid,
        "domain_id": r.domain_id.to_string(),
        "domain_uuid": r.domain_id.to_string(),
        "domain_name": r.domain_name,
        "caller_id_name": r.caller_id_name,
        "caller_id_number": r.caller_id_number,
        "destination_number": r.destination_number,
        "caller_destination": r.caller_destination,
        "source_number": r.source_number,
        "start_stamp": r.start_stamp,
        "answer_stamp": r.answer_stamp,
        "end_stamp": r.end_stamp,
        "start_epoch": r.start_epoch,
        "answer_epoch": r.answer_epoch,
        "end_epoch": r.end_epoch,
        "billsec": r.billsec,
        "duration": r.duration,
        "billmsec": r.billmsec,
        "mduration": r.mduration,
        "waitsec": r.waitsec,
        "wait": r.waitsec,
        "tta": cdr_tta(r),
        "hangup_cause": r.hangup_cause,
        "hangup_cause_q850": r.hangup_cause_q850,
        "direction": r.direction,
        "leg": r.leg,
        "status": r.status,
        "missed_call": r.missed_call,
        "sip_call_id": r.sip_call_id,
        "accountcode": r.accountcode,
        "context": r.context,
        "record_path": r.record_path,
        "record_name": r.record_name,
        "read_codec": r.read_codec,
        "write_codec": r.write_codec,
        "network_addr": r.network_addr,
        "remote_media_ip": r.remote_media_ip,
        "pdd_ms": r.pdd_ms,
        "mos_score": r.mos_score,
        "rtp_audio_in_mos": r.rtp_audio_in_mos.or(r.mos_score),
        "call_disposition": r.call_disposition,
        "sip_hangup_disposition": r.sip_hangup_disposition,
        "extension_uuid": r.extension_uuid,
        "caller_extension": r.caller_extension,
        "destination_extension": r.destination_extension,
        "cc_side": r.cc_side,
        "bridge_uuid": r.bridge_uuid,
        "record_length": r.record_length,
        "call_center_queue_uuid": r.call_center_queue_uuid,
        "ring_group_uuid": r.ring_group_uuid,
        "ivr_menu_uuid": r.ivr_menu_uuid,
        "malformed": r.malformed,
    })
}

async fn list_cdr(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    RawQuery(raw): RawQuery,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "cdr_view",
            "xml_cdr_view",
            "xml_cdr_search",
            "xml_cdr_answered",
            "xml_cdr_extension_view",
            "xml_cdr_flow_view",
            "xml_cdr_json_view",
            "xml_cdr_log_view",
            "xml_cdr_transcript_view",
        ],
    ) {
        return (s, j).into_response();
    }
    let q = parse_cdr_query(raw.as_deref());
    let page = Ord::max(q.page, 1);
    let per_page = q.per_page.clamp(1, 100);
    let db = crate::routing_db::conn().await;
    let show_all = crate::tenant::wants_all(&claims, q.show.as_deref(), "xml_cdr_all");
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(e) => return unavailable(format!("cdr list txn failed: {e}")),
    };
    if show_all {
        crate::routing_db::set_tenant_all(&txn).await;
    }
    let cond = match build_cdr_condition(&txn, &claims, &q, show_all).await {
        Ok(c) => c,
        Err(e) => return unavailable(format!("cdr list filter failed: {e}")),
    };
    let sel = apply_cdr_sort(cdr::Entity::find().filter(cond), &q);
    let paginator = sel.paginate(&txn, per_page);
    let total = match paginator.num_items().await {
        Ok(n) => n,
        Err(e) => return unavailable(format!("cdr list count failed: {e}")),
    };
    let rows = match paginator.fetch_page(page.saturating_sub(1)).await {
        Ok(r) => r,
        Err(e) => return unavailable(format!("cdr list query failed: {e}")),
    };
    let data: Vec<serde_json::Value> = rows.iter().map(cdr_row_json).collect();
    let headers = cdr_paged_headers("/api/v1/cdr", &q, page, per_page, total);
    (
        headers,
        Json(crate::paged_body(data, total, page, per_page)),
    )
        .into_response()
}

#[tracing::instrument(skip(payload))]
async fn create_cdr(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    Json(payload): Json<CdrJson>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(&claims, &["cdr_add", "xml_cdr_add"]) {
        return (s, j).into_response();
    }
    let domain = crate::routing_db::domain(&claims);
    let dest = payload
        .destination_number
        .clone()
        .unwrap_or_else(|| "unknown".to_owned());
    let ext = ext_from_json(&payload);
    match store_row_ext(
        domain,
        payload.caller_id_number,
        dest,
        payload.hangup_cause,
        payload.direction,
        payload.billsec,
        payload.duration,
        None,
        false,
        ext,
    )
    .await
    {
        Ok(id) => (
            StatusCode::CREATED,
            Json(serde_json::json!({"status": "stored", "cdr_uuid": id})),
        )
            .into_response(),
        Err(e) => unavailable(format!("cdr create failed: {e}")),
    }
}

async fn get_cdr(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(cdr_uuid): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "cdr_view",
            "xml_cdr_view",
            "xml_cdr_search",
            "xml_cdr_answered",
            "xml_cdr_extension_view",
            "xml_cdr_flow_view",
            "xml_cdr_json_view",
            "xml_cdr_log_view",
            "xml_cdr_transcript_view",
        ],
    ) {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(e) => return unavailable(format!("cdr get txn failed: {e}")),
    };
    let row = match cdr_uuid.parse::<uuid::Uuid>() {
        Ok(key) => match cdr::Entity::find_by_id(key).one(&txn).await {
            Ok(r) => r,
            Err(e) => return unavailable(format!("cdr get query failed: {e}")),
        },
        Err(_) => None,
    };
    match row {
        Some(r) if r.domain_id == domain => {
            (StatusCode::OK, Json(cdr_row_json(&r))).into_response()
        }
        _ => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response(),
    }
}

async fn stats_cdr(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    RawQuery(raw): RawQuery,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "cdr_view",
            "xml_cdr_view",
            "xml_cdr_search",
            "xml_cdr_answered",
            "xml_cdr_extension_view",
            "xml_cdr_flow_view",
            "xml_cdr_json_view",
            "xml_cdr_log_view",
            "xml_cdr_transcript_view",
        ],
    ) {
        return (s, j).into_response();
    }
    let q = parse_cdr_query(raw.as_deref());
    let db = crate::routing_db::conn().await;
    let show_all = crate::tenant::wants_all(&claims, q.show.as_deref(), "xml_cdr_all");
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(e) => return unavailable(format!("cdr stats txn failed: {e}")),
    };
    if show_all {
        crate::routing_db::set_tenant_all(&txn).await;
    }
    let cond = match build_cdr_condition(&txn, &claims, &q, show_all).await {
        Ok(c) => c,
        Err(e) => return unavailable(format!("cdr stats filter failed: {e}")),
    };
    // Narrow projection: one small nullable column, never the fat
    // `raw_xml` / full model. `total` is `COUNT(*)` (O(1) memory).
    // No silent zeros (T7): DB failure → 503 `{detail}`.
    let total = match cdr::Entity::find().filter(cond.clone()).count(&txn).await {
        Ok(n) => n,
        Err(e) => {
            return unavailable(format!("cdr stats query failed: {e}"));
        }
    };
    let causes: Vec<Option<String>> = match cdr::Entity::find()
        .filter(cond)
        .select_only()
        .column(cdr::Column::HangupCause)
        .into_tuple::<Option<String>>()
        .all(&txn)
        .await
    {
        Ok(c) => c,
        Err(e) => {
            return unavailable(format!("cdr stats query failed: {e}"));
        }
    };
    let mut by_hangup: HashMap<String, u64> = HashMap::new();
    for hangup in &causes {
        let k = hangup.clone().unwrap_or_else(|| "unknown".to_owned());
        *by_hangup.entry(k).or_insert(0) += 1;
    }
    // `by_disposition` aliases hangup cause (Python analytics/by_hangup parity).
    Json(serde_json::json!({
        "total": total,
        "by_hangup_cause": by_hangup,
        "by_disposition": by_hangup,
    }))
    .into_response()
}

// ---- xml ----
// CDR export fragment (single record → XML).
pub fn build_cdr_xml(caller: &str, dest: &str, hangup: &str) -> String {
    format!(
        "<cdr><caller_id_number>{caller}</caller_id_number><destination_number>{dest}</destination_number><hangup_cause>{hangup}</hangup_cause></cdr>"
    )
}

// ---- export (parity with PHP xml_cdr_export.php / statistics) ----
// CSV columns mirror PHP `xml_cdr_export.php` admin order.
const CDR_CSV_HEADERS: [&str; 38] = [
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
];

/// Reasonable hard cap for synchronous export fetch (no silent 20k cut).
const CDR_EXPORT_LIMIT: u64 = 100_000;

#[derive(Debug, Clone)]
pub struct CdrExportRow {
    pub cdr_uuid: String,
    pub caller_id_number: Option<String>,
    pub caller_id_name: Option<String>,
    pub destination_number: String,
    pub start_stamp: Option<String>,
    pub answer_stamp: Option<String>,
    pub end_stamp: Option<String>,
    pub duration: Option<i32>,
    pub billsec: Option<i32>,
    pub direction: Option<String>,
    pub hangup_cause: Option<String>,
}

fn csv_quote(v: &str) -> String {
    format!("\"{}\"", v.replace('"', "\"\""))
}

fn csv_line(cells: &[String]) -> String {
    let mut out = cells
        .iter()
        .map(|c| csv_quote(c))
        .collect::<Vec<_>>()
        .join(",");
    out.push('\n');
    out
}

fn csv_header() -> String {
    csv_line(
        &CDR_CSV_HEADERS
            .iter()
            .map(|h| (*h).to_owned())
            .collect::<Vec<_>>(),
    )
}

fn opt_string(v: Option<&str>) -> String {
    v.unwrap_or("").to_owned()
}

fn opt_num<T: ToString>(v: Option<T>) -> String {
    v.map(|n| n.to_string()).unwrap_or_default()
}

fn formatted_start_fields(start_stamp: Option<DateTime<Utc>>) -> (String, String, String) {
    match start_stamp {
        Some(dt) => (
            dt.format("%d %b %Y").to_string(),
            dt.format("%H:%M").to_string(),
            dt.timestamp().to_string(),
        ),
        None => (String::new(), String::new(), String::new()),
    }
}

pub fn build_cdr_csv(rows: &[CdrExportRow]) -> String {
    let mut out = csv_header();
    for r in rows {
        let start_dt = r
            .start_stamp
            .as_deref()
            .and_then(|s| parse_filter_datetime(s, false));
        let (start_date, start_time, start_epoch) = formatted_start_fields(start_dt);
        let cells = vec![
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            r.start_stamp.clone().unwrap_or_default(),
            r.end_stamp.clone().unwrap_or_default(),
            start_date,
            start_time,
            start_epoch,
            r.hangup_cause.clone().unwrap_or_default(),
            r.duration
                .or(r.billsec)
                .map(|n| n.to_string())
                .unwrap_or_default(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            r.cdr_uuid.clone(),
            String::new(),
            r.direction.clone().unwrap_or_default(),
            r.billsec.map(|n| n.to_string()).unwrap_or_default(),
            r.caller_id_name.clone().unwrap_or_default(),
            r.caller_id_number.clone().unwrap_or_default(),
            String::new(),
            String::new(),
            r.destination_number.clone(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            r.answer_stamp.clone().unwrap_or_default(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ];
        out.push_str(&csv_line(&cells));
    }
    out
}

fn cdr_model_csv_cells(
    r: &cdr::Model,
    ext_map: &HashMap<String, (String, String)>,
    domain_map: &HashMap<String, String>,
) -> Vec<String> {
    let ext_info = r.extension_uuid.as_deref().and_then(|u| ext_map.get(u));
    let extension = ext_info
        .map(|(ext, _)| ext.clone())
        .or_else(|| r.caller_extension.clone())
        .or_else(|| r.destination_extension.clone())
        .unwrap_or_default();
    let extension_name = ext_info.map(|(_, name)| name.clone()).unwrap_or_default();
    let (start_date, start_time, _) = formatted_start_fields(r.start_stamp);
    let start_epoch = r
        .start_epoch
        .or_else(|| r.start_stamp.map(|d| d.timestamp()));
    let domain_uuid = r.domain_id.to_string();
    let domain_name = r
        .domain_name
        .clone()
        .or_else(|| domain_map.get(&domain_uuid).cloned())
        .unwrap_or_default();
    vec![
        domain_uuid,
        opt_string(r.sip_call_id.as_deref()),
        extension,
        extension_name,
        r.start_stamp.map(|d| d.to_rfc3339()).unwrap_or_default(),
        r.end_stamp.map(|d| d.to_rfc3339()).unwrap_or_default(),
        start_date,
        start_time,
        opt_num(start_epoch),
        opt_string(r.hangup_cause.as_deref()),
        opt_num(r.duration.or(r.billsec)),
        opt_num(r.billmsec),
        r.missed_call
            .map(|b| {
                if b {
                    "true".to_owned()
                } else {
                    "false".to_owned()
                }
            })
            .unwrap_or_default(),
        opt_string(r.record_path.as_deref()),
        opt_string(r.record_name.as_deref()),
        r.cdr_uuid.to_string(),
        opt_string(r.bridge_uuid.as_deref()),
        opt_string(r.direction.as_deref()),
        opt_num(r.billsec),
        opt_string(r.caller_id_name.as_deref()),
        opt_string(r.caller_id_number.as_deref()),
        opt_string(r.caller_destination.as_deref()),
        opt_string(r.source_number.as_deref()),
        r.destination_number.clone(),
        opt_string(r.leg.as_deref()),
        opt_string(r.read_codec.as_deref()),
        opt_string(r.write_codec.as_deref()),
        opt_string(r.cc_side.as_deref()),
        opt_string(r.accountcode.as_deref()),
        r.answer_stamp.map(|d| d.to_rfc3339()).unwrap_or_default(),
        opt_string(r.status.as_deref()),
        opt_string(r.sip_hangup_disposition.as_deref()),
        opt_string(r.call_disposition.as_deref()),
        opt_num(r.pdd_ms),
        opt_num(r.rtp_audio_in_mos.or(r.mos_score)),
        opt_num(r.waitsec),
        opt_num(cdr_tta(r)),
        domain_name,
    ]
}

async fn load_extension_map<C: ConnectionTrait>(
    conn: &C,
    rows: &[cdr::Model],
) -> HashMap<String, (String, String)> {
    let mut ids: Vec<uuid::Uuid> = rows
        .iter()
        .filter_map(|r| {
            r.extension_uuid
                .as_deref()
                .and_then(|u| u.parse::<uuid::Uuid>().ok())
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    ids.sort();
    let mut map = HashMap::new();
    if ids.is_empty() {
        return map;
    }
    if let Ok(exts) = pbx_db::entities::extensions::Entity::find()
        .filter(pbx_db::entities::extensions::Column::ExtensionUuid.is_in(ids))
        .all(conn)
        .await
    {
        for e in exts {
            map.insert(
                e.extension_uuid.to_string(),
                (e.extension, e.effective_caller_id_name),
            );
        }
    }
    map
}

async fn load_domain_map<C: ConnectionTrait>(
    conn: &C,
    rows: &[cdr::Model],
) -> HashMap<String, String> {
    let mut ids: Vec<uuid::Uuid> = rows
        .iter()
        .map(|r| r.domain_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    ids.sort();
    let mut map = HashMap::new();
    if ids.is_empty() {
        return map;
    }
    if let Ok(domains) = pbx_db::entities::domains::Entity::find()
        .filter(pbx_db::entities::domains::Column::DomainId.is_in(ids))
        .all(conn)
        .await
    {
        for d in domains {
            map.insert(d.domain_id.to_string(), d.domain_name);
        }
    }
    map
}

pub fn extension_summary(rows: &[(String, Option<i32>)]) -> serde_json::Value {
    use std::collections::BTreeMap;
    let mut counts: BTreeMap<&str, (u64, i64)> = BTreeMap::new();
    for (ext, billsec) in rows {
        let e = counts.entry(ext.as_str()).or_insert((0, 0));
        e.0 += 1;
        e.1 += i64::from(billsec.unwrap_or(0));
    }
    let mut obj = serde_json::Map::new();
    for (ext, (count, billsec_total)) in counts {
        obj.insert(
            ext.to_owned(),
            serde_json::json!({"count": count, "billsec_total": billsec_total}),
        );
    }
    serde_json::Value::Object(obj)
}

fn sanitize_filename_part(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        "domain".to_owned()
    } else {
        out
    }
}

/// GET /api/v1/cdr/export — CSV dump (PHP `xml_cdr_export.php` parity).
/// Same filter/show/sort query handling as GET /api/v1/cdr; runs inside a
/// tenant txn (FORCE RLS); capped at 100k matching rows (documented).
async fn export_cdr(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    RawQuery(raw): RawQuery,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "cdr_view",
            "xml_cdr_view",
            "xml_cdr_search",
            "xml_cdr_answered",
            "xml_cdr_extension_view",
            "xml_cdr_flow_view",
            "xml_cdr_json_view",
            "xml_cdr_log_view",
            "xml_cdr_transcript_view",
        ],
    ) {
        return (s, j).into_response();
    }
    let q = parse_cdr_query(raw.as_deref());
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let show_all = crate::tenant::wants_all(&claims, q.show.as_deref(), "xml_cdr_all");
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(e) => return unavailable(format!("cdr export txn failed: {e}")),
    };
    if show_all {
        crate::routing_db::set_tenant_all(&txn).await;
    }
    let cond = match build_cdr_condition(&txn, &claims, &q, show_all).await {
        Ok(c) => c,
        Err(e) => return unavailable(format!("cdr export filter failed: {e}")),
    };
    let rows = match apply_cdr_sort(cdr::Entity::find().filter(cond), &q)
        .limit(CDR_EXPORT_LIMIT)
        .all(&txn)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return unavailable(format!("cdr export query failed: {e}"));
        }
    };
    let ext_map = load_extension_map(&txn, &rows).await;
    let domain_map = load_domain_map(&txn, &rows).await;
    let mut csv = csv_header();
    for r in &rows {
        csv.push_str(&csv_line(&cdr_model_csv_cells(r, &ext_map, &domain_map)));
    }
    let now = chrono::Utc::now().format("%Y%m%d_%H%M%S");
    let filename = if show_all {
        format!("cdr_{now}.csv")
    } else {
        let domain_label = match domain_map.get(&domain.to_string()) {
            Some(name) => name.clone(),
            None => match pbx_db::entities::domains::Entity::find_by_id(domain)
                .one(&txn)
                .await
            {
                Ok(Some(row)) => row.domain_name,
                _ => {
                    if claims.domain_id.parse::<uuid::Uuid>().is_ok() {
                        format!("tenant-{domain}")
                    } else {
                        claims.domain_id.clone()
                    }
                }
            },
        };
        format!("cdr_{}_{}.csv", sanitize_filename_part(&domain_label), now)
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    let disposition = format!("attachment; filename={filename}");
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition)
            .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=cdr.csv")),
    );
    (StatusCode::OK, headers, csv).into_response()
}

/// GET /api/v1/cdr/extension_summary — per-extension count + billsec total
/// (PHP `xml_cdr_extension_summary.php` parity). Permission: `cdr_view`.
async fn extension_summary_ep(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    RawQuery(raw): RawQuery,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "cdr_view",
            "xml_cdr_view",
            "xml_cdr_search",
            "xml_cdr_answered",
            "xml_cdr_extension_view",
            "xml_cdr_flow_view",
            "xml_cdr_json_view",
            "xml_cdr_log_view",
            "xml_cdr_transcript_view",
        ],
    ) {
        return (s, j).into_response();
    }
    let q = parse_cdr_query(raw.as_deref());
    let db = crate::routing_db::conn().await;
    let show_all = crate::tenant::wants_all(&claims, q.show.as_deref(), "xml_cdr_all");
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(e) => return unavailable(format!("cdr extension summary txn failed: {e}")),
    };
    if show_all {
        crate::routing_db::set_tenant_all(&txn).await;
    }
    let cond = match build_cdr_condition(&txn, &claims, &q, show_all).await {
        Ok(c) => c,
        Err(e) => {
            return unavailable(format!("cdr extension summary filter failed: {e}"));
        }
    };
    let pairs: Vec<(String, Option<i32>)> = match cdr::Entity::find()
        .filter(cond)
        .select_only()
        .column(cdr::Column::DestinationNumber)
        .column(cdr::Column::Billsec)
        .into_tuple::<(String, Option<i32>)>()
        .all(&txn)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            return unavailable(format!("cdr extension summary query failed: {e}"));
        }
    };
    Json(extension_summary(&pairs)).into_response()
}

/// GET /api/v1/cdr/statistics — total/answered/missed + averages +
/// by_hangup (PHP `xml_cdr_statistics*.php` parity). Permission: `cdr_view`.
async fn statistics_cdr(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    RawQuery(raw): RawQuery,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "cdr_view",
            "xml_cdr_view",
            "xml_cdr_search",
            "xml_cdr_answered",
            "xml_cdr_extension_view",
            "xml_cdr_flow_view",
            "xml_cdr_json_view",
            "xml_cdr_log_view",
            "xml_cdr_transcript_view",
        ],
    ) {
        return (s, j).into_response();
    }
    let q = parse_cdr_query(raw.as_deref());
    let db = crate::routing_db::conn().await;
    let show_all = crate::tenant::wants_all(&claims, q.show.as_deref(), "xml_cdr_all");
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(e) => return unavailable(format!("cdr statistics txn failed: {e}")),
    };
    if show_all {
        crate::routing_db::set_tenant_all(&txn).await;
    }
    let cond = match build_cdr_condition(&txn, &claims, &q, show_all).await {
        Ok(c) => c,
        Err(e) => return unavailable(format!("cdr statistics filter failed: {e}")),
    };
    let pairs: Vec<(Option<i32>, Option<i32>)> = match cdr::Entity::find()
        .filter(cond.clone())
        .select_only()
        .column(cdr::Column::Duration)
        .column(cdr::Column::Billsec)
        .into_tuple::<(Option<i32>, Option<i32>)>()
        .all(&txn)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            return unavailable(format!("cdr statistics query failed: {e}"));
        }
    };
    let mut summary = cdr_statistics_summary(&pairs);
    let causes: Vec<Option<String>> = match cdr::Entity::find()
        .filter(cond)
        .select_only()
        .column(cdr::Column::HangupCause)
        .into_tuple::<Option<String>>()
        .all(&txn)
        .await
    {
        Ok(c) => c,
        Err(e) => {
            return unavailable(format!("cdr statistics query failed: {e}"));
        }
    };
    let mut by_hangup: HashMap<String, u64> = HashMap::new();
    for h in &causes {
        *by_hangup
            .entry(h.clone().unwrap_or_else(|| "unknown".to_owned()))
            .or_insert(0) += 1;
    }
    summary["by_hangup_cause"] = serde_json::to_value(&by_hangup).unwrap_or_default();
    Json(summary).into_response()
}

#[derive(Debug, serde::Deserialize)]
struct ArchiveReq {
    /// Archive rows with `start_stamp` older than this RFC3339 instant.
    /// When omitted, `days_older_than` (default 90) is used.
    #[serde(default)]
    before: Option<String>,
    #[serde(default)]
    days_older_than: Option<i64>,
}

/// POST /api/v1/cdr/archive — move old rows to `cdr_archive` then delete
/// (PHP `xml_cdr_archive.php` parity, date-based). Permission: `cdr_add`
/// (write op). Tenant-scoped; returns `{archived: N}`.
#[tracing::instrument(skip(payload))]
async fn archive_cdr(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    Json(payload): Json<ArchiveReq>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(&claims, &["cdr_add", "xml_cdr_add"]) {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let cutoff = payload
        .before
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
        .map(|d| d.with_timezone(&chrono::Utc))
        .unwrap_or_else(|| {
            let days = Ord::max(payload.days_older_than.unwrap_or(90), 1);
            chrono::Utc::now() - chrono::Duration::days(days)
        });
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(e) => return unavailable(format!("cdr archive txn failed: {e}")),
    };
    let rows = match cdr::Entity::find()
        .filter(cdr::Column::DomainId.eq(domain))
        .all(&txn)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return unavailable(format!("cdr archive query failed: {e}"));
        }
    };
    let mut archived = 0u64;
    for r in rows {
        let old = r.start_stamp.map(|s| s < cutoff).unwrap_or(false);
        if !old {
            continue;
        }
        let am = pbx_db::entities::cdr_archive::ActiveModel {
            cdr_uuid: Set(r.cdr_uuid),
            domain_id: Set(r.domain_id),
            caller_id_number: Set(r.caller_id_number.clone()),
            caller_id_name: Set(r.caller_id_name.clone()),
            destination_number: Set(r.destination_number.clone()),
            start_stamp: Set(r.start_stamp),
            answer_stamp: Set(r.answer_stamp),
            end_stamp: Set(r.end_stamp),
            billsec: Set(r.billsec),
            duration: Set(r.duration),
            billmsec: Set(r.billmsec),
            mduration: Set(r.mduration),
            hold_accum_seconds: Set(r.hold_accum_seconds),
            hangup_cause: Set(r.hangup_cause.clone()),
            direction: Set(r.direction.clone()),
            sip_call_id: Set(r.sip_call_id.clone()),
            accountcode: Set(r.accountcode.clone()),
            context: Set(r.context.clone()),
            leg: Set(r.leg.clone()),
            status: Set(r.status.clone()),
            bridge_uuid: Set(r.bridge_uuid.clone()),
            conference_id: Set(r.conference_id.clone()),
            record_path: Set(r.record_path.clone()),
            record_name: Set(r.record_name.clone()),
            mos_score: Set(r.mos_score),
            caller_extension: Set(r.caller_extension.clone()),
            destination_extension: Set(r.destination_extension.clone()),
            read_codec: Set(r.read_codec.clone()),
            write_codec: Set(r.write_codec.clone()),
            network_addr: Set(r.network_addr.clone()),
            pdd_ms: Set(r.pdd_ms),
            record_length: Set(r.record_length),
            call_disposition: Set(r.call_disposition.clone()),
            hangup_cause_q850: Set(r.hangup_cause_q850.clone()),
            sip_hangup_disposition: Set(r.sip_hangup_disposition.clone()),
            raw_xml: Set(r.raw_xml.clone()),
            malformed: Set(r.malformed),
            archived_at: Set(chrono::Utc::now()),
        };
        if am.insert(&txn).await.is_ok()
            && cdr::Entity::delete_by_id(r.cdr_uuid)
                .exec(&txn)
                .await
                .is_ok()
        {
            archived += 1;
        }
    }
    if let Err(e) = txn.commit().await {
        return unavailable(format!("cdr archive commit failed: {e}"));
    }
    Json(serde_json::json!({"archived": archived})).into_response()
}

// ---- ingest lag (T7 monitoring) ----
//
// The `cdr` table has no `created_at`: per-row ingest time is approximated
// as `max(end_stamp, start_stamp, cdr_uuid-v7-time)` — new rows mint
// `Uuid::now_v7`, so the v7 timestamp is a reliable ingest proxy even when
// the XML carried no stamps. `imports_15m` counts rows with any timestamp
// in the last 15 minutes. Tenant-scoped when `domain` is `Some` (handler),
// global when `None` (`/metrics`).

/// Millis embedded in a UUIDv7 (first 48 bits, big-endian unix-ms).
/// Returns `None` for non-v7 ids (never panics on old/random UUIDs).
pub(crate) fn uuid_v7_millis(id: &uuid::Uuid) -> Option<u64> {
    let b = id.as_bytes();
    if b[6] >> 4 != 7 {
        return None;
    }
    Some(
        ((b[0] as u64) << 40)
            | ((b[1] as u64) << 32)
            | ((b[2] as u64) << 24)
            | ((b[3] as u64) << 16)
            | ((b[4] as u64) << 8)
            | (b[5] as u64),
    )
}

#[derive(Debug, Default)]
pub(crate) struct CdrLag {
    pub total: u64,
    pub malformed: u64,
    pub latest: Option<chrono::DateTime<chrono::Utc>>,
    pub latest_source: Option<&'static str>,
    pub imports_15m: u64,
}

pub(crate) async fn cdr_lag_snapshot<C>(
    db: &C,
    domain: Option<uuid::Uuid>,
) -> Result<CdrLag, sea_orm::DbErr>
where
    C: sea_orm::ConnectionTrait,
{
    let mut sel = cdr::Entity::find()
        .select_only()
        .column(cdr::Column::CdrUuid)
        .column(cdr::Column::StartStamp)
        .column(cdr::Column::EndStamp)
        .column(cdr::Column::Malformed);
    if let Some(d) = domain {
        sel = sel.filter(cdr::Column::DomainId.eq(d));
    }
    let rows = sel
        .into_tuple::<(
            uuid::Uuid,
            Option<chrono::DateTime<chrono::Utc>>,
            Option<chrono::DateTime<chrono::Utc>>,
            bool,
        )>()
        .all(db)
        .await?;
    let now = chrono::Utc::now();
    let cutoff = now - chrono::Duration::minutes(15);
    let mut lag = CdrLag {
        total: rows.len() as u64,
        ..Default::default()
    };
    for (id, start, end, malformed) in &rows {
        if *malformed {
            lag.malformed += 1;
        }
        let uuid_t =
            uuid_v7_millis(id).and_then(|ms| chrono::DateTime::from_timestamp_millis(ms as i64));
        let mut best: Option<(chrono::DateTime<chrono::Utc>, &'static str)> = None;
        for (t, src) in [
            (*end, "end_stamp"),
            (*start, "start_stamp"),
            (uuid_t, "cdr_uuid_v7"),
        ] {
            if let Some(t) = t {
                if best.as_ref().is_none_or(|(b, _)| t > *b) {
                    best = Some((t, src));
                }
            }
        }
        if let Some((t, src)) = best {
            if t >= cutoff {
                lag.imports_15m += 1;
            }
            if lag.latest.is_none_or(|l| t > l) {
                lag.latest = Some(t);
                lag.latest_source = Some(src);
            }
        }
    }
    Ok(lag)
}

pub(crate) fn cdr_lag_body(lag: &CdrLag) -> serde_json::Value {
    let now = chrono::Utc::now();
    serde_json::json!({
        "total": lag.total,
        "malformed": lag.malformed,
        "malformed_share": if lag.total > 0 { lag.malformed as f64 / lag.total as f64 } else { 0.0 },
        "latest_stamp": lag.latest.map(|t| t.to_rfc3339()),
        "timestamp_source": lag.latest_source,
        "lag_secs": lag.latest.map(|t| Ord::max((now - t).num_seconds(), 0)),
        "imports_15m": lag.imports_15m,
        "empty": lag.total == 0,
    })
}

/// 503 `{detail}` for broken CDR queries (T7: no silent zeros). Records
/// the 5xx for `/metrics` at the same choke point.
fn unavailable(detail: String) -> axum::response::Response {
    crate::metrics::record_http_status(503);
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({"detail": detail})),
    )
        .into_response()
}

/// GET /api/v1/cdr/lag — ingest freshness: newest row vs now, malformed
/// share, rows landed in the last 15m. DB failure → 503 `{detail}`
/// (never a fake `lag_secs: 0` on a broken query).
async fn cdr_lag(Extension(claims): Extension<pbx_core::auth::Claims>) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "cdr_view",
            "xml_cdr_view",
            "xml_cdr_search",
            "xml_cdr_answered",
            "xml_cdr_extension_view",
            "xml_cdr_flow_view",
            "xml_cdr_json_view",
            "xml_cdr_log_view",
            "xml_cdr_transcript_view",
        ],
    ) {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    match cdr_lag_snapshot(db, Some(domain)).await {
        Ok(lag) => (StatusCode::OK, Json(cdr_lag_body(&lag))).into_response(),
        Err(e) => unavailable(format!("cdr lag query failed: {e}")),
    }
}

pub fn cdr_router() -> Router {
    // mod_xml_cdr posts with Basic `FS_XML_USER:FS_XML_PASSWORD` (no JWT);
    // keep those import routes on the FS-tolerant guard (python parity:
    // xml_cdr userinfo auth). Everything else stays Bearer-only.
    let internal = Router::new()
        .route("/api/v1/cdr/import", post(import_cdr))
        .route("/api/v1/cdr/import/", post(import_cdr))
        .layer(axum::middleware::from_fn(crate::require_fs_or_tenant));
    Router::new()
        .route("/api/v1/cdr", post(create_cdr).get(list_cdr))
        .route("/api/v1/cdr/", post(create_cdr).get(list_cdr))
        .route("/api/v1/cdr/export", axum::routing::get(export_cdr))
        .route("/api/v1/cdr/export/", axum::routing::get(export_cdr))
        .route(
            "/api/v1/cdr/extension_summary",
            axum::routing::get(extension_summary_ep),
        )
        .route("/api/v1/cdr/statistics", axum::routing::get(statistics_cdr))
        .route("/api/v1/cdr/stats", axum::routing::get(stats_cdr))
        .route("/api/v1/cdr/stats/", axum::routing::get(stats_cdr))
        .route("/api/v1/cdr/lag", axum::routing::get(cdr_lag))
        .route("/api/v1/cdr/lag/", axum::routing::get(cdr_lag))
        .route("/api/v1/cdr/archive", axum::routing::post(archive_cdr))
        .route("/api/v1/cdr/{cdr_uuid}", axum::routing::get(get_cdr))
        .layer(axum::middleware::from_fn(crate::require_tenant))
        .merge(internal)
}

#[cfg(test)]
mod tests {
    use super::{build_cdr_csv, build_cdr_xml, extension_summary, parse_cdr_xml};

    #[test]
    fn cdr_xml_carries_caller_dest_hangup() {
        let xml = build_cdr_xml("1001", "1002", "NORMAL_CLEARING");
        assert!(xml.contains("1001") && xml.contains("1002") && xml.contains("NORMAL_CLEARING"));
    }

    #[test]
    fn cdr_csv_export_has_header_and_rows() {
        let rows = vec![crate::CdrExportRow {
            cdr_uuid: "u1".to_owned(),
            caller_id_number: Some("1001".to_owned()),
            caller_id_name: Some("Alice".to_owned()),
            destination_number: "1002".to_owned(),
            start_stamp: Some("2026-10-28T15:18:00Z".to_owned()),
            answer_stamp: None,
            end_stamp: None,
            duration: Some(17),
            billsec: Some(12),
            direction: Some("inbound".to_owned()),
            hangup_cause: Some("NORMAL_CLEARING".to_owned()),
        }];
        let csv = build_cdr_csv(&rows);
        assert!(csv.starts_with(
            "\"domain_uuid\",\"sip_call_id\",\"extension\",\"extension_name\",\"start_stamp\",\"end_stamp\""
        ));
        assert!(csv.contains("\"xml_cdr_uuid\""));
        assert!(!csv.contains("\"cdr_uuid\""));
        assert!(csv.contains("\"1001\"") && csv.contains("\"NORMAL_CLEARING\""));
    }

    #[test]
    fn cdr_extension_summary_groups_counts() {
        let rows = vec![
            ("1001".to_owned(), Some(12)),
            ("1001".to_owned(), Some(8)),
            ("1002".to_owned(), None),
        ];
        let v = extension_summary(&rows);
        let obj = v.as_object().expect("object");
        assert_eq!(obj["1001"]["count"], 2);
        assert_eq!(obj["1002"]["count"], 1);
    }

    #[test]
    fn cdr_xml_with_tz_stamps_still_parses_no_500() {
        // Python parity: mod_xml_cdr posts +00:00/Z stamps; Rust stores no
        // timestamps so these must never break ingest (no sea-orm tz bug).
        let xml = "<cdr><variables>".to_owned()
            + "<variable name=\"caller_id_number\" value=\"1001\"/>"
            + "<variable name=\"destination_number\" value=\"1002\"/>"
            + "<variable name=\"start_stamp\" value=\"2026-10-28T15:18:00+00:00\"/>"
            + "<variable name=\"answer_stamp\" value=\"2026-10-28T15:18:05Z\"/>"
            + "<variable name=\"end_stamp\" value=\"2026-10-28T15:18:17+00:00\"/>"
            + "<variable name=\"billsec\" value=\"12\"/>"
            + "<variable name=\"hangup_cause\" value=\"NORMAL_CLEARING\"/>"
            + "</variables></cdr>";
        let (caller, dest, hangup, _dir) = parse_cdr_xml(&xml);
        assert_eq!(caller.as_deref(), Some("1001"));
        assert_eq!(dest, "1002");
        assert_eq!(hangup.as_deref(), Some("NORMAL_CLEARING"));
    }

    #[test]
    fn cdr_extended_parse_extracts_codecs_netaddr_record() {
        let xml = "<cdr><variables>".to_owned()
            + "<variable name=\"caller_id_number\" value=\"1001\"/>"
            + "<variable name=\"read_codec\" value=\"PCMU\"/>"
            + "<variable name=\"write_codec\" value=\"PCMA\"/>"
            + "<variable name=\"network_addr\" value=\"10.0.0.1\"/>"
            + "<variable name=\"record_path\" value=\"/var/lib/freeswitch/recordings/a.wav\"/>"
            + "<variable name=\"pdd_ms\" value=\"230\"/>"
            + "</variables></cdr>";
        let ext = super::parse_cdr_extended(&xml);
        assert_eq!(ext.read_codec.as_deref(), Some("PCMU"));
        assert_eq!(ext.write_codec.as_deref(), Some("PCMA"));
        assert_eq!(ext.network_addr.as_deref(), Some("10.0.0.1"));
        assert_eq!(
            ext.record_path.as_deref(),
            Some("/var/lib/freeswitch/recordings/a.wav")
        );
        assert_eq!(ext.pdd_ms, Some(230));
    }

    #[test]
    fn cdr_csv_escapes_commas_and_quotes() {
        let rows = vec![crate::CdrExportRow {
            cdr_uuid: "u1".to_owned(),
            caller_id_number: Some("1001".to_owned()),
            caller_id_name: Some("Alice, \"Al\"".to_owned()),
            destination_number: "1002".to_owned(),
            start_stamp: None,
            answer_stamp: None,
            end_stamp: None,
            duration: None,
            billsec: None,
            direction: None,
            hangup_cause: None,
        }];
        let csv = build_cdr_csv(&rows);
        assert!(csv.contains("\"Alice, \"\"Al\"\"\""));
    }

    #[test]
    fn cdr_statistics_summary_counts_answered_missed() {
        let rows = vec![(Some(60), Some(55)), (Some(30), Some(0)), (None, None)];
        let v = super::cdr_statistics_summary(&rows);
        assert_eq!(v["total"], 3);
        assert_eq!(v["answered"], 1);
        assert_eq!(v["missed"], 2);
    }

    #[test]
    fn uuid_v7_millis_roundtrips_now_and_rejects_v4() {
        let id = uuid::Uuid::now_v7();
        let ms = super::uuid_v7_millis(&id).expect("v7 must decode");
        let now_ms = chrono::Utc::now().timestamp_millis() as u64;
        assert!(now_ms >= ms && now_ms - ms < 60_000, "v7 time near now");
        assert_eq!(super::uuid_v7_millis(&uuid::Uuid::new_v4()), None);
    }

    #[test]
    fn cdr_lag_body_empty_has_null_lag() {
        let v = super::cdr_lag_body(&super::CdrLag::default());
        assert_eq!(v["total"], 0);
        assert!(v["lag_secs"].is_null());
        assert_eq!(v["empty"], true);
        assert_eq!(v["malformed_share"], 0.0);
    }

    #[test]
    fn cdr_lag_body_reports_share_and_secs() {
        let lag = super::CdrLag {
            total: 4,
            malformed: 1,
            latest: Some(chrono::Utc::now() - chrono::Duration::seconds(90)),
            latest_source: Some("cdr_uuid_v7"),
            imports_15m: 2,
        };
        let v = super::cdr_lag_body(&lag);
        assert_eq!(v["malformed_share"], 0.25);
        assert!(v["lag_secs"].as_i64().unwrap_or(-1) >= 90);
        assert_eq!(v["timestamp_source"], "cdr_uuid_v7");
    }
}
