# Prod Hardening — Auth Throttle + Edge Defense (track A4)

Defense in depth for the login surface, outermost first. All of this is
additive: no live compose file, no live-tested FreeSWITCH conf, and no
`lib.rs` middleware was changed to get here.

## 1. Edge: nginx `limit_req` + LAN-only provision

`frontend/nginx.conf` (compose edge, ships as `conf.d/default.conf` so the
`limit_req_zone`s live at its top level) and the FreeBSD turnkey pair
`freebsd/port/www/ohngea/files/nginx.conf` (zones, `http` context) +
`ohngea.conf` (per-location use):

| zone  | rate  | applied to |
| ----- | ----- | ---------- |
| login | 5r/m  | `/auth/login`, `/api/v1/auth/login`, `/auth/mfa/verify`, `/api/v1/auth/mfa/verify`, `/auth/password-reset/*`, `/api/v1/auth/password-reset/*` |
| api   | 30r/s | `/api/`, `/auth/` (everything else) |
| prov  | 10r/s | `/provision/` + RFC1918/loopback `allow`, `deny all` |

Bursts: login 3, api 60, prov 20 (all `nodelay` — excess gets 503, not delay).
`/provision/` is LAN-only by design: off-LAN phones use VPN or the
authenticated API. `large_client_header_buffers` is unchanged on both edges
(admin JWTs ~8.5k ride in `Authorization`; the 16k/32k buffers stay).

## 2. App: in-house fixed-window throttle (`pbx-api/src/auth.rs`)

Std-only (`HashMap` + `Mutex` + `OnceLock`, no new crates): a `route_layer`
middleware on the auth router keys per endpoint and counts fixed windows:

| endpoint | key | limit |
| -------- | --- | ----- |
| login | per (ip, username) + per-ip spray backstop | 10/min + 60/min |
| mfa verify | per (ip, mfa_token signature tail) | **5/min** |
| mfa confirm | per (ip, user) | **5/min** |
| password-reset request | per (ip, email) + per-ip aggregate | 5/5min + 20/5min |
| password-reset confirm | per ip | 10/5min |

Only failed logins consume the login budget and one success clears the
per-(ip,user) counter (middleware probes, the handler records) — successful
logins never trip it. The verify key uses the token's trailing signature
chars: the JWT head is constant, so head-keying would merge every challenge
from one IP into one bucket. The confirm bucket bounds guesses against the
10-minute pending secret per session.

Trips answer `429 {"detail": "rate limited, retry later"}` and `warn!` with
the `login rejected: throttled` prefix so fail2ban counts them. Client IP is
first `X-Forwarded-For` hop → `X-Real-IP` → `direct`; every auth failure warn
carries it as `client=<ip>` (`client=direct` = no forwarding headers, skipped
by the fail2ban `ignoreregex`). Keying is per-account/per-token (not just
per-IP) so the shared-process test suites — which present no forwarding
headers and share the `direct` key but use unique usernames/tokens — never
trip these limits; per-IP spraying above them is an nginx/fail2ban problem.

## 3. MFA enrol: pending-secret + confirm-code activation

`POST /auth/mfa/enroll` (and `/api/v1/...`) no longer activates on write: it
stages a pending secret (10-minute TTL, process-local map) and returns
`{secret, otpauth_url, pending: true, expires_in: 600}`. Until
`POST /auth/mfa/confirm` (`{code}`, full session token — a `mfa:pending`
token is rejected) verifies a code against it, **password login keeps working
with no MFA challenge**. Confirm persists `user_totp_secret`, consumes the
pending entry (a second confirm → `422 no pending enrolment`), and audit-logs
(`mfa enroll pending issued` / `mfa enrolled` / `mfa verify ok` infos;
`mfa verify rejected` / `mfa confirm rejected` warns). Guesses are throttled
5/min per (ip,user) (`429` + `mfa confirm rejected: throttled` warn) so the
10-minute pending window cannot be brute-forced session by session.

Caveat: pending state is process-local. Behind multiple API replicas, pin
enrol+confirm to one replica (sticky sessions) or promote to a shared store
(needs a migration — follow-up, out of scope here).

## 4. fail2ban (`docker/fail2ban/`)

- `filter.d/ohngea-api.conf` — app-log `login rejected*` / `mfa verify
  rejected` / `mfa confirm rejected` / `refresh rejected` / `reset confirm rejected` (all anchored on
  `client=<HOST>`), access-line `status=401/403` (fire once the lib.rs
  follow-up below lands), plus nginx combined-log 401/403 on auth paths
  (TCP-peer IP — authoritative behind the edge). The `client=direct`
  `ignoreregex` matches both pretty and JSON renderings.
- `filter.d/freeswitch-auth.conf` — `sofia_reg_parse_auth failed`,
  `Rejected by acl`, event-socket auth failures.
- `jail.d/ohngea.conf` — `[ohngea-api]` 10/300s→1h, `[ohngea-api-hard]`
  30/3600s→24h, `[ohngea-freeswitch]` 5/300s→1h. Adjust `logpath` per site
  (API log + nginx access logs; FS log or docker backend) and verify with
  `fail2ban-regex` before enabling.

Follow-up (NOT done here — `lib.rs` is owned by another track): one-line
`warn!` on 401/403 inside `request_log_middleware` with the client IP, e.g.
`tracing::warn!(method, path, status, client, "request denied")`, so app
access lines can ban without tailing the nginx log.

## 5. ESL lockdown (RECIPE — not wired into the live stack)

New prod-only files (the live `autoload_configs/event_socket.conf.xml` and
`acl.conf.xml` are consumed by the B/C suites and untouched):

- `docker/freeswitch/conf.prod/event_socket.conf.xml` — loopback bind,
  `@@ESL_PASSWORD@@` placeholder, `apply-inbound-acl esl-loopback`.
- `docker/freeswitch/conf.prod/acl-esl-loopback-snippet.xml` — the
  `esl-loopback` list (127.0.0.1/32 + ::1/128, default deny).

Why loopback breaks compose: the API container dials ESL at the FreeSWITCH
*container IP* (`freeswitch:8021`), not the FS container's loopback — binding
`127.0.0.1` there severs the API's ESL control path (`reloadxml`, `sofia
rescan`, `uuid_kill`). Prod recipe: **no host `ports:` publish for 8021**
(container-network only) + rotated secret + loopback ACL on single-host; the
`127.0.0.1` bind in the recipe file applies to single-host / FreeBSD turnkey
where API and FS share the box.

Secret rotation: pull `ESL_PASSWORD` from a secret store at deploy time into
the prod overlay (never commit it), restart FS or `reload mod_event_socket`;
rotate quarterly and on any staff/API-host change.

## 6. Upgrade notes (Track A1 fix round)

Deploying the secret-defaults + token-isolation release is a flag day for
credentials — plan a maintenance window:

- **Access tokens: forced re-login.** Session decoders now require
  `aud = "access"` (jsonwebtoken 11 rejects tokens carrying an unexpected
  or missing audience once an expected audience is configured). Tokens
  minted before the upgrade carry no `aud` and fail closed → every user
  re-logins. Rotating `JWT_SECRET` at upgrade (required — release refuses
  `test-secret` / `dev-secret-change` / `CHANGE_ME`) invalidates them
  anyway.
- **Password-reset links: re-request.** Reset decoders require
  `purpose = "password-reset"` AND `aud = "password-reset"`; pre-upgrade
  links (no `aud`) fail closed. Users with an in-flight link must request
  a fresh one. Already-consumed links stay dead (marker-vs-hash check).
- **Compose now fails closed on missing secrets.** `live-compose.yml` and
  the `fs`/`rust` overlays require `FS_JWT_SECRET`, `POSTGRES_PASSWORD`,
  `FS_ESL_PASSWORD`, `FS_XML_PASSWORD` (no defaults). Set all four before
  restarting or the API container exits with a `set ... to ...` message.
- **FreeSWITCH Basic creds.** Release refuses the factory
  `freeswitch:ClueCon` pair — and any user still on the `ClueCon`
  password. Rotate `FS_ESL_PASSWORD` / `FS_XML_PASSWORD` and update
  `xml_curl.conf.xml` gateway-credentials to match.
- **FreeBSD turnkey.** `ohngea_init` rotates every leftover placeholder
  (`CHANGE_ME`, `dev-secret-change`, `ClueCon`) on first boot and migrates
  old-format env files (injects `POSTGRES_PASSWORD`, rewrites the DSN);
  fresh installs print the generated admin password in the ready banner.
- **No `default_password` anywhere.** `docker/freeswitch/conf/vars.xml`
  no longer ships `default_password=1234`; extensions authenticate with
  their own per-extension secret from the API directory.
- **Over-long passwords (>72 bytes) now fail closed.** bcrypt truncates
  past 72 bytes, so `hash_password` stores an unverifiable marker and
  `verify_password` returns `false` for longer inputs instead of checking
  a silently-truncated prefix (`pbx-core/src/auth.rs:MAX_PASSWORD_BYTES`).
  Users with such passwords must reset to a ≤72-byte password after upgrade.
- **Extension `call_timeout` is clamped to 60 s.** Originated legs use
  `effective_call_timeout` (`FRAUD_MAX_CALL_TIMEOUT_SECS = 60`,
  `pbx-api/src/fs_xml.rs:410-476`): values above 60 are clamped, never
  honored. Re-check dialplan timeout expectations after upgrade.
