//! Low-disk mode, for a server with little free space.
//!
//! A recording is never downloaded as a whole: one 360p piece is fetched, analysed and deleted
//! before the next one. No 1080p file is kept. What a visitor wants to watch or download is
//! fetched on demand into `cache/`, which is capped, emptied by age and never holds originals.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tracing::{info, warn};

use super::{
    automatic_section_anchor, compute_padded_section_range, compute_section_offsets,
    remove_file_if_exists, wait_for_shutdown, CoreService,
};
use crate::analysis::ChunkPlan;
use crate::error::{CoreError, Result};
use crate::models::{Clip, ClipCandidate, ClipLayout, Recording, RecordingStatus};

const MB: u64 = 1024 * 1024;
pub const DEFAULT_MAX_TEMP_MB: u64 = 1024;
pub const MIN_MAX_TEMP_MB: u64 = 500;
/// Always left free on the disk, for the database and the system.
const DISK_RESERVE_BYTES: u64 = 200 * MB;
/// Measured: 92 MB for 20 minutes of 360p, 0.5 MB/s for 1080p; both with room to spare.
const PIECE_BYTES_PER_SEC: f64 = 110_000.0;
const SECTION_BYTES_PER_SEC: f64 = 750_000.0;
const PIECE_ATTEMPTS: u32 = 4;
const PIECE_RETRY_WAIT: Duration = Duration::from_secs(30);
const MAX_ON_DEMAND_JOBS: usize = 2;
const JOB_WAIT: Duration = Duration::from_secs(45);
const CLIP_KEEP: Duration = Duration::from_secs(15 * 60);
const SECTION_KEEP: Duration = Duration::from_secs(60 * 60);
/// A file used this recently may still be on its way to a visitor.
const IN_USE: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LowDiskConfig {
    pub max_temp_bytes: u64,
}

impl LowDiskConfig {
    pub fn from_mb(mb: u64) -> std::result::Result<Self, String> {
        if mb < MIN_MAX_TEMP_MB {
            return Err(format!(
                "Geçici dosya sınırı en az {MIN_MAX_TEMP_MB} MB olmalıdır."
            ));
        }
        Ok(Self {
            max_temp_bytes: mb.saturating_mul(MB),
        })
    }
}

pub(super) struct LowDisk {
    max_temp_bytes: u64,
    reserved: Arc<AtomicU64>,
    room_lock: tokio::sync::Mutex<()>,
    jobs: Arc<Semaphore>,
}

impl LowDisk {
    pub(super) fn new(config: LowDiskConfig) -> Self {
        Self {
            max_temp_bytes: config.max_temp_bytes,
            reserved: Arc::new(AtomicU64::new(0)),
            room_lock: tokio::sync::Mutex::new(()),
            jobs: Arc::new(Semaphore::new(MAX_ON_DEMAND_JOBS)),
        }
    }
}

/// Space promised to a running download, given back when dropped.
pub(super) struct Room {
    reserved: Arc<AtomicU64>,
    bytes: u64,
}

impl Drop for Room {
    fn drop(&mut self) {
        self.reserved.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

impl CoreService {
    pub fn is_low_disk(&self) -> bool {
        self.low_disk.is_some()
    }

    /// Reserves `bytes` of temporary space, deleting the longest unused cache files if needed.
    async fn make_room(&self, low: &LowDisk, bytes: u64) -> Result<Room> {
        let _guard = low.room_lock.lock().await;
        let work = dir_files(&self.data_dir.join("work"));
        let mut cache = dir_files(&self.data_dir.join("cache"));
        cache.sort_by_key(|f| std::cmp::Reverse(f.modified));

        let mut used: u64 = work.iter().chain(&cache).map(|f| f.len).sum();
        let now = SystemTime::now();
        loop {
            let reserved = low.reserved.load(Ordering::SeqCst);
            let free_in_cap = low.max_temp_bytes.saturating_sub(used + reserved);
            let free_on_disk = self
                .disk
                .available_bytes(&self.data_dir)?
                .saturating_sub(DISK_RESERVE_BYTES + reserved);
            let free = free_in_cap.min(free_on_disk);
            if free >= bytes {
                low.reserved.fetch_add(bytes, Ordering::SeqCst);
                return Ok(Room {
                    reserved: low.reserved.clone(),
                    bytes,
                });
            }
            // Oldest last; stop when only files in use are left.
            match cache.pop() {
                Some(f) if age(now, f.modified) > IN_USE => {
                    if remove_file_if_exists(&f.path).await.is_ok() {
                        used = used.saturating_sub(f.len);
                    }
                }
                _ => {
                    return Err(CoreError::InsufficientDiskSpace {
                        required_mb: bytes.div_ceil(MB),
                        available_mb: free / MB,
                    })
                }
            }
        }
    }

    /// A free place among the on-demand jobs and the space for `seconds` of 1080p video.
    pub(super) async fn on_demand_slot(
        &self,
        seconds: f64,
    ) -> Result<Option<(OwnedSemaphorePermit, Room)>> {
        let Some(low) = &self.low_disk else {
            return Ok(None);
        };
        let permit = tokio::time::timeout(JOB_WAIT, low.jobs.clone().acquire_owned())
            .await
            .map_err(|_| {
                CoreError::InvalidState(
                    "Şu an başka klipler hazırlanıyor. Biraz sonra tekrar dene.".to_string(),
                )
            })?
            .map_err(|_| CoreError::Internal("İş sırası kapandı.".to_string()))?;
        // The download and the file cut out of it exist side by side for a moment.
        let bytes = (seconds.max(10.0) * SECTION_BYTES_PER_SEC * 2.0) as u64;
        let room = self.make_room(low, bytes).await?;
        Ok(Some((permit, room)))
    }

    pub(super) fn piece_path(&self, recording_id: i64, chunk_index: u32) -> PathBuf {
        self.work_dir_for_id(recording_id)
            .join(format!("parca_{chunk_index:04}.mp4"))
    }

    /// Pictures taken before the clips have ids; kept apart from the work folder for retries.
    fn early_thumb_path(&self, recording_id: i64, start_sec: f64) -> PathBuf {
        let ms = (start_sec * 1000.0).round() as i64;
        self.data_dir
            .join("thumbs")
            .join(format!("erken_{recording_id}_{ms}.jpg"))
    }

    /// Downloads one 360p piece and makes the small analysis file from it.
    pub(super) async fn fetch_analysis_piece(
        &self,
        recording: &Recording,
        chunk: ChunkPlan,
        part_path: &Path,
    ) -> Result<()> {
        let Some(low) = &self.low_disk else {
            return Err(CoreError::Internal("Az disk modu kapalı.".to_string()));
        };
        // Whatever an interrupted run left behind is useless and only takes space.
        remove_pieces(&self.work_dir_for_id(recording.id)).await;
        let bytes = (chunk.duration_sec() * PIECE_BYTES_PER_SEC) as u64 + 20 * MB;
        let _room = self.make_room(low, bytes).await?;

        let piece = self.piece_path(recording.id, chunk.index);
        let mut last_err = None;
        for attempt in 0..PIECE_ATTEMPTS {
            // Nobody may be there to press "try again", so a short outage is waited out.
            tokio::time::sleep(PIECE_RETRY_WAIT * attempt).await;
            let _ = remove_file_if_exists(&piece).await;
            let result = async {
                self.kick
                    .download_piece(
                        &recording.channel,
                        &recording.kick_id,
                        chunk.start_sec,
                        chunk.end_sec,
                        &piece,
                    )
                    .await?;
                let info = self.media.probe(&piece).await?;
                let missing = chunk.duration_sec() - info.end_sec();
                // Kick rounds the length of the whole recording, so the last piece may be short.
                let last = recording
                    .duration_sec
                    .is_none_or(|d| chunk.end_sec >= d - 1.0);
                if missing > if last { 60.0 } else { 5.0 } {
                    return Err(CoreError::Internal(format!(
                        "Yayın parçası eksik indi ({missing:.0} sn kısa)."
                    )));
                }
                Ok(info)
            }
            .await;
            match result {
                Ok(info) => {
                    let tmp = piece.with_extension("part.mp4");
                    return self
                        .media
                        .encode_analysis_part(
                            &piece,
                            &info,
                            &tmp,
                            part_path,
                            0.0,
                            chunk.duration_sec(),
                        )
                        .await;
                }
                Err(err @ (CoreError::RecordingUnavailable | CoreError::SubscriberOnly)) => {
                    return Err(err)
                }
                Err(err) => {
                    warn!(recording_id = recording.id, chunk_index = chunk.index, attempt, error = %err, "Yayın parçası alınamadı");
                    last_err = Some(err);
                }
            }
        }
        remove_pieces(&self.work_dir_for_id(recording.id)).await;
        Err(last_err
            .unwrap_or_else(|| CoreError::Internal("Yayın parçası indirilemedi.".to_string())))
    }

    /// Takes a picture for each found moment, then deletes the piece.
    pub(super) async fn finish_piece(
        &self,
        recording: &Recording,
        chunk: ChunkPlan,
        candidates: &[ClipCandidate],
    ) {
        let piece = self.piece_path(recording.id, chunk.index);
        for c in candidates {
            let at = c.start_sec + 0.4 * (c.end_sec - c.start_sec) - chunk.start_sec;
            let dest = self.early_thumb_path(recording.id, c.start_sec);
            if let Err(err) = self
                .media
                .generate_thumbnail(&piece, at.max(0.0), &dest)
                .await
            {
                warn!(recording_id = recording.id, error = %err, "Klip resmi alınamadı");
            }
        }
        remove_pieces(&self.work_dir_for_id(recording.id)).await;
    }

    /// Stands in for cutting: the clips are only listed here, the receiver makes the files.
    pub(super) async fn finish_without_cutting(&self, recording: &Recording) -> Result<()> {
        let clips = self.db.list_clips(Some(recording.id))?;
        for clip in &clips {
            let early = self.early_thumb_path(recording.id, clip.start_sec);
            let thumb = self.thumb_path_for_id(clip.id);
            if early.exists() && !thumb.exists() {
                if let Err(err) = tokio::fs::rename(&early, &thumb).await {
                    warn!(clip_id = clip.id, error = %err, "Klip resmi taşınamadı");
                }
            }
        }
        // Left over are the moments that lost against an overlapping one.
        let prefix = format!("erken_{}_", recording.id);
        for file in dir_files(&self.data_dir.join("thumbs")) {
            let name = file.path.file_name().unwrap_or_default();
            if name.to_string_lossy().starts_with(&prefix) {
                let _ = std::fs::remove_file(&file.path);
            }
        }
        self.cleanup_work_dir(recording.id).await;
        let msg = format!("Tamamlandı ({} klip)", clips.len());
        self.db.mark_recording_done(recording.id, &msg)?;
        self.emit_progress(recording.id, RecordingStatus::Done, 100.0, msg);
        Ok(())
    }

    /// The padded section, fetched again first if low-disk mode has already deleted it.
    pub async fn ensure_section_file(&self, clip_id: i64) -> Result<PathBuf> {
        let path = self.section_file_path(clip_id)?;
        if self.is_low_disk() && !path.exists() {
            self.prepare_clip_source(clip_id, None, None).await?;
        }
        Ok(path)
    }

    /// Returns the clip as a file, making it first in low-disk mode if it is not in the cache.
    pub async fn ensure_clip_file(&self, clip_id: i64) -> Result<PathBuf> {
        let final_path = self.clip_file_path(clip_id)?;
        if !self.is_low_disk() || final_path.exists() {
            touch(&final_path);
            return Ok(final_path);
        }
        let not_found = || CoreError::NotFound(format!("Klip bulunamadı (id={clip_id})."));
        let clip = self.db.get_clip(clip_id)?.ok_or_else(not_found)?;
        let recording = self
            .db
            .get_recording(clip.recording_id)?
            .ok_or_else(not_found)?;

        let _slot = self
            .on_demand_slot(clip.end_sec - clip.start_sec + 10.0)
            .await?;
        if final_path.exists() {
            return Ok(final_path);
        }

        let section = self.section_path_for_id(clip.id);
        let (source, info, source_start, temporary) = match self
            .try_reuse_existing_section(&clip, &section, clip.start_sec, clip.end_sec)
            .await
        {
            Some((info, start)) => (section, info, start, false),
            None => {
                let (from, to) = compute_padded_section_range(
                    automatic_section_anchor(&clip),
                    clip.end_sec,
                    recording.duration_sec,
                    0.0,
                );
                let (file, info, start) = self
                    .fetch_and_verify_section(&recording, clip.id, from, to)
                    .await?;
                (file, info, start, true)
            }
        };
        let nonce = self.recut_nonce.fetch_add(1, Ordering::Relaxed);
        let tmp = final_path.with_extension(format!("{nonce}.tmp.mp4"));
        let settings = self.db.get_settings()?;
        let result = cut_clip_file(
            &self.media,
            &clip,
            &source,
            &info,
            source_start,
            &tmp,
            &final_path,
            settings.camera_rect,
        )
        .await;
        if temporary {
            let _ = remove_file_if_exists(&source).await;
        }
        result?;
        // Edited or deleted while it was being made: the file would show the old clip.
        match self.db.get_clip(clip_id)? {
            Some(now) if now.revision == clip.revision => Ok(final_path),
            _ => {
                let _ = remove_file_if_exists(&final_path).await;
                Err(CoreError::InvalidState(
                    "Klip bu sırada değişti. Tekrar dene.".to_string(),
                ))
            }
        }
    }

    /// Removes leftovers of recordings that are not being processed.
    pub fn clean_leftovers(&self) -> Result<()> {
        if !self.is_low_disk() {
            return Ok(());
        }
        let active: Vec<String> = self
            .db
            .list_recordings()?
            .into_iter()
            .filter(|r| r.status.is_active())
            .map(|r| r.id.to_string())
            .collect();
        for entry in std::fs::read_dir(self.data_dir.join("work"))?.flatten() {
            if !active.contains(&entry.file_name().to_string_lossy().into_owned()) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        Ok(())
    }

    fn drop_old_cache_files(&self) {
        let now = SystemTime::now();
        for (dir, keep) in [("clips", CLIP_KEEP), ("sections", SECTION_KEEP)] {
            for f in dir_files(&self.data_dir.join("cache").join(dir)) {
                if age(now, f.modified) > keep && std::fs::remove_file(&f.path).is_ok() {
                    info!(file = %f.path.display(), "Geçici dosya silindi");
                }
            }
        }
    }

    /// Deletes unused cache files every minute until `shutdown` signals `true`.
    pub async fn run_cache_loop(&self, mut shutdown: watch::Receiver<bool>) {
        if !self.is_low_disk() {
            return;
        }
        loop {
            self.drop_old_cache_files();
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                _ = wait_for_shutdown(&mut shutdown) => break,
            }
        }
    }
}

/// Cuts `clip` out of `source`, whose first moment is `source_start` in the recording.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn cut_clip_file(
    media: &crate::media::FfmpegMedia,
    clip: &Clip,
    source: &Path,
    info: &crate::media::MediaInfo,
    source_start: f64,
    tmp: &Path,
    dest: &Path,
    camera: crate::settings::CameraRect,
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let (from, to) = compute_section_offsets(
        clip.start_sec,
        clip.end_sec,
        source_start,
        info.duration_sec,
    );
    // A clip nobody trimmed may begin on the keyframe before it and needs no encoding.
    if clip.layout == ClipLayout::Wide && clip.revision == 0 {
        media
            .cut_wide_auto(source, info, tmp, dest, from, to)
            .await
            .map(|_| ())
    } else {
        media
            .cut_clip(
                source,
                info,
                tmp,
                dest,
                from,
                to,
                clip.layout,
                camera,
                clip.focus_x,
                &clip.title,
            )
            .await
    }
}

struct FileOnDisk {
    path: PathBuf,
    len: u64,
    modified: SystemTime,
}

fn dir_files(dir: &Path) -> Vec<FileOnDisk> {
    let mut files = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            match entry.metadata() {
                Ok(m) if m.is_dir() => dirs.push(entry.path()),
                Ok(m) => files.push(FileOnDisk {
                    path: entry.path(),
                    len: m.len(),
                    modified: m.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                }),
                Err(_) => {}
            }
        }
    }
    files
}

fn age(now: SystemTime, then: SystemTime) -> Duration {
    now.duration_since(then).unwrap_or_default()
}

/// Marks a cache file as just used, so that it is not deleted while somebody watches it.
pub(crate) fn touch(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().append(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

async fn remove_pieces(work_dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(work_dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.file_name().to_string_lossy().starts_with("parca_") {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}
