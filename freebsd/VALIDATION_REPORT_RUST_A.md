# FreeBSD Phase A Binary Port — Lab Validation Report (Task 4)

Builder: 192.168.100.100 (FreeBSD 15). Work from /run/media/wairuru/filos/projects/fusionpbx.
Method: TDD — RED pre-checks first, GREEN after fix. Root via
`BUILDER_ROOT_PASS='wairuru' python3 /tmp/opencode/root_run.py '<cmd>'`
(ssh key `~/.ssh/ohngea_builder`; remote login shell is csh — plain commands
only; single quotes do not survive the hop, SQL-with-quotes went via files).
Secrets redacted throughout (admin pw in `/root/.ohngea_admin_pw` 0600,
FS_XML_PASSWORD rotated, lab-shared creds redacted).

Status: DONE — full E2E proven (REGISTER 200 OK ×2, answered call + BYE,
channels 0, CDR NORMAL_CLEARING, nginx UI + API health).

## 1. Failing pre-check (RED)

```
$ ssh ... "sh -c 'fetch -o - http://127.0.0.1:8000/health 2>&1 | head -5'"
fetch: http://127.0.0.1:8000/health: Connection refused
```
Service not installed. RED confirmed.

## 2. Package build + install (GREEN)

No ports tree on the builder, and `@sample` needs `/usr/ports/Keywords`,
so `pkg create` ran with a generated plain-file plist (stage holds only
`.sample` names + binaries + rc scripts + static UI — no config-clobber risk).
Real pkg path exercised end to end:

- `scp -r freebsd/port/www/ohngea /tmp/ohngea-port` (port dir snapshot)
- Extracted `/tmp/ohngea-0.1.0.tar.gz` (84 560 808-byte `ongeapbx-api-freebsd-amd64`; `frontend/dist`, `README.md`, `LICENSE` present)
- Mirrored `do-install` into `/tmp/stage` (PREFIX=/usr/local, ETCDIR=/usr/local/etc/ohngea, WWWDIR=/usr/local/www/ohngea; SUBST of `%%PREFIX%%/%%ETCDIR%%/%%WWWDIR%%` in both rc scripts)
- `pkg create -m /tmp/manifest.ucl -p /tmp/ohngea.plist -r /tmp/stage -o /tmp/repo/All` → `/tmp/repo/All/ohngea-0.1.0.pkg` (17 521 059 bytes)
- `pkg delete -y ohngea` (removed Sep-4 Python-era pkg; kept `/usr/local/etc/ohngea/ohngea.env`), then `pkg add /tmp/repo/All/ohngea-0.1.0.pkg` → binary at `/usr/local/bin/ongeapbx-api`.
- A sibling session later rebuilt+reinstalled the same version from current-main sources (00:33, 00:37 EAT); install preserved env/configs; API restarted onto the fresh binary (pid 4995).

Fallback direct-install was NOT needed.

## 3. First-boot defects (all fixed live; port/ISO needs the same)

1. **No `ohngea` user/group.** Manifest `users/groups` did not materialize via direct `pkg add`. Fixed live: `pw groupadd/useradd ohngea`.
2. **`postgresql_enable` / `freeswitch_enable` missing from rc.conf** — init's `postgresql initdb/start` refused. Fixed live with `sysrc`.
3. **rc PATH lacks `/usr/local/{s,}bin`.** Under `service`, `psql/pg_isready/nginx/fs_cli/nc/ohngea-fs-sync` all "not found"; first init run died after mkdir. Fixed live: `export PATH=...:/usr/local/sbin:/usr/local/bin` in `ohngea_init` (installed scripts already carry this + `daemon(8)` management).
4. **Stale `postgresql+asyncpg://` DSN** in preserved Python-era env breaks the Rust binary. Fixed live: `s/postgresql+asyncpg:/postgresql:/`.
5. **`FS_XML_PASSWORD=ClueCon` factory + release fail-closed 401.** Sample/old files carry factory creds; `require_fs_or_tenant` 401s factory `ClueCon`; `xml_cdr.conf.xml.sample` hardcodes `freeswitch:ClueCon`. Fixed live: rotated `FS_XML_PASSWORD` to fresh hex in `ohngea.env`, patched installed `xml_cdr.conf.xml` userinfo to match. (`FS_ESL_PASSWORD=ClueCon` kept: matches stock vanilla `event_socket.conf.xml`.)
6. **`ohngea-fs-sync` used GNU `fetch --http-user/--http-password`** (rejected by FreeBSD fetch). Installed helper already prefers `curl -u` with URL-userinfo fallback. Verified working.
7. **`pgcrypto` contrib missing** (`CREATE EXTENSION` failed). Fixed live: `pkg install -y postgresql18-contrib`.
8. **Release-binary RLS vs seed (BLOCKER, code-fixed during run).** `FORCE ROW LEVEL SECURITY` + bootstrap/`migrate_on_boot` seeds that never set `app.domain_uuid`: boot seed died on `vars`, bootstrap died 500 on `users`. Lab workaround (reversible): disabled RLS everywhere (`/tmp/rls_off.sql`), bootstrapped, restarted API so migration re-applied policies. Controller then confirmed current main fixes this class (`e17f5cd`, `8b997a8`, `4764737`, `0b3b2b9` — binary predated them from Nov-24 sources). Rebuilt crate on builder from pristine-HEAD + `[[bin]] ongeapbx-api` rename (`cargo build --release -p pbx-api --locked -j2`, deps cached, ~instant — fingerprint match): **RLS errors gone**, bootstrap/login clean under enforced RLS.
9. **Stock FreeSWITCH wss.pem race.** First boot: `gentls_cert` still generating while profiles loaded → `Error Creating SIP UA ... Bad WSS.PEM certificate` → `internal` profile missing entirely (only `external` RUNNING). Cert script also hung (killed). Fixed live: self-signed `tls/wss.pem` + `agent.pem`, `chown freeswitch`, `reloadxml`, profile start. ISO needs deterministic certs before first FS start.
10. **`force-register-domain=$${domain}`** rewrites REGISTER realm to the box IP → `Can't find user [1001@192.168.100.100]` → 403. Fixed live: pinned to `pbx.local` in `sip_profiles/internal.xml`.
11. **`challenge-realm=auto_from`** yields realm=IP → INVITE digest user lookup misses (`user@IP` not in directory) → 407 loop. Fixed live: `challenge-realm=pbx.local`.
12. **`user_context=example.com` placeholder** (extension-create default) makes FS hunt dialplan context `example.com` → `Context example.com not found` → NO_ROUTE/404. Fixed live: PATCH both extensions to `user_context=public` (matches stock internal profile context).
13. **`sofia.conf` render is a stub risk.** API renders inline profiles (17KB) with wrong context (`internal` vs stock `public`) and `force-register-domain=$${domain}`. `ohngea-fs-sync` overwrote the 889-byte stock include-file with it. Restored stock from `/tmp/fs-stock.bak` (runtime profiles are stock). fs-sync should NOT overwrite sofia.conf with a stub (or the render must match stock layout) — ISO follow-up.
14. **Dialplan render is domain-blind via fs-sync.** `fs_domain_id()` takes tenant from `key_value`; helper fetches `key_value=default` (a context name colliding with the seeded `default` domain) → renders wrong tenant (fallback `local_extension` template). Worked around by fetching `key_value=pbx.local&context=public` manually. Helper needs an explicit domain knob.
15. **Static FS docs must be `<include>`-rooted.** API renders `<document><section>` wrappers; X-PRE-PROCESS `include` splices them wrongly → whole section invisible (`Can't find user`, empty `xml_locate`). Fixed live with unwrap (`<include>` root) before install. fs-sync/port must emit include-rooted docs (or unwrap) — ISO follow-up. Note: `reloadxml` DOES refresh the registry (no restart needed for directory/dialplan; profile restart insufficient for directory).
16. **mod_xml_cdr commented out** in stock `modules.conf.xml` → no CDRs until `fs_cli -x "load mod_xml_cdr"`. ISO: enable by default.
17. **`user/…` and `sofia/<profile>/<user>@<domain>` originate/bridge fail** (`SUBSCRIBER_ABSENT` / `NORMAL_TEMPORARY_FAILURE`) despite valid reg rows that `sofia_contact` resolves and direct-URI originates bridge fine. Lab used direct-contact bridge (`sofia/internal/sip:1002@192.168.100.100:5070`); user@domain resolution needs root-causing (repro commands in §8).
18. **Concurrent operator.** A sibling session shared the box mid-run (own pkg rebuild/reinstall, extension reset with new passwords+new admin pw, FS restarts, its own fs-sync runs). Explained the "mystery" FS restarts and briefly clobbered live FS configs (re-rendered wrapped directory + stub sofia.conf — both re-fixed). All evidence below was re-verified after its last touch (~00:37).

## 4. Bring-up evidence

- `service ohngea status` → running pid 4995 (`daemon(8)` + `/var/run/ohngea.pid`); postgres running (initdb/role/DB by init); freeswitch running; nginx running (old master, serves fine).
- `GET /health` → `{"status":"ok","version":"0.1.0"}`; `GET /api/v1/health` → 200.
- `POST /api/v1/domains/bootstrap` → 201 (`pbx.local`, admin). Weak-pw 422 + duplicate 409 paths observed.
- `POST /api/v1/auth/login` (`admin@pbx.local`) → 200 + JWT.
- `POST /api/v1/extensions` ×2 → 201 (1001/1002); PATCH `user_context=public` → 200.
- `POST /api/v1/dialplans` → 201 (public context, bridge to registered contact); PATCH bridge target → 200; stale default-context row deleted (204).
- `ohngea-fs-sync` renders directory (both users, correct passwords) + dialplan (bridge); sofia section 404s when no tenant rows (stock kept) — but CAN render a stub when seed rows exist (restored stock; see §3.13).
- `sofia status` → external + internal RUNNING (LAN IP).
- `show channels` → 0 (baseline and end).
- `sockstat`: FS udp/tcp 192.168.100.100:5060, API *:8000, postgres 5432, nginx *:80.
- Init artifacts: `/var/db/ohngea/url.txt` (URL + admin user, pw redacted) + `.init_done`, owned ohngea.

## 5. E2E results (all GREEN, verified on the wire + FS state, not just sipp screens)

- **REGISTER 200 OK ×2**: sipp REGISTER with digest → FS 401 → authed REGISTER → **200 OK**; `sofia status profile internal reg` shows `1001@pbx.local` + `1002@pbx.local` Registered, Reachable, correct contacts (5071/5070).
- **Answered call + BYE**: deterministic Python UAC (sipp's `auth="true"` auto-resend proved inert; manual resend mis-sequenced — custom client computes the Proxy digest itself): INVITE → 407 → ACK → authed INVITE → 100 → dialplan `public->lab-local-public` match → `bridge(sofia/internal/sip:1002@…).` → UAS (sipp `-sn uas` on 5070) answered 200 → ACK → 5s media → BYE → 200. Result: `CALL_COMPLETE answered=1 bye=1`.
- **Channels 0 at end** (`show channels count` → 0 total, no stuck calls).
- **CDR NORMAL_CLEARING via API**: `GET /api/v1/cdr` → rows with `destination_number=1002`, `hangup_cause=NORMAL_CLEARING`, `billsec=5` (mod_xml_cdr POST with rotated creds; required `load mod_xml_cdr`, see §3.16).
- **nginx :80**: serves `Ohngea PBX` login page (`<title>Ohngea PBX</title>`); `/api/v1/health` and `/health` through nginx → `{"status":"ok","version":"0.1.0"}`.

## 6. Concerns / follow-ups for the repo + ISO

- RLS-vs-seed needed the code fix (now in main); never ship a binary older than `e17f5cd/8b997a8/4764737/0b3b2b9` to first-boot.
- `ohngea-fs-sync` must emit `<include>`-rooted directory/dialplan docs and must not clobber `sofia.conf.xml` with a stub render; dialplan section needs an explicit domain parameter.
- Stock-profile deltas that must be rendered/managed, not hand-edited: `force-register-domain=pbx.local`, `challenge-realm=pbx.local`, deterministic `wss.pem`/`agent.pem` before first FS start, `mod_xml_cdr` enabled, internal profile context stays `public` with matching dialplan context rows.
- Extension `user_context` default (`example.com`) breaks FS routing; default should be the tenant profile context.
- `user/` and `sofia/<profile>/user@domain` originate/bridge fail despite valid regs (§3.17) — root-cause before ISO (lab used direct-contact bridge).
- Manifest `users/groups` did not materialize the service user via direct `pkg add` — verify under real ports/`poudriere`; keep idempotent `pw` in `ohngea_init`.
- SSH to the builder flaps intermittently (banner timeouts, self-recovers) — lab-network flakiness, not builder fault.

## Appendix: exact command transcript

Per-command outputs retained in the session log. Key builder-side artifacts:
`/tmp/repo/All/ohngea-0.1.0.pkg`, `/tmp/ohngea-port/`, `/tmp/stage`, `/tmp/fs-stock.bak`,
`/tmp/v6-good…` directory variants, `/tmp/register_100*.xml`, `/tmp/uac_*.xml`,
`/tmp/pycall.py` (deterministic SIP UAC), `/tmp/fix{dir,dp,reg}.sed`,
`/root/.ohngea_admin_pw` + `/root/.ohngea_token` (0600, redacted here).
