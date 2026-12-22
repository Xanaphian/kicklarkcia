use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use tracing::warn;

use crate::error::{CoreError, Result};
use crate::models::ClipLayout;
use crate::process::{
    run_command_capture, run_command_streaming, ToolPaths, DEFAULT_STDERR_TAIL_BYTES,
};
use crate::settings::{validate_focus_x, CameraRect};
use crate::title::write_title_png;

pub const MAX_ANALYSIS_PART_BYTES: u64 = 14 * 1024 * 1024;
pub const FILMSTRIP_FRAMES: usize = 24;
pub const FILMSTRIP_TILE_WIDTH: u32 = 160;
pub const FILMSTRIP_TILE_HEIGHT: u32 = 90;
pub const THUMB_WIDTH: u32 = 640;

const KEYFRAME_SEEK_NUDGE_SEC: f64 = 0.1;
const COPY_LENGTH_TOLERANCE_SEC: f64 = 0.35;
const COPY_START_TOLERANCE_SEC: f64 = 0.1;

static MEDIA_TMP_NONCE: AtomicU64 = AtomicU64::new(1);

pub type EncodeProgressFn = Box<dyn FnMut(f64) + Send>;

#[derive(Debug, Clone, PartialEq)]
pub struct MediaInfo {
    /// First timestamp; above zero for downloads that start late.
    pub start_sec: f64,
    pub duration_sec: f64,
    pub width: u32,
    pub height: u32,
    pub has_audio: bool,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub pix_fmt: Option<String>,
    pub fps: Option<f64>,
}

impl MediaInfo {
    /// Last timestamp of the file.
    pub fn end_sec(&self) -> f64 {
        self.start_sec + self.duration_sec
    }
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

    /// Finds the timestamp of the last video keyframe at or before `target_sec` using
    /// `ffprobe -skip_frame nokey` limited with `-read_intervals`.
    pub async fn find_last_keyframe_at_or_before(
        &self,
        input: &Path,
        target_sec: f64,
    ) -> Result<Option<f64>> {
        let clamped_target = target_sec.max(0.0);
        let win_start = (clamped_target - 15.0).max(0.0);
        let win_end = clamped_target + 0.1;

        let interval = if win_start > 0.0 {
            format!("{win_start:.3}%{win_end:.3}")
        } else {
            format!("%{win_end:.3}")
        };

        let mut keyframes = self.probe_keyframes_in_interval(input, &interval).await?;
        let mut best = keyframes
            .iter()
            .copied()
            .filter(|&ts| ts <= clamped_target + 0.005)
            .fold(None::<f64>, |acc, ts| {
                Some(acc.map_or(ts, |prev| prev.max(ts)))
            });

        if best.is_none() && win_start > 0.0 {
            let fallback_interval = format!("%{win_end:.3}");
            keyframes = self
                .probe_keyframes_in_interval(input, &fallback_interval)
                .await?;
            best = keyframes
                .iter()
                .copied()
                .filter(|&ts| ts <= clamped_target + 0.005)
                .fold(None::<f64>, |acc, ts| {
                    Some(acc.map_or(ts, |prev| prev.max(ts)))
                });
        }

        Ok(best.map(|ts| ts.max(0.0)))
    }

    async fn probe_keyframes_in_interval(
        &self,
        input: &Path,
        read_interval: &str,
    ) -> Result<Vec<f64>> {
        let args: Vec<OsString> = vec![
            "-v".into(),
            "error".into(),
            "-select_streams".into(),
            "v:0".into(),
            "-skip_frame".into(),
            "nokey".into(),
            "-read_intervals".into(),
            read_interval.into(),
            "-show_entries".into(),
            "frame=best_effort_timestamp_time,pts_time,pkt_dts_time".into(),
            "-print_format".into(),
            "json".into(),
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

        parse_ffprobe_keyframe_times(&out.stdout)
    }

    /// Probes the first decoded video frame of `input` and returns whether it is a keyframe.
    pub async fn first_frame_is_keyframe(&self, input: &Path) -> Result<bool> {
        let args: Vec<OsString> = vec![
            "-v".into(),
            "error".into(),
            "-select_streams".into(),
            "v:0".into(),
            "-read_intervals".into(),
            "%+#1".into(),
            "-show_entries".into(),
            "frame=key_frame,flags".into(),
            "-print_format".into(),
            "json".into(),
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

        let parsed: FfprobeFramesOutput = serde_json::from_str(&out.stdout)?;
        let Some(first) = parsed.frames.unwrap_or_default().into_iter().next() else {
            return Ok(false);
        };
        Ok(first.key_frame == Some(1)
            || first
                .flags
                .as_deref()
                .is_some_and(|f| f.contains('K') || f.contains('k')))
    }

    /// Lossless cut, also used for the stored sections: stream copy starting at the last video
    /// keyframe at or before `rel_start` (keeping `rel_end`). Falls back to a `wide` encode
    /// if the source is taller than 1080p, not h264/aac, or stream copy fails.
    /// Returns the actual relative start timestamp (seconds in `source`) of the produced clip.
    #[allow(clippy::too_many_arguments)]
    pub async fn cut_wide_auto(
        &self,
        source: &Path,
        info: &MediaInfo,
        tmp_dest: &Path,
        final_dest: &Path,
        rel_start: f64,
        rel_end: f64,
    ) -> Result<f64> {
        if let Some(parent) = final_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if let Some(parent) = tmp_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let is_h264 = info.video_codec.as_deref() == Some("h264");
        let is_aac_or_silent = !info.has_audio || info.audio_codec.as_deref() == Some("aac");
        let can_copy = info.height <= 1080 && is_h264 && is_aac_or_silent;

        if can_copy {
            let kf_res = self
                .find_last_keyframe_at_or_before(source, rel_start)
                .await;
            let snapped_start = match kf_res {
                Ok(Some(kf)) => kf.clamp(0.0, rel_start.max(0.0)),
                Ok(None) if rel_start < KEYFRAME_SEEK_NUDGE_SEC => 0.0,
                // The keyframe lies in a part of the source that players do not show.
                Ok(None) => {
                    return self
                        .cut_wide_encode_fallback(
                            source, info, tmp_dest, final_dest, rel_start, rel_end,
                        )
                        .await;
                }
                Err(err) => {
                    warn!(error = %err, "Anahtar kare bulunamadı, yeniden kodlamaya geçiliyor");
                    return self
                        .cut_wide_encode_fallback(
                            source, info, tmp_dest, final_dest, rel_start, rel_end,
                        )
                        .await;
                }
            };

            // Seeking just past the keyframe makes ffmpeg start on that keyframe; seeking exactly
            // to it can land one keyframe earlier. Timestamps are then shifted to zero instead of
            // hiding the lead-in behind an MP4 edit list: picture and sound have lead-ins of
            // different length, so programs that ignore edit lists play them out of sync.
            let len = (rel_end - snapped_start).max(0.2);
            let args: Vec<OsString> = vec![
                "-y".into(),
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                // Downloads can start later than 0; without this `-ss` counts from their start.
                "-seek_timestamp".into(),
                "1".into(),
                "-ss".into(),
                format!("{:.6}", snapped_start + KEYFRAME_SEEK_NUDGE_SEC).into(),
                "-i".into(),
                source.as_os_str().to_os_string(),
                "-t".into(),
                format!("{:.6}", len - KEYFRAME_SEEK_NUDGE_SEC).into(),
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "0:a:0?".into(),
                "-c".into(),
                "copy".into(),
                "-avoid_negative_ts".into(),
                "make_zero".into(),
                "-use_editlist".into(),
                "0".into(),
                "-movflags".into(),
                "+faststart".into(),
                "-f".into(),
                "mp4".into(),
                tmp_dest.as_os_str().to_os_string(),
            ];

            match run_command_capture(&self.ffmpeg_path, &args, DEFAULT_STDERR_TAIL_BYTES).await {
                Ok(out) if out.success => {
                    let valid = self
                        .copy_is_in_sync(tmp_dest, info.has_audio, len)
                        .await
                        .unwrap_or(false);
                    if valid {
                        tokio::fs::rename(tmp_dest, final_dest).await?;
                        return Ok(snapped_start);
                    }
                    warn!("Akış kopyası geçersiz çıktı üretti, yeniden kodlamaya geçiliyor");
                }
                Ok(out) => {
                    warn!(
                        stderr = %out.stderr_tail.trim(),
                        "Akış kopyası başarısız oldu, yeniden kodlamaya geçiliyor"
                    );
                }
                Err(err) => {
                    warn!(error = %err, "Akış kopyası hatası, yeniden kodlamaya geçiliyor");
                }
            }
            let _ = tokio::fs::remove_file(tmp_dest).await;
        }

        self.cut_wide_encode_fallback(source, info, tmp_dest, final_dest, rel_start, rel_end)
            .await
    }

    /// Checks a stream copy: expected length, and picture and sound both starting at zero.
    async fn copy_is_in_sync(&self, file: &Path, has_audio: bool, len: f64) -> Result<bool> {
        if (self.probe(file).await?.duration_sec - len).abs() > COPY_LENGTH_TOLERANCE_SEC {
            return Ok(false);
        }
        let streams: &[&str] = if has_audio { &["v:0", "a:0"] } else { &["v:0"] };
        for stream in streams {
            match self.first_stored_packet_sec(file, stream).await? {
                Some(t) if t.abs() <= COPY_START_TOLERANCE_SEC => {}
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Timestamp of the first packet stored for `stream`, including packets an edit list hides.
    pub async fn first_stored_packet_sec(&self, file: &Path, stream: &str) -> Result<Option<f64>> {
        let args: Vec<OsString> = vec![
            "-v".into(),
            "error".into(),
            "-ignore_editlist".into(),
            "1".into(),
            "-select_streams".into(),
            stream.into(),
            "-read_intervals".into(),
            "%+#1".into(),
            "-show_entries".into(),
            "packet=pts_time".into(),
            "-of".into(),
            "csv=p=0".into(),
            "-i".into(),
            file.as_os_str().to_os_string(),
        ];
        let out = run_command_capture(&self.ffprobe_path, &args, DEFAULT_STDERR_TAIL_BYTES).await?;
        if !out.success {
            return Err(classify_ffmpeg_error(out.status_code, &out.stderr_tail));
        }
        Ok(out
            .stdout
            .split([',', '\r', '\n'])
            .find_map(|v| v.trim().parse().ok()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn cut_wide_encode_fallback(
        &self,
        source: &Path,
        info: &MediaInfo,
        tmp_dest: &Path,
        final_dest: &Path,
        rel_start: f64,
        rel_end: f64,
    ) -> Result<f64> {
        self.cut_wide_encode_inner(
            source,
            info,
            tmp_dest,
            final_dest,
            rel_start,
            rel_end,
            info.height > 1080,
            None,
        )
        .await?;
        Ok(rel_start)
    }

    #[allow(clippy::too_many_arguments)]
    async fn cut_wide_encode_inner(
        &self,
        source: &Path,
        info: &MediaInfo,
        tmp_dest: &Path,
        final_dest: &Path,
        start_sec: f64,
        end_sec: f64,
        cap_1080p: bool,
        on_progress: Option<EncodeProgressFn>,
    ) -> Result<()> {
        if let Some(parent) = final_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if let Some(parent) = tmp_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let duration = (end_sec - start_sec).max(0.1);
        let mut args: Vec<OsString> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
        ];

        if on_progress.is_some() {
            args.extend([
                OsString::from("-progress"),
                OsString::from("pipe:1"),
                OsString::from("-nostats"),
            ]);
        }

        args.extend([
            OsString::from("-seek_timestamp"),
            OsString::from("1"),
            OsString::from("-ss"),
            OsString::from(format!("{start_sec:.6}")),
            OsString::from("-i"),
            source.as_os_str().to_os_string(),
            OsString::from("-t"),
            OsString::from(format!("{duration:.6}")),
        ]);

        if cap_1080p {
            args.extend([OsString::from("-vf"), OsString::from("scale=-2:1080")]);
        }

        args.extend([
            OsString::from("-c:v"),
            OsString::from("libx264"),
            OsString::from("-preset"),
            OsString::from("superfast"),
            // Same keyframe distance as Kick, so later lossless cuts snap back 2 s at most.
            OsString::from("-force_key_frames"),
            OsString::from("expr:gte(t,n_forced*2)"),
            OsString::from("-crf"),
            OsString::from("18"),
            OsString::from("-pix_fmt"),
            OsString::from("yuv420p"),
            // No B-frames and no edit list: both tracks really start at zero.
            OsString::from("-bf"),
            OsString::from("0"),
            OsString::from("-use_editlist"),
            OsString::from("0"),
        ]);

        if info.has_audio {
            // A copied sound track can only be cut between packets and keeps the source's
            // lead-in, so it is decoded and cut at the same instant as the picture.
            args.extend([
                OsString::from("-c:a"),
                OsString::from("aac"),
                OsString::from("-b:a"),
                OsString::from("192k"),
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

        let out = self
            .run_ffmpeg_with_optional_progress(&args, duration, on_progress)
            .await?;
        if !out.success {
            let _ = tokio::fs::remove_file(tmp_dest).await;
            return Err(classify_ffmpeg_error(out.status_code, &out.stderr_tail));
        }

        tokio::fs::rename(tmp_dest, final_dest).await?;
        Ok(())
    }

    async fn run_ffmpeg_with_optional_progress(
        &self,
        args: &[OsString],
        total_duration_sec: f64,
        on_progress: Option<EncodeProgressFn>,
    ) -> Result<crate::process::CommandOutput> {
        match on_progress {
            Some(mut cb) => {
                let dur = total_duration_sec.max(0.1);
                run_command_streaming(
                    &self.ffmpeg_path,
                    args,
                    DEFAULT_STDERR_TAIL_BYTES,
                    move |line| {
                        if let Some(secs) = parse_ffmpeg_progress_time_sec(line) {
                            let pct = ((secs / dur) * 100.0).clamp(0.0, 99.0);
                            cb(pct);
                        } else if line == "progress=end" {
                            cb(100.0);
                        }
                    },
                )
                .await
            }
            None => run_command_capture(&self.ffmpeg_path, args, DEFAULT_STDERR_TAIL_BYTES).await,
        }
    }

    /// Generates a 640px-wide 16:9 JPEG thumbnail from `source` at `offset_sec` in one ffmpeg call.
    pub async fn generate_thumbnail(
        &self,
        source: &Path,
        offset_sec: f64,
        final_dest: &Path,
    ) -> Result<()> {
        if let Some(parent) = final_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp_dest = temp_sibling_jpg(final_dest);
        let safe_offset = offset_sec.max(0.0);

        let args: Vec<OsString> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-ss".into(),
            format!("{safe_offset:.3}").into(),
            "-i".into(),
            source.as_os_str().to_os_string(),
            "-frames:v".into(),
            "1".into(),
            "-vf".into(),
            format!("scale={THUMB_WIDTH}:-2").into(),
            "-q:v".into(),
            "4".into(),
            "-f".into(),
            "mjpeg".into(),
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

    /// Generates a horizontal filmstrip JPEG of 24 evenly spaced 160x90 frames (3840x90)
    /// across `duration_sec` of `source` in a single fast ffmpeg call (seek per frame).
    pub async fn generate_filmstrip(
        &self,
        source: &Path,
        duration_sec: f64,
        final_dest: &Path,
    ) -> Result<()> {
        if let Some(parent) = final_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp_dest = temp_sibling_jpg(final_dest);
        let safe_dur = duration_sec.max(0.1);
        let max_seek = (safe_dur - 0.15).max(0.0);

        let mut args: Vec<OsString> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
        ];

        let mut filter_parts = Vec::with_capacity(FILMSTRIP_FRAMES + 1);
        let mut hstack_inputs = String::with_capacity(FILMSTRIP_FRAMES * 5);

        for i in 0..FILMSTRIP_FRAMES {
            let t = ((i as f64 + 0.5) / (FILMSTRIP_FRAMES as f64) * safe_dur).clamp(0.0, max_seek);
            // The preceding keyframe is close enough for a filmstrip and needs a single decode.
            args.extend([
                OsString::from("-threads"),
                OsString::from("1"),
                OsString::from("-noaccurate_seek"),
                OsString::from("-ss"),
                OsString::from(format!("{t:.3}")),
                OsString::from("-i"),
                source.as_os_str().to_os_string(),
            ]);
            filter_parts.push(format!(
                "[{i}:v]trim=end_frame=1,setpts=PTS-STARTPTS,scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h},setsar=1[f{i}]",
                w = FILMSTRIP_TILE_WIDTH,
                h = FILMSTRIP_TILE_HEIGHT,
            ));
            hstack_inputs.push_str(&format!("[f{i}]"));
        }

        filter_parts.push(format!(
            "{hstack_inputs}hstack=inputs={FILMSTRIP_FRAMES}[vout]"
        ));
        let filter_complex = filter_parts.join(";");

        args.extend([
            OsString::from("-filter_complex"),
            OsString::from(filter_complex),
            OsString::from("-map"),
            OsString::from("[vout]"),
            OsString::from("-frames:v"),
            OsString::from("1"),
            OsString::from("-q:v"),
            OsString::from("5"),
            OsString::from("-f"),
            OsString::from("mjpeg"),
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

    /// Cuts a clip (in `wide` or vertical `larkcia`/`blur`/`split` layout) into `tmp_dest`
    /// and renames it to `final_dest` on success.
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
        focus_x: f64,
        title: &str,
    ) -> Result<()> {
        self.cut_clip_with_progress(
            source,
            info,
            tmp_dest,
            final_dest,
            start_sec,
            end_sec,
            layout,
            camera_rect,
            focus_x,
            title,
            None,
        )
        .await
    }

    /// Cuts a clip with optional real-time progress reporting via ffmpeg `-progress`.
    #[allow(clippy::too_many_arguments)]
    pub async fn cut_clip_with_progress(
        &self,
        source: &Path,
        info: &MediaInfo,
        tmp_dest: &Path,
        final_dest: &Path,
        start_sec: f64,
        end_sec: f64,
        layout: ClipLayout,
        camera_rect: CameraRect,
        focus_x: f64,
        title: &str,
        on_progress: Option<EncodeProgressFn>,
    ) -> Result<()> {
        if layout == ClipLayout::Wide {
            return self
                .cut_wide_encode_inner(
                    source,
                    info,
                    tmp_dest,
                    final_dest,
                    start_sec,
                    end_sec,
                    false,
                    on_progress,
                )
                .await;
        }

        camera_rect.validate()?;
        validate_focus_x(focus_x)?;
        if let Some(parent) = final_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if let Some(parent) = tmp_dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let title_png_path = if layout == ClipLayout::Larkcia {
            let png_path = temp_sibling_png(tmp_dest);
            if write_title_png(title, &png_path).await? {
                Some(png_path)
            } else {
                None
            }
        } else {
            None
        };

        let duration = (end_sec - start_sec).max(0.1);
        let filter_complex = build_filter_complex(
            layout,
            info.width,
            info.height,
            camera_rect,
            focus_x,
            title_png_path.is_some(),
        );

        let mut args: Vec<OsString> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
        ];

        if on_progress.is_some() {
            args.extend([
                OsString::from("-progress"),
                OsString::from("pipe:1"),
                OsString::from("-nostats"),
            ]);
        }

        args.extend([
            OsString::from("-seek_timestamp"),
            OsString::from("1"),
            OsString::from("-ss"),
            OsString::from(format!("{start_sec:.3}")),
            OsString::from("-i"),
            source.as_os_str().to_os_string(),
        ]);

        if let Some(ref png_path) = title_png_path {
            args.extend([OsString::from("-i"), png_path.as_os_str().to_os_string()]);
        }

        args.extend([
            OsString::from("-t"),
            OsString::from(format!("{duration:.3}")),
            OsString::from("-filter_complex"),
            OsString::from(filter_complex),
            OsString::from("-map"),
            OsString::from("[vout]"),
        ]);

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
            OsString::from("veryfast"),
            OsString::from("-crf"),
            OsString::from("20"),
            OsString::from("-pix_fmt"),
            OsString::from("yuv420p"),
            // No B-frames and no edit list: both tracks really start at zero.
            OsString::from("-bf"),
            OsString::from("0"),
            OsString::from("-use_editlist"),
            OsString::from("0"),
            OsString::from("-movflags"),
            OsString::from("+faststart"),
            OsString::from("-f"),
            OsString::from("mp4"),
            tmp_dest.as_os_str().to_os_string(),
        ]);

        let out = self
            .run_ffmpeg_with_optional_progress(&args, duration, on_progress)
            .await;
        if let Some(ref png_path) = title_png_path {
            let _ = tokio::fs::remove_file(png_path).await;
        }
        let out = out?;
        if !out.success {
            let _ = tokio::fs::remove_file(tmp_dest).await;
            return Err(classify_ffmpeg_error(out.status_code, &out.stderr_tail));
        }

        tokio::fs::rename(tmp_dest, final_dest).await?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LarkciaCrop {
    pub width: u32,
    pub height: u32,
    pub x: u32,
    pub y: u32,
}

fn round_even(value: f64) -> u32 {
    ((value / 2.0).round().max(1.0) as u32) * 2
}

pub fn compute_larkcia_crop(src_width: u32, src_height: u32, focus_x: f64) -> LarkciaCrop {
    let iw = src_width.max(2);
    let ih = src_height.max(2);
    let desired_w = round_even((f64::from(ih) * 1080.0) / 1310.0);

    if iw >= desired_w {
        let w = desired_w;
        let h = ih;
        let fx = if focus_x.is_finite() {
            focus_x.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let max_x = iw - w;
        let x = (fx * f64::from(iw) - f64::from(w) / 2.0)
            .round()
            .clamp(0.0, f64::from(max_x)) as u32;
        LarkciaCrop {
            width: w,
            height: h,
            x,
            y: 0,
        }
    } else {
        // Source narrower than W: crop height instead.
        let w = if iw >= 2 { iw - (iw % 2) } else { iw };
        let h = round_even((f64::from(w) * 1310.0) / 1080.0).clamp(2, ih);
        let x = (iw - w) / 2;
        let y = (ih - h) / 2;
        LarkciaCrop {
            width: w,
            height: h,
            x,
            y,
        }
    }
}

pub fn build_filter_complex(
    layout: ClipLayout,
    src_width: u32,
    src_height: u32,
    camera_rect: CameraRect,
    focus_x: f64,
    has_title_overlay: bool,
) -> String {
    match layout {
        ClipLayout::Wide => String::new(),
        ClipLayout::Larkcia => {
            let crop = compute_larkcia_crop(src_width, src_height, focus_x);
            if has_title_overlay {
                format!(
                    "[0:v]crop=w={}:h={}:x={}:y={},scale=1080:1310:flags=bicubic,pad=1080:1920:0:336:black[bg];[bg][1:v]overlay=0:0:format=auto,format=yuv420p[vout]",
                    crop.width, crop.height, crop.x, crop.y
                )
            } else {
                format!(
                    "[0:v]crop=w={}:h={}:x={}:y={},scale=1080:1310:flags=bicubic,pad=1080:1920:0:336:black,format=yuv420p[vout]",
                    crop.width, crop.height, crop.x, crop.y
                )
            }
        }
        ClipLayout::Blur => {
            "[0:v]split=2[bg][fg];\
             [bg]scale=270:480:force_original_aspect_ratio=increase,crop=270:480,boxblur=5:2,scale=1080:1920:flags=bilinear[bg_blur];\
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
    let nonce = MEDIA_TMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".to_string());
    dest.with_file_name(format!("{stem}.{nonce}.tmp.mp4"))
}

fn temp_sibling_jpg(dest: &Path) -> PathBuf {
    let nonce = MEDIA_TMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "thumb".to_string());
    dest.with_file_name(format!("{stem}.{nonce}.tmp.jpg"))
}

fn temp_sibling_png(dest: &Path) -> PathBuf {
    let nonce = MEDIA_TMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "title".to_string());
    dest.with_file_name(format!("{stem}.{nonce}.title.png"))
}

fn parse_ffmpeg_progress_time_sec(line: &str) -> Option<f64> {
    if let Some(raw) = line.strip_prefix("out_time_us=") {
        let us = raw.trim().parse::<i64>().ok()?;
        if us >= 0 {
            return Some((us as f64) / 1_000_000.0);
        }
        return None;
    }
    if let Some(raw) = line.strip_prefix("out_time=") {
        let parts: Vec<&str> = raw.trim().split(':').collect();
        if parts.len() == 3 {
            let h: f64 = parts[0].parse().ok()?;
            let m: f64 = parts[1].parse().ok()?;
            let s: f64 = parts[2].parse().ok()?;
            let total = h * 3600.0 + m * 60.0 + s;
            if total.is_finite() && total >= 0.0 {
                return Some(total);
            }
        }
    }
    None
}

fn parse_rational_fps(raw: Option<&str>) -> Option<f64> {
    let s = raw?.trim();
    if let Some((num_s, den_s)) = s.split_once('/') {
        let num: f64 = num_s.parse().ok()?;
        let den: f64 = den_s.parse().ok()?;
        if den > 0.0 && num > 0.0 {
            let fps = num / den;
            if fps.is_finite() && fps > 0.0 {
                return Some(fps);
            }
        }
    } else if let Ok(v) = s.parse::<f64>() {
        if v.is_finite() && v > 0.0 {
            return Some(v);
        }
    }
    None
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
    start_time: Option<String>,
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
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeFramesOutput {
    frames: Option<Vec<FfprobeFrame>>,
}

#[derive(Debug, Deserialize)]
struct FfprobeFrame {
    best_effort_timestamp_time: Option<String>,
    pts_time: Option<String>,
    pkt_dts_time: Option<String>,
    key_frame: Option<i32>,
    flags: Option<String>,
}

fn parse_ffprobe_keyframe_times(raw: &str) -> Result<Vec<f64>> {
    let parsed: FfprobeFramesOutput = serde_json::from_str(raw)?;
    let mut times = Vec::new();
    for frame in parsed.frames.unwrap_or_default() {
        let ts = frame
            .best_effort_timestamp_time
            .as_deref()
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| {
                frame
                    .pts_time
                    .as_deref()
                    .and_then(|s| s.parse::<f64>().ok())
            })
            .or_else(|| {
                frame
                    .pkt_dts_time
                    .as_deref()
                    .and_then(|s| s.parse::<f64>().ok())
            });
        if let Some(t) = ts.filter(|t| t.is_finite()) {
            times.push(t);
        }
    }
    Ok(times)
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

    let fps = parse_rational_fps(video.avg_frame_rate.as_deref())
        .or_else(|| parse_rational_fps(video.r_frame_rate.as_deref()));

    let start_sec = parsed
        .format
        .as_ref()
        .and_then(|f| f.start_time.as_deref())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(0.0);

    Ok(MediaInfo {
        start_sec,
        duration_sec,
        width,
        height,
        has_audio: audio.is_some(),
        video_codec: video.codec_name.clone(),
        audio_codec: audio.and_then(|a| a.codec_name.clone()),
        pix_fmt: video.pix_fmt.clone(),
        fps,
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
            0.5,
            false,
        );
        assert!(fc.contains("crop=480:540:1440:0"));
        assert!(fc.contains("vstack=inputs=2,format=yuv420p[vout]"));
    }

    #[test]
    fn blur_filter_blurs_at_270x480_and_scales_to_1080x1920() {
        let fc = build_filter_complex(
            ClipLayout::Blur,
            1280,
            720,
            CameraRect::default(),
            0.5,
            false,
        );
        assert!(fc.contains("scale=270:480"));
        assert!(fc.contains("crop=270:480"));
        assert!(fc.contains("boxblur="));
        assert!(fc.contains("scale=1080:1920"));
        assert!(fc.contains("format=yuv420p[vout]"));
    }

    #[test]
    fn larkcia_graph_values_for_1080p_720p_narrow_and_focus_clamping() {
        // 1080p centered (focus_x = 0.5): W = 890, H = 1080, X = 515
        let fc_1080 = build_filter_complex(
            ClipLayout::Larkcia,
            1920,
            1080,
            CameraRect::default(),
            0.5,
            true,
        );
        assert_eq!(
            fc_1080,
            "[0:v]crop=w=890:h=1080:x=515:y=0,scale=1080:1310:flags=bicubic,pad=1080:1920:0:336:black[bg];[bg][1:v]overlay=0:0:format=auto,format=yuv420p[vout]"
        );

        // 720p centered (focus_x = 0.5): W = 594, H = 720, X = 343
        let fc_720 = build_filter_complex(
            ClipLayout::Larkcia,
            1280,
            720,
            CameraRect::default(),
            0.5,
            true,
        );
        assert_eq!(
            fc_720,
            "[0:v]crop=w=594:h=720:x=343:y=0,scale=1080:1310:flags=bicubic,pad=1080:1920:0:336:black[bg];[bg][1:v]overlay=0:0:format=auto,format=yuv420p[vout]"
        );

        // Empty title -> no overlay input
        let fc_no_title = build_filter_complex(
            ClipLayout::Larkcia,
            1920,
            1080,
            CameraRect::default(),
            0.5,
            false,
        );
        assert!(!fc_no_title.contains("[1:v]"));
        assert!(!fc_no_title.contains("overlay"));
        assert_eq!(
            fc_no_title,
            "[0:v]crop=w=890:h=1080:x=515:y=0,scale=1080:1310:flags=bicubic,pad=1080:1920:0:336:black,format=yuv420p[vout]"
        );

        // Focus clamping at left/right extremes (and out-of-range inputs)
        assert_eq!(
            compute_larkcia_crop(1920, 1080, 0.0),
            LarkciaCrop {
                width: 890,
                height: 1080,
                x: 0,
                y: 0
            }
        );
        assert_eq!(
            compute_larkcia_crop(1920, 1080, -0.5),
            LarkciaCrop {
                width: 890,
                height: 1080,
                x: 0,
                y: 0
            }
        );
        assert_eq!(
            compute_larkcia_crop(1920, 1080, 1.0),
            LarkciaCrop {
                width: 890,
                height: 1080,
                x: 1030,
                y: 0
            }
        );
        assert_eq!(
            compute_larkcia_crop(1920, 1080, 1.5),
            LarkciaCrop {
                width: 890,
                height: 1080,
                x: 1030,
                y: 0
            }
        );
        assert_eq!(
            compute_larkcia_crop(1280, 720, 0.0),
            LarkciaCrop {
                width: 594,
                height: 720,
                x: 0,
                y: 0
            }
        );
        assert_eq!(
            compute_larkcia_crop(1280, 720, 1.0),
            LarkciaCrop {
                width: 594,
                height: 720,
                x: 686,
                y: 0
            }
        );

        // Narrow source (600x1080 < W=890): crops height instead
        let narrow = compute_larkcia_crop(600, 1080, 0.25);
        assert_eq!(narrow.width, 600);
        assert_eq!(narrow.height, 728);
        assert_eq!(narrow.x, 0);
        assert_eq!(narrow.y, 176);
    }
}
