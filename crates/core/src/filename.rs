//! File names for downloaded clips.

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

pub fn transliterate_slug(input: &str, max_len: usize) -> String {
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

pub fn is_windows_reserved_name(stem: &str) -> bool {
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
