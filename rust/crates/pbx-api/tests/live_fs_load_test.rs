//! Live LOAD driver: N-pair originated-call load against the live stack.
//!
//! Seeds COUNT extensions in the shared live-b.local tenant (isolated RANGE,
//! not an isolated domain — cross-tenant seeding is silently ignored without
//! the `extension_domain` perm, verified 2026-12-12), reloads, waits for ALL sipp-load regs, originates disjoint pairs at LOAD_RATE,
//! holds, `uuid_kill`s everything, then proves channels->0 and fresh
//! per-pair mod_xml_cdr rows. Appends one CSV line per run.
//!
//! ## Run (operator-gated N; T9 validates N=5 smoke ONLY)
//! ```sh
//! source /tmp/opencode/live.env  # POSTGRES_PASSWORD/FS_JWT_SECRET/
//!                                 # FS_ESL_PASSWORD/FS_XML_PASSWORD + RUST_API_PORT
//! # base stack + isolated-RANGE sipp-load farm (see rust/live-load.compose.yml):
//! docker compose -f rust/live-compose.yml up -d --build db rust-api freeswitch
//! COUNT=5 BASE_EXT=2001 BASE_SPORT=5081 \
//!   docker compose -f rust/live-compose.yml -f rust/live-load.compose.yml \
//!   up -d sipp-load
//! # N=5 smoke (the ONLY run this track executes):
//! COUNT=5 FS_ESL_HOST=127.0.0.1 FS_ESL_PORT=8022 RUST_API_PORT=8011 \
//!   cargo test -p pbx-api --test live_fs_load_test -- --ignored --nocapture
//! # Full runs (OPERATOR ONLY, never in this track):
//! # COUNT=50 LOAD_RATE=2 ... (same, COUNT=50; needs the RTP-widened overlay:
//! #   docker compose -f rust/live-compose.yml -f rust/live-load.compose.yml
//! #   up -d --build db rust-api freeswitch)
//! # COUNT=100 LOAD_RATE=4 ... (+ sipp-load-2 with BASE_EXT=2051, profile
//! #   load-split; see the overlay header).
//! ```
//! Env knobs: COUNT (50), BASE_EXT (2001), LOAD_DOMAIN (live-b.local — the
//! SHARED live tenant; see seed_load_extension for why a second tenant is
//! not seedable via public API),
//! EXT_PW=SYIP_PASS (1234), LOAD_RATE calls/s (2.0), HOLD_SECS (4),
//! LOAD_CSV (default <crate>/../../target/live-load-results.csv),
//! LIVE_C_ADMIN_PW (shared-stack secret, default live-c-admin-pw),
//! LIVE_API_BASE / RUST_API_PORT (8011).
//!
//! ## Pass criteria (graded, panics otherwise)
//! - originated_ok == attempted (every `originate` yields a real uuid)
//! - kill_ok == attempted (every uuid `uuid_kill`s +OK and channels -> 0)
//! - cdr_ok_60s == attempted (every pair shows BOTH fresh legs with
//!   NORMAL_CLEARING + billsec>=1 within 60s of teardown)
//! - peak is informational (max `show channels` rows seen at 1/s sampling)
//!
//! ## 10 known risks (see T9 report for mitigations)
//! 1. RTP ceiling: base publish is 3 ports ~= 1 media call; N>1 needs the
//!    overlay widening to 16384-17384 (operator recreates freeswitch).
//! 2. Single FS node: one switch is the SPoF; no HA/failover in this harness.
//! 3. DB pool = 5 conns: watch saturation (pg_stat_activity) at N=50/100.
//! 4. ESL polling: a NEW TCP connection per api call; polls are throttled to
//!    1/s in these drivers (200ms polling under load would self-DoS).
//! 5. Registration churn: COUNT registrars re-REGISTER every ~120s; after
//!    reloadxml expect a re-registration storm before regs-up converges.
//! 6. LAN_IP: ext-sip-ip mismatch breaks audio/NAT; must match the host LAN.
//! 7. Disk: smoke host was 99% full (4.6G free); CDR/pgdata/logs grow with N.
//! 8. Wall-clock: access tokens live 3600s — this driver logs in once per
//!    RUN (fine for minutes); the SOAK driver re-logins every cycle.
//! 9. Generator capacity: one sipp-load process per 50 UAs; N=100 needs
//!    sipp-load-2 (load-split profile, disjoint users/ports/RTP slices).
//! 10. CDR post latency: mod_xml_cdr HTTP-posts to rust-api at hangup; under
//!
//!    load the 60s fresh-pair window may need widening (operator call).
//!
//! Helpers mirror rust/crates/pbx-api/tests/live_fs_C_test.rs (read that
//! file for the single-call proof; it is NOT modified). Separate test binary
//! => helpers are duplicated here, not imported.

use std::process::Command;

/// Isolated load domain + extension range. Never 1001/1002 (C suite) and
/// never the default domain: parallel suites cannot steal each other's regs.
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
        .unwrap_or(50)
}

fn base_ext() -> u32 {
    std::env::var("BASE_EXT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2001)
}

/// SIP/RTP farm port base (sipp-load entrypoint binds BASE_SPORT+; logged
/// per CSV line so runs are attributable to their farm config).
fn base_sport() -> u16 {
    std::env::var("BASE_SPORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5081)
}

fn ext_pw() -> String {
    std::env::var("EXT_PW").unwrap_or_else(|_| "1234".to_owned())
}

fn load_rate() -> f64 {
    std::env::var("LOAD_RATE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2.0)
}

fn hold_secs() -> u64 {
    std::env::var("HOLD_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4)
}

const ADMIN_USER: &str = "admin";
const ADMIN_PW: &str = "live-c-admin-pw";

fn admin_pw() -> String {
    std::env::var("LIVE_C_ADMIN_PW").unwrap_or_else(|_| ADMIN_PW.to_owned())
}

/// Per-process curl body file: the fixed /tmp path races when tests run in
/// parallel; pid-suffix it (same pattern as the C test).
fn curl_body_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "opencode-live-load-body-{}.json",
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
        .expect("curl must be installed for live load tests");
    let status: u16 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    let raw = std::fs::read_to_string(&body_path).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
    (status, v)
}

/// Loud-fail gate: real ESL `status` must look like a live FS reply.
fn require_live_esl() -> pbx_fs::esl::RealEs {
    let esl = pbx_fs::esl::RealEs::from_env();
    let status = esl.try_api("status");
    assert!(
        status.is_some(),
        "live FS required: ESL {}:{} unreachable (start `docker compose -f rust/live-compose.yml up -d --build db rust-api freeswitch`; if the switch recently (re)booted with empty API ACLs, `docker compose -f rust/live-compose.yml restart freeswitch`)",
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

/// Log in over HTTP against the disposable live DB (same shared-stack
/// convention as the C test: bootstrap live-b.local admin first, reuse the
/// LIVE_C_ADMIN_PW secret so parallel suites share it).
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

/// Infra ACL setup: ensure the `e2e-all` list exists in the LIVE db before
/// any reloadxml (same rationale as the C test: FS resolves acl.conf via
/// mod_xml_curl; a fresh reboot with zero rows locks ESL out).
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
/// API). So the load suite shares `live-b.local` with the C suite and
/// isolates by extension RANGE (BASE_EXT+, never 1001/1002) + before-snapshot
/// CDR attribution (legs are self-addressed, so no cross-talk).
///
/// 409-tolerant with REUSE (never delete+recreate): single-row GET/PATCH/
/// DELETE by uuid 404s on the live Postgres stack (RLS hides the row from
/// the unscoped lookup — the same reason stale C-suite rows survive their
/// cleanup), so a 409 resolves the existing row's uuid via show=all and
/// reuses it. The reused row MUST carry the same password: keep EXT_PW /
/// SIP_PASS stable across runs (or `down -v` to wipe); a stale-password row
/// fails loudly at the regs-up gate (403 retry loop), never silently.
/// Returns the extension_uuid.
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
            "[live_load] WARN {ext}: {} duplicate rows, reusing first",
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
        eprintln!("[live_load] refreshed stale ext {ext}");
    }
    uuids.into_iter().next().expect("reuse uuid")
}

/// sipp-load regs gate: `sofia status profile internal reg` must contain ALL
/// COUNT users (90x2s — the farm re-REGISTERs on a loop so a slow container
/// still converges, plus post-reloadxml re-registration storm headroom).
/// Token match on `user@` (not a bare substring): ext `2001` must not match
/// a longer `20010` registration line. Loud fail — never originate into
/// SUBSCRIBER_ABSENT.
async fn regs_up_contains_all(esl: &pbx_fs::esl::RealEs, users: &[String]) {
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

/// Generic 1/s channel poll (NEVER 200ms under load — each ESL api call is a
/// new TCP connection; fast polling self-DoSes the switch, risk #4).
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
/// endpoint has no sort/newest-first param), so a single page truncates at
/// N=100 (50 pairs = 100 fresh legs + history) and a `before` snapshot from
/// page 1 alone would false-positive old page-2+ rows as fresh. Walk
/// `page=1..` until a short page or `collected >= total`; the 100-page cap
/// (10k rows) bounds a runaway table.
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
            eprintln!("[live_load] WARN cdr page {page}: {s} {v}");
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

/// Best-effort kill-all sweep of every live channel (abort-path hygiene —
/// never fails the run, only logs).
fn kill_all_sweep(esl: &pbx_fs::esl::RealEs) {
    let chans = pbx_fs::esl::live_channels(esl).expect("live FS must answer show channels as json");
    for c in &chans {
        let r = esl
            .try_api(&format!("uuid_kill {}", c.uuid))
            .unwrap_or_default();
        if !r.contains("+OK") {
            eprintln!("[live_load] SWEEP KILL FAIL {}: {r:?}", c.uuid);
        }
    }
    if !chans.is_empty() {
        eprintln!("[live_load] sweep killed {}", chans.len());
    }
}

/// Host specs for the run-log CSV header (best-effort; never fails the run).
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
    if let Ok(p) = std::env::var("LOAD_CSV") {
        return std::path::PathBuf::from(p);
    }
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/live-load-results.csv")
}

/// Append one CSV run line; write the `# host:` + column headers when the
/// file is new (the run log the operator keeps).
fn csv_line(line: &str) {
    let path = csv_path();
    let is_new = !path.exists();
    let mut prev = if is_new {
        format!(
            "# host: {}\n# farm COUNT/BASE_EXT/BASE_SPORT baked per line from env\nts,count,base_ext,base_sport,attempted,originated_ok,peak,kill_ok,cdr_ok_60s\n",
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
    eprintln!("[live_load] csv -> {}: {line}", path.display());
}

/// Graded proof: N-pair originated load + kill-all + fresh CDR pairs.
#[tokio::test]
#[ignore]
#[allow(non_snake_case)]
async fn live_load_pairs() {
    let t0 = std::time::Instant::now();
    let n = count();
    let bext = base_ext();
    let bsport = base_sport();
    let domain = load_domain();
    assert!(n >= 2, "COUNT must be >= 2 (pairs), got {n}");
    eprintln!("[live_load] host: {}", host_specs());
    let esl = require_live_esl();
    eprintln!("[live_load] esl gate: {:?}", t0.elapsed());
    let base = live_api_base();
    let token = live_login(&base);
    eprintln!("[live_load] live login: {:?}", t0.elapsed());

    ensure_infra_acl(&base, &token);

    let users: Vec<String> = (0..n).map(|i| (bext + i as u32).to_string()).collect();
    let mut uuids = Vec::with_capacity(n);
    for u in &users {
        uuids.push(seed_load_extension(&base, &token, u));
    }
    eprintln!(
        "[live_load] seeded {n} exts in {domain}: {:?}",
        t0.elapsed()
    );

    let reloaded = esl.try_api("reloadxml").unwrap_or_default();
    assert!(
        reloaded.contains("+OK"),
        "live FS must accept reloadxml, got {reloaded:?}"
    );

    regs_up_contains_all(&esl, &users).await;
    eprintln!("[live_load] regs up (all {n}): {:?}", t0.elapsed());

    // Snapshot pre-existing CDR uuids across ALL pages: graded rows must be
    // NEW (from THIS run), never leftovers. Superadmin show=all: the import
    // attributes by payload domain, never by our Bearer tenant. Paginated
    // (fetch_all_cdr) because per_page caps at 100 server-side.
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

    // Disjoint pairs: (u0,u1), (u2,u3), ... A trailing spare (odd COUNT)
    // stays registered but uncalled — its presence still exercises reg churn.
    let pairs: Vec<(String, String)> = users
        .chunks(2)
        .filter(|c| c.len() == 2)
        .map(|c| (c[0].clone(), c[1].clone()))
        .collect();
    let attempted = pairs.len();
    assert!(attempted >= 1, "need >= 1 pair from COUNT={n}");

    // Originate at LOAD_RATE (staggered; 1/s channel sampling for peak).
    let gap = if load_rate() > 0.0 {
        1.0 / load_rate()
    } else {
        0.0
    };
    let mut call_uuids: Vec<(String, String, String)> = Vec::with_capacity(attempted);
    let mut originated_ok = 0usize;
    let mut consec_fail = 0u32;
    let mut dead_early = false;
    let mut peak = 0usize;
    for (a, b) in &pairs {
        let raw = esl.try_api(&format!(
            "originate user/{a}@{domain} &bridge(user/{b}@{domain})"
        ));
        match raw.as_deref().and_then(pbx_fs::esl::parse_originate_uuid) {
            Some(uuid) => {
                originated_ok += 1;
                consec_fail = 0;
                call_uuids.push((a.clone(), b.clone(), uuid));
            }
            None => {
                consec_fail += 1;
                eprintln!("[live_load] ORIGINATE FAIL {a}->{b}: {raw:?}");
            }
        }
        let chans =
            pbx_fs::esl::live_channels(&esl).expect("live FS must answer show channels as json");
        peak = peak.max(chans.len());
        // 3-strike rule (mirrors the soak abort): a dead switch or dead farm
        // fails every originate — stop dialing instead of burning the rest of
        // the loop at LOAD_RATE.
        if consec_fail >= 3 {
            eprintln!("[live_load] ABORT: 3 consecutive ORIGINATE fails — switch or farm is down");
            dead_early = true;
            break;
        }
        if gap > 0.0 {
            tokio::time::sleep(std::time::Duration::from_secs_f64(gap)).await;
        }
    }
    eprintln!(
        "[live_load] originated {originated_ok}/{attempted} (peak so far {peak}): {:?}",
        t0.elapsed()
    );

    // Dead-switch fast path: never pay the hold + drain + 60s CDR window on a
    // switch that originated nothing (or tripped the 3-strike rule) — kill
    // what little exists, log the CSV line, panic loudly for the operator.
    if originated_ok == 0 || dead_early {
        let mut kill_ok = 0usize;
        for (_, _, uuid) in &call_uuids {
            if esl
                .try_api(&format!("uuid_kill {uuid}"))
                .unwrap_or_default()
                .contains("+OK")
            {
                kill_ok += 1;
            }
        }
        kill_all_sweep(&esl);
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        csv_line(&format!(
            "{ts},{n},{bext},{bsport},{attempted},{originated_ok},{peak},{kill_ok},0"
        ));
        panic!(
            "load abort: originated {originated_ok}/{attempted} (3-strike={dead_early}) — switch or farm is down, operator action required"
        );
    }

    // Every originated uuid must become visible (60x1s), then hold so
    // billsec accrues on ALL legs before the kill-all.
    for (_, _, uuid) in &call_uuids {
        let chans = wait_channels_while(&esl, 60, |cs| cs.iter().any(|c| &c.uuid == uuid)).await;
        assert!(
            chans.iter().any(|c| &c.uuid == uuid),
            "live channels must show {uuid}"
        );
        peak = peak.max(chans.len());
    }
    eprintln!(
        "[live_load] all uuids visible (peak {peak}): {:?}",
        t0.elapsed()
    );
    tokio::time::sleep(std::time::Duration::from_secs(hold_secs())).await;

    // Kill-all, then channels -> 0 (120x1s headroom for hangup storms).
    let mut kill_ok = 0usize;
    for (_, _, uuid) in &call_uuids {
        let killed = esl
            .try_api(&format!("uuid_kill {uuid}"))
            .unwrap_or_default();
        if killed.contains("+OK") {
            kill_ok += 1;
        } else {
            eprintln!("[live_load] UUID_KILL FAIL {uuid}: {killed:?}");
        }
    }
    let rest = wait_channels_while(&esl, 120, |cs| cs.is_empty()).await;
    assert!(
        rest.is_empty(),
        "live channels must drain to 0 after kill-all, still up: {}",
        rest.len()
    );
    eprintln!(
        "[live_load] kill {kill_ok}/{attempted}, channels 0: {:?}",
        t0.elapsed()
    );

    // Fresh CDR pairs: one leg per direction, each addressed to itself
    // (a->a + b->b), NORMAL_CLEARING, billsec>=1, NEW since `before`.
    // Paginated fetch (per_page caps at 100 server-side — a single page
    // truncates at N=100); 60s window at 2s poll (risk #10: widen under
    // N=100 load if needed).
    let mut cdr_ok_60s = 0usize;
    for _ in 0..30 {
        let rows = fetch_all_cdr(&base, &token);
        let fresh: Vec<&serde_json::Value> = rows
            .iter()
            .filter(|r| !before.contains(r.get("cdr_uuid").and_then(|u| u.as_str()).unwrap_or("")))
            .collect();
        let leg = |user: &str| {
            fresh.iter().any(|r| {
                r.get("caller_id_number").and_then(|x| x.as_str()) == Some(user)
                    && r.get("destination_number").and_then(|x| x.as_str()) == Some(user)
                    && r.get("hangup_cause").and_then(|x| x.as_str()) == Some("NORMAL_CLEARING")
                    && r.get("billsec").and_then(|x| x.as_u64()).unwrap_or(0) >= 1
            })
        };
        cdr_ok_60s = pairs.iter().filter(|(a, b)| leg(a) && leg(b)).count();
        if cdr_ok_60s == attempted {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    eprintln!(
        "[live_load] fresh CDR pairs {cdr_ok_60s}/{attempted}: {:?}",
        t0.elapsed()
    );

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    csv_line(&format!(
        "{ts},{n},{bext},{bsport},{attempted},{originated_ok},{peak},{kill_ok},{cdr_ok_60s}"
    ));

    // Cleanup (best-effort): single-row DELETE 404s under RLS on the live
    // Postgres stack, so stale rows may survive — the next run REUSEs them
    // (same password) and `down -v` is the true reset. sipp re-REGISTERs
    // against surviving rows without harm; removed rows 403 until expiry.
    for uuid in &uuids {
        let (s, _) = curl_json(
            "DELETE",
            &format!("{base}/api/v1/extensions/{uuid}"),
            Some(&token),
            None,
        );
        if !(s == 200 || s == 204 || s == 404) {
            eprintln!("[live_load] WARN delete ext {uuid}: {s}");
        }
    }

    assert_eq!(originated_ok, attempted, "originate shortfall");
    assert_eq!(kill_ok, attempted, "kill shortfall");
    assert_eq!(cdr_ok_60s, attempted, "fresh CDR pair shortfall (60s)");
    eprintln!(
        "[live_load] PASS {attempted} pairs (total {:?})",
        t0.elapsed()
    );
}
