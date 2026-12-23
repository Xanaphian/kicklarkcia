//! Receiver: runs on the person's own computer and saves the clips a low-disk server found.
//!
//! It only connects outward. The server gives the list; the video itself comes from Kick.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Mutex, Semaphore};
use tokio::task::JoinSet;

use crate::disk::DiskSpaceChecker;
use crate::error::{CoreError, Result};
use crate::filename::{build_clip_download_filename, format_utc_date, transliterate_slug};
use crate::kick::KickClient;
use crate::media::FfmpegMedia;
use crate::models::{Clip, ClipLayout, Recording};
use crate::pipeline::low_disk::cut_clip_file;
use crate::pipeline::{
    automatic_section_anchor, compute_padded_section_range, fetch_and_verify_section_inner,
    DEFAULT_SECTION_MARGIN_SEC,
};
use crate::settings::{validate_channel_slug, validate_clip_times, validate_uuid, CameraRect};

pub const RECEIVER_CONFIG_FILE: &str = "alici.json";
const STATE_FILE: &str = "alici-durum.json";
const TEMP_DIR: &str = ".gecici";
const PARALLEL_CLIPS: usize = 3;
const POLL: Duration = Duration::from_secs(60);
const RETRY_FIRST_SEC: i64 = 60;
const RETRY_MAX_SEC: i64 = 60 * 60;
const MIN_FREE_BYTES: u64 = 1024 * 1024 * 1024;

/// One clip as the server lists it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReceiverClip {
    pub id: i64,
    pub revision: i64,
    pub start_sec: f64,
    pub end_sec: f64,
    pub title: String,
    pub layout: ClipLayout,
    pub focus_x: f64,
    pub channel: String,
    pub kick_id: String,
    pub recording_title: String,
    pub published_at: i64,
    pub duration_sec: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReceiverList {
    pub camera_rect: CameraRect,
    pub clips: Vec<ReceiverClip>,
}

impl ReceiverClip {
    pub fn new(clip: Clip, recording: &Recording) -> Self {
        Self {
            id: clip.id,
            revision: clip.revision,
            start_sec: clip.start_sec,
            end_sec: clip.end_sec,
            title: clip.title,
            layout: clip.layout,
            focus_x: clip.focus_x,
            channel: recording.channel.clone(),
            kick_id: recording.kick_id.clone(),
            recording_title: recording.title.clone(),
            published_at: recording.published_at.unwrap_or(recording.created_at),
            duration_sec: recording.duration_sec,
        }
    }

    fn check(&self) -> Result<()> {
        validate_channel_slug(&self.channel)?;
        validate_uuid(&self.kick_id)?;
        validate_clip_times(
            self.start_sec,
            self.end_sec,
            self.duration_sec.unwrap_or(f64::MAX),
        )
    }

    fn to_clip(&self) -> Clip {
        Clip {
            id: self.id,
            recording_id: 0,
            start_sec: self.start_sec,
            end_sec: self.end_sec,
            title: self.title.clone(),
            reason: String::new(),
            score: 0,
            layout: self.layout,
            focus_x: self.focus_x.clamp(0.0, 1.0),
            cut_done: false,
            section_start_sec: None,
            section_end_sec: None,
            created_at: 0,
            updated_at: 0,
            revision: self.revision,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiverConfig {
    /// For example `https://ornek.com/klipler`.
    pub server_url: String,
    pub token: String,
    pub folder: PathBuf,
    /// Also keep a copy with 30 seconds more on both sides.
    #[serde(default)]
    pub padded: bool,
}

impl ReceiverConfig {
    pub fn new(server_url: &str, token: &str, folder: PathBuf, padded: bool) -> Result<Self> {
        let server_url = server_url.trim().trim_end_matches('/').to_string();
        // The token must not travel in clear text; this computer itself is the exception.
        let local = server_url.starts_with("http://127.0.0.1:");
        if !(server_url.starts_with("https://") || local) || server_url.contains(['?', '#', ' ']) {
            return Err(CoreError::Validation(
                "Site adresi https:// ile başlamalıdır.".to_string(),
            ));
        }
        let token = token.trim().to_string();
        if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(CoreError::Validation(
                "Anahtar eksik ya da yanlış kopyalanmış.".to_string(),
            ));
        }
        if !folder.is_absolute() {
            return Err(CoreError::Validation(
                "Klasörü tam yoluyla yaz (örnek: D:\\Klipler).".to_string(),
            ));
        }
        Ok(Self {
            server_url,
            token,
            folder,
            padded,
        })
    }

    pub fn load(data_dir: &Path) -> Result<Option<Self>> {
        match std::fs::read(data_dir.join(RECEIVER_CONFIG_FILE)) {
            Ok(raw) => {
                let c: Self = serde_json::from_slice(&raw)?;
                Self::new(&c.server_url, &c.token, c.folder, c.padded).map(Some)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(data_dir)?;
        write_atomically(&data_dir.join(RECEIVER_CONFIG_FILE), self)
    }
}

/// A file this program wrote, with what is needed to see whether somebody changed it since.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SavedFile {
    path: PathBuf,
    len: u64,
    modified_ms: u128,
}

impl SavedFile {
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some(Self {
            path: path.to_path_buf(),
            len: meta.len(),
            modified_ms: modified.as_millis(),
        })
    }

    fn is_untouched(&self) -> bool {
        Self::of(&self.path).as_ref() == Some(self)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Entry {
    /// Revision that is finished: saved, or no longer on Kick.
    done_revision: Option<i64>,
    #[serde(default)]
    gone: bool,
    #[serde(default)]
    files: Vec<SavedFile>,
    #[serde(default)]
    failures: u32,
    #[serde(default)]
    retry_at: i64,
    /// Only for finding out later what went wrong.
    #[serde(default)]
    last_error: Option<String>,
}

type State = HashMap<i64, Entry>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub saved: usize,
    /// No longer on Kick; will not be tried again.
    pub gone: usize,
    pub failed: usize,
    /// Failed before and waiting for the next try.
    pub waiting: usize,
}

pub struct Receiver {
    config: ReceiverConfig,
    state_path: PathBuf,
    state: Mutex<State>,
    kick: Arc<dyn KickClient>,
    disk: Arc<dyn DiskSpaceChecker>,
    media: FfmpegMedia,
    http: reqwest::Client,
    nonce: AtomicU64,
}

impl Receiver {
    pub fn new(
        config: ReceiverConfig,
        data_dir: &Path,
        kick: Arc<dyn KickClient>,
        disk: Arc<dyn DiskSpaceChecker>,
        media: FfmpegMedia,
    ) -> Result<Self> {
        let state_path = std::path::absolute(data_dir)?.join(STATE_FILE);
        // A damaged list must stop the program: starting empty would download everything again.
        let state = match std::fs::read(&state_path) {
            Ok(raw) => serde_json::from_slice(&raw)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => State::new(),
            Err(err) => return Err(err.into()),
        };
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| CoreError::Internal(err.without_url().to_string()))?;
        Ok(Self {
            config,
            state_path,
            state: Mutex::new(state),
            kick,
            disk,
            media,
            http,
            nonce: AtomicU64::new(1),
        })
    }

    async fn fetch_list(&self) -> Result<ReceiverList> {
        let url = format!("{}/api/receiver/clips", self.config.server_url);
        let unreachable = |err: reqwest::Error| {
            CoreError::InvalidState(format!(
                "Siteye ulaşılamadı: {}",
                if err.is_timeout() {
                    "cevap gelmedi"
                } else {
                    "bağlantı kurulamadı"
                }
            ))
        };
        let response = self
            .http
            .get(url)
            .bearer_auth(&self.config.token)
            .send()
            .await
            .map_err(unreachable)?;
        match response.status().as_u16() {
            200 => {
                let body = response.bytes().await.map_err(unreachable)?;
                Ok(serde_json::from_slice(&body)?)
            }
            401 => Err(CoreError::InvalidState(
                "Site bu anahtarı kabul etmedi. Sitenin Ayarlar sayfasından yeni anahtar al ve kurulumu yeniden yap."
                    .to_string(),
            )),
            code => Err(CoreError::InvalidState(format!(
                "Site şu an cevap vermiyor ({code})."
            ))),
        }
    }

    /// Fetches the list once and saves every clip that is new or changed.
    pub async fn sync_once(self: &Arc<Self>) -> Result<SyncReport> {
        let list = self.fetch_list().await?;
        let _ = tokio::fs::remove_dir_all(self.config.folder.join(TEMP_DIR)).await;
        let now = Utc::now().timestamp();
        let mut report = SyncReport::default();
        let mut jobs = JoinSet::new();
        let places = Arc::new(Semaphore::new(PARALLEL_CLIPS));
        {
            let state = self.state.lock().await;
            for clip in list.clips {
                let entry = state.get(&clip.id);
                if entry.is_some_and(|e| e.done_revision.is_some_and(|r| r >= clip.revision)) {
                    continue;
                }
                if entry.is_some_and(|e| e.retry_at > now) {
                    report.waiting += 1;
                    continue;
                }
                let (me, places, camera) = (self.clone(), places.clone(), list.camera_rect);
                jobs.spawn(async move {
                    let _place = places.acquire_owned().await.ok();
                    let result = me.save_clip(&clip, camera).await;
                    (clip, result)
                });
            }
        }
        let total = jobs.len();
        let mut finished = 0usize;
        while let Some(job) = jobs.join_next().await {
            let (clip, result) = job.map_err(|err| CoreError::Internal(err.to_string()))?;
            finished += 1;
            let mut state = self.state.lock().await;
            let entry = state.entry(clip.id).or_default();
            match result {
                Ok(name) => {
                    report.saved += 1;
                    println!("[{finished}/{total}] İndi: {name}");
                }
                Err(err @ (CoreError::RecordingUnavailable | CoreError::SubscriberOnly)) => {
                    report.gone += 1;
                    entry.done_revision = Some(clip.revision);
                    entry.gone = true;
                    entry.last_error = Some(err.to_string());
                    println!("[{finished}/{total}] İndirilemez: {} — {err}", clip.title);
                }
                Err(err) => {
                    report.failed += 1;
                    let wait = (RETRY_FIRST_SEC << entry.failures.min(10)).min(RETRY_MAX_SEC);
                    entry.failures = entry.failures.saturating_add(1);
                    entry.last_error = Some(err.to_string());
                    entry.retry_at = Utc::now().timestamp() + wait;
                    println!(
                        "[{finished}/{total}] Olmadı, {} dakika sonra yine denenecek: {} — {err}",
                        wait / 60,
                        clip.title
                    );
                }
            }
            write_atomically(&self.state_path, &*state)?;
        }
        let _ = tokio::fs::remove_dir_all(self.config.folder.join(TEMP_DIR)).await;
        Ok(report)
    }

    async fn save_clip(&self, item: &ReceiverClip, camera: CameraRect) -> Result<String> {
        item.check()?;
        let temp = self.config.folder.join(TEMP_DIR);
        tokio::fs::create_dir_all(&temp).await?;
        let free = self.disk.available_bytes(&self.config.folder)?;
        if free < MIN_FREE_BYTES {
            return Err(CoreError::InsufficientDiskSpace {
                required_mb: MIN_FREE_BYTES >> 20,
                available_mb: free >> 20,
            });
        }

        let clip = item.to_clip();
        let margin = if self.config.padded {
            DEFAULT_SECTION_MARGIN_SEC
        } else {
            0.0
        };
        let (from, to) = compute_padded_section_range(
            automatic_section_anchor(&clip),
            clip.end_sec,
            item.duration_sec,
            margin,
        );
        let (section, info, start) = fetch_and_verify_section_inner(
            &*self.kick,
            &self.media,
            &temp,
            &self.nonce,
            &item.channel,
            &item.kick_id,
            item.id,
            from,
            to,
        )
        .await?;
        let cut = temp.join(format!("klip_{}.mp4", item.id));
        let tmp = temp.join(format!("klip_{}.tmp.mp4", item.id));
        cut_clip_file(
            &self.media,
            &clip,
            &section,
            &info,
            start,
            &tmp,
            &cut,
            camera,
        )
        .await?;

        let mut ready = vec![(cut, false)];
        if self.config.padded {
            ready.push((section, true));
        } else {
            let _ = tokio::fs::remove_file(&section).await;
        }
        self.place_files(item, ready).await
    }

    /// Moves finished files to their place. Holds the state lock, so two clips never pick one name.
    async fn place_files(
        &self,
        item: &ReceiverClip,
        ready: Vec<(PathBuf, bool)>,
    ) -> Result<String> {
        let date = format_utc_date(item.published_at);
        let title = transliterate_slug(&item.recording_title, 60);
        let dir = self
            .config
            .folder
            .join(format!("{date} {title}").trim_end());
        tokio::fs::create_dir_all(&dir).await?;

        let mut state = self.state.lock().await;
        // The older version goes only if nobody has worked on it since it was saved.
        let mut old = state
            .get(&item.id)
            .map(|e| e.files.clone())
            .unwrap_or_default();
        old.retain(SavedFile::is_untouched);
        let mut files = Vec::new();
        for (from, padded) in ready {
            let name = build_clip_download_filename(
                item.id,
                &item.channel,
                item.published_at,
                &item.title,
                padded,
            );
            // The new version takes the name of the old one, unless the title changed.
            let same_name = old
                .iter()
                .position(|f| f.path.parent() == Some(&dir) && is_numbered_name(&f.path, &name));
            let to = match same_name {
                Some(i) => old.remove(i).path,
                None => free_path(&dir, &name),
            };
            tokio::fs::rename(&from, &to).await?;
            files
                .push(SavedFile::of(&to).ok_or_else(|| {
                    CoreError::Internal("Kaydedilen klip okunamadı.".to_string())
                })?);
        }
        for file in old {
            let _ = std::fs::remove_file(&file.path);
        }
        let shown = files[0].path.display().to_string();
        state.insert(
            item.id,
            Entry {
                done_revision: Some(item.revision),
                files,
                ..Entry::default()
            },
        );
        // Written before the lock is released: a crash must not lead to a second copy.
        write_atomically(&self.state_path, &*state)?;
        Ok(shown)
    }

    /// Looks for clips every minute until `shutdown` signals `true`.
    pub async fn run(self: &Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let mut last_message = String::new();
        loop {
            let result = tokio::select! {
                result = self.sync_once() => result,
                _ = crate::pipeline::wait_for_shutdown(&mut shutdown) => return,
            };
            let message = match &result {
                Ok(r) if r.failed + r.waiting > 0 => {
                    format!("{} klip bekliyor, yeniden denenecek.", r.failed + r.waiting)
                }
                Ok(_) => "Bütün klipler bu bilgisayarda. Yenileri bekleniyor.".to_string(),
                Err(err) => format!("{err} Bir dakika sonra yine denenecek."),
            };
            if message != last_message {
                println!("{message}");
                last_message = message;
            }
            tokio::select! {
                _ = tokio::time::sleep(POLL) => {}
                _ = crate::pipeline::wait_for_shutdown(&mut shutdown) => return,
            }
        }
    }
}

/// `name`, or `name-2`, `name-3`… if there already is such a file.
fn free_path(dir: &Path, name: &str) -> PathBuf {
    let stem = name.strip_suffix(".mp4").unwrap_or(name);
    let mut path = dir.join(name);
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem}-{n}.mp4"));
        n += 1;
    }
    path
}

/// Whether `path` is `name` or one of the names `free_path` makes from it.
fn is_numbered_name(path: &Path, name: &str) -> bool {
    let stem = name.strip_suffix(".mp4").unwrap_or(name);
    path.file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix(stem))
        .is_some_and(|rest| {
            rest.is_empty()
                || rest
                    .strip_prefix('-')
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
}

fn write_atomically<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}
