use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::{broadcast, watch, Mutex, Notify};
use tracing::{error, info, warn};

use crate::analysis::{
    dedupe_candidates, plan_chunks_with_params, DEFAULT_CHUNK_DURATION_SEC,
    DEFAULT_CHUNK_OVERLAP_SEC,
};
use crate::db::Database;
use crate::disk::{ensure_disk_space, DiskSpaceChecker, OsDiskSpaceChecker};
use crate::error::{CoreError, Result};
use crate::gemini::{ApiKeySource, GeminiClient, RetryConfig, DEFAULT_GEMINI_BASE_URL};
use crate::kick::{KickClient, YtDlpKickClient};
use crate::media::FfmpegMedia;
use crate::models::{
    Clip, ClipCandidate, ClipEdit, PipelineStep, ProgressEvent, Recording, RecordingStatus,
    ScanResult,
};
use crate::process::ToolPaths;
use crate::settings::{validate_clip_times, Settings};

#[derive(Debug, Clone)]
pub struct CoreConfig {
    pub data_dir: PathBuf,
    pub tools: ToolPaths,
    pub gemini_base_url: String,
    pub gemini_retry: RetryConfig,
    pub api_key_source: ApiKeySource,
    pub chunk_duration_sec: f64,
    pub chunk_overlap_sec: f64,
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
        }
    }
}

pub struct CoreService {
    data_dir: PathBuf,
    db: Database,
    kick: Arc<dyn KickClient>,
    disk: Arc<dyn DiskSpaceChecker>,
    media: FfmpegMedia,
    gemini: GeminiClient,
    api_key_source: ApiKeySource,
    chunk_duration_sec: f64,
    chunk_overlap_sec: f64,
    job_lock: Arc<Mutex<()>>,
    recut_lock: Arc<Mutex<()>>,
    work_notify: Arc<Notify>,
    progress_tx: broadcast::Sender<ProgressEvent>,
    latest_progress: Arc<RwLock<Option<ProgressEvent>>>,
    recut_nonce: AtomicU64,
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
        std::fs::create_dir_all(&config.data_dir)?;
        std::fs::create_dir_all(config.data_dir.join("videos"))?;
        std::fs::create_dir_all(config.data_dir.join("work"))?;
        std::fs::create_dir_all(config.data_dir.join("clips"))?;

        let db_path = config.data_dir.join("kicklarkcia.db");
        let db = Database::open(&db_path)?;
        let media = FfmpegMedia::new(&config.tools);
        let gemini = GeminiClient::new(config.gemini_base_url, config.gemini_retry)?;
        let (progress_tx, _) = broadcast::channel(64);

        Ok(Self {
            data_dir: config.data_dir,
            db,
            kick,
            disk,
            media,
            gemini,
            api_key_source: config.api_key_source,
            chunk_duration_sec: config.chunk_duration_sec,
            chunk_overlap_sec: config.chunk_overlap_sec,
            job_lock: Arc::new(Mutex::new(())),
            recut_lock: Arc::new(Mutex::new(())),
            work_notify: Arc::new(Notify::new()),
            progress_tx,
            latest_progress: Arc::new(RwLock::new(None)),
            recut_nonce: AtomicU64::new(1),
        })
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

    /// Returns the filesystem path of a source recording, derived strictly from its numeric DB ID.
    pub fn recording_file_path(&self, recording_id: i64) -> Result<PathBuf> {
        let rec = self
            .db
            .get_recording(recording_id)?
            .ok_or_else(|| CoreError::NotFound(format!("Kayıt bulunamadı (id={recording_id}).")))?;
        Ok(self.video_path_for_id(rec.id))
    }

    /// Validates new clip times against the source video length, recuts into a temp file
    /// (keeping the existing clip playable while encoding), then atomically replaces it.
    pub async fn edit_and_recut_clip(&self, clip_id: i64, edit: ClipEdit) -> Result<Clip> {
        let _guard = self.recut_lock.lock().await;

        let clip = self
            .db
            .get_clip(clip_id)?
            .ok_or_else(|| CoreError::NotFound(format!("Klip bulunamadı (id={clip_id}).")))?;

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

        let source_path = self.video_path_for_id(clip.recording_id);
        if !source_path.exists() {
            return Err(CoreError::NotFound(
                "Kaynak video dosyası bulunamadığı için klip yeniden kesilemiyor.".to_string(),
            ));
        }

        let info = self.media.probe(&source_path).await?;
        validate_clip_times(edit.start_sec, edit.end_sec, info.duration_sec)?;

        let settings = self.db.get_settings()?;
        let final_path = self.clip_path_for_id(clip.id);
        let nonce = self.recut_nonce.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self
            .data_dir
            .join("clips")
            .join(format!("{}.recut.{nonce}.tmp.mp4", clip.id));

        self.media
            .cut_clip(
                &source_path,
                &info,
                &tmp_path,
                &final_path,
                edit.start_sec,
                edit.end_sec,
                edit.layout,
                settings.camera_rect,
            )
            .await?;

        self.db.update_clip_after_recut(
            clip.id,
            edit.start_sec,
            edit.end_sec,
            edit.layout,
            clean_title.as_deref(),
        )
    }

    pub async fn delete_clip(&self, clip_id: i64) -> Result<()> {
        let existed = self.db.delete_clip(clip_id)?;
        if !existed {
            return Err(CoreError::NotFound(format!(
                "Klip bulunamadı (id={clip_id})."
            )));
        }
        let path = self.clip_path_for_id(clip_id);
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(CoreError::Io(e)),
        }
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
    pub async fn run_worker_loop(&self, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                break;
            }

            match self.process_next_job().await {
                Ok(Some(_)) => continue,
                Ok(None) => {}
                Err(err) => {
                    error!(error = %err, "İşçi döngüsünde beklenmeyen hata");
                }
            }

            tokio::select! {
                _ = self.work_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    }

    /// Continuously scans the configured channel on the configured poll interval until `shutdown` signals `true`.
    pub async fn run_scanner_loop(&self, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                break;
            }

            if let Err(err) = self.scan_channel().await {
                warn!(error = %err, "Kanal taraması başarısız oldu");
            }

            let wait_sec = self
                .db
                .get_settings()
                .map(|s| s.poll_interval_sec)
                .unwrap_or(180);

            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(wait_sec)) => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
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
            self.step_cut(recording).await?;
        }

        Ok(())
    }

    async fn step_download(&self, recording: &Recording) -> Result<()> {
        let final_path = self.video_path_for_id(recording.id);
        let existing_info = if final_path.exists() {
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

        let videos_dir = self.data_dir.join("videos");
        ensure_disk_space(&*self.disk, &videos_dir, recording.duration_sec)?;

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
        // Resolve API key first so a missing key gives a clear retryable Turkish error while keeping the download.
        let api_key = self.api_key_source.resolve()?;

        let source_path = self.video_path_for_id(recording.id);
        if !source_path.exists() {
            return Err(CoreError::NotFound(
                "Analiz edilecek kaynak video dosyası bulunamadı.".to_string(),
            ));
        }

        let settings = self.db.get_settings()?;
        let info = self.media.probe(&source_path).await?;
        let chunks = plan_chunks_with_params(
            info.duration_sec,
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
            let proxy_path = self.proxy_path_for_id(recording.id);
            if !proxy_path.exists() {
                self.emit_and_store_progress(
                    recording.id,
                    RecordingStatus::Analyzing,
                    5.0,
                    "Analiz için 360p kopya oluşturuluyor",
                )?;
                self.media
                    .create_360p_proxy(&source_path, &proxy_path, info.has_audio)
                    .await?;
            }

            for (pos, chunk) in chunks.iter().enumerate() {
                if completed_map.contains_key(&chunk.index) {
                    info!(
                        recording_id = recording.id,
                        chunk_index = chunk.index,
                        "Analiz parçası zaten tamamlanmış, atlanıyor"
                    );
                    continue;
                }

                let pct = 10.0 + (85.0 * (pos as f64) / (total_chunks.max(1) as f64));
                self.emit_and_store_progress(
                    recording.id,
                    RecordingStatus::Analyzing,
                    pct,
                    &format!(
                        "Bölüm {}/{total_chunks} Gemini ile analiz ediliyor",
                        pos + 1
                    ),
                )?;

                let upload_path = if total_chunks == 1 {
                    proxy_path.clone()
                } else {
                    let c_path = self.chunk_path_for_id(recording.id, chunk.index);
                    if !c_path.exists() {
                        self.media
                            .slice_chunk(
                                &proxy_path,
                                &c_path,
                                chunk.start_sec,
                                chunk.duration_sec(),
                            )
                            .await?;
                    }
                    c_path
                };

                let display_name = format!("rec-{}-chunk-{}", recording.id, chunk.index);
                let candidates = self
                    .gemini
                    .analyze_chunk(
                        &api_key,
                        &settings.gemini_model,
                        &upload_path,
                        &display_name,
                        *chunk,
                        info.duration_sec,
                        settings.min_clip_sec,
                        settings.max_clip_sec,
                    )
                    .await?;

                self.db.save_analysis_chunk(
                    recording.id,
                    chunk.index,
                    chunk.start_sec,
                    chunk.end_sec,
                    &candidates,
                )?;
                completed_map.insert(chunk.index, candidates);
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
        let source_path = self.video_path_for_id(recording.id);
        if !source_path.exists() {
            return Err(CoreError::NotFound(
                "Kesilecek kaynak video dosyası bulunamadı.".to_string(),
            ));
        }

        let info = self.media.probe(&source_path).await?;
        let settings = self.db.get_settings()?;
        let clips = self.db.list_clips(Some(recording.id))?;
        let total = clips.len();

        for (idx, clip) in clips.iter().enumerate() {
            let final_path = self.clip_path_for_id(clip.id);
            if clip.cut_done && final_path.exists() {
                info!(clip_id = clip.id, "Klip zaten kesilmiş, atlanıyor");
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
            self.media
                .cut_clip(
                    &source_path,
                    &info,
                    &tmp_path,
                    &final_path,
                    clip.start_sec,
                    clip.end_sec,
                    clip.layout,
                    settings.camera_rect,
                )
                .await?;

            self.db.mark_clip_cut_done(clip.id)?;
        }

        self.cleanup_work_dir(recording.id).await;
        let done_msg = format!("Tamamlandı ({total} klip)");
        self.db.mark_recording_done(recording.id, &done_msg)?;
        self.emit_progress(recording.id, RecordingStatus::Done, 100.0, done_msg);
        Ok(())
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

    fn proxy_path_for_id(&self, recording_id: i64) -> PathBuf {
        self.work_dir_for_id(recording_id).join("proxy_360p.mp4")
    }

    fn chunk_path_for_id(&self, recording_id: i64, chunk_index: u32) -> PathBuf {
        self.work_dir_for_id(recording_id)
            .join(format!("chunk_{chunk_index:04}.mp4"))
    }

    fn clip_path_for_id(&self, clip_id: i64) -> PathBuf {
        self.data_dir.join("clips").join(format!("{clip_id}.mp4"))
    }

    fn clip_tmp_path_for_id(&self, clip_id: i64) -> PathBuf {
        self.data_dir
            .join("clips")
            .join(format!("{clip_id}.tmp.mp4"))
    }
}
