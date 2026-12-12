# Final Review Residuals — Fix Report

Wave: final-fix (single wave, complete). All 5 Important + 6 applicable Minors fixed.
Item (9) is BACKLOG by instruction — not touched, noted below.

## Files changed (allowed set only)

- `docs/runbooks.md` — (1) ground-truth table to T6 contract + RB-5 rewrite + (8) auth/failures no-perm note
- `.gitignore` — (2) both live rotation-secret load confs
- `rust/crates/pbx-api/src/main.rs` — (3) `CHANGE_ME` in release gate (one line)
- `rust/crates/pbx-api/src/auth.rs` — (4) `record_login_rejection` calls only (throttle logic untouched)
- `rust/crates/pbx-api/src/tenant.rs` — (6) empty-pass reject in release (one condition)
- `frontend/src/routes/Extensions.tsx` — (5) PATCH strips password + rotate affordance
- `docs/prod-hardening.md` — (7)(10) two §6 Upgrade-note lines
- `rust/crates/pbx-core/src/auth.rs` — (11) `Claims.aud` comment fix (comment only)

## (1) runbooks.md vs backup.rs — FIXED, verified statement-by-statement

- Endpoints row: added `GET /api/v1/backups/{name}/download` (streamed 64 KiB chunks) — router `backup.rs:1040-1062`, handler `943-1004`.
- `BACKUP_DIR`/`CONFIG_DIR` row: ref corrected to `backup.rs:202-223` (relative `CONFIG_DIR` anchored at CWD).
- DB-dump row rewritten: `pg_dump` xor sqlite copy; missing tool/failure/unusable output → 503, partial removed, markers never written (`298-390`).
- Restore-`.sql` row rewritten: marker/empty/non-image → 422, live DB untouched; postgres replays via `psql` with SQL fallback, sqlite validates magic before copy (`740-874`).
- Restore-`.tar.gz` row rewritten: real extraction into `CONFIG_DIR` with gzip-magic, streamed ≤10k-member listing, traversal/absolute/drive rejection, link/special-node rejection, 512 MB compressed / 1 GB uncompressed caps, `--no-same-owner/permissions`; violations → 422, missing tar → 503; `{"restored": true, "files": N}` (`144-200`, `470-737`, `875-889`).
- RB-5 steps 2/4/5 rewritten to the T6 contract (pre-T6 markers → 422; config tarball really extracts; download endpoint for off-box copy); escalation updated (marker restore 422s, changes nothing).
- `main.rs` line refs bumped `14-28` → `14-29` (table + §1 + RB-2) to match the (3) insertion.

## (2) Live rotation secrets — FIXED + verified

- Added exact paths to `.gitignore` (Local overrides/secrets):
  `rust/tests/sipp/load/xml_curl.load.conf.xml`,
  `rust/tests/sipp/load/xml_cdr.load.conf.xml`.
- `git check-ignore -v` exits 0 on both (matched by `.gitignore:199,200`).
  The `.tpl` sources stay tracked; only the generated real-secret files are ignored.
  The `.tpl` "gitignored by policy" claim is now true.

## (3) Release boot gate `CHANGE_ME` — FIXED, one line

- `main.rs`: added `&& s.trim() != "CHANGE_ME"` to the release guard.
  `#[cfg(not(debug_assertions))]` scoping untouched — debug keeps the test-secret fallback.
  Now mirrors the per-request panic gate in `pbx-core/src/auth.rs` (`test-secret` /
  `dev-secret-change` / `CHANGE_ME`) and `mfa.rs::reset_secret` exactly.

## (4) `auth/failures` + `pbx_login_rejected_total` never fed — FIXED + verified e2e

- `login_rejected()` (every handler-side login failure incl. the 429 trip): added
  `crate::metrics::record_login_rejection(username_raw, ip)` — throttle logic untouched.
- `throttled()` (middleware trips that never reach a handler): added the same call for
  `login` + `mfa_verify` surfaces (tagged by endpoint; no account key is plumbed there).
  Reset-request/confirm trips deliberately excluded — reset abuse is not login rejections
  and would corrupt the `by_username_1h` breakdown. Throttle allow/record flow unchanged.
- Verified with a temporary integration test (created, passed, deleted):
  real empty-password 401 grew `pbx_login_rejected_total` and appeared in
  `GET /api/v1/auth/failures` (`total_recorded`, `window_5m`).
- Re-ran `system_test::db_down_counts_503` (alone, `--ignored`): **ok** (5xx growth assertion intact).
- Re-ran suites: `--lib` 104 passed (incl. all `auth::tests` throttle + `metrics::tests` +
  `backup::tests` + `extensions::tests`), `auth_shape_test` 9 passed,
  `refresh_rotation_test` 2 passed, `ui_contract_test` 10 passed,
  `system_test` 17 passed / 1 ignored.
- Follow-up (not editable here — `metrics.rs` out of scope): the HELP text
  `pbx_login_rejected_total … (A4 throttle wiring pending; lower bound)` and the module-doc
  "not yet wired" paragraph are now stale; same for the `auth.rs`-side comment if any
  restates pending wiring.

## (5) Extensions UI password-rotate — FIXED (preferred option: wired rotate)

- `save()`: `password` is now always stripped from PATCH payloads when editing
  (PATCH rejects the key with 422 — old code sent it whenever non-blank: dead-end toast).
- Edit dialog: password input replaced with a **Rotate password** button calling
  `POST /extensions/{id}/rotate`; the once-returned secret renders inline (`<code>`)
  with "shown once" hint, cleared on open. Create dialog unchanged (password via POST).
- Verifiable in-repo, so the strip-only fallback was NOT needed:
  `vitest run src/routes/Extensions.test.tsx` 3 passed; `tsc --noEmit` clean;
  `npm run build` (`tsc && vite build`) succeeds.

## Minors

- (6) `tenant.rs`: release FS-Basic gate is now `pass.is_empty() || pass == "ClueCon"`
  (one condition; debug fallback untouched). Closes `user:` (empty-password) auth.
- (7) §6: bcrypt >72 B fail-closed line added (`MAX_PASSWORD_BYTES`, unverifiable marker / `false`).
- (10) §6: `call_timeout` 60 s clamp line added (`FRAUD_MAX_CALL_TIMEOUT_SECS`, `fs_xml.rs:410-476`).
- (11) `Claims.aud` stale comment fixed (comment only): verified against jsonwebtoken 11.1.0
  source (`validation.rs`: missing `aud` → `TryParse::NotPresent` → `_` arm → Ok, and
  `required_spec_claims` defaults to `["exp"]`) that the serde default decodes pre-`aud`
  session tokens as `access` — so the upgrade's forced re-login comes from the required
  `JWT_SECRET` rotation, not the audience check; reset links stay strict (no default → fail closed).
- (8) auth/failures no-perm intentional: one ground-truth row in `docs/runbooks.md`
  (tenant JWT only, no dedicated perm — observe-only aggregates, process-local).

## (9) BACKLOG — not touched

- Batch `dial_string` UUID-vs-label: no change, per instruction.

## Verify

- `cargo test -p pbx-core`: 8 passed. `cargo test -p pbx-api --lib`: 104 passed.
  Integration: auth_shape 9, refresh_rotation 2, ui_contract 10, system 17+1 ignored;
  `db_down_counts_503 --ignored`: ok. Temp e2e counter test: ok (deleted afterwards).
- Frontend: `tsc --noEmit` clean, `vitest` Extensions 3 passed, `npm run build` succeeds.
- `cargo fmt --check`: my 4 Rust files clean. Pre-existing diffs in
  `remaining_c.rs` + `live_fs_C_test.rs` (other tracks) left untouched.
- `cargo clippy -p pbx-api --lib --bins -p pbx-core --all-targets -- -D warnings`: clean.
  `--all-targets` on pbx-api fails on a pre-existing doc-lint in the committed,
  other-track `tests/live_fs_load_test.rs:59` — untouched (out of scope).
- `git status`: only the 8 allowed files modified (+ this report untracked);
  pre-existing dirt (`DevicePicker.tsx`, `WebPhonePanel.tsx`, untracked plans/specs) untouched.
  Final commit stages ONLY the 8 files + this report.
