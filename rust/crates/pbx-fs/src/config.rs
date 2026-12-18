//! Configuration builders: gateway / vars / callcenter / IVR /
//! conference / local_stream XML.
//!
//! Ground truth is PHP `fusionpbx/resources/switch.php` (file writers:
//! `save_gateway_xml`, `save_var_xml`, `save_call_center_xml`) plus the Lua
//! `xml_handler` scripts (`ivr.conf.lua`, `conference.conf.lua`,
//! `local_stream.conf.lua`, `sofia.conf.lua`) for the served-document shape.
//! Pure functions (no DB): callers map SeaORM rows onto the input structs.

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn non_empty(v: &Option<String>) -> Option<&str> {
    v.as_deref().filter(|s| !s.is_empty())
}

fn bool_text(b: bool) -> &'static str {
    if b {
        "true"
    } else {
        "false"
    }
}

// ---- gateway (switch.php::save_gateway_xml, v_<uuid>.xml) ----

/// One `v_gateways` row's fields used by the XML builder.
#[derive(Clone, Debug, Default)]
pub struct GatewayInput {
    pub gateway_uuid: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub proxy: Option<String>,
    pub register: bool,
    /// Profile name (`external` default; PHP falls back when empty).
    pub profile: String,
    pub context: Option<String>,
    pub enabled: bool,
    pub distinct_to: Option<bool>,
    pub auth_username: Option<String>,
    pub realm: Option<String>,
    pub from_user: Option<String>,
    pub from_domain: Option<String>,
    pub register_proxy: Option<String>,
    pub outbound_proxy: Option<String>,
    pub expire_seconds: Option<i32>,
    pub register_transport: Option<String>,
    pub contact_params: Option<String>,
    pub retry_seconds: Option<i32>,
    pub extension: Option<String>,
    pub ping: Option<String>,
    pub ping_min: Option<i32>,
    pub ping_max: Option<i32>,
    pub contact_in_ping: Option<bool>,
    pub caller_id_in_from: Option<bool>,
    pub supress_cng: Option<bool>,
    pub sip_cid_type: Option<String>,
    pub extension_in_contact: Option<String>,
}

fn gateway_param(out: &mut String, name: &str, value: &str) {
    out.push_str(&format!(
        "      <param name=\"{name}\" value=\"{}\"/>\n",
        esc(value)
    ));
}

/// Bare `<gateway>` element (shared by the file writer and the sofia
/// embedder). PHP `!empty` semantics: `None`/empty strings and zero
/// `expire/retry_seconds` are omitted; `Option<bool>` renders
/// `true`/`false` when set (`!empty("false")` is true in PHP).
/// `ping-min`/`ping-max`/`contact-in-ping` are a documented superset of the
/// PHP file list (Lua `sofia.conf.lua` serves them inline).
pub fn gateway_element(g: &GatewayInput) -> String {
    let mut out = format!(
        "    <gateway name=\"{}\">\n",
        esc(&g.gateway_uuid.to_lowercase())
    );
    if let Some(v) = non_empty(&g.username) {
        gateway_param(&mut out, "username", v);
    }
    if let Some(b) = g.distinct_to {
        gateway_param(&mut out, "distinct-to", bool_text(b));
    }
    if let Some(v) = non_empty(&g.auth_username) {
        gateway_param(&mut out, "auth-username", v);
    }
    if let Some(v) = non_empty(&g.password) {
        gateway_param(&mut out, "password", v);
    }
    if let Some(v) = non_empty(&g.realm) {
        gateway_param(&mut out, "realm", v);
    }
    if let Some(v) = non_empty(&g.from_user) {
        gateway_param(&mut out, "from-user", v);
    }
    if let Some(v) = non_empty(&g.from_domain) {
        gateway_param(&mut out, "from-domain", v);
    }
    if let Some(v) = non_empty(&g.proxy) {
        gateway_param(&mut out, "proxy", v);
    }
    if let Some(v) = non_empty(&g.register_proxy) {
        gateway_param(&mut out, "register-proxy", v);
    }
    if let Some(v) = non_empty(&g.outbound_proxy) {
        gateway_param(&mut out, "outbound-proxy", v);
    }
    if let Some(n) = g.expire_seconds.filter(|n| *n != 0) {
        gateway_param(&mut out, "expire-seconds", &n.to_string());
    }
    gateway_param(&mut out, "register", bool_text(g.register));
    if let Some(t) = non_empty(&g.register_transport) {
        // PHP switch: udp/tcp/tls pass through, default writes the raw value.
        gateway_param(&mut out, "register-transport", t);
    }
    if let Some(v) = non_empty(&g.contact_params) {
        gateway_param(&mut out, "contact-params", v);
    }
    if let Some(n) = g.retry_seconds.filter(|n| *n != 0) {
        gateway_param(&mut out, "retry-seconds", &n.to_string());
    }
    if let Some(v) = non_empty(&g.extension) {
        gateway_param(&mut out, "extension", v);
    }
    if let Some(v) = non_empty(&g.ping) {
        gateway_param(&mut out, "ping", v);
    }
    if let Some(n) = g.ping_min {
        gateway_param(&mut out, "ping-min", &n.to_string());
    }
    if let Some(n) = g.ping_max {
        gateway_param(&mut out, "ping-max", &n.to_string());
    }
    if let Some(b) = g.contact_in_ping {
        gateway_param(&mut out, "contact-in-ping", bool_text(b));
    }
    if let Some(v) = non_empty(&g.context) {
        gateway_param(&mut out, "context", v);
    }
    if let Some(b) = g.caller_id_in_from {
        gateway_param(&mut out, "caller-id-in-from", bool_text(b));
    }
    if let Some(b) = g.supress_cng {
        gateway_param(&mut out, "supress-cng", bool_text(b));
    }
    if let Some(v) = non_empty(&g.sip_cid_type) {
        gateway_param(&mut out, "sip_cid_type", v);
    }
    if let Some(v) = non_empty(&g.extension_in_contact) {
        gateway_param(&mut out, "extension-in-contact", v);
    }
    out.push_str("    </gateway>\n");
    out
}

/// Exact `v_<uuid>.xml` file content: `<include>` wrapper around the gateway
/// element (PHP `save_gateway_xml`).
#[must_use]
pub fn build_gateway_xml(g: &GatewayInput) -> String {
    format!("<include>\n{}</include>", gateway_element(g))
}

// ---- vars (switch.php::save_var_xml) ----

/// One `v_vars` row's fields used by the XML builder.
#[derive(Clone, Debug, Default)]
pub struct VarInput {
    pub category: String,
    pub name: String,
    pub value: String,
    pub command: Option<String>,
    pub hostname: Option<String>,
    pub enabled: bool,
    pub order: Option<i32>,
}

/// `vars.xml` body: one `<X-PRE-PROCESS>` line per enabled, hostname-scoped,
/// non-`Provision` var ordered by `(category, order)` with `<!-- category -->`
/// headers. Empty command defaults to `set`; `Exec-Set` maps to `exec-set`.
#[must_use]
pub fn build_vars_xml(vars: &[VarInput], hostname: &str) -> String {
    let mut rows: Vec<&VarInput> = vars
        .iter()
        .filter(|v| {
            v.enabled
                && v.category != "Provision"
                && v.hostname
                    .as_deref()
                    .map(|h| h.is_empty() || h == hostname)
                    .unwrap_or(true)
        })
        .collect();
    rows.sort_by(|a, b| {
        a.category
            .cmp(&b.category)
            .then(
                a.order
                    .unwrap_or(i32::MAX)
                    .cmp(&b.order.unwrap_or(i32::MAX)),
            )
            .then(a.name.cmp(&b.name))
    });
    let mut out = String::new();
    let mut prev = String::new();
    for v in rows {
        // Security: only the inert `set` preprocessor command may be
        // rendered from API-managed vars. `exec-set`/`include`/etc. would
        // execute shell commands or include arbitrary files in FreeSWITCH.
        let cmd = match v.command.as_deref().map(str::trim) {
            None | Some("") | Some("set") => "set",
            _ => {
                eprintln!(
                    "build_vars_xml: skipping row '{}' with non-set preprocessor command {:?}",
                    v.name, v.command
                );
                continue;
            }
        };
        if v.category.eq_ignore_ascii_case("Exec-Set") {
            eprintln!("build_vars_xml: skipping Exec-Set var row '{}'", v.name);
            continue;
        }
        let category_sanitized = v
            .category
            .replace("--", "- -")
            .replace(['<', '>', '\r', '\n'], " ");
        if category_sanitized != prev {
            out.push_str(&format!("\n<!-- {} -->\n", category_sanitized));
        }
        out.push_str(&format!(
            "<X-PRE-PROCESS cmd=\"{}\" data=\"{}={}\" />\n",
            esc(cmd),
            esc(&v.name),
            esc(&v.value)
        ));
        prev = category_sanitized;
    }
    out.push('\n');
    out
}

// ---- callcenter (switch.php::save_call_center_xml) ----

/// One `v_call_center_queues` row's fields used by the XML builder.
#[derive(Clone, Debug, Default)]
pub struct CallcenterQueueInput {
    pub name: String,
    pub extension: Option<String>,
    pub strategy: String,
    pub moh_sound: Option<String>,
    pub record_template: Option<String>,
    pub time_base_score: Option<String>,
    pub max_wait_time: Option<i32>,
    pub max_wait_time_with_no_agent: Option<i32>,
    pub max_wait_time_with_no_agent_time_reached: Option<i32>,
    pub tier_rules_apply: Option<bool>,
    pub tier_rule_wait_second: Option<i32>,
    pub tier_rule_wait_multiply_level: Option<bool>,
    pub tier_rule_no_agent_no_wait: Option<bool>,
    pub discard_abandoned_after: Option<i32>,
    pub abandoned_resume_allowed: Option<bool>,
    pub announce_sound: Option<String>,
    pub announce_frequency: Option<i32>,
}

/// One `v_call_center_agents` row's fields used by the XML builder.
/// `call_timeout` is required (PHP concatenates it raw; the mapping layer
/// defaults missing values to 30s).
#[derive(Clone, Debug, Default)]
pub struct CallcenterAgentInput {
    pub uuid: String,
    pub name: String,
    pub agent_type: Option<String>,
    pub contact: String,
    pub status: String,
    pub call_timeout: i32,
    pub no_answer_delay_time: Option<i32>,
    pub max_no_answer: Option<i32>,
    pub wrap_up_time: Option<i32>,
    pub reject_delay_time: Option<i32>,
    pub busy_delay_time: Option<i32>,
}

/// One `v_call_center_tiers` row's fields used by the XML builder.
#[derive(Clone, Debug)]
pub struct CallcenterTierInput {
    pub agent_name: String,
    pub queue_name: String,
    pub tier_level: i32,
    pub tier_position: i32,
}

impl Default for CallcenterTierInput {
    fn default() -> Self {
        Self {
            agent_name: String::new(),
            queue_name: String::new(),
            tier_level: 1,
            tier_position: 1,
        }
    }
}

/// PHP `moh-sound` mapping: empty → `local_stream://default`;
/// `local_stream://` passthrough; `${...ring}` → `tone_stream://…;loops=-1`.
fn moh_sound(raw: Option<&str>) -> String {
    match raw.filter(|s| !s.is_empty()) {
        None => "local_stream://default".to_owned(),
        Some(m) if m.starts_with("local_stream://") => m.to_owned(),
        Some(m) if m.starts_with("${") && m.ends_with("ring}") => {
            format!("tone_stream://{m};loops=-1")
        }
        Some(m) => m.to_owned(),
    }
}

/// PHP contact decoration: plain contacts gain `{call_timeout=N}`;
/// `sofia/gateway` contacts additionally gain the `group_confirm`
/// prefix; existing `{...}` blocks are extended before the final `}`.
fn decorate_contact(contact: &str, call_timeout: i32) -> String {
    let confirm = format!(
        "group_confirm_file=custom/press_1_to_accept_this_call.wav,group_confirm_key=1,group_confirm_read_timeout=2000,leg_timeout={call_timeout}"
    );
    let is_gw = contact.to_lowercase().contains("sofia/gateway");
    if !contact.contains('}') {
        if is_gw {
            format!("{{{confirm},call_timeout={call_timeout}}}{contact}")
        } else {
            format!("{{call_timeout={call_timeout}}}{contact}")
        }
    } else if !is_gw {
        if contact.contains("call_timeout") {
            contact.to_owned()
        } else {
            let pos = contact.rfind('}').unwrap_or(contact.len());
            format!(
                "{},call_timeout={}{}",
                &contact[..pos],
                call_timeout,
                &contact[pos..]
            )
        }
    } else if contact.contains("call_timeout") {
        let pos = contact.rfind('}').unwrap_or(contact.len());
        format!("{},{}{}", &contact[..pos], confirm, &contact[pos..])
    } else {
        let pos = contact.rfind('}').unwrap_or(contact.len());
        format!(
            "{},{},call_timeout={}{}",
            &contact[..pos],
            confirm,
            call_timeout,
            &contact[pos..]
        )
    }
}

fn cc_param(out: &mut String, name: &str, value: &str) {
    out.push_str(&format!(
        "            <param name=\"{name}\" value=\"{}\"/>\n",
        esc(value)
    ));
}

fn opt_str(v: &Option<String>) -> &str {
    v.as_deref().unwrap_or("")
}

fn opt_int(v: Option<i32>) -> String {
    v.map(|n| n.to_string()).unwrap_or_default()
}

fn opt_bool(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "true",
        Some(false) => "false",
        None => "",
    }
}

/// `callcenter.conf` document: queues (`queue@domain`, spaces → `_`),
/// agents (`agent@domain` with decorated contact), tiers
/// (`agent@domain`/`queue@domain`).
#[must_use]
pub fn build_callcenter_xml(
    queues: &[(CallcenterQueueInput, String)],
    agents: &[(CallcenterAgentInput, String)],
    tiers: &[(CallcenterTierInput, String)],
) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<document type=\"freeswitch/xml\">\n    <section name=\"configuration\">\n            <configuration name=\"callcenter.conf\" description=\"Call Center\">\n                    <queues>\n",
    );
    for (q, domain) in queues {
        let name = q.name.replace(' ', "_");
        out.push_str(&format!(
            "                        <queue name=\"{name}@{}\">\n",
            esc(domain)
        ));
        cc_param(&mut out, "strategy", &q.strategy);
        cc_param(&mut out, "moh-sound", &moh_sound(q.moh_sound.as_deref()));
        if let Some(rt) = non_empty(&q.record_template) {
            cc_param(&mut out, "record-template", rt);
        }
        cc_param(&mut out, "time-base-score", opt_str(&q.time_base_score));
        cc_param(&mut out, "max-wait-time", &opt_int(q.max_wait_time));
        cc_param(
            &mut out,
            "max-wait-time-with-no-agent",
            &opt_int(q.max_wait_time_with_no_agent),
        );
        cc_param(
            &mut out,
            "max-wait-time-with-no-agent-time-reached",
            &opt_int(q.max_wait_time_with_no_agent_time_reached),
        );
        cc_param(&mut out, "tier-rules-apply", opt_bool(q.tier_rules_apply));
        cc_param(
            &mut out,
            "tier-rule-wait-second",
            &opt_int(q.tier_rule_wait_second),
        );
        cc_param(
            &mut out,
            "tier-rule-wait-multiply-level",
            opt_bool(q.tier_rule_wait_multiply_level),
        );
        cc_param(
            &mut out,
            "tier-rule-no-agent-no-wait",
            opt_bool(q.tier_rule_no_agent_no_wait),
        );
        cc_param(
            &mut out,
            "discard-abandoned-after",
            &opt_int(q.discard_abandoned_after),
        );
        cc_param(
            &mut out,
            "abandoned-resume-allowed",
            opt_bool(q.abandoned_resume_allowed),
        );
        cc_param(&mut out, "announce-sound", opt_str(&q.announce_sound));
        cc_param(
            &mut out,
            "announce-frequency",
            &opt_int(q.announce_frequency),
        );
        out.push_str("                        </queue>\n");
    }
    out.push_str("                    </queues>\n                    <agents>\n");
    for (a, domain) in agents {
        out.push_str(&format!(
            "                        <agent name=\"{}@{}\" type=\"{}\" contact=\"{}\" status=\"{}\" no-answer-delay-time=\"{}\" max-no-answer=\"{}\" wrap-up-time=\"{}\" reject-delay-time=\"{}\" busy-delay-time=\"{}\"/>\n",
            esc(&a.name),
            esc(domain),
            esc(opt_str(&a.agent_type)),
            esc(&decorate_contact(&a.contact, a.call_timeout)),
            esc(&a.status),
            opt_int(a.no_answer_delay_time),
            opt_int(a.max_no_answer),
            opt_int(a.wrap_up_time),
            opt_int(a.reject_delay_time),
            opt_int(a.busy_delay_time),
        ));
    }
    out.push_str("                    </agents>\n                    <tiers>\n");
    for (t, domain) in tiers {
        out.push_str(&format!(
            "                        <tier agent=\"{}@{}\" queue=\"{}@{}\" level=\"{}\" position=\"{}\"/>\n",
            esc(&t.agent_name),
            esc(domain),
            esc(&t.queue_name.replace(' ', "_")),
            esc(domain),
            t.tier_level,
            t.tier_position,
        ));
    }
    out.push_str(
        "                    </tiers>\n            </configuration>\n    </section>\n</document>\n",
    );
    out
}

// ---- IVR (xml_handler/configuration/ivr.conf.lua) ----

/// One `v_ivr_menus` row's fields used by the XML builder.
#[derive(Clone, Debug, Default)]
pub struct IvrMenuInput {
    pub uuid: String,
    pub name: String,
    pub description: Option<String>,
    pub greet_long: Option<String>,
    pub greet_short: Option<String>,
    pub invalid_sound: Option<String>,
    pub exit_sound: Option<String>,
    pub pin_number: Option<String>,
    pub confirm_macro: Option<String>,
    pub confirm_key: Option<String>,
    pub tts_engine: Option<String>,
    pub tts_voice: Option<String>,
    pub confirm_attempts: Option<i32>,
    pub timeout: Option<i32>,
    pub inter_digit_timeout: Option<i32>,
    pub max_failures: Option<i32>,
    pub max_timeouts: Option<i32>,
    pub digit_len: Option<i32>,
    pub exit_app: Option<String>,
    pub exit_data: Option<String>,
    pub direct_dial: bool,
    /// Transfer context for the direct-dial entry (falls back to domain).
    pub context: Option<String>,
    pub domain: String,
}

/// One enabled `v_ivr_menu_options` row.
#[derive(Clone, Debug, Default)]
pub struct IvrOptionInput {
    pub action: String,
    pub digits: String,
    pub param: Option<String>,
    pub description: Option<String>,
}

/// `ivr.conf` document: one `<menu name={uuid}>` per menu plus its
/// `<entry>` rows. Direct dial appends the PHP-style
/// `menu-exec-app … transfer $1 XML {context}` entry.
#[must_use]
pub fn build_ivr_xml(menus: &[(&IvrMenuInput, &[IvrOptionInput])]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<document type=\"freeswitch/xml\">\n    <section name=\"configuration\">\n        <configuration name=\"ivr.conf\" description=\"IVR Menus\">\n            <menus>\n",
    );
    for (m, opts) in menus {
        let attr = |v: &Option<String>| esc(opt_str(v));
        let attr_i = |v: Option<i32>| opt_int(v);
        out.push_str(&format!(
            "                <menu name=\"{}\" description=\"{}\" greet-long=\"{}\" greet-short=\"{}\" invalid-sound=\"{}\" exit-sound=\"{}\" pin=\"{}\" confirm-macro=\"{}\" confirm-key=\"{}\" tts-engine=\"{}\" tts-voice=\"{}\" confirm-attempts=\"{}\" timeout=\"{}\" inter-digit-timeout=\"{}\" max-failures=\"{}\" max-timeouts=\"{}\" digit-len=\"{}\" ivr_menu_exit_app=\"{}\" ivr_menu_exit_data=\"{}\" >\n",
            esc(&m.uuid),
            esc(&m.description.clone().unwrap_or_else(|| m.name.clone())),
            attr(&m.greet_long),
            attr(&m.greet_short),
            attr(&m.invalid_sound),
            attr(&m.exit_sound),
            attr(&m.pin_number),
            attr(&m.confirm_macro),
            attr(&m.confirm_key),
            attr(&m.tts_engine),
            attr(&m.tts_voice),
            attr_i(m.confirm_attempts),
            attr_i(m.timeout),
            attr_i(m.inter_digit_timeout),
            attr_i(m.max_failures),
            attr_i(m.max_timeouts),
            attr_i(m.digit_len),
            attr(&m.exit_app),
            attr(&m.exit_data),
        ));
        for o in *opts {
            out.push_str(&format!(
                "                    <entry action=\"{}\" digits=\"{}\" param=\"{}\" description=\"{}\"/>\n",
                esc(&o.action),
                esc(&o.digits),
                esc(opt_str(&o.param)),
                esc(opt_str(&o.description)),
            ));
        }
        if m.direct_dial {
            let ctx = non_empty(&m.context).unwrap_or(&m.domain);
            out.push_str(&format!(
                "                    <entry action=\"menu-exec-app\" digits=\"/(^\\d{{3,6}}$)/\" param=\"transfer $1 XML {}\"/>\n",
                esc(ctx),
            ));
        }
        out.push_str("                </menu>\n");
    }
    out.push_str("            </menus>\n        </configuration>\n    </section>\n</document>\n");
    out
}

// ---- conference (xml_handler/configuration/conference.conf.lua) ----

/// One enabled `v_conference_profiles` row plus its enabled params.
#[derive(Clone, Debug, Default)]
pub struct ConferenceProfileInput {
    pub name: String,
    pub params: Vec<(String, String)>,
}

/// One enabled `v_conference_controls` row plus its enabled details
/// `(digits, action, data)`.
#[derive(Clone, Debug, Default)]
pub struct ConferenceControlInput {
    pub name: String,
    pub details: Vec<(String, String, String)>,
}

/// `conference.conf` document: caller-controls groups + profiles.
/// Callers pass only enabled rows (Lua filters `*_enabled = true`).
#[must_use]
pub fn build_conference_xml(
    profiles: &[ConferenceProfileInput],
    controls: &[ConferenceControlInput],
) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<document type=\"freeswitch/xml\">\n    <section name=\"configuration\">\n        <configuration name=\"conference.conf\" description=\"Audio Conference\">\n            <caller-controls>\n",
    );
    for c in controls {
        out.push_str(&format!(
            "                <group name=\"{}\">\n",
            esc(&c.name)
        ));
        for (digits, action, data) in &c.details {
            out.push_str(&format!(
                "                    <control digits=\"{}\" action=\"{}\" data=\"{}\"/>\n",
                esc(digits),
                esc(action),
                esc(data)
            ));
        }
        out.push_str("                </group>\n");
    }
    out.push_str("            </caller-controls>\n            <profiles>\n");
    for p in profiles {
        out.push_str(&format!(
            "                <profile name=\"{}\">\n",
            esc(&p.name)
        ));
        for (name, value) in &p.params {
            out.push_str(&format!(
                "                    <param name=\"{}\" value=\"{}\"/>\n",
                esc(name),
                esc(value)
            ));
        }
        out.push_str("                </profile>\n");
    }
    out.push_str(
        "            </profiles>\n        </configuration>\n    </section>\n</document>\n",
    );
    out
}

// ---- local_stream (xml_handler/configuration/local_stream.conf.lua) ----

/// One `v_music_on_hold` row's fields (`name` is already
/// `domain/name[/rate]`-joined by the caller, per Lua).
#[derive(Clone, Debug, Default)]
pub struct LocalStreamInput {
    pub name: String,
    pub uuid: String,
    pub path: String,
    pub rate: Option<String>,
    pub shuffle: Option<String>,
    pub timer_name: Option<String>,
    pub chime_list: Option<String>,
    pub chime_freq: Option<String>,
    pub chime_max: Option<String>,
}

/// `local_stream.conf` document: one `<directory>` per stream.
/// Empty rate defaults to `48000`, empty timer to `soft`
/// (Lua parity); channels/interval are fixed `1`/`20`.
#[must_use]
pub fn build_local_stream_xml(streams: &[LocalStreamInput]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<document type=\"freeswitch/xml\">\n    <section name=\"configuration\">\n        <configuration name=\"local_stream.conf\" description=\"stream files from local dir\">\n",
    );
    for s in streams {
        let rate = esc(non_empty(&s.rate).unwrap_or("48000"));
        let timer = esc(non_empty(&s.timer_name).unwrap_or("soft"));
        out.push_str(&format!(
            "        <directory name=\"{}\" uuid=\"{}\" path=\"{}\">\n",
            esc(&s.name),
            esc(&s.uuid),
            esc(&s.path)
        ));
        out.push_str(&format!(
            "            <param name=\"rate\" value=\"{rate}\"/>\n"
        ));
        out.push_str(&format!(
            "            <param name=\"shuffle\" value=\"{}\"/>\n",
            esc(opt_str(&s.shuffle))
        ));
        out.push_str("            <param name=\"channels\" value=\"1\"/>\n");
        out.push_str("            <param name=\"interval\" value=\"20\"/>\n");
        out.push_str(&format!(
            "            <param name=\"timer-name\" value=\"{timer}\"/>\n",
        ));
        if let Some(v) = non_empty(&s.chime_list) {
            out.push_str(&format!(
                "            <param name=\"chime-list\" value=\"{}\"/>\n",
                esc(v)
            ));
        }
        if let Some(v) = non_empty(&s.chime_freq) {
            out.push_str(&format!(
                "            <param name=\"chime-freq\" value=\"{}\"/>\n",
                esc(v)
            ));
        }
        if let Some(v) = non_empty(&s.chime_max) {
            out.push_str(&format!(
                "            <param name=\"chime-max\" value=\"{}\"/>\n",
                esc(v)
            ));
        }
        out.push_str("        </directory>\n");
    }
    out.push_str("        </configuration>\n    </section>\n</document>\n");
    out
}

// ---- translate.conf (xml_handler/configuration/translate.conf.lua) ----

/// One enabled `v_number_translations` row plus its ordered rules.
#[derive(Clone, Debug, Default)]
pub struct TranslateRuleInput {
    pub regex: String,
    pub replace: String,
}

#[derive(Clone, Debug, Default)]
pub struct TranslateProfileInput {
    pub name: String,
    pub description: String,
    pub rules: Vec<TranslateRuleInput>,
}

/// `translate.conf` document from enabled number translations.
/// Mirrors PHP `translate.conf.lua`: only profiles with rules matching
/// non-empty regex are emitted (caller filters `*_enabled = true`).
#[must_use]
pub fn build_translate_xml(profiles: &[TranslateProfileInput]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"no\"?>\n<document type=\"freeswitch/xml\">\n    <section name=\"configuration\">\n        <configuration name=\"translate.conf\" description=\"Number Translation Rules\" autogenerated=\"true\">\n            <profiles>\n",
    );
    for p in profiles {
        out.push_str(&format!(
            "                <profile name=\"{}\" description=\"{}\">\n",
            esc(&p.name),
            esc(&p.description)
        ));
        for r in &p.rules {
            if r.regex.is_empty() {
                continue;
            }
            out.push_str(&format!(
                "                    <rule regex=\"{}\" replace=\"{}\"/>\n",
                esc(&r.regex),
                esc(&r.replace)
            ));
        }
        out.push_str("                </profile>\n");
    }
    out.push_str(
        "            </profiles>\n        </configuration>\n    </section>\n</document>\n",
    );
    out
}

// ---- languages section (languages/languages.lua) ----

#[derive(Clone, Debug, Default)]
pub struct PhraseActionInput {
    pub function: String,
    pub data: String,
}

#[derive(Clone, Debug, Default)]
pub struct PhraseMacroInput {
    pub phrase_uuid: String,
    pub actions: Vec<PhraseActionInput>,
}

/// `languages` section document for one phrase macro UUID. `sounds_dir`
/// is the FreeSWITCH sound root (PHP `sounds_dir` parity).
#[must_use]
pub fn build_languages_xml(
    language: &str,
    sounds_dir: &str,
    macro_name: &str,
    actions: &[PhraseActionInput],
) -> String {
    let lang = esc(language);
    let sounds = esc(sounds_dir.trim_end_matches('/'));
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"no\"?>\n<document type=\"freeswitch/xml\">\n    <section name=\"languages\">\n        <language name=\"{lang}\" say-module=\"{lang}\" sound-prefix=\"{sounds}/{lang}/us/callie\" tts-engine=\"cepstral\" tts-voice=\"callie\">\n            <phrases>\n                <macros>\n                    <macro name=\"{}\">\n                        <input pattern=\"(.*)\">\n                            <match>\n",
        esc(macro_name)
    );
    for a in actions {
        let data = a.data.replace("{lua streamfile", "${lua streamfile");
        out.push_str(&format!(
            "                                <action function=\"{}\" data=\"{}\"/>\n",
            esc(a.function.trim()),
            esc(&data)
        ));
    }
    out.push_str(
        "                            </match>\n                        </input>\n                    </macro>\n                </macros>\n            </phrases>\n        </language>\n    </section>\n</document>\n",
    );
    out
}

/// One ACL list with its nodes (Python `build_acl_xml` parity).
#[derive(Clone, Debug, Default)]
pub struct AclInput {
    pub name: String,
    pub default: String,
    pub nodes: Vec<AclNodeInput>,
}

#[derive(Clone, Debug, Default)]
pub struct AclNodeInput {
    pub node_type: String,
    pub cidr: String,
}

/// `acl.conf` document from access_control rows (Lua `acl.conf.lua` parity).
///
/// Security hardening (deny-by-default): nodes with an empty `cidr` are
/// SKIPPED (never `0.0.0.0/0` — an empty CIDR must not open the list to
/// the world), and nodes whose `node_type` is not exactly `allow`/`deny`
/// are SKIPPED (never `allow` — unknown types must not open access).
/// Skips warn on stderr so misconfigurations stay visible in the logs.
#[must_use]
pub fn build_acl_xml(acls: &[(AclInput, String)]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<document type=\"freeswitch/xml\">\n    <section name=\"configuration\">\n        <configuration name=\"acl.conf\" description=\"Access Controls\">\n            <network-lists>\n",
    );
    for (acl, _domain) in acls {
        let def = if acl.default.is_empty() {
            "deny"
        } else {
            &acl.default
        };
        out.push_str(&format!(
            "                <list name=\"{}\" default=\"{}\">\n",
            esc(&acl.name),
            esc(def)
        ));
        for n in &acl.nodes {
            let cidr = n.cidr.trim();
            if cidr.is_empty() {
                eprintln!(
                    "build_acl_xml: skipping node with empty cidr in list '{}'",
                    acl.name
                );
                continue;
            }
            let t = n.node_type.trim();
            if t != "allow" && t != "deny" {
                eprintln!(
                    "build_acl_xml: skipping node with unknown type '{}' in list '{}'",
                    n.node_type, acl.name
                );
                continue;
            }
            out.push_str(&format!(
                "                    <node type=\"{}\" cidr=\"{}\"/>\n",
                esc(t),
                esc(cidr)
            ));
        }
        out.push_str("                </list>\n");
    }
    out.push_str(
        "            </network-lists>\n        </configuration>\n    </section>\n</document>\n",
    );
    out
}

#[cfg(test)]
mod acl_hardening_tests {
    use super::*;

    fn list(name: &str, nodes: Vec<(&str, &str)>) -> (AclInput, String) {
        (
            AclInput {
                name: name.to_owned(),
                default: "deny".to_owned(),
                nodes: nodes
                    .into_iter()
                    .map(|(t, c)| AclNodeInput {
                        node_type: t.to_owned(),
                        cidr: c.to_owned(),
                    })
                    .collect(),
            },
            "example.com".to_owned(),
        )
    }

    #[test]
    fn empty_cidr_never_becomes_open_cidr() {
        let xml = build_acl_xml(&[list("t", vec![("allow", "")])]);
        assert!(
            !xml.contains("0.0.0.0/0"),
            "empty cidr must not widen to 0.0.0.0/0: {xml}"
        );
        assert!(
            !xml.contains("<node"),
            "empty-cidr node must be skipped: {xml}"
        );
    }

    #[test]
    fn whitespace_cidr_is_skipped() {
        let xml = build_acl_xml(&[list("t", vec![("allow", "   ")])]);
        assert!(!xml.contains("<node"), "blank cidr skipped: {xml}");
        assert!(!xml.contains("0.0.0.0/0"), "no open cidr: {xml}");
    }

    #[test]
    fn unknown_node_type_never_allows() {
        for bad in ["", " ", "ALLOW", "accept", "allow-all", "deny "] {
            // Note: "deny " trims to "deny" and is accepted; the rest skip.
            let xml = build_acl_xml(&[list("t", vec![(bad, "10.0.0.0/24")])]);
            if bad.trim() == "allow" || bad.trim() == "deny" {
                assert!(xml.contains("<node"), "{bad:?} trims valid: {xml}");
            } else {
                assert!(
                    !xml.contains("<node"),
                    "{bad:?} must be skipped, never allow: {xml}"
                );
            }
        }
        assert!(
            !build_acl_xml(&[list("t", vec![("accept", "10.0.0.0/24")])]).contains("allow"),
            "unknown type must not render allow"
        );
    }

    #[test]
    fn valid_allow_deny_nodes_still_render() {
        let xml = build_acl_xml(&[list(
            "t",
            vec![("allow", "10.0.0.0/24"), ("deny", "192.168.0.1/32")],
        )]);
        assert!(xml.contains("type=\"allow\" cidr=\"10.0.0.0/24\""), "{xml}");
        assert!(
            xml.contains("type=\"deny\" cidr=\"192.168.0.1/32\""),
            "{xml}"
        );
    }

    #[test]
    fn translate_conf_escapes_and_skips_empty_regex() {
        let xml = build_translate_xml(&[TranslateProfileInput {
            name: "p\"<&".to_owned(),
            description: "d".to_owned(),
            rules: vec![
                TranslateRuleInput {
                    regex: "^1(.*)$".to_owned(),
                    replace: "2$1".to_owned(),
                },
                TranslateRuleInput {
                    regex: String::new(),
                    replace: "skip".to_owned(),
                },
            ],
        }]);
        assert!(xml.contains("name=\"p&quot;&lt;&amp;\""), "{xml}");
        assert!(xml.contains("regex=\"^1(.*)$\" replace=\"2$1\""), "{xml}");
        assert!(!xml.contains("skip"), "{xml}");
    }

    #[test]
    fn vars_xml_rejects_exec_set_and_escapes_category_comment() {
        let vars = vec![
            VarInput {
                category: "global".to_owned(),
                name: "safe".to_owned(),
                value: "1".to_owned(),
                command: Some("set".to_owned()),
                enabled: true,
                ..Default::default()
            },
            VarInput {
                category: "Exec-Set".to_owned(),
                name: "pwn".to_owned(),
                value: "id".to_owned(),
                command: Some("exec-set".to_owned()),
                enabled: true,
                ..Default::default()
            },
            VarInput {
                category: "bad--><X-PRE-PROCESS cmd=\"exec-set\"/>".to_owned(),
                name: "evil".to_owned(),
                value: "id".to_owned(),
                command: Some("set".to_owned()),
                enabled: true,
                ..Default::default()
            },
        ];
        let xml = build_vars_xml(&vars, "host");
        assert!(xml.contains("cmd=\"set\" data=\"safe=1\""), "{xml}");
        assert!(!xml.contains("cmd=\"exec-set\" data="), "{xml}");
        assert!(!xml.contains("data=\"pwn=id\""), "{xml}");
        assert!(!xml.contains("--><"), "comment breakout escaped: {xml}");
        // Category text lands only inside an XML comment with `--` and
        // angle brackets neutralised (global + hostile category = 2 closes).
        assert_eq!(xml.matches("-->").count(), 2, "{xml}");
    }

    #[test]
    fn languages_section_escapes_and_rewrites_lua_streamfile() {
        let xml = build_languages_xml(
            "en",
            "/usr/local/freeswitch/sounds/",
            "macro-id",
            &[PhraseActionInput {
                function: "playback".to_owned(),
                data: "{lua streamfile('x')}".to_owned(),
            }],
        );
        assert!(xml.contains("<section name=\"languages\">"), "{xml}");
        assert!(xml.contains("macro name=\"macro-id\""), "{xml}");
        assert!(xml.contains("data=\"${lua streamfile('x')}\""), "{xml}");
        assert!(
            xml.contains("sound-prefix=\"/usr/local/freeswitch/sounds/en/us/callie\""),
            "{xml}"
        );
    }
}
