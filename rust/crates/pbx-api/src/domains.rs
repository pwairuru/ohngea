//! Domains router — mirrors `app/domains/router.py` bootstrap/status/list.
//!
//! Order: models → schemas → handlers.
//!
//! models: re-exports `pbx_db::entities::{domains}`.
//! bootstrap/status is PUBLIC (no tenant guard); the rest is tenant-guarded.

use axum::{http::StatusCode, response::IntoResponse, routing::post, Extension, Json, Router};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};

// ---- models ----
use pbx_db::entities::domains;

// ---- schemas ----
#[derive(Debug, serde::Deserialize)]
struct DomainCreate {
    domain_name: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, alias = "domain_description")]
    domain_description: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, serde::Deserialize)]
struct Bootstrap {
    domain_name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, alias = "domain_description")]
    domain_description: Option<String>,
    /// First admin login. No defaults: an absent/empty `admin_password` is
    /// 422 (never `admin`/`admin`), and short passwords are 422 (min 12).
    #[serde(default)]
    admin_username: Option<String>,
    #[serde(default)]
    admin_password: Option<String>,
}

/// Minimum bootstrap admin password length (never the factory `admin`).
const MIN_ADMIN_PASSWORD_LEN: usize = 12;

// ---- handlers ----
async fn bootstrap_status() -> impl IntoResponse {
    let db = crate::routing_db::conn().await;
    // Setup is needed until an admin user exists: boot seeds the `default`
    // domain row with no users, so domain presence alone must NOT count.
    let has = pbx_db::entities::users::Entity::find()
        .one(db)
        .await
        .unwrap_or(None)
        .is_some();
    let has_domains = domains::Entity::find()
        .one(db)
        .await
        .unwrap_or(None)
        .is_some();
    Json(serde_json::json!({"needs_setup": !has, "has_domains": has_domains}))
}

#[tracing::instrument(skip(payload))]
async fn bootstrap(Json(payload): Json<Bootstrap>) -> impl IntoResponse {
    let name = payload.domain_name.trim().to_owned();
    if name.is_empty() {
        tracing::warn!("bootstrap operation rejected: domain_name required");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "domain_name required"})),
        );
    }
    let db = crate::routing_db::conn().await;
    // Already set up once a user exists (boot seeds the `default` domain
    // with no users, so a domain row alone must NOT block first bootstrap).
    if pbx_db::entities::users::Entity::find()
        .one(db)
        .await
        .unwrap_or(None)
        .is_some()
    {
        tracing::warn!("bootstrap operation rejected: already bootstrapped");
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail": "already bootstrapped"})),
        );
    }
    // No factory defaults: the first admin password must be supplied and
    // strong (min 12). Checked after the 409 above so retries on a live
    // system still report "already bootstrapped", and before the domain
    // insert so a weak password never strands a half-bootstrapped tenant.
    let password = payload.admin_password.clone().unwrap_or_default();
    if password.len() < MIN_ADMIN_PASSWORD_LEN {
        tracing::warn!("bootstrap operation rejected: admin_password required (min 12 characters)");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "admin_password required (min 12 characters)"})),
        );
    }
    // bcrypt truncates past 72 bytes: reject up front instead of seeding an
    // admin whose full password can never verify.
    if password.len() > pbx_core::auth::MAX_PASSWORD_BYTES {
        tracing::warn!("bootstrap operation rejected: admin_password too long (max 72 bytes)");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "admin_password too long (max 72 bytes)"})),
        );
    }
    let id = uuid::Uuid::now_v7();
    let now = crate::routing_db::now();
    let am = domains::ActiveModel {
        domain_id: Set(id),
        domain_name: Set(name.clone()),
        enabled: Set(true),
        description: Set(payload
            .description
            .clone()
            .or(payload.domain_description.clone())),
        created_at: Set(now),
        updated_at: Set(now),
    };
    if let Err(e) = am.insert(db).await {
        tracing::error!(error = %e, "bootstrap insert failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"detail": format!("insert failed: {e}")})),
        );
    }
    // Seed global groups + permission catalog + full superadmin grants, then
    // the tenant admin user (Python `create_domain` / PHP `groups::defaults`
    // parity). On seed failure roll the domain back so a retry is possible
    // instead of stranding a half-bootstrapped tenant behind the 409 above.
    let seed_result = async {
        pbx_db::seeds::seed_bootstrap_permissions(db).await?;
        let superadmin = pbx_db::seeds::seed_bootstrap_groups(db).await?;
        pbx_db::seeds::seed_bootstrap_group_permissions(db, superadmin).await?;
        // Per-tenant telephony seed (vars, domain_settings, dialplans with
        // bridges rewritten to this domain, sip_profiles): without it the
        // new tenant has no dialplan rows and every call ends
        // NO_ROUTE_DESTINATION. Idempotent per-domain guards make reseeds
        // safe. This is what makes a fresh server route out of the box.
        pbx_db::seeds::seed_on_boot(db, id, &name).await?;
        // The Sofia profile hunts the single `default` dialplan context, so
        // repoint the seeded default-domain bridges at this tenant (helper
        // is idempotent; later tenants clone rows via the dialplans UI).
        pbx_db::seeds::repoint_default_bridges(db, &name).await?;
        let username = payload
            .admin_username
            .clone()
            .map(|u| u.trim().to_owned())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| "admin".to_owned());
        // Validated above (422 when missing/short): no `admin` fallback.
        let password = payload.admin_password.clone().unwrap_or_default();
        let hash = pbx_core::auth::hash_password(&password);
        pbx_db::seeds::seed_bootstrap_admin(db, id, superadmin, &username, &hash).await?;
        Ok::<String, sea_orm::DbErr>(username)
    }
    .await;
    let admin_username = match seed_result {
        Ok(u) => u,
        Err(e) => {
            tracing::error!(error = %e, "bootstrap operation failed");
            let _ = domains::Entity::delete_by_id(id).exec(db).await;
            tracing::debug!("bootstrap rollback done");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("bootstrap seed failed: {e}")})),
            );
        }
    };
    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "domain_id": id,
            "domain_name": name,
            "enabled": true,
            "admin_username": admin_username,
        })),
    )
}

#[tracing::instrument(skip(payload))]
async fn create_domain(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    Json(payload): Json<DomainCreate>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "domain_add") {
        return (s, j).into_response();
    }
    let name = payload.domain_name.trim().to_owned();
    if name.is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "domain_name required"})),
        )
            .into_response();
    }
    let db = crate::routing_db::conn().await;
    let exists = domains::Entity::find()
        .filter(domains::Column::DomainName.eq(name.clone()))
        .one(db)
        .await
        .unwrap_or(None);
    if exists.is_some() {
        tracing::warn!("domain create rejected: domain exists");
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"detail": "domain exists"})),
        )
            .into_response();
    }
    let id = uuid::Uuid::now_v7();
    let now = crate::routing_db::now();
    let am = domains::ActiveModel {
        domain_id: Set(id),
        domain_name: Set(name.clone()),
        enabled: Set(payload.enabled),
        description: Set(payload
            .description
            .clone()
            .or(payload.domain_description.clone())),
        created_at: Set(now),
        updated_at: Set(now),
    };
    if let Err(e) = am.insert(db).await {
        tracing::error!(error = %e, "domain insert failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"detail": format!("insert failed: {e}")})),
        )
            .into_response();
    }
    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "domain_id": id,
            "domain_name": name,
            "enabled": payload.enabled,
        })),
    )
        .into_response()
}

async fn list_domains(Extension(claims): Extension<pbx_core::auth::Claims>) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "domain_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    // Isolation: `domain_all` (or superadmin/* bypass) sees every tenant;
    // a plain `domain_view` holder sees only their own domain — never the
    // full tenant list. Missing own row → empty, never auto-inserted.
    let rows: Vec<domains::Model> = if crate::tenant::has_permission(&claims, "domain_all") {
        domains::Entity::find().all(db).await.unwrap_or_default()
    } else {
        // Required (never auto-inserting): unknown own tenant → empty list.
        match crate::routing_db::tenant_domain_required(db, &claims).await {
            Ok(own) => domains::Entity::find_by_id(own)
                .one(db)
                .await
                .unwrap_or(None)
                .into_iter()
                .collect(),
            Err(_) => Vec::new(),
        }
    };
    let total = rows.len();
    let data: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "domain_id": r.domain_id,
                "domain_name": r.domain_name,
                "enabled": r.enabled,
                "description": r.description,
                "domain_description": r.description,
            })
        })
        .collect();
    Json(serde_json::json!({"data": data, "total": total})).into_response()
}

async fn get_domain(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "domain_view") {
        return (s, j).into_response();
    }
    // Isolation: other tenants are hidden (404, not 403 — no existence oracle)
    // unless the caller holds `domain_all` (superadmin/* bypass included).
    if id != crate::routing_db::domain(&claims)
        && !crate::tenant::has_permission(&claims, "domain_all")
    {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    }
    let db = crate::routing_db::conn().await;
    let row = domains::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None);
    match row {
        Some(r) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "domain_id": r.domain_id,
                "domain_name": r.domain_name,
                "enabled": r.enabled,
                "description": r.description,
                "domain_description": r.description,
            })),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response(),
    }
}

pub fn domains_bootstrap_router() -> Router {
    Router::new()
        .route(
            "/api/v1/domains/bootstrap/status",
            axum::routing::get(bootstrap_status),
        )
        .route("/api/v1/domains/bootstrap", post(bootstrap))
}

pub fn domains_router() -> Router {
    Router::new()
        .route("/api/v1/domains", post(create_domain).get(list_domains))
        .route("/api/v1/domains/", post(create_domain).get(list_domains))
        .route(
            "/api/v1/domains/{id}",
            axum::routing::get(get_domain)
                .patch(patch_domain)
                .delete(delete_domain),
        )
        .layer(axum::middleware::from_fn(crate::require_tenant))
}

#[tracing::instrument(skip(payload), fields(id = %id))]
async fn patch_domain(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
    Json(payload): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "domain_edit") {
        return (s, j).into_response();
    }
    // Isolation: a scoped caller may only edit its own domain (other
    // tenants are hidden as 404); `domain_all` / superadmin may edit any.
    if id != crate::routing_db::domain(&claims)
        && !crate::tenant::has_permission(&claims, "domain_all")
    {
        tracing::warn!("domain not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    }
    let db = crate::routing_db::conn().await;
    let row = domains::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None);
    let Some(r) = row else {
        tracing::warn!("domain not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    };
    let mut am: domains::ActiveModel = r.into();
    if let Some(v) = payload.get("domain_name").and_then(|v| v.as_str()) {
        am.domain_name = Set(v.to_owned());
    }
    if let Some(v) = payload
        .get("description")
        .or_else(|| payload.get("domain_description"))
        .and_then(|v| v.as_str())
    {
        am.description = Set(Some(v.to_owned()));
    }
    if let Some(v) = payload.get("enabled").and_then(|v| v.as_bool()) {
        am.enabled = Set(v);
    }
    am.updated_at = Set(crate::routing_db::now());
    match am.update(db).await {
        Ok(r) => (
            StatusCode::OK,
            Json(serde_json::json!({"domain_id": r.domain_id, "domain_name": r.domain_name})),
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "domain update failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("update failed: {e}")})),
            )
                .into_response()
        }
    }
}

/// Operational tables whose rows block a domain delete (409 with per-table
/// counts). Auth/settings rows (users, groups, memberships, vars, …) cascade
/// instead — they are tenant-owned and deletable with the tenant.
macro_rules! count_blockers {
    ($db:expr, $id:expr, $blockers:expr, $(($table:literal, $entity:ty, $col:expr)),+ $(,)?) => {{
        $(
            let n = <$entity>::find()
                .filter($col.eq($id))
                .count($db)
                .await
                .unwrap_or(0);
            if n > 0 {
                $blockers.insert($table.to_owned(), n);
            }
        )+
    }};
}

#[tracing::instrument(fields(id = %id))]
async fn delete_domain(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "domain_delete") {
        return (s, j).into_response();
    }
    // Isolation: same rule as get (hidden tenants → 404).
    if id != crate::routing_db::domain(&claims)
        && !crate::tenant::has_permission(&claims, "domain_all")
    {
        tracing::warn!("domain not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    }
    let db = crate::routing_db::conn().await;
    if domains::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap_or(None)
        .is_none()
    {
        tracing::warn!("domain not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    }
    // Live service config blocks the delete: report what references the
    // tenant instead of orphaning a single row.
    let mut blockers: std::collections::BTreeMap<String, u64> = Default::default();
    {
        use pbx_db::entities::*;
        use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
        count_blockers!(
            db,
            id,
            blockers,
            (
                "extensions",
                extensions::Entity,
                extensions::Column::DomainId
            ),
            ("gateways", gateways::Entity, gateways::Column::DomainId),
            ("dialplans", dialplans::Entity, dialplans::Column::DomainId),
            (
                "sip_profiles",
                sip_profiles::Entity,
                sip_profiles::Column::DomainId
            ),
            ("devices", devices::Entity, devices::Column::DomainId),
            ("contacts", contacts::Entity, contacts::Column::DomainId),
            (
                "call_centers",
                call_centers::Entity,
                call_centers::Column::DomainId
            ),
            ("ivr_menus", ivr_menus::Entity, ivr_menus::Column::DomainId),
            (
                "conferences",
                conferences::Entity,
                conferences::Column::DomainId
            ),
            (
                "voicemails",
                voicemails::Entity,
                voicemails::Column::DomainId
            ),
            (
                "ring_groups",
                ring_groups::Entity,
                ring_groups::Column::DomainId
            ),
            ("faxes", faxes::Entity, faxes::Column::DomainId),
            (
                "destinations",
                destinations::Entity,
                destinations::Column::DomainId
            ),
        );
    }
    if !blockers.is_empty() {
        tracing::warn!("domain delete rejected: domain has dependent rows");
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "detail": "domain has dependent rows",
                "blockers": blockers,
            })),
        )
            .into_response();
    }
    // Cascade tenant-owned rows (children before parents for FK order), then
    // the domain itself. Works on sqlite (no FK enforcement) and postgres
    // (mirrors its ON DELETE CASCADE targets explicitly so no orphan survives
    // on either backend).
    //
    // A5: music_on_hold + streams (+ every other omitted operational table
    // with a domain_id) cascade here. The 13 live-service blockers above
    // (extensions … destinations) 409 instead of cascading; everything else
    // with a domain_id must be deleted explicitly or sqlite strands orphans
    // (no FK pragma). Children of blockers are included too so pre-existing
    // sqlite orphans (child row, parent already gone) cannot survive.
    {
        use pbx_db::entities::*;
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        // Voicemail children (voicemails itself blocks; clean sqlite orphans).
        let _ = voicemail_greetings::Entity::delete_many()
            .filter(voicemail_greetings::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = voicemail_messages::Entity::delete_many()
            .filter(voicemail_messages::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = voicemail_options::Entity::delete_many()
            .filter(voicemail_options::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = voicemail_destinations::Entity::delete_many()
            .filter(voicemail_destinations::Column::DomainId.eq(id))
            .exec(db)
            .await;
        // Dialplan / SIP / device children.
        let _ = dialplan_details::Entity::delete_many()
            .filter(dialplan_details::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = sip_profile_domains::Entity::delete_many()
            .filter(sip_profile_domains::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = sip_profile_settings::Entity::delete_many()
            .filter(sip_profile_settings::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = device_lines::Entity::delete_many()
            .filter(device_lines::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = device_settings::Entity::delete_many()
            .filter(device_settings::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = device_keys::Entity::delete_many()
            .filter(device_keys::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = device_profiles::Entity::delete_many()
            .filter(device_profiles::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = device_profile_keys::Entity::delete_many()
            .filter(device_profile_keys::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = device_profile_settings::Entity::delete_many()
            .filter(device_profile_settings::Column::DomainId.eq(id))
            .exec(db)
            .await;
        // Call-routing children.
        let _ = ring_group_members::Entity::delete_many()
            .filter(ring_group_members::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = ring_group_users::Entity::delete_many()
            .filter(ring_group_users::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = call_center_agents::Entity::delete_many()
            .filter(call_center_agents::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = call_center_tiers::Entity::delete_many()
            .filter(call_center_tiers::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = ivr_menu_options::Entity::delete_many()
            .filter(ivr_menu_options::Column::DomainId.eq(id))
            .exec(db)
            .await;
        // Conference children + standalone centers/rooms/sessions (separate
        // tables from the `conferences` blocker — they would otherwise orphan).
        let _ = conference_users::Entity::delete_many()
            .filter(conference_users::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = conference_controls::Entity::delete_many()
            .filter(conference_controls::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = conference_control_details::Entity::delete_many()
            .filter(conference_control_details::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = conference_profiles::Entity::delete_many()
            .filter(conference_profiles::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = conference_profile_params::Entity::delete_many()
            .filter(conference_profile_params::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = conference_session_details::Entity::delete_many()
            .filter(conference_session_details::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = conference_sessions::Entity::delete_many()
            .filter(conference_sessions::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = conference_room_users::Entity::delete_many()
            .filter(conference_room_users::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = conference_rooms::Entity::delete_many()
            .filter(conference_rooms::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = conference_centers::Entity::delete_many()
            .filter(conference_centers::Column::DomainId.eq(id))
            .exec(db)
            .await;
        // Fax children (fax itself blocks).
        let _ = fax_queue::Entity::delete_many()
            .filter(fax_queue::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = fax_files::Entity::delete_many()
            .filter(fax_files::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = fax_logs::Entity::delete_many()
            .filter(fax_logs::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = fax_users::Entity::delete_many()
            .filter(fax_users::Column::DomainId.eq(id))
            .exec(db)
            .await;
        // Contact children (contacts itself blocks).
        let _ = contact_addresses::Entity::delete_many()
            .filter(contact_addresses::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = contact_phones::Entity::delete_many()
            .filter(contact_phones::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = contact_emails::Entity::delete_many()
            .filter(contact_emails::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = contact_urls::Entity::delete_many()
            .filter(contact_urls::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = contact_notes::Entity::delete_many()
            .filter(contact_notes::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = contact_attachments::Entity::delete_many()
            .filter(contact_attachments::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = contact_groups::Entity::delete_many()
            .filter(contact_groups::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = contact_relations::Entity::delete_many()
            .filter(contact_relations::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = contact_settings::Entity::delete_many()
            .filter(contact_settings::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = contact_times::Entity::delete_many()
            .filter(contact_times::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = contact_users::Entity::delete_many()
            .filter(contact_users::Column::DomainId.eq(id))
            .exec(db)
            .await;
        // Spillover-B operational tables (A5 required: music_on_hold +
        // streams; the rest previously orphaned on sqlite domain delete).
        let _ = music_on_hold::Entity::delete_many()
            .filter(music_on_hold::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = streams::Entity::delete_many()
            .filter(streams::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = feature_codes::Entity::delete_many()
            .filter(feature_codes::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = phrase_details::Entity::delete_many()
            .filter(phrase_details::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = phrases::Entity::delete_many()
            .filter(phrases::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = pin_numbers::Entity::delete_many()
            .filter(pin_numbers::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = number_translation_details::Entity::delete_many()
            .filter(number_translation_details::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = number_translations::Entity::delete_many()
            .filter(number_translations::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = time_conditions::Entity::delete_many()
            .filter(time_conditions::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = call_flows::Entity::delete_many()
            .filter(call_flows::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = call_block::Entity::delete_many()
            .filter(call_block::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = call_broadcasts::Entity::delete_many()
            .filter(call_broadcasts::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = bridges::Entity::delete_many()
            .filter(bridges::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = follow_me_destinations::Entity::delete_many()
            .filter(follow_me_destinations::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = follow_me::Entity::delete_many()
            .filter(follow_me::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = call_forwards::Entity::delete_many()
            .filter(call_forwards::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = access_control_nodes::Entity::delete_many()
            .filter(access_control_nodes::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = access_controls::Entity::delete_many()
            .filter(access_controls::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = fifo_members::Entity::delete_many()
            .filter(fifo_members::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = fifo::Entity::delete_many()
            .filter(fifo::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = emergency_logs::Entity::delete_many()
            .filter(emergency_logs::Column::DomainId.eq(id))
            .exec(db)
            .await;
        // Extension / auth / billing adjuncts.
        let _ = extension_users::Entity::delete_many()
            .filter(extension_users::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = extension_settings::Entity::delete_many()
            .filter(extension_settings::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = refresh_tokens::Entity::delete_many()
            .filter(refresh_tokens::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = database_transactions::Entity::delete_many()
            .filter(database_transactions::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = cdr::Entity::delete_many()
            .filter(cdr::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = cdr_archive::Entity::delete_many()
            .filter(cdr_archive::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = call_recordings::Entity::delete_many()
            .filter(call_recordings::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = recordings::Entity::delete_many()
            .filter(recordings::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = dashboards::Entity::delete_many()
            .filter(dashboards::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = dashboard_widgets::Entity::delete_many()
            .filter(dashboard_widgets::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = email_queue_attachments::Entity::delete_many()
            .filter(email_queue_attachments::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = email_templates::Entity::delete_many()
            .filter(email_templates::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = remaining_record::Entity::delete_many()
            .filter(remaining_record::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = domain_plugins::Entity::delete_many()
            .filter(domain_plugins::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = domain_apps::Entity::delete_many()
            .filter(domain_apps::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = webrtc_settings::Entity::delete_many()
            .filter(webrtc_settings::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = xml_cdr_extensions::Entity::delete_many()
            .filter(xml_cdr_extensions::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = xml_cdr_json::Entity::delete_many()
            .filter(xml_cdr_json::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = xml_cdr_flow::Entity::delete_many()
            .filter(xml_cdr_flow::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = xml_cdr_logs::Entity::delete_many()
            .filter(xml_cdr_logs::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = xml_cdr_transcripts::Entity::delete_many()
            .filter(xml_cdr_transcripts::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = user_groups::Entity::delete_many()
            .filter(user_groups::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = group_permissions::Entity::delete_many()
            .filter(group_permissions::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = user_settings::Entity::delete_many()
            .filter(user_settings::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = user_logs::Entity::delete_many()
            .filter(user_logs::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = users::Entity::delete_many()
            .filter(users::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = groups::Entity::delete_many()
            .filter(groups::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = domain_settings::Entity::delete_many()
            .filter(domain_settings::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = vars::Entity::delete_many()
            .filter(vars::Column::DomainId.eq(id))
            .exec(db)
            .await;
        let _ = email_queue::Entity::delete_many()
            .filter(email_queue::Column::DomainId.eq(id))
            .exec(db)
            .await;
    }
    match domains::Entity::delete_by_id(id).exec(db).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            tracing::error!(error = %e, "domain delete failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("delete failed: {e}")})),
            )
                .into_response()
        }
    }
}
