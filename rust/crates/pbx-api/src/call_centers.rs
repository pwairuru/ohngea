//! Call centers router — mirrors `app/call_centers/router.py`.
//!
//! Order: models → schemas → handlers → esl.
//!
//! models: `call_centers` (queues) + `call_center_agents` + `call_center_tiers`.
//! Queue join goes through the mock ESL transport (same channel store as calls).

use axum::{http::StatusCode, response::IntoResponse, routing::post, Extension, Json, Router};
use pbx_fs::esl::EsClient;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set};
use serde::Deserialize;

// ---- models ----
use pbx_db::entities::{call_center_agents, call_center_tiers, call_centers};

// ---- schemas ----
#[derive(Debug, Deserialize)]
struct QueueCreate {
    queue_name: String,
    #[serde(default)]
    queue_extension: Option<String>,
    #[serde(default = "default_strategy")]
    queue_strategy: String,
    #[serde(default)]
    dialplan_uuid: Option<String>,
    #[serde(default, alias = "queue_greeting")]
    greeting: Option<String>,
    #[serde(default, alias = "queue_moh_sound")]
    moh_sound: Option<String>,
    #[serde(default, alias = "queue_record_template")]
    record_template: Option<String>,
    #[serde(default)]
    queue_record_enabled: Option<bool>,
    #[serde(default, alias = "queue_language")]
    language: Option<String>,
    #[serde(default, alias = "queue_dialect")]
    dialect: Option<String>,
    #[serde(default, alias = "queue_voice")]
    voice: Option<String>,
    #[serde(default)]
    queue_limit: Option<i32>,
    #[serde(default)]
    time_base_score: Option<String>,
    #[serde(default)]
    time_base_score_sec: Option<i32>,
    #[serde(default, alias = "queue_max_wait_time")]
    max_wait_time: Option<i32>,
    #[serde(default, alias = "queue_max_wait_time_with_no_agent")]
    max_wait_time_with_no_agent: Option<i32>,
    #[serde(default, alias = "queue_max_wait_time_with_no_agent_time_reached")]
    max_wait_time_with_no_agent_time_reached: Option<i32>,
    #[serde(default, alias = "queue_tier_rules_apply")]
    tier_rules_apply: Option<bool>,
    #[serde(default, alias = "queue_tier_rule_wait_second")]
    tier_rule_wait_second: Option<i32>,
    #[serde(default, alias = "queue_tier_rule_no_agent_no_wait")]
    tier_rule_no_agent_no_wait: Option<bool>,
    #[serde(default, alias = "queue_timeout_action")]
    timeout_action: Option<String>,
    #[serde(default, alias = "queue_discard_abandoned_after")]
    discard_abandoned_after: Option<i32>,
    #[serde(default, alias = "queue_abandoned_resume_allowed")]
    abandoned_resume_allowed: Option<bool>,
    #[serde(default, alias = "queue_tier_rule_wait_multiply_level")]
    tier_rule_wait_multiply_level: Option<bool>,
    #[serde(default, alias = "queue_cid_prefix")]
    cid_prefix: Option<String>,
    #[serde(default, alias = "queue_outbound_caller_id_name")]
    outbound_caller_id_name: Option<String>,
    #[serde(default, alias = "queue_outbound_caller_id_number")]
    outbound_caller_id_number: Option<String>,
    #[serde(default, alias = "queue_announce_position")]
    announce_position: Option<bool>,
    #[serde(default, alias = "queue_announce_sound")]
    announce_sound: Option<String>,
    #[serde(default, alias = "queue_announce_frequency")]
    announce_frequency: Option<i32>,
    #[serde(default, alias = "queue_cc_exit_keys")]
    cc_exit_keys: Option<String>,
    #[serde(default, alias = "queue_email_address")]
    email_address: Option<String>,
    #[serde(default, alias = "queue_context")]
    context: Option<String>,
    #[serde(default)]
    queue_description: Option<String>,
}

fn default_strategy() -> String {
    "longest-idle-agent".to_owned()
}

#[derive(Debug, Deserialize)]
struct AgentCreate {
    #[serde(default)]
    queue_id: Option<String>,
    agent_name: String,
    agent_contact: String,
    #[serde(default)]
    user_uuid: Option<String>,
    #[serde(default)]
    agent_type: Option<String>,
    #[serde(default)]
    agent_call_timeout: Option<i32>,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    agent_password: Option<String>,
    #[serde(default)]
    agent_logout: Option<String>,
    #[serde(default)]
    agent_max_no_answer: Option<i32>,
    #[serde(default)]
    agent_wrap_up_time: Option<i32>,
    #[serde(default)]
    agent_reject_delay_time: Option<i32>,
    #[serde(default)]
    agent_busy_delay_time: Option<i32>,
    #[serde(default)]
    agent_no_answer_delay_time: Option<i32>,
    #[serde(default)]
    agent_record: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct TierCreate {
    agent_name: String,
    #[serde(default = "default_tier_level")]
    tier_level: i32,
    #[serde(default = "default_tier_position")]
    tier_position: i32,
    #[serde(default)]
    call_center_queue_uuid: Option<String>,
    #[serde(default)]
    call_center_agent_uuid: Option<String>,
    #[serde(default)]
    queue_name: Option<String>,
}

fn default_tier_level() -> i32 {
    1
}
fn default_tier_position() -> i32 {
    1
}

#[derive(Debug, Deserialize)]
struct JoinReq {
    agent_name: String,
}

// ---- esl propagation (Task 5 triggers) ----

/// FreeSWITCH propagation after call-center writes: per-key
/// `callcenter.conf` invalidate + `reloadxml` (+ queue-scoped reload when
/// the queue's FS name is known) over real ESL with loud failures.
fn propagate_cc(queue: Option<&str>) {
    crate::fs_xml::invalidate_key("configuration:callcenter.conf");
    match queue {
        Some(q) => crate::fs_xml::propagate_esl(&[
            "reloadxml",
            &format!("callcenter_config queue reload {q}"),
        ]),
        None => crate::fs_xml::propagate_esl(&["reloadxml"]),
    }
}

/// FS-side domain label (`domain_name`, fallback `tenant-{uuid}`).
async fn fs_domain_label(db: &sea_orm::DatabaseConnection, domain: uuid::Uuid) -> String {
    pbx_db::entities::domains::Entity::find_by_id(domain)
        .one(db)
        .await
        .unwrap_or(None)
        .map(|d| d.domain_name)
        .unwrap_or_else(|| format!("tenant-{domain}"))
}

/// FS-side queue identity (`queue@domain`, spaces underscored — the same
/// string `serve_callcenter_conf` renders).
async fn fs_queue_name(
    db: &sea_orm::DatabaseConnection,
    domain: uuid::Uuid,
    queue_name: &str,
) -> String {
    let label = fs_domain_label(db, domain).await;
    format!("{}@{label}", queue_name.replace(' ', "_"))
}

/// Whitelist for identifiers interpolated into ESL API commands: reject
/// anything that could split arguments/commands (newlines, control chars,
/// whitespace, quotes) while allowing normal queue/agent/domain tokens.
fn esl_safe_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '@' | ':'))
}

async fn fs_queue_name_by_id(
    db: &sea_orm::DatabaseConnection,
    domain: uuid::Uuid,
    qid: &str,
) -> Option<String> {
    match queue_or_404(db, domain, qid).await {
        Some(q) => Some(fs_queue_name(db, domain, &q.queue_name).await),
        None => None,
    }
}
fn ser_queue(r: &call_centers::Model) -> serde_json::Value {
    let mut v = serde_json::json!({
        "call_center_queue_uuid": r.call_center_queue_uuid,
        "queue_name": r.queue_name,
        "queue_extension": r.queue_extension,
        "queue_strategy": r.queue_strategy,
        "queue_enabled": r.queue_enabled,
        "dialplan_uuid": r.dialplan_uuid,
        "greeting": r.greeting,
        "moh_sound": r.moh_sound,
        "record_template": r.record_template,
        "queue_record_enabled": r.record_template.as_deref().is_some_and(|s| !s.trim().is_empty()),
        "language": r.language,
        "dialect": r.dialect,
        "voice": r.voice,
        "queue_limit": r.queue_limit,
        "time_base_score": r.time_base_score,
        "time_base_score_sec": r.time_base_score_sec,
        "max_wait_time": r.max_wait_time,
        "max_wait_time_with_no_agent": r.max_wait_time_with_no_agent,
        "max_wait_time_with_no_agent_time_reached": r.max_wait_time_with_no_agent_time_reached,
        "tier_rules_apply": r.tier_rules_apply,
        "tier_rule_wait_second": r.tier_rule_wait_second,
        "tier_rule_no_agent_no_wait": r.tier_rule_no_agent_no_wait,
        "timeout_action": r.timeout_action,
        "discard_abandoned_after": r.discard_abandoned_after,
        "abandoned_resume_allowed": r.abandoned_resume_allowed,
        "tier_rule_wait_multiply_level": r.tier_rule_wait_multiply_level,
        "cid_prefix": r.cid_prefix,
        "outbound_caller_id_name": r.outbound_caller_id_name,
        "outbound_caller_id_number": r.outbound_caller_id_number,
        "announce_position": r.announce_position,
        "announce_sound": r.announce_sound,
        "announce_frequency": r.announce_frequency,
        "cc_exit_keys": r.cc_exit_keys,
        "email_address": r.email_address,
        "context": r.context,
        "queue_description": r.queue_description,
    });
    crate::alias::emit_aliases(&mut v);
    v
}

fn ser_agent(r: &call_center_agents::Model) -> serde_json::Value {
    // Gateway masked() parity: agent credential never in cleartext on
    // list/get/create/patch. Write-only via call_center_add-gated
    // create (no call_center_edit perm exists; _add is the write gate).
    serde_json::json!({
        "call_center_agent_uuid": r.call_center_agent_uuid,
        "queue_id": r.queue_id,
        "user_uuid": r.user_uuid,
        "agent_name": r.agent_name,
        "agent_type": r.agent_type,
        "agent_call_timeout": r.agent_call_timeout,
        "agent_id": r.agent_id,
        "agent_password": r
            .agent_password
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|_| "***".to_owned()),
        "agent_contact": r.agent_contact,
        "agent_status": r.agent_status,
        "agent_logout": r.agent_logout,
        "agent_max_no_answer": r.agent_max_no_answer,
        "agent_wrap_up_time": r.agent_wrap_up_time,
        "agent_reject_delay_time": r.agent_reject_delay_time,
        "agent_busy_delay_time": r.agent_busy_delay_time,
        "agent_no_answer_delay_time": r.agent_no_answer_delay_time,
        "agent_record": r.agent_record,
    })
}

fn ser_tier(r: &call_center_tiers::Model) -> serde_json::Value {
    serde_json::json!({
        "call_center_tier_uuid": r.call_center_tier_uuid,
        "queue_id": r.queue_id,
        "call_center_queue_uuid": r.call_center_queue_uuid,
        "call_center_agent_uuid": r.call_center_agent_uuid,
        "agent_name": r.agent_name,
        "queue_name": r.queue_name,
        "tier_level": r.tier_level,
        "tier_position": r.tier_position,
    })
}

async fn queue_or_404(
    db: &sea_orm::DatabaseConnection,
    domain: uuid::Uuid,
    id: &str,
) -> Option<call_centers::Model> {
    call_centers::Entity::find_by_id(id.to_owned())
        .filter(call_centers::Column::DomainId.eq(domain))
        .one(db)
        .await
        .unwrap_or(None)
}

// ---- dialplan fan-out (Task 6; PHP call_center_queue_edit.php:446-508) ----
//
// `callcenter ext@domain`, order 230, app `95788e50-…`. FAN-OUT ONLY —
// the `callcenter.conf` configuration builders from Task 5 are untouched.
// Shared row/detail helpers in `crate::ring_groups`; only the spec
// builder + CRUD hooks live here.

fn cc_non_empty(o: Option<&str>) -> Option<&str> {
    o.filter(|s| !s.trim().is_empty())
}

// Spec-builder bundle: 15 related dialplan fields; a params struct is churn with no behavior gain.
#[allow(clippy::too_many_arguments)]
fn cc_spec(
    queue_name: &str,
    queue_extension: &str,
    queue_uuid: &str,
    dialplan_uuid: &uuid::Uuid,
    domain_name: &str,
    language: Option<&str>,
    dialect: Option<&str>,
    voice: Option<&str>,
    greeting: Option<&str>,
    cid_prefix: Option<&str>,
    cc_exit_keys: Option<&str>,
    time_base_score_sec: Option<i32>,
    queue_limit: Option<i32>,
    context: Option<String>,
    description: Option<String>,
) -> crate::ring_groups::AppDialplan {
    use crate::ring_groups::{
        fanout_action, fanout_escape, AppDialplan, FanoutCondition, CC_APP_UUID,
    };
    let esc = fanout_escape;
    let non_empty = cc_non_empty;
    let (lang, dial, voi) = match (non_empty(language), non_empty(dialect), non_empty(voice)) {
        (None, None, None) => ("en", "us", "callie"),
        (l, d, v) => (l.unwrap_or(""), d.unwrap_or(""), v.unwrap_or("")),
    };
    let mut conditions: Vec<FanoutCondition> = Vec::new();
    let mut xml = format!(
        "<extension name=\"{}\" continue=\"\" uuid=\"{}\">\n",
        esc(queue_name),
        dialplan_uuid,
    );
    let mut group = 0;
    if let Some(limit) = queue_limit {
        conditions.push(FanoutCondition {
            expression: format!("^(callcenter\\+)?{queue_extension}$"),
            break_attr: Some("on-false".to_owned()),
            group,
            actions: vec![fanout_action(
                "limit",
                &format!("hash inbound ${{destination_number}} {limit} !NORMAL_CIRCUIT_CONGESTION"),
            )],
        });
        xml.push_str(&format!(
            "\t<condition field=\"destination_number\" expression=\"^(callcenter\\+)?{}$\" break=\"on-false\">\n\t\t<action application=\"limit\" data=\"hash inbound ${{destination_number}} {limit} !NORMAL_CIRCUIT_CONGESTION\"/>\n\t</condition>\n",
            esc(queue_extension),
        ));
        group += 1;
    }
    conditions.push(FanoutCondition {
        expression: "^([^#]+#)(.*)$".to_owned(),
        break_attr: Some("never".to_owned()),
        group,
        actions: vec![fanout_action("set", "caller_id_name=$2")],
    });
    xml.push_str("\t<condition field=\"destination_number\" expression=\"^([^#]+#)(.*)$\" break=\"never\">\n\t\t<action application=\"set\" data=\"caller_id_name=$2\"/>\n\t</condition>\n");
    group += 1;
    let mut actions = vec![
        fanout_action("answer", ""),
        fanout_action(
            "set",
            &format!("sound_prefix=$${{sounds_dir}}/{lang}/{dial}/{voi}"),
        ),
        fanout_action("set", &format!("call_center_queue_uuid={queue_uuid}")),
    ];
    if !queue_extension.trim().is_empty() {
        actions.push(fanout_action(
            "set",
            &format!("queue_extension={queue_extension}"),
        ));
    }
    actions.push(fanout_action(
        "set",
        "cc_export_vars=${cc_export_vars},call_center_queue_uuid,sip_h_Alert-Info,sound_prefix",
    ));
    actions.push(fanout_action("set", "hangup_after_bridge=true"));
    if let Some(sec) = time_base_score_sec {
        actions.push(fanout_action("set", &format!("cc_base_score={sec}")));
    }
    if let Some(g) = non_empty(greeting) {
        actions.push(fanout_action("sleep", "1000"));
        let parts: Vec<&str> = g.splitn(2, ':').collect();
        if parts.len() == 1 {
            actions.push(fanout_action("playback", g));
        } else if ["say", "tone_stream", "phrase"].contains(&parts[0]) {
            actions.push(fanout_action(parts[0], parts[1]));
        }
    }
    if let Some(cid) = non_empty(cid_prefix) {
        actions.push(fanout_action(
            "set",
            &format!("effective_caller_id_name={cid}#${{caller_id_name}}"),
        ));
    }
    if let Some(keys) = cc_exit_keys {
        actions.push(fanout_action("set", &format!("cc_exit_keys={keys}")));
    }
    actions.push(fanout_action(
        "callcenter",
        &format!("{queue_extension}@{domain_name}"),
    ));
    conditions.push(FanoutCondition {
        expression: format!("^(callcenter\\+)?{queue_extension}$"),
        break_attr: None,
        group,
        actions,
    });
    xml.push_str(&format!(
        "\t<condition field=\"destination_number\" expression=\"^(callcenter\\+)?{}$\">\n",
        esc(queue_extension),
    ));
    xml.push_str("\t\t<action application=\"answer\" data=\"\"/>\n");
    xml.push_str(&format!(
        "\t\t<action application=\"set\" data=\"sound_prefix=$${{sounds_dir}}/{}/{}/{}\"/>\n",
        esc(lang),
        esc(dial),
        esc(voi),
    ));
    xml.push_str(&format!(
        "\t\t<action application=\"set\" data=\"call_center_queue_uuid={}\"/>\n",
        esc(queue_uuid),
    ));
    if !queue_extension.trim().is_empty() {
        xml.push_str(&format!(
            "\t\t<action application=\"set\" data=\"queue_extension={}\"/>\n",
            esc(queue_extension),
        ));
    }
    xml.push_str("\t\t<action application=\"set\" data=\"cc_export_vars=${cc_export_vars},call_center_queue_uuid,sip_h_Alert-Info,sound_prefix\"/>\n");
    xml.push_str("\t\t<action application=\"set\" data=\"hangup_after_bridge=true\"/>\n");
    if let Some(sec) = time_base_score_sec {
        xml.push_str(&format!(
            "\t\t<action application=\"set\" data=\"cc_base_score={sec}\"/>\n"
        ));
    }
    if let Some(g) = non_empty(greeting) {
        xml.push_str("\t\t<action application=\"sleep\" data=\"1000\"/>\n");
        let parts: Vec<&str> = g.splitn(2, ':').collect();
        if parts.len() == 1 {
            xml.push_str(&format!(
                "\t\t<action application=\"playback\" data=\"{}\"/>\n",
                esc(g)
            ));
        } else if ["say", "tone_stream", "phrase"].contains(&parts[0]) {
            xml.push_str(&format!(
                "\t\t<action application=\"{}\" data=\"{}\"/>\n",
                esc(parts[0]),
                esc(parts[1]),
            ));
        }
    }
    if let Some(cid) = non_empty(cid_prefix) {
        xml.push_str(&format!(
            "\t\t<action application=\"set\" data=\"effective_caller_id_name={}#${{caller_id_name}}\"/>\n",
            esc(cid),
        ));
    }
    if let Some(keys) = cc_exit_keys {
        xml.push_str(&format!(
            "\t\t<action application=\"set\" data=\"cc_exit_keys={}\"/>\n",
            esc(keys),
        ));
    }
    xml.push_str(&format!(
        "\t\t<action application=\"callcenter\" data=\"{}@{}\"/>\n\t</condition>\n</extension>\n",
        esc(queue_extension),
        esc(domain_name),
    ));
    AppDialplan {
        name: queue_name.to_owned(),
        number: queue_extension.to_owned(),
        context,
        enabled: true,
        description,
        app_uuid: CC_APP_UUID,
        order: 230,
        xml,
        conditions,
    }
}

#[tracing::instrument(skip(payload))]
async fn create_queue(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    Json(payload): Json<QueueCreate>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_add") {
        return (s, j).into_response();
    }
    if payload.queue_name.trim().is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "queue_name required"})),
        )
            .into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let id = crate::routing_db::new_uuid();
    let now = crate::routing_db::now();
    // PHP mints the dialplan row alongside the queue (only meaningful
    // with an extension; extension-less queues keep no linked row).
    let ext = payload
        .queue_extension
        .clone()
        .filter(|s| !s.trim().is_empty());
    let supplied_dp = match crate::ring_groups::resolve_supplied_dialplan(
        db,
        Some(domain),
        payload.dialplan_uuid.as_deref(),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let dp_id = ext
        .as_ref()
        .map(|_| supplied_dp.unwrap_or_else(crate::ring_groups::new_dialplan_id));
    let am = call_centers::ActiveModel {
        call_center_queue_uuid: Set(id.clone()),
        domain_id: Set(domain),
        queue_name: Set(payload.queue_name.trim().to_owned()),
        queue_extension: Set(payload.queue_extension.clone()),
        queue_strategy: Set(payload.queue_strategy.clone()),
        queue_enabled: Set(true),
        dialplan_uuid: Set(dp_id.map(|u| u.to_string())),
        greeting: Set(payload.greeting.clone()),
        moh_sound: Set(payload.moh_sound.clone()),
        record_template: Set(match payload.queue_record_enabled {
            Some(false) => None,
            _ => payload.record_template.clone(),
        }),
        language: Set(payload.language.clone()),
        dialect: Set(payload.dialect.clone()),
        voice: Set(payload.voice.clone()),
        queue_limit: Set(payload.queue_limit),
        time_base_score: Set(payload.time_base_score.clone()),
        time_base_score_sec: Set(payload.time_base_score_sec),
        max_wait_time: Set(payload.max_wait_time),
        max_wait_time_with_no_agent: Set(payload.max_wait_time_with_no_agent),
        max_wait_time_with_no_agent_time_reached: Set(
            payload.max_wait_time_with_no_agent_time_reached
        ),
        tier_rules_apply: Set(payload.tier_rules_apply),
        tier_rule_wait_second: Set(payload.tier_rule_wait_second),
        tier_rule_no_agent_no_wait: Set(payload.tier_rule_no_agent_no_wait),
        timeout_action: Set(payload.timeout_action.clone()),
        discard_abandoned_after: Set(payload.discard_abandoned_after),
        abandoned_resume_allowed: Set(payload.abandoned_resume_allowed),
        tier_rule_wait_multiply_level: Set(payload.tier_rule_wait_multiply_level),
        cid_prefix: Set(payload.cid_prefix.clone()),
        outbound_caller_id_name: Set(payload.outbound_caller_id_name.clone()),
        outbound_caller_id_number: Set(payload.outbound_caller_id_number.clone()),
        announce_position: Set(payload.announce_position),
        announce_sound: Set(payload.announce_sound.clone()),
        announce_frequency: Set(payload.announce_frequency),
        cc_exit_keys: Set(payload.cc_exit_keys.clone()),
        email_address: Set(payload.email_address.clone()),
        context: Set(payload.context.clone()),
        queue_description: Set(payload.queue_description.clone()),
        created_at: Set(now),
        updated_at: Set(now),
    };
    if am.insert(db).await.is_err() {
        tracing::error!("queue insert failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"detail": "insert failed"})),
        )
            .into_response();
    }
    match call_centers::Entity::find_by_id(id)
        .filter(call_centers::Column::DomainId.eq(domain))
        .one(db)
        .await
        .unwrap_or(None)
    {
        Some(r) => {
            // Linked dialplan fan-out (PHP parity) before the Task 5
            // callcenter.conf propagate.
            if let (Some(dp), Some(qext)) = (dp_id, ext) {
                let domain_name = crate::ring_groups::resolve_domain_name(
                    db,
                    domain,
                    &crate::routing_db::tenant_display_name(&claims),
                )
                .await;
                let spec = cc_spec(
                    &r.queue_name,
                    qext.trim(),
                    &r.call_center_queue_uuid,
                    &dp,
                    &domain_name,
                    r.language.as_deref(),
                    r.dialect.as_deref(),
                    r.voice.as_deref(),
                    r.greeting.as_deref(),
                    r.cid_prefix.as_deref(),
                    r.cc_exit_keys.as_deref(),
                    r.time_base_score_sec,
                    r.queue_limit,
                    r.context.clone(),
                    r.queue_description.clone(),
                );
                if let Err(e) =
                    crate::ring_groups::sync_app_dialplan(db, Some(domain), dp, &spec).await
                {
                    tracing::error!(error = %e, "queue insert failed");
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"detail": e})),
                    )
                        .into_response();
                }
            }
            propagate_cc(Some(&fs_queue_name(db, domain, &r.queue_name).await));
            (StatusCode::CREATED, Json(ser_queue(&r))).into_response()
        }
        None => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"detail": "insert failed"})),
        )
            .into_response(),
    }
}

async fn list_queues(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Query(pq): axum::extract::Query<crate::PageQuery>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_view") {
        return (s, j).into_response();
    }
    let (per_page, _) = pq.normalized();
    let page = pq.page.max(1);
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let show_all = crate::tenant::wants_all(&claims, pq.show.as_deref(), "call_center_all");
    let txn = match crate::routing_db::tenant_txn(db, &claims).await {
        Ok(t) => t,
        Err(_) => {
            return (
                crate::paged_headers("/api/v1/call_centers", page, per_page, 0),
                Json(crate::paged_body(
                    Vec::<serde_json::Value>::new(),
                    0,
                    page,
                    per_page,
                )),
            )
                .into_response();
        }
    };
    if show_all {
        crate::routing_db::set_tenant_all(&txn).await;
    }
    let mut sel = call_centers::Entity::find();
    if !show_all {
        sel = sel.filter(call_centers::Column::DomainId.eq(domain));
    }
    let paginator = sel.paginate(&txn, per_page);
    let total = paginator.num_items().await.unwrap_or(0);
    let rows = paginator
        .fetch_page(page.saturating_sub(1))
        .await
        .unwrap_or_default();
    let data: Vec<serde_json::Value> = rows.iter().map(ser_queue).collect();
    (
        crate::paged_headers("/api/v1/call_centers", page, per_page, total),
        Json(crate::paged_body(data, total, page, per_page)),
    )
        .into_response()
}

async fn get_queue(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    match queue_or_404(db, domain, &id).await {
        Some(r) => (StatusCode::OK, Json(ser_queue(&r))).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Call center not found"})),
        )
            .into_response(),
    }
}

#[tracing::instrument(skip(payload), fields(id = %id))]
async fn patch_queue(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(payload): Json<serde_json::Value>,
) -> impl IntoResponse {
    let payload = crate::alias::normalize(payload);
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let Some(r) = queue_or_404(db, domain, &id).await else {
        tracing::warn!("queue not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Call center not found"})),
        )
            .into_response();
    };
    let mut am: call_centers::ActiveModel = r.into();
    macro_rules! set_str {
        ($f:ident) => {
            if payload.get(stringify!($f)).is_some() {
                am.$f = Set(payload
                    .get(stringify!($f))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned));
            }
        };
    }
    macro_rules! set_int {
        ($f:ident) => {
            if payload.get(stringify!($f)).is_some() {
                am.$f = Set(payload
                    .get(stringify!($f))
                    .and_then(|v| v.as_i64())
                    .map(|v| v as i32));
            }
        };
    }
    macro_rules! set_bool {
        ($f:ident) => {
            if payload.get(stringify!($f)).is_some() {
                am.$f = Set(payload.get(stringify!($f)).and_then(|v| v.as_bool()));
            }
        };
    }
    if let Some(v) = payload.get("queue_name").and_then(|v| v.as_str()) {
        am.queue_name = Set(v.to_owned());
    }
    if let Some(v) = payload.get("queue_extension").and_then(|v| v.as_str()) {
        am.queue_extension = Set(Some(v.to_owned()));
    }
    if let Some(v) = payload.get("queue_strategy").and_then(|v| v.as_str()) {
        am.queue_strategy = Set(v.to_owned());
    }
    if payload.get("queue_enabled").is_some() {
        am.queue_enabled = Set(payload
            .get("queue_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true));
    }
    if payload.get("dialplan_uuid").is_some() {
        if let Some(raw) = payload.get("dialplan_uuid").and_then(|v| v.as_str()) {
            match crate::ring_groups::resolve_supplied_dialplan(db, Some(domain), Some(raw)).await {
                Ok(Some(id)) => am.dialplan_uuid = Set(Some(id.to_string())),
                Ok(None) => am.dialplan_uuid = Set(None),
                Err(e) => return e.into_response(),
            }
        } else {
            am.dialplan_uuid = Set(None);
        }
    }
    set_str!(greeting);
    set_str!(moh_sound);
    if payload
        .get("queue_record_enabled")
        .and_then(|v| v.as_bool())
        == Some(false)
    {
        am.record_template = Set(None);
    } else {
        set_str!(record_template);
    }
    set_str!(language);
    set_str!(dialect);
    set_str!(voice);
    set_int!(queue_limit);
    set_str!(time_base_score);
    set_int!(time_base_score_sec);
    set_int!(max_wait_time);
    set_int!(max_wait_time_with_no_agent);
    set_int!(max_wait_time_with_no_agent_time_reached);
    set_bool!(tier_rules_apply);
    set_int!(tier_rule_wait_second);
    set_bool!(tier_rule_no_agent_no_wait);
    set_str!(timeout_action);
    set_int!(discard_abandoned_after);
    set_bool!(abandoned_resume_allowed);
    set_bool!(tier_rule_wait_multiply_level);
    set_str!(cid_prefix);
    set_str!(outbound_caller_id_name);
    set_str!(outbound_caller_id_number);
    set_bool!(announce_position);
    set_str!(announce_sound);
    set_int!(announce_frequency);
    set_str!(cc_exit_keys);
    set_str!(email_address);
    set_str!(context);
    set_str!(queue_description);
    am.updated_at = Set(crate::routing_db::now());
    match am.update(db).await {
        Ok(r) => {
            // Linked dialplan fan-out: re-point on extension change, drop
            // the row when the extension is cleared (PHP parity).
            let qext = r.queue_extension.clone().filter(|s| !s.trim().is_empty());
            match qext {
                Some(qext) => {
                    let dp = crate::ring_groups::parse_dialplan_id(r.dialplan_uuid.as_deref())
                        .unwrap_or_else(crate::ring_groups::new_dialplan_id);
                    let domain_name = crate::ring_groups::resolve_domain_name(
                        db,
                        domain,
                        &crate::routing_db::tenant_display_name(&claims),
                    )
                    .await;
                    let spec = cc_spec(
                        &r.queue_name,
                        qext.trim(),
                        &r.call_center_queue_uuid,
                        &dp,
                        &domain_name,
                        r.language.as_deref(),
                        r.dialect.as_deref(),
                        r.voice.as_deref(),
                        r.greeting.as_deref(),
                        r.cid_prefix.as_deref(),
                        r.cc_exit_keys.as_deref(),
                        r.time_base_score_sec,
                        r.queue_limit,
                        r.context.clone(),
                        r.queue_description.clone(),
                    );
                    if let Err(e) =
                        crate::ring_groups::sync_app_dialplan(db, Some(domain), dp, &spec).await
                    {
                        tracing::error!(error = %e, "queue update failed");
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({"detail": e})),
                        )
                            .into_response();
                    }
                    if r.dialplan_uuid.as_deref() != Some(dp.to_string().as_str()) {
                        use sea_orm::{ActiveModelTrait, EntityTrait};
                        if let Ok(Some(row)) =
                            call_centers::Entity::find_by_id(r.call_center_queue_uuid.clone())
                                .one(db)
                                .await
                        {
                            let mut fix: call_centers::ActiveModel = row.into();
                            fix.dialplan_uuid = Set(Some(dp.to_string()));
                            let _ = fix.update(db).await;
                        }
                    }
                    propagate_cc(Some(&fs_queue_name(db, domain, &r.queue_name).await));
                    (StatusCode::OK, Json(ser_queue(&r))).into_response()
                }
                None => {
                    if let Some(dp) =
                        crate::ring_groups::parse_dialplan_id(r.dialplan_uuid.as_deref())
                    {
                        crate::ring_groups::delete_app_dialplan(db, Some(domain), dp).await;
                        use sea_orm::{ActiveModelTrait, EntityTrait};
                        if let Ok(Some(row)) =
                            call_centers::Entity::find_by_id(r.call_center_queue_uuid.clone())
                                .one(db)
                                .await
                        {
                            let mut fix: call_centers::ActiveModel = row.into();
                            fix.dialplan_uuid = Set(None);
                            let _ = fix.update(db).await;
                        }
                    }
                    propagate_cc(Some(&fs_queue_name(db, domain, &r.queue_name).await));
                    (StatusCode::OK, Json(ser_queue(&r))).into_response()
                }
            }
        }
        Err(e) => {
            tracing::error!(error = %e, "queue update failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("update failed: {e}")})),
            )
                .into_response()
        }
    }
}

#[tracing::instrument(fields(id = %id))]
async fn delete_queue(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    for a in call_center_agents::Entity::find()
        .filter(call_center_agents::Column::QueueId.eq(id.clone()))
        .filter(call_center_agents::Column::DomainId.eq(domain))
        .all(db)
        .await
        .unwrap_or_default()
    {
        let aam: call_center_agents::ActiveModel = a.into();
        let _ = aam.delete(db).await;
    }
    for t in call_center_tiers::Entity::find()
        .filter(call_center_tiers::Column::QueueId.eq(id.clone()))
        .filter(call_center_tiers::Column::DomainId.eq(domain))
        .all(db)
        .await
        .unwrap_or_default()
    {
        let tam: call_center_tiers::ActiveModel = t.into();
        let _ = tam.delete(db).await;
    }
    let Some(r) = queue_or_404(db, domain, &id).await else {
        tracing::warn!("queue not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Call center not found"})),
        )
            .into_response();
    };
    let qname = r.queue_name.clone();
    let dp_link = crate::ring_groups::parse_dialplan_id(r.dialplan_uuid.as_deref());
    let am: call_centers::ActiveModel = r.into();
    let fs_name = fs_queue_name(db, domain, &qname).await;
    match am.delete(db).await {
        Ok(_) => {
            if let Some(dp) = dp_link {
                crate::ring_groups::delete_app_dialplan(db, Some(domain), dp).await;
            } else {
                crate::fs_xml::invalidate_cache();
            }
            propagate_cc(Some(&fs_name));
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "queue delete failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("delete failed: {e}")})),
            )
                .into_response()
        }
    }
}

// ---- agents (nested under queue; legacy top-level POST kept) ----
async fn insert_agent(
    db: &sea_orm::DatabaseConnection,
    domain: uuid::Uuid,
    queue_id: &str,
    payload: &AgentCreate,
) -> Result<call_center_agents::Model, String> {
    if payload.agent_name.trim().is_empty() || payload.agent_contact.trim().is_empty() {
        return Err("agent_name/agent_contact required".to_owned());
    }
    if queue_or_404(db, domain, queue_id).await.is_none() {
        return Err("NOT_FOUND".to_owned());
    }
    let id = crate::routing_db::new_uuid();
    let am = call_center_agents::ActiveModel {
        call_center_agent_uuid: Set(id),
        domain_id: Set(domain),
        queue_id: Set(queue_id.to_owned()),
        user_uuid: Set(payload.user_uuid.clone()),
        agent_name: Set(payload.agent_name.clone()),
        agent_type: Set(payload.agent_type.clone()),
        agent_call_timeout: Set(payload.agent_call_timeout),
        agent_id: Set(payload.agent_id.clone()),
        agent_password: Set(payload.agent_password.clone()),
        agent_contact: Set(payload.agent_contact.clone()),
        agent_status: Set("available".to_owned()),
        agent_logout: Set(payload.agent_logout.clone()),
        agent_max_no_answer: Set(payload.agent_max_no_answer),
        agent_wrap_up_time: Set(payload.agent_wrap_up_time),
        agent_reject_delay_time: Set(payload.agent_reject_delay_time),
        agent_busy_delay_time: Set(payload.agent_busy_delay_time),
        agent_no_answer_delay_time: Set(payload.agent_no_answer_delay_time),
        agent_record: Set(payload.agent_record),
    };
    am.insert(db)
        .await
        .map_err(|e| format!("insert failed: {e}"))
}

#[tracing::instrument(skip(payload))]
async fn create_agent_legacy(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    Json(payload): Json<AgentCreate>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_add") {
        return (s, j).into_response();
    }
    let Some(qid) = payload.queue_id.clone() else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "queue_id required"})),
        )
            .into_response();
    };
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    match insert_agent(db, domain, &qid, &payload).await {
        Ok(r) => {
            propagate_cc(fs_queue_name_by_id(db, domain, &qid).await.as_deref());
            (
                StatusCode::CREATED,
                Json(serde_json::json!({
                    "call_center_agent_uuid": r.call_center_agent_uuid,
                    "agent_name": r.agent_name,
                    "agent_contact": r.agent_contact,
                })),
            )
                .into_response()
        }
        Err(e) if e == "NOT_FOUND" => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "queue not found"})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": e})),
        )
            .into_response(),
    }
}

async fn list_agents(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(qid): axum::extract::Path<String>,
    axum::extract::Query(pq): axum::extract::Query<crate::PageQuery>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    if queue_or_404(db, domain, &qid).await.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Call center not found"})),
        )
            .into_response();
    }
    let (per_page, _) = pq.normalized();
    let page = pq.page.max(1);
    let paginator = call_center_agents::Entity::find()
        .filter(call_center_agents::Column::QueueId.eq(qid.clone()))
        .filter(call_center_agents::Column::DomainId.eq(domain))
        .paginate(db, per_page);
    let total = paginator.num_items().await.unwrap_or(0);
    let rows = paginator
        .fetch_page(page.saturating_sub(1))
        .await
        .unwrap_or_default();
    let data: Vec<serde_json::Value> = rows.iter().map(ser_agent).collect();
    (
        crate::paged_headers(
            &format!("/api/v1/call_centers/{qid}/agents"),
            page,
            per_page,
            total,
        ),
        Json(crate::paged_body(data, total, page, per_page)),
    )
        .into_response()
}

#[tracing::instrument(skip(payload), fields(qid = %qid))]
async fn create_agent_nested(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(qid): axum::extract::Path<String>,
    Json(payload): Json<AgentCreate>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    match insert_agent(db, domain, &qid, &payload).await {
        Ok(r) => {
            propagate_cc(fs_queue_name_by_id(db, domain, &qid).await.as_deref());
            (StatusCode::CREATED, Json(ser_agent(&r))).into_response()
        }
        Err(e) if e == "NOT_FOUND" => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Call center not found"})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": e})),
        )
            .into_response(),
    }
}

async fn agent_or_404(
    db: &sea_orm::DatabaseConnection,
    domain: uuid::Uuid,
    qid: &str,
    aid: &str,
) -> Option<call_center_agents::Model> {
    call_center_agents::Entity::find_by_id(aid.to_owned())
        .filter(call_center_agents::Column::QueueId.eq(qid.to_owned()))
        .filter(call_center_agents::Column::DomainId.eq(domain))
        .one(db)
        .await
        .unwrap_or(None)
}

#[tracing::instrument(skip(payload), fields(aid = %aid))]
async fn patch_agent(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path((qid, aid)): axum::extract::Path<(String, String)>,
    Json(payload): Json<serde_json::Value>,
) -> impl IntoResponse {
    let payload = crate::alias::normalize(payload);
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let Some(r) = agent_or_404(db, domain, &qid, &aid).await else {
        tracing::warn!("agent not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Agent not found"})),
        )
            .into_response();
    };
    let mut am: call_center_agents::ActiveModel = r.into();
    if let Some(v) = payload.get("agent_contact").and_then(|v| v.as_str()) {
        am.agent_contact = Set(v.to_owned());
    }
    if let Some(v) = payload.get("agent_status").and_then(|v| v.as_str()) {
        am.agent_status = Set(v.to_owned());
    }
    if let Some(v) = payload.get("agent_name").and_then(|v| v.as_str()) {
        am.agent_name = Set(v.to_owned());
    }
    let fs_name = fs_queue_name_by_id(db, domain, &qid).await;
    match am.update(db).await {
        Ok(r) => {
            propagate_cc(fs_name.as_deref());
            (StatusCode::OK, Json(ser_agent(&r))).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "agent update failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("update failed: {e}")})),
            )
                .into_response()
        }
    }
}

#[tracing::instrument(fields(aid = %aid))]
async fn delete_agent(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path((qid, aid)): axum::extract::Path<(String, String)>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let Some(r) = agent_or_404(db, domain, &qid, &aid).await else {
        tracing::warn!("agent not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Agent not found"})),
        )
            .into_response();
    };
    let am: call_center_agents::ActiveModel = r.into();
    let fs_name = fs_queue_name_by_id(db, domain, &qid).await;
    match am.delete(db).await {
        Ok(_) => {
            propagate_cc(fs_name.as_deref());
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "agent delete failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("delete failed: {e}")})),
            )
                .into_response()
        }
    }
}

// ---- tiers ----
async fn list_tiers(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(qid): axum::extract::Path<String>,
    axum::extract::Query(pq): axum::extract::Query<crate::PageQuery>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    if queue_or_404(db, domain, &qid).await.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Call center not found"})),
        )
            .into_response();
    }
    let (per_page, _) = pq.normalized();
    let page = pq.page.max(1);
    let paginator = call_center_tiers::Entity::find()
        .filter(call_center_tiers::Column::QueueId.eq(qid.clone()))
        .filter(call_center_tiers::Column::DomainId.eq(domain))
        .paginate(db, per_page);
    let total = paginator.num_items().await.unwrap_or(0);
    let rows = paginator
        .fetch_page(page.saturating_sub(1))
        .await
        .unwrap_or_default();
    let data: Vec<serde_json::Value> = rows.iter().map(ser_tier).collect();
    (
        crate::paged_headers(
            &format!("/api/v1/call_centers/{qid}/tiers"),
            page,
            per_page,
            total,
        ),
        Json(crate::paged_body(data, total, page, per_page)),
    )
        .into_response()
}

#[tracing::instrument(skip(payload), fields(qid = %qid))]
async fn create_tier(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(qid): axum::extract::Path<String>,
    Json(payload): Json<TierCreate>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    if queue_or_404(db, domain, &qid).await.is_none() {
        tracing::warn!("tier not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Call center not found"})),
        )
            .into_response();
    }
    if payload.agent_name.trim().is_empty() {
        tracing::warn!("tier create rejected: agent_name required");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "agent_name required"})),
        )
            .into_response();
    }
    let id = crate::routing_db::new_uuid();
    let am = call_center_tiers::ActiveModel {
        call_center_queue_uuid: Set(payload
            .call_center_queue_uuid
            .clone()
            .or_else(|| Some(qid.clone()))),
        call_center_agent_uuid: Set(payload.call_center_agent_uuid.clone()),
        queue_name: Set(payload.queue_name.clone()),
        call_center_tier_uuid: Set(id.clone()),
        domain_id: Set(domain),
        queue_id: Set(qid.clone()),
        agent_name: Set(payload.agent_name.clone()),
        tier_level: Set(payload.tier_level),
        tier_position: Set(payload.tier_position),
    };
    match am.insert(db).await {
        Ok(_) => {
            propagate_cc(fs_queue_name_by_id(db, domain, &qid).await.as_deref());
            (
                StatusCode::CREATED,
                Json(serde_json::json!({
                    "call_center_tier_uuid": id,
                    "queue_id": qid,
                    "agent_name": payload.agent_name,
                    "tier_level": payload.tier_level,
                })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "tier insert failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("insert failed: {e}")})),
            )
                .into_response()
        }
    }
}

async fn tier_or_404(
    db: &sea_orm::DatabaseConnection,
    domain: uuid::Uuid,
    qid: &str,
    tid: &str,
) -> Option<call_center_tiers::Model> {
    call_center_tiers::Entity::find_by_id(tid.to_owned())
        .filter(call_center_tiers::Column::QueueId.eq(qid.to_owned()))
        .filter(call_center_tiers::Column::DomainId.eq(domain))
        .one(db)
        .await
        .unwrap_or(None)
}

#[tracing::instrument(skip(payload), fields(tid = %tid))]
async fn patch_tier(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path((qid, tid)): axum::extract::Path<(String, String)>,
    Json(payload): Json<serde_json::Value>,
) -> impl IntoResponse {
    let payload = crate::alias::normalize(payload);
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let Some(r) = tier_or_404(db, domain, &qid, &tid).await else {
        tracing::warn!("tier not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Tier not found"})),
        )
            .into_response();
    };
    let qid_of_tier = r.queue_id.clone();
    let mut am: call_center_tiers::ActiveModel = r.into();
    if let Some(v) = payload.get("tier_level").and_then(|v| v.as_i64()) {
        am.tier_level = Set(v as i32);
    }
    if let Some(v) = payload.get("tier_position").and_then(|v| v.as_i64()) {
        am.tier_position = Set(v as i32);
    }
    if let Some(v) = payload.get("agent_name").and_then(|v| v.as_str()) {
        am.agent_name = Set(v.to_owned());
    }
    let fs_name = fs_queue_name_by_id(db, domain, &qid_of_tier).await;
    match am.update(db).await {
        Ok(r) => {
            propagate_cc(fs_name.as_deref());
            (StatusCode::OK, Json(ser_tier(&r))).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "tier update failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("update failed: {e}")})),
            )
                .into_response()
        }
    }
}

#[tracing::instrument(fields(tid = %tid))]
async fn delete_tier(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path((qid, tid)): axum::extract::Path<(String, String)>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let Some(r) = tier_or_404(db, domain, &qid, &tid).await else {
        tracing::warn!("tier not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "Tier not found"})),
        )
            .into_response();
    };
    let qid_of_tier = r.queue_id.clone();
    let am: call_center_tiers::ActiveModel = r.into();
    let fs_name = fs_queue_name_by_id(db, domain, &qid_of_tier).await;
    match am.delete(db).await {
        Ok(_) => {
            propagate_cc(fs_name.as_deref());
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "tier delete failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("delete failed: {e}")})),
            )
                .into_response()
        }
    }
}

#[tracing::instrument(skip(payload), fields(qid = %qid))]
async fn join_queue(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(qid): axum::extract::Path<String>,
    Json(payload): Json<JoinReq>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_add") {
        return (s, j).into_response();
    }
    let requested_name = payload.agent_name.trim();
    if !esl_safe_token(requested_name) {
        tracing::warn!("join rejected: invalid agent_name");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "invalid agent_name"})),
        )
            .into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let Some(queue) = queue_or_404(db, domain, &qid).await else {
        tracing::warn!("join queue not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "queue not found"})),
        )
            .into_response();
    };
    let agent = call_center_agents::Entity::find()
        .filter(call_center_agents::Column::QueueId.eq(qid.clone()))
        .filter(call_center_agents::Column::DomainId.eq(domain))
        .filter(call_center_agents::Column::AgentName.eq(requested_name.to_owned()))
        .one(db)
        .await
        .unwrap_or(None);
    let Some(agent) = agent else {
        tracing::warn!("join queue not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "agent not found"})),
        )
            .into_response();
    };
    let domain_label = fs_domain_label(db, domain).await;
    let queue_token = queue.queue_name.replace(' ', "_");
    let agent_type = agent
        .agent_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("callback");
    if !esl_safe_token(&domain_label)
        || !esl_safe_token(&queue_token)
        || !esl_safe_token(&agent.agent_name)
        || !esl_safe_token(agent_type)
    {
        tracing::warn!("join rejected: unsafe call center identifier");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "invalid call center identifier"})),
        )
            .into_response();
    }
    let queue_fs = format!("{queue_token}@{domain_label}");
    let agent_fs = format!("{}@{domain_label}", agent.agent_name);
    let cmd = format!("callcenter_config agent add {queue_fs} {agent_fs} {agent_type}");
    // Live switch first; mock transport only when FreeSWITCH is unreachable.
    let esl = pbx_fs::esl::RealEs::from_env();
    if esl.try_api(&cmd).is_none() {
        let _reply = pbx_fs::esl::MockEsClient.api(&cmd);
        let _chan = pbx_fs::esl::mock_originate(&agent.agent_name, &qid);
    }
    let agent_name = agent.agent_name.clone();
    let mut aam: call_center_agents::ActiveModel = agent.into();
    aam.agent_status = Set("available".to_owned());
    if let Err(e) = aam.update(db).await {
        tracing::warn!(error = %e, "join: agent status update failed");
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "joined",
            "queue_id": qid,
            "agent_name": agent_name,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct LeaveReq {
    #[serde(default)]
    agent_name: Option<String>,
}

#[tracing::instrument(skip(payload), fields(qid = %qid))]
async fn leave_queue(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(qid): axum::extract::Path<String>,
    Json(payload): Json<LeaveReq>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_add") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let Some(queue) = queue_or_404(db, domain, &qid).await else {
        tracing::warn!("leave queue not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "queue not found"})),
        )
            .into_response();
    };
    let requested = payload
        .agent_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let agent = match requested {
        Some(name) => {
            if !esl_safe_token(name) {
                tracing::warn!("leave rejected: invalid agent_name");
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(serde_json::json!({"detail": "invalid agent_name"})),
                )
                    .into_response();
            }
            call_center_agents::Entity::find()
                .filter(call_center_agents::Column::QueueId.eq(qid.clone()))
                .filter(call_center_agents::Column::DomainId.eq(domain))
                .filter(call_center_agents::Column::AgentName.eq(name.to_owned()))
                .one(db)
                .await
                .unwrap_or(None)
        }
        None => {
            // Legacy body `{}`: unambiguous when the queue has one agent.
            let mut all = call_center_agents::Entity::find()
                .filter(call_center_agents::Column::QueueId.eq(qid.clone()))
                .filter(call_center_agents::Column::DomainId.eq(domain))
                .all(db)
                .await
                .unwrap_or_default();
            if all.len() == 1 {
                Some(all.remove(0))
            } else {
                None
            }
        }
    };
    let Some(agent) = agent else {
        tracing::warn!("leave queue agent not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "agent not found"})),
        )
            .into_response();
    };
    let domain_label = fs_domain_label(db, domain).await;
    let queue_token = queue.queue_name.replace(' ', "_");
    if !esl_safe_token(&domain_label)
        || !esl_safe_token(&queue_token)
        || !esl_safe_token(&agent.agent_name)
    {
        tracing::warn!("leave rejected: unsafe call center identifier");
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "invalid call center identifier"})),
        )
            .into_response();
    }
    let queue_fs = format!("{queue_token}@{domain_label}");
    let agent_fs = format!("{}@{domain_label}", agent.agent_name);
    let cmd = format!("callcenter_config agent del {queue_fs} {agent_fs}");
    let esl = pbx_fs::esl::RealEs::from_env();
    if esl.try_api(&cmd).is_none() {
        let _reply = pbx_fs::esl::MockEsClient.api(&cmd);
    }
    let agent_name = agent.agent_name.clone();
    let mut aam: call_center_agents::ActiveModel = agent.into();
    aam.agent_status = Set("logged_out".to_owned());
    if let Err(e) = aam.update(db).await {
        tracing::warn!(error = %e, "leave: agent status update failed");
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "left",
            "queue_id": qid,
            "agent_name": agent_name,
        })),
    )
        .into_response()
}

// ---- call_center_active live view (parity: fusionpbx/app/call_center_active/) ----
// Live queue snapshot: DB queues/agents for this tenant enriched with an ESL
// `callcenter_config` poll. `source` is `esl` when the switch answered over
// TCP 8021, `db` when the shared EsClient fell back to the mock transport.
async fn call_center_active(
    Extension(claims): Extension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "call_center_active_view") {
        return (s, j).into_response();
    }
    let db = crate::routing_db::conn().await;
    let domain = crate::routing_db::domain(&claims);
    let queues = call_centers::Entity::find()
        .filter(call_centers::Column::DomainId.eq(domain))
        .all(db)
        .await
        .unwrap_or_default();
    let agents = call_center_agents::Entity::find()
        .filter(call_center_agents::Column::DomainId.eq(domain))
        .all(db)
        .await
        .unwrap_or_default();
    let esl = pbx_fs::esl::RealEs::from_env();
    let probe = esl.api("callcenter_config queue list");
    let source = if probe.contains("mock-fallback") {
        "db"
    } else {
        "esl"
    };
    let data: Vec<serde_json::Value> = queues
        .iter()
        .map(|q| {
            let q_agents: Vec<serde_json::Value> = agents
                .iter()
                .filter(|a| a.queue_id == q.call_center_queue_uuid)
                .map(|a| {
                    serde_json::json!({
                        "agent_name": a.agent_name,
                        "agent_contact": a.agent_contact,
                        "agent_status": a.agent_status,
                    })
                })
                .collect();
            serde_json::json!({
                "queue_uuid": q.call_center_queue_uuid,
                "queue_name": q.queue_name,
                "queue_extension": q.queue_extension,
                "queue_strategy": q.queue_strategy,
                "queue_enabled": true,
                "agent_count": q_agents.len(),
                "agents": q_agents,
            })
        })
        .collect();
    let total = data.len() as u64;
    (
        StatusCode::OK,
        Json(serde_json::json!({"data": data, "total": total, "source": source})),
    )
        .into_response()
}

pub fn call_centers_router() -> Router {
    Router::new()
        .route("/api/v1/call_centers", post(create_queue).get(list_queues))
        .route("/api/v1/call_centers/", post(create_queue).get(list_queues))
        .route(
            "/api/v1/call_centers/{id}",
            axum::routing::get(get_queue)
                .patch(patch_queue)
                .delete(delete_queue),
        )
        .route("/api/v1/call_centers/agents", post(create_agent_legacy))
        .route("/api/v1/call_centers/agents/", post(create_agent_legacy))
        .route(
            "/api/v1/call_centers/{id}/agents",
            axum::routing::get(list_agents).post(create_agent_nested),
        )
        .route(
            "/api/v1/call_centers/{id}/agents/{aid}",
            axum::routing::patch(patch_agent).delete(delete_agent),
        )
        .route(
            "/api/v1/call_centers/{id}/tiers",
            axum::routing::get(list_tiers).post(create_tier),
        )
        .route(
            "/api/v1/call_centers/{id}/tiers/{tid}",
            axum::routing::patch(patch_tier).delete(delete_tier),
        )
        .route("/api/v1/call_centers/{id}/join", post(join_queue))
        .route("/api/v1/call_centers/{id}/leave", post(leave_queue))
        .route(
            "/api/v1/call_center_active",
            axum::routing::get(call_center_active),
        )
        // Singular alias: plugin manifest route is `/call_center`
        // (ground truth `plugins/call_center/manifest.toml`); core wins
        // per `app/main.py` skip list, so the alias reuses core handlers.
        .route("/api/v1/call_center", post(create_queue).get(list_queues))
        .route("/api/v1/call_center/", post(create_queue).get(list_queues))
        .layer(axum::middleware::from_fn(crate::require_tenant))
}

#[cfg(test)]
mod tests {
    use super::ser_agent;

    fn test_agent() -> pbx_db::entities::call_center_agents::Model {
        pbx_db::entities::call_center_agents::Model {
            call_center_agent_uuid: uuid::Uuid::now_v7().to_string(),
            domain_id: uuid::Uuid::now_v7(),
            queue_id: uuid::Uuid::now_v7().to_string(),
            user_uuid: None,
            agent_name: "alice".to_owned(),
            agent_type: None,
            agent_call_timeout: None,
            agent_id: None,
            agent_password: Some("agent-s3cret".to_owned()),
            agent_contact: "1001".to_owned(),
            agent_status: "available".to_owned(),
            agent_logout: None,
            agent_max_no_answer: None,
            agent_wrap_up_time: None,
            agent_reject_delay_time: None,
            agent_busy_delay_time: None,
            agent_no_answer_delay_time: None,
            agent_record: None,
        }
    }

    #[test]
    fn ser_agent_masks_password_on_read_paths() {
        // Regression: list/get/create/patch must never emit cleartext.
        let v = ser_agent(&test_agent());
        assert_eq!(
            v.get("agent_password").and_then(|p| p.as_str()),
            Some("***"),
            "read path must mask agent_password: {v}"
        );
    }

    #[test]
    fn ser_agent_omits_empty_password() {
        // Empty/None secrets stay null/absent — never the mask placeholder.
        for secret in [Some(String::new()), None] {
            let mut m = test_agent();
            m.agent_password = secret;
            let v = ser_agent(&m);
            let pw = v.get("agent_password").and_then(|p| p.as_str());
            assert!(
                pw != Some("***") && pw != Some("agent-s3cret"),
                "empty secret must not emit a value: {v}"
            );
        }
    }
}
