# HA Options + Operations Runbooks

Stack covered: Rust Axum API (`rust/crates/pbx-api`), Postgres, FreeSWITCH
(xml_curl + xml_cdr), FreeBSD turnkey. All commands below reference real
paths, endpoints, and env vars verified in-tree on 2026-12-12.

## (0) Ground truth (verify-first index)

| Fact | File:line |
|---|---|
| Live compose shape: `db` (postgres:18-alpine, `live-b-pgdata` at `/var/lib/postgresql`), `rust-api` (alias `api`), `freeswitch` (safarov image pinned), `sipp` | `rust/live-compose.yml:51-156` |
| FS image digest pin | `rust/live-compose.yml:119` (`safarov/freeswitch:latest@sha256:b31c…ffc6`) |
| `RUST_API_PORT` → host port; container keeps `:8000` for FS xml_curl/CDR | `rust/live-compose.yml:26,81-84` |
| Edge blocks `/api/internal/` externally: container nginx returns 403; FreeBSD vhost allows only `127.0.0.1` to `/api/internal/freeswitch/` and 403s other internal paths | `frontend/nginx.conf`, `freebsd/port/www/ohngea/files/ohngea.conf` |
| `LAN_IP` → FS container env (default `192.168.100.82`) | `rust/live-compose.yml:122` |
| `FS_ESL_HOST=freeswitch`, `FS_ESL_PORT=8021`, `FS_ESL_PASSWORD` required, no default | `rust/live-compose.yml:102-106` |
| `FS_XML_USER` (default `freeswitch`) / `FS_XML_PASSWORD` (required) must match xml_curl `gateway-credentials` | `rust/live-compose.yml:107-110` |
| `JWT_SECRET` comes from `FS_JWT_SECRET` (never bare `JWT_SECRET`, so root `.env` placeholder can't leak in) | `rust/live-compose.yml:97-101` |
| `POSTGRES_PASSWORD` required; live DB is `pbx_rust` (never `ohngea` / `ohngea_rust` / `pbx_live`) | `rust/live-compose.yml:56,89-96` |
| In-compose `gateway-url http://api:8000/…` works via `api` network alias — no conf retargeting | `rust/live-compose.yml:71-80` |
| Compose xml_curl: `gateway-url http://api:8000/api/internal/freeswitch/xml`, creds `freeswitch:ClueCon` | `docker/freeswitch/conf/autoload_configs/xml_curl.conf.xml:3-5` |
| FreeBSD xml_curl sample: `gateway-url http://127.0.0.1:8000/…` (same box, no `api` DNS) | `freebsd/port/www/ohngea/files/xml_curl.conf.xml.sample:5` |
| FreeBSD rc script: `ohngea_enable`, `PORT`, binds `0.0.0.0:${PORT}`, migrates on boot | `freebsd/port/www/ohngea/files/ohngea.in:14-33` |
| First-boot: rotates `JWT_SECRET`/`FS_ESL_PASSWORD`/`FS_XML_PASSWORD` placeholders, migrates old env files (`POSTGRES_PASSWORD` inject/adopt) | `freebsd/port/www/ohngea/files/ohngea_init.in:53-104` |
| First-boot: polls `GET /health`, bootstraps admin (`201`/`409` ok), writes `/var/db/ohngea/url.txt` + `.init_done` sentinel | `freebsd/port/www/ohngea/files/ohngea_init.in:128-151,222-231` |
| `ohngea-setup check`: service status + `GET /health` + `GET /api/v1/health` | `freebsd/port/www/ohngea/files/ohngea-setup:42-49` |
| `ohngea-url`: prints `url.txt`, per-service status, `GET /health` | `freebsd/port/www/ohngea/files/ohngea-url:1-44` |
| Backup endpoints: `GET /api/v1/backups`, `POST /api/v1/backups/db`, `POST /api/v1/backups/config`, `POST /api/v1/backups/restore`, `GET /api/v1/backups/{name}/download` (streamed 64 KiB chunks), `DELETE /api/v1/backups/{name}` | `rust/crates/pbx-api/src/backup.rs:1040-1062` |
| `BACKUP_DIR` env (default: `$TMPDIR/pbx-backups`); `CONFIG_DIR` env (default: `config`, anchored at CWD when relative) | `rust/crates/pbx-api/src/backup.rs:202-223` |
| DB dump: real `pg_dump` (postgres) else sqlite file copy — missing tool / failure / unusable output → `503`, no placeholder kept (partial file removed); `-- pbx` markers never written | `rust/crates/pbx-api/src/backup.rs:298-390` |
| Restore `*.sql`: marker/empty/non-image → `422`, live DB untouched; postgres replays via `psql` (SQL fallback on psql failure), sqlite validates magic BEFORE copy | `rust/crates/pbx-api/src/backup.rs:740-874` |
| Restore `*.tar.gz`: REALLY extracts into `CONFIG_DIR` — gzip-magic, streamed ≤10k-member listing, `..`/absolute/drive rejected, links/special nodes rejected, ≤512 MB compressed / ≤1 GB uncompressed, owner/perm bits dropped; violations → `422` (missing tar → `503`); `{"restored": true, "files": N}` | `rust/crates/pbx-api/src/backup.rs:144-200,470-737,875-889` |
| `GET /api/v1/auth/failures`: tenant JWT only, no dedicated perm — intentional (observe-only 5m/1h aggregates; process-local, resets on restart) | `rust/crates/pbx-api/src/metrics.rs:114-134` |
| Backup names: `{db\|config}-{domain}-{ts}.{sql\|tar.gz}`; traversal/absolute-path rejected, 128-char cap | `rust/crates/pbx-api/src/backup.rs:40-70` |
| Migrator: `Migrator::up` on Postgres `DATABASE_URL`, **`.expect("postgres migrate on boot")` — panics on failure** | `rust/crates/pbx-api/src/routing_db.rs:42-45` |
| `migrate_on_boot()` runs before serving (`main.rs`); seeds reference data idempotently; safe to reboot | `rust/crates/pbx-api/src/lib.rs:473-482`, `rust/crates/pbx-api/src/main.rs:29-30`, `rust/Dockerfile:31-33` |
| Release binary exits 1 on missing/empty/`test-secret`/`dev-secret-change`/`CHANGE_ME` `JWT_SECRET` | `rust/crates/pbx-api/src/main.rs:14-29` |
| `XmlCache`: 60 s TTL, 1024-entry cap | `rust/crates/pbx-fs/src/cache.rs:5-8` |
| Cache invalidation: full wipe (`invalidate_cache`), per-key (`invalidate_key`), prefix (`invalidate_prefix`) | `rust/crates/pbx-api/src/fs_xml.rs:17-47` |
| ESL propagation is dial-fresh `try_api` (never mock) — failures only `warn!`, HTTP already succeeded | `rust/crates/pbx-api/src/fs_xml.rs:49-62` |
| Extension writes: local invalidate + best-effort `reloadxml` (mock reply when FS down) | `rust/crates/pbx-api/src/extensions.rs:330-338` |
| `RealEs::try_api`: **new TCP connection per call**, 1 s connect / 2.5 s read timeout, `None` when FS down | `rust/crates/pbx-fs/src/esl.rs:491-520` |
| `EsClient::api` falls back to `+OK(mock-fallback) …` when `try_api` is `None` | `rust/crates/pbx-fs/src/esl.rs:565-570` |
| `RealEs::from_env`: `FS_ESL_HOST` default `127.0.0.1`; **no default password — fails closed with a loud warn** | `rust/crates/pbx-fs/src/esl.rs:318-347` |
| Honest FS probe: `GET /api/v1/freeswitch/status` (`connected` = real round-trip only) | `rust/crates/pbx-api/src/fs_status.rs:19-61` |
| SIP truth: `GET /api/v1/sip_profiles/status` (DB profiles × live `sofia status`; `UNKNOWN` when FS down) | `rust/crates/pbx-api/src/fs_status.rs:63-116` |
| System rollup: `GET /api/v1/system/status`; aliases `GET /api/v1/sip_status`, `GET /api/v1/calls_active`, `GET /api/v1/xml_cdr` | `rust/crates/pbx-api/src/system.rs:141-162`, `rust/crates/pbx-api/src/remaining.rs:679-710` |
| **Mock-fallback read endpoints** (serve mock data when FS is down — never treat as live truth): `GET /api/v1/active_calls`, `GET /api/v1/active_conferences`, `GET /api/v1/registrations`, `GET /api/v1/operator_panel` | `rust/crates/pbx-api/src/remaining.rs:75-96,255-289` |
| CDR ingest: mod_xml_cdr posts to the API (Basic-auth, no tenant claim); list at `GET /api/v1/cdr`, CSV at `GET /api/v1/cdr/export` | `rust/crates/pbx-api/src/cdr.rs:314-441,507-587,823` |
| Local dev defaults (ports, `DATABASE_URL`, log vars) | `.env.example:1-49`, `rust/README.md:183-240` |

## (1) Option A — single-node fast rebuild (RECOMMENDED NOW)

Goal: RTO measured in minutes with one box, no standby spend. This works
because boot is deterministic: Migrator + seed run before serving
(`lib.rs:476`, `main.rs:29-30`), secrets fail closed instead of silently
degrading, and the FS conf needed for a rebuild is either generated from
the API (directory/dialplan) or versioned in git (`docker/freeswitch/conf`).

### RTO ingredients (prepare BEFORE the incident)

1. **Verified dumps.** Nightly `POST /api/v1/backups/db` (cron on the box or
   an off-box agent with a tenant token holding `backup_add`) **plus** a
   same-night `pg_dump` to off-box storage — the API dump is a convenience
   copy, `pg_dump` is the restore authority. After every dump, run the
   marker check (see runbook 5): any file whose first bytes start with
   `-- pbx` is a marker, not a restore source.
2. **Config + FS conf.** Nightly `POST /api/v1/backups/config` (manifest of
   `$CONFIG_DIR`) AND keep `docker/freeswitch/conf/` + the
   `freebsd/.../files/*.sample` set versioned in git. Remember the
   as-of-today caveat: a config `*.tar.gz` is **not** auto-applied on
   restore — a human untars it (runbook 5).
3. **Image digest pin.** Record the exact digests you run:
   `docker images --digests | grep -E 'freeswitch|pbx-api'`; the compose
   file already pins FreeSWITCH (`live-compose.yml:119`). For the API,
   build from a tagged git SHA (`docker build -f rust/Dockerfile --build-arg`
   or tag `pbx-api:<sha>`) so rebuilds don't float.
4. **Vaulted env.** All four required secrets in the site vault (1Password /
   Vault / sealed envelope — never in git): `FS_JWT_SECRET` (≥32 random
   bytes, `openssl rand -hex 32`), `POSTGRES_PASSWORD`, `FS_ESL_PASSWORD`,
   `FS_XML_PASSWORD`. Also vault `LAN_IP` and `RUST_API_PORT` if
   non-default. Release refuses weak `JWT_SECRET` (`main.rs:16-28`), so a
   missing vault entry fails loudly at boot, not silently at 2 a.m.
5. **Low DNS TTL.** SIP/API A-record TTL 60–300 s well before any migration,
   so a re-imaged box with the same (or a new) IP converges fast.

### Rebuild sequence

```bash
# 1) Provision: same OS, Docker, DNS pointing at the new box.
# 2) Restore env from vault (example: compose host):
export FS_JWT_SECRET='<vault>' POSTGRES_PASSWORD='<vault>' \
       FS_ESL_PASSWORD='<vault>' FS_XML_PASSWORD='<vault>' \
       LAN_IP='<vault>' RUST_API_PORT=8001
# 3) Check out the pinned SHA, bring up DB + API first:
docker compose -f rust/live-compose.yml up -d --build db rust-api
docker compose -f rust/live-compose.yml logs rust-api | grep -E 'boot|migrate|FATAL'
curl -s http://127.0.0.1:${RUST_API_PORT:-8001}/health   # {"status":"ok"}
# 4) Restore the newest VERIFIED pg_dump (native tool, not the API marker path):
psql "postgresql://ohngea:${POSTGRES_PASSWORD}@127.0.0.1:5432/pbx_rust" -f /offbox/pbx_rust-<date>.sql
# 5) Start FreeSWITCH, confirm it pulls directory/dialplan from the API:
docker compose -f rust/live-compose.yml up -d freeswitch
sleep 8
curl -s http://127.0.0.1:${RUST_API_PORT:-8001}/api/v1/freeswitch/status
curl -s http://127.0.0.1:${RUST_API_PORT:-8001}/api/v1/sip_profiles/status
# 6) Acceptance: place a test call (extension-to-extension or sipp UAs),
#    then confirm the CDR row landed:
#    GET /api/v1/cdr?per_page=1  → newest row matches the test call.
# 7) Flip DNS / floating IP back, watch registrations re-appear.
```

FreeBSD turnkey variant: install package, `ohngea-setup init` (first-boot
rotates placeholders, migrates, bootstraps admin, writes `url.txt`),
restore the DB with `psql`, `service freeswitch start`,
`ohngea-setup check` (expects `API health ok` + `API v1 ok`).

## (2) Option B — active/passive (DEFERRED)

- **Replication:** Postgres streaming replica (or managed standby) from
  primary; `BACKUP_DIR` dumps shipped off-box either way. FS + API are
  stateless given the DB (directory/dialplan render from the API; `XmlCache`
  is process-local 60 s and rebuilds itself), so the passive node just needs
  the same image digests + env.
- **Trigger:** manual promotion only — point DNS / move floating IP to the
  passive box, start its API+FS. No automatic failover: ESL control is a
  single TCP dial per command (`esl.rs:493-520`) with no leader election,
  and two live writers would double-execute `reloadxml`/`uuid_kill`.
- **Split-brain fencing (mandatory before traffic moves back):** stop
  `rust-api` + `freeswitch` on the old primary FIRST (`docker compose stop`
  / `service ohngea stop; service freeswitch stop`), then revoke/rotate the
  SIP trunk credentials or disable the gateway row so the dead node cannot
  originate/terminate if it comes back. Verify with
  `GET /api/v1/sip_profiles/status` (`connected:false` on the fenced node).
- **Cost:** ~2× compute always on, standby DB storage + replication traffic,
  same trunk channel capacity reserved but idle, plus quarterly failover
  drills to keep the runbook honest.

**Recommendation: ship Option A now.** One box + verified dumps + pinned
digests + vaulted env meets realistic RTO for current scale; the boot path
is already deterministic (migrate-on-boot panics loudly instead of serving
a half schema). Revisit B when a customer contract demands RTO < ~30 min
or a second site exists — not before.

## (3) Runbooks (symptom → commands → escalation)

Conventions: `$API` = `http://127.0.0.1:${RUST_API_PORT:-8001}` on compose
hosts, `http://127.0.0.1:8000` on FreeBSD (`ohngea.in:31`). All
`/api/v1/*` calls need a tenant JWT except `/health` and the FS-internal
xml/xml_cdr endpoints.

### RB-1 — Trunk down (inbound/outbound via provider failing)

**Symptom:** external calls fail; internal extension-to-extension works;
provider reports no REGISTER, or `sip_profiles/status` shows the external
profile not `RUNNING`.

```bash
# Honest signal first (mock endpoints lie by design — use these two):
curl -s $API/api/v1/freeswitch/status        # connected must be true
curl -s $API/api/v1/sip_profiles/status      # external profile fs_state RUNNING?
# Live Sofia view (real ESL, None-safe — empty means FS didn't answer):
# fs_cli on the FS host/container:
docker compose -f rust/live-compose.yml exec freeswitch fs_cli -x 'sofia status'
docker compose -f rust/live-compose.yml exec freeswitch fs_cli -x 'sofia status profile external reg'
# Gateway rows vs reality:
curl -s $API/api/v1/gateways
# If creds/network changed: fix gateway row or provider portal, then rescan:
docker compose -f rust/live-compose.yml exec freeswitch fs_cli -x 'sofia profile external rescan'
docker compose -f rust/live-compose.yml exec freeswitch fs_cli -x 'sofia profile external restart'
```

**Escalation:** packet capture (`tcpdump -n udp port 5060`) to prove
REGISTER leaves the box; if it does, open a provider ticket with the Call-ID
+ timestamps. If `freeswitch/status.connected` is `false`, you have RB-2,
not a trunk problem.

### RB-2 — FreeSWITCH won't boot / won't stay up

**Symptom:** `GET /api/v1/freeswitch/status` → `connected:false`;
`docker ps` shows `freeswitch` restarting; phones can't REGISTER.

```bash
docker compose -f rust/live-compose.yml ps
docker compose -f rust/live-compose.yml logs --tail=100 freeswitch
# Config syntax is the usual killer — validate mounts resolve:
ls docker/freeswitch/conf/autoload_configs/xml_curl.conf.xml
grep gateway-url docker/freeswitch/conf/autoload_configs/xml_curl.conf.xml
# Must be http://api:8000/... in compose (live-compose.yml:71-80),
# http://127.0.0.1:8000/... on FreeBSD (xml_curl.conf.xml.sample:5).
# ESL password must match the API side:
grep -h password docker/freeswitch/conf/autoload_configs/event_socket.conf.xml
# (compare with $FS_ESL_PASSWORD; event_socket default file ships ClueCon)
# Restart in dependency order — API first (FS pulls directory at boot):
docker compose -f rust/live-compose.yml up -d db rust-api
curl -s $API/health
docker compose -f rust/live-compose.yml up -d freeswitch
sleep 8; curl -s $API/api/v1/freeswitch/status
```

**Escalation:** FreeBSD: `service freeswitch status`, logs in
`/var/log/freeswitch/`; `freeswitch -nonat -nf` in foreground to see the
crash. If the API itself won't boot (`FATAL` in logs), it's a secret/env
problem — see `rust/README.md` Production runbook + `main.rs:14-29`.

### RB-3 — Database full / disk pressure

**Symptom:** writes 500 (`mkdir failed` / `backup write failed` from
`backup.rs:121-178`), CDR ingest lagging, Postgres `could not extend file`.

```bash
df -h /var/lib/docker /var/lib/postgresql 2>/dev/null; df -h /
docker compose -f rust/live-compose.yml exec db psql -U ohngea -d pbx_rust \
  -c "SELECT pg_size_pretty(pg_database_size('pbx_rust'));"
docker compose -f rust/live-compose.yml exec db psql -U ohngea -d pbx_rust \
  -c "SELECT relname, pg_size_pretty(pg_total_relation_size(oid)) FROM pg_class WHERE relkind='r' ORDER BY pg_total_relation_size(oid) DESC LIMIT 10;"
ls -lh "${BACKUP_DIR:-/tmp/pbx-backups}"   # stale local dumps are often the hog
# Fast relief (in order): delete superseded local dumps, VACUUM full the
# worst offender, then archive old CDR rows per tenant partition ops
# (see docs/ops.md PostgreSQL HA: DETACH/COPY per partition).
```

**Escalation:** add the volume / grow the disk, then move `BACKUP_DIR`
off-box permanently (cron `POST /api/v1/backups/db` + immediate off-box
copy). Never `rm` the live PG data dir; if Postgres won't start, restore
from the newest verified `pg_dump` (RB-5), not from an API marker file.

### RB-4 — Fraud spike (unexpected international / premium calls on CDR)

**Symptom:** CDR volume or cost anomaly — new destinations, night-time
international bursts, single extension originating hundreds of calls.

```bash
# Newest CDR rows first — confirm the spike is real (not a mock read):
curl -s '$API/api/v1/cdr?per_page=20&sort=created_at:desc'
curl -s $API/api/v1/cdr/export -o /tmp/cdr_spike.csv  # hand to finance
# Identify the originating extension(s) from the CSV, then lock them:
# 1) Disable the extension(s) via PATCH /api/v1/extensions/{id} (enabled=false)
#    — PATCH invalidates the FS XML cache + best-effort reloadxml
#    (extensions.rs:334-338), so REGISTERs stop authenticating within ~60s TTL.
# 2) If a trunk/gateway is abused, disable the gateway row:
curl -s $API/api/v1/gateways   # find it, then PATCH enabled=false
# 3) Kill live calls in progress (real ESL uuid_kill via active-calls hangup):
curl -s $API/api/v1/active_calls   # NOTE: mock-fallback when FS down — cross-check fs_cli
# Force-rotate the compromised SIP password + FS creds afterwards:
export FS_XML_PASSWORD="$(openssl rand -hex 24)"
# update xml_curl gateway-credentials to match, restart FS, re-provision phones.
```

**Escalation:** dispute with provider (CDR CSV is the evidence), rotate
`FS_ESL_PASSWORD`/`FS_XML_PASSWORD` if exfiltration is suspected, file a
post-mortem: how did the extension creds leak (default password? LAN-only
provisioning bypassed? — cf. `docs/prod-hardening.md` §1 LAN-only `/provision`).

### RB-5 — Restore from backup (DB + config)

**Symptom:** data loss / bad migration / destroyed volume — you need the DB
back, with eyes open about what the API restore endpoints actually do today.

```bash
# 1) List what exists (domain-scoped by filename):
curl -s $API/api/v1/backups
# 2) Pre-T6 marker check — dumps written before the honesty contract
#    (backup.rs:6-16) are `-- pbx …` stubs and now restore as 422, never
#    silent success. Still eyeball the head before restoring:
BACKUP_DIR="${BACKUP_DIR:-/tmp/pbx-backups}"
head -c 200 "$BACKUP_DIR"/db-<domain>-<ts>.sql; echo
# Real dump  → PostgreSQL header / COPY / CREATE, or `SQLite format 3`.
# Marker     → "-- pbx db backup ..." (or "-- pbx sqlite backup ..."): DO NOT USE (422).
# 3) Prefer a native pg_dump taken alongside the API dump:
psql "postgresql://ohngea:${POSTGRES_PASSWORD}@db:5432/pbx_rust" -f /offbox/pbx_rust-<date>.sql
# 4) Otherwise restore the API dump by name — markers/empty/corrupt now
#    FAIL CLOSED (422, live DB untouched) instead of no-op success:
curl -s -X POST $API/api/v1/backups/restore \
  -H 'Content-Type: application/json' -d '{"name":"db-<domain>-<ts>.sql"}'
#    postgres replays via psql (SQL fallback on psql failure, surfaced as
#    `warning`); sqlite validates the image BEFORE overwriting the live DB
#    (backup.rs:772-874).
# 5) Config tarball: restore REALLY extracts into $CONFIG_DIR now
#    (backup.rs:875-889) under caps — gzip-magic, ≤10k members,
#    `..`/absolute/drive rejected, no links/special nodes, ≤512 MB
#    compressed / ≤1 GB uncompressed, owner/permission bits dropped.
#    Violations → 422 (nothing applied); missing tar → 503.
#    Off-box a copy first via the download endpoint, then restore by name:
curl -s -o /tmp/cfg-restore.tar.gz \
  "$API/api/v1/backups/config-<domain>-<ts>.tar.gz/download"
curl -s -X POST $API/api/v1/backups/restore \
  -H 'Content-Type: application/json' -d '{"name":"config-<domain>-<ts>.tar.gz"}'
#    diff the extracted tree against $CONFIG_DIR / docker/freeswitch/conf,
#    then: docker compose -f rust/live-compose.yml restart rust-api freeswitch
# 6) Verify: GET /health, GET /api/v1/system/upgrade (boot_migrate:true),
#    spot-check extensions/gateways/dialplans, place a test call,
#    confirm its row in GET /api/v1/cdr.
```

**Escalation:** if no verified dump exists anywhere, stop and declare data
loss — do NOT `POST /backups/restore` on a marker and call it recovered
(the endpoint 422s and changes nothing). Rebuild empty via
Option A §rebuild-sequence (Migrator recreates the schema; re-bootstrap the
admin via `ohngea_init` / `POST /api/v1/domains/bootstrap`) and re-enter
tenant data from provider CDR exports + phone configs.
