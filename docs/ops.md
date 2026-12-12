# Ops — Deploy & Scale

## Docker (dev/prod)
```bash
docker build -t ohngea-pbx:test .  # node:20 Vite 819kB -> /app/static + python:3.14-slim uvicorn
docker compose up -d db valkey  # postgres:18-alpine 5434:5432 valkey:8-alpine 6379 VALKEY_URL+REDIS_URL compat healthchecks
DATABASE_URL=postgresql+asyncpg://ohngea:ohngea@localhost:5434/ohngea uv run alembic upgrade head  # 018 head HASH 32 cdr/recordings + RLS FORCE + 40 views
docker compose up -d --build  # api host 8010->container 8000 + frontend (nginx) host 8060->80 (ports from root .env)
curl http://localhost:8060/health  # 200 {"status":"ok"} via frontend proxy
curl http://localhost:8060/api/v1  # _links 42 incl xml_cdr cdr logs domain_limits sip_status
curl http://localhost:8010/health  # direct to api container, same 200
npm --prefix frontend run build # tsc && vite 819kB 13 precache 852KiB ; docker cp frontend/dist/. ohngea-api-1:/app/static/
```

`gunicorn.conf.py` `workers = nproc*2+1` `uvicorn.workers.UvicornWorker` `bind 0.0.0.0:8000` `timeout 120`.

## PostgreSQL HA
- Single central cluster `Patroni+etcd` or managed Cloud SQL.
- `cdr` `recordings` partitioned `HASH(domain_id)` 32 — `INSERT` routes, `SELECT ... WHERE domain_id=$1` prunes to 1 partition, `EXPLAIN` shows `Append` 1 child.
- Ops: `DETACH PARTITION recordings_p3` to archive tenant, `COPY` per tenant `VACUUM` per partition.
- `PgBouncer` transaction pooling between FastAPI `asyncpg` pool 100 and FS ODBC.

## FreeSWITCH K8
- `Deployment` `hostNetwork` or `RTPEngine/Kamailio` for RTP 16384-32768.
- `xml_curl.conf.xml` `gateway-url http://api:8000/api/internal/freeswitch/xml` `bindings="directory|dialplan|configuration"` `gateway-credentials $FS_XML_USER:$FS_XML_PASSWORD` + IP allow.
- ESL `8021` for `reloadxml`, `sofia rescan`, `uuid_kill` via `app/freeswitch/esl_client.py`.
- Rolling upgrade `sofia graceful` — control plane crash doesn't drop calls.

## Tuning
- `N=32` hash partitions power of two; benchmark `EXPLAIN ANALYZE` with 2000 tenants. For >5M rows/tenant, override to `LIST` per tenant `FOR VALUES IN ('<domain_id>')`.
- Valkey/Redis `directory:ext@domain`, `xml:{domain}:section` 60s, `idempotency:{key}` 24h dual VALKEY_URL REDIS_URL.
- `Link` pagination cap 100, `per_page` default 20, `q` uses `ilike`.
- `alembic` 018 head adds `log_view`/`domain_limit_view` perms to `superadmin` + `v_logs` `v_domain_limits` views; fresh DB needs `alembic upgrade head` else `403 log_view`.
- 12 provision vendors `templates/provision/{aastra,algo,avaya,cisco,fanvil,flyingvoice,grandstream,htek,poly,polycom,snom,yealink}/base.j2` plus per-model `poly/VVX250.j2 VVX450.j2 yealink/T29G.j2 T46S.j2 cisco/SPA122.j2 grandstream/GXP2170.j2` via `app/devices/provision.py render_provision(vendor,ctx,model)` `available_vendors()` 12.
- Live ESL `8021` `app/active_calls registrations operator_panel sip_status` use `esl_command("show channels as json")` `show registrations` `conference list` with DB fallback when FS absent — intentional mock: `active_calls total 0` `operator_panel active[] queues[]` when no FS, `sip_status connected false`. RLS `conference_centers vars` verified cross-tenant `test.example.com 01a027d9` vs `second.example.com 01a027e6` `total domain1 2 domain2 0` `vars isolated` `tests/test_rls_new.py:1 1 passed`.
- Frontend `frontend/dist 835kB` `vite build` `tsc && vite` `PWA 13 precache 868KiB` `playwright.config.ts projects chromium iPhone 14 Pixel 7` `comprehensive.spec.ts:136 mobile drawer 3/3 passed` `vitest 3 files 5 passed` `npm run build 819kB` `docker build --target frontend-builder` `4.58s` `Successfully built` proves `node:20-alpine npm install --legacy-peer-deps`.

## WebPhone WSS
- SIP over WebSocket via `sip.js 0.21` lazy-loaded in `frontend/src/context/WebPhoneContext.tsx` (persists `WebPhoneConfig {sip_uri,wss_url,auth_user,password,display_name,ice_servers}` per tenant+user key `webphone:cfg:{domain_id}:{sub}`).
- `GET/PUT /domains/{id}/webrtc_settings` (admin, tenant-isolated via `set_tenant`) returns `enabled, auth_mode (extension|webrtc|both), wss_url, ice_servers`; `POST /webrtc/credentials` issues per-extension or custom SIP `sip_uri/wss_url/auth_user/password` with RLS `set_tenant`.
- `sip_profiles` WSS persisted via `wss_port/wss_binding` fields (migration `024_sip_profiles_wss`) and reflected in `sofia` XML; `sofia profile internal wss-binding:7443` + cert enables WSS.
- Security: phase1 `POST /webrtc/credentials` returns `extensions.password` plaintext over TLS; rotate SIP passwords separately — phase2 will issue short-lived tokens (warn in docs).
- Caddy reverse-proxy example for WSS:
```
pbx.example.com {
  handle /wss/* {
    reverse_proxy freeswitch:5066
  }
}
sofia profile internal wss-binding:7443 + cert
```
- Vite does NOT proxy `/wss` (direct WSS to FreeSWITCH via `wss_url`); frontend `WSS URL must start with wss://` validated in `WebPhonePopup`.
- Topnav `WebPhoneButton` (`data-testid="webphone-btn"`, `Phone` icon, registration dot `webphone-registration-dot` gray/yellow/green/red) + `Dialog` popup `webphone-config-form` vs `webphone-dialpad` (`dial-input`, `call-btn` disabled when empty, `hangup-btn`, `incoming-banner`, 44px touch).
- `WebPhoneDock` fixed bottom-right `data-testid="webphone-dock"` (`dock-expand` collapsed timer/status) expands to panel via `onExpand`; full page `/phone` behind `RequireAuth` `data-testid="phone-page"` `grid md:grid-cols-2 gap-4` left `WebPhonePanel embedded` right placeholder `Queue controls coming Phase2 — see /call_centers for queue config. History summary + agent status here in Phase2.` (Phase2 queue/transfer deferred, no DB migration).

## Monitoring (T7 honesty)

- Liveness: `GET /health` (always 200 `{"status":"ok"}` — process alive, no
  dependency checks; semantics frozen, do NOT gate deploys on it alone).
- Readiness: `GET /api/v1/readyz` (unauthenticated, k8s/LB probe) — DB
  `SELECT 1` + live ESL `status` probe combined. 200 only when BOTH are up
  (`{"ready":true,...}`), else 503 `{"ready":false,"db":{...},"freeswitch":{...}}`.
- Prometheus: `GET /metrics` (`text/plain; version=0.0.4`, unauthenticated):
  `pbx_fs_connected`, `pbx_db_connected`, `pbx_registrations`,
  `pbx_channels`, `pbx_cdr_lag_secs` (`-1` = unknown/empty, never fake 0),
  `pbx_http_5xx_total`, `pbx_login_rejected_total`, `process_uptime_secs`.
- Freshness: `GET /api/v1/cdr/lag` (tenant-authed) — newest CDR vs now
  (`latest_stamp` + `timestamp_source` = `end_stamp|start_stamp|cdr_uuid_v7`;
  the table has no `created_at`, so v7-UUID time is the ingest proxy),
  `malformed_share`, `imports_15m`.
- Auth abuse: `GET /api/v1/auth/failures` (tenant-authed) — process-local
  5m/1h rejection counters by username + IP (`total_recorded` all-time).
  Resets on restart / per-replica (no shared store yet).
- Gateways: `GET /api/v1/gateways/status` (tenant-authed, `gateway_view`) —
  per-gateway `sofia status gateway <name>` reg state (`reg_state` =
  `REGISTERED|UNREGISTERED|REGISTERING|FAILED|DOWN|UNKNOWN`; read-only ESL,
  never reload/rescan/kill). FS down → all `UNKNOWN` + `connected:false`.
- Live state honesty: `GET /api/v1/active_calls` and
  `GET /api/v1/registrations` serve live ESL (`show channels as json` /
  `show registrations as json`) with per-row `source:"live"|"mock"`,
  top-level `connected` + `stale` flags, `oldest_leg_age_secs` (first-seen
  lower bound) and `by_profile` respectively. `?mock=1` forces the legacy
  mock-only view. Default FS-down is the labeled union
  (`source:"mock-fallback"`, `stale:true`) — never silent mock data.
- Truth in errors: count/aggregation paths (`/api/v1/system/*`,
  `/api/v1/analytics/*`, `/api/v1/cdr/stats|statistics|extension_summary|export|archive|lag`,
  `/api/v1/gateways/status`) answer **503 `{"detail":...}`** on DB failure
  instead of silent `0`/empty.
- Latency + tracing: status probes report measured `latency_ms` (real
  `Instant` around the ESL round-trip); every response carries `x-request-id`
  (echoed or UUIDv7-minted) and the access log records
  `method/path/status/latency_ms/request_id` (`error!` on 5xx).
- NOTE: the only `/api/internal/*` route is
  `POST /api/internal/freeswitch/xml` (mod_xml_cdr + FS xml_curl directory/
  dialplan/configuration). There is NO `/api/internal/freeswitch/health`.
- CDR spill via `cdr_pg_csv` spool if PG down, replay into correct partition on recovery.

### Pager runbook (alert → endpoint → threshold → action)

| Alert | Endpoint | Threshold | Action |
|---|---|---|---|
| API down | `GET /api/v1/readyz` | `ready:false` or 503 > 2 min | Check `db.ok` vs `freeswitch.connected`; restart API pod only if `db.ok:true` + FS up (else fix dep first) |
| DB unreachable | `GET /metrics` `pbx_db_connected` | `== 0` for 5 min | Fail over / restore Postgres; API 503s on counts paths meanwhile (by design) |
| FS disconnected | `GET /metrics` `pbx_fs_connected` | `== 0` for 5 min | `fs_cli -x status`; ESL `8021` + `FS_ESL_PASSWORD`; live endpoints serve labeled fallback meanwhile |
| CDR ingest stalled | `GET /metrics` `pbx_cdr_lag_secs` / `GET /api/v1/cdr/lag` | `> 900` for 15 min (or `imports_15m == 0` in business hours) | Verify mod_xml_cdr `gateway-url` + FS→API reachability; check `malformed_share` spike (bad XML) |
| 5xx spike | `GET /metrics` `pbx_http_5xx_total` | rate `> 0.05/s` for 5 min | Correlate `x-request-id` in logs; check `readyz` + DB |
| Auth attack | `GET /api/v1/auth/failures` | `window_5m > 50` or single IP `> 20/5m` | Block IP at edge (nginx/fail2ban own the throttle — A4; API counters are observe-only), rotate creds if a user spikes |
| Gateway down | `GET /api/v1/gateways/status` | any `reg_state` in `FAILED/DOWN/UNREGISTERED` > 10 min | `sofia status gateway <name>` from fs_cli; check creds/network; `rescan` (writes stay operator-initiated) |
| Stale snapshots | `GET /api/v1/registrations` | `stale:true` > 10 min | Same as FS-disconnected path; treat counts as last-known |
| Process restart loop | `GET /metrics` `process_uptime_secs` | resets / `< 300` repeatedly | CrashLoop: inspect logs for panic/OOM before redeploy |
