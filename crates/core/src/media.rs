use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use tracing::warn;

use crate::error::{CoreError, Result};
use crate::models::ClipLayout;
use crate::process::{run_command_capture, ToolPaths, DEFAULT_STDERR_TAIL_BYTES};
use crate::settings::CameraRect;

pub const MAX_ANALYSIS_PART_BYTES: u64 = 14 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct MediaInfo {
    pub duration_sec: f64,
    pub width: u32,
    pub height: u32,
    pub has_audio: bool,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub pix_fmt: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FfmpegMedia {
    ffmpeg_path: PathBuf,
    ffprobe_path: PathBuf,
}

impl FfmpegMedia {
    pub fn new(tools: &ToolPaths) -> Self {
        Self {
            ffmpeg_path: tools.ffmpeg.clone(),
            ffprobe_path: tools.ffprobe.clone(),
        }
    }

    pub async fn probe(&self, input: &Path) -> Result<MediaInfo> {
        let args: Vec<OsString> = vec![
            "-v".into(),
            "error".into(),
            "-print_format".into(),
            "json".into(),
            "-show_format".into(),
            "-show_streams".into(),
            "-i".into(),
            input.as_os_str().to_os_string(),
        ];

        let out = run_command_capture(&self.ffprobe_path, &args, DEFAULT_STDERR_TAIL_BYTES).await?;
        if !out.success {
            return Err(CoreError::ExternalCommand {
                tool: "ffprobe".to_string(),
                code: out.status_code,
                stderr: out.stderr_tail.trim().to_string(),
            });
        }

        parse_ffprobe_json(&out.stdout)
    }

    /// Creates a 360p H.264 proxy for Gemini analysis using temp-file + atomic rename.
    pub async fn create_360p_proxy(
        &self,
        source: &Path,
        final_dest: &Path,
        has_audio: bool,
    ) -> Result<()> {
        if let Some(parent) = final_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp_dest = temp_sibling_mp4(final_dest);

        let mut args: Vec<OsString> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-i".into(),
            source.as_os_str().to_os_string(),
            "-vf".into(),
            "scale=-2:360".into(),
            "-c:v".into(),
            "libx264".into(),
            "-preset".into(),
            "veryfast".into(),
            "-crf".into(),
            "30".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-g".into(),
            "30".into(),
        ];

        if has_audio {
            args.extend([
                OsString::from("-c:a"),
                OsString::from("aac"),
                OsString::from("-b:a"),
                OsString::from("64k"),
                OsString::from("-ac"),
                OsString::from("1"),
            ]);
        } else {
            args.push("-an".into());
        }

        args.extend([
            OsString::from("-movflags"),
            OsString::from("+faststart"),
            OsString::from("-f"),
            OsString::from("mp4"),
            tmp_dest.as_os_str().to_os_string(),
        ]);

        let out = run_command_capture(&self.ffmpeg_path, &args, DEFAULT_STDERR_TAIL_BYTES).await?;
        if !out.success {
            let _ = tokio::fs::remove_file(&tmp_dest).await;
            return Err(classify_ffmpeg_error(out.status_code, &out.stderr_tail));
        }

        tokio::fs::rename(&tmp_dest, final_dest).await?;
        Ok(())
    }

    /// Slices a chunk from the 360p proxy using temp-file + atomic rename.
    pub async fn slice_chunk(
        &self,
        proxy: &Path,
        final_dest: &Path,
        start_sec: f64,
        duration_sec: f64,
    ) -> Result<()> {
        if let Some(parent) = final_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp_dest = temp_sibling_mp4(final_dest);

        let args: Vec<OsString> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-ss".into(),
            format!("{start_sec:.3}").into(),
            "-i".into(),
            proxy.as_os_str().to_os_string(),
            "-t".into(),
            format!("{duration_sec:.3}").into(),
            "-c".into(),
            "copy".into(),
            "-avoid_negative_ts".into(),
            "make_zero".into(),
            "-f".into(),
            "mp4".into(),
            tmp_dest.as_os_str().to_os_string(),
        ];

        let out = run_command_capture(&self.ffmpeg_path, &args, DEFAULT_STDERR_TAIL_BYTES).await?;
        if !out.success {
            let _ = tokio::fs::remove_file(&tmp_dest).await;
            return Err(classify_ffmpeg_error(out.status_code, &out.stderr_tail));
        }

        tokio::fs::rename(&tmp_dest, final_dest).await?;
        Ok(())
    }

    /// Encodes a 20-minute (or shorter) analysis part directly from the source video
    /// (no full proxy) using accurate seek & re-encode so t=0 matches `start_sec`.
    /// Enforces the 14 MB limit by retrying with higher CRF and 270p, then erroring.
    #[allow(clippy::too_many_arguments)]
    pub async fn encode_analysis_part(
        &self,
        source: &Path,
        info: &MediaInfo,
        tmp_dest: &Path,
        final_dest: &Path,
        start_sec: f64,
        duration_sec: f64,
    ) -> Result<()> {
        self.encode_analysis_part_with_limit(
            source,
            info,
            tmp_dest,
            final_dest,
            start_sec,
            duration_sec,
            MAX_ANALYSIS_PART_BYTES,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn encode_analysis_part_with_limit(
        &self,
        source: &Path,
        info: &MediaInfo,
        tmp_dest: &Path,
        final_dest: &Path,
        start_sec: f64,
        duration_sec: f64,
        max_bytes: u64,
    ) -> Result<()> {
        if let Some(parent) = final_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if let Some(parent) = tmp_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // Pass 1: 1 fps (capped at 360p if source is taller), libx264 veryfast crf 32 -g 5, aac 24k 16 kHz mono, +faststart.
        let vf_pass1 = if info.height > 360 {
            "fps=1,scale=-2:360"
        } else {
            "fps=1"
        };
        self.run_analysis_part_ffmpeg(
            source,
            info.has_audio,
            tmp_dest,
            start_sec,
            duration_sec,
            vf_pass1,
            32,
        )
        .await?;

        let size_pass1 = tokio::fs::metadata(tmp_dest).await?.len();
        if size_pass1 > max_bytes {
            warn!(
                size_bytes = size_pass1,
                max_bytes,
                "Analiz parçası boyut sınırını aştı, 270p ve daha yüksek CRF ile yeniden kodlanıyor"
            );
            let vf_pass2 = if info.height > 270 {
                "fps=1,scale=-2:270"
            } else {
                "fps=1"
            };
            self.run_analysis_part_ffmpeg(
                source,
                info.has_audio,
                tmp_dest,
                start_sec,
                duration_sec,
                vf_pass2,
                38,
            )
            .await?;

            let size_pass2 = tokio::fs::metadata(tmp_dest).await?.len();
            if size_pass2 > max_bytes {
                let _ = tokio::fs::remove_file(tmp_dest).await;
                let size_mb = (size_pass2 as f64) / (1024.0 * 1024.0);
                let max_mb = (max_bytes as f64) / (1024.0 * 1024.0);
                return Err(CoreError::Internal(format!(
                    "Analiz parçası {max_mb:.1} MB sınırını aşıyor ({size_mb:.1} MB)."
                )));
            }
        }

        tokio::fs::rename(tmp_dest, final_dest).await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_analysis_part_ffmpeg(
        &self,
        source: &Path,
        has_audio: bool,
        tmp_dest: &Path,
        start_sec: f64,
        duration_sec: f64,
        video_filter: &str,
        crf: u32,
    ) -> Result<()> {
        let mut args: Vec<OsString> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-ss".into(),
            format!("{start_sec:.3}").into(),
            "-i".into(),
            source.as_os_str().to_os_string(),
            "-t".into(),
            format!("{duration_sec:.3}").into(),
            "-vf".into(),
            video_filter.into(),
            "-c:v".into(),
            "libx264".into(),
            "-preset".into(),
            "veryfast".into(),
            "-crf".into(),
            crf.to_string().into(),
            "-g".into(),
            "5".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
        ];

        if has_audio {
            args.extend([
                OsString::from("-c:a"),
                OsString::from("aac"),
                OsString::from("-b:a"),
                OsString::from("24k"),
                OsString::from("-ar"),
                OsString::from("16000"),
                OsString::from("-ac"),
                OsString::from("1"),
            ]);
        } else {
            args.push("-an".into());
        }

        args.extend([
            OsString::from("-movflags"),
            OsString::from("+faststart"),
            OsString::from("-f"),
            OsString::from("mp4"),
            tmp_dest.as_os_str().to_os_string(),
        ]);

        let out = run_command_capture(&self.ffmpeg_path, &args, DEFAULT_STDERR_TAIL_BYTES).await?;
        if !out.success {
            let _ = tokio::fs::remove_file(tmp_dest).await;
            return Err(classify_ffmpeg_error(out.status_code, &out.stderr_tail));
        }

        Ok(())
    }

    /// Cuts a 1080x1920 H.264/AAC MP4 clip into `tmp_dest` and renames it to `final_dest` on success.
    #[allow(clippy::too_many_arguments)]
    pub async fn cut_clip(
        &self,
        source: &Path,
        info: &MediaInfo,
        tmp_dest: &Path,
        final_dest: &Path,
        start_sec: f64,
        end_sec: f64,
        layout: ClipLayout,
        camera_rect: CameraRect,
    ) -> Result<()> {
        camera_rect.validate()?;
        if let Some(parent) = final_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if let Some(parent) = tmp_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let duration = (end_sec - start_sec).max(0.1);
        let filter_complex = build_filter_complex(layout, info.width, info.height, camera_rect);

        let mut args: Vec<OsString> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-ss".into(),
            format!("{start_sec:.3}").into(),
            "-i".into(),
            source.as_os_str().to_os_string(),
            "-t".into(),
            format!("{duration:.3}").into(),
            "-filter_complex".into(),
            filter_complex.into(),
            "-map".into(),
            "[vout]".into(),
        ];

        if info.has_audio {
            args.extend([
                OsString::from("-map"),
                OsString::from("0:a:0"),
                OsString::from("-c:a"),
                OsString::from("aac"),
                OsString::from("-b:a"),
                OsString::from("128k"),
            ]);
        } else {
            args.push("-an".into());
        }

        args.extend([
            OsString::from("-c:v"),
            OsString::from("libx264"),
            OsString::from("-preset"),
            OsString::from("fast"),
            OsString::from("-crf"),
            OsString::from("20"),
            OsString::from("-pix_fmt"),
            OsString::from("yuv420p"),
            OsString::from("-movflags"),
            OsString::from("+faststart"),
            OsString::from("-f"),
            OsString::from("mp4"),
            tmp_dest.as_os_str().to_os_string(),
        ]);

        let out = run_command_capture(&self.ffmpeg_path, &args, DEFAULT_STDERR_TAIL_BYTES).await?;
        if !out.success {
            let _ = tokio::fs::remove_file(tmp_dest).await;
            return Err(classify_ffmpeg_error(out.status_code, &out.stderr_tail));
        }

        tokio::fs::rename(tmp_dest, final_dest).await?;
        Ok(())
    }
}

pub fn build_filter_complex(
    layout: ClipLayout,
    src_width: u32,
    src_height: u32,
    camera_rect: CameraRect,
) -> String {
    match layout {
        ClipLayout::Blur => {
            "[0:v]split=2[bg][fg];\
             [bg]scale=1080:1920:force_original_aspect_ratio=increase,crop=1080:1920,boxblur=20:5[bg_blur];\
             [fg]scale=1080:1920:force_original_aspect_ratio=decrease[fg_scaled];\
             [bg_blur][fg_scaled]overlay=(W-w)/2:(H-h)/2,setsar=1,format=yuv420p[vout]"
                .to_string()
        }
        ClipLayout::Split => {
            let w_total = src_width.max(4);
            let h_total = src_height.max(4);
            let cx = ((camera_rect.x * f64::from(w_total)).round() as u32)
                .min(w_total.saturating_sub(2));
            let cy = ((camera_rect.y * f64::from(h_total)).round() as u32)
                .min(h_total.saturating_sub(2));
            let cw = ((camera_rect.w * f64::from(w_total)).round() as u32)
                .clamp(2, w_total - cx);
            let ch = ((camera_rect.h * f64::from(h_total)).round() as u32)
                .clamp(2, h_total - cy);

            format!(
                "[0:v]split=2[cam_in][main_in];\
                 [cam_in]crop={cw}:{ch}:{cx}:{cy},scale=1080:960:force_original_aspect_ratio=increase,crop=1080:960,setsar=1[top];\
                 [main_in]scale=1080:960:force_original_aspect_ratio=increase,crop=1080:960,setsar=1[bottom];\
                 [top][bottom]vstack=inputs=2,format=yuv420p[vout]"
            )
        }
    }
}

fn temp_sibling_mp4(dest: &Path) -> PathBuf {
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".to_string());
    dest.with_file_name(format!("{stem}.tmp.mp4"))
}

fn classify_ffmpeg_error(status_code: Option<i32>, stderr: &str) -> CoreError {
    let lower = stderr.to_ascii_lowercase();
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
        tool: "ffmpeg".to_string(),
        code: status_code,
        stderr: stderr.trim().to_string(),
    }
}

#[derive(Debug, Deserialize)]
struct FfprobeOutput {
    format: Option<FfprobeFormat>,
    streams: Option<Vec<FfprobeStream>>,
}

#[derive(Debug, Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    pix_fmt: Option<String>,
    duration: Option<String>,
}

fn parse_ffprobe_json(raw: &str) -> Result<MediaInfo> {
    let parsed: FfprobeOutput = serde_json::from_str(raw)?;
    let streams = parsed.streams.unwrap_or_default();

    let video = streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("video"))
        .ok_or_else(|| {
            CoreError::Internal("Medya dosyasında video akışı bulunamadı.".to_string())
        })?;

    let audio = streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("audio"));

    let duration_sec = parsed
        .format
        .as_ref()
        .and_then(|f| f.duration.as_deref())
        .and_then(|d| d.parse::<f64>().ok())
        .or_else(|| {
            video
                .duration
                .as_deref()
                .and_then(|d| d.parse::<f64>().ok())
        })
        .filter(|d| d.is_finite() && *d > 0.0)
        .ok_or_else(|| CoreError::Internal("Medya dosyasının süresi okunamadı.".to_string()))?;

    let width = video.width.unwrap_or(0);
    let height = video.height.unwrap_or(0);
    if width == 0 || height == 0 {
        return Err(CoreError::Internal(
            "Video çözünürlüğü okunamadı.".to_string(),
        ));
    }

    Ok(MediaInfo {
        duration_sec,
        width,
        height,
        has_audio: audio.is_some(),
        video_codec: video.codec_name.clone(),
        audio_codec: audio.and_then(|a| a.codec_name.clone()),
        pix_fmt: video.pix_fmt.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_filter_stays_within_frame_bounds() {
        let fc = build_filter_complex(
            ClipLayout::Split,
            1920,
            1080,
            CameraRect {
                x: 0.75,
                y: 0.0,
                w: 0.25,
                h: 0.5,
            },
        );
        assert!(fc.contains("crop=480:540:1440:0"));
        assert!(fc.contains("vstack=inputs=2,format=yuv420p[vout]"));
    }

    #[test]
    fn blur_filter_outputs_1080x1920_yuv420p() {
        let fc = build_filter_complex(ClipLayout::Blur, 1280, 720, CameraRect::default());
        assert!(fc.contains("1080:1920"));
        assert!(fc.contains("boxblur="));
        assert!(fc.contains("format=yuv420p[vout]"));
    }
}
