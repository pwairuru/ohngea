# Live FS B — findings log

Stack: `rust/live-compose.yml` (db + rust-api + freeswitch). Runner: `rust/tests/live_fs_B.sh`.
Suite binary (Task 2): `rust/crates/pbx-api/tests/live_fs_B_test.rs` (isolated domain `live-b.local`).

## 2026-12-12 — Task 1: stack boot (B-core compose)

- FAIL (first boot): `rust-db-1` exited(1) on `postgres:18-alpine`.
  `docker logs` root cause: 18+ images refuse a volume mounted directly at
  `/var/lib/postgresql/data` (major-version subdir layout, `pg_ctlcluster`
  compat). Fix in `rust/live-compose.yml`: mount `live-b-pgdata` at
  `/var/lib/postgresql`. Retry → `db` Healthy. No FS involvement.
- PASS (retry): `docker compose config` clean; `up -d --build` green
  (`RUST_API_PORT=8011`, `LAN_IP=192.168.100.136`; host `:8001`/`:5432`
  taken by other services, so 8011 + unpublished db port).
- PASS: `curl http://127.0.0.1:8011/health` → `{"status":"ok","version":"0.1.0"}`.
- PASS: ESL `127.0.0.1:8022` reachable from host.
- PASS: `docker exec rust-freeswitch-1 fs_cli -x status` → `UP ... is ready`
  (FreeSWITCH 1.10.12, 0 sessions). No `Exited 255` — safarov pinned digest
  boots clean with the stock `docker/freeswitch/conf` volume.
- PASS: `fs_cli -x "sofia status"` → `internal` + `external` profiles RUNNING.
- OBSERVE (non-blocking for B): sofia `Data` shows `sip:mod_sofia@192.168.1.108:5060`
  (container interface IP), not the passed `LAN_IP=192.168.100.136`. B suite
  (xml_curl + ESL over TCP) does not depend on ext-sip-ip; revisit for C
  (sipp bridge) if SIP signalling misroutes.
- OBSERVE: `event_socket.conf.xml` `apply-inbound-acl e2e-all` allows
  `127.0.0.1/32` + `172.16.0.0/12` + `192.168.0.0/16` — covers host ESL
  (127.0.0.1:8022) and in-container `rust-api`→`freeswitch:8021` (172.x).
  No ACL change needed.
- EXPECTED-FAIL (Task 2 owns): `bash rust/tests/live_fs_B.sh` passes all
  waits (db healthy → api up → esl reachable) then stops at
  `error: no test target named 'live_fs_B_test'` — binary lands in Task 2.
