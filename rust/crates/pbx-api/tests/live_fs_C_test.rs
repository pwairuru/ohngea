//! Live C bridge: real SIP legs via the in-compose sipp service.
//!
//! Two sipp UAs register `1001`/`1002` against the live FreeSWITCH
//! (`internal` profile, domain `live-b.local`); the test originates
//! `user/1001@live-b.local` bridged to `user/1002@live-b.local`, polls
//! `show channels as json` for the real uuid, holds the answered call so
//! billing accrues, `uuid_kill`s it, then polls the live API CDR list for
//! the REAL `mod_xml_cdr` row (`NORMAL_CLEARING`, `billsec>=1`).
//!
//! Run: `FS_ESL_HOST=127.0.0.1 FS_ESL_PORT=8022 cargo test -p pbx-api
//! --test live_fs_C_test -- --ignored --nocapture`
//! Requires: live stack (`rust/live-compose.yml`) **plus** the `sipp`
//! service (`docker compose -f rust/live-compose.yml up -d sipp`).
//! Fails loudly when FS is down or the sipp regs are absent — no mocks.
//!
//! Live-API seeding goes over HTTP (the test_app sqlite DB is NOT the live
//! DB): `LIVE_API_BASE` or `http://127.0.0.1:${RUST_API_PORT:-8011}`.
//! First run bootstraps `live-b.local` + admin on the disposable live DB.

use std::process::Command;

/// Isolated C-suite domain + sipp users. Seeded into the LIVE api DB over
/// HTTP; per-run DELETE cleanup. Never prod.
const LIVE_DOMAIN: &str = "live-b.local";
const USER_A: &str = "1001";
const USER_B: &str = "1002";
const USER_PW: &str = "1234";
const ADMIN_USER: &str = "admin";
/// Fixed admin password for the disposable live stack (first bootstrap wins;
/// re-runs reuse it; `down -v` resets). Overridable via `LIVE_C_ADMIN_PW` so
/// parallel suites/operators can share one secret.
const ADMIN_PW: &str = "live-c-admin-pw";

fn admin_pw() -> String {
    std::env::var("LIVE_C_ADMIN_PW").unwrap_or_else(|_| ADMIN_PW.to_owned())
}

/// Per-process curl body file: the fixed `/tmp/...` path races when tests
/// run in parallel; pid-suffix it.
fn curl_body_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("opencode-live-c-body-{}.json", std::process::id()))
}

fn live_api_base() -> String {
    if let Ok(u) = std::env::var("LIVE_API_BASE") {
        return u.trim_end_matches('/').to_owned();
    }
    let port = std::env::var("RUST_API_PORT").unwrap_or_else(|_| "8011".to_owned());
    format!("http://127.0.0.1:{port}")
}

/// Minimal curl JSON helper: (http_status, parsed body or Null).
fn curl_json(
    method: &str,
    url: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, serde_json::Value) {
    let mut cmd = Command::new("curl");
    let body_path = curl_body_path();
    cmd.arg("-s")
        .arg("-m")
        .arg("15")
        .arg("-o")
        .arg(&body_path)
        .arg("-w")
        .arg("%{http_code}")
        .arg("-X")
        .arg(method)
        .arg("-H")
        .arg("content-type: application/json");
    if let Some(t) = token {
        cmd.arg("-H").arg(format!("authorization: Bearer {t}"));
    }
    if let Some(b) = body {
        cmd.arg("-d").arg(b);
    }
    cmd.arg(url);
    let out = cmd
        .output()
        .expect("curl must be installed for live C tests");
    let status: u16 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    let raw = std::fs::read_to_string(&body_path).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
    (status, v)
}

/// Loud-fail gate: real ESL `status` must look like a live FS reply.
/// `try_api` returns `None` when FS is down — never a mock fallback here.
fn require_live_esl() -> pbx_fs::esl::RealEs {
    let esl = pbx_fs::esl::RealEs::from_env();
    let status = esl.try_api("status");
    assert!(
        status.is_some(),
        "live FS required: ESL {}:{} unreachable (start `docker compose -f rust/live-compose.yml up -d --build db rust-api freeswitch sipp`; if the switch recently (re)booted with empty API ACLs, `docker compose -f rust/live-compose.yml restart freeswitch`)",
        esl.host,
        esl.port
    );
    let body = pbx_fs::esl::strip_esl_body(status.as_deref().unwrap_or(""));
    assert!(
        pbx_fs::esl::is_connected_body(body),
        "ESL answered but not a live FS status: {body:?}"
    );
    esl
}

/// Log in over HTTP against the disposable live DB, bootstrapping
/// `live-b.local` + admin on first run (public endpoint, 409 once a user
/// exists). Login-first probing: if our secret already works (re-run, or a
/// sibling suite bootstrapped with the same `LIVE_C_ADMIN_PW`), no bootstrap
/// call is made. Returns a live Bearer token.
fn live_login(base: &str) -> String {
    let pw = admin_pw();
    let payload = serde_json::json!({
        "username": ADMIN_USER,
        "password": pw,
        "domain": LIVE_DOMAIN,
    })
    .to_string();
    let login = || {
        curl_json(
            "POST",
            &format!("{base}/api/v1/auth/login"),
            None,
            Some(&payload),
        )
    };
    let (s, v) = login();
    if s == 200 {
        return v["access_token"]
            .as_str()
            .expect("login must return access_token")
            .to_string();
    }
    let (s, st) = curl_json(
        "GET",
        &format!("{base}/api/v1/domains/bootstrap/status"),
        None,
        None,
    );
    assert_eq!(s, 200, "live api bootstrap status: {st}");
    if st
        .get("needs_setup")
        .and_then(|x| x.as_bool())
        .unwrap_or(false)
    {
        let payload = serde_json::json!({
            "domain_name": LIVE_DOMAIN,
            "admin_username": ADMIN_USER,
            "admin_password": pw,
        })
        .to_string();
        let (s, v) = curl_json(
            "POST",
            &format!("{base}/api/v1/domains/bootstrap"),
            None,
            Some(&payload),
        );
        assert!(
            s == 201 || s == 409,
            "live api bootstrap (201 first run, 409 after): got {s} {v}"
        );
        let (s, v) = login();
        assert_eq!(s, 200, "live api login as {ADMIN_USER}: {v}");
        return v["access_token"]
            .as_str()
            .expect("login must return access_token")
            .to_string();
    }
    panic!(
        "live api login rejected (status {s}) and the live DB is already bootstrapped by someone else: set LIVE_C_ADMIN_PW to the shared secret or reset the disposable stack (`docker compose -f rust/live-compose.yml down -v`)"
    );
}

/// Infra ACL setup: ensure the `e2e-all` list (loopback + compose + LAN)
/// exists in the LIVE db BEFORE any reloadxml. Rationale: FS resolves
/// `acl.conf` (and thus the ESL `apply-inbound-acl`) via mod_xml_curl;
/// with zero rows the API serves empty `<network-lists/>` and a freshly
/// (re)booted FS locks ESL out. Seeding here (idempotent) makes the suite
/// repeatable across `up --build` recreates; the rows persist in the
/// disposable live DB volume (`down -v` wipes them).
fn ensure_infra_acl(base: &str, token: &str) {
    const WANT: [&str; 3] = ["127.0.0.1/32", "172.16.0.0/12", "192.168.0.0/16"];
    let (s, v) = curl_json(
        "GET",
        &format!("{base}/api/v1/access_controls"),
        Some(token),
        None,
    );
    assert_eq!(s, 200, "list acls: {v}");
    let mut uuid = v["data"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .find(|a| a.get("name").and_then(|x| x.as_str()) == Some("e2e-all"))
        .and_then(|a| a.get("access_control_uuid").and_then(|u| u.as_str()))
        .map(|u| u.to_string());
    if uuid.is_none() {
        let payload =
            serde_json::json!({"name": "e2e-all", "access_control_default": "deny"}).to_string();
        let (s, v) = curl_json(
            "POST",
            &format!("{base}/api/v1/access_controls"),
            Some(token),
            Some(&payload),
        );
        assert_eq!(s, 201, "seed e2e-all: {v}");
        uuid = v["access_control_uuid"].as_str().map(|u| u.to_string());
    }
    let uuid = uuid.expect("e2e-all must exist");
    let (s, v) = curl_json(
        "GET",
        &format!("{base}/api/v1/access_controls/{uuid}/nodes?per_page=100"),
        Some(token),
        None,
    );
    assert_eq!(s, 200, "list acl nodes: {v}");
    let have: Vec<String> = v["data"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|n| {
            n.get("node_cidr")
                .and_then(|c| c.as_str())
                .map(|c| c.to_string())
        })
        .collect();
    for cidr in WANT {
        if have.iter().any(|c| c == cidr) {
            continue;
        }
        let payload = serde_json::json!({"node_type": "allow", "node_cidr": cidr}).to_string();
        let (s, v) = curl_json(
            "POST",
            &format!("{base}/api/v1/access_controls/{uuid}/nodes"),
            Some(token),
            Some(&payload),
        );
        assert_eq!(s, 201, "seed acl node {cidr}: {v}");
    }
}

/// Seed one extension row in the LIVE db (409-tolerant: delete + recreate so
/// a stale row with a wrong password can never 403 the sipp REGISTER).
/// NOTE: no `dial_string` label (the B-suite compat shim) — on the live DB
/// the `live-b.local` domains row exists so directory resolves by tenant;
/// a stored bare-domain dial-string would be emitted as the user's
/// `dial-string` param and break `originate user/...` (mod_dptools dials
/// the param verbatim). NULL renders the `${sofia_contact(...)}` default.
/// Returns the extension_uuid.
fn seed_live_extension(base: &str, token: &str, ext: &str) -> String {
    let payload = serde_json::json!({
        "extension": ext,
        "password": USER_PW,
    })
    .to_string();
    let (s, v) = curl_json(
        "POST",
        &format!("{base}/api/v1/extensions"),
        Some(token),
        Some(&payload),
    );
    if s == 201 {
        return v["extension_uuid"]
            .as_str()
            .expect("create must return extension_uuid")
            .to_string();
    }
    assert_eq!(s, 409, "seed ext {ext}: unexpected {s} {v}");
    // Stale rows: resolve ALL matches + delete each (duplicate rows can
    // accumulate across runs; every one must go or the lookup may serve a
    // labelled twin) + recreate.
    let (s, v) = curl_json(
        "GET",
        &format!("{base}/api/v1/extensions?per_page=100"),
        Some(token),
        None,
    );
    assert_eq!(s, 200, "list extensions: {v}");
    let uuids: Vec<String> = v["data"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|e| e.get("extension").and_then(|x| x.as_str()) == Some(ext))
        .filter_map(|e| {
            e.get("extension_uuid")
                .and_then(|u| u.as_str())
                .map(|u| u.to_string())
        })
        .collect();
    assert!(
        !uuids.is_empty(),
        "conflicting ext {ext} rows must be listable"
    );
    for uuid in &uuids {
        let (s, _) = curl_json(
            "DELETE",
            &format!("{base}/api/v1/extensions/{uuid}"),
            Some(token),
            None,
        );
        assert!(
            s == 200 || s == 204 || s == 404,
            "delete stale ext {ext}: {s}"
        );
    }
    let (s, v) = curl_json(
        "POST",
        &format!("{base}/api/v1/extensions"),
        Some(token),
        Some(&payload),
    );
    assert_eq!(s, 201, "recreate ext {ext}: {v}");
    v["extension_uuid"]
        .as_str()
        .expect("create must return extension_uuid")
        .to_string()
}

fn delete_live_extension(base: &str, token: &str, uuid: &str) {
    let (s, _) = curl_json(
        "DELETE",
        &format!("{base}/api/v1/extensions/{uuid}"),
        Some(token),
        None,
    );
    assert!(s == 200 || s == 204 || s == 404, "delete ext {uuid}: {s}");
}

/// sipp regs gate: `sofia status profile internal reg` must show BOTH sipp
/// contacts. Polls (sipp re-REGISTERs on a loop, so a slow container still
/// converges). Loud fail — never proceed unregistered (that would turn the
/// bridge into a SUBSCRIBER_ABSENT mock-shaped pass).
async fn sipp_regs_up(esl: &pbx_fs::esl::RealEs) {
    let mut last = String::new();
    for _ in 0..45 {
        last = esl
            .try_api("sofia status profile internal reg")
            .expect("live FS must answer sofia reg");
        if last.contains(USER_A) && last.contains(USER_B) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    panic!("sipp regs missing (want {USER_A} + {USER_B} registered): {last:.2000}");
}

/// Graded proof: registered bridge + channels + kill + real mod_xml_cdr row.
#[tokio::test]
#[ignore]
#[allow(non_snake_case)]
async fn live_C_bridge() {
    let t0 = std::time::Instant::now();
    let esl = require_live_esl();
    eprintln!("[live_C] esl gate: {:?}", t0.elapsed());
    let base = live_api_base();
    let token = live_login(&base);
    eprintln!("[live_C] live login: {:?}", t0.elapsed());

    ensure_infra_acl(&base, &token);

    let uuid_a = seed_live_extension(&base, &token, USER_A);
    let uuid_b = seed_live_extension(&base, &token, USER_B);
    eprintln!("[live_C] seeded {USER_A}/{USER_B}: {:?}", t0.elapsed());

    let reloaded = esl.try_api("reloadxml").unwrap_or_default();
    assert!(
        reloaded.contains("+OK"),
        "live FS must accept reloadxml, got {reloaded:?}"
    );

    sipp_regs_up(&esl).await;
    eprintln!("[live_C] sipp regs up: {:?}", t0.elapsed());

    // Snapshot pre-existing CDR uuids: the graded rows must be NEW (from
    // THIS bridge), never a leftover pair from an earlier run.
    let before: std::collections::HashSet<String> = {
        let (s, v) = curl_json(
            "GET",
            &format!("{base}/api/v1/cdr?show=all&per_page=100"),
            Some(&token),
            None,
        );
        assert_eq!(s, 200, "live cdr list: {v}");
        v["data"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|r| {
                r.get("cdr_uuid")
                    .and_then(|u| u.as_str())
                    .map(|u| u.to_string())
            })
            .collect()
    };

    // Registered bridge: A-leg to 1001, bridge to 1002. Both legs are real
    // sipp UAs that auto-answer, so channels show the uuid while ringing
    // AND while answered.
    let raw = esl
        .try_api(&format!(
            "originate user/{USER_A}@{LIVE_DOMAIN} &bridge(user/{USER_B}@{LIVE_DOMAIN})"
        ))
        .expect("live FS must answer originate");
    let uuid = pbx_fs::esl::parse_originate_uuid(&raw).expect("originate must yield a real uuid");
    assert!(
        uuid.contains('-'),
        "real FS uuid expected, got {uuid:?} raw={raw:.200}"
    );
    eprintln!("[live_C] originate {uuid}: {:?}", t0.elapsed());

    // Channels must contain the uuid (poll 25x200ms: +OK precedes visibility).
    let mut found = false;
    for _ in 0..25 {
        let chans =
            pbx_fs::esl::live_channels(&esl).expect("live FS must answer show channels as json");
        if chans.iter().any(|c| c.uuid == uuid) {
            found = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert!(found, "live channels must show {uuid}");
    eprintln!("[live_C] channels show uuid: {:?}", t0.elapsed());

    // Hold the answered call so billsec accrues (>=1s is the CDR bar).
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;

    let killed = esl
        .try_api(&format!("uuid_kill {uuid}"))
        .unwrap_or_default();
    assert!(
        killed.contains("+OK"),
        "uuid_kill must succeed, got {killed:?}"
    );
    eprintln!("[live_C] uuid_kill +OK: {:?}", t0.elapsed());

    // The kill must actually tear the channel down: poll until the uuid
    // vanishes from `show channels` (25x200ms; presence may linger briefly).
    let mut gone = false;
    for _ in 0..25 {
        let chans =
            pbx_fs::esl::live_channels(&esl).expect("live FS must answer show channels as json");
        if !chans.iter().any(|c| c.uuid == uuid) {
            gone = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert!(gone, "live channels must drop {uuid} after uuid_kill");
    eprintln!("[live_C] channels drop uuid: {:?}", t0.elapsed());

    // Real CDR via mod_xml_cdr (xml_cdr.conf posts to api:8000 at hangup).
    // A bridge yields one CDR per leg, each addressed to itself
    // (1001->1001 + 1002->1002): the fresh pair together proves BOTH sipp
    // UAs answered a real bridged call with billing. Superadmin show=all:
    // the import attributes by payload domain, never by our Bearer tenant.
    let mut cdr_ok = false;
    for _ in 0..30 {
        let (s, v) = curl_json(
            "GET",
            &format!("{base}/api/v1/cdr?show=all&per_page=100"),
            Some(&token),
            None,
        );
        assert_eq!(s, 200, "live cdr list: {v}");
        let fresh: Vec<&serde_json::Value> = v["data"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|r| {
                        !before.contains(r.get("cdr_uuid").and_then(|u| u.as_str()).unwrap_or(""))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let leg = |user: &str| {
            fresh.iter().any(|r| {
                r.get("caller_id_number").and_then(|x| x.as_str()) == Some(user)
                    && r.get("destination_number").and_then(|x| x.as_str()) == Some(user)
                    && r.get("hangup_cause").and_then(|x| x.as_str()) == Some("NORMAL_CLEARING")
                    && r.get("billsec").and_then(|x| x.as_u64()).unwrap_or(0) >= 1
            })
        };
        cdr_ok = leg(USER_A) && leg(USER_B);
        if cdr_ok {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    assert!(
        cdr_ok,
        "fresh mod_xml_cdr pair ({USER_A} + {USER_B} NORMAL_CLEARING billsec>=1) required"
    );
    eprintln!("[live_C] real CDR found: {:?}", t0.elapsed());

    // Cleanup: drop the seeded rows (sipp re-REGISTERs then 403 and the
    // CONTACTs expire — no stale users left for the next run).
    delete_live_extension(&base, &token, &uuid_a);
    delete_live_extension(&base, &token, &uuid_b);
    eprintln!("[live_C] done (total): {:?}", t0.elapsed());
}
