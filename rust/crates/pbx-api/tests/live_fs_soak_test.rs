//! Live SOAK driver: one bridged call per minute, indefinitely (or SOAK_ITERS
//! cycles), proving the stack survives wall-clock time. Aborts on 3
//! consecutive failed iterations — a soak that keeps dialing through a dead
//! switch proves nothing and burns disk (risk #7).
//!
//! Each cycle reuses ONE pair from the seeded COUNT pool (default the first
//! two of COUNT=4: (BASE_EXT, BASE_EXT+1); the rest stay registered to keep
//! realistic reg churn). Every cycle: re-login (access tokens live 3600s —
//! a 24h soak MUST NOT hold one token), snapshot CDRs, originate, 1/s
//! channel poll, hold SOAK_HOLD_SECS, uuid_kill, channels->0, fresh-pair CDR
//! check, one CSV line, sleep to the SOAK_CYCLE_SECS cadence.
//!
//! ## Run (operator-gated; T9 does NOT run the 24h soak)
//! ```sh
//! source /tmp/opencode/live.env
//! docker compose -f rust/live-compose.yml up -d --build db rust-api freeswitch
//! COUNT=4 ... up -d sipp-load   # farm registers BASE_EXT..@live-b.local (shared tenant, isolated range)
//! # bounded trial (OPERATOR): 30 cycles ~= 30 min:
//! SOAK_ITERS=30 FS_ESL_HOST=127.0.0.1 FS_ESL_PORT=8022 RUST_API_PORT=8011 \
//!   cargo test -p pbx-api --test live_fs_soak_test -- --ignored --nocapture
//! # full 24h soak (OPERATOR ONLY, ~1440 cycles, watch df + docker stats):
//! # SOAK_ITERS=1440 ... (same)
//! ```
//! Env knobs: COUNT (4), BASE_EXT (2001), LOAD_DOMAIN (live-b.local — shared
//! live tenant; isolated RANGE, see seed_load_extension),
//! EXT_PW/SIP_PASS (1234), SOAK_ITERS (0 = infinite), SOAK_CYCLE_SECS (60 —
//! floored to 15: a cycle holds SOAK_HOLD_SECS + visibility/drain polls + the
//! CDR window, so a lower cadence overlaps cycles),
//! SOAK_HOLD_SECS (4), SOAK_MAX_CONSEC_FAIL (3),
//! SOAK_CSV (default <crate>/../../target/live-soak-results.csv),
//! LIVE_C_ADMIN_PW / LIVE_API_BASE / RUST_API_PORT (as in the load driver).
//!
//! ## Pass criteria
//! - every cycle: originated + killed + fresh CDR pair within the window
//! - abort (panic) on SOAK_MAX_CONSEC_FAIL consecutive failures, so a dead
//!   switch pages the operator instead of logging 1440 doomed cycles
//!
//! ## The same 10 known risks as the load driver apply (see
//! live_fs_load_test.rs header + T9 report); soak adds two emphases:
//! - #7 disk: 24h of CDR rows + pgdata + FS logs on a 99%-full host WILL
//!   fill the disk — the operator watches `df` and rotates/purges.
//! - #8 wall-clock: tokens (3600s), log rotation, pg bloat, DHCP/LAN_IP
//!   drift — hence per-cycle re-login and per-cycle CSV lines.
//!
//! Helpers mirror live_fs_load_test.rs (same binary-split duplication rule:
//! separate test binary => copied, not imported; live_fs_C_test.rs is read,
//! never modified).

use std::process::Command;

/// SIP domain the farm registers to. Default is the SHARED live-b.local tenant
/// (isolated RANGE design — see seed_load_extension): the bootstrap
/// superadmin lacks `extension_domain`, so cross-tenant seeding is silently
/// ignored and single-row RLS makes a second tenant unmanageable from the
/// drivers. Isolation comes from the BASE_EXT+ range (never 1001/1002) +
/// before-snapshot CDR attribution. Overridable for a future perm fix.
fn load_domain() -> String {
    std::env::var("LOAD_DOMAIN").unwrap_or_else(|_| "live-b.local".to_owned())
}

fn count() -> usize {
    std::env::var("COUNT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4)
}

fn base_ext() -> u32 {
    std::env::var("BASE_EXT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2001)
}

/// SIP/RTP farm port base (logged per CSV line so cycles are attributable
/// to their farm config).
fn base_sport() -> u16 {
    std::env::var("BASE_SPORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5081)
}

fn ext_pw() -> String {
    std::env::var("EXT_PW").unwrap_or_else(|_| "1234".to_owned())
}

fn soak_iters() -> u64 {
    std::env::var("SOAK_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

fn cycle_secs() -> u64 {
    // Floored to 15s at the call site (`.max(15)`): a cycle always spends
    // HOLD_SECS + up to 60s proving the uuid visible/vanished + up to 60s on
    // the CDR window, so a lower cadence would overlap cycles and pile ESL
    // polls onto the switch (risk #4).
    std::env::var("SOAK_CYCLE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60)
}

fn hold_secs() -> u64 {
    std::env::var("SOAK_HOLD_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4)
}

fn max_consec_fail() -> u32 {
    std::env::var("SOAK_MAX_CONSEC_FAIL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3)
}

const ADMIN_USER: &str = "admin";
const ADMIN_PW: &str = "live-c-admin-pw";

fn admin_pw() -> String {
    std::env::var("LIVE_C_ADMIN_PW").unwrap_or_else(|_| ADMIN_PW.to_owned())
}

fn curl_body_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "opencode-live-soak-body-{}.json",
        std::process::id()
    ))
}

fn live_api_base() -> String {
    if let Ok(u) = std::env::var("LIVE_API_BASE") {
        return u.trim_end_matches('/').to_owned();
    }
    let port = std::env::var("RUST_API_PORT").unwrap_or_else(|_| "8011".to_owned());
    format!("http://127.0.0.1:{port}")
}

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
        .expect("curl must be installed for live soak tests");
    let status: u16 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    let raw = std::fs::read_to_string(&body_path).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
    (status, v)
}

fn require_live_esl() -> pbx_fs::esl::RealEs {
    let esl = pbx_fs::esl::RealEs::from_env();
    let status = esl.try_api("status");
    assert!(
        status.is_some(),
        "live FS required: ESL {}:{} unreachable (start `docker compose -f rust/live-compose.yml up -d --build db rust-api freeswitch`)",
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

fn live_login(base: &str) -> String {
    let pw = admin_pw();
    let payload = serde_json::json!({
        "username": ADMIN_USER,
        "password": pw,
        "domain": "live-b.local",
    })
    .to_string();
    let (s, v) = curl_json(
        "POST",
        &format!("{base}/api/v1/auth/login"),
        None,
        Some(&payload),
    );
    assert_eq!(s, 200, "live api login as {ADMIN_USER}: {v}");
    v["access_token"]
        .as_str()
        .expect("login must return access_token")
        .to_string()
}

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

/// Seed one extension row in the LIVE db (same-tenant isolated RANGE design:
/// cross-tenant assign needs the `extension_domain` perm, which the bootstrap
/// superadmin does NOT hold — a posted `domain_id` is SILENTLY IGNORED and
/// the row lands in the JWT tenant (verified 2026-12-12 against the live
/// API). So the soak suite shares `live-b.local` with the C suite and
/// isolates by extension RANGE (BASE_EXT+, never 1001/1002) + before-snapshot
/// CDR attribution (legs are self-addressed, so no cross-talk).
///
/// 409-tolerant with REUSE (never delete+recreate): single-row GET/PATCH/
/// DELETE by uuid 404s on the live Postgres stack (RLS hides the row from
/// the unscoped lookup), so a 409 resolves the existing row's uuid via
/// show=all and reuses it. Keep EXT_PW / SIP_PASS stable across runs (or
/// `down -v` to wipe); a stale-password row fails loudly at the regs-up
/// gate (403 retry loop), never silently. Returns the extension_uuid.
fn seed_load_extension(base: &str, token: &str, ext: &str) -> String {
    let payload = serde_json::json!({
        "extension": ext,
        "password": ext_pw(),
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
    // Reuse: the BASE_EXT+ range is owned by this suite (C uses 1001/1002),
    // so any same-number row is ours (or a same-password retry leftover).
    let (s, v) = curl_json(
        "GET",
        &format!("{base}/api/v1/extensions?show=all&per_page=100"),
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
    if uuids.len() > 1 {
        eprintln!(
            "[live_soak] WARN {ext}: {} duplicate rows, reusing first",
            uuids.len()
        );
    }
    // Best-effort password refresh (404s under RLS — ignored; reuse wins and
    // a stale password fails loudly at the regs-up gate).
    let (s, _) = curl_json(
        "PATCH",
        &format!("{base}/api/v1/extensions/{}", uuids[0]),
        Some(token),
        Some(&payload),
    );
    if s == 200 {
        eprintln!("[live_soak] refreshed stale ext {ext}");
    }
    uuids.into_iter().next().expect("reuse uuid")
}

async fn regs_up_contains_all(esl: &pbx_fs::esl::RealEs, users: &[String]) {
    // Token match on `user@` (not a bare substring): ext `2001` must not
    // match a longer `20010` registration line.
    let tokens: Vec<String> = users.iter().map(|u| format!("{u}@")).collect();
    let mut last = String::new();
    for _ in 0..90 {
        last = esl
            .try_api("sofia status profile internal reg")
            .expect("live FS must answer sofia reg");
        if tokens.iter().all(|t| last.contains(t)) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    let missing: Vec<&str> = users
        .iter()
        .map(|s| s.as_str())
        .filter(|u| !last.contains(&format!("{u}@")))
        .collect();
    panic!("sipp-load regs missing ({missing:?}): {:.2000}", last);
}

/// 1/s channel poll (NEVER 200ms under load — each ESL api call is a new TCP
/// connection; fast polling self-DoSes the switch).
async fn wait_channels_while(
    esl: &pbx_fs::esl::RealEs,
    timeout_secs: u64,
    mut done: impl FnMut(&[pbx_fs::esl::MockChannel]) -> bool,
) -> Vec<pbx_fs::esl::MockChannel> {
    let mut last = Vec::new();
    for _ in 0..timeout_secs {
        last = pbx_fs::esl::live_channels(esl).expect("live FS must answer show channels as json");
        if done(&last) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    last
}

/// Fetch EVERY CDR row across pages. The API caps `per_page` at 100
/// (pbx_db::pagination::MAX_PER_PAGE — larger values silently clamp, and this
/// endpoint has no sort/newest-first param), so a single page truncates once
/// history grows past 100 rows (a 24h soak posts ~2880 legs) and a `before`
/// snapshot from page 1 alone would false-positive old page-2+ rows as
/// fresh. Walk `page=1..` until a short page or `collected >= total`; the
/// 100-page cap (10k rows) bounds a runaway table.
fn fetch_all_cdr(base: &str, token: &str) -> Vec<serde_json::Value> {
    let mut all = Vec::new();
    for page in 1..=100u64 {
        let (s, v) = curl_json(
            "GET",
            &format!("{base}/api/v1/cdr?show=all&per_page=100&page={page}"),
            Some(token),
            None,
        );
        if s != 200 {
            eprintln!("[live_soak] WARN cdr page {page}: {s} {v}");
            break;
        }
        let total = v["total"].as_u64().unwrap_or(u64::MAX);
        let mut rows: Vec<serde_json::Value> = v["data"].as_array().cloned().unwrap_or_default();
        let n = rows.len();
        all.append(&mut rows);
        if n < 100 || (all.len() as u64) >= total {
            break;
        }
    }
    all
}

/// Best-effort kill-all sweep of every live channel. Called BEFORE the
/// max-fail panic so the failed cycle's channel never leaks on the switch.
/// Never fails the run, only logs.
fn kill_all_sweep(esl: &pbx_fs::esl::RealEs) {
    let chans = pbx_fs::esl::live_channels(esl).expect("live FS must answer show channels as json");
    for c in &chans {
        let r = esl
            .try_api(&format!("uuid_kill {}", c.uuid))
            .unwrap_or_default();
        if !r.contains("+OK") {
            eprintln!("[live_soak] SWEEP KILL FAIL {}: {r:?}", c.uuid);
        }
    }
    if !chans.is_empty() {
        eprintln!("[live_soak] sweep killed {}", chans.len());
    }
}

fn host_specs() -> String {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get().to_string())
        .unwrap_or_else(|_| "?".to_owned());
    let uname = Command::new("uname")
        .arg("-a")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_else(|_| "?".to_owned());
    let compose = Command::new("docker")
        .args(["compose", "version", "--short"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_else(|_| "?".to_owned());
    format!("cpus={cpus} uname={uname} compose={compose}")
}

fn csv_path() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("SOAK_CSV") {
        return std::path::PathBuf::from(p);
    }
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/live-soak-results.csv")
}

fn csv_line(line: &str) {
    let path = csv_path();
    let is_new = !path.exists();
    let mut prev = if is_new {
        format!(
            "# host: {}\n# one line per cycle; farm COUNT/BASE_EXT/BASE_SPORT baked per line from env\nts,count,base_ext,base_sport,iter,pair,originated,killed,cdr_ok,consec_fail\n",
            host_specs()
        )
    } else {
        String::new()
    };
    prev.push_str(line);
    prev.push('\n');
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap_or_else(|e| panic!("open csv {}: {e}", path.display()));
    f.write_all(prev.as_bytes()).expect("write csv");
    eprintln!("[live_soak] csv -> {}: {line}", path.display());
}

/// One bridged call per cycle, forever (or SOAK_ITERS cycles). Aborts on
/// SOAK_MAX_CONSEC_FAIL consecutive failures.
#[tokio::test]
#[ignore]
#[allow(non_snake_case)]
async fn live_soak_1_per_min() {
    let t0 = std::time::Instant::now();
    let n = count();
    let bext = base_ext();
    let bsport = base_sport();
    let domain = load_domain();
    assert!(n >= 2, "COUNT must be >= 2, got {n}");
    eprintln!("[live_soak] host: {}", host_specs());
    let esl = require_live_esl();
    let base = live_api_base();

    // Seed once (login fresh each cycle inside the loop — 3600s token TTL).
    let token0 = live_login(&base);
    ensure_infra_acl(&base, &token0);
    let users: Vec<String> = (0..n).map(|i| (bext + i as u32).to_string()).collect();
    let mut uuids = Vec::with_capacity(n);
    for u in &users {
        uuids.push(seed_load_extension(&base, &token0, u));
    }
    let reloaded = esl.try_api("reloadxml").unwrap_or_default();
    assert!(
        reloaded.contains("+OK"),
        "live FS must accept reloadxml, got {reloaded:?}"
    );
    regs_up_contains_all(&esl, &users).await;
    eprintln!("[live_soak] seeded {n} exts, regs up: {:?}", t0.elapsed());

    let (a, b) = (users[0].clone(), users[1].clone());
    let limit = soak_iters();
    let cadence = cycle_secs().max(15);
    let max_fail = max_consec_fail().max(1);
    let mut consec_fail: u32 = 0;
    let mut iter: u64 = 0;

    loop {
        iter += 1;
        let c0 = std::time::Instant::now();
        // Per-cycle re-login: access tokens live 3600s; a 24h soak holding
        // one token would 401-fail every cycle after the first hour.
        let token = live_login(&base);
        // Paginated snapshot (per_page caps at 100 server-side): a page-1-only
        // snapshot would false-positive old page-2+ rows as fresh.
        let before: std::collections::HashSet<String> = {
            fetch_all_cdr(&base, &token)
                .iter()
                .filter_map(|r| {
                    r.get("cdr_uuid")
                        .and_then(|u| u.as_str())
                        .map(|u| u.to_string())
                })
                .collect()
        };

        let mut originated = 0;
        let mut killed = 0;
        let mut cdr_ok = 0;
        let raw = esl.try_api(&format!(
            "originate user/{a}@{domain} &bridge(user/{b}@{domain})"
        ));
        if let Some(uuid) = raw.as_deref().and_then(pbx_fs::esl::parse_originate_uuid) {
            originated = 1;
            let chans = wait_channels_while(&esl, 60, |cs| cs.iter().any(|c| c.uuid == uuid)).await;
            if chans.iter().any(|c| c.uuid == uuid) {
                tokio::time::sleep(std::time::Duration::from_secs(hold_secs())).await;
                let kreply = esl
                    .try_api(&format!("uuid_kill {uuid}"))
                    .unwrap_or_default();
                if kreply.contains("+OK") {
                    killed = 1;
                    let rest =
                        wait_channels_while(&esl, 60, |cs| !cs.iter().any(|c| c.uuid == uuid))
                            .await;
                    if !rest.iter().any(|c| c.uuid == uuid) {
                        for _ in 0..30 {
                            let rows = fetch_all_cdr(&base, &token);
                            let fresh: Vec<&serde_json::Value> = rows
                                .iter()
                                .filter(|r| {
                                    !before.contains(
                                        r.get("cdr_uuid").and_then(|u| u.as_str()).unwrap_or(""),
                                    )
                                })
                                .collect();
                            let leg = |user: &str| {
                                fresh.iter().any(|r| {
                                    r.get("caller_id_number").and_then(|x| x.as_str()) == Some(user)
                                        && r.get("destination_number").and_then(|x| x.as_str())
                                            == Some(user)
                                        && r.get("hangup_cause").and_then(|x| x.as_str())
                                            == Some("NORMAL_CLEARING")
                                        && r.get("billsec").and_then(|x| x.as_u64()).unwrap_or(0)
                                            >= 1
                                })
                            };
                            if leg(&a) && leg(&b) {
                                cdr_ok = 1;
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        }
                    }
                }
            }
        } else {
            eprintln!("[live_soak] iter {iter}: ORIGINATE FAIL {a}->{b}: {raw:?}");
        }

        // Whole-switch drain at cycle end, like the load driver: exactly one
        // call may exist this cycle and it must be gone. Gated on killed==1 —
        // a failed cycle (killed==0) is counted by the 3-strike rule, not by
        // an immediate panic here.
        if killed == 1 {
            let drained = wait_channels_while(&esl, 60, |cs| cs.is_empty()).await;
            assert!(
                drained.is_empty(),
                "live channels must drain to 0 at cycle {iter} end, still up: {}",
                drained.len()
            );
        }

        let ok = originated == 1 && killed == 1 && cdr_ok == 1;
        if ok {
            consec_fail = 0;
        } else {
            consec_fail += 1;
        }
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        csv_line(&format!(
            "{ts},{n},{bext},{bsport},{iter},{a}-{b},{originated},{killed},{cdr_ok},{consec_fail}"
        ));
        eprintln!(
            "[live_soak] iter {iter} ok={ok} consec_fail={consec_fail} ({:?}/cycle)",
            c0.elapsed()
        );

        if consec_fail >= max_fail {
            // Best-effort kill-all BEFORE panicking so the failed cycle's
            // channel (and any strays) never leaks on the switch.
            kill_all_sweep(&esl);
            panic!(
                "soak abort: {consec_fail} consecutive failures (see csv) — switch or API is down, operator action required"
            );
        }
        if limit > 0 && iter >= limit {
            break;
        }
        let spent = c0.elapsed().as_secs();
        if spent < cadence {
            tokio::time::sleep(std::time::Duration::from_secs(cadence - spent)).await;
        }
    }

    // Run-end guarantee (mirrors the load driver): the switch must be empty
    // after the last cycle, not just the last cycle's uuid gone.
    let drained = wait_channels_while(&esl, 60, |cs| cs.is_empty()).await;
    assert!(
        drained.is_empty(),
        "live channels must drain to 0 at soak end, still up: {}",
        drained.len()
    );

    let token_end = live_login(&base);
    for uuid in &uuids {
        let (s, _) = curl_json(
            "DELETE",
            &format!("{base}/api/v1/extensions/{uuid}"),
            Some(&token_end),
            None,
        );
        if !(s == 200 || s == 204 || s == 404) {
            eprintln!("[live_soak] WARN delete ext {uuid}: {s}");
        }
    }
    eprintln!("[live_soak] done: {iter} cycles (total {:?})", t0.elapsed());
}
