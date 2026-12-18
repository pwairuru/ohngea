# FreeSWITCH touchpoints: PHP reference and Rust port coverage

This document maps every place the legacy PHP app talks to FreeSWITCH or
reads and writes its XML outside the database, and records whether the Rust
port covers it. Read the PHP side under `../fusionpbx-php` (reference only,
do not import from it). The Rust side lives in `rust/crates` (`pbx-fs` for
FreeSWITCH primitives, `pbx-api` for HTTP routes).

## How the PHP app reaches FreeSWITCH

The PHP code treats the database as the source of truth and reaches a
running FreeSWITCH through three channels, plus one reverse channel and one
phone-facing channel that never touches the switch.

1. Live commands over the Event Socket (TCP 127.0.0.1:8021).
2. Static config files written to the switch config directory on disk.
3. XML served at call time, rendered from the database by Lua scripts
   running inside FreeSWITCH.
4. Reverse: CDR records posted from the switch back into PHP over HTTP.
5. Phone provisioning over HTTP, which phones read and the switch never sees.

## Channel 1: Event Socket commands

The only TCP client is `resources/classes/event_socket.php`
(`create`, `request`, `api`, `command`, `async`). An older wrapper in
`resources/switch.php` (`event_socket_create`, `event_socket_request`,
`event_socket_request_cmd`) delegates to it. The switch side listens on
port 8021 per `app/switch/resources/conf/autoload_configs/event_socket.conf.xml`,
and Lua helpers live in `app/switch/resources/scripts/resources/functions/`
(`esl.lua`, `config.lua`).

What goes over the socket:

- Status reads. `app/sip_status/sip_status.php` sends `sofia xmlstatus`,
  `sofia xmlstatus gateway`, and `status`. `app/registrations` sends
  `sofia xmlstatus profile <name> reg`. `app/calls_active` sends
  `show channels as json`. Conference, FIFO, and call-center pages poll
  `conference xml_list`, `fifo list`, and `callcenter_config queue list`.
  Tests and notification pages send `version` and `api status`.
- Config reloads. `resources/header.php` checks a `reload_xml` session flag
  on every page and sends `reloadxml`. `app/sip_status/cmd.php` is the
  manual panel for `reloadxml`, `reloadacl`, and `sofia profile <name>
  start|stop|restart|rescan|killgw|flush_inbound_reg`.
- Gateway and profile control. `app/gateways/resources/classes/gateways.php`
  and `gateway_edit.php` send `sofia profile <p> startgw|killgw|rescan`.
  `app/sip_profiles/resources/classes/sip_profiles.php` rescans and
  restarts profiles on save.
- ACL control. `app/access_controls` sends `reloadacl` after every change,
  and `app/extensions/extension_edit.php` does the same when CIDR settings
  change.
- Module control. `app/modules/resources/classes/modules.php` sends
  `load|unload <module>` and `show modules as json`.
- Call center control. `app/call_centers` sends `callcenter_config queue|
  agent|tier list|add|del|set`, plus `reloadxml` and per-queue reloads.
  A cron job polls `callcenter_config agent list` and pushes presence.
- Conference, FIFO, and call control. `app/conferences_active` sends
  `conference <name> xml_list`, mute/kick/deaf/volume commands, and
  `uuid_kill`. `app/fifo_list` passes commands through to `fifo ...`.
  `app/calls_active` sends `uuid_kill` and `originate ... &eavesdrop`.
- Origination. `app/click_to_call` sends `originate` plus `uuid_record`.
  `app/call_broadcast/*_send.php` uses `bgapi sched_api` for scheduled
  legs; `*_stop.php` sends `sched_del`. `app/fax_queue` sends
  `originate ... &txfax(...)`. `app/basic_operator_panel/exec.php` sends
  `originate`, `uuid_record`, `uuid_transfer`, `uuid_eavesdrop`, `uuid_kill`.
- Presence and device events. Call flows, call forward, and DND jobs send
  `sendevent PRESENCE_IN`. The device command page sends `sofia_contact`,
  `flush_inbound_reg ... reboot`, and `lua app.lua event_notify`.
  Voicemail and email-queue jobs send `luarun app.lua voicemail mwi` and
  MWI notify scripts. Music on hold sends `local_stream start|reload`.
- Persistent consumers. The operator panels, active-calls service, active-
  conferences service, and event-guard daemon hold the socket open with
  `event plain all` or `event json ALL` plus filters, then react with
  `uuid_*`, `conference`, `originate`, and `callcenter_config` commands.
- Odd cases. `app/event_guard` falls back to
  `shell_exec("fs_cli -x 'show registrations as json'")` over SSH.
  `app/switch/resources/scripts/app/servers/resources/memcache.lua` runs
  `os.execute` with ssh plus `fs_cli -x 'memcache ...'` and curl for cache
  sync. `resources/switch.php::force_close_port` uses `pidof`, `lsof`, and
  gdb (`call close(fd)`) to free a stuck SIP port. `resources/functions.php`
  wraps `module_exists`, `user_exists`, `mkdir.lua` over the socket, and
  the cache class talks memcache (`get|set|delete|flush`) over ESL.

## Channel 2: static config files on disk

The master writer is `resources/switch.php`: `save_gateway_xml`
(sip-profile `v_<uuid>.xml` files), `save_var_xml` (`vars.xml`),
`save_call_center_xml`, `xml_cdr_conf_xml`, `save_sip_profile_xml`, all
fanned out from `save_switch_xml`. Per-app writers add more:
`app/extensions/.../extension.php` writes
`$switch/extensions/<context>/v_<ext>.xml` plus a group wrapper;
`app/ivr_menus/.../ivm_menu_xml.php` writes `$conf/ivr_menus/v_*.xml`;
`app/modules/.../modules.php` writes `modules.conf.xml`; gateways and SIP
profiles delete and rewrite their files on change; `resources/classes/
domains.php` removes every per-domain file (dialplan, extensions, SIP
profiles, IVR menus) when a domain is deleted. Target directories come from
the `switch.*` settings (`/etc/freeswitch`, `/usr/local/freeswitch`, and
platform equivalents). The usual pattern is to write the file, set the
`reload_xml` session flag, and let the next page load fire `reloadxml`.
Fax, voicemail, recordings, and call recordings also keep their media and
spool files under the switch storage directories, and provisioning writes
rendered phone configs to disk.

## Channel 3: runtime XML from Lua scripts

FreeSWITCH does not fetch this XML over HTTP in the default setup. The
`xml_curl.conf.xml` gateway URL stays commented out. Instead,
`app/switch/resources/conf/autoload_configs/lua.conf.xml` binds the
`xml-handler-script` to `app.lua xml_handler`, and
`app/switch/resources/scripts/app/xml_handler/index.lua` dispatches on the
requested section:

- Dialplan: `.../dialplan/dialplan.lua` builds `<dialplan>` from the stored
  `dialplan_xml` rows by context and domain.
- Directory: `.../directory/` serves user and extension lookups, auth,
  params, domain lists, group-call dial strings, ACL checks, message
  counts (MWI), and reverse auth by gateway IP.
- Configuration, one file per script: `sofia.conf.lua` (SIP profiles and
  gateways), `acl.conf.lua` (ACLs and CIDRs), `callcenter.conf.lua`
  (queues, tiers, agents), `conference.conf.lua` (profiles),
  `ivr.conf.lua` (menus and entries), `local_stream.conf.lua` (music on
  hold), `translate.conf.lua` (number translation rules), all read from
  the database.
- Languages: `.../languages/languages.lua` serves phrases, macros, and
  sounds.

Dozens more call-time scripts in `app/switch/resources/scripts/` run inside
the switch (`ivr_menu.lua`, `call_forward.lua`, `follow_me.lua`,
`disa.lua`, `page.lua`, and others) and query the database or memcache
directly.

## Reverse channel: CDR import

`app/xml_cdr/xml_cdr_import.php` plus `resources/classes/xml_cdr.php`
(`save`, `post`, `read_files`) accept the `mod_xml_cdr` POST and store it
into `v_xml_cdr*`. This is the only HTTP path from the switch into PHP.

## Custom and seed XML locations

- Base switch config: `app/switch/resources/conf/` (`freeswitch.xml`,
  `vars.xml`, `voicemail.tpl`, `sip_profiles/*`, `autoload_configs/*`,
  `directory/empty.xml`, `dialplan/empty.xml`).
- Dialplan seeds (about 90 files):
  `app/dialplans/resources/switch/conf/dialplan/NNN_*.xml`, loaded into the
  database and served by `dialplan.lua`. `app/dialplans/dialplan_xml.php`
  only previews the stored XML.
- Translation seeds:
  `app/number_translations/resources/switch/conf/number_translation/*.xml`.
- SIP profile seeds:
  `app/sip_profiles/resources/xml/sip_profiles/` (`internal`, `external`,
  `internal-ipv6`, `default`).
- Phone provisioning (phones fetch these, the switch never does):
  `app/provision/index.php` resolves the MAC and calls
  `provision::render()`, with per-vendor templates under
  `resources/templates/provision/` (Polycom, Yealink, Grandstream, Cisco,
  Snom, Aastra, and others).

## Debugging checklist

When a change does not take effect, walk the chain in order: check the
database row, check the generated static file under the conf directory,
check whether `reloadxml` or a profile rescan actually fired (the session
flag in `header.php` or the buttons in `sip_status/cmd.php`), and check the
Lua handler output and `freeswitch.log`. Most live issues sit at step 3 or 4.

## Rust port coverage

The port replaces the Lua-in-the-switch design with HTTP XML over
`mod_xml_curl`. `docker/freeswitch/conf/autoload_configs/xml_curl.conf.xml`
points `gateway-url` at `http://api:8000/api/internal/freeswitch/xml`
(bindings `directory|dialplan|configuration`), and the compose overlay in
`rust/docker-compose.fs.yml` runs a real switch against the Rust API with
ESL on 8021. Static config is served from the database on request, not
written to disk, and an in-memory cache with explicit invalidation replaces
the write-file-then-reload pattern.

Covered:

- ESL client core. `rust/crates/pbx-fs/src/esl.rs` (`RealEs::from_env`,
  `try_api`, `api`, `bgapi`, `reloadxml`, `sofia_rescan`, `sofia_status`,
  `originate_with_domain`, kill) mirrors `event_socket.php`, with mock
  fallback when the switch is down. `pbx-fs/src/cache.rs` is the local
  cache; `pbx-api/src/fs_xml.rs::propagate_esl` plus `invalidate_key` and
  `invalidate_prefix` replace the session-flag reload pattern, and
  dialplan, extension, ring-group, call-center, conference-control, vars,
  access-control, and music-on-hold writes all invalidate and propagate.
- Status surface. `pbx-api/src/fs_status.rs` probes with a real `status`
  round trip and reports `connected` honestly, and serves SIP profile
  status from the database joined with `sofia status`.
- XML sections. `pbx-api/src/fs_xml.rs` serves `directory` (domain and
  per-user documents), `dialplan` (context from hunt headers), and
  `configuration` for `acl.conf`, `sofia.conf`, `vars.xml`,
  `callcenter.conf`, `ivr.conf`, `conference.conf`, `local_stream.conf`,
  and `translate.conf`, plus the `languages` section for phrase macros
  via builders in `pbx-fs/src/xml.rs`, `sofia.rs`, and `config.rs`.
- CDR import. `pbx-api/src/cdr.rs` accepts the `mod_xml_cdr` POST
  (form-encoded `cdr=<xml>`, Basic auth, domain resolved from CDR
  variables) and stores it.
- Calls and broadcast. `pbx-api/src/calls.rs` originates with tenant
  domain legs and kills by real UUID or mock id. `remaining.rs` wires
  click-to-call, operator-panel originate, hangup (`uuid_kill`), and
  registration reboot and rescan. `remaining_a.rs` sends broadcast legs
  over `bgapi` and stops campaigns.
- Provisioning. `pbx-api/src/provision/` renders per-vendor configs from
  `templates/provision/`, matching the PHP vendor matrix.
- Permissions. Every ported action keeps its PHP permission gate (see
  `docs/PORT_PARITY.md`).

Partially covered or different by design:

- Registrations list (`remaining.rs`) currently reads from the mock
  transport rather than live `sofia xmlstatus`.
- Call-center agent and tier runtime commands exist as polling and add
  paths (`call_centers.rs`), but the full live board action set from the
  PHP pages is not all wired.
- No persistent `event plain all` consumers. Live panels poll REST
  instead of holding event subscriptions open (matches the documented
  decision that websockets are replaced by REST plus ESL).
- Fax send (`originate ... &txfax`), voicemail MWI `luarun`, `sendevent
  PRESENCE_IN` toggles, `fifo_member` commands, `local_stream` ESL sends
  beyond cache invalidation, and `sched_api` scheduling were not found in
  `src` and appear unported.
- No on-disk conf writes, and no OS-level actions: no systemd or service
  management, no `chown` or upgrade scripts, no `pidof`/`lsof`/gdb port
  forcing, no SSH `fs_cli`, no `tiff2pdf`/`sox` media processing. Media
  storage backends are recorded as settings (for example S3 in
  `recordings.rs`) rather than switch spool directories.
- The event-guard daemon is log CRUD only (`remaining_c.rs`); there is no
  blocking engine behind it.

Suggested next steps, if parity matters for a deployment: wire the
registrations list to live `sofia xmlstatus`, and decide explicitly whether
fax origination, MWI luarun, and presence sendevents belong in the API or
stay as switch-side scripts.
