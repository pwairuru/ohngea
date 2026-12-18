//! FS XML handler — mirrors `app/freeswitch/xml_router.py`
//! (directory/dialplan/configuration) with a 60s in-memory cache
//! (mirrors `app/freeswitch/cache.py`) and IP-fallback note.
//!
//! Cache sits in front of the SeaORM/postgres render; `invalidate_cache`
//! is the invalidation hook vars PATCH/DELETE already call.

use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Extension as AxExtension, Router,
};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

fn cache() -> &'static tokio::sync::RwLock<pbx_fs::cache::XmlCache> {
    static C: OnceLock<tokio::sync::RwLock<pbx_fs::cache::XmlCache>> = OnceLock::new();
    C.get_or_init(|| tokio::sync::RwLock::new(pbx_fs::cache::XmlCache::new()))
}

/// Invalidate the FS XML cache (called by vars PATCH/DELETE).
pub fn invalidate_cache() {
    // Best-effort: only used in tests/single-threaded paths.
    if let Ok(mut guard) = cache().try_write() {
        tracing::debug!("fs_xml cache invalidated (full wipe)");
        *guard = pbx_fs::cache::XmlCache::new();
    }
}

/// Drop one FS XML cache key (Task 5 CRUD triggers: per-key invalidate,
/// not full wipe). Configuration keys are tenant-suffixed
/// (`configuration:{section}:{tenant}`,
/// `configuration:ivr.conf:{menu}:{tenant}`), so dropping the stem also
/// drops every `stem:{suffix}` key — existing CRUD callers invalidate the
/// stem and stay correct without changes.)
pub fn invalidate_key(key: &str) {
    if let Ok(mut guard) = cache().try_write() {
        tracing::debug!(cache_key = key, "fs_xml cache key invalidated");
        guard.remove(key);
        guard.remove_prefix(&format!("{key}:"));
    }
}

/// Drop every FS XML cache key with `prefix` (e.g. `configuration:ivr.conf`
/// covers per-menu `configuration:ivr.conf:{uuid}` keys).
pub fn invalidate_prefix(prefix: &str) {
    if let Ok(mut guard) = cache().try_write() {
        tracing::debug!(cache_prefix = prefix, "fs_xml cache prefix invalidated");
        guard.remove_prefix(prefix);
    }
}

/// Best-effort propagation over real ESL (`try_api`, never the mock
/// fallback); failures emit `tracing::warn!` with the redacted command.
/// DB writes already succeeded — callers never fail HTTP on ESL errors.
pub fn propagate_esl(commands: &[&str]) {
    let esl = pbx_fs::esl::RealEs::from_env();
    for cmd in commands {
        if esl.try_api(cmd).is_none() {
            tracing::warn!(
                cmd = crate::logging::redact_esl(cmd),
                "esl propagate failed"
            );
        }
    }
}

/// Switch hostname for hostname-scoped rows (`v_vars.var_hostname`,
/// `v_sip_profiles.hostname`, `v_gateways.hostname`; Lua `hostname` parity).
/// Containers set `HOSTNAME`; empty means "no hostname rows match".
fn local_hostname() -> String {
    std::env::var("HOSTNAME").unwrap_or_default()
}

/// Full-domain directory document: every enabled extension with its
/// stored password. mod_sofia resolves REGISTER users from this.
/// Enriched per lua `directory.lua` + PHP `extension.php`: joins
/// `voicemails` (on alias-or-extension) and enabled
/// `extension_settings` rows per extension.
async fn domain_document(domain: &str, tenant_scope: Option<uuid::Uuid>) -> String {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let db = crate::routing_db::conn().await;
    let domain_id = match pbx_db::entities::domains::Entity::find()
        .filter(pbx_db::entities::domains::Column::DomainName.eq(domain.to_owned()))
        .one(db)
        .await
        .unwrap_or(None)
    {
        // Tenant bearer callers may only fetch their own directory. A
        // requested foreign (or unknown) domain renders an empty shell so
        // one tenant can never read another tenant's extension passwords.
        Some(d) if tenant_scope.is_none() || tenant_scope == Some(d.domain_id) => d.domain_id,
        _ => return pbx_fs::xml::build_directory_xml_multi(domain, &[]),
    };
    let rows = pbx_db::entities::extensions::Entity::find()
        .filter(pbx_db::entities::extensions::Column::DomainId.eq(domain_id))
        .filter(pbx_db::entities::extensions::Column::Enabled.eq(true))
        .all(db)
        .await
        .unwrap_or_default();
    if rows.is_empty() {
        return pbx_fs::xml::build_directory_xml_multi(domain, &[]);
    }
    let ext_ids: Vec<uuid::Uuid> = rows.iter().map(|r| r.extension_uuid).collect();
    let vms = pbx_db::entities::voicemails::Entity::find()
        .filter(
            sea_orm::Condition::any()
                .add(pbx_db::entities::voicemails::Column::DomainId.eq(domain_id))
                .add(pbx_db::entities::voicemails::Column::DomainId.is_null()),
        )
        .all(db)
        .await
        .unwrap_or_default();
    let settings = pbx_db::entities::extension_settings::Entity::find()
        .filter(pbx_db::entities::extension_settings::Column::ExtensionUuid.is_in(ext_ids))
        .filter(pbx_db::entities::extension_settings::Column::ExtensionSettingEnabled.eq(true))
        .all(db)
        .await
        .unwrap_or_default();
    let users: Vec<pbx_fs::xml::DirectoryUser> = rows
        .iter()
        .map(|r| {
            // Lua parity: voicemail_id matches the alias when set, else the
            // extension.
            let vm_id = r
                .number_alias
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(r.extension.as_str());
            let vm = vms.iter().find(|v| v.voicemail_id == vm_id);
            let owned: Vec<pbx_db::entities::extension_settings::Model> = settings
                .iter()
                .filter(|s| s.extension_uuid == r.extension_uuid)
                .cloned()
                .collect();
            directory_user_from_row(r, domain, domain_id, vm, &owned)
        })
        .collect();
    pbx_fs::xml::build_directory_xml_users(domain, &users)
}

/// Map one extension row (+ voicemail + settings joins) to the enriched
/// directory struct (lua `directory.lua` variable mapping).
fn directory_user_from_row(
    r: &pbx_db::entities::extensions::Model,
    domain_name: &str,
    domain_id: uuid::Uuid,
    vm: Option<&pbx_db::entities::voicemails::Model>,
    settings: &[pbx_db::entities::extension_settings::Model],
) -> pbx_fs::xml::DirectoryUser {
    let mut u =
        pbx_fs::xml::DirectoryUser::minimal(&r.extension, &r.password.clone().unwrap_or_default());
    u.number_alias.clone_from(&r.number_alias);
    u.cidr.clone_from(&r.cidr);
    u.dial_string.clone_from(&r.dial_string);
    u.call_timeout = r.call_timeout;
    u.user_context.clone_from(&r.user_context);
    u.domain_uuid = Some(domain_id.to_string());
    u.extension_uuid = Some(r.extension_uuid.to_string());
    u.accountcode.clone_from(&r.accountcode);
    u.toll_allow.clone_from(&r.toll_allow);
    u.call_group.clone_from(&r.call_group);
    u.call_screen_enabled = r.call_screen_enabled;
    if !r.effective_caller_id_name.is_empty() {
        u.effective_caller_id_name = Some(r.effective_caller_id_name.clone());
    }
    u.effective_caller_id_number
        .clone_from(&r.effective_caller_id_number);
    u.outbound_caller_id_name
        .clone_from(&r.outbound_caller_id_name);
    u.outbound_caller_id_number
        .clone_from(&r.outbound_caller_id_number);
    u.emergency_caller_id_name
        .clone_from(&r.emergency_caller_id_name);
    u.emergency_caller_id_number
        .clone_from(&r.emergency_caller_id_number);
    u.directory_first_name.clone_from(&r.directory_first_name);
    u.directory_last_name.clone_from(&r.directory_last_name);
    u.directory_visible = r.directory_visible;
    u.directory_exten_visible = r.directory_exten_visible;
    u.limit_max.clone_from(&r.limit_max);
    u.limit_destination.clone_from(&r.limit_destination);
    u.missed_call_app.clone_from(&r.missed_call_app);
    u.missed_call_data.clone_from(&r.missed_call_data);
    u.user_record.clone_from(&r.user_record);
    u.hold_music.clone_from(&r.hold_music);
    u.auth_acl.clone_from(&r.auth_acl);
    u.sip_force_contact.clone_from(&r.sip_force_contact);
    u.sip_force_expires = r.sip_force_expires.map(|n| n.to_string());
    u.nibble_account.clone_from(&r.nibble_account);
    u.mwi_account.clone_from(&r.mwi_account);
    u.sip_bypass_media.clone_from(&r.sip_bypass_media);
    u.absolute_codec_string.clone_from(&r.absolute_codec_string);
    u.force_ping = r.force_ping;
    u.max_registrations.clone_from(&r.max_registrations);
    u.forward_all_enabled = r.forward_all_enabled;
    u.forward_all_destination
        .clone_from(&r.forward_all_destination);
    u.forward_busy_enabled = r.forward_busy_enabled;
    u.forward_busy_destination
        .clone_from(&r.forward_busy_destination);
    u.forward_no_answer_enabled = r.forward_no_answer_enabled;
    u.forward_no_answer_destination
        .clone_from(&r.forward_no_answer_destination);
    u.forward_user_not_registered_enabled = r.forward_user_not_registered_enabled;
    u.forward_user_not_registered_destination
        .clone_from(&r.forward_user_not_registered_destination);
    u.follow_me_enabled = r.follow_me_enabled;
    u.do_not_disturb = r.do_not_disturb;
    u.extension_language.clone_from(&r.extension_language);
    u.extension_dialect.clone_from(&r.extension_dialect);
    u.extension_voice.clone_from(&r.extension_voice);
    if let Some(v) = vm {
        u.vm_password = Some(v.voicemail_password.clone());
        u.vm_enabled = if v.enabled {
            "true".to_owned()
        } else {
            "false".to_owned()
        };
        u.vm_mail_to.clone_from(&v.voicemail_mail_to);
        u.vm_attach_file = Some(match v.voicemail_attach_file {
            Some(true) => "true".to_owned(),
            _ => "false".to_owned(),
        });
        u.vm_keep_local_after_email = Some(match v.voicemail_local_after_email {
            Some(false) => "false".to_owned(),
            _ => "true".to_owned(),
        });
    }
    u.settings = settings
        .iter()
        .filter_map(|s| {
            s.extension_setting_type
                .as_deref()
                .map(|t| pbx_fs::xml::ExtSetting {
                    setting_type: t.to_owned(),
                    name: s.extension_setting_name.clone(),
                    value: s.extension_setting_value.clone(),
                })
        })
        .collect();
    let _ = domain_name;
    u
}

/// Per-user directory document, enriched like the domain document.
/// Strict tenant scoping first (`domain_id` + extension-or-alias); legacy
/// compat shim second (pre-domain rows carry the requested domain in
/// `dial_string`). Unknown user/domain → None (bare-shell fallback).
async fn single_user_document(
    domain: &str,
    user: &str,
    tenant_scope: Option<uuid::Uuid>,
) -> Option<String> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let db = crate::routing_db::conn().await;
    if let Some(dom) = pbx_db::entities::domains::Entity::find()
        .filter(pbx_db::entities::domains::Column::DomainName.eq(domain.to_owned()))
        .one(db)
        .await
        .unwrap_or(None)
    {
        if tenant_scope.is_some() && tenant_scope != Some(dom.domain_id) {
            return None;
        }
        let row = pbx_db::entities::extensions::Entity::find()
            .filter(pbx_db::entities::extensions::Column::DomainId.eq(dom.domain_id))
            .filter(
                sea_orm::Condition::any()
                    .add(pbx_db::entities::extensions::Column::Extension.eq(user.to_owned()))
                    .add(pbx_db::entities::extensions::Column::NumberAlias.eq(user.to_owned())),
            )
            .filter(pbx_db::entities::extensions::Column::Enabled.eq(true))
            .one(db)
            .await
            .unwrap_or(None);
        if let Some(r) = row {
            return Some(enriched_doc_for_row(domain, dom.domain_id, &r, db).await);
        }
    }
    // Legacy shim: rows created before the domain existed carry the
    // requested domain label in `dial_string` (extensions compat shim).
    // Tenant-scoped callers may only resolve rows they own.
    let mut legacy = pbx_db::entities::extensions::Entity::find()
        .filter(pbx_db::entities::extensions::Column::Extension.eq(user.to_owned()))
        .filter(pbx_db::entities::extensions::Column::DialString.eq(domain.to_owned()))
        .filter(pbx_db::entities::extensions::Column::Enabled.eq(true));
    if let Some(scope) = tenant_scope {
        legacy = legacy.filter(pbx_db::entities::extensions::Column::DomainId.eq(scope));
    }
    let row = legacy.one(db).await.unwrap_or(None);
    match row {
        Some(r) => {
            let did = r.domain_id;
            Some(enriched_doc_for_row(domain, did, &r, db).await)
        }
        None => None,
    }
}

async fn enriched_doc_for_row(
    domain: &str,
    domain_id: uuid::Uuid,
    r: &pbx_db::entities::extensions::Model,
    db: &sea_orm::DatabaseConnection,
) -> String {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let vm_id = r
        .number_alias
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(r.extension.as_str())
        .to_owned();
    let vm = pbx_db::entities::voicemails::Entity::find()
        .filter(pbx_db::entities::voicemails::Column::DomainId.eq(domain_id))
        .filter(pbx_db::entities::voicemails::Column::VoicemailId.eq(vm_id))
        .one(db)
        .await
        .unwrap_or(None);
    let settings = pbx_db::entities::extension_settings::Entity::find()
        .filter(pbx_db::entities::extension_settings::Column::ExtensionUuid.eq(r.extension_uuid))
        .filter(pbx_db::entities::extension_settings::Column::ExtensionSettingEnabled.eq(true))
        .all(db)
        .await
        .unwrap_or_default();
    let u = directory_user_from_row(r, domain, domain_id, vm.as_ref(), &settings);
    pbx_fs::xml::build_directory_xml_users(domain, std::slice::from_ref(&u))
}

/// Full-domain dialplan document: every enabled dialplan with its ordered
/// details, grouped by context (PHP `dialplan_xml.php` parity). Falls back
/// to the static skeleton when the DB has no rows.
async fn dialplan_document_for_domain(
    claims_domain: &str,
    fallback_ctx: &str,
    fs_service: bool,
) -> String {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let db = crate::routing_db::conn().await;
    let mut domain_id = match claims_domain.parse::<uuid::Uuid>() {
        Ok(id) => id,
        Err(_) => match pbx_db::entities::domains::Entity::find()
            .filter(pbx_db::entities::domains::Column::DomainName.eq(claims_domain.to_owned()))
            .one(db)
            .await
            .unwrap_or(None)
        {
            Some(d) => d.domain_id,
            None => crate::routing_db::domain(&pbx_core::auth::Claims {
                sub: String::new(),
                domain_id: claims_domain.to_owned(),
                username: String::new(),
                permissions: vec![],
                exp: 0,
                iat: 0,
                jti: None,
                aud: pbx_core::auth::ACCESS_AUD.to_string(),
            }),
        },
    };
    // FS POST path: mod_xml_curl POSTs with empty query, so `require_fs_or_tenant`
    // minted claims with nil-UUID tenant. Resolve the real tenant from the
    // hunt context (usually the domain name) so POST dialplan hunts serve rows
    // instead of the skeleton. JWT path keeps strict claims scoping.
    if domain_id.is_nil() && fs_service {
        if let Ok(Some(d)) = pbx_db::entities::domains::Entity::find()
            .filter(pbx_db::entities::domains::Column::DomainName.eq(fallback_ctx.to_owned()))
            .one(db)
            .await
        {
            domain_id = d.domain_id;
        }
    }
    // Tenant isolation: serve only this tenant's dialplans. Unknown tenants
    // (derived UUID with no rows) fall through to the static skeleton in
    // `dialplan_document` — never another tenant's rows.
    // Last-chance: if scoped rows are empty but the hunt context names a real
    // domain, serve that domain (covers FS POST where claims were nil).
    let doc = dialplan_document(&domain_id, fallback_ctx).await;
    // Only the switch's Basic/service identity (which cannot name a tenant
    // in its claims) may resolve a hunt context to another domain. A tenant
    // bearer token stays strictly on its own dialplan rows.
    if fs_service && doc.contains("local_extension") && fallback_ctx.contains('.') {
        if let Ok(Some(d)) = pbx_db::entities::domains::Entity::find()
            .filter(pbx_db::entities::domains::Column::DomainName.eq(fallback_ctx.to_owned()))
            .one(db)
            .await
        {
            if d.domain_id != domain_id {
                return dialplan_document(&d.domain_id, fallback_ctx).await;
            }
        }
    }
    doc
}

/// Per-domain fraud caps (T-fraud track).
///
/// Policy source: the caller's extension row within the domain (directory
/// `toll_allow` / `limit_max` / `limit_destination` / `call_timeout`
/// parity). Every field is optional: a missing/blank/unparseable field
/// means "no policy" and fails open, so domains without policy rows keep
/// today's routing byte-identical (the dialplan render path is untouched —
/// the destination is only known at originate/bridge time, which is where
/// [`enforce_fraud_caps`] runs).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FraudPolicy {
    /// Allowlist of destination classes (`local`, `domestic`,
    /// `international`; `:`/`,`/whitespace separated, case-insensitive —
    /// stored `:`-normalized by `norm_toll_allow`). `None`/blank = no gate.
    pub toll_allow: Option<String>,
    /// Concurrent-call ceiling for the domain (extension `limit_max`).
    /// `None`/blank/unparseable = uncapped (fail open).
    pub limit_max: Option<String>,
    /// Over-limit reroute target (extension `limit_destination`): when set,
    /// capped calls are routed here instead of refused.
    pub limit_destination: Option<String>,
    /// Per-leg timeout request (extension `call_timeout`, seconds).
    pub call_timeout: Option<i32>,
}

/// Deny outcome of [`enforce_fraud_caps`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FraudDeny {
    /// Destination class outside the `toll_allow` allowlist.
    Toll { dest_class: &'static str },
    /// `live_count` reached `limit_max`. `route_to` is the
    /// `limit_destination` reroute target when one is configured
    /// (route there instead of refusing); `None` means refuse.
    Concurrent { route_to: Option<String> },
}

/// Hard ceiling for originated-leg timeouts (the "domain-max 60s"): an
/// extension `call_timeout` above this is clamped, never honored.
pub const FRAUD_MAX_CALL_TIMEOUT_SECS: u32 = 60;

/// Classify a dialed destination into a toll class:
/// `international` (`+`/`00`/`011` prefix), `local` (short on-net
/// numbers, feature codes and named destinations), `domestic`
/// (everything else — national long-distance).
///
/// Visual separators (`-`, `.`, space, `(`, `)`) and `tel:`/`sip:`/`user/`
/// prefixes are stripped BEFORE classification so formatted numbers cannot
/// dodge the gate (`415-555-1212` is domestic, NOT local — Critical 1 fix).
/// The `+`/`00`/`011` international markers survive stripping.
pub fn classify_destination(dest: &str) -> &'static str {
    let mut d = dest.trim();
    for prefix in ["sip:", "user/", "tel:"] {
        if let Some(rest) = d.strip_prefix(prefix) {
            d = rest;
        }
    }
    let d = d.split('@').next().unwrap_or("").trim();
    let norm: String = d
        .chars()
        .filter(|c| !(matches!(c, '-' | '.' | '(' | ')') || c.is_whitespace()))
        .collect();
    if norm.starts_with('+') {
        return "international";
    }
    let digits: String = norm.chars().filter(|c| c.is_ascii_digit()).collect();
    if (norm.starts_with("00") || norm.starts_with("011")) && digits.len() > 4 {
        return "international";
    }
    if norm.is_empty() || digits.len() != norm.len() {
        // Feature codes (`*98`), named destinations, SIP URIs: on-net.
        return "local";
    }
    if digits.len() <= 7 {
        return "local";
    }
    "domestic"
}

/// `true` when the `toll_allow` allowlist admits `class` (tokens split on
/// `:`/`,`/`;`/whitespace, case-insensitive — PHP stores `:`-normalized,
/// the API accepts `,` too).
pub fn toll_permits(toll_allow: &str, class: &str) -> bool {
    toll_allow
        .split(|c| c == ':' || c == ',' || c == ';' || char::is_whitespace(c))
        .any(|token| token.eq_ignore_ascii_case(class))
}

/// Parse an extension `limit_max` into a usable ceiling: positive integers
/// only (`None`/blank/garbage/`0` = no cap → fail open).
pub fn parse_limit_max(limit_max: &str) -> Option<u32> {
    limit_max.trim().parse::<u32>().ok().filter(|&n| n >= 1)
}

/// Effective originated-leg timeout: the extension `call_timeout` clamped
/// to the domain-max 60s. `None` = no policy → leave the originate command
/// byte-identical (no timeout vars threaded).
pub fn effective_call_timeout(policy: &FraudPolicy) -> Option<u32> {
    policy
        .call_timeout
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n >= 1)
        .map(|n| n.min(FRAUD_MAX_CALL_TIMEOUT_SECS))
}

/// Toll verdict for one destination: `Some(class)` when an explicit
/// `toll_allow` exists and the destination's class is outside it,
/// `None` when permitted OR when no policy is set (fail open).
pub fn toll_denied(policy: &FraudPolicy, destination: &str) -> Option<&'static str> {
    let allow = policy
        .toll_allow
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let class = classify_destination(destination);
    if toll_permits(allow, class) {
        None
    } else {
        Some(class)
    }
}
/// Gate an outbound originate/bridge: toll allowlist first (deterministic
/// policy violation), then the concurrent-call cap. Fail-open by design —
/// a deny happens ONLY on an explicit policy violation (toll class absent
/// from a set `toll_allow`; `live_count` at/above a parsed `limit_max`).
/// Everything else (no policy, blank/garbage fields) returns `Ok(())`
/// with routing untouched.
pub fn enforce_fraud_caps(
    policy: &FraudPolicy,
    destination: &str,
    live_count: usize,
) -> Result<(), FraudDeny> {
    if let Some(class) = toll_denied(policy, destination) {
        return Err(FraudDeny::Toll { dest_class: class });
    }
    if let Some(max) = policy.limit_max.as_deref().and_then(parse_limit_max) {
        if live_count >= max as usize {
            let route_to = policy
                .limit_destination
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            return Err(FraudDeny::Concurrent { route_to });
        }
    }
    Ok(())
}

async fn dialplan_document(domain_id: &uuid::Uuid, fallback_ctx: &str) -> String {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let db = crate::routing_db::conn().await;
    let domain_id = *domain_id;
    let rows = pbx_db::entities::dialplans::Entity::find()
        .filter(
            sea_orm::Condition::any()
                .add(pbx_db::entities::dialplans::Column::DomainId.eq(domain_id))
                .add(pbx_db::entities::dialplans::Column::DomainId.is_null()),
        )
        .filter(pbx_db::entities::dialplans::Column::Enabled.eq(true))
        .all(db)
        .await
        .unwrap_or_default();
    if rows.is_empty() {
        return pbx_fs::xml::build_dialplan_xml(fallback_ctx);
    }
    let ids: Vec<uuid::Uuid> = rows.iter().map(|r| r.dialplan_uuid).collect();
    let dets = pbx_db::entities::dialplan_details::Entity::find()
        .filter(pbx_db::entities::dialplan_details::Column::DialplanUuid.is_in(ids))
        .all(db)
        .await
        .unwrap_or_default();
    // Domain name for the public-context prologue (PHP `dialplan.php:944-949`).
    let mut domain_names = std::collections::HashMap::new();
    if let Some(d) = pbx_db::entities::domains::Entity::find_by_id(domain_id)
        .one(db)
        .await
        .unwrap_or(None)
    {
        domain_names.insert(domain_id, d.domain_name);
    }
    render_dialplan_document(&rows, &dets, &domain_names, fallback_ctx)
}

/// PHP `dialplan.php:717-1003` parity: sort dialplans by
/// (context, order, name, uuid) and details by (group, tag rank,
/// detail order), then render the extension/condition/action state
/// machine. Pure function so it is unit-testable without a DB.
fn render_dialplan_document(
    rows: &[pbx_db::entities::dialplans::Model],
    dets: &[pbx_db::entities::dialplan_details::Model],
    domain_names: &std::collections::HashMap<uuid::Uuid, String>,
    fallback_ctx: &str,
) -> String {
    use std::collections::HashMap;
    if rows.is_empty() {
        return pbx_fs::xml::build_dialplan_xml(fallback_ctx);
    }
    // PHP: `dialplan_order, dialplan_name, dialplan_uuid` (NULL order last,
    // Postgres `ASC` semantics); contexts grouped in first-seen order.
    let mut rows: Vec<&pbx_db::entities::dialplans::Model> = rows.iter().collect();
    rows.sort_by(|a, b| {
        a.context
            .cmp(&b.context)
            .then(
                a.dialplan_order
                    .unwrap_or(i32::MAX)
                    .cmp(&b.dialplan_order.unwrap_or(i32::MAX)),
            )
            .then(a.name.cmp(&b.name))
            .then(a.dialplan_uuid.cmp(&b.dialplan_uuid))
    });
    // PHP `and (detail_enabled = true or detail_enabled is null)`.
    let mut by_dp: HashMap<uuid::Uuid, Vec<&pbx_db::entities::dialplan_details::Model>> =
        HashMap::new();
    for d in dets {
        if d.detail_enabled == Some(false) {
            continue;
        }
        by_dp.entry(d.dialplan_uuid).or_default().push(d);
    }
    // PHP tag rank: condition < regex < action < anti-action; then group,
    // then detail order.
    for ds in by_dp.values_mut() {
        ds.sort_by(|a, b| {
            a.dialplan_detail_group
                .unwrap_or(i32::MAX)
                .cmp(&b.dialplan_detail_group.unwrap_or(i32::MAX))
                .then(tag_rank(&a.tag).cmp(&tag_rank(&b.tag)))
                .then(a.order.cmp(&b.order))
        });
    }
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<document type=\"freeswitch/xml\">\n<section name=\"dialplan\">\n");
    let mut order: Vec<String> = Vec::new();
    let mut by_ctx: HashMap<String, Vec<&pbx_db::entities::dialplans::Model>> = HashMap::new();
    for r in &rows {
        by_ctx
            .entry(r.context.clone())
            .or_insert_with(|| {
                order.push(r.context.clone());
                Vec::new()
            })
            .push(r);
    }
    for ctx in &order {
        out.push_str(&format!("  <context name=\"{}\">\n", xml_escape(ctx)));
        for r in &by_ctx[ctx] {
            let empty: Vec<&pbx_db::entities::dialplan_details::Model> = Vec::new();
            let ds = by_dp.get(&r.dialplan_uuid).unwrap_or(&empty);
            out.push_str(&render_extension(r, ds, domain_names));
        }
        out.push_str("  </context>\n");
    }
    out.push_str("</section>\n</document>\n");
    out
}

fn tag_rank(tag: &str) -> u8 {
    match tag {
        "condition" => 0,
        "regex" => 1,
        "action" => 2,
        "anti-action" => 3,
        _ => 100,
    }
}

fn is_time_type(t: &str) -> bool {
    matches!(
        t,
        "hour"
            | "minute"
            | "minute-of-day"
            | "mday"
            | "mweek"
            | "mon"
            | "time-of-day"
            | "yday"
            | "year"
            | "wday"
            | "week"
            | "date-time"
    )
}

fn is_public_ctx(ctx: &str) -> bool {
    ctx == "public" || ctx.starts_with("public@") || ctx.ends_with(".public")
}

/// One `<extension>` block: PHP `dialplan.php:826-999` state machine.
/// Conditions wrap their actions; time details merge into a single
/// `<condition hour=... minute=...>`; a new detail group closes the open
/// condition but stays in the same extension.
fn render_extension(
    r: &pbx_db::entities::dialplans::Model,
    ds: &[&pbx_db::entities::dialplan_details::Model],
    domain_names: &std::collections::HashMap<uuid::Uuid, String>,
) -> String {
    let cont = if r.dialplan_continue { "true" } else { "false" };
    let mut ext = format!(
        "    <extension name=\"{}\" continue=\"{}\" uuid=\"{}\">\n",
        xml_escape(&r.name),
        cont,
        r.dialplan_uuid
    );
    // Pending (not yet flushed) condition state.
    let mut pending = String::new();
    let mut pending_attrs = String::new();
    let mut pending_break = String::new();
    let mut cond_open = false;
    let mut first_action = true;
    let mut prev_group: Option<i32> = None;

    // Flush pending condition state into `ext`. `open_children` mirrors
    // PHP's action-arrival path (`...>` + newline, children follow);
    // otherwise self-close (`.../>`) or emit `</condition>`.
    macro_rules! flush_pending {
        ($open_children:expr) => {{
            if !pending_attrs.is_empty() {
                if $open_children {
                    ext.push_str(&format!(
                        "      <condition {}{}>\n",
                        pending_attrs, pending_break
                    ));
                } else {
                    ext.push_str(&format!(
                        "      <condition {}{}/>\n",
                        pending_attrs, pending_break
                    ));
                }
                pending_attrs.clear();
                if !$open_children {
                    cond_open = false;
                }
            } else if pending.ends_with('>') {
                ext.push_str(&pending);
                ext.push('\n');
                pending.clear();
                if !$open_children {
                    cond_open = false;
                }
            } else if !pending.is_empty() {
                if $open_children {
                    ext.push_str(&pending);
                    ext.push_str(">\n");
                } else {
                    ext.push_str(&pending);
                    ext.push_str("/>\n");
                }
                pending.clear();
                if !$open_children {
                    cond_open = false;
                }
            } else if cond_open && !$open_children {
                ext.push_str("      </condition>\n");
                cond_open = false;
            }
        }};
    }

    for d in ds {
        // PHP `$dialplan_detail_data = str_replace("$$", "$", ...)`.
        let data = xml_escape(&d.data.replace("$$", "$"));
        let typ = xml_escape(&d.detail_type);
        let inline_attr = match d.dialplan_detail_inline.as_deref() {
            Some(s) if !s.is_empty() => format!(" inline=\"{}\"", xml_escape(s)),
            _ => String::new(),
        };
        // Group change (or first row): close the previous group's
        // condition; the extension stays open. Prologue re-arms per group.
        if prev_group != d.dialplan_detail_group {
            flush_pending!(false);
            first_action = true;
        }
        if d.tag == "condition" || d.tag == "regex" {
            // The `cond_open = false` writes below look dead to the lint
            // (overwritten by `cond_open = true` at the end of this block),
            // but they are restored verbatim from pre-logging code: keep them
            // bit-identical rather than risk a render change.
            #[allow(unused_assignments)]
            if cond_open {
                if pending.ends_with('>') {
                    ext.push_str(&pending);
                    ext.push('\n');
                    pending.clear();
                    cond_open = false;
                } else if !pending.is_empty() {
                    ext.push_str(&pending);
                    ext.push_str("/>\n");
                    pending.clear();
                    cond_open = false;
                } else if !pending_attrs.is_empty() && !is_time_type(&d.detail_type) {
                    // Previous rows were time details; the new one is not:
                    // self-close the merged time condition (PHP keeps
                    // accumulating when the new row is also a time type).
                    ext.push_str(&format!(
                        "      <condition {}{}/>\n",
                        pending_attrs, pending_break
                    ));
                    pending_attrs.clear();
                    cond_open = false;
                }
            }
            // PHP passes `break` through only when stored (never forced).
            pending_break = match d.dialplan_detail_break.as_deref() {
                Some(s) if !s.is_empty() => format!(" break=\"{}\"", xml_escape(s)),
                _ => String::new(),
            };
            if is_time_type(&d.detail_type) {
                pending_attrs.push_str(&format!("{}=\"{}\" ", d.detail_type, data));
                pending.clear();
            } else if d.tag == "condition" && d.detail_type == "regex" {
                pending = format!("      <condition regex=\"{}\">", data);
            } else if d.tag == "regex" {
                pending = format!(
                    "      <regex field=\"{}\" expression=\"{}\"{}/>",
                    typ, data, pending_break
                );
            } else {
                pending = format!(
                    "      <condition field=\"{}\" expression=\"{}\"{}",
                    typ, data, pending_break
                );
            }
            cond_open = true;
        }
        if d.tag == "action" || d.tag == "anti-action" {
            if cond_open {
                flush_pending!(true);
            }
            // PHP `dialplan.php:938-953`: public contexts stamp the call
            // direction + tenant domain before the first action figure.
            if is_public_ctx(&r.context) && d.tag == "action" && first_action {
                ext.push_str("        <action application=\"export\" data=\"call_direction=inbound\" inline=\"true\"/>\n");
                // Tenant rows stamp their own domain; global rows fall back
                // to the config domain (PHP stamps the session domain here).
                let stamp_dom = r.domain_id.or_else(|| domain_names.keys().next().copied());
                ext.push_str(&format!(
                    "        <action application=\"set\" data=\"domain_uuid={}\" inline=\"true\"/>\n",
                    stamp_dom.map(|d| d.to_string()).unwrap_or_default()
                ));
                if let Some(d) = stamp_dom {
                    if let Some(name) = domain_names.get(&d) {
                        ext.push_str(&format!(
                        "        <action application=\"set\" data=\"domain_name={}\" inline=\"true\"/>\n",
                        xml_escape(name)
                    ));
                    }
                }
                first_action = false;
            }
            ext.push_str(&format!(
                "        <{} application=\"{}\" data=\"{}\"{}/>\n",
                d.tag, typ, data, inline_attr
            ));
        }
        prev_group = d.dialplan_detail_group;
    }
    // Trailing drain: `flush_pending!(false)` marks `cond_open = false`, but no
    // read follows, so allow the dead writes from this expansion only.
    #[allow(unused_assignments)]
    if cond_open {
        flush_pending!(false);
    }
    ext.push_str("    </extension>\n");
    ext
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Task 5: DB-backed `configuration:{section}` documents (PHP
/// `switch.php` + Lua `xml_handler` parity). Unknown sections keep the
/// IP-fallback shell from `build_configuration_xml`. Tenant-scoped
/// sections return `None` when the scope owns zero rows so the handler
/// answers 404 (empty-doc deny) instead of serving an empty document.
///
/// `tenant`: `Some(id)` scopes to that tenant (a nil/unknown tenant
/// never sees another tenant's rows); `None` is the FS service identity
/// (`is_fs_service`) and keeps the global view the switch needs to boot.
async fn render_configuration(
    key_value: &str,
    menu: &str,
    tenant: Option<uuid::Uuid>,
) -> Option<String> {
    if key_value.contains("acl.conf") {
        return serve_acl_conf(tenant).await;
    }
    if key_value.contains("sofia.conf") {
        return serve_sofia_conf(tenant).await;
    }
    if key_value == "vars.xml" || key_value.ends_with("/vars.xml") {
        return serve_vars_xml(tenant).await;
    }
    if key_value.contains("callcenter.conf") {
        return serve_callcenter_conf(tenant).await;
    }
    if key_value.contains("ivr.conf") {
        return serve_ivr_conf(tenant, menu).await;
    }
    if key_value.contains("conference.conf") {
        return serve_conference_conf(tenant).await;
    }
    if key_value.contains("local_stream.conf") {
        return serve_local_stream_conf(tenant).await;
    }
    if key_value.contains("translate.conf") {
        return serve_translate_conf(tenant).await;
    }
    Some(pbx_fs::xml::build_configuration_xml(key_value, key_value))
}

/// `translate.conf` from enabled number-translation rows (PHP
/// `translate.conf.lua` parity). Tenant scope filters own rows; the FS
/// service identity (`None`) sees all enabled rows. `None` when empty
/// (empty-doc deny, never cached).
async fn serve_translate_conf(tenant: Option<uuid::Uuid>) -> Option<String> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
    let db = crate::routing_db::conn().await;
    let mut q = pbx_db::entities::number_translations::Entity::find()
        .filter(pbx_db::entities::number_translations::Column::NumberTranslationEnabled.eq(true));
    if let Some(t) = tenant {
        q = q.filter(pbx_db::entities::number_translations::Column::DomainId.eq(t));
    }
    let rows = q
        .order_by_asc(pbx_db::entities::number_translations::Column::NumberTranslationName)
        .all(db)
        .await
        .unwrap_or_default();
    if rows.is_empty() {
        return None;
    }
    let ids: Vec<String> = rows
        .iter()
        .map(|r| r.number_translation_uuid.clone())
        .collect();
    let details = pbx_db::entities::number_translation_details::Entity::find()
        .filter(
            pbx_db::entities::number_translation_details::Column::NumberTranslationUuid.is_in(ids),
        )
        .order_by_asc(
            pbx_db::entities::number_translation_details::Column::NumberTranslationDetailOrder,
        )
        .all(db)
        .await
        .unwrap_or_default();
    let profiles: Vec<pbx_fs::config::TranslateProfileInput> = rows
        .iter()
        .map(|r| pbx_fs::config::TranslateProfileInput {
            name: r.number_translation_name.clone(),
            description: r.number_translation_description.clone().unwrap_or_default(),
            rules: details
                .iter()
                .filter(|d| d.number_translation_uuid == r.number_translation_uuid)
                .filter(|d| !d.number_translation_detail_regex.trim().is_empty())
                .map(|d| pbx_fs::config::TranslateRuleInput {
                    regex: d.number_translation_detail_regex.clone(),
                    replace: d.number_translation_detail_replace.clone(),
                })
                .collect(),
        })
        .collect();
    Some(pbx_fs::config::build_translate_xml(&profiles))
}

/// `languages` section document for one phrase macro (PHP
/// `languages.lua` parity): phrase must be enabled, language-matched and in
/// the caller's tenant scope; details are ordered and emitted as phrase
/// actions. `None` when no matching macro/details (404, never cached).
async fn serve_languages_section(
    tenant: Option<uuid::Uuid>,
    language: &str,
    macro_name: &str,
    sounds_dir: &str,
) -> Option<String> {
    use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder};
    if macro_name.parse::<uuid::Uuid>().is_err() || language.trim().is_empty() {
        return None;
    }
    let db = crate::routing_db::conn().await;
    let mut pq = pbx_db::entities::phrases::Entity::find()
        .filter(pbx_db::entities::phrases::Column::PhraseUuid.eq(macro_name.to_owned()))
        .filter(pbx_db::entities::phrases::Column::PhraseEnabled.eq(true))
        .filter(pbx_db::entities::phrases::Column::PhraseLanguage.eq(language.to_owned()));
    if let Some(t) = tenant {
        pq = pq.filter(
            Condition::any()
                .add(pbx_db::entities::phrases::Column::DomainId.eq(t))
                .add(pbx_db::entities::phrases::Column::DomainId.is_null()),
        );
    }
    pq.one(db).await.unwrap_or(None)?;
    let mut dq = pbx_db::entities::phrase_details::Entity::find()
        .filter(pbx_db::entities::phrase_details::Column::PhraseUuid.eq(macro_name.to_owned()));
    if let Some(t) = tenant {
        dq = dq.filter(pbx_db::entities::phrase_details::Column::DomainId.eq(t));
    }
    let details = dq
        .order_by_asc(pbx_db::entities::phrase_details::Column::PhraseDetailOrder)
        .all(db)
        .await
        .unwrap_or_default();
    if details.is_empty() {
        return None;
    }
    let actions: Vec<pbx_fs::config::PhraseActionInput> = details
        .iter()
        .map(|d| pbx_fs::config::PhraseActionInput {
            function: d.phrase_detail_function.clone().unwrap_or_default(),
            data: d.phrase_detail_data.clone().unwrap_or_default(),
        })
        .collect();
    Some(pbx_fs::config::build_languages_xml(
        language, sounds_dir, macro_name, &actions,
    ))
}

/// FS service identity (the mod_xml_curl Basic path in
/// `require_fs_or_tenant`): nil tenant + `*` perms. The switch fetches
/// `configuration` sections with no domain in `key_value`, so it can
/// never name a tenant — it keeps the global view (all tenants' rows).
/// Tenant Bearer tokens stay scoped even when they carry `*` (a nil
/// domain with anything less than `*` is still denied).
fn is_fs_service(claims: &pbx_core::auth::Claims) -> bool {
    claims.domain_id == uuid::Uuid::nil().to_string() && claims.permissions.iter().any(|p| p == "*")
}

/// All domains as `{domain_id: domain_name}` (queue/agent `@domain`
/// suffixes; orphan rows fall back to `tenant-{uuid}`).
async fn domain_name_map(
    db: &sea_orm::DatabaseConnection,
) -> std::collections::HashMap<uuid::Uuid, String> {
    use sea_orm::EntityTrait;
    pbx_db::entities::domains::Entity::find()
        .all(db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|d| (d.domain_id, d.domain_name))
        .collect()
}

fn domain_label(
    map: &std::collections::HashMap<uuid::Uuid, String>,
    id: &Option<uuid::Uuid>,
) -> String {
    match id {
        Some(d) => map.get(d).cloned().unwrap_or_else(|| format!("tenant-{d}")),
        // Global (shared) rows render under a stable pseudo-domain.
        None => "global".to_owned(),
    }
}

/// Hostname scoping (Lua `... or hostname is null or hostname = ''`
/// parity): rows with no hostname always match.
fn hostname_cond<C: sea_orm::ColumnTrait>(col: C, host: &str) -> sea_orm::Condition {
    sea_orm::Condition::any()
        .add(col.is_null())
        .add(col.eq(""))
        .add(col.eq(host.to_owned()))
}

fn gateway_to_input(r: &pbx_db::entities::gateways::Model) -> pbx_fs::config::GatewayInput {
    pbx_fs::config::GatewayInput {
        gateway_uuid: r.gateway_uuid.to_string(),
        username: r.username.clone(),
        password: r.password.clone(),
        proxy: r.proxy.clone(),
        register: r.gateway_register,
        profile: r.profile.clone().unwrap_or_default(),
        context: r.context.clone(),
        enabled: r.enabled,
        distinct_to: r.distinct_to,
        auth_username: r.auth_username.clone(),
        realm: r.realm.clone(),
        from_user: r.from_user.clone(),
        from_domain: r.from_domain.clone(),
        register_proxy: r.register_proxy.clone(),
        outbound_proxy: r.outbound_proxy.clone(),
        expire_seconds: r.expire_seconds,
        register_transport: r.register_transport.clone(),
        contact_params: r.contact_params.clone(),
        retry_seconds: r.retry_seconds,
        extension: r.extension.clone(),
        ping: r.ping.clone(),
        ping_min: r.ping_min,
        ping_max: r.ping_max,
        contact_in_ping: r.contact_in_ping,
        caller_id_in_from: r.caller_id_in_from,
        supress_cng: r.supress_cng,
        sip_cid_type: r.sip_cid_type.clone(),
        extension_in_contact: r.extension_in_contact.clone(),
    }
}

/// `sofia.conf` from this scope's rows (never the fallback when rows
/// exist): enabled, hostname-scoped profiles + their enabled settings,
/// domains and enabled, profile/hostname/scope-filtered gateways +
/// enabled global settings. `None` when the scope owns no profiles
/// (empty-doc deny: the handler answers 404 instead of an empty document).
async fn serve_sofia_conf(tenant: Option<uuid::Uuid>) -> Option<String> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
    let db = crate::routing_db::conn().await;
    let host = local_hostname();
    let mut pq = pbx_db::entities::sip_profiles::Entity::find();
    if let Some(t) = tenant {
        pq = pq.filter(pbx_db::entities::sip_profiles::Column::DomainId.eq(t));
    }
    let profiles = pq
        .filter(pbx_db::entities::sip_profiles::Column::Enabled.eq(true))
        .filter(hostname_cond(
            pbx_db::entities::sip_profiles::Column::Hostname,
            &host,
        ))
        .order_by_asc(pbx_db::entities::sip_profiles::Column::Name)
        .all(db)
        .await
        .unwrap_or_default();
    if profiles.is_empty() {
        return None;
    }
    let mut inputs = Vec::with_capacity(profiles.len());
    for p in &profiles {
        let settings = pbx_db::entities::sip_profile_settings::Entity::find()
            .filter(
                pbx_db::entities::sip_profile_settings::Column::SipProfileUuid
                    .eq(p.sip_profile_uuid),
            )
            .filter(pbx_db::entities::sip_profile_settings::Column::Enabled.eq(true))
            .all(db)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|s| (s.setting_name, s.setting_value.unwrap_or_default()))
            .collect();
        let domains = pbx_db::entities::sip_profile_domains::Entity::find()
            .filter(
                pbx_db::entities::sip_profile_domains::Column::SipProfileUuid
                    .eq(p.sip_profile_uuid),
            )
            .all(db)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|d| {
                (
                    d.domain_name,
                    d.domain_alias
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "false".to_owned()),
                    d.domain_parse
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "false".to_owned()),
                )
            })
            .collect();
        let mut gq = pbx_db::entities::gateways::Entity::find()
            .filter(pbx_db::entities::gateways::Column::Profile.eq(p.name.clone()))
            .filter(pbx_db::entities::gateways::Column::Enabled.eq(true));
        if let Some(t) = tenant {
            gq = gq.filter(
                // Profile names are not tenant-unique: scope gateways to
                // this tenant (global NULL-domain rows stay shared, like
                // dialplan null-domain rows). No filter for the FS service
                // identity (global view).
                sea_orm::Condition::any()
                    .add(pbx_db::entities::gateways::Column::DomainId.eq(t))
                    .add(pbx_db::entities::gateways::Column::DomainId.is_null()),
            );
        }
        let gateways = gq
            .filter(hostname_cond(
                pbx_db::entities::gateways::Column::Hostname,
                &host,
            ))
            .all(db)
            .await
            .unwrap_or_default()
            .iter()
            .map(gateway_to_input)
            .collect();
        inputs.push(pbx_fs::sofia::SofiaProfileInput {
            name: p.name.clone(),
            sip_port: p.sip_port,
            sip_ip: p.sip_ip.clone(),
            ext_sip_ip: p.ext_sip_ip.clone(),
            ext_rtp_ip: p.ext_rtp_ip.clone(),
            rtp_ip: p.rtp_ip.clone(),
            realm: p.realm.clone(),
            context: p.context.clone(),
            challenge_realm: p.challenge_realm.clone(),
            apply_inbound_acl: p.apply_inbound_acl.clone(),
            local_network_acl: p.local_network_acl.clone(),
            // T8 TLS backend wiring: DB columns render as fixed params
            // (column wins over same-named settings rows; NULL columns
            // leave settings rows untouched).
            wss_binding: p.wss_binding.clone(),
            tls_cert_path: p.tls_cert_path.clone(),
            tls_key_path: p.tls_key_path.clone(),
            sip_secure: p.sip_secure,
            hold_music: p.hold_music.clone(),
            record_path: p.record_path.clone(),
            settings,
            domains,
            gateways,
        });
    }
    let globals = pbx_db::entities::sofia_global_settings::Entity::find()
        .filter(pbx_db::entities::sofia_global_settings::Column::GlobalSettingEnabled.eq(true))
        .order_by_asc(pbx_db::entities::sofia_global_settings::Column::GlobalSettingName)
        .all(db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|g| (g.global_setting_name, g.global_setting_value))
        .collect::<Vec<_>>();
    Some(pbx_fs::sofia::build_sofia_xml_with_globals(
        &inputs, &globals,
    ))
}

/// `vars.xml` body from this scope's enabled rows (hostname scoping +
/// `Provision` exclusion + `Exec-Set` mapping live in the builder).
/// `None` when no `X-PRE-PROCESS` line renders (empty-doc deny).
async fn serve_vars_xml(tenant: Option<uuid::Uuid>) -> Option<String> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let db = crate::routing_db::conn().await;
    let mut vq = pbx_db::entities::vars::Entity::find();
    if let Some(t) = tenant {
        vq = vq.filter(pbx_db::entities::vars::Column::DomainId.eq(t));
    }
    let rows = vq
        .filter(pbx_db::entities::vars::Column::VarEnabled.eq(true))
        .all(db)
        .await
        .unwrap_or_default();
    let inputs: Vec<pbx_fs::config::VarInput> = rows
        .iter()
        .map(|v| pbx_fs::config::VarInput {
            category: v.var_category.clone(),
            name: v.var_name.clone(),
            value: v.var_value.clone(),
            command: v.var_command.clone(),
            hostname: v.var_hostname.clone(),
            enabled: v.var_enabled,
            order: v.var_order,
        })
        .collect();
    let doc = pbx_fs::config::build_vars_xml(&inputs, &local_hostname());
    // The builder drops Provision/hostname-mismatched rows: a body with no
    // `X-PRE-PROCESS` line is an empty doc — deny it (404) instead of
    // serving (and caching) nothing.
    if doc.contains("<X-PRE-PROCESS") {
        Some(doc)
    } else {
        None
    }
}

/// `callcenter.conf` from this scope's queues/agents/tiers + domain names
/// (PHP `save_call_center_xml` semantics: no enabled filter, matching the
/// file writer and the Lua join which serve every row). `None` when the
/// scope owns zero rows (empty-doc deny).
async fn serve_callcenter_conf(tenant: Option<uuid::Uuid>) -> Option<String> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let db = crate::routing_db::conn().await;
    let names = domain_name_map(db).await;
    let mut qq = pbx_db::entities::call_centers::Entity::find();
    let mut aq = pbx_db::entities::call_center_agents::Entity::find();
    let mut tq = pbx_db::entities::call_center_tiers::Entity::find();
    if let Some(t) = tenant {
        qq = qq.filter(pbx_db::entities::call_centers::Column::DomainId.eq(t));
        aq = aq.filter(pbx_db::entities::call_center_agents::Column::DomainId.eq(t));
        tq = tq.filter(pbx_db::entities::call_center_tiers::Column::DomainId.eq(t));
    }
    let queues = qq.all(db).await.unwrap_or_default();
    let agents = aq.all(db).await.unwrap_or_default();
    let tiers = tq.all(db).await.unwrap_or_default();
    if queues.is_empty() && agents.is_empty() && tiers.is_empty() {
        return None;
    }
    let by_queue: std::collections::HashMap<String, &pbx_db::entities::call_centers::Model> =
        queues
            .iter()
            .map(|q| (q.call_center_queue_uuid.clone(), q))
            .collect();
    let qinputs: Vec<(pbx_fs::config::CallcenterQueueInput, String)> = queues
        .iter()
        .map(|q| {
            (
                pbx_fs::config::CallcenterQueueInput {
                    name: q.queue_name.clone(),
                    extension: q.queue_extension.clone(),
                    strategy: q.queue_strategy.clone(),
                    moh_sound: q.moh_sound.clone(),
                    record_template: q.record_template.clone(),
                    time_base_score: q.time_base_score.clone(),
                    max_wait_time: q.max_wait_time,
                    max_wait_time_with_no_agent: q.max_wait_time_with_no_agent,
                    max_wait_time_with_no_agent_time_reached: q
                        .max_wait_time_with_no_agent_time_reached,
                    tier_rules_apply: q.tier_rules_apply,
                    tier_rule_wait_second: q.tier_rule_wait_second,
                    tier_rule_wait_multiply_level: q.tier_rule_wait_multiply_level,
                    tier_rule_no_agent_no_wait: q.tier_rule_no_agent_no_wait,
                    discard_abandoned_after: q.discard_abandoned_after,
                    abandoned_resume_allowed: q.abandoned_resume_allowed,
                    announce_sound: q.announce_sound.clone(),
                    announce_frequency: q.announce_frequency,
                },
                domain_label(&names, &Some(q.domain_id)),
            )
        })
        .collect();
    let ainputs: Vec<(pbx_fs::config::CallcenterAgentInput, String)> = agents
        .iter()
        .map(|a| {
            (
                pbx_fs::config::CallcenterAgentInput {
                    uuid: a.call_center_agent_uuid.clone(),
                    name: a.agent_name.clone(),
                    agent_type: a.agent_type.clone(),
                    contact: a.agent_contact.clone(),
                    status: a.agent_status.clone(),
                    call_timeout: a.agent_call_timeout.unwrap_or(30),
                    no_answer_delay_time: a.agent_no_answer_delay_time,
                    max_no_answer: a.agent_max_no_answer,
                    wrap_up_time: a.agent_wrap_up_time,
                    reject_delay_time: a.agent_reject_delay_time,
                    busy_delay_time: a.agent_busy_delay_time,
                },
                domain_label(&names, &Some(a.domain_id)),
            )
        })
        .collect();
    let tinputs: Vec<(pbx_fs::config::CallcenterTierInput, String)> = tiers
        .iter()
        .map(|t| {
            // Queue side: resolve via the linked queue row first (Lua join
            // parity), fall back to the tier's own queue_name column.
            let qname = t
                .call_center_queue_uuid
                .as_deref()
                .and_then(|id| by_queue.get(id))
                .map(|q| q.queue_name.clone())
                .or_else(|| t.queue_name.clone())
                .unwrap_or_default();
            (
                pbx_fs::config::CallcenterTierInput {
                    agent_name: t.agent_name.clone(),
                    queue_name: qname,
                    tier_level: t.tier_level,
                    tier_position: t.tier_position,
                },
                domain_label(&names, &Some(t.domain_id)),
            )
        })
        .collect();
    Some(pbx_fs::config::build_callcenter_xml(
        &qinputs, &ainputs, &tinputs,
    ))
}

/// `ivr.conf` for this scope: one menu by `Menu-Name` uuid when given,
/// else every enabled menu, each with its enabled options in order.
/// Tenant scope keeps global (NULL-domain) menus shared, like dialplan
/// null-domain rows; the FS service identity sees every menu.
/// `None` when no menu matches (empty-doc deny).
async fn serve_ivr_conf(tenant: Option<uuid::Uuid>, menu_uuid: &str) -> Option<String> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
    let db = crate::routing_db::conn().await;
    let mut mq = pbx_db::entities::ivr_menus::Entity::find()
        .filter(pbx_db::entities::ivr_menus::Column::Enabled.eq(true));
    if let Some(t) = tenant {
        mq = mq.filter(
            sea_orm::Condition::any()
                .add(pbx_db::entities::ivr_menus::Column::DomainId.eq(t))
                .add(pbx_db::entities::ivr_menus::Column::DomainId.is_null()),
        );
    }
    if !menu_uuid.is_empty() {
        mq = mq.filter(pbx_db::entities::ivr_menus::Column::IvrMenuUuid.eq(menu_uuid.to_owned()));
    }
    let menus = mq.all(db).await.unwrap_or_default();
    if menus.is_empty() {
        return None;
    }
    let names = domain_name_map(db).await;
    let mut out: Vec<(
        pbx_fs::config::IvrMenuInput,
        Vec<pbx_fs::config::IvrOptionInput>,
    )> = Vec::with_capacity(menus.len());
    for m in &menus {
        let opts = pbx_db::entities::ivr_menu_options::Entity::find()
            .filter(
                pbx_db::entities::ivr_menu_options::Column::IvrMenuUuid.eq(m.ivr_menu_uuid.clone()),
            )
            .filter(pbx_db::entities::ivr_menu_options::Column::IvrMenuOptionEnabled.eq(true))
            .order_by_asc(pbx_db::entities::ivr_menu_options::Column::OptionOrder)
            .all(db)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|o| pbx_fs::config::IvrOptionInput {
                action: o.action,
                digits: o.digits,
                param: o.param,
                description: None,
            })
            .collect::<Vec<_>>();
        out.push((
            pbx_fs::config::IvrMenuInput {
                uuid: m.ivr_menu_uuid.clone(),
                name: m.name.clone(),
                description: m.description.clone(),
                greet_long: m.greet_long.clone(),
                greet_short: m.greet_short.clone(),
                invalid_sound: m.invalid_sound.clone(),
                exit_sound: m.exit_sound.clone(),
                pin_number: m.pin_number.clone(),
                confirm_macro: m.confirm_macro.clone(),
                confirm_key: m.confirm_key.clone(),
                tts_engine: m.tts_engine.clone(),
                tts_voice: m.tts_voice.clone(),
                confirm_attempts: m.confirm_attempts,
                timeout: m.timeout,
                inter_digit_timeout: m.inter_digit_timeout,
                max_failures: m.max_failures,
                max_timeouts: m.max_timeouts,
                digit_len: m.digit_len,
                exit_app: m.exit_app.clone(),
                exit_data: m.exit_data.clone(),
                direct_dial: m.direct_dial.unwrap_or(false),
                context: m.context.clone(),
                domain: domain_label(&names, &m.domain_id),
            },
            opts,
        ));
    }
    let refs: Vec<(
        &pbx_fs::config::IvrMenuInput,
        &[pbx_fs::config::IvrOptionInput],
    )> = out.iter().map(|(m, o)| (m, o.as_slice())).collect();
    Some(pbx_fs::config::build_ivr_xml(&refs))
}

/// `conference.conf` from this scope's enabled profiles/params +
/// controls/details. `None` when the scope owns zero rows (empty-doc
/// deny).
async fn serve_conference_conf(tenant: Option<uuid::Uuid>) -> Option<String> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let db = crate::routing_db::conn().await;
    let mut pq = pbx_db::entities::conference_profiles::Entity::find()
        .filter(pbx_db::entities::conference_profiles::Column::ProfileEnabled.eq(true));
    let mut cq = pbx_db::entities::conference_controls::Entity::find()
        .filter(pbx_db::entities::conference_controls::Column::ControlEnabled.eq(true));
    if let Some(t) = tenant {
        pq = pq.filter(pbx_db::entities::conference_profiles::Column::DomainId.eq(t));
        cq = cq.filter(pbx_db::entities::conference_controls::Column::DomainId.eq(t));
    }
    let profiles = pq.all(db).await.unwrap_or_default();
    let mut pinputs = Vec::with_capacity(profiles.len());
    for p in &profiles {
        let params = pbx_db::entities::conference_profile_params::Entity::find()
            .filter(
                pbx_db::entities::conference_profile_params::Column::ConferenceProfileUuid
                    .eq(p.conference_profile_uuid.clone()),
            )
            .filter(
                pbx_db::entities::conference_profile_params::Column::ProfileParamEnabled.eq(true),
            )
            .all(db)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| {
                (
                    r.profile_param_name.unwrap_or_default(),
                    r.profile_param_value.unwrap_or_default(),
                )
            })
            .collect();
        pinputs.push(pbx_fs::config::ConferenceProfileInput {
            name: p.profile_name.clone(),
            params,
        });
    }
    let controls = cq.all(db).await.unwrap_or_default();
    let mut cinputs = Vec::with_capacity(controls.len());
    for c in &controls {
        let details = pbx_db::entities::conference_control_details::Entity::find()
            .filter(
                pbx_db::entities::conference_control_details::Column::ConferenceControlUuid
                    .eq(c.conference_control_uuid.clone()),
            )
            .filter(pbx_db::entities::conference_control_details::Column::ControlEnabled.eq(true))
            .all(db)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| {
                (
                    r.control_digits.unwrap_or_default(),
                    r.control_action.unwrap_or_default(),
                    r.control_data.unwrap_or_default(),
                )
            })
            .collect();
        cinputs.push(pbx_fs::config::ConferenceControlInput {
            name: c.control_name.clone(),
            details,
        });
    }
    if pinputs.is_empty() && cinputs.is_empty() {
        return None;
    }
    Some(pbx_fs::config::build_conference_xml(&pinputs, &cinputs))
}

/// `local_stream.conf` from this scope's music-on-hold rows (Lua serves
/// every row of the visible scope) with `domain/name[/rate]` directory
/// names. Tenant scope keeps global (NULL-domain) rows shared, like
/// dialplan null-domain rows. `None` when no row matches (empty-doc deny).
async fn serve_local_stream_conf(tenant: Option<uuid::Uuid>) -> Option<String> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
    let db = crate::routing_db::conn().await;
    let names = domain_name_map(db).await;
    let mut rq = pbx_db::entities::music_on_hold::Entity::find();
    if let Some(t) = tenant {
        rq = rq.filter(
            sea_orm::Condition::any()
                .add(pbx_db::entities::music_on_hold::Column::DomainId.eq(t))
                .add(pbx_db::entities::music_on_hold::Column::DomainId.is_null()),
        );
    }
    let rows = rq
        .order_by_asc(pbx_db::entities::music_on_hold::Column::MusicName)
        .all(db)
        .await
        .unwrap_or_default();
    if rows.is_empty() {
        return None;
    }
    let inputs: Vec<pbx_fs::config::LocalStreamInput> = rows
        .iter()
        .map(|r| {
            let mut name = format!("{}/{}", domain_label(&names, &r.domain_id), r.music_name);
            if let Some(rate) = r.music_rate {
                name.push_str(&format!("/{rate}"));
            }
            pbx_fs::config::LocalStreamInput {
                name,
                uuid: r.music_on_hold_uuid.clone(),
                path: r.music_path.clone(),
                rate: r.music_rate.map(|n| n.to_string()),
                shuffle: r.music_shuffle.clone(),
                timer_name: r.music_timer_name.clone(),
                chime_list: r.music_chime_list.clone(),
                chime_freq: r.music_chime_freq.clone(),
                chime_max: r.music_chime_max.map(|n| n.to_string()),
            }
        })
        .collect();
    Some(pbx_fs::config::build_local_stream_xml(&inputs))
}

/// `acl.conf` from this scope's access_controls + nodes (Lua
/// `acl.conf.lua` + Python `build_acl_xml` parity). Strict app-level
/// tenant filter (the `SET LOCAL` RLS scoping above is a no-op outside a
/// txn, and Basic-auth FS fetches mint a nil-UUID tenant): `Some(id)`
/// matches only that tenant's rows, and a tenant with zero lists gets
/// 404 — never another tenant's lists. `None` is the FS service identity
/// (global view for the switch).
/// `None` return = the scope owns zero lists (empty-doc deny).
async fn serve_acl_conf(tenant: Option<uuid::Uuid>) -> Option<String> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let db = crate::routing_db::conn().await;
    let names = domain_name_map(db).await;
    let mut aq = pbx_db::entities::access_controls::Entity::find();
    if let Some(t) = tenant {
        aq = aq.filter(pbx_db::entities::access_controls::Column::DomainId.eq(t));
    }
    let acls = aq.all(db).await.unwrap_or_default();
    if acls.is_empty() {
        return None;
    }
    let mut out: Vec<(pbx_fs::config::AclInput, String)> = Vec::with_capacity(acls.len());
    for a in &acls {
        let mut nq = pbx_db::entities::access_control_nodes::Entity::find().filter(
            pbx_db::entities::access_control_nodes::Column::AccessControlUuid
                .eq(a.access_control_uuid),
        );
        if let Some(t) = tenant {
            nq = nq.filter(pbx_db::entities::access_control_nodes::Column::DomainId.eq(t));
        }
        let nodes = nq
            .all(db)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|n| pbx_fs::config::AclNodeInput {
                node_type: n.node_type,
                cidr: n.node_cidr,
            })
            .collect();
        out.push((
            pbx_fs::config::AclInput {
                name: a.access_control_name.clone(),
                default: a.access_control_default.clone(),
                nodes,
            },
            names
                .get(&a.domain_id)
                .cloned()
                .unwrap_or_else(|| format!("tenant-{}", a.domain_id)),
        ));
    }
    Some(pbx_fs::config::build_acl_xml(&out))
}
async fn cached_or_render_async<F, Fut>(key: &str, render: F) -> String
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = String>,
{
    // Fast path: async read lock, `Arc` clone on hit (no string copy).
    {
        let guard = cache().read().await;
        if let Some(hit) = guard.get(key) {
            return hit.to_string();
        }
    }
    let doc: Arc<str> = Arc::from(render().await);
    {
        let mut guard = cache().write().await;
        guard.insert(key.to_owned(), Arc::clone(&doc));
    }
    doc.to_string()
}

/// Tenant-scoped variant of [`cached_or_render_async`]: `None` (zero rows)
/// is returned WITHOUT caching, so a later seed is visible immediately
/// and empty docs never poison the cache with cross-tenant misses.
async fn cached_or_render_optional<F, Fut>(key: &str, render: F) -> Option<String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<String>>,
{
    {
        let guard = cache().read().await;
        if let Some(hit) = guard.get(key) {
            return Some(hit.to_string());
        }
    }
    let doc = render().await?;
    {
        let mut guard = cache().write().await;
        guard.insert(key.to_owned(), Arc::from(doc.as_str()));
    }
    Some(doc)
}

async fn fs_xml_handler(
    AxExtension(claims): AxExtension<pbx_core::auth::Claims>,
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    // Per-request tenant scoping for RLS (no-op on sqlite unit tests).
    let db = crate::routing_db::conn().await;
    crate::routing_db::set_tenant(db, &claims).await;
    // mod_xml_curl POSTs form fields in the body; query params win when set.
    // Collect every body field: dialplan hunts arrive with an empty
    // key_value and carry the context in Hunt-Context/Caller-Context.
    let mut section = params.get("section").cloned().unwrap_or_default();
    let mut key_value = params.get("key_value").cloned().unwrap_or_default();
    let mut body_params: HashMap<String, String> = HashMap::new();
    if !body.is_empty() {
        let text = String::from_utf8_lossy(&body);
        for pair in text.split('&') {
            let (k, v) = match pair.split_once('=') {
                Some(p) => p,
                None => continue,
            };
            // Tiny percent-decode (enough for `user%40domain`).
            let dec = |s: &str| -> String {
                let b = s.as_bytes();
                let mut out = Vec::with_capacity(b.len());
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
                            out.push(h << 4 | l);
                            i += 3;
                            continue;
                        }
                    }
                    out.push(if b[i] == b'+' { b' ' } else { b[i] });
                    i += 1;
                }
                String::from_utf8_lossy(&out).into_owned()
            };
            if k == "section" && section.is_empty() {
                section = dec(v);
            } else if k == "key_value" && key_value.is_empty() {
                key_value = dec(v);
            } else {
                body_params.entry(k.to_owned()).or_insert_with(|| dec(v));
            }
        }
    }
    match section.as_str() {
        "directory" => {
            // mod_sofia REGISTER lookups request the whole domain document
            // (`key_value=<domain>`); per-user `user@domain` comes from
            // targeted fetches (fs_cli, tests). A domain-only key must list
            // every extension or REGISTER always 403s.
            let (user, domain) = match key_value.split_once('@') {
                Some((u, d)) => (u.to_owned(), d.to_owned()),
                None => (String::new(), key_value.clone()),
            };
            // Tenant bearer tokens are confined to their own tenant; only
            // the Basic FS service identity gets the cross-domain view the
            // switch needs for REGISTER lookups.
            let fs_service = is_fs_service(&claims);
            let scope_uuid = crate::routing_db::domain(&claims);
            let tenant_scope = if fs_service { None } else { Some(scope_uuid) };
            let scope_key = if fs_service {
                "fs".to_owned()
            } else {
                scope_uuid.to_string()
            };
            let key = format!("directory:{scope_key}:{domain}:{user}");
            let doc = cached_or_render_async(&key, || async {
                if user.is_empty() {
                    return domain_document(&domain, tenant_scope).await;
                }
                // Enriched per-user document (voicemail + settings joins).
                match single_user_document(&domain, &user, tenant_scope).await {
                    Some(doc) => doc,
                    // IP fallback: unknown user still renders a shell with the domain.
                    None => pbx_fs::xml::build_directory_xml(&domain, &user),
                }
            })
            .await;
            (
                StatusCode::OK,
                [(axum::http::header::CONTENT_TYPE, "application/xml")],
                doc,
            )
                .into_response()
        }
        "dialplan" => {
            // FS sends an empty key_value for dialplan hunts; the context
            // rides in Hunt-Context/Caller-Context (verified on the wire).
            let hunt_ctx = ["Hunt-Context", "Caller-Context", "context"]
                .iter()
                .filter_map(|k| body_params.get(*k).or_else(|| params.get(*k)))
                .map(|s| s.trim().to_owned())
                .find(|s| !s.is_empty())
                .unwrap_or_else(|| key_value.clone());
            // key_value is the requested context; rows scope by tenant domain.
            let claims_domain = claims.domain_id.clone();
            let fs_service = is_fs_service(&claims);
            let key = format!("dialplan:{claims_domain}:{hunt_ctx}");
            let doc = cached_or_render_async(&key, || async move {
                dialplan_document_for_domain(&claims_domain, &hunt_ctx, fs_service).await
            })
            .await;
            (
                StatusCode::OK,
                [(axum::http::header::CONTENT_TYPE, "application/xml")],
                doc,
            )
                .into_response()
        }
        "configuration" => {
            // Menu-Name rides in the body for `ivr.conf` (Lua parity);
            // per-menu cache key so one menu never serves another.
            let menu = ["Menu-Name", "menu-name"]
                .iter()
                .filter_map(|k| body_params.get(*k).or_else(|| params.get(*k)))
                .map(|s| s.trim().to_owned())
                .find(|s| !s.is_empty())
                .unwrap_or_default();
            // Tenant-qualified cache key (`configuration:{section}:{tenant}`,
            // per-menu `configuration:ivr.conf:{menu}:{tenant}`): a cached
            // doc for one tenant must never serve another. Tenant-last
            // keeps the `invalidate_key("configuration:{section}")` stem
            // working (it also drops `stem:{suffix}` keys). The FS service
            // identity (global view) caches under the reserved `fs`
            // suffix — never a tenant UUID, so tenant docs and the global
            // doc can never share a key.
            let tenant = crate::routing_db::domain(&claims);
            let scope = if is_fs_service(&claims) {
                None
            } else {
                Some(tenant)
            };
            let suffix = if scope.is_none() {
                "fs".to_owned()
            } else {
                tenant.to_string()
            };
            let key = if key_value.contains("ivr.conf") && !menu.is_empty() {
                format!("configuration:{key_value}:{menu}:{suffix}")
            } else {
                format!("configuration:{key_value}:{suffix}")
            };
            let kv = key_value.clone();
            let doc = cached_or_render_optional(&key, || async move {
                render_configuration(&kv, &menu, scope).await
            })
            .await;
            match doc {
                Some(doc) => (
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "application/xml")],
                    doc,
                )
                    .into_response(),
                // Empty-doc deny: zero rows for this tenant is 404, never
                // 200-with-empty-doc (and never cached — see
                // `cached_or_render_optional`).
                None => (
                    StatusCode::NOT_FOUND,
                    JsonNotFound(serde_json::json!({"detail": "no configuration rows for tenant"})),
                )
                    .into_response(),
            }
        }
        "languages" => {
            use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
            // mod_xml_curl sends lang/macro_name as form fields (query wins
            // when present); some builds use HTTP headers.
            let pick = |names: &[&str]| -> String {
                for n in names {
                    if let Some(v) = params
                        .get(*n)
                        .or_else(|| body_params.get(*n))
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                    {
                        return v.to_owned();
                    }
                    if let Some(v) = headers
                        .get(*n)
                        .and_then(|v| v.to_str().ok())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return v.to_owned();
                    }
                }
                String::new()
            };
            let language = pick(&["lang", "language"]);
            let macro_name = pick(&["macro_name", "macro", "key_value"]);
            let fs_service = is_fs_service(&claims);
            let tenant_scope = if fs_service {
                // Basic FS requests carry the domain in headers/form fields;
                // resolve it by name when present, else global view.
                let dname = pick(&[
                    "domain_name",
                    "domain",
                    "variable_domain_name",
                    "sip_from_host",
                ]);
                match pbx_db::entities::domains::Entity::find()
                    .filter(pbx_db::entities::domains::Column::DomainName.eq(dname))
                    .one(crate::routing_db::conn().await)
                    .await
                    .unwrap_or(None)
                {
                    Some(d) => Some(d.domain_id),
                    None => None,
                }
            } else {
                Some(crate::routing_db::domain(&claims))
            };
            let scope_key = tenant_scope
                .map(|t| t.to_string())
                .unwrap_or_else(|| "fs".to_owned());
            let sounds_dir = std::env::var("FS_SOUNDS_DIR")
                .unwrap_or_else(|_| "/usr/local/freeswitch/sounds".to_owned());
            let key = format!("languages:{scope_key}:{language}:{macro_name}");
            let doc = cached_or_render_optional(&key, || async {
                serve_languages_section(tenant_scope, &language, &macro_name, &sounds_dir).await
            })
            .await;
            match doc {
                Some(doc) => (
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "application/xml")],
                    doc,
                )
                    .into_response(),
                None => (
                    StatusCode::NOT_FOUND,
                    JsonNotFound(serde_json::json!({"detail": "language macro not found"})),
                )
                    .into_response(),
            }
        }
        _ => (
            StatusCode::NOT_FOUND,
            JsonNotFound(serde_json::json!({"detail": "unknown section"})),
        )
            .into_response(),
    }
}

struct JsonNotFound(serde_json::Value);

impl IntoResponse for JsonNotFound {
    fn into_response(self) -> axum::response::Response {
        (StatusCode::NOT_FOUND, axum::Json(self.0)).into_response()
    }
}

pub fn fs_xml_router() -> Router {
    // mod_xml_curl may GET or POST; auth is Bearer JWT or Basic
    // `FS_XML_USER`:`FS_XML_PASSWORD` (parity with
    // `app/freeswitch/xml_router.py::check_fs_auth`).
    Router::new()
        .route(
            "/api/internal/freeswitch/xml",
            axum::routing::get(fs_xml_handler).post(fs_xml_handler),
        )
        .layer(axum::middleware::from_fn(crate::require_fs_or_tenant))
}

/// Task 4 (PHP `dialplan.php:717-1042` parity) renderer tests.
///
/// Pure-function tests over `render_dialplan_document`: ordering,
/// time-merge, `$$` unescape, public prologue, disabled filter,
/// break/inline/continue/uuid passthrough.
#[cfg(test)]
mod dialplan_render_tests {
    use super::*;
    use pbx_db::entities::{dialplan_details, dialplans};

    fn domain_id() -> uuid::Uuid {
        uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap()
    }

    fn dp(uuid_s: &str, name: &str, ctx: &str, order: i32, cont: bool) -> dialplans::Model {
        dialplans::Model {
            dialplan_uuid: uuid_s.parse().unwrap(),
            name: name.to_owned(),
            context: ctx.to_owned(),
            enabled: true,
            domain_id: Some(domain_id()),
            description: None,
            dialplan_continue: cont,
            dialplan_order: Some(order),
            hostname: None,
            app_uuid: None,
            dialplan_number: None,
            dialplan_destination: None,
            dialplan_xml: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    // Test helper mirroring the 9 dialplan_detail columns; bundling is churn with no behavior gain.
    #[allow(clippy::too_many_arguments)]
    fn det(
        dp_uuid_s: &str,
        tag: &str,
        typ: &str,
        data: &str,
        group: i32,
        order: i32,
        brk: Option<&str>,
        inline: Option<&str>,
        enabled: Option<bool>,
    ) -> dialplan_details::Model {
        dialplan_details::Model {
            detail_uuid: uuid::Uuid::new_v4(),
            dialplan_uuid: dp_uuid_s.parse().unwrap(),
            tag: tag.to_owned(),
            detail_type: typ.to_owned(),
            data: data.to_owned(),
            order,
            domain_id: Some(domain_id()),
            dialplan_detail_break: brk.map(|s| s.to_owned()),
            dialplan_detail_inline: inline.map(|s| s.to_owned()),
            dialplan_detail_group: Some(group),
            detail_enabled: enabled,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn domains() -> std::collections::HashMap<uuid::Uuid, String> {
        [(domain_id(), "example.com".to_owned())]
            .into_iter()
            .collect()
    }

    #[test]
    fn extension_carries_continue_and_uuid() {
        let dp_uuid = "22222222-2222-2222-2222-222222222222";
        let rows = vec![dp(dp_uuid, "xfer", "default", 100, true)];
        let dets = vec![
            det(
                dp_uuid,
                "condition",
                "destination_number",
                "^1000$",
                0,
                10,
                None,
                None,
                Some(true),
            ),
            det(
                dp_uuid,
                "action",
                "transfer",
                "1000 XML default",
                0,
                20,
                None,
                None,
                Some(true),
            ),
        ];
        let xml = render_dialplan_document(&rows, &dets, &domains(), "default");
        assert!(
            xml.contains(&format!(
                "<extension name=\"xfer\" continue=\"true\" uuid=\"{dp_uuid}\">"
            )),
            "extension attrs: {xml}"
        );
    }

    #[test]
    fn condition_without_break_has_no_break_attr() {
        let dp_uuid = "33333333-3333-3333-3333-333333333333";
        let rows = vec![dp(dp_uuid, "nobrk", "default", 100, false)];
        let dets = vec![
            det(
                dp_uuid,
                "condition",
                "destination_number",
                "^1001$",
                0,
                10,
                None,
                None,
                Some(true),
            ),
            det(
                dp_uuid,
                "action",
                "transfer",
                "1001 XML default",
                0,
                20,
                None,
                None,
                Some(true),
            ),
        ];
        let xml = render_dialplan_document(&rows, &dets, &domains(), "default");
        assert!(!xml.contains("break="), "no forced break: {xml}");
    }

    #[test]
    fn break_and_inline_passthrough() {
        let dp_uuid = "44444444-4444-4444-4444-444444444444";
        let rows = vec![dp(dp_uuid, "brk", "default", 100, false)];
        let dets = vec![
            det(
                dp_uuid,
                "condition",
                "destination_number",
                "^1002$",
                0,
                10,
                Some("on-false"),
                None,
                Some(true),
            ),
            det(
                dp_uuid,
                "action",
                "set",
                "x=1",
                0,
                20,
                None,
                Some("true"),
                Some(true),
            ),
        ];
        let xml = render_dialplan_document(&rows, &dets, &domains(), "default");
        assert!(
            xml.contains("break=\"on-false\""),
            "break passthrough: {xml}"
        );
        assert!(xml.contains("inline=\"true\""), "inline passthrough: {xml}");
    }

    #[test]
    fn time_conditions_merge_into_single_condition() {
        let dp_uuid = "55555555-5555-5555-5555-555555555555";
        let rows = vec![dp(dp_uuid, "tc", "default", 100, false)];
        let dets = vec![
            det(
                dp_uuid,
                "condition",
                "hour",
                "8-17",
                0,
                10,
                None,
                None,
                Some(true),
            ),
            det(
                dp_uuid,
                "condition",
                "minute",
                "0-59",
                0,
                20,
                None,
                None,
                Some(true),
            ),
            det(
                dp_uuid,
                "action",
                "transfer",
                "1000 XML default",
                0,
                30,
                None,
                None,
                Some(true),
            ),
        ];
        let xml = render_dialplan_document(&rows, &dets, &domains(), "default");
        assert!(
            xml.contains("hour=\"8-17\"") && xml.contains("minute=\"0-59\""),
            "time merge: {xml}"
        );
        assert_eq!(
            xml.matches("<condition").count(),
            1,
            "single merged condition: {xml}"
        );
    }

    #[test]
    fn dollar_unescape_and_disabled_filter() {
        let dp_uuid = "66666666-6666-6666-6666-666666666666";
        let rows = vec![dp(dp_uuid, "unesc", "default", 100, false)];
        let dets = vec![
            det(
                dp_uuid,
                "condition",
                "destination_number",
                "^1003$",
                0,
                10,
                None,
                None,
                Some(true),
            ),
            det(
                dp_uuid,
                "action",
                "set",
                "x=$${domain_name}",
                0,
                20,
                None,
                None,
                Some(true),
            ),
            det(
                dp_uuid,
                "action",
                "hangup",
                "",
                0,
                30,
                None,
                None,
                Some(false),
            ),
        ];
        let xml = render_dialplan_document(&rows, &dets, &domains(), "default");
        assert!(xml.contains("${domain_name}"), "$$ unescape: {xml}");
        assert!(!xml.contains("$$"), "no doubled dollars: {xml}");
        assert!(!xml.contains("hangup"), "disabled detail filtered: {xml}");
    }

    #[test]
    fn public_context_gets_inbound_prologue() {
        let dp_uuid = "77777777-7777-7777-7777-777777777777";
        let rows = vec![dp(dp_uuid, "did", "public", 100, false)];
        let dets = vec![
            det(
                dp_uuid,
                "condition",
                "destination_number",
                "^1555$",
                0,
                10,
                None,
                None,
                Some(true),
            ),
            det(
                dp_uuid,
                "action",
                "transfer",
                "1000 XML default",
                0,
                20,
                None,
                None,
                Some(true),
            ),
        ];
        let xml = render_dialplan_document(&rows, &dets, &domains(), "public");
        assert!(xml.contains("call_direction=inbound"), "prologue: {xml}");
        assert!(
            xml.contains("domain_uuid=11111111-1111-1111-1111-111111111111"),
            "prologue uuid: {xml}"
        );
        assert!(
            xml.contains("domain_name=example.com"),
            "prologue name: {xml}"
        );
    }

    #[test]
    fn ordering_by_order_name_then_tag_rank() {
        let b_uuid = "88888888-8888-8888-8888-888888888888";
        let a_uuid = "99999999-9999-9999-9999-999999999999";
        // input order scrambled: higher-order dialplan first, action before condition
        let rows = vec![
            dp(b_uuid, "zeta", "default", 200, false),
            dp(a_uuid, "alpha", "default", 100, false),
        ];
        let dets = vec![
            det(
                b_uuid,
                "action",
                "transfer",
                "x",
                0,
                10,
                None,
                None,
                Some(true),
            ),
            det(
                b_uuid,
                "condition",
                "destination_number",
                "^9$",
                0,
                20,
                None,
                None,
                Some(true),
            ),
            det(
                a_uuid,
                "action",
                "transfer",
                "y",
                0,
                10,
                None,
                None,
                Some(true),
            ),
            det(
                a_uuid,
                "condition",
                "destination_number",
                "^8$",
                0,
                20,
                None,
                None,
                Some(true),
            ),
        ];
        let xml = render_dialplan_document(&rows, &dets, &domains(), "default");
        let pa = xml.find("name=\"alpha\"").unwrap();
        let pz = xml.find("name=\"zeta\"").unwrap();
        assert!(pa < pz, "dialplan_order first: {xml}");
        // condition element precedes action element inside zeta's extension
        let zcond = xml.find("field=\"destination_number\"").unwrap();
        let zact = xml.find("application=\"transfer\"").unwrap();
        assert!(zcond < zact, "condition before action: {xml}");
    }

    #[test]
    fn regex_tag_renders_regex_element() {
        let dp_uuid = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let rows = vec![dp(dp_uuid, "rx", "default", 100, false)];
        let dets = vec![
            det(
                dp_uuid,
                "regex",
                "sip_from_uri",
                "^sip:",
                0,
                10,
                None,
                None,
                Some(true),
            ),
            det(
                dp_uuid,
                "action",
                "transfer",
                "1000 XML default",
                0,
                20,
                None,
                None,
                Some(true),
            ),
        ];
        let xml = render_dialplan_document(&rows, &dets, &domains(), "default");
        assert!(xml.contains("<regex"), "regex element: {xml}");
    }
}

/// Track A3 regression tests: tenant-scoped configuration serve,
/// tenant-qualified cache keys, and empty-doc deny — all through the real
/// `fs_xml_handler` (in-module direct calls with hand-built claims), not
/// just the pure builders.
///
/// Why direct handler calls instead of `test_app` + Bearer: it keeps
/// these tests independent of the session middleware (track A1,
/// `require_fs_or_tenant` → `decode_test_token`), so middleware-side
/// token-shape churn can never turn them into false 401s. The handler is
/// invoked with the exact claims each auth path mints (tenant UUID for
/// Bearer; nil UUID + `*` for the Basic FS service identity, nil + scoped
/// perms for the denied case), so tenant scoping, the service global
/// view, cache keys, and empty-doc deny are all exercised at handler
/// level regardless.
///
/// Isolation: every test mints fresh tenant UUIDs (real-UUID `domain_id`
/// claims, so `routing_db::domain` parses them directly) and unique row
/// names; the shared per-process sqlite file is invisible to other suites
/// (distinct tables), and seeded rows are deleted at the end.
#[cfg(test)]
mod a3_tenant_scope_tests {
    use super::*;
    use axum::http::StatusCode;
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};

    /// Claims exactly as the auth paths mint them: Bearer carries the
    /// tenant UUID with its scoped perms; Basic (`require_fs_or_tenant`
    /// FS path) carries nil with `*`.
    fn claims_with(domain: &uuid::Uuid, perms: &[&str]) -> pbx_core::auth::Claims {
        pbx_core::auth::Claims {
            sub: "a3-test".to_owned(),
            domain_id: domain.to_string(),
            username: "a3".to_owned(),
            permissions: perms.iter().map(|p| (*p).to_owned()).collect(),
            exp: 9_999_999_999,
            iat: 1_700_000_000,
            jti: None,
            aud: pbx_core::auth::ACCESS_AUD.to_owned(),
        }
    }

    fn claims_for(domain: &uuid::Uuid) -> pbx_core::auth::Claims {
        claims_with(domain, &["*"])
    }

    async fn get_xml_params_as(
        claims: &pbx_core::auth::Claims,
        params: HashMap<String, String>,
    ) -> (StatusCode, String) {
        let resp = fs_xml_handler(
            axum::Extension(claims.clone()),
            axum::extract::Query(params),
            HeaderMap::new(),
            axum::body::Bytes::new(),
        )
        .await
        .into_response();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 256)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn get_xml_as(
        claims: &pbx_core::auth::Claims,
        section: &str,
        key_value: &str,
    ) -> (StatusCode, String) {
        let params: HashMap<String, String> = [
            ("section".to_owned(), section.to_owned()),
            ("key_value".to_owned(), key_value.to_owned()),
        ]
        .into_iter()
        .collect();
        get_xml_params_as(claims, params).await
    }

    async fn get_conf_as(claims: &pbx_core::auth::Claims, key_value: &str) -> (StatusCode, String) {
        get_xml_as(claims, "configuration", key_value).await
    }

    async fn get_conf(domain: &uuid::Uuid, key_value: &str) -> (StatusCode, String) {
        get_conf_as(&claims_for(domain), key_value).await
    }

    fn uniq(prefix: &str) -> String {
        format!("{prefix}{}", uuid::Uuid::now_v7().simple())
    }

    async fn ensure_domain(db: &sea_orm::DatabaseConnection, domain_id: uuid::Uuid, name: &str) {
        use pbx_db::entities::domains;
        let now = chrono::Utc::now();
        let am = domains::ActiveModel {
            domain_id: Set(domain_id),
            domain_name: Set(name.to_owned()),
            enabled: Set(true),
            description: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        };
        let _ = am.insert(db).await;
    }

    /// Seed one ACL list + nodes under `tenant`; returns (list uuid, node uuids).
    async fn seed_acl(
        db: &sea_orm::DatabaseConnection,
        tenant: uuid::Uuid,
        name: &str,
        nodes: &[(&str, &str)],
    ) -> (uuid::Uuid, Vec<uuid::Uuid>) {
        use pbx_db::entities::{access_control_nodes, access_controls};
        let now = chrono::Utc::now();
        let list_id = uuid::Uuid::now_v7();
        access_controls::ActiveModel {
            access_control_uuid: Set(list_id),
            domain_id: Set(tenant),
            access_control_name: Set(name.to_owned()),
            access_control_default: Set("deny".to_owned()),
            access_control_description: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(db)
        .await
        .expect("seed acl");
        let mut ids = Vec::new();
        for (t, c) in nodes {
            let nid = uuid::Uuid::now_v7();
            access_control_nodes::ActiveModel {
                access_control_node_uuid: Set(nid),
                access_control_uuid: Set(list_id),
                domain_id: Set(tenant),
                node_type: Set((*t).to_owned()),
                node_cidr: Set((*c).to_owned()),
                node_description: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            }
            .insert(db)
            .await
            .expect("seed acl node");
            ids.push(nid);
        }
        (list_id, ids)
    }

    async fn delete_acl(
        db: &sea_orm::DatabaseConnection,
        list_id: uuid::Uuid,
        node_ids: &[uuid::Uuid],
    ) {
        use pbx_db::entities::{access_control_nodes, access_controls};
        for nid in node_ids {
            let _ = access_control_nodes::Entity::delete_by_id(*nid)
                .exec(db)
                .await;
        }
        let _ = access_controls::Entity::delete_by_id(list_id)
            .exec(db)
            .await;
    }

    /// (1) Tenant isolation + (2) tenant-qualified keys: tenant A seeds an
    /// ACL, fetches it (populating A's cache entry); tenant B (no rows) and
    /// nil-tenant Basic must NOT see it — B gets 404, not A's cached doc.
    #[tokio::test]
    async fn acl_conf_is_tenant_scoped_not_served_cross_tenant() {
        invalidate_cache();
        let db = crate::routing_db::conn().await;
        let tenant_a = uuid::Uuid::now_v7();
        let tenant_b = uuid::Uuid::now_v7();
        ensure_domain(db, tenant_a, &uniq("a3domA")).await;
        ensure_domain(db, tenant_b, &uniq("a3domB")).await;
        let list_name = uniq("a3acl");
        let cidr = "10.244.244.0/24";
        let (list_id, node_ids) = seed_acl(db, tenant_a, &list_name, &[("allow", cidr)]).await;

        let (s, xml) = get_conf(&tenant_a, "acl.conf").await;
        assert_eq!(s, StatusCode::OK, "owner tenant fetches own ACL");
        assert!(
            xml.contains(&list_name) && xml.contains(cidr),
            "owner sees list + node: {xml}"
        );

        // Same section/key, other tenant: must not receive A's cached doc.
        let (s, xml) = get_conf(&tenant_b, "acl.conf").await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "other tenant gets 404, not A's doc"
        );
        assert!(!xml.contains(&list_name), "no cross-tenant leak: {xml}");

        // Nil tenant WITHOUT `*` is not the service identity: denied,
        // never another tenant's rows.
        let (s, xml) =
            get_conf_as(&claims_with(&uuid::Uuid::nil(), &["acl_read"]), "acl.conf").await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "nil tenant without * denied, not 200-with-other-rows"
        );
        assert!(!xml.contains(&list_name), "nil tenant sees no rows: {xml}");

        // FS service identity (nil + `*`, the mod_xml_curl path): global
        // view so the switch stays served — sees A's rows.
        let (s, xml) = get_conf(&uuid::Uuid::nil(), "acl.conf").await;
        assert_eq!(s, StatusCode::OK, "FS service keeps global view");
        assert!(
            xml.contains(&list_name) && xml.contains(cidr),
            "service sees rows: {xml}"
        );

        delete_acl(db, list_id, &node_ids).await;
        invalidate_cache();
    }

    /// (4) Both ways: two tenants seed; the FS service identity sees both
    /// lists (switch served) while each tenant sees only its own.
    #[tokio::test]
    async fn fs_service_sees_all_tenants_but_tenants_stay_scoped() {
        invalidate_cache();
        let db = crate::routing_db::conn().await;
        let tenant_a = uuid::Uuid::now_v7();
        let tenant_b = uuid::Uuid::now_v7();
        ensure_domain(db, tenant_a, &uniq("a3domD")).await;
        ensure_domain(db, tenant_b, &uniq("a3domE")).await;
        let name_a = uniq("a3aclA");
        let name_b = uniq("a3aclB");
        let (list_a, nodes_a) = seed_acl(db, tenant_a, &name_a, &[("allow", "10.10.0.0/16")]).await;
        let (list_b, nodes_b) = seed_acl(db, tenant_b, &name_b, &[("deny", "10.20.0.0/16")]).await;

        let (s, xml) = get_conf(&uuid::Uuid::nil(), "acl.conf").await;
        assert_eq!(s, StatusCode::OK, "service global view");
        assert!(
            xml.contains(&name_a) && xml.contains(&name_b),
            "service sees both tenants: {xml}"
        );

        let (s, xml) = get_conf(&tenant_a, "acl.conf").await;
        assert_eq!(s, StatusCode::OK, "tenant A served");
        assert!(xml.contains(&name_a), "A sees own: {xml}");
        assert!(!xml.contains(&name_b), "A must not see B: {xml}");

        let (s, xml) = get_conf(&tenant_b, "acl.conf").await;
        assert_eq!(s, StatusCode::OK, "tenant B served");
        assert!(xml.contains(&name_b), "B sees own: {xml}");
        assert!(!xml.contains(&name_a), "B must not see A: {xml}");

        delete_acl(db, list_a, &nodes_a).await;
        delete_acl(db, list_b, &nodes_b).await;
        invalidate_cache();
    }

    /// (3) Empty-doc deny + no poison caching: unknown tenant gets 404 for
    /// an authoritative section; after seeding rows the SAME tenant gets
    /// 200 (the 404 was never cached).
    #[tokio::test]
    async fn empty_conference_denied_then_served_after_seed() {
        use pbx_db::entities::conference_profiles;
        invalidate_cache();
        let db = crate::routing_db::conn().await;
        let tenant = uuid::Uuid::now_v7();
        ensure_domain(db, tenant, &uniq("a3domC")).await;

        let (s, _) = get_conf(&tenant, "conference.conf").await;
        assert_eq!(s, StatusCode::NOT_FOUND, "zero rows -> 404, not 200-empty");

        // Seed one profile under the same tenant, then re-fetch: 200 proves
        // the earlier empty result was not cached.
        let now = chrono::Utc::now();
        let prof_name = uniq("a3prof");
        conference_profiles::ActiveModel {
            conference_profile_uuid: Set(uniq("a3cp")),
            domain_id: Set(tenant),
            profile_name: Set(prof_name.clone()),
            profile_enabled: Set(true),
            profile_description: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(db)
        .await
        .expect("seed conference profile");
        let (s, xml) = get_conf(&tenant, "conference.conf").await;
        assert_eq!(
            s,
            StatusCode::OK,
            "rows after 404 are served (no poison cache)"
        );
        assert!(xml.contains(&prof_name), "profile rendered: {xml}");

        // Cleanup: profile rows have no DELETE endpoint in this scope —
        // remove directly so later runs stay empty.
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let _ = conference_profiles::Entity::delete_many()
            .filter(conference_profiles::Column::ProfileName.eq(prof_name))
            .exec(db)
            .await;
        invalidate_cache();
    }

    async fn seed_extension(
        db: &sea_orm::DatabaseConnection,
        tenant: uuid::Uuid,
        ext: &str,
        password: &str,
    ) -> uuid::Uuid {
        use pbx_db::entities::extensions;
        let id = uuid::Uuid::now_v7();
        let now = chrono::Utc::now();
        extensions::ActiveModel {
            extension_uuid: Set(id),
            domain_id: Set(tenant),
            extension: Set(ext.to_owned()),
            password: Set(Some(password.to_owned())),
            effective_caller_id_name: Set(ext.to_owned()),
            directory_visible: Set(true),
            directory_exten_visible: Set(true),
            call_screen_enabled: Set(false),
            force_ping: Set(false),
            do_not_disturb: Set(false),
            forward_all_enabled: Set(false),
            forward_busy_enabled: Set(false),
            forward_no_answer_enabled: Set(false),
            forward_user_not_registered_enabled: Set(false),
            follow_me_enabled: Set(false),
            enabled: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("seed extension");
        id
    }

    async fn seed_dialplan(
        db: &sea_orm::DatabaseConnection,
        tenant: uuid::Uuid,
        name: &str,
    ) -> uuid::Uuid {
        use pbx_db::entities::dialplans;
        let id = uuid::Uuid::now_v7();
        let now = chrono::Utc::now();
        dialplans::ActiveModel {
            dialplan_uuid: Set(id),
            name: Set(name.to_owned()),
            context: Set("default".to_owned()),
            enabled: Set(true),
            domain_id: Set(Some(tenant)),
            dialplan_continue: Set(false),
            dialplan_order: Set(Some(100)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("seed dialplan");
        id
    }

    /// Tenant bearer tokens must never read another tenant's directory
    /// (extension passwords) or dialplan via the legacy domain-label
    /// fallback. The Basic/service identity keeps the switch's global view.
    #[tokio::test]
    async fn directory_and_dialplan_confined_for_tenant_tokens() {
        use pbx_db::entities::{dialplans, domains, extensions};
        invalidate_cache();
        let db = crate::routing_db::conn().await;
        let tenant_a = uuid::Uuid::now_v7();
        let tenant_b = uuid::Uuid::now_v7();
        let dom_a = format!("{}.example.com", uniq("a3dirA"));
        let dom_b = format!("{}.example.com", uniq("a3dirB"));
        ensure_domain(db, tenant_a, &dom_a).await;
        ensure_domain(db, tenant_b, &dom_b).await;
        let ext_a = format!("9{}", &uuid::Uuid::now_v7().simple().to_string()[..6]);
        let ext_b = format!("8{}", &uuid::Uuid::now_v7().simple().to_string()[..6]);
        let pw_a = uniq("pwA");
        let pw_b = uniq("pwB");
        let ext_a_id = seed_extension(db, tenant_a, &ext_a, &pw_a).await;
        let ext_b_id = seed_extension(db, tenant_b, &ext_b, &pw_b).await;

        // Owner sees its own user, both per-user and whole-domain.
        let a_claims = claims_for(&tenant_a);
        let (s, xml) = get_xml_as(&a_claims, "directory", &format!("{ext_a}@{dom_a}")).await;
        assert_eq!(s, StatusCode::OK);
        assert!(xml.contains(&ext_a) && xml.contains(&pw_a), "{xml}");
        let (s, xml) = get_xml_as(&a_claims, "directory", &dom_a).await;
        assert_eq!(s, StatusCode::OK);
        assert!(xml.contains(&ext_a) && xml.contains(&pw_a), "{xml}");

        // Tenant B cannot read A's user (per-user) or full domain.
        let b_claims = claims_for(&tenant_b);
        let (s, xml) = get_xml_as(&b_claims, "directory", &format!("{ext_a}@{dom_a}")).await;
        assert_eq!(s, StatusCode::OK);
        assert!(!xml.contains(&pw_a), "cross-tenant password leak: {xml}");
        let (s, xml) = get_xml_as(&b_claims, "directory", &dom_a).await;
        assert_eq!(s, StatusCode::OK);
        assert!(!xml.contains(&ext_a), "cross-tenant directory leak: {xml}");

        // The FS Basic/service identity still sees A's directory.
        let fs_claims = claims_with(&uuid::Uuid::nil(), &["*"]);
        let (s, xml) = get_xml_as(&fs_claims, "directory", &format!("{ext_a}@{dom_a}")).await;
        assert_eq!(s, StatusCode::OK);
        assert!(xml.contains(&ext_a) && xml.contains(&pw_a), "{xml}");

        // Dialplan: B owns a local_extension row; it must never switch to
        // A's rows by naming A's domain in the hunt context.
        let dp_a = seed_dialplan(db, tenant_a, &uniq("victim-secret-dp")).await;
        let dp_b = seed_dialplan(db, tenant_b, "local_extension").await;
        let (s, xml) = get_xml_as(&b_claims, "dialplan", &dom_a).await;
        assert_eq!(s, StatusCode::OK);
        assert!(xml.contains("local_extension"), "B own dialplan: {xml}");
        assert!(
            !xml.contains("victim-secret-dp"),
            "cross-tenant dialplan leak: {xml}"
        );
        let _ = dialplans::Entity::delete_by_id(dp_a).exec(db).await;
        let _ = dialplans::Entity::delete_by_id(dp_b).exec(db).await;
        let _ = extensions::Entity::delete_by_id(ext_a_id).exec(db).await;
        let _ = extensions::Entity::delete_by_id(ext_b_id).exec(db).await;
        let _ = domains::Entity::delete_by_id(tenant_a).exec(db).await;
        let _ = domains::Entity::delete_by_id(tenant_b).exec(db).await;
        invalidate_cache();
    }

    /// Number translations render into `translate.conf` and phrases render
    /// into the `languages` section for the owning tenant, with tenant
    /// isolation and cache invalidation on CRUD.
    #[tokio::test]
    async fn translate_conf_and_languages_section_are_served_scoped() {
        use pbx_db::entities::{
            number_translation_details, number_translations, phrase_details, phrases,
        };
        invalidate_cache();
        let db = crate::routing_db::conn().await;
        let tenant_a = uuid::Uuid::now_v7();
        let tenant_b = uuid::Uuid::now_v7();
        ensure_domain(db, tenant_a, &uniq("a3ntA")).await;
        ensure_domain(db, tenant_b, &uniq("a3ntB")).await;
        let now = chrono::Utc::now();
        let nt_id = uuid::Uuid::now_v7().to_string();
        let nt_name = uniq("nt");
        number_translations::ActiveModel {
            number_translation_uuid: Set(nt_id.clone()),
            domain_id: Set(tenant_a),
            number_translation_name: Set(nt_name.clone()),
            number_translation_regex: Set(None),
            number_translation_replace: Set(None),
            number_translation_enabled: Set(true),
            number_translation_description: Set(Some("desc".to_owned())),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(db)
        .await
        .expect("seed nt");
        number_translation_details::ActiveModel {
            number_translation_detail_uuid: Set(uuid::Uuid::now_v7().to_string()),
            domain_id: Set(tenant_a),
            number_translation_uuid: Set(nt_id.clone()),
            number_translation_detail_regex: Set("^1(.*)$".to_owned()),
            number_translation_detail_replace: Set("2$1".to_owned()),
            number_translation_detail_order: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(db)
        .await
        .expect("seed nt detail");

        let (s, xml) = get_conf(&tenant_a, "translate.conf").await;
        assert_eq!(s, StatusCode::OK, "owner translate.conf: {xml}");
        assert!(
            xml.contains(&nt_name) && xml.contains("regex=\"^1(.*)$\""),
            "{xml}"
        );
        let (s, xml) = get_conf(&tenant_b, "translate.conf").await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "foreign tenant must not see rules: {xml}"
        );
        assert!(!xml.contains(&nt_name), "{xml}");
        let (s, xml) = get_conf(&uuid::Uuid::nil(), "translate.conf").await;
        assert_eq!(s, StatusCode::OK, "FS service sees global rules: {xml}");
        assert!(xml.contains(&nt_name), "{xml}");

        let phrase_id = uuid::Uuid::now_v7().to_string();
        phrases::ActiveModel {
            phrase_uuid: Set(phrase_id.clone()),
            domain_id: Set(Some(tenant_a)),
            phrase_name: Set(uniq("phrase")),
            phrase_language: Set(Some("en-us".to_owned())),
            phrase_enabled: Set(true),
            phrase_description: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(db)
        .await
        .expect("seed phrase");
        phrase_details::ActiveModel {
            phrase_detail_uuid: Set(uuid::Uuid::now_v7().to_string()),
            domain_id: Set(tenant_a),
            phrase_uuid: Set(phrase_id.clone()),
            phrase_detail_group: Set(None),
            phrase_detail_tag: Set(None),
            phrase_detail_pattern: Set(None),
            phrase_detail_function: Set(Some("playback".to_owned())),
            phrase_detail_data: Set(Some("ivr/ivr-welcome.wav".to_owned())),
            phrase_detail_method: Set(None),
            phrase_detail_type: Set(None),
            phrase_detail_order: Set(1),
            created_at: Set(now),
        }
        .insert(db)
        .await
        .expect("seed phrase detail");

        let params: HashMap<String, String> = [
            ("section", "languages"),
            ("lang", "en-us"),
            ("macro_name", phrase_id.as_str()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let (s, xml) = get_xml_params_as(&claims_for(&tenant_a), params.clone()).await;
        assert_eq!(s, StatusCode::OK, "owner languages: {xml}");
        assert!(
            xml.contains(&format!("macro name=\"{phrase_id}\""))
                && xml.contains("function=\"playback\"")
                && xml.contains("ivr/ivr-welcome.wav"),
            "{xml}"
        );
        let (s, xml) = get_xml_params_as(&claims_for(&tenant_b), params.clone()).await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "foreign tenant language denied: {xml}"
        );
        assert!(!xml.contains("ivr-welcome"), "{xml}");
        let mut wrong_lang = params;
        wrong_lang.insert("lang".to_owned(), "fr-fr".to_owned());
        let (s, _) = get_xml_params_as(&claims_for(&tenant_a), wrong_lang).await;
        assert_eq!(s, StatusCode::NOT_FOUND);

        let _ = number_translation_details::Entity::delete_many()
            .filter(number_translation_details::Column::NumberTranslationUuid.eq(nt_id))
            .exec(db)
            .await;
        let _ = number_translations::Entity::delete_many()
            .filter(number_translations::Column::NumberTranslationName.eq(nt_name))
            .exec(db)
            .await;
        let _ = phrase_details::Entity::delete_many()
            .filter(phrase_details::Column::PhraseUuid.eq(phrase_id.clone()))
            .exec(db)
            .await;
        let _ = phrases::Entity::delete_by_id(phrase_id).exec(db).await;
        let _ = pbx_db::entities::domains::Entity::delete_by_id(tenant_a)
            .exec(db)
            .await;
        let _ = pbx_db::entities::domains::Entity::delete_by_id(tenant_b)
            .exec(db)
            .await;
        invalidate_cache();
    }

    /// (3b) ACL node hardening at handler level: empty cidr never becomes
    /// `0.0.0.0/0`, unknown types never become `allow` — both skipped.
    #[tokio::test]
    async fn acl_conf_skips_empty_cidr_and_unknown_type() {
        invalidate_cache();
        let db = crate::routing_db::conn().await;
        let tenant = uuid::Uuid::now_v7();
        ensure_domain(db, tenant, &uniq("a3domD")).await;
        let list_name = uniq("a3dirty");
        let good_cidr = "10.245.245.0/24";
        let bad_cidr = "10.99.98.0/24";
        let (list_id, node_ids) = seed_acl(
            db,
            tenant,
            &list_name,
            &[
                ("allow", ""),
                ("frobnicate", bad_cidr),
                ("allow", good_cidr),
            ],
        )
        .await;

        let (s, xml) = get_conf(&tenant, "acl.conf").await;
        assert_eq!(s, StatusCode::OK, "list with one good node still serves");
        assert!(xml.contains(good_cidr), "good node rendered: {xml}");
        assert!(
            !xml.contains("0.0.0.0/0"),
            "empty cidr never widens to open: {xml}"
        );
        assert!(
            !xml.contains(bad_cidr) && !xml.contains("frobnicate"),
            "unknown type skipped: {xml}"
        );

        delete_acl(db, list_id, &node_ids).await;
        invalidate_cache();
    }
}

/// T-fraud pure-function tests: destination classification, toll-allowlist
/// math, concurrent-cap math, timeout clamp. No DB, no FS.
#[cfg(test)]
mod fraud_caps_tests {
    use super::*;

    fn policy(
        toll_allow: Option<&str>,
        limit_max: Option<&str>,
        limit_destination: Option<&str>,
        call_timeout: Option<i32>,
    ) -> FraudPolicy {
        FraudPolicy {
            toll_allow: toll_allow.map(str::to_owned),
            limit_max: limit_max.map(str::to_owned),
            limit_destination: limit_destination.map(str::to_owned),
            call_timeout,
        }
    }

    #[test]
    fn classify_covers_all_classes() {
        assert_eq!(classify_destination("1001"), "local");
        assert_eq!(classify_destination("1234567"), "local");
        assert_eq!(classify_destination("*98"), "local");
        assert_eq!(classify_destination("voicemail"), "local");
        assert_eq!(classify_destination("1001@example.com"), "local");
        assert_eq!(classify_destination("14155551212"), "domestic");
        assert_eq!(classify_destination("15551234567"), "domestic");
        assert_eq!(classify_destination("+442071234567"), "international");
        assert_eq!(classify_destination("00442071234567"), "international");
        assert_eq!(classify_destination("011442071234567"), "international");
        assert_eq!(
            classify_destination("sip:+442071234567@example.com"),
            "international"
        );
    }

    #[test]
    fn formatted_numbers_classify_by_digits_not_punctuation() {
        // Critical 1: visual separators must not force "local".
        assert_eq!(classify_destination("415-555-1212"), "domestic");
        assert_eq!(classify_destination("(415) 555-1212"), "domestic");
        assert_eq!(classify_destination("415.555.1212"), "domestic");
        assert_eq!(classify_destination("1-415-555-1212"), "domestic");
        assert_eq!(classify_destination("+44 20 7123 4567"), "international");
        assert_eq!(classify_destination("tel:+14155551212"), "international");
        assert_eq!(classify_destination("tel:14155551212"), "domestic");
        assert_eq!(classify_destination("tel:1001"), "local");
        assert_eq!(classify_destination("00 44 20 7123 4567"), "international");
        // A toll gate on "local" must now catch formatted toll bypasses.
        let local_only = policy(Some("local"), None, None, None);
        assert_eq!(
            enforce_fraud_caps(&local_only, "415-555-1212", 0),
            Err(FraudDeny::Toll {
                dest_class: "domestic"
            })
        );
        assert_eq!(
            enforce_fraud_caps(&local_only, "tel:+14155551212", 0),
            Err(FraudDeny::Toll {
                dest_class: "international"
            })
        );
    }

    #[test]
    fn no_policy_is_fail_open() {
        let open = policy(None, None, None, None);
        assert_eq!(enforce_fraud_caps(&open, "1001", 0), Ok(()));
        assert_eq!(enforce_fraud_caps(&open, "14155551212", 999), Ok(()));
        assert_eq!(enforce_fraud_caps(&open, "+442071234567", 999), Ok(()));
        // Blank/garbage fields are "no policy" too.
        let junk = policy(Some("  "), Some("abc"), Some(""), Some(0));
        assert_eq!(enforce_fraud_caps(&junk, "+442071234567", 999), Ok(()));
        assert_eq!(effective_call_timeout(&junk), None);
    }

    #[test]
    fn toll_allowlist_gates_by_class_only_when_set() {
        let local_only = policy(Some("local"), None, None, None);
        assert_eq!(enforce_fraud_caps(&local_only, "1001", 0), Ok(()));
        assert_eq!(
            enforce_fraud_caps(&local_only, "14155551212", 0),
            Err(FraudDeny::Toll {
                dest_class: "domestic"
            })
        );
        assert_eq!(
            enforce_fraud_caps(&local_only, "+442071234567", 0),
            Err(FraudDeny::Toll {
                dest_class: "international"
            })
        );
        // Multi-token, mixed separators, case-insensitive.
        let wide = policy(Some("Local:DOMESTIC, international"), None, None, None);
        assert_eq!(enforce_fraud_caps(&wide, "1001", 0), Ok(()));
        assert_eq!(enforce_fraud_caps(&wide, "14155551212", 0), Ok(()));
        assert_eq!(enforce_fraud_caps(&wide, "+442071234567", 0), Ok(()));
    }

    #[test]
    fn concurrent_cap_counts_against_explicit_max() {
        let capped = policy(None, Some("5"), None, None);
        assert_eq!(enforce_fraud_caps(&capped, "1001", 4), Ok(()));
        assert_eq!(
            enforce_fraud_caps(&capped, "1001", 5),
            Err(FraudDeny::Concurrent { route_to: None })
        );
        assert_eq!(
            enforce_fraud_caps(&capped, "1001", 99),
            Err(FraudDeny::Concurrent { route_to: None })
        );
        // Over-limit with a destination routes instead of failing open.
        let reroute = policy(None, Some("2"), Some("1099"), None);
        assert_eq!(enforce_fraud_caps(&reroute, "1001", 1), Ok(()));
        assert_eq!(
            enforce_fraud_caps(&reroute, "1001", 2),
            Err(FraudDeny::Concurrent {
                route_to: Some("1099".to_owned())
            })
        );
        // Blank reroute target = refuse.
        let blank_dest = policy(None, Some("1"), Some("  "), None);
        assert_eq!(
            enforce_fraud_caps(&blank_dest, "1001", 1),
            Err(FraudDeny::Concurrent { route_to: None })
        );
    }

    #[test]
    fn timeout_clamps_to_domain_max() {
        assert_eq!(
            effective_call_timeout(&policy(None, None, None, None)),
            None
        );
        assert_eq!(
            effective_call_timeout(&policy(None, None, None, Some(30))),
            Some(30)
        );
        assert_eq!(
            effective_call_timeout(&policy(None, None, None, Some(120))),
            Some(FRAUD_MAX_CALL_TIMEOUT_SECS)
        );
        assert_eq!(
            effective_call_timeout(&policy(None, None, None, Some(-5))),
            None
        );
    }
}
