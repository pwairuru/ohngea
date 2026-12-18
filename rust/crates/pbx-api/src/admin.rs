//! Gap-3 admin routers: domain_limits, extension_settings,
//! sofia_global_settings, call_recordings, call_flows + webrtc hyphen alias.
//! Column parity with `app/*/models.py`.

use axum::{http::StatusCode, response::IntoResponse, Extension, Json, Router};
use sea_orm::{ActiveModelTrait, ColumnTrait, Condition, EntityTrait, QueryFilter, Set};
use serde_json::Value;

type Claims = pbx_core::auth::Claims;
use crate::remaining_a::{b, envelope, s, tenant_domain, unprocessable};
use pbx_db::entities::{call_flows, call_recordings, extension_settings, sofia_global_settings};

// ---- domain_limits: counts view (parity app/domain_limits/router.py) ----
async fn get_domain_limits(Extension(claims): Extension<Claims>) -> impl IntoResponse {
    use sea_orm::PaginatorTrait;
    let db = crate::routing_db::conn().await;
    let domain = tenant_domain(db, &claims).await;
    // explicit per-table counts (SeaORM types differ, so count each directly)
    let ext_cnt = pbx_db::entities::extensions::Entity::find()
        .filter(pbx_db::entities::extensions::Column::DomainId.eq(domain))
        .count(db)
        .await
        .unwrap_or(0);
    let dial_cnt = pbx_db::entities::dialplans::Entity::find()
        .filter(pbx_db::entities::dialplans::Column::DomainId.eq(domain))
        .count(db)
        .await
        .unwrap_or(0);
    let gw_cnt = pbx_db::entities::gateways::Entity::find()
        .filter(pbx_db::entities::gateways::Column::DomainId.eq(domain))
        .count(db)
        .await
        .unwrap_or(0);
    let dev_cnt = pbx_db::entities::devices::Entity::find()
        .filter(pbx_db::entities::devices::Column::DomainId.eq(domain))
        .count(db)
        .await
        .unwrap_or(0);
    let vm_cnt = pbx_db::entities::voicemails::Entity::find()
        .filter(pbx_db::entities::voicemails::Column::DomainId.eq(domain))
        .count(db)
        .await
        .unwrap_or(0);
    // limits from domain_settings category==limit, else hardcoded defaults (parity)
    let mut limits: std::collections::HashMap<String, i64> = Default::default();
    let rows = pbx_db::entities::domain_settings::Entity::find()
        .filter(pbx_db::entities::domain_settings::Column::DomainId.eq(domain))
        .all(db)
        .await
        .unwrap_or_default();
    for r in rows {
        let sub = r.subcategory.to_lowercase();
        if r.category == "limit" || sub.contains("limit") {
            if let Ok(v) = r.value.parse::<i64>() {
                // key field holds limit name; fallback to subcategory
                let k = if r.key.is_empty() {
                    r.subcategory.clone()
                } else {
                    r.key.clone()
                };
                limits.insert(k, v);
            }
        }
    }
    let lim = |k: &str, d: u64| -> u64 {
        limits
            .get(k)
            .and_then(|v| u64::try_from(*v).ok())
            .unwrap_or(d)
    };
    let mk = |used: u64, allowed: u64| {
        serde_json::json!({
            "used": used,
            "allowed": allowed,
            "remaining": allowed.saturating_sub(used),
        })
    };
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "domain_id": domain.to_string(),
            "limits": {
                "extensions": mk(ext_cnt, lim("extensions", 1000)),
                "dialplans": mk(dial_cnt, lim("dialplans", 1000)),
                "gateways": mk(gw_cnt, lim("gateways", 100)),
                "devices": mk(dev_cnt, lim("devices", 1000)),
                "voicemails": mk(vm_cnt, lim("voicemails", 1000)),
            },
            "_links": {"self": {"href": "/api/v1/domain_limits"}},
        })),
    )
        .into_response()
}

// ---- extension_settings CRUD ----
fn propagate_dir() {
    crate::fs_xml::invalidate_prefix("directory:");
    crate::fs_xml::propagate_esl(&["reloadxml"]);
}
fn propagate_sofia_conf() {
    crate::fs_xml::invalidate_key("configuration:sofia.conf");
    crate::fs_xml::propagate_esl(&["reloadxml"]);
}
fn ser_ext_setting(r: &extension_settings::Model) -> Value {
    serde_json::json!({
        "extension_setting_uuid": r.extension_setting_uuid,
        "domain_id": r.domain_id.to_string(),
        "extension_uuid": r.extension_uuid.to_string(),
        "extension_setting_type": r.extension_setting_type,
        "extension_setting_name": r.extension_setting_name,
        "extension_setting_value": r.extension_setting_value,
        "extension_setting_enabled": r.extension_setting_enabled,
        "enabled": r.extension_setting_enabled,
        "extension_setting_description": r.extension_setting_description,
    })
}

#[tracing::instrument(skip(payload))]
async fn create_ext_setting(
    Extension(claims): Extension<Claims>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "extension_add") {
        return (s, j).into_response();
    }
    let (Some(name), Some(value)) = (
        s(&payload, &["extension_setting_name", "name"]),
        s(&payload, &["extension_setting_value", "value"]),
    ) else {
        return unprocessable("extension_setting_name and value required").into_response();
    };
    let ext_uuid =
        s(&payload, &["extension_uuid", "extension"]).and_then(|v| v.parse::<uuid::Uuid>().ok());
    let Some(ext_uuid) = ext_uuid else {
        return unprocessable("extension_uuid required").into_response();
    };
    let db = crate::routing_db::conn().await;
    let domain = tenant_domain(db, &claims).await;
    let now = crate::routing_db::now();
    let am = extension_settings::ActiveModel {
        extension_setting_uuid: Set(uuid::Uuid::now_v7()),
        domain_id: Set(domain),
        extension_uuid: Set(ext_uuid),
        extension_setting_type: Set(s(&payload, &["extension_setting_type", "type"])),
        extension_setting_name: Set(name),
        extension_setting_value: Set(value),
        extension_setting_enabled: Set(b(
            &payload,
            &["extension_setting_enabled", "enabled"],
            true,
        )),
        extension_setting_description: Set(s(
            &payload,
            &["extension_setting_description", "description"],
        )),
        created_at: Set(now),
        updated_at: Set(now),
    };
    match am.insert(db).await {
        Ok(r) => {
            propagate_dir();
            (StatusCode::CREATED, Json(ser_ext_setting(&r))).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "ext setting insert failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("insert failed: {e}")})),
            )
                .into_response()
        }
    }
}

async fn list_ext_settings(
    Extension(claims): Extension<Claims>,
    axum::extract::Query(show_q): axum::extract::Query<crate::ShowQuery>,
) -> impl IntoResponse {
    if let Some((s, j)) =
        crate::tenant::deny_if_missing_any(&claims, &["extension_setting_view", "extension_view"])
    {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let show_all =
        crate::tenant::wants_all(&claims, show_q.show.as_deref(), "extension_setting_all");
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(_) => return envelope(vec![]).into_response(),
    };
    if show_all {
        crate::routing_db::set_tenant_all(&txn).await;
    }
    let domain = crate::routing_db::domain(&claims);
    let mut sel = extension_settings::Entity::find();
    if !show_all {
        sel = sel.filter(extension_settings::Column::DomainId.eq(domain));
    }
    let rows = sel.all(&txn).await.unwrap_or_default();
    envelope(rows.iter().map(ser_ext_setting).collect()).into_response()
}

async fn get_ext_setting(
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "extension_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    match extension_settings::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    {
        Some(r) if r.domain_id == domain => {
            (StatusCode::OK, Json(ser_ext_setting(&r))).into_response()
        }
        _ => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response(),
    }
}

#[tracing::instrument(skip(payload), fields(id = %id))]
async fn patch_ext_setting(
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let payload = crate::alias::normalize(payload);
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "extension_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let Some(r) = extension_settings::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    else {
        tracing::warn!("ext setting not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    };
    if r.domain_id != domain {
        tracing::warn!("ext setting not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    }
    let mut am: extension_settings::ActiveModel = r.into();
    if let Some(v) = s(&payload, &["extension_setting_name", "name"]) {
        am.extension_setting_name = Set(v);
    }
    if let Some(v) = s(&payload, &["extension_setting_value", "value"]) {
        am.extension_setting_value = Set(v);
    }
    if payload
        .get("extension_setting_enabled")
        .or_else(|| payload.get("enabled"))
        .is_some()
    {
        am.extension_setting_enabled =
            Set(b(&payload, &["extension_setting_enabled", "enabled"], true));
    }
    am.updated_at = Set(crate::routing_db::now());
    match am.update(db).await {
        Ok(r) => {
            propagate_dir();
            (StatusCode::OK, Json(ser_ext_setting(&r))).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "ext setting update failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("update failed: {e}")})),
            )
                .into_response()
        }
    }
}

#[tracing::instrument(fields(id = %id))]
async fn delete_ext_setting(
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "extension_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    match extension_settings::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    {
        Some(r) if r.domain_id == domain => {
            let am: extension_settings::ActiveModel = r.into();
            let _ = am.delete(db).await;
            propagate_dir();
            StatusCode::NO_CONTENT.into_response()
        }
        _ => {
            tracing::warn!("ext setting not found");
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"detail": "not found"})),
            )
                .into_response()
        }
    }
}

// ---- sofia_global_settings CRUD (global, no domain) ----
fn ser_sofia(r: &sofia_global_settings::Model) -> Value {
    serde_json::json!({
        "sofia_global_setting_uuid": r.sofia_global_setting_uuid,
        "global_setting_name": r.global_setting_name,
        "name": r.global_setting_name,
        "global_setting_value": r.global_setting_value,
        "value": r.global_setting_value,
        "global_setting_enabled": r.global_setting_enabled,
        "enabled": r.global_setting_enabled,
        "global_setting_description": r.global_setting_description,
    })
}

#[tracing::instrument(skip(payload))]
async fn create_sofia(
    Extension(claims): Extension<Claims>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "sofia_add") {
        return (s, j).into_response();
    }
    let (Some(name), Some(value)) = (
        s(&payload, &["global_setting_name", "name"]),
        s(&payload, &["global_setting_value", "value"]),
    ) else {
        return unprocessable("name and value required").into_response();
    };
    let db = crate::routing_db::conn().await;
    let now = crate::routing_db::now();
    let am = sofia_global_settings::ActiveModel {
        sofia_global_setting_uuid: Set(uuid::Uuid::now_v7()),
        global_setting_name: Set(name),
        global_setting_value: Set(value),
        global_setting_enabled: Set(b(&payload, &["global_setting_enabled", "enabled"], true)),
        global_setting_description: Set(s(
            &payload,
            &["global_setting_description", "description"],
        )),
        created_at: Set(now),
        updated_at: Set(now),
    };
    match am.insert(db).await {
        Ok(r) => {
            propagate_sofia_conf();
            (StatusCode::CREATED, Json(ser_sofia(&r))).into_response()
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("UNIQUE") || msg.contains("unique") || msg.contains("duplicate") {
                tracing::warn!("sofia create rejected: duplicate");
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({"detail": "duplicate"})),
                )
                    .into_response();
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("insert failed: {e}")})),
            )
                .into_response()
        }
    }
}

async fn list_sofia(Extension(claims): Extension<Claims>) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "sofia_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let rows = sofia_global_settings::Entity::find()
        .all(db)
        .await
        .unwrap_or_default();
    envelope(rows.iter().map(ser_sofia).collect()).into_response()
}

async fn get_sofia(
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "sofia_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    match sofia_global_settings::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    {
        Some(r) => (StatusCode::OK, Json(ser_sofia(&r))).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response(),
    }
}

#[tracing::instrument(skip(payload), fields(id = %id))]
async fn patch_sofia(
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let payload = crate::alias::normalize(payload);
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "sofia_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let Some(r) = sofia_global_settings::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    else {
        tracing::warn!("sofia not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    };
    let mut am: sofia_global_settings::ActiveModel = r.into();
    if let Some(v) = s(&payload, &["global_setting_name", "name"]) {
        am.global_setting_name = Set(v);
    }
    if let Some(v) = s(&payload, &["global_setting_value", "value"]) {
        am.global_setting_value = Set(v);
    }
    if payload
        .get("global_setting_enabled")
        .or_else(|| payload.get("enabled"))
        .is_some()
    {
        am.global_setting_enabled = Set(b(&payload, &["global_setting_enabled", "enabled"], true));
    }
    am.updated_at = Set(crate::routing_db::now());
    match am.update(db).await {
        Ok(r) => {
            propagate_sofia_conf();
            (StatusCode::OK, Json(ser_sofia(&r))).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "sofia update failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("update failed: {e}")})),
            )
                .into_response()
        }
    }
}

#[tracing::instrument(fields(id = %id))]
async fn delete_sofia(
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "sofia_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    match sofia_global_settings::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    {
        Some(r) => {
            let am: sofia_global_settings::ActiveModel = r.into();
            let _ = am.delete(db).await;
            propagate_sofia_conf();
            StatusCode::NO_CONTENT.into_response()
        }
        None => {
            tracing::warn!("sofia not found");
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"detail": "not found"})),
            )
                .into_response()
        }
    }
}

// ---- call_recordings CRUD ----
fn ser_call_rec(r: &call_recordings::Model) -> Value {
    serde_json::json!({
        "call_recording_uuid": r.call_recording_uuid,
        "domain_id": r.domain_id.to_string(),
        "cdr_uuid": r.cdr_uuid,
        "recording_path": r.recording_path,
        "recording_name": r.recording_name,
    })
}

#[tracing::instrument(skip(payload))]
async fn create_call_rec(
    Extension(claims): Extension<Claims>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if let Some((s, j)) =
        crate::tenant::deny_if_missing_any(&claims, &["recording_add", "call_recording_add"])
    {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = tenant_domain(db, &claims).await;
    let am = call_recordings::ActiveModel {
        call_recording_uuid: Set(crate::routing_db::new_uuid()),
        domain_id: Set(domain),
        cdr_uuid: Set(s(&payload, &["cdr_uuid"])),
        recording_path: Set(s(&payload, &["recording_path", "path"])),
        recording_name: Set(s(&payload, &["recording_name", "name"])),
    };
    match am.insert(db).await {
        Ok(r) => (StatusCode::CREATED, Json(ser_call_rec(&r))).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "call rec insert failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("insert failed: {e}")})),
            )
                .into_response()
        }
    }
}

async fn list_call_rec(
    Extension(claims): Extension<Claims>,
    axum::extract::Query(show_q): axum::extract::Query<crate::ShowQuery>,
) -> impl IntoResponse {
    if let Some((s, j)) =
        crate::tenant::deny_if_missing_any(&claims, &["recording_view", "call_recording_view"])
    {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let show_all = crate::tenant::wants_all(&claims, show_q.show.as_deref(), "call_recording_all");
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(_) => return envelope(vec![]).into_response(),
    };
    if show_all {
        crate::routing_db::set_tenant_all(&txn).await;
    }
    let domain = crate::routing_db::domain(&claims);
    let mut sel = call_recordings::Entity::find();
    if !show_all {
        sel = sel.filter(call_recordings::Column::DomainId.eq(domain));
    }
    let rows = sel.all(&txn).await.unwrap_or_default();
    envelope(rows.iter().map(ser_call_rec).collect()).into_response()
}

async fn get_call_rec(
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) =
        crate::tenant::deny_if_missing_any(&claims, &["recording_view", "call_recording_view"])
    {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    match call_recordings::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    {
        Some(r) if r.domain_id == domain => {
            (StatusCode::OK, Json(ser_call_rec(&r))).into_response()
        }
        _ => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response(),
    }
}

#[tracing::instrument(skip(payload), fields(id = %id))]
async fn patch_call_rec(
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let payload = crate::alias::normalize(payload);
    if let Some((s, j)) = crate::tenant::deny_if_missing_any(
        &claims,
        &[
            "recording_edit",
            "call_recording_edit",
            "recording_add",
            "call_recording_add",
        ],
    ) {
        return (s, j).into_response();
    }
    if !payload.is_object() {
        return unprocessable("invalid body").into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let Some(r) = call_recordings::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    else {
        tracing::warn!("call rec not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    };
    if r.domain_id != domain {
        tracing::warn!("call rec not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    }
    let mut am: call_recordings::ActiveModel = r.into();
    let mut touched = false;
    for (field, aliases) in [
        ("cdr_uuid", &["cdr_uuid"][..]),
        ("recording_path", &["recording_path", "path"][..]),
        ("recording_name", &["recording_name", "name"][..]),
    ] {
        let mut found: Option<(String, &Value)> = None;
        for alias in aliases {
            if let Some(v) = payload.get(*alias) {
                found = Some(((*alias).to_owned(), v));
                break;
            }
        }
        let Some((key, v)) = found else { continue };
        let next = if v.is_null() {
            None
        } else if let Some(st) = v.as_str() {
            Some(st.to_owned())
        } else {
            return unprocessable(&format!("invalid {key}")).into_response();
        };
        match field {
            "cdr_uuid" => am.cdr_uuid = Set(next),
            "recording_path" => am.recording_path = Set(next),
            _ => am.recording_name = Set(next),
        }
        touched = true;
    }
    if !touched {
        return unprocessable("invalid body").into_response();
    }
    match am.update(db).await {
        Ok(r) => (StatusCode::OK, Json(ser_call_rec(&r))).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "call rec update failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("update failed: {e}")})),
            )
                .into_response()
        }
    }
}

#[tracing::instrument(fields(id = %id))]
async fn delete_call_rec(
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) =
        crate::tenant::deny_if_missing_any(&claims, &["recording_add", "call_recording_add"])
    {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    match call_recordings::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    {
        Some(r) if r.domain_id == domain => {
            let am: call_recordings::ActiveModel = r.into();
            let _ = am.delete(db).await;
            StatusCode::NO_CONTENT.into_response()
        }
        _ => {
            tracing::warn!("call rec not found");
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"detail": "not found"})),
            )
                .into_response()
        }
    }
}

// ---- call_flows CRUD ----
fn ser_call_flow(r: &call_flows::Model) -> Value {
    serde_json::json!({
        "call_flow_uuid": r.call_flow_uuid,
        "domain_id": r.domain_id.map(|d| d.to_string()),
        "dialplan_uuid": r.dialplan_uuid,
        "call_flow_name": r.call_flow_name,
        "name": r.call_flow_name,
        "call_flow_extension": r.call_flow_extension,
        "extension": r.call_flow_extension,
        "call_flow_feature_code": r.call_flow_feature_code,
        "call_flow_context": r.call_flow_context,
        "call_flow_status": r.call_flow_status,
        "call_flow_pin_number": r.call_flow_pin_number,
        "call_flow_label": r.call_flow_label,
        "call_flow_enabled": r.call_flow_enabled,
        "enabled": r.call_flow_enabled,
        "call_flow_description": r.call_flow_description,
        "description": r.call_flow_description,
        "call_flow_sound": r.call_flow_sound,
        "call_flow_app": r.call_flow_app,
        "call_flow_data": r.call_flow_data,
    })
}

// ---- call_flow dialplan fan-out (PHP `call_flow_edit.php` parity) ----
//
// Mirrors `ring_groups::sync_app_dialplan`: every flow owns a linked
// `dialplans` row (`app_uuid` b1b70f85…, order 333, dialplan_number =
// extension) with the feature-code condition (when set) + the extension
// condition, both running `lua call_flow.lua`. Delete removes the link.
// Renderer (`fs_xml`) already serves `dialplans`+details rows, so no
// renderer change is needed.
pub(crate) const FLOW_APP_UUID: &str = "b1b70f85-6b42-429b-8c5a-60c8b02b7d14";

/// PHP parity: `*`/`+` in the dialed extension are regex-escaped.
fn flow_regex_escape(s: &str) -> String {
    s.replace('*', "\\*").replace('+', "\\+")
}

// Backing-row bundle: 8 flow columns; a params struct is churn with no behavior gain.
#[allow(clippy::too_many_arguments)]
pub(crate) fn flow_spec(
    name: &str,
    extension: &str,
    feature_code: Option<&str>,
    flow_uuid: &str,
    dialplan_uuid: &uuid::Uuid,
    context: Option<String>,
    enabled: bool,
    description: Option<String>,
) -> crate::ring_groups::AppDialplan {
    use crate::ring_groups::{fanout_action, fanout_escape, FanoutCondition};
    let ext = flow_regex_escape(extension);
    let ext_xml = fanout_escape(&ext);
    let flow_uuid_xml = fanout_escape(flow_uuid);
    let mut xml = format!(
        "<extension name=\"{}\" continue=\"\" uuid=\"{}\">\n",
        fanout_escape(name),
        dialplan_uuid,
    );
    let mut conditions = Vec::new();
    if let Some(code) = feature_code.filter(|c| !c.trim().is_empty()) {
        let mut feature = flow_regex_escape(code);
        // PHP allows dialing the feature code as `flow+<feature_code>`.
        if !feature.starts_with("flow+") {
            feature = format!("(?:flow\\+)?{feature}");
        }
        let feature_xml = fanout_escape(&feature);
        xml.push_str(&format!(
            "\t<condition field=\"destination_number\" expression=\"^{feature_xml}$\" break=\"on-true\">\n\t\t<action application=\"answer\" data=\"\"/>\n\t\t<action application=\"sleep\" data=\"200\"/>\n\t\t<action application=\"set\" data=\"feature_code=true\"/>\n\t\t<action application=\"set\" data=\"call_flow_uuid={flow_uuid_xml}\"/>\n\t\t<action application=\"lua\" data=\"call_flow.lua\"/>\n\t</condition>\n",
        ));
        conditions.push(FanoutCondition {
            expression: format!("^{feature}$"),
            break_attr: Some("on-true".to_owned()),
            group: 0,
            actions: vec![
                fanout_action("answer", ""),
                fanout_action("sleep", "200"),
                fanout_action("set", "feature_code=true"),
                fanout_action("set", &format!("call_flow_uuid={flow_uuid}")),
                fanout_action("lua", "call_flow.lua"),
            ],
        });
    }
    xml.push_str(&format!(
        "\t<condition field=\"destination_number\" expression=\"^{ext_xml}$\">\n\t\t<action application=\"set\" data=\"call_flow_uuid={flow_uuid_xml}\"/>\n\t\t<action application=\"lua\" data=\"call_flow.lua\"/>\n\t</condition>\n</extension>\n",
    ));
    conditions.push(FanoutCondition {
        expression: format!("^{ext}$"),
        break_attr: None,
        group: 1,
        actions: vec![
            fanout_action("set", &format!("call_flow_uuid={flow_uuid}")),
            fanout_action("lua", "call_flow.lua"),
        ],
    });
    crate::ring_groups::AppDialplan {
        name: name.to_owned(),
        number: extension.to_owned(),
        context,
        enabled,
        description,
        app_uuid: FLOW_APP_UUID,
        order: 333,
        xml,
        conditions,
    }
}

/// Upsert the linked flow `dialplans` row + invalidate + `reloadxml`.
pub(crate) async fn sync_flow_dialplan(
    db: &sea_orm::DatabaseConnection,
    domain: Option<uuid::Uuid>,
    id: uuid::Uuid,
    spec: &crate::ring_groups::AppDialplan,
) -> Result<(), String> {
    crate::ring_groups::sync_app_dialplan(db, domain, id, spec).await
}

/// Delete the linked flow `dialplans` row + invalidate + `reloadxml`.
pub(crate) async fn delete_flow_dialplan(
    db: &sea_orm::DatabaseConnection,
    domain: Option<uuid::Uuid>,
    id: uuid::Uuid,
) {
    crate::ring_groups::delete_app_dialplan(db, domain, id).await;
}

#[tracing::instrument(skip(payload))]
async fn create_call_flow(
    Extension(claims): Extension<Claims>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_flow_add") {
        return (s, j).into_response();
    }
    let (Some(name), Some(ext)) = (
        s(&payload, &["call_flow_name", "name"]),
        s(&payload, &["call_flow_extension", "extension"]),
    ) else {
        return unprocessable("name and extension required").into_response();
    };
    // PHP ground truth (`call_flow_edit.php`): `empty($call_flow_extension)`
    // is the only server-side rule — no digit/length regex.
    if ext.trim().is_empty() {
        return unprocessable("call_flow_extension required").into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = tenant_domain(db, &claims).await;
    let now = crate::routing_db::now();
    // PHP mints the dialplan row alongside the flow (`dialplan_uuid`
    // passthrough only for an owned/free UUID).
    let supplied_dp = s(&payload, &["dialplan_uuid"]);
    let dp_id = match crate::ring_groups::resolve_supplied_dialplan(
        db,
        Some(domain),
        supplied_dp.as_deref(),
    )
    .await
    {
        Ok(Some(id)) => id,
        Ok(None) => uuid::Uuid::now_v7(),
        Err(e) => return e.into_response(),
    };
    let flow_id = uuid::Uuid::now_v7();
    let context = s(&payload, &["call_flow_context"]).unwrap_or_else(|| "public".to_owned());
    let am = call_flows::ActiveModel {
        call_flow_uuid: Set(flow_id),
        domain_id: Set(Some(domain)),
        dialplan_uuid: Set(Some(dp_id)),
        call_flow_name: Set(name.clone()),
        call_flow_extension: Set(ext.clone()),
        call_flow_feature_code: Set(s(&payload, &["call_flow_feature_code"])),
        call_flow_context: Set(context.clone()),
        call_flow_status: Set(s(&payload, &["call_flow_status"])),
        call_flow_pin_number: Set(s(&payload, &["call_flow_pin_number"])),
        call_flow_label: Set(s(&payload, &["call_flow_label"])),
        call_flow_enabled: Set(b(&payload, &["call_flow_enabled", "enabled"], true)),
        call_flow_description: Set(s(&payload, &["call_flow_description", "description"])),
        call_flow_sound: Set(s(&payload, &["call_flow_sound"])),
        call_flow_app: Set(s(&payload, &["call_flow_app"])),
        call_flow_data: Set(s(&payload, &["call_flow_data"])),
        call_flow_alternate_label: Set(s(&payload, &["call_flow_alternate_label"])),
        call_flow_alternate_destination: Set(s(&payload, &["call_flow_alternate_destination"])),
        call_flow_alternate_sound: Set(s(&payload, &["call_flow_alternate_sound"])),
        call_flow_alternate_app: Set(s(&payload, &["call_flow_alternate_app"])),
        call_flow_alternate_data: Set(s(&payload, &["call_flow_alternate_data"])),
        created_at: Set(now),
        updated_at: Set(now),
    };
    let feature_code = s(&payload, &["call_flow_feature_code"]);
    let description = s(&payload, &["call_flow_description", "description"]);
    match am.insert(db).await {
        Ok(r) => {
            // PHP `call_flow_edit.php`: linked dialplan row + lua glue.
            let spec = flow_spec(
                &r.call_flow_name,
                &r.call_flow_extension,
                feature_code.as_deref(),
                &r.call_flow_uuid.to_string(),
                &dp_id,
                Some(context),
                r.call_flow_enabled,
                description,
            );
            if let Err(e) = sync_flow_dialplan(db, Some(domain), dp_id, &spec).await {
                tracing::error!(error = %e, "call flow insert failed");
                // Roll back the just-inserted row: without its dialplan
                // mapping it would be an orphan invisible to FS.
                if let Ok(Some(row)) = call_flows::Entity::find_by_id(flow_id).one(db).await {
                    let am: call_flows::ActiveModel = row.into();
                    let _ = am.delete(db).await;
                }
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"detail": e})),
                )
                    .into_response();
            }
            (StatusCode::CREATED, Json(ser_call_flow(&r))).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "call flow insert failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("insert failed: {e}")})),
            )
                .into_response()
        }
    }
}

async fn list_call_flows(
    Extension(claims): Extension<Claims>,
    axum::extract::Query(show_q): axum::extract::Query<crate::ShowQuery>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_flow_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let show_all = crate::tenant::wants_all(&claims, show_q.show.as_deref(), "call_flow_all");
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(_) => return envelope(vec![]).into_response(),
    };
    if show_all {
        crate::routing_db::set_tenant_all(&txn).await;
    }
    let domain = crate::routing_db::domain(&claims);
    let mut sel = call_flows::Entity::find();
    if !show_all {
        sel = sel.filter(
            Condition::any()
                .add(call_flows::Column::DomainId.eq(domain))
                .add(call_flows::Column::DomainId.is_null()),
        );
    }
    let rows = sel.all(&txn).await.unwrap_or_default();
    envelope(rows.iter().map(ser_call_flow).collect()).into_response()
}

async fn get_call_flow(
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_flow_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    match call_flows::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    {
        Some(r) if r.domain_id == Some(domain) => {
            (StatusCode::OK, Json(ser_call_flow(&r))).into_response()
        }
        _ => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response(),
    }
}

#[tracing::instrument(skip(payload), fields(id = %id))]
async fn patch_call_flow(
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let payload = crate::alias::normalize(payload);
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_flow_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let Some(r) = call_flows::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    else {
        tracing::warn!("call flow not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    };
    if r.domain_id != Some(domain) {
        tracing::warn!("call flow not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    }
    let mut am: call_flows::ActiveModel = r.into();
    if let Some(v) = s(&payload, &["call_flow_name", "name"]) {
        am.call_flow_name = Set(v);
    }
    if payload
        .get("call_flow_enabled")
        .or_else(|| payload.get("enabled"))
        .is_some()
    {
        am.call_flow_enabled = Set(b(&payload, &["call_flow_enabled", "enabled"], true));
    }
    if payload.get("dialplan_uuid").is_some() {
        if let Some(raw) = payload.get("dialplan_uuid").and_then(|v| v.as_str()) {
            match crate::ring_groups::resolve_supplied_dialplan(db, Some(domain), Some(raw)).await {
                Ok(Some(id)) => am.dialplan_uuid = Set(Some(id)),
                Ok(None) => am.dialplan_uuid = Set(None),
                Err(e) => return e.into_response(),
            }
        } else {
            am.dialplan_uuid = Set(None);
        }
    }
    am.updated_at = Set(crate::routing_db::now());
    match am.update(db).await {
        Ok(r) => {
            // Refresh the linked dialplan (mint one for legacy rows).
            let dp_id = r.dialplan_uuid.unwrap_or_else(uuid::Uuid::now_v7);
            let spec = flow_spec(
                &r.call_flow_name,
                &r.call_flow_extension,
                r.call_flow_feature_code.as_deref(),
                &r.call_flow_uuid.to_string(),
                &dp_id,
                Some(r.call_flow_context.clone()),
                r.call_flow_enabled,
                r.call_flow_description.clone(),
            );
            if let Err(e) = sync_flow_dialplan(db, Some(domain), dp_id, &spec).await {
                tracing::error!(error = %e, "call flow update failed");
                let status = if e.contains("not found for tenant") {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                };
                return (status, Json(serde_json::json!({"detail": e}))).into_response();
            }
            // Persist the minted link for legacy rows that had none.
            if r.dialplan_uuid.is_none() {
                use sea_orm::{ActiveModelTrait, EntityTrait};
                if let Ok(Some(row)) = call_flows::Entity::find_by_id(r.call_flow_uuid)
                    .one(db)
                    .await
                {
                    let mut fix: call_flows::ActiveModel = row.into();
                    fix.dialplan_uuid = Set(Some(dp_id));
                    let _ = fix.update(db).await;
                }
            }
            (StatusCode::OK, Json(ser_call_flow(&r))).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "call flow update failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("update failed: {e}")})),
            )
                .into_response()
        }
    }
}

#[tracing::instrument(fields(id = %id))]
async fn delete_call_flow(
    Extension(claims): Extension<Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_flow_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    match call_flows::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    {
        Some(r) if r.domain_id == Some(domain) => {
            let dp_link = r.dialplan_uuid;
            let dp_domain = r.domain_id;
            let am: call_flows::ActiveModel = r.into();
            let _ = am.delete(db).await;
            if let Some(dp) = dp_link {
                delete_flow_dialplan(db, dp_domain, dp).await;
            }
            StatusCode::NO_CONTENT.into_response()
        }
        _ => {
            tracing::warn!("call flow not found");
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"detail": "not found"})),
            )
                .into_response()
        }
    }
}

// ---- webrtc hyphen alias: same shape as underscore handlers ----
async fn list_webrtc_hyphen(Extension(claims): Extension<Claims>) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "webrtc_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let row = pbx_db::entities::webrtc_settings::Entity::find_by_id(domain)
        .one(db)
        .await
        .unwrap_or(None);
    let item = match row {
        Some(r) => serde_json::json!({
            "domain_id": r.domain_id.to_string(),
            "enabled": r.enabled,
            "auth_mode": r.auth_mode,
            "wss_url": r.wss_url,
            "sip_domain": r.sip_domain,
        }),
        None => serde_json::json!({
            "domain_id": domain.to_string(),
            "enabled": false,
            "auth_mode": "extension",
            "wss_url": serde_json::Value::Null,
            "sip_domain": serde_json::Value::Null,
        }),
    };
    envelope(vec![item]).into_response()
}

pub fn admin_router() -> Router {
    Router::new()
        .route(
            "/api/v1/domain_limits",
            axum::routing::get(get_domain_limits),
        )
        .route(
            "/api/v1/domain_limits/",
            axum::routing::get(get_domain_limits),
        )
        .route(
            "/api/v1/extension_settings",
            axum::routing::post(create_ext_setting).get(list_ext_settings),
        )
        .route(
            "/api/v1/extension_settings/",
            axum::routing::post(create_ext_setting).get(list_ext_settings),
        )
        .route(
            "/api/v1/extension_settings/{id}",
            axum::routing::get(get_ext_setting)
                .patch(patch_ext_setting)
                .delete(delete_ext_setting),
        )
        .route(
            "/api/v1/sofia_global_settings",
            axum::routing::post(create_sofia).get(list_sofia),
        )
        .route(
            "/api/v1/sofia_global_settings/",
            axum::routing::post(create_sofia).get(list_sofia),
        )
        .route(
            "/api/v1/sofia_global_settings/{id}",
            axum::routing::get(get_sofia)
                .patch(patch_sofia)
                .delete(delete_sofia),
        )
        .route(
            "/api/v1/call_recordings",
            axum::routing::post(create_call_rec).get(list_call_rec),
        )
        .route(
            "/api/v1/call_recordings/",
            axum::routing::post(create_call_rec).get(list_call_rec),
        )
        .route(
            "/api/v1/call_recordings/{id}",
            axum::routing::get(get_call_rec)
                .patch(patch_call_rec)
                .delete(delete_call_rec),
        )
        .route(
            "/api/v1/call_flows",
            axum::routing::post(create_call_flow).get(list_call_flows),
        )
        .route(
            "/api/v1/call_flows/",
            axum::routing::post(create_call_flow).get(list_call_flows),
        )
        .route(
            "/api/v1/call_flows/{id}",
            axum::routing::get(get_call_flow)
                .patch(patch_call_flow)
                .delete(delete_call_flow),
        )
        .route(
            "/api/v1/webrtc-settings",
            axum::routing::get(list_webrtc_hyphen),
        )
        .route(
            "/api/v1/webrtc-settings/",
            axum::routing::get(list_webrtc_hyphen),
        )
        .layer(axum::middleware::from_fn(crate::require_tenant))
}

#[cfg(test)]
mod tests {
    use super::{flow_spec, FLOW_APP_UUID};

    #[test]
    fn flow_spec_escapes_xml_attributes() {
        let id = uuid::Uuid::now_v7();
        let spec = flow_spec(
            "n\"<x>",
            "6&10<1>",
            Some("feat\"<y>"),
            "flow-uuid",
            &id,
            None,
            true,
            None,
        );
        assert_eq!(spec.app_uuid, FLOW_APP_UUID);
        let xml = spec.xml;
        assert!(!xml.contains("<x>") && !xml.contains("<y>"));
        assert!(xml.contains("n&quot;&lt;x&gt;"));
        assert!(xml.contains("6&amp;10&lt;1&gt;"));
        assert!(xml.contains("feat&quot;&lt;y&gt;"));
    }
}
