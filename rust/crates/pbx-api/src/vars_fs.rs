//! Vars CRUD + sofia XML regen — mirrors `app/vars/router.py:13-74`
//! and `service.py`. SeaORM backed with per-request tenant txn
//! (FORCE RLS parity). PATCH/DELETE invalidate the FS XML cache and regen
//! sofia XML from DB.

use axum::{
    http::StatusCode, response::IntoResponse, routing::post, Extension as AxExtension, Json, Router,
};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};

fn unprocessable(detail: &str) -> axum::response::Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(serde_json::json!({"detail": detail})),
    )
        .into_response()
}

/// Control characters (including CR/LF/NUL) are rejected everywhere vars are
/// persisted: they can break XML comments/preprocessor parsing downstream.
fn contains_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Only the inert `set` preprocessor command is accepted from API writes.
/// `exec-set`/`include`/arbitrary commands would let a vars edit execute
/// commands or read files in FreeSWITCH.
fn validate_var_command(payload: &serde_json::Value) -> Result<(), &'static str> {
    let Some(cmd) = payload.get("var_command") else {
        return Ok(());
    };
    if cmd.is_null() {
        return Ok(());
    }
    let Some(cmd) = cmd.as_str() else {
        return Err("var_command must be a string");
    };
    if contains_control_chars(cmd) {
        return Err("var_command contains invalid control characters");
    }
    let trimmed = cmd.trim();
    if !trimmed.is_empty() && trimmed != "set" {
        return Err("var_command must be empty or 'set'");
    }
    Ok(())
}

/// Categories become XML comments in `vars.xml`; reject `Exec-Set` (which
/// FreeSWITCH treats as a command directive) and comment/XML breakout or
/// control characters.
fn validate_var_category(category: &str) -> Result<(), &'static str> {
    if category.to_ascii_lowercase().contains("exec-set") {
        return Err("var_category Exec-Set is not allowed");
    }
    if contains_control_chars(category)
        || category.contains('<')
        || category.contains('>')
        || category.contains("--")
    {
        return Err("var_category contains invalid characters");
    }
    Ok(())
}

fn validate_var_name(name: &str) -> Result<(), &'static str> {
    if contains_control_chars(name) {
        return Err("var_name contains invalid control characters");
    }
    Ok(())
}

fn validate_var_value(value: &str) -> Result<(), &'static str> {
    if contains_control_chars(value) {
        return Err("var_value contains invalid control characters");
    }
    Ok(())
}

/// Validate any var fields present in a create/patch payload. Create still
/// applies the legacy defaults (`default`/`var`/empty) when omitted.
fn validate_var_payload(
    payload: &serde_json::Value,
    apply_create_defaults: bool,
) -> Result<(), &'static str> {
    validate_var_command(payload)?;
    match payload.get("var_category").and_then(|v| v.as_str()) {
        Some(category) => validate_var_category(category)?,
        None if apply_create_defaults => validate_var_category("default")?,
        None => {}
    }
    match payload.get("var_name").and_then(|v| v.as_str()) {
        Some(name) => validate_var_name(name)?,
        None if apply_create_defaults => validate_var_name("var")?,
        None => {}
    }
    match payload.get("var_value").and_then(|v| v.as_str()) {
        Some(value) => validate_var_value(value)?,
        None if apply_create_defaults => validate_var_value("")?,
        None => {}
    }
    Ok(())
}

fn var_to_json(r: &pbx_db::entities::vars::Model) -> serde_json::Value {
    serde_json::json!({
        "var_uuid": r.var_uuid.to_string(),
        "var_category": r.var_category,
        "var_name": r.var_name,
        "var_value": r.var_value,
        "var_enabled": r.var_enabled,
        "var_description": r.var_description,
        "var_order": r.var_order,
        "var_command": r.var_command,
        "var_hostname": r.var_hostname,
    })
}

/// FreeSWITCH propagation after var writes: per-key `vars.xml` + `sofia.conf`
/// invalidates (vars feed sofia settings interpolation) + `reloadxml` over
/// real ESL (loud failures, never a silent mock fallback).
fn propagate_vars() {
    crate::fs_xml::invalidate_key("configuration:vars.xml");
    crate::fs_xml::invalidate_key("configuration:sofia.conf");
    crate::fs_xml::propagate_esl(&["reloadxml"]);
}

#[tracing::instrument(skip(payload))]
async fn create_var(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
    Json(payload): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "var_add") {
        return (s, j).into_response();
    }
    if let Err(detail) = validate_var_payload(&payload, true) {
        tracing::warn!(detail, "var create rejected");
        return unprocessable(detail);
    }
    let db = crate::routing_db::conn().await;
    let domain_id = crate::routing_db::tenant_domain(db, &claims).await;
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %e, "tenant txn failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("txn failed: {e}")})),
            )
                .into_response();
        }
    };
    let now = crate::routing_db::now();
    let id = uuid::Uuid::now_v7();
    let am = pbx_db::entities::vars::ActiveModel {
        var_uuid: Set(id),
        domain_id: Set(domain_id),
        var_category: Set(payload
            .get("var_category")
            .and_then(|v| v.as_str())
            .unwrap_or("default")
            .to_owned()),
        var_name: Set(payload
            .get("var_name")
            .and_then(|v| v.as_str())
            .unwrap_or("var")
            .to_owned()),
        var_value: Set(payload
            .get("var_value")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned()),
        var_enabled: Set(payload
            .get("var_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true)),
        var_description: Set(payload
            .get("var_description")
            .and_then(|v| v.as_str())
            .map(str::to_owned)),
        var_order: Set(payload
            .get("var_order")
            .and_then(|v| v.as_i64())
            .map(|v| v as i32)),
        var_command: Set(payload
            .get("var_command")
            .and_then(|v| v.as_str())
            .map(str::to_owned)),
        var_hostname: Set(payload
            .get("var_hostname")
            .and_then(|v| v.as_str())
            .map(str::to_owned)),
        created_at: Set(now),
        updated_at: Set(now),
    };
    let row = match am.insert(&txn).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "var insert failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("insert failed: {e}")})),
            )
                .into_response();
        }
    };
    let _ = txn.commit().await;
    propagate_vars();
    (StatusCode::CREATED, Json(var_to_json(&row))).into_response()
}

async fn list_vars(AxExtension(claims): AxExtension<pbx_core::auth::Claims>) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "var_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(_) => return Json(serde_json::json!({"data": [], "total": 0})).into_response(),
    };
    let domain_id = crate::routing_db::domain(&claims);
    let rows = pbx_db::entities::vars::Entity::find()
        .filter(pbx_db::entities::vars::Column::DomainId.eq(domain_id))
        .all(&txn)
        .await
        .unwrap_or_default();
    let _ = txn.commit().await;
    let items: Vec<serde_json::Value> = rows.iter().map(var_to_json).collect();
    let total = items.len();
    Json(serde_json::json!({"data": items, "total": total})).into_response()
}

async fn get_var(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "var_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("txn failed: {e}")})),
            )
                .into_response();
        }
    };
    let domain_id = crate::routing_db::domain(&claims);
    let Ok(uid) = id.parse::<uuid::Uuid>() else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    };
    let row = pbx_db::entities::vars::Entity::find()
        .filter(pbx_db::entities::vars::Column::VarUuid.eq(uid))
        .filter(pbx_db::entities::vars::Column::DomainId.eq(domain_id))
        .one(&txn)
        .await
        .unwrap_or(None);
    let _ = txn.commit().await;
    match row {
        Some(r) => (StatusCode::OK, Json(var_to_json(&r))).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response(),
    }
}

#[tracing::instrument(skip(patch), fields(id = %id))]
async fn patch_var(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(patch): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "var_edit") {
        return (s, j).into_response();
    }
    if let Err(detail) = validate_var_payload(&patch, false) {
        tracing::warn!(detail, "var patch rejected");
        return unprocessable(detail);
    }
    let db = crate::routing_db::conn().await;
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %e, "tenant txn failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("txn failed: {e}")})),
            )
                .into_response();
        }
    };
    let domain_id = crate::routing_db::domain(&claims);
    let Ok(uid) = id.parse::<uuid::Uuid>() else {
        tracing::warn!("var not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    };
    let row = pbx_db::entities::vars::Entity::find()
        .filter(pbx_db::entities::vars::Column::VarUuid.eq(uid))
        .filter(pbx_db::entities::vars::Column::DomainId.eq(domain_id))
        .one(&txn)
        .await
        .unwrap_or(None);
    let Some(r) = row else {
        tracing::warn!("var not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    };
    let mut am: pbx_db::entities::vars::ActiveModel = r.into();
    if let Some(v) = patch.get("var_value").and_then(|v| v.as_str()) {
        am.var_value = Set(v.to_owned());
    }
    if let Some(v) = patch.get("var_enabled").and_then(|v| v.as_bool()) {
        am.var_enabled = Set(v);
    }
    let row = match am.update(&txn).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "var update failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("update failed: {e}")})),
            )
                .into_response();
        }
    };
    let _ = txn.commit().await;
    propagate_vars();
    (StatusCode::OK, Json(var_to_json(&row))).into_response()
}

#[tracing::instrument(fields(id = %id))]
async fn delete_var(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "var_delete") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %e, "tenant txn failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("txn failed: {e}")})),
            )
                .into_response();
        }
    };
    let domain_id = crate::routing_db::domain(&claims);
    let Ok(uid) = id.parse::<uuid::Uuid>() else {
        tracing::warn!("var not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    };
    let res = pbx_db::entities::vars::Entity::delete_many()
        .filter(pbx_db::entities::vars::Column::VarUuid.eq(uid))
        .filter(pbx_db::entities::vars::Column::DomainId.eq(domain_id))
        .exec(&txn)
        .await;
    match res {
        Ok(r) if r.rows_affected > 0 => {
            let _ = txn.commit().await;
            propagate_vars();
            StatusCode::NO_CONTENT.into_response()
        }
        _ => {
            tracing::warn!("var not found");
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"detail": "not found"})),
            )
                .into_response()
        }
    }
}

pub fn vars_router() -> Router {
    Router::new()
        .route("/api/v1/vars", post(create_var).get(list_vars))
        .route(
            "/api/v1/vars/{id}",
            axum::routing::get(get_var)
                .patch(patch_var)
                .delete(delete_var),
        )
        .layer(axum::middleware::from_fn(crate::require_tenant))
}
