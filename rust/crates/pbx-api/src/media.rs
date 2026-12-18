//! Shared media helpers for recording/voicemail playback.

use std::path::{Component, Path, PathBuf};

use axum::http::{header, HeaderMap, HeaderValue, StatusCode};

pub const DEFAULT_VOICEMAIL_ROOT: &str = "/var/lib/freeswitch/storage/voicemail";
pub const DEFAULT_RECORDINGS_ROOT: &str = "/var/lib/freeswitch/storage/recordings";

/// Decode a base64 payload (standard or URL-safe alphabet, whitespace ignored).
///
/// Also tolerates a `data:*;base64,` prefix so browser `FileReader` payloads
/// round-trip without extra handling at the call sites.
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let input = if input.starts_with("data:") {
        input.split_once(',').map(|(_, rest)| rest).unwrap_or(input)
    } else {
        input
    };
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0u8;
    for c in input.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Guess audio MIME from a filename or magic bytes.
pub fn audio_mime(filename: Option<&str>, bytes: &[u8]) -> &'static str {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return "audio/wav";
    }
    if bytes.len() >= 3 && &bytes[0..3] == b"ID3" {
        return "audio/mpeg";
    }
    if bytes.len() >= 2 && bytes[0] == 0xff && (bytes[1] & 0xe0) == 0xe0 {
        return "audio/mpeg";
    }
    if bytes.len() >= 4 && &bytes[0..4] == b"OggS" {
        return "audio/ogg";
    }
    match filename
        .and_then(|f| f.rsplit('.').next())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mp3") => "audio/mpeg",
        Some("ogg" | "oga") => "audio/ogg",
        Some("webm") => "audio/webm",
        Some("amr") => "audio/amr",
        Some("wav") => "audio/wav",
        _ => "audio/wav",
    }
}

/// Parse a single-range `Range: bytes=...` header.
///
/// Returns `Err(())` for malformed or unsatisfiable ranges (caller answers
/// 416) including zero-length bodies, multiple ranges, and `bytes=-0`.
fn parse_range(value: &str, total: u64) -> Result<(u64, u64), ()> {
    let (unit, spec) = value.trim().split_once('=').ok_or(())?;
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Err(());
    }
    let spec = spec.trim();
    if spec.is_empty() || spec.contains(',') {
        return Err(());
    }
    let (start_s, end_s) = spec.split_once('-').ok_or(())?;
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() && end_s.is_empty() {
        return Err(());
    }
    if total == 0 {
        return Err(());
    }
    let (start, end) = if start_s.is_empty() {
        // Suffix byte range: `bytes=-N` returns the final N bytes.
        let len: u64 = end_s.parse().map_err(|_| ())?;
        if len == 0 {
            return Err(());
        }
        (total.saturating_sub(len), total - 1)
    } else {
        let start: u64 = start_s.parse().map_err(|_| ())?;
        let end = if end_s.is_empty() {
            total - 1
        } else {
            end_s.parse::<u64>().map_err(|_| ())?.min(total - 1)
        };
        (start, end)
    };
    if start > end || start >= total {
        return Err(());
    }
    Ok((start, end))
}

fn safe_filename(filename: Option<&str>) -> String {
    let base = filename
        .map(|f| f.rsplit(['/', '\\']).next().unwrap_or(""))
        .unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "audio".to_owned()
    } else {
        cleaned.to_owned()
    }
}

/// Serve bytes with `Content-Type`, optional `Content-Disposition`, and HTTP
/// Range support. Pure-ish (headers only) so it is easy to test.
pub fn serve_audio(
    bytes: Vec<u8>,
    filename: Option<&str>,
    download: bool,
    range_header: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let total = bytes.len() as u64;
    let mime = audio_mime(filename, &bytes);
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, header::HeaderValue::from_static(mime));
    headers.insert(
        header::ACCEPT_RANGES,
        header::HeaderValue::from_static("bytes"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    let safe_name = safe_filename(filename);
    let mode = if download { "attachment" } else { "inline" };
    let disp = format!("{mode}; filename=\"{safe_name}\"");
    let disp_value = header::HeaderValue::from_str(&disp)
        .unwrap_or_else(|_| header::HeaderValue::from_static(mode));
    headers.insert(header::CONTENT_DISPOSITION, disp_value);

    if let Some(range) = range_header {
        match parse_range(range, total) {
            Ok((start, end)) => {
                let len = end - start + 1;
                headers.insert(
                    header::CONTENT_RANGE,
                    header::HeaderValue::from_str(&format!("bytes {start}-{end}/{total}"))
                        .unwrap_or_else(|_| header::HeaderValue::from_static("bytes */0")),
                );
                if let Ok(v) = HeaderValue::from_str(&len.to_string()) {
                    headers.insert(header::CONTENT_LENGTH, v);
                }
                let body = bytes
                    .get(start as usize..=end as usize)
                    .unwrap_or_default()
                    .to_vec();
                return (StatusCode::PARTIAL_CONTENT, headers, body);
            }
            Err(()) => {
                headers.insert(
                    header::CONTENT_RANGE,
                    HeaderValue::from_str(&format!("bytes */{total}"))
                        .unwrap_or_else(|_| HeaderValue::from_static("bytes */0")),
                );
                headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
                return (StatusCode::RANGE_NOT_SATISFIABLE, headers, Vec::new());
            }
        }
    }

    if let Ok(v) = HeaderValue::from_str(&total.to_string()) {
        headers.insert(header::CONTENT_LENGTH, v);
    }
    (StatusCode::OK, headers, bytes)
}

/// Convenience wrapper converting [`serve_audio`] output into an axum response.
pub fn audio_response(
    bytes: Vec<u8>,
    filename: Option<&str>,
    download: bool,
    range_header: Option<&str>,
) -> axum::response::Response {
    let (status, headers, body) = serve_audio(bytes, filename, download, range_header);
    let mut res = axum::response::Response::builder()
        .status(status)
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    for (name, value) in headers.iter() {
        res.headers_mut().insert(name.clone(), value.clone());
    }
    res
}

use axum::response::IntoResponse;

fn media_root(root_env: &str, default_root: &str) -> PathBuf {
    std::env::var(root_env)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default_root))
}

/// Read a local media file strictly contained under `root`.
///
/// Rejects empty paths, NUL bytes, any `..` traversal component (including
/// backslash form), and anything whose canonical path escapes the canonical
/// root (symlinks included). Absolute paths are accepted only when they
/// canonicalize to a regular file still inside `root`.
pub fn read_media_file(root: &Path, file_ref: &str) -> Option<Vec<u8>> {
    let trimmed = file_ref.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    if trimmed.split(['/', '\\']).any(|part| part == "..") {
        return None;
    }
    let rel = Path::new(trimmed);
    if rel
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
    {
        return None;
    }
    let root_canon = std::fs::canonicalize(root).ok()?;
    let candidate = if rel.is_absolute() {
        rel.to_path_buf()
    } else {
        if rel.components().any(|c| matches!(c, Component::RootDir)) {
            return None;
        }
        root.join(rel)
    };
    let canon = std::fs::canonicalize(&candidate).ok()?;
    if !canon.starts_with(&root_canon) {
        return None;
    }
    let meta = std::fs::metadata(&canon).ok()?;
    if !meta.is_file() {
        return None;
    }
    std::fs::read(&canon).ok()
}

/// Resolve media bytes from a base64 payload, falling back to a local file
/// rooted at the directory named by `root_env` (or `default_root`).
///
/// Invalid base64 or any missing/unsafe file path resolves to `None`; callers
/// decide whether that is a 404 (recordings/greetings) or metadata fallback.
pub fn resolve_media_bytes(
    base64: Option<&str>,
    file_ref: Option<&str>,
    root_env: &str,
    default_root: &str,
) -> Option<Vec<u8>> {
    if let Some(encoded) = base64 {
        if !encoded.trim().is_empty() {
            if let Some(bytes) = decode_base64(encoded) {
                return Some(bytes);
            }
        }
    }
    let file_ref = file_ref?;
    let root = media_root(root_env, default_root);
    read_media_file(&root, file_ref)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decodes_wav_and_range_serves_206() {
        let raw = b"RIFF\x00\x00\x00\x00WAVEfmt ";
        let enc = {
            const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut s = String::new();
            for chunk in raw.chunks(3) {
                let b = [
                    chunk[0],
                    *chunk.get(1).unwrap_or(&0),
                    *chunk.get(2).unwrap_or(&0),
                ];
                let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
                s.push(A[((n >> 18) & 63) as usize] as char);
                s.push(A[((n >> 12) & 63) as usize] as char);
                s.push(if chunk.len() > 1 {
                    A[((n >> 6) & 63) as usize] as char
                } else {
                    '='
                });
                s.push(if chunk.len() > 2 {
                    A[(n & 63) as usize] as char
                } else {
                    '='
                });
            }
            s
        };
        let decoded = decode_base64(&enc).expect("decode");
        assert_eq!(decoded, raw);
        let (status, headers, body) = serve_audio(decoded, Some("m.wav"), false, Some("bytes=0-3"));
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body, b"RIFF");
        assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "audio/wav");
        assert_eq!(headers.get(header::CONTENT_RANGE).unwrap(), "bytes 0-3/16");
    }

    #[test]
    fn range_suffix_open_and_invalid_cases() {
        let raw = b"0123456789";
        let (status, headers, body) =
            serve_audio(raw.to_vec(), Some("a.wav"), false, Some("bytes=-3"));
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body, b"789");
        assert_eq!(headers.get(header::CONTENT_RANGE).unwrap(), "bytes 7-9/10");

        let (status, headers, body) =
            serve_audio(raw.to_vec(), Some("a.wav"), false, Some("bytes=-50"));
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body, raw.as_slice());
        assert_eq!(headers.get(header::CONTENT_RANGE).unwrap(), "bytes 0-9/10");

        let (status, _, body) = serve_audio(raw.to_vec(), Some("a.wav"), false, Some("bytes=5-"));
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body, b"56789");

        for bad in [
            "bytes=-0",
            "bytes=20-30",
            "bytes=5-2",
            "bytes=abc",
            "bytes=0-1,3-4",
            "items=0-1",
            "bytes=",
        ] {
            let (status, headers, body) =
                serve_audio(raw.to_vec(), Some("a.wav"), false, Some(bad));
            assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE, "{bad}");
            assert!(body.is_empty(), "{bad}");
            assert_eq!(headers.get(header::CONTENT_RANGE).unwrap(), "bytes */10");
        }
    }

    #[test]
    fn zero_length_body_and_unsatisfiable_range() {
        let (status, headers, body) = serve_audio(Vec::new(), Some("a.wav"), false, None);
        assert_eq!(status, StatusCode::OK);
        assert!(body.is_empty());
        assert_eq!(headers.get(header::CONTENT_LENGTH).unwrap(), "0");

        let (status, headers, body) =
            serve_audio(Vec::new(), Some("a.wav"), false, Some("bytes=0-0"));
        assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert!(body.is_empty());
        assert_eq!(headers.get(header::CONTENT_RANGE).unwrap(), "bytes */0");
    }

    #[test]
    fn header_safety_sanitizes_disposition_filename() {
        let (_, headers, _) = serve_audio(
            b"RIFF0000WAVE".to_vec(),
            Some("bad\r\nX-Evil: 1\".wav"),
            true,
            None,
        );
        let disp = headers.get(header::CONTENT_DISPOSITION).unwrap();
        let s = disp.to_str().unwrap();
        assert!(s.starts_with("attachment; filename=\""));
        assert!(!s.contains('\r') && !s.contains('\n'));
        // Only the two framing quotes from Content-Disposition remain; the
        // embedded quote / header-breaking characters are sanitized.
        assert_eq!(s.matches('"').count(), 2, "{s}");
        assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "audio/wav");
    }

    #[test]
    fn local_file_resolution_rejects_traversal_and_escapes() {
        let base =
            std::env::temp_dir().join(format!("pbx-media-test-{}", uuid::Uuid::now_v7().simple()));
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("ok.wav"), b"RIFF0000WAVE").unwrap();
        std::fs::write(base.join("outside.wav"), b"secret").unwrap();

        assert_eq!(
            read_media_file(&root, "ok.wav").as_deref(),
            Some(b"RIFF0000WAVE".as_slice())
        );
        assert!(read_media_file(&root, "../outside.wav").is_none());
        assert!(read_media_file(&root, "..\\outside.wav").is_none());
        assert!(read_media_file(&root, base.join("outside.wav").to_str().unwrap()).is_none());
        assert!(read_media_file(&root, "missing.wav").is_none());
        assert!(read_media_file(&root, "").is_none());

        // Absolute path inside the root is allowed once canonicalized.
        let inside = root.join("ok.wav");
        assert_eq!(
            read_media_file(&root, inside.to_str().unwrap()).as_deref(),
            Some(b"RIFF0000WAVE".as_slice())
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
