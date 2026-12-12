//! Backup/restore router — DR parity with PHP `core/databases/*`
//! (connection admin) + config archive/download + scheduled backup gap.
//!
//! Order: models → schemas → handlers.
//!
//! Backup honesty (T6): these endpoints NEVER fabricate success.
//! - `pg_dump`/`tar` missing or failing → 503 + `{"detail"}`, and no
//!   placeholder file is left behind (any partial file is removed).
//! - The old marker-stub fallback (`-- pbx ... backup ...` comment files)
//!   is refused on the way out (never written) and rejected on restore.
//! - Config restore really untars the archive into `CONFIG_DIR` with
//!   path-traversal, file-count and size caps.
//!
//! Endpoints (all `domain_id`-scoped by filename prefix + permission-gated):
//! - GET /api/v1/backups — list backup files for this domain
//! - POST /api/v1/backups/db — dump DB (pg_dump when postgres, else sqlite copy)
//! - POST /api/v1/backups/config — tar config snapshot of `CONFIG_DIR`
//! - POST /api/v1/backups/restore — restore DB from a prior dump, or
//!   extract a config archive into `CONFIG_DIR`
//! - GET /api/v1/backups/{name}/download — download one backup file
//! - DELETE /api/v1/backups/{name} — delete one backup file

use axum::{
    http::{header, StatusCode},
    response::IntoResponse,
    Extension, Json, Router,
};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupKind {
    Db,
    Config,
}

pub fn backup_filename(domain: &uuid::Uuid, kind: BackupKind, ts: i64) -> String {
    let ext = match kind {
        BackupKind::Db => "sql",
        BackupKind::Config => "tar.gz",
    };
    let prefix = match kind {
        BackupKind::Db => "db",
        BackupKind::Config => "config",
    };
    format!("{prefix}-{domain}-{ts}.{ext}")
}

/// Reject path traversal / absolute paths. Pure — unit-testable.
pub fn sanitize_backup_name(name: &str) -> Option<String> {
    if name.is_empty() || name.len() > 128 {
        return None;
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return None;
    }
    if !(name.ends_with(".sql") || name.ends_with(".tar.gz")) {
        return None;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return None;
    }
    Some(name.to_owned())
}

/// Prefix of the placeholder marker files the old fallback wrote
/// (`-- pbx db backup ...` / `-- pbx sqlite backup ...`).
const MARKER_PREFIX_LONG: &str = "-- pbx";
const MARKER_PREFIX_SHORT: &str = "--pbx";

/// True when `content` is a placeholder marker dump rather than a real
/// database dump. Real `pg_dump` output also starts with `--` comments
/// (`-- PostgreSQL database dump`), so the check pins our exact marker
/// prefix instead of any leading comment. Pure — unit-testable.
pub fn is_marker_dump(content: &[u8]) -> bool {
    let text = String::from_utf8_lossy(content);
    let t = text.trim_start_matches(|c: char| c == '\u{FEFF}' || c.is_whitespace());
    t.starts_with(MARKER_PREFIX_LONG) || t.starts_with(MARKER_PREFIX_SHORT)
}

/// True when `content` looks like a real sqlite file
/// (`SQLite format 3\0` magic). Pure — unit-testable.
pub fn is_sqlite_image(content: &[u8]) -> bool {
    content.len() >= 16 && content[..16] == *b"SQLite format 3\0"
}

/// True when `content` starts with the gzip magic bytes. Pure — unit-testable.
pub fn is_gzip_image(content: &[u8]) -> bool {
    content.len() >= 2 && content[0] == 0x1f && content[1] == 0x8b
}

/// Archive safety caps for config restore.
pub const MAX_ARCHIVE_MEMBERS: usize = 10_000;
pub const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

/// Reject archive members that could escape the destination on extract:
/// absolute paths, Windows drive/UNC prefixes, and any `..` component.
/// Pure — unit-testable.
pub fn is_safe_archive_member(name: &str) -> bool {
    let n = name.trim().trim_end_matches('/');
    if n.is_empty() || n == "." {
        return false;
    }
    if n.starts_with('/') || n.starts_with('\\') {
        return false;
    }
    let b = n.as_bytes();
    if b.len() >= 2 && b[1] == b':' {
        return false;
    }
    for comp in n.split(['/', '\\']) {
        if comp == ".." {
            return false;
        }
    }
    true
}

/// Enforce the file-count and compressed-size caps on a config archive.
/// Pure — unit-testable.
pub fn check_archive_limits(member_count: usize, archive_bytes: u64) -> Result<(), String> {
    if member_count > MAX_ARCHIVE_MEMBERS {
        return Err(format!(
            "archive holds {member_count} entries (limit {MAX_ARCHIVE_MEMBERS})"
        ));
    }
    if archive_bytes > MAX_ARCHIVE_BYTES {
        return Err(format!(
            "archive is {archive_bytes} bytes (limit {MAX_ARCHIVE_BYTES})"
        ));
    }
    Ok(())
}

fn backup_dir() -> std::path::PathBuf {
    std::env::var("BACKUP_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("pbx-backups"))
}

fn config_dir() -> std::path::PathBuf {
    std::env::var("CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("config"))
}

fn domain_prefix(domain: &uuid::Uuid) -> String {
    domain.to_string()
}

pub fn backup_manifest_json(
    domain: &uuid::Uuid,
    kind: BackupKind,
    name: &str,
    size: u64,
) -> serde_json::Value {
    serde_json::json!({
        "domain_id": domain.to_string(),
        "kind": match kind { BackupKind::Db => "db", BackupKind::Config => "config" },
        "name": name,
        "size": size,
    })
}

/// 503 helper: the tool (or source data) needed for an honest backup is
/// missing, so fail loudly instead of writing a fake success file.
fn tool_unavailable(detail: String) -> axum::response::Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({"detail": detail})),
    )
        .into_response()
}

async fn list_backups(Extension(claims): Extension<pbx_core::auth::Claims>) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "backup_view") {
        return (s, j).into_response();
    }
    let domain = crate::routing_db::domain(&claims);
    let dir = backup_dir();
    let mut items: Vec<serde_json::Value> = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            if let Some(n) = e.file_name().to_str().map(str::to_owned) {
                if n.contains(&domain_prefix(&domain)) {
                    let meta = e.metadata().await.ok();
                    let size = meta.map(|m| m.len()).unwrap_or(0);
                    let kind = if n.ends_with(".tar.gz") {
                        BackupKind::Config
                    } else {
                        BackupKind::Db
                    };
                    items.push(backup_manifest_json(&domain, kind, &n, size));
                }
            }
        }
    }
    items.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Json(serde_json::json!({"data": items, "total": items.len()})).into_response()
}

#[tracing::instrument]
async fn create_db_backup(
    Extension(claims): Extension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "backup_add") {
        return (s, j).into_response();
    }
    let domain = crate::routing_db::domain(&claims);
    let dir = backup_dir();
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        tracing::error!(error = %e, "db backup insert failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"detail": format!("mkdir failed: {e}")})),
        )
            .into_response();
    }
    let ts = chrono::Utc::now().timestamp();
    let name = backup_filename(&domain, BackupKind::Db, ts);
    let path = dir.join(&name);
    // Postgres: pg_dump via tokio::process. sqlite: copy the live DB file.
    // Either way a missing tool / missing source is a loud 503 — never a
    // fake marker file.
    let db_url = std::env::var("DATABASE_URL").unwrap_or_default();
    if db_url.starts_with("postgres") {
        let out = match tokio::process::Command::new("pg_dump")
            .arg(&db_url)
            .output()
            .await
        {
            Ok(o) => o,
            Err(e) => {
                tracing::error!(error = %e, "pg_dump unavailable");
                return tool_unavailable(format!(
                    "pg_dump unavailable ({e}); refusing to write a placeholder backup"
                ));
            }
        };
        if !out.status.success() {
            tracing::error!("pg_dump failed");
            return tool_unavailable(format!(
                "pg_dump failed: {}; refusing to write a placeholder backup",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        if out.stdout.is_empty() || is_marker_dump(&out.stdout) {
            tracing::error!("pg_dump produced no usable dump");
            return tool_unavailable(
                "pg_dump produced no usable dump; refusing to write a placeholder backup"
                    .to_owned(),
            );
        }
        if let Err(e) = tokio::fs::write(&path, &out.stdout).await {
            tracing::error!(error = %e, "db backup insert failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"detail": format!("backup write failed: {e}")})),
            )
                .into_response();
        }
    } else {
        // sqlite file from DATABASE_URL: best-effort copy, verified by magic.
        let src = db_url
            .strip_prefix("sqlite://")
            .and_then(|s| s.split('?').next())
            .map(str::to_owned);
        let Some(src) = src else {
            return tool_unavailable(
                "DATABASE_URL does not point at a sqlite file; refusing to write a placeholder backup"
                    .to_owned(),
            );
        };
        if let Err(e) = tokio::fs::copy(&src, &path).await {
            tracing::error!(error = %e, "sqlite backup copy failed");
            return tool_unavailable(format!(
                "sqlite backup copy failed ({e}); refusing to write a placeholder backup"
            ));
        }
        let copied = tokio::fs::read(&path).await.unwrap_or_default();
        if !is_sqlite_image(&copied) {
            let _ = tokio::fs::remove_file(&path).await;
            tracing::error!("sqlite backup copy is not a sqlite image");
            return tool_unavailable(
                "sqlite backup copy is not a sqlite image; refusing to keep a bogus backup"
                    .to_owned(),
            );
        }
    }
    (
        StatusCode::CREATED,
        Json(serde_json::json!({"name": name, "kind": "db", "domain_id": domain})),
    )
        .into_response()
}

#[tracing::instrument]
async fn create_config_backup(
    Extension(claims): Extension<pbx_core::auth::Claims>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "backup_add") {
        return (s, j).into_response();
    }
    let domain = crate::routing_db::domain(&claims);
    let dir = backup_dir();
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        tracing::error!(error = %e, "config backup insert failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"detail": format!("mkdir failed: {e}")})),
        )
            .into_response();
    }
    let cfg = config_dir();
    match tokio::fs::metadata(&cfg).await {
        Ok(m) if m.is_dir() => {}
        _ => {
            return tool_unavailable(format!(
                "CONFIG_DIR '{}' is missing; refusing to write a manifest stub",
                cfg.display()
            ));
        }
    }
    let ts = chrono::Utc::now().timestamp();
    let name = backup_filename(&domain, BackupKind::Config, ts);
    let path = dir.join(&name);
    // Config snapshot: tar the *contents* of CONFIG_DIR so restore can
    // untar straight back into it. `tar` missing/failing is a loud 503 —
    // never a manifest-text stub masquerading as an archive.
    let out = match tokio::process::Command::new("tar")
        .arg("-czf")
        .arg(&path)
        .arg("-C")
        .arg(&cfg)
        .arg(".")
        .output()
        .await
    {
        Ok(o) => o,
        Err(e) => {
            tracing::error!(error = %e, "tar unavailable");
            return tool_unavailable(format!(
                "tar unavailable ({e}); refusing to write a manifest stub"
            ));
        }
    };
    if !out.status.success() {
        let _ = tokio::fs::remove_file(&path).await;
        tracing::error!("tar failed");
        return tool_unavailable(format!(
            "tar failed: {}; refusing to write a manifest stub",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let bytes = tokio::fs::read(&path).await.unwrap_or_default();
    if bytes.is_empty() || !is_gzip_image(&bytes) {
        let _ = tokio::fs::remove_file(&path).await;
        tracing::error!("tar produced an invalid archive");
        return tool_unavailable(
            "tar produced an invalid archive; refusing to keep a bogus backup".to_owned(),
        );
    }
    (
        StatusCode::CREATED,
        Json(serde_json::json!({"name": name, "kind": "config", "domain_id": domain})),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct RestoreReq {
    name: String,
}

/// List archive members via `tar -tzf` (one name per line).
async fn list_archive_members(archive: &std::path::Path) -> Result<Vec<String>, String> {
    let out = tokio::process::Command::new("tar")
        .arg("-tzf")
        .arg(archive)
        .output()
        .await
        .map_err(|e| format!("tar unavailable: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "tar list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().trim_end_matches('/').to_owned())
        .filter(|l| !l.is_empty() && l != ".")
        .collect())
}

/// Reject archives that smuggle links: in `tar -tzvf` output GNU/BSD both
/// render symlinks as `name -> target` (and hardlinks as `name link to …`).
/// A legit config tree rarely needs links on restore; a planted one must
/// not get them. Best-effort: unparseable output is treated as clean and
/// the member-name checks below still apply.
async fn archive_has_links(archive: &std::path::Path) -> Result<bool, String> {
    let out = tokio::process::Command::new("tar")
        .arg("-tzvf")
        .arg(archive)
        .output()
        .await
        .map_err(|e| format!("tar unavailable: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "tar list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text
        .lines()
        .any(|l| l.contains(" -> ") || l.contains(" link to ")))
}

/// Validate then untar `archive` into `dest`. Returns the restored member
/// count. `Err(status, detail)`: 503 when `tar` itself is missing, else
/// 422 for a corrupt/forbidden archive.
async fn extract_config_archive(
    archive: &std::path::Path,
    dest: &std::path::Path,
) -> Result<usize, (StatusCode, String)> {
    let meta = tokio::fs::metadata(archive).await.map_err(|e| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("stat failed: {e}"),
        )
    })?;
    if meta.len() > MAX_ARCHIVE_BYTES {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "archive is {} bytes (limit {MAX_ARCHIVE_BYTES})",
                meta.len()
            ),
        ));
    }
    let head = tokio::fs::read(archive).await.map_err(|e| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("read failed: {e}"),
        )
    })?;
    if !is_gzip_image(&head) {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "not a gzip archive; refusing to extract".to_owned(),
        ));
    }
    let members = list_archive_members(archive).await.map_err(|e| {
        if e.starts_with("tar unavailable") {
            (StatusCode::SERVICE_UNAVAILABLE, e)
        } else {
            (StatusCode::UNPROCESSABLE_ENTITY, e)
        }
    })?;
    if let Err(detail) = check_archive_limits(members.len(), meta.len()) {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, detail));
    }
    for m in &members {
        if !is_safe_archive_member(m) {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("unsafe archive member '{m}'; refusing to extract"),
            ));
        }
    }
    match archive_has_links(archive).await {
        Ok(true) => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                "archive contains link entries; refusing to extract".to_owned(),
            ));
        }
        Ok(false) => {}
        Err(e) => {
            if e.starts_with("tar unavailable") {
                return Err((StatusCode::SERVICE_UNAVAILABLE, e));
            }
            return Err((StatusCode::UNPROCESSABLE_ENTITY, e));
        }
    }
    if let Err(e) = tokio::fs::create_dir_all(dest).await {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("mkdir failed: {e}"),
        ));
    }
    let out = tokio::process::Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .output()
        .await
        .map_err(|e| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                format!("tar unavailable: {e}"),
            )
        })?;
    if !out.status.success() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "tar extract failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    Ok(members.len())
}

#[tracing::instrument(skip(payload))]
async fn restore_backup(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    Json(payload): Json<RestoreReq>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "backup_add") {
        return (s, j).into_response();
    }
    let domain = crate::routing_db::domain(&claims);
    let Some(safe) = sanitize_backup_name(&payload.name) else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "invalid backup name"})),
        )
            .into_response();
    };
    if !safe.contains(&domain.to_string()) {
        tracing::warn!("backup not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    }
    let path = backup_dir().join(&safe);
    if tokio::fs::metadata(&path).await.is_err() {
        tracing::warn!("backup not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    }
    if safe.ends_with(".sql") {
        let content = tokio::fs::read(&path).await.unwrap_or_default();
        // Marker stubs are not restorable: say so instead of no-op success.
        if content.is_empty() || is_marker_dump(&content) {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(
                    serde_json::json!({"detail": "backup is a placeholder marker, not a restorable dump; create a fresh backup once database tools are available"}),
                ),
            )
                .into_response();
        }
        let db_url = std::env::var("DATABASE_URL").unwrap_or_default();
        if db_url.starts_with("postgres") {
            let tmp =
                std::env::temp_dir().join(format!("pbx-restore-{}-{safe}", std::process::id()));
            if let Err(e) = tokio::fs::write(&tmp, &content).await {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"detail": format!("staging restore failed: {e}")})),
                )
                    .into_response();
            }
            let psql = tokio::process::Command::new("psql")
                .arg(&db_url)
                .arg("-f")
                .arg(&tmp)
                .output()
                .await;
            let _ = tokio::fs::remove_file(&tmp).await;
            match psql {
                Ok(o) if o.status.success() => {}
                Ok(o) => {
                    let stderr: String = String::from_utf8_lossy(&o.stderr)
                        .trim()
                        .chars()
                        .take(500)
                        .collect();
                    // Fallback: execute SQL text directly for sqlite-compat
                    // dumps — but surface the psql failure either way.
                    let db = crate::routing_db::conn().await;
                    use sea_orm::ConnectionTrait;
                    let sql = String::from_utf8_lossy(&content).into_owned();
                    match db.execute_unprepared(&sql).await {
                        Ok(_) => {
                            return (
                                StatusCode::OK,
                                Json(serde_json::json!({
                                    "name": safe,
                                    "restored": true,
                                    "warning": format!("psql failed ({stderr}); restored via SQL fallback"),
                                })),
                            )
                                .into_response();
                        }
                        Err(e2) => {
                            return (
                                StatusCode::BAD_GATEWAY,
                                Json(serde_json::json!({"detail": format!("restore failed: psql: {stderr}; fallback: {e2}")})),
                            )
                                .into_response();
                        }
                    }
                }
                Err(e) => {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(serde_json::json!({"detail": format!("psql unavailable: {e}")})),
                    )
                        .into_response();
                }
            }
        } else {
            // sqlite: copy backup over live file when DATABASE_URL points at one.
            if let Some(src) = db_url
                .strip_prefix("sqlite://")
                .and_then(|s| s.split('?').next())
            {
                if let Err(e) = tokio::fs::copy(&path, src).await {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"detail": format!("sqlite restore failed: {e}")})),
                    )
                        .into_response();
                }
            } else {
                return tool_unavailable(
                    "DATABASE_URL does not point at a sqlite file; cannot restore".to_owned(),
                );
            }
        }
    } else {
        // `.tar.gz`: really extract into CONFIG_DIR (safe members only).
        match extract_config_archive(&path, &config_dir()).await {
            Ok(files) => {
                return (
                    StatusCode::OK,
                    Json(serde_json::json!({"name": safe, "restored": true, "files": files})),
                )
                    .into_response();
            }
            Err((s, detail)) => {
                return (s, Json(serde_json::json!({"detail": detail}))).into_response();
            }
        }
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({"name": safe, "restored": true})),
    )
        .into_response()
}

#[tracing::instrument(fields(name = %name))]
async fn download_backup(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "backup_view") {
        return (s, j).into_response();
    }
    let domain = crate::routing_db::domain(&claims);
    // Unknown names, cross-tenant names and missing files are all 404
    // (no tenant-oracle beyond what `sanitize` already enforces).
    let Some(safe) = sanitize_backup_name(&name) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    };
    if !safe.contains(&domain.to_string()) {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    }
    let bytes = match tokio::fs::read(backup_dir().join(&safe)).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"detail": "not found"})),
            )
                .into_response();
        }
    };
    let content_type = if safe.ends_with(".tar.gz") {
        "application/gzip"
    } else {
        "application/sql"
    };
    (
        [
            (header::CONTENT_TYPE, content_type),
            (
                header::CONTENT_DISPOSITION,
                &format!("attachment; filename=\"{safe}\""),
            ),
        ],
        bytes,
    )
        .into_response()
}

#[tracing::instrument(fields(name = %name))]
async fn delete_backup(
    Extension(claims): Extension<pbx_core::auth::Claims>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> impl IntoResponse {
    if let Some((s, j)) = crate::tenant::deny_if_missing(&claims, "backup_delete") {
        return (s, j).into_response();
    }
    let domain = crate::routing_db::domain(&claims);
    let Some(safe) = sanitize_backup_name(&name) else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"detail": "invalid backup name"})),
        )
            .into_response();
    };
    if !safe.contains(&domain.to_string()) {
        tracing::warn!("backup not found");
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response();
    }
    match tokio::fs::remove_file(backup_dir().join(&safe)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"detail": "not found"})),
        )
            .into_response(),
    }
}

pub fn backup_router() -> Router {
    Router::new()
        .route("/api/v1/backups", axum::routing::get(list_backups))
        .route("/api/v1/backups/", axum::routing::get(list_backups))
        .route("/api/v1/backups/db", axum::routing::post(create_db_backup))
        .route(
            "/api/v1/backups/config",
            axum::routing::post(create_config_backup),
        )
        .route(
            "/api/v1/backups/restore",
            axum::routing::post(restore_backup),
        )
        .route(
            "/api/v1/backups/{name}/download",
            axum::routing::get(download_backup),
        )
        .route(
            "/api/v1/backups/{name}",
            axum::routing::delete(delete_backup),
        )
        .layer(axum::middleware::from_fn(crate::require_tenant))
}

#[cfg(test)]
mod tests {
    use super::{
        backup_filename, check_archive_limits, is_gzip_image, is_marker_dump,
        is_safe_archive_member, is_sqlite_image, sanitize_backup_name, BackupKind,
        MAX_ARCHIVE_BYTES, MAX_ARCHIVE_MEMBERS,
    };

    #[test]
    fn backup_filename_carries_domain_and_ext() {
        let d = uuid::Uuid::nil();
        let n = backup_filename(&d, BackupKind::Db, 123);
        assert!(n.contains(&d.to_string()) && n.ends_with(".sql"));
        let c = backup_filename(&d, BackupKind::Config, 123);
        assert!(c.ends_with(".tar.gz"));
    }

    #[test]
    fn backup_name_rejects_traversal() {
        assert!(sanitize_backup_name("../../etc/passwd").is_none());
        assert!(sanitize_backup_name("/abs.sql").is_none());
        assert!(sanitize_backup_name("evil.sh").is_none());
        assert!(sanitize_backup_name("db-ok_1.sql").is_some());
        // Extended: backslashes, `..` anywhere, wrong/upper-case extensions,
        // over-long names, and characters outside the allow-list.
        assert!(sanitize_backup_name("..\\win.sql").is_none());
        assert!(sanitize_backup_name("sub\\dir.sql").is_none());
        assert!(sanitize_backup_name("db-..-x.sql").is_none());
        assert!(sanitize_backup_name("x.sql ").is_none());
        assert!(sanitize_backup_name("x.SQL").is_none());
        assert!(sanitize_backup_name("x.tar").is_none());
        assert!(sanitize_backup_name("").is_none());
        assert!(sanitize_backup_name(&"a".repeat(129)).is_none());
        assert!(sanitize_backup_name(&format!("{}.sql", "a".repeat(124))).is_some());
        assert!(sanitize_backup_name("db a.sql").is_none());
        assert!(sanitize_backup_name("db;rm.sql").is_none());
        let d = uuid::Uuid::nil();
        assert!(sanitize_backup_name(&format!("config-{d}-123.tar.gz")).is_some());
    }

    #[test]
    fn marker_dump_detection() {
        // Old placeholder stubs are markers …
        assert!(is_marker_dump(b"-- pbx db backup x domain y ts 1\n"));
        assert!(is_marker_dump(b"-- pbx sqlite backup x domain y ts 1\n"));
        assert!(is_marker_dump(b"  --pbx db backup\n"));
        assert!(is_marker_dump(b"\n\n-- pbx db backup\n"));
        // … but real pg_dump output is not, even though it leads with `--`.
        assert!(!is_marker_dump(
            b"--\n-- PostgreSQL database dump\n--\n\nSELECT 1;\n"
        ));
        assert!(!is_marker_dump(b"-- just a comment\nSELECT 1;\n"));
        assert!(!is_marker_dump(b"SELECT 1;\n"));
        assert!(!is_marker_dump(b""));
        // Binary sqlite images are not markers either.
        let mut img = b"SQLite format 3\0".to_vec();
        img.extend([0u8; 100]);
        assert!(!is_marker_dump(&img));
        assert!(is_sqlite_image(&img));
        assert!(!is_sqlite_image(b"-- pbx db backup\n"));
        // Gzip magic.
        assert!(is_gzip_image(&[0x1f, 0x8b, 0x08, 0x00]));
        assert!(!is_gzip_image(b"-- pbx db backup\n"));
        assert!(!is_gzip_image(b""));
    }

    #[test]
    fn backup_manifest_json_carries_kind() {
        let d = uuid::Uuid::nil();
        let m = super::backup_manifest_json(&d, BackupKind::Db, "db-x.sql", 10);
        assert_eq!(m["kind"], "db");
        assert_eq!(m["size"], 10);
    }

    #[test]
    fn archive_member_validation() {
        for bad in [
            "",
            ".",
            "/abs/path.xml",
            "\\abs\\path.xml",
            "../evil.txt",
            "a/../../b.xml",
            "..\\evil.txt",
            "C:\\win\\evil.xml",
            "C:/win/evil.xml",
            "\\\\server\\share.xml",
        ] {
            assert!(!is_safe_archive_member(bad), "{bad}");
        }
        for good in [
            "vars.xml",
            "config/vars.xml",
            "./vars.xml",
            "a/b/c/dialplan.xml",
            "sip_profiles/external/voip.xml",
            "dir/",
        ] {
            assert!(is_safe_archive_member(good), "{good}");
        }
    }

    #[test]
    fn archive_limits_enforced() {
        assert!(check_archive_limits(0, 0).is_ok());
        assert!(check_archive_limits(MAX_ARCHIVE_MEMBERS, MAX_ARCHIVE_BYTES).is_ok());
        assert!(check_archive_limits(MAX_ARCHIVE_MEMBERS + 1, 0).is_err());
        assert!(check_archive_limits(0, MAX_ARCHIVE_BYTES + 1).is_err());
    }

    // --- tempdir helpers: hand-rolled tar + stored-gzip writers so the
    // traversal tests need no new crates (creation is pure Rust; listing
    // and extraction still exercise the real system `tar`). ---

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    0xEDB8_8320 ^ (crc >> 1)
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn tar_entry(name: &str, body: &[u8]) -> Vec<u8> {
        let mut hdr = [0u8; 512];
        let nb = name.as_bytes();
        assert!(nb.len() < 100, "test name too long");
        hdr[..nb.len()].copy_from_slice(nb);
        hdr[100..108].copy_from_slice(b"0000777\0");
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let size = format!("{:011o}\0", body.len());
        hdr[124..124 + size.len()].copy_from_slice(size.as_bytes());
        let mtime = format!("{:011o}\0", 0u64);
        hdr[136..136 + mtime.len()].copy_from_slice(mtime.as_bytes());
        hdr[148..156].copy_from_slice(b"        ");
        hdr[156] = b'0';
        hdr[257..262].copy_from_slice(b"ustar");
        hdr[263..265].copy_from_slice(b"00");
        let sum: u32 = hdr.iter().map(|&b| b as u32).sum();
        let chk = format!("{sum:06o}\0 ");
        hdr[148..156].copy_from_slice(chk.as_bytes());
        let mut out = hdr.to_vec();
        out.extend_from_slice(body);
        while out.len() % 512 != 0 {
            out.push(0);
        }
        out
    }

    fn gzip_stored(raw: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0x03];
        let chunks: Vec<&[u8]> = raw.chunks(65535).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            out.push(if i + 1 == chunks.len() { 0x01 } else { 0x00 });
            let len = chunk.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(chunk);
        }
        out.extend_from_slice(&crc32(raw).to_le_bytes());
        out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        out
    }

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let base =
            std::env::temp_dir().join(format!("pbx-backup-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("dest")).unwrap();
        base
    }

    async fn tar_present() -> bool {
        tokio::process::Command::new("tar")
            .arg("--version")
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn restore_rejects_tar_path_traversal() {
        if !tar_present().await {
            return;
        }
        let base = scratch_dir("traversal");
        let mut raw = tar_entry("../evil.txt", b"pwned");
        raw.extend(tar_entry("ok.txt", b"fine"));
        raw.extend(vec![0u8; 1024]);
        let archive = base.join("evil.tar.gz");
        std::fs::write(&archive, gzip_stored(&raw)).unwrap();
        let err = super::extract_config_archive(&archive, &base.join("dest"))
            .await
            .expect_err("traversal member must be rejected");
        assert!(err.1.contains("unsafe"), "detail: {err:?}");
        assert!(!base.join("evil.txt").exists());
        assert!(!base.join("dest").join("evil.txt").exists());
        assert!(!base.join("dest").join("ok.txt").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn restore_extracts_clean_archive() {
        if !tar_present().await {
            return;
        }
        let base = scratch_dir("clean");
        let mut raw = tar_entry("./vars.xml", b"<vars/>");
        raw.extend(tar_entry("dialplan/default.xml", b"<dp/>"));
        raw.extend(vec![0u8; 1024]);
        let archive = base.join("good.tar.gz");
        std::fs::write(&archive, gzip_stored(&raw)).unwrap();
        let n = super::extract_config_archive(&archive, &base.join("dest"))
            .await
            .expect("clean archive must extract");
        assert_eq!(n, 2);
        assert_eq!(
            std::fs::read(base.join("dest").join("vars.xml")).unwrap(),
            b"<vars/>"
        );
        assert_eq!(
            std::fs::read(base.join("dest").join("dialplan").join("default.xml")).unwrap(),
            b"<dp/>"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn restore_rejects_bogus_gzip() {
        let base = scratch_dir("bogus");
        let archive = base.join("bogus.tar.gz");
        std::fs::write(&archive, b"-- pbx fake manifest\n").unwrap();
        let err = super::extract_config_archive(&archive, &base.join("dest"))
            .await
            .expect_err("non-gzip must be rejected");
        assert!(err.1.contains("gzip"), "detail: {err:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    async fn admin_token() -> String {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let res = crate::test_app()
            .oneshot(
                Request::post("/api/v1/auth/login")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"username":"admin","password":"x"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), 1024 * 64)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        v["access_token"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn download_unknown_and_cross_tenant_404() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let token = admin_token().await;
        let own: uuid::Uuid = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, "default".as_bytes());
        let other = uuid::Uuid::now_v7();
        for name in [
            format!("db-{other}-123.sql"),
            format!("config-{other}-123.tar.gz"),
            // Right tenant, but no such file on disk.
            format!("db-{own}-1.sql"),
            format!("config-{own}-1.tar.gz"),
            // Not even a valid backup name.
            "nope.sql".to_owned(),
        ] {
            let res = crate::test_app()
                .oneshot(
                    Request::get(format!("/api/v1/backups/{name}/download"))
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                axum::http::StatusCode::NOT_FOUND,
                "download of {name}"
            );
        }
    }
}
