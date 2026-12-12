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

## 2026-12-12 — Task 2: B core suite (ext/dialplan/sofia-gw/vars/cdr) GREEN

Suite: `rust/crates/pbx-api/tests/live_fs_B_test.rs`, `live_B_core`
(`#[ignore]`, loud-fail). Isolated label `live-b.local`, per-fn DELETE.
Final: `FS_ESL_HOST=127.0.0.1 FS_ESL_PORT=8022 cargo test -p pbx-api
--test live_fs_B_test -- --ignored --nocapture` → **ok, 1 passed, ~3.4s**
(all 5 features; host ESL 8022, host API 8011).

- RED (TDD): `error: no test target named 'live_fs_B_test'` before the file
  existed — expected FAIL per brief Step 2.
- FAIL (ext cleanup 404): seeded ext under a separate `domains` row
  (`domain_id`) — but extension GET/PATCH/DELETE scope strictly to the
  caller tenant (`find_extension_row` has no superadmin bypass), so the
  admin token could not DELETE the cross-tenant row. Related: stub login
  mints a static domain-`default` access token, so no scoped token exists.
  Fix (test): seed under the caller tenant with `dial_string=live-b.local`;
  `single_user_document` resolves `9001@live-b.local` via the compat shim
  and same-tenant DELETE works. Follow-ups seeding other features under a
  real domain row will hit the same wall — take the shim or add a scoped
  test token.
- FAIL (dialplan DELETE 500): `delete_dialplan` deleted the parent row
  before its details — sqlite test schema has NO `ON DELETE CASCADE`
  (pg migration does), so FK violation → 500. Fix (product,
  `rust/crates/pbx-api/src/dialplans.rs`): delete details first, then the
  parent — matches existing `delete_tc_dialplan` ordering; no-op on pg.
- FAIL (cdr GET 404): Basic JSON import resolves the domain from payload
  tags; plain-JSON fields are invisible to `find_tag`, so the row landed
  under the nil tenant and the Bearer GET missed. Fix (test): import to
  `/api/v1/cdr/import?key_value=call@default` — `fs_domain_id` resolves
  the `default` row (stub login guarantees it) exactly like an xml_curl
  hunt. 201 + `cdr_uuid`, GET polls `NORMAL_CLEARING billsec>=1`.
- FAIL→FIX (product, perf): every extension POST burned exactly ~60s
  (4/4 runs; reproduced offline, no FS involved). Root cause:
  `create_extension` opens `tenant_txn` (holds the only connection of the
  1-connection sqlite pool) then calls `extension_limit(db)` + `count(db)`
  on the POOL → two sequential 30s sqlx acquire timeouts, swallowed by
  `unwrap_or`. Same pattern in batch (`extension_limit`+`count`) and
  import (`over_limit`) — and it fails parallel tests outright
  (`txn failed: Failed to acquire connection from pool`). Fix
  (`rust/crates/pbx-api/src/extensions.rs`): `extension_limit`,
  `count_extensions`, `over_limit` now generic over `ConnectionTrait`
  (like `upsert_linked_mailbox`); post-`begin` sites pass `&txn`.
  Result: live suite 63s → 3.4s; `extension_parity_test` 61s+1 failure →
  1s, 2 passed; `telephony_test` 485s/7-fail (stashed baseline) → ~5s.
- PRE-EXISTING (not Task 2, left as-is): `telephony_test`
  `fs_xml_served_from_db_state` (expects `s3cret-pw` in directory XML)
  and `fs_directory_per_user_enriched_vars_and_scoped` (expects
  `number-alias`) fail identically on the stashed baseline — their seeds
  pass `domain` string with no domains row and no `dial_string`, so the
  fetch only renders the fallback shell. Same shim fix as ext_B would
  green them; owned by whoever owns those tests.
- Product surface NOT changed: all handler request/response shapes
  identical on pg (txn-scoped reads, details-first delete are no-ops
  there); `cargo fmt --check` + `clippy -D warnings` clean.
- Per-feature needles (all live-asserted): directory
  `<user id="9001"` + `extension_uuid`; dialplan `bridge` action;
  `sofia.conf` `<profile name="live-b-prof">` + lowercase gateway uuid +
  live `sofia status` RUNNING; `vars.xml`
  `<X-PRE-PROCESS cmd="set" data="live_b_var=live-b-val"`; CDR 201 +
  `NORMAL_CLEARING`.
