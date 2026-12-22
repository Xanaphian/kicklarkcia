use std::path::Path;

use axum::body::Body;
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE,
    RANGE,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio_util::io::ReaderStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteRangeOutcome {
    Single { start: u64, end: u64 },
    IgnoreAndSendFull,
    Unsatisfiable,
}

/// Parses an HTTP `Range` header value against a file of `file_size` bytes
/// according to RFC 9110 §14.1.2.
pub fn parse_byte_range(header_value: &str, file_size: u64) -> ByteRangeOutcome {
    let trimmed = header_value.trim();
    let Some((unit, spec)) = trimmed.split_once('=') else {
        return ByteRangeOutcome::Unsatisfiable;
    };

    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return ByteRangeOutcome::Unsatisfiable;
    }

    let spec = spec.trim();
    if spec.is_empty() {
        return ByteRangeOutcome::Unsatisfiable;
    }

    // Multiple comma-separated ranges: per RFC 9110, servers that do not emit
    // multipart/byteranges may ignore the Range header and return 200 OK.
    if spec.contains(',') {
        return if file_size == 0 {
            ByteRangeOutcome::Unsatisfiable
        } else {
            ByteRangeOutcome::IgnoreAndSendFull
        };
    }

    if file_size == 0 {
        return ByteRangeOutcome::Unsatisfiable;
    }

    let Some((start_raw, end_raw)) = spec.split_once('-') else {
        return ByteRangeOutcome::Unsatisfiable;
    };

    let start_str = start_raw.trim();
    let end_str = end_raw.trim();

    match (start_str.is_empty(), end_str.is_empty()) {
        (true, true) => ByteRangeOutcome::Unsatisfiable,
        // Suffix range: `-N`
        (true, false) => {
            let Some(suffix_len) = parse_ascii_u64(end_str) else {
                return ByteRangeOutcome::Unsatisfiable;
            };
            if suffix_len == 0 {
                return ByteRangeOutcome::Unsatisfiable;
            }
            let start = file_size.saturating_sub(suffix_len);
            let end = file_size - 1;
            ByteRangeOutcome::Single { start, end }
        }
        // Open-ended range: `N-`
        (false, true) => {
            let Some(start) = parse_ascii_u64(start_str) else {
                return ByteRangeOutcome::Unsatisfiable;
            };
            if start >= file_size {
                return ByteRangeOutcome::Unsatisfiable;
            }
            ByteRangeOutcome::Single {
                start,
                end: file_size - 1,
            }
        }
        // Bounded range: `N-M`
        (false, false) => {
            let (Some(start), Some(end)) = (parse_ascii_u64(start_str), parse_ascii_u64(end_str))
            else {
                return ByteRangeOutcome::Unsatisfiable;
            };
            if start > end || start >= file_size {
                return ByteRangeOutcome::Unsatisfiable;
            }
            let clamped_end = end.min(file_size - 1);
            ByteRangeOutcome::Single {
                start,
                end: clamped_end,
            }
        }
    }
}

fn parse_ascii_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

/// Streams an MP4 file from disk with full HTTP Range support (200, 206, 416, suffix ranges)
/// and optional `Content-Disposition` for downloads.
pub async fn stream_mp4_file(
    path: &Path,
    method: &Method,
    request_headers: &HeaderMap,
    content_disposition: Option<String>,
) -> Response {
    let mut file = match File::open(path).await {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return (
                StatusCode::NOT_FOUND,
                [(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/json; charset=utf-8"),
                )],
                json!({ "error": "Klip video dosyası diskte bulunamadı." }).to_string(),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/json; charset=utf-8"),
                )],
                json!({ "error": "Klip video dosyası açılamadı." }).to_string(),
            )
                .into_response();
        }
    };

    let metadata = match file.metadata().await {
        Ok(m) => m,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/json; charset=utf-8"),
                )],
                json!({ "error": "Video dosya boyutu okunamadı." }).to_string(),
            )
                .into_response();
        }
    };

    let file_size = metadata.len();
    let is_head = *method == Method::HEAD;

    if let Some(range_val) = request_headers.get(RANGE) {
        let range_outcome = match range_val.to_str() {
            Ok(s) => parse_byte_range(s, file_size),
            Err(_) => ByteRangeOutcome::Unsatisfiable,
        };

        match range_outcome {
            ByteRangeOutcome::Unsatisfiable => {
                let mut builder = Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(ACCEPT_RANGES, "bytes")
                    .header(CONTENT_RANGE, format!("bytes */{file_size}"))
                    .header(CACHE_CONTROL, "no-store");
                if let Some(cd) = content_disposition {
                    builder = builder.header(CONTENT_DISPOSITION, cd);
                }
                return builder
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
            }
            ByteRangeOutcome::Single { start, end } => {
                let len = end - start + 1;
                let body = if is_head {
                    Body::empty()
                } else {
                    if file.seek(SeekFrom::Start(start)).await.is_err() {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    let limited = file.take(len);
                    Body::from_stream(ReaderStream::new(limited))
                };

                let mut builder = Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(CONTENT_TYPE, "video/mp4")
                    .header(ACCEPT_RANGES, "bytes")
                    .header(CONTENT_LENGTH, len.to_string())
                    .header(CONTENT_RANGE, format!("bytes {start}-{end}/{file_size}"))
                    .header(CACHE_CONTROL, "no-store");
                if let Some(cd) = content_disposition {
                    builder = builder.header(CONTENT_DISPOSITION, cd);
                }
                return builder
                    .body(body)
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            ByteRangeOutcome::IgnoreAndSendFull => {
                // Fall through to 200 OK full response.
            }
        }
    }

    let body = if is_head {
        Body::empty()
    } else {
        Body::from_stream(ReaderStream::new(file))
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "video/mp4")
        .header(ACCEPT_RANGES, "bytes")
        .header(CONTENT_LENGTH, file_size.to_string())
        .header(CACHE_CONTROL, "no-store");
    if let Some(cd) = content_disposition {
        builder = builder.header(CONTENT_DISPOSITION, cd);
    }
    builder
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Streams a JPEG image file from disk for `GET` and `HEAD`.
pub async fn stream_jpeg_file(
    path: &Path,
    method: &Method,
    cache_control: &'static str,
) -> Response {
    let file = match File::open(path).await {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return (
                StatusCode::NOT_FOUND,
                [(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/json; charset=utf-8"),
                )],
                json!({ "error": "Görsel dosyası diskte bulunamadı." }).to_string(),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/json; charset=utf-8"),
                )],
                json!({ "error": "Görsel dosyası açılamadı." }).to_string(),
            )
                .into_response();
        }
    };

    let metadata = match file.metadata().await {
        Ok(m) => m,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/json; charset=utf-8"),
                )],
                json!({ "error": "Görsel dosya boyutu okunamadı." }).to_string(),
            )
                .into_response();
        }
    };

    let file_size = metadata.len();
    let body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from_stream(ReaderStream::new(file))
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "image/jpeg")
        .header(CONTENT_LENGTH, file_size.to_string())
        .header(CACHE_CONTROL, cache_control)
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Formats a Unix timestamp (seconds) as `YYYY-MM-DD` in UTC.
pub fn format_utc_date(timestamp_sec: i64) -> String {
    // Civil-from-days algorithm (Howard Hinnant), valid for all reasonable Unix timestamps.
    let days = timestamp_sec.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

/// Builds a Windows-safe download filename:
/// `<channel>-<date>-<title slug>.mp4` (or `...-payli.mp4` when `padded` is true).
/// Turkish characters are transliterated to ASCII.
pub fn build_clip_download_filename(
    clip_id: i64,
    channel: &str,
    timestamp_sec: i64,
    title: &str,
    padded: bool,
) -> String {
    let ch_slug = transliterate_slug(channel, 32);
    let ch = if ch_slug.is_empty() || is_windows_reserved_name(&ch_slug) {
        "kick".to_string()
    } else {
        ch_slug
    };
    let date = format_utc_date(timestamp_sec);
    let title_slug_raw = transliterate_slug(title, 60);
    let title_slug = if title_slug_raw.is_empty() || is_windows_reserved_name(&title_slug_raw) {
        format!("klip-{clip_id}")
    } else {
        title_slug_raw
    };
    if padded {
        format!("{ch}-{date}-{title_slug}-payli.mp4")
    } else {
        format!("{ch}-{date}-{title_slug}.mp4")
    }
}

/// Builds a safe `Content-Disposition: attachment` header for clip or padded-source downloads.
pub fn build_clip_download_disposition(
    clip_id: i64,
    channel: &str,
    timestamp_sec: i64,
    title: &str,
    padded: bool,
) -> String {
    let filename = build_clip_download_filename(clip_id, channel, timestamp_sec, title, padded);
    format!("attachment; filename=\"{filename}\"; filename*=UTF-8''{filename}")
}

fn transliterate_slug(input: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_dash = true;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        let mapped: Option<char> = match ch {
            'ç' | 'Ç' => Some('c'),
            'ğ' | 'Ğ' => Some('g'),
            'ı' | 'İ' => Some('i'),
            'I' => {
                if chars.peek() == Some(&'\u{0307}') {
                    chars.next();
                }
                Some('i')
            }
            'ö' | 'Ö' => Some('o'),
            'ş' | 'Ş' => Some('s'),
            'ü' | 'Ü' => Some('u'),
            c if c.is_ascii_alphanumeric() => Some(c.to_ascii_lowercase()),
            _ => None,
        };

        match mapped {
            Some(c) => {
                out.push(c);
                prev_dash = false;
            }
            None => {
                if !prev_dash {
                    out.push('-');
                    prev_dash = true;
                }
            }
        }
    }

    let trimmed = out.trim_matches('-');
    if trimmed.len() <= max_len {
        return trimmed.to_string();
    }
    trimmed[..max_len].trim_end_matches('-').to_string()
}

/// Legacy title-only helper kept for backwards compatibility with internal unit tests.
pub fn build_content_disposition(clip_id: i64, title: &str) -> String {
    let utf8_stem = sanitize_utf8_stem(title, clip_id);
    let ascii_stem = sanitize_ascii_stem(&utf8_stem, clip_id);

    let utf8_filename = format!("{utf8_stem}.mp4");
    let ascii_filename = format!("{ascii_stem}.mp4");
    let encoded_utf8 = percent_encode_rfc5987(&utf8_filename);

    format!("attachment; filename=\"{ascii_filename}\"; filename*=UTF-8''{encoded_utf8}")
}

fn sanitize_utf8_stem(title: &str, clip_id: i64) -> String {
    let mut cleaned = String::with_capacity(title.len());
    let mut prev_space = false;

    for ch in title.chars() {
        let forbidden = ch.is_control()
            || matches!(
                ch,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | ';'
            );
        if forbidden || ch.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }

    let mut no_dotdot = cleaned;
    while no_dotdot.contains("..") {
        no_dotdot = no_dotdot.replace("..", " ");
    }
    let collapsed = collapse_spaces(&no_dotdot);
    let trimmed = collapsed.trim().trim_matches('.').trim();
    let truncated: String = trimmed.chars().take(80).collect();
    let final_stem = truncated.trim().trim_matches('.').trim();

    if final_stem.is_empty() || is_windows_reserved_name(final_stem) {
        format!("klip-{clip_id}")
    } else {
        final_stem.to_string()
    }
}

fn collapse_spaces(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = false;
    for ch in input.chars() {
        if ch == ' ' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

fn sanitize_ascii_stem(utf8_stem: &str, clip_id: i64) -> String {
    let mut out = String::with_capacity(utf8_stem.len());
    let mut prev_space = false;

    for ch in utf8_stem.chars() {
        let mapped = match ch {
            'ç' => 'c',
            'Ç' => 'C',
            'ğ' => 'g',
            'Ğ' => 'G',
            'ı' => 'i',
            'İ' => 'I',
            'ö' => 'o',
            'Ö' => 'O',
            'ş' => 's',
            'Ş' => 'S',
            'ü' => 'u',
            'Ü' => 'U',
            c if c.is_ascii_alphanumeric() || c == '-' || c == '_' => c,
            _ => ' ',
        };

        if mapped == ' ' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(mapped);
            prev_space = false;
        }
    }

    let final_stem = out.trim().trim_matches('.').trim();
    if final_stem.is_empty() || is_windows_reserved_name(final_stem) {
        format!("klip-{clip_id}")
    } else {
        final_stem.to_string()
    }
}

fn is_windows_reserved_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn percent_encode_rfc5987(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len() * 2);

    for &b in input.as_bytes() {
        let is_attr_char = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            );
        if is_attr_char {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_bounded_open_and_suffix_ranges() {
        assert_eq!(
            parse_byte_range("bytes=0-9", 100),
            ByteRangeOutcome::Single { start: 0, end: 9 }
        );
        assert_eq!(
            parse_byte_range("bytes=90-500", 100),
            ByteRangeOutcome::Single { start: 90, end: 99 }
        );
        assert_eq!(
            parse_byte_range("bytes=50-", 100),
            ByteRangeOutcome::Single { start: 50, end: 99 }
        );
        assert_eq!(
            parse_byte_range("bytes=-10", 100),
            ByteRangeOutcome::Single { start: 90, end: 99 }
        );
        assert_eq!(
            parse_byte_range("bytes=-500", 100),
            ByteRangeOutcome::Single { start: 0, end: 99 }
        );
    }

    #[test]
    fn rejects_invalid_and_unsatisfiable_ranges() {
        assert_eq!(
            parse_byte_range("bytes=100-110", 100),
            ByteRangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=20-10", 100),
            ByteRangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=-0", 100),
            ByteRangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=-", 100),
            ByteRangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("items=0-5", 100),
            ByteRangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=0-0", 0),
            ByteRangeOutcome::Unsatisfiable
        );
    }

    #[test]
    fn content_disposition_supports_turkish_and_strips_dangerous_chars() {
        let cd = build_content_disposition(7, "Çok komik anlar / ../test\r\n\"şaşırdı\"!");
        assert!(cd.starts_with("attachment; filename=\"Cok komik anlar test sasirdi.mp4\""));
        assert!(cd.contains("filename*=UTF-8''"));
        assert!(!cd.contains(".."));
        assert!(!cd.contains('\r'));
        assert!(!cd.contains('\n'));
        assert!(!cd.contains('/'));
        assert!(!cd.contains('\\'));
        // UTF-8 encoding of 'Ç' (C3 87) and 'ş' (C5 9F) must appear in filename*
        assert!(cd.contains("%C3%87ok"));
        assert!(cd.contains("%C5%9Fa%C5%9F%C4%B1rd%C4%B1"));
    }

    #[test]
    fn clip_download_filename_transliterates_turkish_and_is_windows_safe() {
        // 1730000000 == 2024-10-27T03:33:20Z
        let name = build_clip_download_filename(
            7,
            "larkcia",
            1_730_000_000,
            "Çok komik \"anlar\" / ../test\r\nŞAŞIRDI İĞÜÖÇ!",
            false,
        );
        assert_eq!(
            name,
            "larkcia-2024-10-27-cok-komik-anlar-test-sasirdi-iguoc.mp4"
        );
        assert!(!name.contains(".."));
        assert!(!name.contains('/'));
        assert!(!name.contains('\\'));

        let padded =
            build_clip_download_filename(7, "larkcia", 1_730_000_000, "Siyah Giyme İşi", true);
        assert_eq!(padded, "larkcia-2024-10-27-siyah-giyme-isi-payli.mp4");

        let reserved = build_clip_download_filename(42, "larkcia", 1_730_000_000, "CON", false);
        assert_eq!(reserved, "larkcia-2024-10-27-klip-42.mp4");

        let empty = build_clip_download_filename(9, "larkcia", 1_730_000_000, "///...", true);
        assert_eq!(empty, "larkcia-2024-10-27-klip-9-payli.mp4");
    }

    #[test]
    fn content_disposition_falls_back_for_reserved_or_empty_titles() {
        let cd = build_content_disposition(42, "CON");
        assert_eq!(
            cd,
            "attachment; filename=\"klip-42.mp4\"; filename*=UTF-8''klip-42.mp4"
        );
        let cd2 = build_content_disposition(9, "///...");
        assert_eq!(
            cd2,
            "attachment; filename=\"klip-9.mp4\"; filename*=UTF-8''klip-9.mp4"
        );
    }
}
