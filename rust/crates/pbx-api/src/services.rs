//! Services registry — mirrors `fusionpbx/core/services` (`v_services`
//! CRUD pages, perms `service_view/add/edit/delete/all`).
//!
//! Order: models → schemas → handlers.
//!
//! models: `pbx_db::entities::services` (global table, no domain_id —
//! parity with PHP `table.parent = ''`). No tenant filter; every handler
//! gates on its `service_*` permission via `deny_if_missing`.

use axum::{http::StatusCode, response::IntoResponse, routing::post, Extension, Json, Router};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    Set,
};
use serde::Deserialize;

// ---- models ----
use pbx_db::entities::services;

// ---- schemas ----
#[derive(Debug, Deserialize)]
struct ServiceCreate {
    #[serde(default)]
    service_name: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    service_category: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    service_file: Option<String>,
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    service_enabled: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    service_description: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

fn pick(primary: &Option<String>, alias: &Option<String>) -> Option<String> {
    primary
        .as_deref()
        .or(alias.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn ser(r: &services::Model) -> serde_json::Value {
    serde_json::json!({
        "service_uuid": r.service_uuid,
        "service_name": r.service_name,
        "service_category": r.service_category,
        "service_file": r.service_file,
        "service_enabled": r.service_enabled,
        "enabled": r.service_enabled,
        "service_description": r.service_description,
    })
}

// ---- handlers ----
#[tracing::instrument(skip(payload))]
async fn create_service(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    Json(payload): Json<ServiceCreate>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "service_add") {
        return (s, j).into_response();
    }
    let Some(name) = pick(&payload.service_name, &payload.name) else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "service_name required"})),
        )
            .into_response();
    };
    let db = crate::routing_db::conn().await;
    let now = crate::routing_db::now();
    let am = services::ActiveModel {
        service_uuid: Set(uuid::Uuid::now_v7()),
        service_name: Set(Some(name)),
        service_category: Set(pick(&payload.service_category, &payload.category)),
        service_file: Set(pick(&payload.service_file, &payload.file)),
        service_enabled: Set(payload.service_enabled.or(payload.enabled).unwrap_or(true)),
        service_description: Set(pick(&payload.service_description, &payload.description)),
        created_at: Set(now),
        updated_at: Set(now),
    };
    match am.insert(db).await {
        Ok(r) => (StatusCode::CREATED, Json(ser(&r))).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "service insert failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("insert failed: {e}")})),
            )
                .into_response()
        }
    }
}

async fn list_services(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "service_view") {
        return (s, j).into_response();
    }
    let lq = crate::list_query::ListQuery::from_params(&params);
    let page = lq.page;
    let per_page = lq.per_page;
    let raw_query = raw_query.as_deref();
    let db = crate::routing_db::conn().await;
    use services::Column as SvcCol;
    let mut sel = services::Entity::find();
    if let Some(q) = lq.q.as_deref() {
        sel = sel.filter(crate::list_query::search_condition(
            &[
                SvcCol::ServiceName,
                SvcCol::ServiceCategory,
                SvcCol::ServiceFile,
                SvcCol::ServiceDescription,
            ],
            q,
        ));
    }
    use crate::list_query::{ci_equals, parse_bool};
    let mut filter_condition = Condition::all();
    for (field, value) in &lq.filters {
        let expr = match field.as_str() {
            "service_name" | "name" => Some(ci_equals(SvcCol::ServiceName, value)),
            "service_category" | "category" => Some(ci_equals(SvcCol::ServiceCategory, value)),
            "service_file" | "file" => Some(ci_equals(SvcCol::ServiceFile, value)),
            "service_description" | "description" => {
                Some(ci_equals(SvcCol::ServiceDescription, value))
            }
            "service_enabled" | "enabled" => {
                parse_bool(value).map(|v| SvcCol::ServiceEnabled.eq(v))
            }
            _ => None,
        };
        if let Some(expr) = expr {
            filter_condition = filter_condition.add(expr);
        }
    }
    if !lq.filters.is_empty() {
        sel = sel.filter(filter_condition);
    }
    let order = lq.order();
    let sort_key = lq.sort.as_deref().unwrap_or("service_name");
    sel = match sort_key {
        "service_category" | "category" => sel.order_by(SvcCol::ServiceCategory, order.clone()),
        "service_file" | "file" => sel.order_by(SvcCol::ServiceFile, order.clone()),
        "service_enabled" | "enabled" => sel.order_by(SvcCol::ServiceEnabled, order.clone()),
        "service_description" | "description" => {
            sel.order_by(SvcCol::ServiceDescription, order.clone())
        }
        "created_at" => sel.order_by(SvcCol::CreatedAt, order.clone()),
        "updated_at" => sel.order_by(SvcCol::UpdatedAt, order.clone()),
        "service_uuid" => sel.order_by(SvcCol::ServiceUuid, order.clone()),
        _ => sel.order_by(SvcCol::ServiceName, order.clone()),
    };
    if sort_key != "service_uuid" {
        sel = sel.order_by(SvcCol::ServiceUuid, order.clone());
    }
    let paginator = sel.paginate(db, per_page);
    let total = paginator.num_items().await.unwrap_or(0);
    let rows = match lq.page_index(total) {
        Some(index) => paginator.fetch_page(index).await.unwrap_or_default(),
        None => Vec::new(),
    };
    let data: Vec<serde_json::Value> = rows.iter().map(ser).collect();
    (
        crate::list_query::paged_headers_with_query(
            "/api/v1/services",
            raw_query,
            page,
            per_page,
            total,
        ),
        Json(crate::paged_body(data, total, page, per_page)),
    )
        .into_response()
}

async fn get_service(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "service_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    match services::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    {
        Some(r) => (StatusCode::OK, Json(ser(&r))).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Service not found"})),
        )
            .into_response(),
    }
}

#[tracing::instrument(skip(payload), fields(id = %id))]
async fn patch_service(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
    Json(payload): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "service_edit") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let Some(row) = services::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    else {
        tracing::warn!("service not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Service not found"})),
        )
            .into_response();
    };
    let mut am: services::ActiveModel = row.into();
    if let Some(v) = payload
        .get("service_name")
        .or_else(|| payload.get("name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        am.service_name = Set(Some(v.to_owned()));
    }
    if payload
        .get("service_category")
        .or_else(|| payload.get("category"))
        .is_some()
    {
        am.service_category = Set(payload
            .get("service_category")
            .or_else(|| payload.get("category"))
            .and_then(|v| v.as_str())
            .map(str::to_owned));
    }
    if payload
        .get("service_file")
        .or_else(|| payload.get("file"))
        .is_some()
    {
        am.service_file = Set(payload
            .get("service_file")
            .or_else(|| payload.get("file"))
            .and_then(|v| v.as_str())
            .map(str::to_owned));
    }
    if let Some(v) = payload
        .get("service_enabled")
        .or_else(|| payload.get("enabled"))
        .and_then(|v| v.as_bool())
    {
        am.service_enabled = Set(v);
    }
    if payload
        .get("service_description")
        .or_else(|| payload.get("description"))
        .is_some()
    {
        am.service_description = Set(payload
            .get("service_description")
            .or_else(|| payload.get("description"))
            .and_then(|v| v.as_str())
            .map(str::to_owned));
    }
    am.updated_at = Set(crate::routing_db::now());
    match am.update(db).await {
        Ok(r) => (StatusCode::OK, Json(ser(&r))).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "service update failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("update failed: {e}")})),
            )
                .into_response()
        }
    }
}

#[tracing::instrument(fields(id = %id))]
async fn delete_service(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "service_delete") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let Some(row) = services::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
    else {
        tracing::warn!("service not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Service not found"})),
        )
            .into_response();
    };
    let am: services::ActiveModel = row.into();
    match am.delete(db).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            tracing::error!(error = %e, "service delete failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("delete failed: {e}")})),
            )
                .into_response()
        }
    }
}

pub fn services_router() -> Router {
    Router::new()
        .route("/api/v1/services", post(create_service).get(list_services))
        .route("/api/v1/services/", post(create_service).get(list_services))
        .route(
            "/api/v1/services/{id}",
            axum::routing::get(get_service)
                .patch(patch_service)
                .delete(delete_service),
        )
        .layer(axum::middleware::from_fn(crate::require_tenant))
}
