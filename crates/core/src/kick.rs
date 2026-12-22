use std::ffi::OsString;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::Deserialize;
use tracing::warn;

use crate::db::ScannedEntry;
use crate::error::{CoreError, Result};
use crate::process::{
    run_command_capture, run_command_streaming, ToolPaths, DEFAULT_STDERR_TAIL_BYTES,
};
use crate::settings::{validate_channel_slug, validate_uuid};

pub type DownloadProgressFn = Box<dyn FnMut(f64) + Send>;

#[async_trait]
pub trait KickClient: Send + Sync {
    async fn list_recordings(&self, channel: &str) -> Result<Vec<ScannedEntry>>;

    async fn download_recording(
        &self,
        channel: &str,
        kick_id: &str,
        dest_tmp_path: &Path,
        on_progress: DownloadProgressFn,
    ) -> Result<()>;
}

pub fn build_channel_videos_url(channel: &str) -> Result<String> {
    validate_channel_slug(channel)?;
    Ok(format!("https://kick.com/{channel}/videos"))
}

pub fn build_recording_url(channel: &str, kick_id: &str) -> Result<String> {
    validate_channel_slug(channel)?;
    validate_uuid(kick_id)?;
    Ok(format!("https://kick.com/{channel}/videos/{kick_id}"))
}

#[derive(Debug, Clone)]
pub struct YtDlpKickClient {
    yt_dlp_path: PathBuf,
}

impl YtDlpKickClient {
    pub fn new(tools: &ToolPaths) -> Self {
        Self {
            yt_dlp_path: tools.yt_dlp.clone(),
        }
    }
}

#[async_trait]
impl KickClient for YtDlpKickClient {
    async fn list_recordings(&self, channel: &str) -> Result<Vec<ScannedEntry>> {
        let url = build_channel_videos_url(channel)?;
        let args: Vec<OsString> = vec![
            "--ignore-config".into(),
            "--no-update".into(),
            "--flat-playlist".into(),
            "-J".into(),
            "--".into(),
            url.into(),
        ];

        let out = run_command_capture(&self.yt_dlp_path, &args, DEFAULT_STDERR_TAIL_BYTES).await?;
        parse_yt_dlp_list_output(out.status_code, &out.stdout, &out.stderr_tail)
    }

    async fn download_recording(
        &self,
        channel: &str,
        kick_id: &str,
        dest_tmp_path: &Path,
        mut on_progress: DownloadProgressFn,
    ) -> Result<()> {
        let url = build_recording_url(channel, kick_id)?;
        if let Some(parent) = dest_tmp_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let args: Vec<OsString> = vec![
            "--ignore-config".into(),
            "--no-update".into(),
            "--newline".into(),
            "--continue".into(),
            "-f".into(),
            "bestvideo[height<=1080]+bestaudio/best[height<=1080]/best".into(),
            "--merge-output-format".into(),
            "mp4".into(),
            "--remux-video".into(),
            "mp4".into(),
            "-o".into(),
            dest_tmp_path.as_os_str().to_os_string(),
            "--".into(),
            url.into(),
        ];

        let out = run_command_streaming(
            &self.yt_dlp_path,
            &args,
            DEFAULT_STDERR_TAIL_BYTES,
            |line| {
                if let Some(pct) = parse_yt_dlp_progress_percent(line) {
                    on_progress(pct);
                }
            },
        )
        .await?;

        if !out.success {
            return Err(classify_download_error(out.status_code, &out.stderr_tail));
        }

        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct FlatPlaylistResponse {
    entries: Option<Vec<FlatPlaylistEntry>>,
}

#[derive(Debug, Deserialize)]
struct FlatPlaylistEntry {
    id: Option<String>,
    title: Option<String>,
    duration: Option<f64>,
    is_live: Option<bool>,
    timestamp: Option<i64>,
    availability: Option<String>,
}

/// Parses `yt-dlp --flat-playlist -J` output, detecting outdated yt-dlp versions explicitly.
pub fn parse_yt_dlp_list_output(
    status_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<Vec<ScannedEntry>> {
    let trimmed_stdout = stdout.trim();
    let lower_stderr = stderr.to_ascii_lowercase();

    // Detect yt-dlp lacking kick:videos extractor: exits 1 with `[kick:live] ...: The channel is not currently live` and prints `null`.
    if lower_stderr.contains("[kick:live]")
        || lower_stderr.contains("the channel is not currently live")
    {
        return Err(CoreError::OutdatedYtDlp);
    }

    if trimmed_stdout == "null" {
        return Err(CoreError::OutdatedYtDlp);
    }

    if status_code != Some(0) {
        return Err(CoreError::ExternalCommand {
            tool: "yt-dlp".to_string(),
            code: status_code,
            stderr: stderr.trim().to_string(),
        });
    }

    let parsed: FlatPlaylistResponse = serde_json::from_str(trimmed_stdout)?;
    let Some(raw_entries) = parsed.entries else {
        return Err(CoreError::ExternalCommand {
            tool: "yt-dlp".to_string(),
            code: status_code,
            stderr: "yt-dlp yanıtında 'entries' alanı bulunamadı.".to_string(),
        });
    };

    let mut entries = Vec::with_capacity(raw_entries.len());
    for raw in raw_entries {
        let Some(kick_id) = raw.id else {
            warn!("Kick kayıt girdisinde id alanı eksik, atlanıyor");
            continue;
        };
        if validate_uuid(&kick_id).is_err() {
            warn!(kick_id = %kick_id, "Geçersiz Kick kayıt UUID'si, atlanıyor");
            continue;
        }

        let title = raw
            .title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "İsimsiz yayın".to_string());

        let availability = raw
            .availability
            .map(|a| a.trim().to_ascii_lowercase())
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| "public".to_string());

        entries.push(ScannedEntry {
            kick_id,
            title,
            duration_sec: raw.duration.filter(|d| d.is_finite() && *d >= 0.0),
            published_at: raw.timestamp,
            availability,
            is_live: raw.is_live.unwrap_or(false),
        });
    }

    Ok(entries)
}

pub fn classify_download_error(status_code: Option<i32>, stderr: &str) -> CoreError {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("subscriber")
        || lower.contains("sub-only")
        || lower.contains("members-only")
        || lower.contains("subscribers only")
    {
        return CoreError::SubscriberOnly;
    }

    if lower.contains("no space left on device")
        || lower.contains("not enough space on the disk")
        || lower.contains("disk full")
    {
        return CoreError::InsufficientDiskSpace {
            required_mb: 0,
            available_mb: 0,
        };
    }

    CoreError::ExternalCommand {
        tool: "yt-dlp".to_string(),
        code: status_code,
        stderr: stderr.trim().to_string(),
    }
}

fn parse_yt_dlp_progress_percent(line: &str) -> Option<f64> {
    if !line.starts_with("[download]") {
        return None;
    }
    let pct_idx = line.find('%')?;
    let before = &line[..pct_idx];
    let token = before.split_whitespace().last()?;
    let val: f64 = token.parse().ok()?;
    if val.is_finite() {
        Some(val.clamp(0.0, 100.0))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_outdated_yt_dlp_error() {
        let err = parse_yt_dlp_list_output(
            Some(1),
            "null\n",
            "ERROR: [kick:live] larkcia: The channel is not currently live",
        )
        .unwrap_err();
        assert!(matches!(err, CoreError::OutdatedYtDlp));
        assert!(err.to_string().contains("yt-dlp"));
        assert!(err.to_string().contains("güncelleyin"));
    }

    #[test]
    fn null_stdout_is_never_empty_list() {
        let err = parse_yt_dlp_list_output(Some(0), "null", "").unwrap_err();
        assert!(matches!(err, CoreError::OutdatedYtDlp));
    }

    #[test]
    fn parses_valid_flat_playlist_entries() {
        let json = r#"{
            "entries": [
                {
                    "id": "123e4567-e89b-12d3-a456-426614174000",
                    "url": "https://evil.example/ignored",
                    "title": "Gece Sohbeti",
                    "duration": 5400,
                    "is_live": false,
                    "timestamp": 1734000000,
                    "availability": "public"
                },
                {
                    "id": "223e4567-e89b-12d3-a456-426614174000",
                    "title": "Canlı Yayın",
                    "is_live": true,
                    "availability": "public"
                }
            ]
        }"#;

        let entries = parse_yt_dlp_list_output(Some(0), json, "").expect("parse");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kick_id, "123e4567-e89b-12d3-a456-426614174000");
        assert_eq!(entries[0].duration_sec, Some(5400.0));
        assert!(!entries[0].is_live);
        assert_eq!(entries[0].availability, "public");

        assert!(entries[1].is_live);
        assert_eq!(entries[1].duration_sec, None);
    }

    #[test]
    fn builds_validated_recording_url() {
        let url = build_recording_url("larkcia", "123e4567-e89b-12d3-a456-426614174000")
            .expect("valid url");
        assert_eq!(
            url,
            "https://kick.com/larkcia/videos/123e4567-e89b-12d3-a456-426614174000"
        );
        assert!(build_recording_url("../bad", "123e4567-e89b-12d3-a456-426614174000").is_err());
        assert!(build_recording_url("larkcia", "not-a-uuid").is_err());
    }

    #[test]
    fn classifies_subscriber_only_error() {
        let err = classify_download_error(Some(1), "ERROR: Video is for subscribers only");
        assert!(matches!(err, CoreError::SubscriberOnly));
    }

    #[test]
    fn parses_download_progress_line() {
        assert_eq!(
            parse_yt_dlp_progress_percent("[download]  42.5% of 1.20GiB at 5.0MiB/s"),
            Some(42.5)
        );
        assert_eq!(
            parse_yt_dlp_progress_percent("[Merger] Merging formats"),
            None
        );
    }
}
