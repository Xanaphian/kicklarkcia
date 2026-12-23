use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::{broadcast, watch, Mutex, Notify, Semaphore};
use tracing::{error, info, warn};

use crate::agy::{
    format_quota_pause_message, AgyAnalyzer, AgyConfig, AgyRunner, AnalysisChunkInput, Analyzer,
    ChunkAnalysisOutcome, GeminiApiAnalyzer, ProcessAgyRunner, DEFAULT_AGY_MAX_RETRIES,
    DEFAULT_AGY_MIN_INTERVAL, DEFAULT_AGY_OUTER_TIMEOUT, DEFAULT_AGY_USAGE_TIMEOUT,
    DEFAULT_QUOTA_UNKNOWN_WAIT,
};
use crate::analysis::{
    dedupe_candidates, plan_chunks_with_params, DEFAULT_CHUNK_DURATION_SEC,
    DEFAULT_CHUNK_OVERLAP_SEC,
};
use crate::db::Database;
use crate::disk::{ensure_disk_space_for_mode, DiskSpaceChecker, OsDiskSpaceChecker};
use crate::error::{CoreError, Result};
use crate::gemini::{ApiKeySource, GeminiClient, RetryConfig, DEFAULT_GEMINI_BASE_URL};
use crate::kick::{KickClient, YtDlpKickClient};
use crate::media::{EncodeProgressFn, FfmpegMedia, MediaInfo};
use crate::models::{
    Clip, ClipCandidate, ClipEdit, ClipLayout, PipelineStep, ProgressEvent, Recording,
    RecordingStatus, ScanResult,
};
use crate::process::ToolPaths;
use crate::settings::{validate_clip_times, validate_focus_x, AnalysisBackend, Settings};

pub(crate) mod low_disk;

use low_disk::{LowDisk, LowDiskConfig};

pub const DEFAULT_SECTION_MARGIN_SEC: f64 = 30.0;
pub const MAX_PARALLEL_SECTION_DOWNLOADS: usize = 3;
const SECTION_DURATION_TOLERANCE_SEC: f64 = 2.0;
/// Extra seconds downloaded before a section, so that a keyframe with sound is available at or
/// before the wanted start and the stored file can begin exactly there.
const SECTION_LEAD_SEC: f64 = 4.0;
/// Distance between keyframes in Kick recordings.
const KEYFRAME_ROOM_SEC: f64 = 2.0;

pub type RecutProgressFn = Box<dyn FnMut(f64, String) + Send>;

#[derive(Debug, Clone)]
pub struct CoreConfig {
    pub data_dir: PathBuf,
    pub tools: ToolPaths,
    pub gemini_base_url: String,
    pub gemini_retry: RetryConfig,
    pub api_key_source: ApiKeySource,
    pub chunk_duration_sec: f64,
    pub chunk_overlap_sec: f64,
    pub section_margin_sec: f64,
    pub agy_min_interval: Duration,
    pub agy_outer_timeout: Duration,
    pub agy_usage_timeout: Duration,
    pub agy_unknown_quota_wait: Duration,
    pub agy_max_retries: usize,
    /// Set on a server with little space; see [`low_disk`]. Off by default.
    pub low_disk: Option<LowDiskConfig>,
}

impl CoreConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            tools: ToolPaths::default(),
            gemini_base_url: DEFAULT_GEMINI_BASE_URL.to_string(),
            gemini_retry: RetryConfig::default(),
            api_key_source: ApiKeySource::Env,
            chunk_duration_sec: DEFAULT_CHUNK_DURATION_SEC,
            chunk_overlap_sec: DEFAULT_CHUNK_OVERLAP_SEC,
            section_margin_sec: DEFAULT_SECTION_MARGIN_SEC,
            agy_min_interval: DEFAULT_AGY_MIN_INTERVAL,
            agy_outer_timeout: DEFAULT_AGY_OUTER_TIMEOUT,
            agy_usage_timeout: DEFAULT_AGY_USAGE_TIMEOUT,
            agy_unknown_quota_wait: DEFAULT_QUOTA_UNKNOWN_WAIT,
            agy_max_retries: DEFAULT_AGY_MAX_RETRIES,
            low_disk: None,
        }
    }
}

pub struct CoreService {
    data_dir: PathBuf,
    db: Database,
    kick: Arc<dyn KickClient>,
    disk: Arc<dyn DiskSpaceChecker>,
    media: FfmpegMedia,
    agy_analyzer: Arc<dyn Analyzer>,
    gemini_analyzer: Arc<dyn Analyzer>,
    chunk_duration_sec: f64,
    chunk_overlap_sec: f64,
    section_margin_sec: f64,
    job_lock: Arc<Mutex<()>>,
    recut_lock: Arc<Mutex<()>>,
    work_notify: Arc<Notify>,
    progress_tx: broadcast::Sender<ProgressEvent>,
    latest_progress: Arc<RwLock<Option<ProgressEvent>>>,
    recut_nonce: Arc<AtomicU64>,
    low_disk: Option<LowDisk>,
}

impl CoreService {
    pub fn new(config: CoreConfig) -> Result<Self> {
        let kick: Arc<dyn KickClient> = Arc::new(YtDlpKickClient::new(&config.tools));
        let disk: Arc<dyn DiskSpaceChecker> = Arc::new(OsDiskSpaceChecker);
        Self::with_dependencies(config, kick, disk)
    }

    pub fn with_dependencies(
        config: CoreConfig,
        kick: Arc<dyn KickClient>,
        disk: Arc<dyn DiskSpaceChecker>,
    ) -> Result<Self> {
        let agy_runner: Arc<dyn AgyRunner> = Arc::new(ProcessAgyRunner);
        Self::with_dependencies_and_agy_runner(config, kick, disk, agy_runner)
    }

    pub fn with_dependencies_and_agy_runner(
        config: CoreConfig,
        kick: Arc<dyn KickClient>,
        disk: Arc<dyn DiskSpaceChecker>,
        agy_runner: Arc<dyn AgyRunner>,
    ) -> Result<Self> {
        let agy_config = AgyConfig {
            agy_path: config.tools.agy.clone(),
            min_interval: config.agy_min_interval,
            outer_timeout: config.agy_outer_timeout,
            usage_timeout: config.agy_usage_timeout,
            unknown_quota_wait: config.agy_unknown_quota_wait,
            delete_runs: config.low_disk.is_some(),
            max_validation_retries: config.agy_max_retries,
        };
        let agy_analyzer: Arc<dyn Analyzer> = Arc::new(AgyAnalyzer::new(agy_config, agy_runner));
        let gemini_client =
            GeminiClient::new(config.gemini_base_url.clone(), config.gemini_retry.clone())?;
        let gemini_analyzer: Arc<dyn Analyzer> = Arc::new(GeminiApiAnalyzer::new(
            gemini_client,
            config.api_key_source.clone(),
        ));
        Self::with_analyzers(config, kick, disk, agy_analyzer, gemini_analyzer)
    }

    pub fn with_analyzers(
        mut config: CoreConfig,
        kick: Arc<dyn KickClient>,
        disk: Arc<dyn DiskSpaceChecker>,
        agy_analyzer: Arc<dyn Analyzer>,
        gemini_analyzer: Arc<dyn Analyzer>,
    ) -> Result<Self> {
        // agy runs in its own folder, so a relative path would point somewhere else there.
        config.data_dir = std::path::absolute(&config.data_dir)?;
        std::fs::create_dir_all(&config.data_dir)?;
        std::fs::create_dir_all(config.data_dir.join("videos"))?;
        std::fs::create_dir_all(config.data_dir.join("work"))?;
        std::fs::create_dir_all(config.data_dir.join("clips"))?;
        std::fs::create_dir_all(config.data_dir.join("sections"))?;
        std::fs::create_dir_all(config.data_dir.join("thumbs"))?;

        let db_path = config.data_dir.join("kicklarkcia.db");
        let db = Database::open(&db_path)?;
        let media = FfmpegMedia::new(&config.tools);
        let (progress_tx, _) = broadcast::channel(64);
        let section_margin_sec = if config.section_margin_sec.is_finite() {
            config.section_margin_sec.max(0.0)
        } else {
            DEFAULT_SECTION_MARGIN_SEC
        };

        Ok(Self {
            data_dir: config.data_dir,
            db,
            kick,
            disk,
            media,
            agy_analyzer,
            gemini_analyzer,
            chunk_duration_sec: config.chunk_duration_sec,
            chunk_overlap_sec: config.chunk_overlap_sec,
            section_margin_sec,
            job_lock: Arc::new(Mutex::new(())),
            recut_lock: Arc::new(Mutex::new(())),
            work_notify: Arc::new(Notify::new()),
            progress_tx,
            latest_progress: Arc::new(RwLock::new(None)),
            recut_nonce: Arc::new(AtomicU64::new(1)),
            low_disk: config.low_disk.map(LowDisk::new),
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn section_margin_sec(&self) -> f64 {
        self.section_margin_sec
    }

    // ---- Settings API ----

    pub fn get_settings(&self) -> Result<Settings> {
        self.db.get_settings()
    }

    pub fn update_settings(&self, settings: Settings) -> Result<Settings> {
        settings.validate()?;
        self.db.save_settings(&settings)?;
        self.db.get_settings()
    }

    // ---- Recordings API ----

    pub fn list_recordings(&self) -> Result<Vec<Recording>> {
        self.db.list_recordings()
    }

    pub fn get_recording(&self, recording_id: i64) -> Result<Option<Recording>> {
        self.db.get_recording(recording_id)
    }

    pub fn enqueue_recording(&self, recording_id: i64) -> Result<Recording> {
        let rec = self.db.enqueue_recording(recording_id)?;
        self.work_notify.notify_one();
        Ok(rec)
    }

    pub fn retry_recording(&self, recording_id: i64) -> Result<Recording> {
        let rec = self.db.retry_recording(recording_id)?;
        self.work_notify.notify_one();
        Ok(rec)
    }

    // ---- Clips API ----

    pub fn list_clips(&self, recording_id: Option<i64>) -> Result<Vec<Clip>> {
        self.db.list_clips(recording_id)
    }

    pub fn get_clip(&self, clip_id: i64) -> Result<Option<Clip>> {
        self.db.get_clip(clip_id)
    }

    /// Returns the filesystem path of a clip, derived strictly from its numeric DB ID.
    pub fn clip_file_path(&self, clip_id: i64) -> Result<PathBuf> {
        let clip = self
            .db
            .get_clip(clip_id)?
            .ok_or_else(|| CoreError::NotFound(format!("Klip bulunamadı (id={clip_id}).")))?;
        Ok(self.clip_path_for_id(clip.id))
    }

    /// Returns the filesystem path of a cached 1080p section, derived strictly from the clip ID.
    pub fn section_file_path(&self, clip_id: i64) -> Result<PathBuf> {
        let clip = self
            .db
            .get_clip(clip_id)?
            .ok_or_else(|| CoreError::NotFound(format!("Klip bulunamadı (id={clip_id}).")))?;
        let path = self.section_path_for_id(clip.id);
        if self.is_low_disk() {
            low_disk::touch(&path);
        }
        Ok(path)
    }

    /// Returns the filesystem path of a clip thumbnail (`data/thumbs/<clip_id>.jpg`).
    pub fn thumb_file_path(&self, clip_id: i64) -> Result<PathBuf> {
        let clip = self
            .db
            .get_clip(clip_id)?
            .ok_or_else(|| CoreError::NotFound(format!("Klip bulunamadı (id={clip_id}).")))?;
        Ok(self.thumb_path_for_id(clip.id))
    }

    /// Returns the filesystem path of a clip filmstrip (`data/thumbs/<clip_id>_strip.jpg`).
    pub fn strip_file_path(&self, clip_id: i64) -> Result<PathBuf> {
        let clip = self
            .db
            .get_clip(clip_id)?
            .ok_or_else(|| CoreError::NotFound(format!("Klip bulunamadı (id={clip_id}).")))?;
        Ok(self.strip_path_for_id(clip.id))
    }

    /// Returns whether the clip currently has a stored section file covering its full margins.
    pub fn is_clip_source_ready(&self, clip: &Clip, video_duration_sec: Option<f64>) -> bool {
        self.is_section_covering_full_margin(clip, None, video_duration_sec)
    }

    /// Returns whether the clip currently has a stored section file covering `extra_range`
    /// (plus `clip.start_sec..clip.end_sec`) with full margins.
    pub fn is_section_covering_full_margin(
        &self,
        clip: &Clip,
        extra_range: Option<(f64, f64)>,
        video_duration_sec: Option<f64>,
    ) -> bool {
        let (Some(ss), Some(se)) = (clip.section_start_sec, clip.section_end_sec) else {
            return false;
        };
        if !self.section_path_for_id(clip.id).exists() {
            return false;
        }
        let (exp_start, exp_end) = compute_prepare_section_range(
            clip.start_sec,
            clip.end_sec,
            extra_range,
            video_duration_sec,
            self.section_margin_sec,
        );
        let tol = section_margin_tolerance(self.section_margin_sec);
        ss <= exp_start + tol && se >= exp_end - tol
    }

    /// Lazily generates `data/thumbs/<clip_id>.jpg` if missing and returns its path.
    pub async fn ensure_clip_thumbnail(&self, clip_id: i64) -> Result<PathBuf> {
        let clip = self
            .db
            .get_clip(clip_id)?
            .ok_or_else(|| CoreError::NotFound(format!("Klip bulunamadı (id={clip_id}).")))?;
        let thumb_path = self.thumb_path_for_id(clip.id);
        if thumb_path.exists() {
            return Ok(thumb_path);
        }

        let section_path = self.section_path_for_id(clip.id);
        if section_path.exists() {
            if let Some(sec_start) = clip.section_start_sec {
                let sec_info = self.media.probe(&section_path).await?;
                self.generate_thumb_from_section(
                    clip.id,
                    clip.start_sec,
                    clip.end_sec,
                    sec_start,
                    &section_path,
                    sec_info.duration_sec,
                )
                .await?;
                return Ok(thumb_path);
            }
        }

        let clip_path = self.clip_path_for_id(clip.id);
        if clip_path.exists() {
            let clip_info = self.media.probe(&clip_path).await?;
            let offset =
                (clip_info.duration_sec * 0.4).clamp(0.0, (clip_info.duration_sec - 0.05).max(0.0));
            self.media
                .generate_thumbnail(&clip_path, offset, &thumb_path)
                .await?;
            return Ok(thumb_path);
        }

        Err(CoreError::NotFound(
            "Klip küçük resmi oluşturulamadı: video dosyası bulunamadı.".to_string(),
        ))
    }

    /// Lazily generates `data/thumbs/<clip_id>_strip.jpg` if missing and returns its path.
    pub async fn ensure_clip_filmstrip(&self, clip_id: i64) -> Result<PathBuf> {
        let clip = self
            .db
            .get_clip(clip_id)?
            .ok_or_else(|| CoreError::NotFound(format!("Klip bulunamadı (id={clip_id}).")))?;
        let strip_path = self.strip_path_for_id(clip.id);
        if strip_path.exists() {
            return Ok(strip_path);
        }

        let section_path = self.section_path_for_id(clip.id);
        if section_path.exists() {
            let sec_info = self.media.probe(&section_path).await?;
            self.media
                .generate_filmstrip(&section_path, sec_info.duration_sec, &strip_path)
                .await?;
            return Ok(strip_path);
        }

        let clip_path = self.clip_path_for_id(clip.id);
        if clip_path.exists() {
            let clip_info = self.media.probe(&clip_path).await?;
            self.media
                .generate_filmstrip(&clip_path, clip_info.duration_sec, &strip_path)
                .await?;
            return Ok(strip_path);
        }

        Err(CoreError::NotFound(
            "Film şeridi oluşturulamadı: video dosyası bulunamadı.".to_string(),
        ))
    }

    /// Ensures a stored section covering full margins (and any optional requested range)
    /// exists for `clip_id`. Leaves `clip.start_sec`, `clip.end_sec`, `clip.title`,
    /// `clip.layout`, `clip.focus_x`, and `data/clips/<clip_id>.mp4` completely untouched.
    pub async fn prepare_clip_source(
        &self,
        clip_id: i64,
        extra_range: Option<(f64, f64)>,
        mut on_progress: Option<RecutProgressFn>,
    ) -> Result<Clip> {
        let clip = self
            .db
            .get_clip(clip_id)?
            .ok_or_else(|| CoreError::NotFound(format!("Klip bulunamadı (id={clip_id}).")))?;
        let recording = self.db.get_recording(clip.recording_id)?.ok_or_else(|| {
            CoreError::NotFound(format!("Kayıt bulunamadı (id={}).", clip.recording_id))
        })?;

        let video_duration = self.resolve_video_duration(&recording).await;

        if let Some((req_start, req_end)) = extra_range {
            if let Some(dur) = video_duration {
                validate_clip_times(req_start, req_end, dur)?;
            } else {
                validate_clip_times_without_upper_bound(req_start, req_end)?;
            }
        }

        if self.is_section_covering_full_margin(&clip, extra_range, video_duration) {
            if let Some(cb) = on_progress.as_mut() {
                cb(100.0, "Kaynak hazır".to_string());
            }
            let _ = self.ensure_clip_thumbnail(clip.id).await;
            let _ = self.ensure_clip_filmstrip(clip.id).await;
            return Ok(clip);
        }

        let (sec_start, sec_end) = compute_prepare_section_range(
            clip.start_sec,
            clip.end_sec,
            extra_range,
            video_duration,
            self.section_margin_sec,
        );

        let margin_display = self.section_margin_sec.round() as u64;
        if let Some(cb) = on_progress.as_mut() {
            cb(
                15.0,
                format!("{margin_display} saniyelik paylar getiriliyor"),
            );
        }

        let _slot = self.on_demand_slot(sec_end - sec_start).await?;
        let settings = self.db.get_settings()?;
        let source_video_path = self.video_path_for_id(recording.id);
        let (tmp_section_path, sec_info, sec_start) =
            if settings.full_hd_download && source_video_path.exists() {
                let work_dir = self.work_dir_for_id(recording.id);
                tokio::fs::create_dir_all(&work_dir).await?;
                let nonce = self.recut_nonce.fetch_add(1, Ordering::Relaxed);
                let tmp = work_dir.join(format!("prepare_{clip_id}_{nonce}.tmp.mp4"));
                let source_info = self.media.probe(&source_video_path).await?;
                let actual_start = slice_section(
                    &self.media,
                    &source_video_path,
                    &source_info,
                    &tmp,
                    sec_start,
                    sec_end,
                )
                .await?;
                let info = self.media.probe(&tmp).await?;
                (tmp, info, actual_start)
            } else {
                self.fetch_and_verify_section(&recording, clip.id, sec_start, sec_end)
                    .await?
            };

        if let Some(cb) = on_progress.as_mut() {
            cb(75.0, "Film şeridi ve küçük resim hazırlanıyor".to_string());
        }

        // Acquire recut_lock only for swapping the section file + updating section columns + thumbs.
        let _guard = self.recut_lock.lock().await;
        let Some(latest_clip) = self.db.get_clip(clip_id)? else {
            let _ = remove_file_if_exists(&tmp_section_path).await;
            return Err(CoreError::NotFound(format!(
                "Klip bulunamadı (id={clip_id})."
            )));
        };

        let section_path = self.section_path_for_id(clip.id);
        if let Some(parent) = section_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::rename(&tmp_section_path, &section_path).await?;

        let updated = self
            .db
            .update_clip_section_only(clip.id, sec_start, sec_end)?;

        // Regenerate strip and thumb from the new wider section.
        if let Err(err) = self
            .generate_strip_from_section(clip.id, &section_path, sec_info.duration_sec)
            .await
        {
            warn!(clip_id, error = %err, "Hazırlanan bölüm için film şeridi oluşturulamadı");
        }
        if let Err(err) = self
            .generate_thumb_from_section(
                clip.id,
                latest_clip.start_sec,
                latest_clip.end_sec,
                sec_start,
                &section_path,
                sec_info.duration_sec,
            )
            .await
        {
            warn!(clip_id, error = %err, "Hazırlanan bölüm için küçük resim oluşturulamadı");
        }

        if let Some(cb) = on_progress.as_mut() {
            cb(100.0, "Kaynak hazır".to_string());
        }
        Ok(updated)
    }

    /// Returns the filesystem path of a source recording, derived strictly from its numeric DB ID.
    pub fn recording_file_path(&self, recording_id: i64) -> Result<PathBuf> {
        let rec = self
            .db
            .get_recording(recording_id)?
            .ok_or_else(|| CoreError::NotFound(format!("Kayıt bulunamadı (id={recording_id}).")))?;
        Ok(self.video_path_for_id(rec.id))
    }

    /// Validates new clip times, reuses/fetches the 1080p section (in default mode) or uses the
    /// full 1080p source (when `full_hd_download` is enabled), encodes into a temp file
    /// (keeping the existing clip playable while encoding), then atomically replaces it.
    pub async fn edit_and_recut_clip(&self, clip_id: i64, edit: ClipEdit) -> Result<Clip> {
        self.edit_and_recut_clip_with_progress(clip_id, edit, None)
            .await
    }

    /// Same as `edit_and_recut_clip`, with optional real-time progress reporting.
    pub async fn edit_and_recut_clip_with_progress(
        &self,
        clip_id: i64,
        edit: ClipEdit,
        mut on_progress: Option<RecutProgressFn>,
    ) -> Result<Clip> {
        let _guard = self.recut_lock.lock().await;

        let clip = self
            .db
            .get_clip(clip_id)?
            .ok_or_else(|| CoreError::NotFound(format!("Klip bulunamadı (id={clip_id}).")))?;

        let recording = self.db.get_recording(clip.recording_id)?.ok_or_else(|| {
            CoreError::NotFound(format!("Kayıt bulunamadı (id={}).", clip.recording_id))
        })?;

        validate_focus_x(edit.focus_x)?;

        let clean_title = match edit.title {
            Some(raw) => {
                let trimmed = raw.trim().to_string();
                if trimmed.is_empty() {
                    return Err(CoreError::Validation(
                        "Klip başlığı boş olamaz.".to_string(),
                    ));
                }
                Some(trimmed)
            }
            None => None,
        };
        let effective_title = clean_title.as_deref().unwrap_or(&clip.title);

        let settings = self.db.get_settings()?;
        let final_path = self.clip_path_for_id(clip.id);

        let video_duration = self.resolve_video_duration(&recording).await;
        if let Some(dur) = video_duration {
            validate_clip_times(edit.start_sec, edit.end_sec, dur)?;
        } else {
            validate_clip_times_without_upper_bound(edit.start_sec, edit.end_sec)?;
        }

        // If only the title changed (and layout does not render the title into the video),
        // update the DB metadata only and leave the video file completely untouched.
        let times_unchanged = (edit.start_sec - clip.start_sec).abs() <= 1e-3
            && (edit.end_sec - clip.end_sec).abs() <= 1e-3;
        let layout_unchanged = edit.layout == clip.layout;
        let focus_unchanged =
            edit.layout != ClipLayout::Larkcia || (edit.focus_x - clip.focus_x).abs() <= 1e-6;
        let title_affects_video =
            edit.layout == ClipLayout::Larkcia && effective_title != clip.title;

        if times_unchanged
            && layout_unchanged
            && focus_unchanged
            && !title_affects_video
            && (self.is_low_disk() || final_path.exists())
        {
            if let Some(cb) = on_progress.as_mut() {
                cb(100.0, "Başlık kaydedildi".to_string());
            }
            return self.db.update_clip_title_only(clip.id, effective_title);
        }

        if self.is_low_disk() {
            // Only the numbers change here; files are made when somebody asks for them.
            let updated = self.db.update_clip_after_recut(
                clip.id,
                edit.start_sec,
                edit.end_sec,
                edit.layout,
                edit.focus_x,
                clean_title.as_deref(),
                None,
            )?;
            let _ = remove_file_if_exists(&final_path).await;
            let section_path = self.section_path_for_id(clip.id);
            if let Some((info, start)) = self
                .try_reuse_existing_section(&clip, &section_path, edit.start_sec, edit.end_sec)
                .await
            {
                let _ = self
                    .generate_thumb_from_section(
                        clip.id,
                        edit.start_sec,
                        edit.end_sec,
                        start,
                        &section_path,
                        info.duration_sec,
                    )
                    .await;
            } else {
                // It does not hold the whole new range, so nothing may be cut out of it.
                let _ = remove_file_if_exists(&section_path).await;
            }
            return Ok(updated);
        }

        let nonce = self.recut_nonce.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self
            .data_dir
            .join("clips")
            .join(format!("{}.recut.{nonce}.tmp.mp4", clip.id));

        if settings.full_hd_download {
            let source_path = self.video_path_for_id(clip.recording_id);
            if !source_path.exists() {
                return Err(CoreError::NotFound(
                    "Kaynak video dosyası bulunamadığı için klip yeniden kesilemiyor.".to_string(),
                ));
            }

            let info = self.media.probe(&source_path).await?;
            validate_clip_times(edit.start_sec, edit.end_sec, info.duration_sec)?;

            let encode_cb = wrap_encode_progress(on_progress.take(), 0.0, 95.0);
            self.media
                .cut_clip_with_progress(
                    &source_path,
                    &info,
                    &tmp_path,
                    &final_path,
                    edit.start_sec,
                    edit.end_sec,
                    edit.layout,
                    settings.camera_rect,
                    edit.focus_x,
                    effective_title,
                    encode_cb,
                )
                .await?;

            // Keep local padded section & thumbs in sync if section is missing or doesn't cover the new range.
            let section_path = self.section_path_for_id(clip.id);
            let reused = self
                .try_reuse_existing_section(&clip, &section_path, edit.start_sec, edit.end_sec)
                .await;
            let section_range_update = if let Some((sec_info, sec_start)) = reused {
                if !times_unchanged || !self.thumb_path_for_id(clip.id).exists() {
                    let _ = self
                        .generate_thumb_from_section(
                            clip.id,
                            edit.start_sec,
                            edit.end_sec,
                            sec_start,
                            &section_path,
                            sec_info.duration_sec,
                        )
                        .await;
                }
                None
            } else {
                let (sec_start, sec_end) = compute_padded_section_range(
                    edit.start_sec,
                    edit.end_sec,
                    Some(info.duration_sec),
                    self.section_margin_sec,
                );
                if let Ok(sec_start) = slice_section(
                    &self.media,
                    &source_path,
                    &info,
                    &section_path,
                    sec_start,
                    sec_end,
                )
                .await
                {
                    if let Ok(sec_info) = self.media.probe(&section_path).await {
                        let _ = self
                            .generate_strip_from_section(
                                clip.id,
                                &section_path,
                                sec_info.duration_sec,
                            )
                            .await;
                        let _ = self
                            .generate_thumb_from_section(
                                clip.id,
                                edit.start_sec,
                                edit.end_sec,
                                sec_start,
                                &section_path,
                                sec_info.duration_sec,
                            )
                            .await;
                    }
                    Some((sec_start, sec_end))
                } else {
                    None
                }
            };

            return self.db.update_clip_after_recut(
                clip.id,
                edit.start_sec,
                edit.end_sec,
                edit.layout,
                edit.focus_x,
                clean_title.as_deref(),
                section_range_update,
            );
        }

        // Default mode: reuse stored 1080p section if it covers the new range (never downloads
        // again when the range is inside the stored section), else fetch a new padded section.
        let section_path = self.section_path_for_id(clip.id);
        let reused_section = self
            .try_reuse_existing_section(&clip, &section_path, edit.start_sec, edit.end_sec)
            .await;

        if let Some((sec_info, sec_start)) = reused_section {
            let (rel_start, rel_end) = compute_section_offsets(
                edit.start_sec,
                edit.end_sec,
                sec_start,
                sec_info.duration_sec,
            );
            let encode_cb = wrap_encode_progress(on_progress.take(), 0.0, 95.0);
            self.media
                .cut_clip_with_progress(
                    &section_path,
                    &sec_info,
                    &tmp_path,
                    &final_path,
                    rel_start,
                    rel_end,
                    edit.layout,
                    settings.camera_rect,
                    edit.focus_x,
                    effective_title,
                    encode_cb,
                )
                .await?;

            if !times_unchanged || !self.thumb_path_for_id(clip.id).exists() {
                if let Err(err) = self
                    .generate_thumb_from_section(
                        clip.id,
                        edit.start_sec,
                        edit.end_sec,
                        sec_start,
                        &section_path,
                        sec_info.duration_sec,
                    )
                    .await
                {
                    warn!(clip_id, error = %err, "Yeniden kesim sonrası küçük resim oluşturulamadı");
                }
            }

            return self.db.update_clip_after_recut(
                clip.id,
                edit.start_sec,
                edit.end_sec,
                edit.layout,
                edit.focus_x,
                clean_title.as_deref(),
                None,
            );
        }

        // Fetch a new padded section into data/work/... temp, cut into tmp clip first (old clip stays playable),
        // then atomically replace both the section file and clip file.
        if let Some(cb) = on_progress.as_mut() {
            cb(5.0, "Yeni bölüm indiriliyor".to_string());
        }
        let (sec_start, sec_end) = compute_padded_section_range(
            edit.start_sec,
            edit.end_sec,
            video_duration,
            self.section_margin_sec,
        );
        let (tmp_section_path, sec_info, sec_start) = self
            .fetch_and_verify_section(&recording, clip.id, sec_start, sec_end)
            .await?;

        let (rel_start, rel_end) = compute_section_offsets(
            edit.start_sec,
            edit.end_sec,
            sec_start,
            sec_info.duration_sec,
        );

        let encode_cb = wrap_encode_progress(on_progress.take(), 30.0, 95.0);
        let cut_res = self
            .media
            .cut_clip_with_progress(
                &tmp_section_path,
                &sec_info,
                &tmp_path,
                &final_path,
                rel_start,
                rel_end,
                edit.layout,
                settings.camera_rect,
                edit.focus_x,
                effective_title,
                encode_cb,
            )
            .await;

        if let Err(err) = cut_res {
            let _ = tokio::fs::remove_file(&tmp_section_path).await;
            return Err(err);
        }

        if let Some(parent) = section_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::rename(&tmp_section_path, &section_path).await?;

        // Section changed -> regenerate both strip and thumb.
        if let Err(err) = self
            .generate_strip_from_section(clip.id, &section_path, sec_info.duration_sec)
            .await
        {
            warn!(clip_id, error = %err, "Yeni bölüm için film şeridi oluşturulamadı");
        }
        if let Err(err) = self
            .generate_thumb_from_section(
                clip.id,
                edit.start_sec,
                edit.end_sec,
                sec_start,
                &section_path,
                sec_info.duration_sec,
            )
            .await
        {
            warn!(clip_id, error = %err, "Yeni bölüm için küçük resim oluşturulamadı");
        }

        self.db.update_clip_after_recut(
            clip.id,
            edit.start_sec,
            edit.end_sec,
            edit.layout,
            edit.focus_x,
            clean_title.as_deref(),
            Some((sec_start, sec_end)),
        )
    }

    pub async fn delete_clip(&self, clip_id: i64) -> Result<()> {
        let _guard = self.recut_lock.lock().await;

        let existed = self.db.delete_clip(clip_id)?;
        if !existed {
            return Err(CoreError::NotFound(format!(
                "Klip bulunamadı (id={clip_id})."
            )));
        }

        let clip_path = self.clip_path_for_id(clip_id);
        remove_file_if_exists(&clip_path).await?;

        let section_path = self.section_path_for_id(clip_id);
        remove_file_if_exists(&section_path).await?;

        let thumb_path = self.thumb_path_for_id(clip_id);
        remove_file_if_exists(&thumb_path).await?;

        let strip_path = self.strip_path_for_id(clip_id);
        remove_file_if_exists(&strip_path).await?;

        Ok(())
    }

    // ---- Progress API ----

    pub fn subscribe_progress(&self) -> broadcast::Receiver<ProgressEvent> {
        self.progress_tx.subscribe()
    }

    pub fn current_progress(&self) -> Option<ProgressEvent> {
        self.latest_progress.read().ok().and_then(|g| g.clone())
    }

    // ---- Scanning & Pipeline Execution ----

    /// Scans the configured Kick channel once and updates the database.
    /// A failed scan leaves the database completely unchanged.
    pub async fn scan_channel(&self) -> Result<ScanResult> {
        let settings = self.db.get_settings()?;
        let entries = self.kick.list_recordings(&settings.channel).await?;
        let scan_result = self.db.apply_scan(&settings.channel, &entries)?;
        if scan_result.enqueued > 0 {
            self.work_notify.notify_one();
        }
        Ok(scan_result)
    }

    /// Processes at most one recording (resuming an active job first, or claiming the oldest queued job).
    /// Returns `Ok(None)` when no job is pending.
    pub async fn process_next_job(&self) -> Result<Option<Recording>> {
        let _guard = self.job_lock.lock().await;

        let Some((recording, start_step)) = self.db.claim_next_job()? else {
            return Ok(None);
        };

        info!(
            recording_id = recording.id,
            kick_id = %recording.kick_id,
            step = start_step.as_str(),
            "Yayın işlenmeye başlandı"
        );

        let mut current_step = start_step;
        let run_res = self.run_pipeline_steps(&recording, &mut current_step).await;

        if let Err(err) = run_res {
            let msg = err.to_string();
            if self.is_low_disk() {
                self.cleanup_work_dir(recording.id).await;
            }
            error!(
                recording_id = recording.id,
                step = current_step.as_str(),
                error = %msg,
                "Yayın işlenirken hata oluştu"
            );
            self.db
                .mark_recording_failed(recording.id, current_step, &msg)?;
            self.emit_progress(recording.id, RecordingStatus::Failed, 0.0, msg);
        }

        self.db.get_recording(recording.id)
    }

    /// Continuously runs the single-job worker loop until `shutdown` signals `true`.
    /// Shutdown cancels any in-flight job immediately so the process exits cleanly
    /// while leaving DB state resumable.
    pub async fn run_worker_loop(&self, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                break;
            }

            let job_outcome = tokio::select! {
                res = self.process_next_job() => Some(res),
                _ = wait_for_shutdown(&mut shutdown) => None,
            };

            match job_outcome {
                None => break,
                Some(Ok(Some(_))) => continue,
                Some(Ok(None)) => {}
                Some(Err(err)) => {
                    error!(error = %err, "İşçi döngüsünde beklenmeyen hata");
                }
            }

            tokio::select! {
                _ = self.work_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                _ = wait_for_shutdown(&mut shutdown) => break,
            }
        }
    }

    /// Continuously scans the configured channel on the configured poll interval until `shutdown` signals `true`.
    /// Shutdown cancels any in-flight scan immediately.
    pub async fn run_scanner_loop(&self, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                break;
            }

            let scan_outcome = tokio::select! {
                res = self.scan_channel() => Some(res),
                _ = wait_for_shutdown(&mut shutdown) => None,
            };

            match scan_outcome {
                None => break,
                Some(Err(err)) => {
                    warn!(error = %err, "Kanal taraması başarısız oldu");
                }
                Some(Ok(_)) => {}
            }

            let wait_sec = self
                .db
                .get_settings()
                .map(|s| s.poll_interval_sec)
                .unwrap_or(180);

            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(wait_sec)) => {}
                _ = wait_for_shutdown(&mut shutdown) => break,
            }
        }
    }

    async fn run_pipeline_steps(
        &self,
        recording: &Recording,
        current_step: &mut PipelineStep,
    ) -> Result<()> {
        if *current_step == PipelineStep::Downloading {
            self.step_download(recording).await?;
            *current_step = PipelineStep::Analyzing;
        }

        if *current_step == PipelineStep::Analyzing {
            // If source video is missing at analyzing, fall back to downloading while
            // keeping stored analysis chunks and clips intact.
            let source_path = self.video_path_for_id(recording.id);
            if !self.is_low_disk() && !source_path.exists() {
                warn!(
                    recording_id = recording.id,
                    "Analiz adımında kaynak video eksik, indirme adımına geri dönülüyor"
                );
                self.db.fallback_to_downloading(recording.id)?;
                self.emit_progress(
                    recording.id,
                    RecordingStatus::Downloading,
                    0.0,
                    "Kaynak video eksik, yeniden indiriliyor".to_string(),
                );
                *current_step = PipelineStep::Downloading;
                self.step_download(recording).await?;
                *current_step = PipelineStep::Analyzing;
            }

            let has_clips = self.step_analyze(recording).await?;
            if !has_clips {
                self.cleanup_work_dir(recording.id).await;
                self.emit_progress(
                    recording.id,
                    RecordingStatus::Done,
                    100.0,
                    "Tamamlandı (uygun klip bulunamadı)".to_string(),
                );
                return Ok(());
            }
            *current_step = PipelineStep::Cutting;
        }

        if *current_step == PipelineStep::Cutting {
            if self.is_low_disk() {
                return self.finish_without_cutting(recording).await;
            }
            self.step_cut(recording).await?;
        }

        Ok(())
    }

    async fn step_download(&self, recording: &Recording) -> Result<()> {
        let final_path = self.video_path_for_id(recording.id);
        let existing_info = if !self.is_low_disk() && final_path.exists() {
            self.media.probe(&final_path).await.ok()
        } else {
            None
        };
        if let Some(info) = existing_info {
            info!(
                recording_id = recording.id,
                "Video zaten indirilmiş, indirme adımı atlanıyor"
            );
            self.db
                .mark_download_complete(recording.id, info.duration_sec)?;
            self.emit_progress(
                recording.id,
                RecordingStatus::Analyzing,
                0.0,
                "İndirme mevcut, analize geçiliyor".to_string(),
            );
            return Ok(());
        }

        if recording.availability == "subscriber_only" {
            return Err(CoreError::SubscriberOnly);
        }
        if recording.availability == "private" {
            return Err(CoreError::PrivateRecording);
        }

        if self.is_low_disk() {
            let duration = recording
                .duration_sec
                .filter(|d| d.is_finite() && *d > 0.0)
                .ok_or_else(|| {
                    CoreError::InvalidState(
                        "Kick bu yayının süresini henüz bildirmedi. Biraz sonra tekrar dene."
                            .to_string(),
                    )
                })?;
            self.db.mark_download_complete(recording.id, duration)?;
            return Ok(());
        }

        let settings = self.db.get_settings()?;
        let videos_dir = self.data_dir.join("videos");
        ensure_disk_space_for_mode(
            &*self.disk,
            &videos_dir,
            recording.duration_sec,
            settings.full_hd_download,
        )?;

        self.emit_and_store_progress(
            recording.id,
            RecordingStatus::Downloading,
            0.0,
            "Video indiriliyor",
        )?;

        let tmp_path = self.video_tmp_path_for_id(recording.id);
        let db = self.db.clone();
        let tx = self.progress_tx.clone();
        let latest = self.latest_progress.clone();
        let rec_id = recording.id;
        let last_reported = Arc::new(AtomicU64::new(0));

        let on_progress = Box::new(move |pct: f64| {
            let rounded = pct.clamp(0.0, 100.0).floor() as u64;
            let prev = last_reported.swap(rounded, Ordering::Relaxed);
            if rounded != prev {
                let msg = format!("Video indiriliyor (%{rounded})");
                let _ = db.update_progress(rec_id, RecordingStatus::Downloading, pct, &msg);
                let evt = ProgressEvent {
                    recording_id: rec_id,
                    status: RecordingStatus::Downloading,
                    percent: pct,
                    message: msg,
                };
                if let Ok(mut guard) = latest.write() {
                    *guard = Some(evt.clone());
                }
                let _ = tx.send(evt);
            }
        });

        self.kick
            .download_recording(
                &recording.channel,
                &recording.kick_id,
                &tmp_path,
                settings.full_hd_download,
                on_progress,
            )
            .await?;

        if !tmp_path.exists() {
            return Err(CoreError::Internal(
                "İndirme tamamlandı ancak geçici video dosyası bulunamadı.".to_string(),
            ));
        }

        let info = self.media.probe(&tmp_path).await?;
        tokio::fs::rename(&tmp_path, &final_path).await?;
        self.db
            .mark_download_complete(recording.id, info.duration_sec)?;

        self.emit_progress(
            recording.id,
            RecordingStatus::Analyzing,
            0.0,
            "İndirme tamamlandı, analize geçiliyor".to_string(),
        );
        Ok(())
    }

    async fn step_analyze(&self, recording: &Recording) -> Result<bool> {
        let settings = self.db.get_settings()?;

        // Honor any persisted quota pause surviving a restart before running agy.
        if settings.analysis_backend == AnalysisBackend::Agy {
            let latest_rec = self.db.get_recording(recording.id)?;
            if let Some(resume_unix) = latest_rec.and_then(|r| r.quota_resume_at) {
                if let Some(resume_at) = DateTime::<Utc>::from_timestamp(resume_unix, 0) {
                    let now = Utc::now();
                    if resume_at > now {
                        let msg = format_quota_pause_message(resume_at);
                        let pct = recording.progress_percent;
                        self.db
                            .set_quota_pause(recording.id, resume_unix, pct, &msg)?;
                        self.emit_progress(recording.id, RecordingStatus::Analyzing, pct, msg);
                        if let Ok(wait_dur) = (resume_at - now).to_std() {
                            tokio::time::sleep(wait_dur).await;
                        }
                    }
                }
                self.db.clear_quota_pause(recording.id)?;
            }
        }

        let source_path = self.video_path_for_id(recording.id);
        // None in low-disk mode: there each piece is downloaded on its own.
        let source_info = if self.is_low_disk() {
            None
        } else if source_path.exists() {
            Some(self.media.probe(&source_path).await?)
        } else {
            return Err(CoreError::NotFound(
                "Analiz edilecek kaynak video dosyası bulunamadı.".to_string(),
            ));
        };
        let video_duration_sec = match &source_info {
            Some(info) => info.duration_sec,
            None => self
                .db
                .get_recording(recording.id)?
                .and_then(|r| r.duration_sec)
                .unwrap_or(0.0),
        };
        let chunks = plan_chunks_with_params(
            video_duration_sec,
            self.chunk_duration_sec,
            self.chunk_overlap_sec,
        );

        let existing = self.db.load_analysis_chunks(recording.id)?;
        let mut completed_map: HashMap<u32, Vec<ClipCandidate>> = existing
            .into_iter()
            .map(|c| (c.chunk_index, c.candidates))
            .collect();

        let total_chunks = chunks.len();
        let all_done = chunks
            .iter()
            .all(|chunk| completed_map.contains_key(&chunk.index));

        if !all_done {
            let analyzer = match settings.analysis_backend {
                AnalysisBackend::Agy => &self.agy_analyzer,
                AnalysisBackend::GeminiApi => &self.gemini_analyzer,
            };
            analyzer.preflight(&settings).await?;
            let backend_label = match settings.analysis_backend {
                AnalysisBackend::Agy => "Antigravity (agy)",
                AnalysisBackend::GeminiApi => "Gemini API",
            };
            let rec_work_dir = self.work_dir_for_id(recording.id);
            tokio::fs::create_dir_all(&rec_work_dir).await?;

            for (pos, chunk) in chunks.iter().enumerate() {
                if completed_map.contains_key(&chunk.index) {
                    info!(
                        recording_id = recording.id,
                        chunk_index = chunk.index,
                        "Analiz parçası zaten tamamlanmış, atlanıyor"
                    );
                    continue;
                }

                let pct = 5.0 + (90.0 * (pos as f64) / (total_chunks.max(1) as f64));
                let chunk_dir = self.agy_chunk_dir_for_id(recording.id, chunk.index);
                let part_path = chunk_dir.join("part.mp4");

                if !part_path.exists()
                    || (source_info.is_none()
                        && !self.piece_path(recording.id, chunk.index).exists())
                {
                    self.emit_and_store_progress(
                        recording.id,
                        RecordingStatus::Analyzing,
                        pct,
                        &format!("Bölüm {}/{total_chunks} hazırlanıyor", pos + 1),
                    )?;

                    // Keep chunk_dir clean so it contains ONLY part.mp4.
                    if chunk_dir.exists() {
                        let _ = tokio::fs::remove_dir_all(&chunk_dir).await;
                    }
                    tokio::fs::create_dir_all(&chunk_dir).await?;

                    if let Some(info) = &source_info {
                        let tmp_part =
                            rec_work_dir.join(format!("part_{:04}.tmp.mp4", chunk.index));
                        self.media
                            .encode_analysis_part(
                                &source_path,
                                info,
                                &tmp_part,
                                &part_path,
                                chunk.start_sec,
                                chunk.duration_sec(),
                            )
                            .await?;
                    } else {
                        self.fetch_analysis_piece(recording, *chunk, &part_path)
                            .await?;
                    }
                }

                let part_info = self.media.probe(&part_path).await?;

                loop {
                    self.emit_and_store_progress(
                        recording.id,
                        RecordingStatus::Analyzing,
                        pct,
                        &format!(
                            "Bölüm {}/{total_chunks} {backend_label} ile analiz ediliyor",
                            pos + 1
                        ),
                    )?;

                    let input = AnalysisChunkInput {
                        recording_id: recording.id,
                        part_file: &part_path,
                        work_dir: &chunk_dir,
                        schema_dir: &rec_work_dir,
                        chunk: *chunk,
                        part_duration_sec: part_info.duration_sec,
                        video_duration_sec,
                        settings: &settings,
                    };

                    match analyzer.analyze_chunk(input).await? {
                        ChunkAnalysisOutcome::Candidates(candidates) => {
                            self.db.save_analysis_chunk(
                                recording.id,
                                chunk.index,
                                chunk.start_sec,
                                chunk.end_sec,
                                &candidates,
                            )?;
                            if source_info.is_none() {
                                self.finish_piece(recording, *chunk, &candidates).await;
                            }
                            completed_map.insert(chunk.index, candidates);
                            // Clean up completed chunk directory to free disk space.
                            let _ = tokio::fs::remove_dir_all(&chunk_dir).await;
                            break;
                        }
                        ChunkAnalysisOutcome::QuotaPaused { resume_at } => {
                            let resume_unix = resume_at.timestamp()
                                + i64::from(resume_at.timestamp_subsec_nanos() > 0);
                            let msg = format_quota_pause_message(resume_at);
                            warn!(
                                recording_id = recording.id,
                                chunk_index = chunk.index,
                                resume_at = %resume_at.to_rfc3339(),
                                "Antigravity kotası doldu, bekleniyor"
                            );
                            self.db
                                .set_quota_pause(recording.id, resume_unix, pct, &msg)?;
                            self.emit_progress(recording.id, RecordingStatus::Analyzing, pct, msg);

                            let now = Utc::now();
                            if resume_at > now {
                                if let Ok(wait_dur) = (resume_at - now).to_std() {
                                    tokio::time::sleep(wait_dur).await;
                                }
                            }
                            self.db.clear_quota_pause(recording.id)?;
                        }
                    }
                }
            }
        }

        let mut all_candidates = Vec::new();
        for chunk in &chunks {
            if let Some(list) = completed_map.remove(&chunk.index) {
                all_candidates.extend(list);
            }
        }

        let deduped = dedupe_candidates(all_candidates);
        let clips = self
            .db
            .finish_analysis(recording.id, &deduped, settings.default_layout)?;

        Ok(!clips.is_empty())
    }

    async fn step_cut(&self, recording: &Recording) -> Result<()> {
        let settings = self.db.get_settings()?;
        let latest_rec = self
            .db
            .get_recording(recording.id)?
            .unwrap_or_else(|| recording.clone());

        let full_hd_source = if settings.full_hd_download {
            let source_path = self.video_path_for_id(recording.id);
            if !source_path.exists() {
                return Err(CoreError::NotFound(
                    "Kesilecek kaynak video dosyası bulunamadı.".to_string(),
                ));
            }
            let info = self.media.probe(&source_path).await?;
            Some((source_path, info))
        } else {
            None
        };

        let clip_ids: Vec<i64> = self
            .db
            .list_clips(Some(recording.id))?
            .into_iter()
            .map(|c| c.id)
            .collect();
        let total = clip_ids.len();

        let download_sem = Arc::new(Semaphore::new(MAX_PARALLEL_SECTION_DOWNLOADS));
        let mut prefetch_pool = if full_hd_source.is_none() {
            self.spawn_section_prefetches(&latest_rec, &clip_ids, download_sem.clone())
        } else {
            PrefetchPool::default()
        };

        for (idx, &clip_id) in clip_ids.iter().enumerate() {
            // Await prefetch for this clip before acquiring recut_lock so concurrent
            // delete/edit operations are never blocked behind a background download.
            let prefetched_for_this = match prefetch_pool.take(clip_id) {
                Some(pending) => Some(pending.await_result().await?),
                None => None,
            };

            // Take recut_lock per clip and re-read from DB so concurrent edits/deletes are never overwritten.
            let _recut_guard = self.recut_lock.lock().await;

            let Some(clip) = self.db.get_clip(clip_id)? else {
                info!(clip_id, "Klip kesim sırasında silinmiş, atlanıyor");
                cleanup_prefetched_temp(prefetched_for_this).await;
                continue;
            };

            let final_path = self.clip_path_for_id(clip.id);
            if clip.cut_done && final_path.exists() {
                info!(clip_id = clip.id, "Klip zaten kesilmiş, atlanıyor");
                cleanup_prefetched_temp(prefetched_for_this).await;
                continue;
            }

            let pct = if total == 0 {
                100.0
            } else {
                (100.0 * (idx as f64)) / (total as f64)
            };
            self.emit_and_store_progress(
                recording.id,
                RecordingStatus::Cutting,
                pct,
                &format!("Klip kesiliyor ({}/{total})", idx + 1),
            )?;

            let tmp_path = self.clip_tmp_path_for_id(clip.id);

            if let Some((ref source_path, ref source_info)) = full_hd_source {
                cleanup_prefetched_temp(prefetched_for_this).await;

                // Slice a padded faststart section locally so /source, /thumb, /strip, and "Paylı indir" work.
                let section_path = self.section_path_for_id(clip.id);
                let (sec_start, sec_end) = compute_padded_section_range(
                    automatic_section_anchor(&clip),
                    clip.end_sec,
                    Some(source_info.duration_sec),
                    self.section_margin_sec,
                );
                let (sec_info, sec_start) = match slice_section(
                    &self.media,
                    source_path,
                    source_info,
                    &section_path,
                    sec_start,
                    sec_end,
                )
                .await
                {
                    Ok(actual_start) => {
                        self.db
                            .update_clip_section(clip.id, actual_start, sec_end)?;
                        (self.media.probe(&section_path).await.ok(), actual_start)
                    }
                    Err(err) => {
                        warn!(clip_id = clip.id, error = %err, "Yerel paylı bölüm kesilemedi");
                        (None, sec_start)
                    }
                };

                let (cut_source, cut_info, cut_rel_start, cut_rel_end, cut_base_start) =
                    if let Some(ref si) = sec_info {
                        let (rs, re) = compute_section_offsets(
                            clip.start_sec,
                            clip.end_sec,
                            sec_start,
                            si.duration_sec,
                        );
                        (section_path.as_path(), si, rs, re, sec_start)
                    } else {
                        (
                            source_path.as_path(),
                            source_info,
                            clip.start_sec,
                            clip.end_sec,
                            0.0,
                        )
                    };

                let real_clip_start = if clip.layout == ClipLayout::Wide {
                    let actual_rel = self
                        .media
                        .cut_wide_auto(
                            cut_source,
                            cut_info,
                            &tmp_path,
                            &final_path,
                            cut_rel_start,
                            cut_rel_end,
                        )
                        .await?;
                    let real_start =
                        (cut_base_start + actual_rel).clamp(0.0, (clip.end_sec - 0.1).max(0.0));
                    self.db.mark_clip_cut_done_with_start(clip.id, real_start)?;
                    real_start
                } else {
                    self.media
                        .cut_clip(
                            cut_source,
                            cut_info,
                            &tmp_path,
                            &final_path,
                            cut_rel_start,
                            cut_rel_end,
                            clip.layout,
                            settings.camera_rect,
                            clip.focus_x,
                            &clip.title,
                        )
                        .await?;
                    self.db.mark_clip_cut_done(clip.id)?;
                    clip.start_sec
                };

                if let Some(ref si) = sec_info {
                    self.generate_thumbs_best_effort(
                        clip.id,
                        real_clip_start,
                        clip.end_sec,
                        sec_start,
                        &section_path,
                        si.duration_sec,
                    )
                    .await;
                }
            } else {
                let section_path = self.section_path_for_id(clip.id);
                let (sec_info, sec_start) = match self
                    .try_reuse_existing_section(&clip, &section_path, clip.start_sec, clip.end_sec)
                    .await
                {
                    Some(reused) => {
                        cleanup_prefetched_temp(prefetched_for_this).await;
                        reused
                    }
                    None => {
                        let usable_prefetched = match prefetched_for_this {
                            Some(prefetched) => match prefetched.result {
                                Ok((tmp_section, sec_info, actual_start)) => {
                                    let covers_current = clip.start_sec + 1e-3
                                        >= prefetched.sec_start
                                        && clip.end_sec <= prefetched.sec_end + 1e-3
                                        && (clip.end_sec - actual_start)
                                            <= sec_info.duration_sec + 0.5;
                                    if covers_current {
                                        Some((
                                            tmp_section,
                                            sec_info,
                                            actual_start,
                                            prefetched.sec_end,
                                        ))
                                    } else {
                                        let _ = remove_file_if_exists(&tmp_section).await;
                                        None
                                    }
                                }
                                Err(err) => {
                                    prefetch_pool.abort_all().await;
                                    return Err(err);
                                }
                            },
                            None => None,
                        };

                        let (tmp_section, sec_info, sec_start, sec_end) = match usable_prefetched {
                            Some(ready) => ready,
                            None => {
                                let _permit =
                                    download_sem.clone().acquire_owned().await.map_err(|_| {
                                        CoreError::Internal("İndirme semaforu kapandı.".to_string())
                                    })?;
                                let (sec_start, sec_end) = compute_padded_section_range(
                                    automatic_section_anchor(&clip),
                                    clip.end_sec,
                                    latest_rec.duration_sec,
                                    self.section_margin_sec,
                                );
                                let res = self
                                    .fetch_and_verify_section(
                                        &latest_rec,
                                        clip.id,
                                        sec_start,
                                        sec_end,
                                    )
                                    .await;
                                let (tmp_section, sec_info, sec_start) = match res {
                                    Ok(v) => v,
                                    Err(err) => {
                                        prefetch_pool.abort_all().await;
                                        return Err(err);
                                    }
                                };
                                (tmp_section, sec_info, sec_start, sec_end)
                            }
                        };

                        if let Some(parent) = section_path.parent() {
                            tokio::fs::create_dir_all(parent).await?;
                        }
                        tokio::fs::rename(&tmp_section, &section_path).await?;
                        self.db.update_clip_section(clip.id, sec_start, sec_end)?;
                        (sec_info, sec_start)
                    }
                };

                let (rel_start, rel_end) = compute_section_offsets(
                    clip.start_sec,
                    clip.end_sec,
                    sec_start,
                    sec_info.duration_sec,
                );

                let cut_res: Result<f64> = if clip.layout == ClipLayout::Wide {
                    match self
                        .media
                        .cut_wide_auto(
                            &section_path,
                            &sec_info,
                            &tmp_path,
                            &final_path,
                            rel_start,
                            rel_end,
                        )
                        .await
                    {
                        Ok(actual_rel_start) => {
                            let real_start = (sec_start + actual_rel_start)
                                .clamp(0.0, (clip.end_sec - 0.1).max(0.0));
                            self.db.mark_clip_cut_done_with_start(clip.id, real_start)?;
                            Ok(real_start)
                        }
                        Err(err) => Err(err),
                    }
                } else {
                    match self
                        .media
                        .cut_clip(
                            &section_path,
                            &sec_info,
                            &tmp_path,
                            &final_path,
                            rel_start,
                            rel_end,
                            clip.layout,
                            settings.camera_rect,
                            clip.focus_x,
                            &clip.title,
                        )
                        .await
                    {
                        Ok(()) => {
                            self.db.mark_clip_cut_done(clip.id)?;
                            Ok(clip.start_sec)
                        }
                        Err(err) => Err(err),
                    }
                };

                let real_clip_start = match cut_res {
                    Ok(s) => s,
                    Err(err) => {
                        prefetch_pool.abort_all().await;
                        return Err(err);
                    }
                };

                self.generate_thumbs_best_effort(
                    clip.id,
                    real_clip_start,
                    clip.end_sec,
                    sec_start,
                    &section_path,
                    sec_info.duration_sec,
                )
                .await;
            }
        }

        prefetch_pool.abort_all().await;

        self.cleanup_work_dir(recording.id).await;
        let remaining_count = self.db.list_clips(Some(recording.id))?.len();
        let done_msg = format!("Tamamlandı ({remaining_count} klip)");
        self.db.mark_recording_done(recording.id, &done_msg)?;
        self.emit_progress(recording.id, RecordingStatus::Done, 100.0, done_msg);
        Ok(())
    }

    fn spawn_section_prefetches(
        &self,
        recording: &Recording,
        clip_ids: &[i64],
        semaphore: Arc<Semaphore>,
    ) -> PrefetchPool {
        let mut pool = PrefetchPool::default();
        for &clip_id in clip_ids {
            let Ok(Some(clip)) = self.db.get_clip(clip_id) else {
                continue;
            };
            if clip.cut_done && self.clip_path_for_id(clip.id).exists() {
                continue;
            }
            let sec_path = self.section_path_for_id(clip.id);
            if let (Some(ss), Some(se)) = (clip.section_start_sec, clip.section_end_sec) {
                if sec_path.exists() && clip.start_sec + 1e-3 >= ss && clip.end_sec <= se + 1e-3 {
                    continue;
                }
            }

            let (sec_start, sec_end) = compute_padded_section_range(
                automatic_section_anchor(&clip),
                clip.end_sec,
                recording.duration_sec,
                self.section_margin_sec,
            );
            let kick = self.kick.clone();
            let media = self.media.clone();
            let work_dir = self.work_dir_for_id(recording.id);
            let recut_nonce = self.recut_nonce.clone();
            let channel = recording.channel.clone();
            let kick_id = recording.kick_id.clone();
            let sem = semaphore.clone();

            let handle = tokio::spawn(async move {
                let _permit = match sem.acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => {
                        return PrefetchedSection {
                            sec_start,
                            sec_end,
                            result: Err(CoreError::Internal(
                                "İndirme semaforu kapandı.".to_string(),
                            )),
                        };
                    }
                };
                let result = fetch_and_verify_section_inner(
                    &*kick,
                    &media,
                    &work_dir,
                    &recut_nonce,
                    &channel,
                    &kick_id,
                    clip_id,
                    sec_start,
                    sec_end,
                )
                .await;
                PrefetchedSection {
                    sec_start,
                    sec_end,
                    result,
                }
            });

            pool.insert(
                clip_id,
                PendingPrefetch {
                    handle: Some(handle),
                },
            );
        }
        pool
    }

    async fn resolve_video_duration(&self, recording: &Recording) -> Option<f64> {
        match recording.duration_sec.filter(|d| d.is_finite() && *d > 0.0) {
            Some(d) => Some(d),
            None => {
                let source_path = self.video_path_for_id(recording.id);
                if source_path.exists() {
                    self.media
                        .probe(&source_path)
                        .await
                        .ok()
                        .map(|i| i.duration_sec)
                } else {
                    None
                }
            }
        }
    }

    async fn generate_thumbs_best_effort(
        &self,
        clip_id: i64,
        clip_start: f64,
        clip_end: f64,
        sec_start: f64,
        section_path: &Path,
        sec_duration: f64,
    ) {
        if let Err(err) = self
            .generate_thumb_from_section(
                clip_id,
                clip_start,
                clip_end,
                sec_start,
                section_path,
                sec_duration,
            )
            .await
        {
            warn!(clip_id, error = %err, "Klip küçük resmi oluşturulamadı");
        }
        if let Err(err) = self
            .generate_strip_from_section(clip_id, section_path, sec_duration)
            .await
        {
            warn!(clip_id, error = %err, "Klip film şeridi oluşturulamadı");
        }
    }

    async fn generate_thumb_from_section(
        &self,
        clip_id: i64,
        clip_start: f64,
        clip_end: f64,
        sec_start: f64,
        section_path: &Path,
        sec_duration: f64,
    ) -> Result<()> {
        let clip_40_abs = clip_start + 0.4 * (clip_end - clip_start).max(0.0);
        let offset = (clip_40_abs - sec_start).clamp(0.0, (sec_duration - 0.05).max(0.0));
        let thumb_path = self.thumb_path_for_id(clip_id);
        self.media
            .generate_thumbnail(section_path, offset, &thumb_path)
            .await
    }

    async fn generate_strip_from_section(
        &self,
        clip_id: i64,
        section_path: &Path,
        sec_duration: f64,
    ) -> Result<()> {
        let strip_path = self.strip_path_for_id(clip_id);
        self.media
            .generate_filmstrip(section_path, sec_duration, &strip_path)
            .await
    }

    async fn try_reuse_existing_section(
        &self,
        clip: &Clip,
        section_path: &Path,
        target_start: f64,
        target_end: f64,
    ) -> Option<(MediaInfo, f64)> {
        let (sec_start, sec_end) = (clip.section_start_sec?, clip.section_end_sec?);
        if !section_path.exists() {
            return None;
        }
        let times_unchanged = (target_start - clip.start_sec).abs() <= 1e-3
            && (target_end - clip.end_sec).abs() <= 1e-3;
        if !times_unchanged && (target_start + 1e-3 < sec_start || target_end > sec_end + 1e-3) {
            return None;
        }
        let info = self.media.probe(section_path).await.ok()?;
        if !times_unchanged {
            let needed_end_rel = target_end - sec_start;
            if needed_end_rel > info.duration_sec + 0.5 {
                return None;
            }
        }
        Some((info, sec_start))
    }

    /// Fetches a 1080p section into `data/work/...` temp file, verifies its duration
    /// is within 2 s of the requested range, and remuxes with `-c copy -movflags +faststart`.
    /// On mismatch, refetches once then returns error.
    async fn fetch_and_verify_section(
        &self,
        recording: &Recording,
        clip_id: i64,
        section_start: f64,
        section_end: f64,
    ) -> Result<(PathBuf, MediaInfo, f64)> {
        let work_dir = self.work_dir_for_id(recording.id);
        fetch_and_verify_section_inner(
            &*self.kick,
            &self.media,
            &work_dir,
            &self.recut_nonce,
            &recording.channel,
            &recording.kick_id,
            clip_id,
            section_start,
            section_end,
        )
        .await
    }

    async fn cleanup_work_dir(&self, recording_id: i64) {
        let dir = self.work_dir_for_id(recording_id);
        if dir.exists() {
            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
    }

    fn emit_and_store_progress(
        &self,
        recording_id: i64,
        status: RecordingStatus,
        percent: f64,
        message: &str,
    ) -> Result<()> {
        self.db
            .update_progress(recording_id, status, percent, message)?;
        self.emit_progress(recording_id, status, percent, message.to_string());
        Ok(())
    }

    fn emit_progress(
        &self,
        recording_id: i64,
        status: RecordingStatus,
        percent: f64,
        message: String,
    ) {
        let evt = ProgressEvent {
            recording_id,
            status,
            percent,
            message,
        };
        if let Ok(mut guard) = self.latest_progress.write() {
            *guard = Some(evt.clone());
        }
        let _ = self.progress_tx.send(evt);
    }

    /// Where clip and section files are. Files of the normal mode are never in the cache.
    fn media_dir(&self) -> PathBuf {
        if self.is_low_disk() {
            self.data_dir.join("cache")
        } else {
            self.data_dir.clone()
        }
    }

    fn video_path_for_id(&self, recording_id: i64) -> PathBuf {
        self.data_dir
            .join("videos")
            .join(format!("{recording_id}.mp4"))
    }

    fn video_tmp_path_for_id(&self, recording_id: i64) -> PathBuf {
        self.data_dir
            .join("videos")
            .join(format!("{recording_id}.tmp.mp4"))
    }

    fn work_dir_for_id(&self, recording_id: i64) -> PathBuf {
        self.data_dir.join("work").join(recording_id.to_string())
    }

    fn agy_chunk_dir_for_id(&self, recording_id: i64, chunk_index: u32) -> PathBuf {
        self.work_dir_for_id(recording_id)
            .join(format!("agy_{chunk_index}"))
    }

    fn clip_path_for_id(&self, clip_id: i64) -> PathBuf {
        self.media_dir()
            .join("clips")
            .join(format!("{clip_id}.mp4"))
    }

    fn clip_tmp_path_for_id(&self, clip_id: i64) -> PathBuf {
        self.data_dir
            .join("clips")
            .join(format!("{clip_id}.tmp.mp4"))
    }

    fn section_path_for_id(&self, clip_id: i64) -> PathBuf {
        self.media_dir()
            .join("sections")
            .join(format!("{clip_id}.mp4"))
    }

    fn thumb_path_for_id(&self, clip_id: i64) -> PathBuf {
        self.data_dir.join("thumbs").join(format!("{clip_id}.jpg"))
    }

    fn strip_path_for_id(&self, clip_id: i64) -> PathBuf {
        self.data_dir
            .join("thumbs")
            .join(format!("{clip_id}_strip.jpg"))
    }
}

struct PrefetchedSection {
    sec_start: f64,
    sec_end: f64,
    result: Result<(PathBuf, MediaInfo, f64)>,
}

struct PendingPrefetch {
    handle: Option<tokio::task::JoinHandle<PrefetchedSection>>,
}

impl PendingPrefetch {
    async fn await_result(mut self) -> Result<PrefetchedSection> {
        let handle = self
            .handle
            .take()
            .ok_or_else(|| CoreError::Internal("Ön indirme görevi bulunamadı.".to_string()))?;
        handle.await.map_err(|e| {
            CoreError::Internal(format!(
                "Ön indirme görevi beklenmedik şekilde sonlandı: {e}"
            ))
        })
    }

    async fn abort_and_wait(mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
            if let Ok(prefetched) = handle.await {
                cleanup_prefetched_temp(Some(prefetched)).await;
            }
        }
    }
}

impl Drop for PendingPrefetch {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

#[derive(Default)]
struct PrefetchPool {
    tasks: HashMap<i64, PendingPrefetch>,
}

impl PrefetchPool {
    fn insert(&mut self, clip_id: i64, task: PendingPrefetch) {
        self.tasks.insert(clip_id, task);
    }

    fn take(&mut self, clip_id: i64) -> Option<PendingPrefetch> {
        self.tasks.remove(&clip_id)
    }

    async fn abort_all(&mut self) {
        let drained: Vec<PendingPrefetch> = self.tasks.drain().map(|(_, t)| t).collect();
        for task in drained {
            task.abort_and_wait().await;
        }
    }
}

async fn cleanup_prefetched_temp(prefetched: Option<PrefetchedSection>) {
    if let Some(PrefetchedSection {
        result: Ok((tmp_path, _, _)),
        ..
    }) = prefetched
    {
        let _ = remove_file_if_exists(&tmp_path).await;
    }
}

fn wrap_encode_progress(
    on_progress: Option<RecutProgressFn>,
    base_pct: f64,
    max_pct: f64,
) -> Option<EncodeProgressFn> {
    let mut cb = on_progress?;
    let span = (max_pct - base_pct).max(0.0);
    Some(Box::new(move |encode_pct: f64| {
        let mapped = (base_pct + (encode_pct.clamp(0.0, 100.0) / 100.0) * span).clamp(0.0, 100.0);
        let rounded = mapped.round() as u64;
        cb(mapped, format!("Klip yeniden kesiliyor (%{rounded})"));
    }))
}

/// Cuts a padded section out of `source` and returns where it really starts in `source`: the last
/// keyframe at or before `start_sec` (lossless), or `start_sec` itself if it had to be re-encoded.
async fn slice_section(
    media: &FfmpegMedia,
    source: &Path,
    source_info: &MediaInfo,
    dest: &Path,
    start_sec: f64,
    end_sec: f64,
) -> Result<f64> {
    let tmp = dest.with_extension("cut.tmp.mp4");
    media
        .cut_wide_auto(
            source,
            source_info,
            &tmp,
            dest,
            start_sec,
            end_sec.max(start_sec + 0.5),
        )
        .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_and_verify_section_inner(
    kick: &dyn KickClient,
    media: &FfmpegMedia,
    work_dir: &Path,
    recut_nonce: &AtomicU64,
    channel: &str,
    kick_id: &str,
    clip_id: i64,
    section_start: f64,
    section_end: f64,
) -> Result<(PathBuf, MediaInfo, f64)> {
    let download_start = (section_start - SECTION_LEAD_SEC).max(0.0);
    let expected_dur = (section_end - download_start).max(0.1);
    tokio::fs::create_dir_all(work_dir).await?;

    for attempt in 0..=1 {
        let nonce = recut_nonce.fetch_add(1, Ordering::Relaxed);
        let raw_tmp_path = work_dir.join(format!("section_{clip_id}_{nonce}.raw.mp4"));

        kick.download_section(channel, kick_id, download_start, section_end, &raw_tmp_path)
            .await?;

        if !raw_tmp_path.exists() {
            if attempt == 0 {
                warn!(clip_id, "Bölüm dosyası oluşmadı, tekrar indiriliyor");
                continue;
            }
            return Err(CoreError::Internal(
                "İndirilen 1080p klip bölümü bulunamadı.".to_string(),
            ));
        }

        let info = match media.probe(&raw_tmp_path).await {
            Ok(info) => info,
            Err(err) => {
                let _ = tokio::fs::remove_file(&raw_tmp_path).await;
                if attempt == 0 {
                    warn!(clip_id, error = %err, "Bölüm okunamadı, tekrar indiriliyor");
                    continue;
                }
                return Err(err);
            }
        };

        // The file may start late, but not after the wanted start, and must reach the wanted end.
        let starts_in_time = info.start_sec <= section_start - download_start + 0.5;
        let diff = (info.end_sec() - expected_dur).abs();
        if starts_in_time && diff <= SECTION_DURATION_TOLERANCE_SEC {
            let final_path = work_dir.join(format!("section_{clip_id}_{nonce}.mp4"));
            match slice_section(
                media,
                &raw_tmp_path,
                &info,
                &final_path,
                section_start - download_start,
                (section_end - download_start).min(info.end_sec()),
            )
            .await
            {
                Ok(rel_start) => {
                    let _ = tokio::fs::remove_file(&raw_tmp_path).await;
                    let final_info = media.probe(&final_path).await?;
                    return Ok((final_path, final_info, download_start + rel_start));
                }
                Err(err) => {
                    let _ = tokio::fs::remove_file(&final_path).await;
                    let _ = tokio::fs::remove_file(&raw_tmp_path).await;
                    if attempt == 0 {
                        warn!(clip_id, error = %err, "Bölüm hazırlanamadı, tekrar indiriliyor");
                        continue;
                    }
                    return Err(err);
                }
            }
        }

        let _ = tokio::fs::remove_file(&raw_tmp_path).await;
        if attempt == 0 {
            warn!(
                clip_id,
                expected_dur,
                actual_dur = info.duration_sec,
                "İndirilen bölüm süresi beklenenden farklı, bir kez daha indiriliyor"
            );
            continue;
        }

        return Err(CoreError::Internal(format!(
            "İndirilen 1080p bölümün süresi uyuşmuyor (beklenen: {expected_dur:.1} sn, gelen: {:.1} sn).",
            info.duration_sec
        )));
    }

    Err(CoreError::Internal(
        "1080p klip bölümü indirilemedi.".to_string(),
    ))
}

/// An automatic 16:9 clip may begin on a keyframe up to [`KEYFRAME_ROOM_SEC`] before its start;
/// the margin is counted from there so that the full margin is still there after the cut.
pub(crate) fn automatic_section_anchor(clip: &Clip) -> f64 {
    if clip.layout == ClipLayout::Wide {
        (clip.start_sec - KEYFRAME_ROOM_SEC).max(0.0)
    } else {
        clip.start_sec
    }
}

pub fn compute_padded_section_range(
    clip_start: f64,
    clip_end: f64,
    video_duration_sec: Option<f64>,
    margin_sec: f64,
) -> (f64, f64) {
    let margin = if margin_sec.is_finite() {
        margin_sec.max(0.0)
    } else {
        DEFAULT_SECTION_MARGIN_SEC
    };
    let start = (clip_start - margin).max(0.0);
    let raw_end = clip_end + margin;
    let end = match video_duration_sec.filter(|d| d.is_finite() && *d > 0.0) {
        Some(dur) => raw_end.min(dur),
        None => raw_end,
    };
    (start, end.max(start + 1.0))
}

fn compute_prepare_section_range(
    clip_start: f64,
    clip_end: f64,
    extra_range: Option<(f64, f64)>,
    video_duration_sec: Option<f64>,
    margin_sec: f64,
) -> (f64, f64) {
    let (lo, hi) = match extra_range {
        Some((s, e)) => (s.min(clip_start), e.max(clip_end)),
        None => (clip_start, clip_end),
    };
    compute_padded_section_range(lo, hi, video_duration_sec, margin_sec)
}

fn section_margin_tolerance(margin_sec: f64) -> f64 {
    (margin_sec * 0.05).clamp(0.25, 1.5)
}

fn compute_section_offsets(
    clip_start: f64,
    clip_end: f64,
    section_start: f64,
    section_duration: f64,
) -> (f64, f64) {
    let rel_start = (clip_start - section_start).max(0.0);
    let max_end = section_duration.max(rel_start + 0.1);
    let rel_end = (clip_end - section_start).clamp(rel_start + 0.1, max_end);
    (rel_start, rel_end)
}

fn validate_clip_times_without_upper_bound(start_sec: f64, end_sec: f64) -> Result<()> {
    if !start_sec.is_finite() || !end_sec.is_finite() {
        return Err(CoreError::Validation(
            "Klip zamanları geçerli sayılar olmalıdır.".to_string(),
        ));
    }
    if start_sec < 0.0 {
        return Err(CoreError::Validation(
            "Başlangıç zamanı negatif olamaz.".to_string(),
        ));
    }
    if start_sec >= end_sec {
        return Err(CoreError::Validation(
            "Başlangıç zamanı bitiş zamanından küçük olmalıdır.".to_string(),
        ));
    }
    if (end_sec - start_sec) < 1.0 {
        return Err(CoreError::Validation(
            "Klip süresi en az 1 saniye olmalıdır.".to_string(),
        ));
    }
    Ok(())
}

async fn remove_file_if_exists(path: &Path) -> Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(CoreError::Io(e)),
    }
}

pub(crate) async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}
