use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::error::{CoreError, Result};
use crate::models::{
    Clip, ClipCandidate, ClipLayout, PipelineStep, Recording, RecordingStatus, ScanResult,
};
use crate::settings::{AnalysisBackend, CameraRect, Settings};

const AUTO_ENQUEUE_MIN_DURATION_SEC: f64 = 300.0;

#[derive(Debug, Clone)]
pub struct ScannedEntry {
    pub kick_id: String,
    pub title: String,
    pub duration_sec: Option<f64>,
    pub published_at: Option<i64>,
    pub availability: String,
    pub is_live: bool,
}

#[derive(Debug, Clone)]
pub struct StoredAnalysisChunk {
    pub chunk_index: u32,
    pub start_sec: f64,
    pub end_sec: f64,
    pub candidates: Vec<ClipCandidate>,
}

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let conn = Connection::open(path)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;
            ",
        )?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.init_schema()?;
        Ok(db)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| CoreError::Internal("Veritabanı kilidi bozuldu.".to_string()))
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.lock()?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                channel TEXT NOT NULL,
                poll_interval_sec INTEGER NOT NULL,
                gemini_model TEXT NOT NULL,
                min_clip_sec INTEGER NOT NULL,
                max_clip_sec INTEGER NOT NULL,
                default_layout TEXT NOT NULL,
                cam_x REAL NOT NULL,
                cam_y REAL NOT NULL,
                cam_w REAL NOT NULL,
                cam_h REAL NOT NULL,
                analysis_backend TEXT NOT NULL DEFAULT 'agy',
                agy_model TEXT NOT NULL DEFAULT '',
                full_hd_download INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS channel_state (
                channel TEXT PRIMARY KEY,
                initial_scan_done INTEGER NOT NULL DEFAULT 0,
                last_scan_at INTEGER
            );

            CREATE TABLE IF NOT EXISTS recordings (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                channel TEXT NOT NULL,
                kick_id TEXT NOT NULL,
                title TEXT NOT NULL,
                duration_sec REAL,
                published_at INTEGER,
                availability TEXT NOT NULL,
                is_live INTEGER NOT NULL DEFAULT 0,
                auto_pending INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL,
                queued INTEGER NOT NULL DEFAULT 0,
                queued_at INTEGER,
                resume_step TEXT,
                download_done INTEGER NOT NULL DEFAULT 0,
                analysis_done INTEGER NOT NULL DEFAULT 0,
                quota_resume_at INTEGER,
                progress_percent REAL NOT NULL DEFAULT 0.0,
                progress_message TEXT NOT NULL DEFAULT '',
                error_message TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                UNIQUE(channel, kick_id)
            );

            CREATE TABLE IF NOT EXISTS analysis_chunks (
                recording_id INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
                chunk_index INTEGER NOT NULL,
                start_sec REAL NOT NULL,
                end_sec REAL NOT NULL,
                candidates_json TEXT NOT NULL,
                completed_at INTEGER NOT NULL,
                PRIMARY KEY (recording_id, chunk_index)
            );

            CREATE TABLE IF NOT EXISTS clips (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                recording_id INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
                start_sec REAL NOT NULL,
                end_sec REAL NOT NULL,
                title TEXT NOT NULL,
                reason TEXT NOT NULL,
                score INTEGER NOT NULL,
                layout TEXT NOT NULL,
                focus_x REAL NOT NULL DEFAULT 0.5,
                cut_done INTEGER NOT NULL DEFAULT 0,
                section_start_sec REAL,
                section_end_sec REAL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            ",
        )?;

        // Additive migrations for existing SQLite databases
        ensure_column(
            &conn,
            "settings",
            "analysis_backend",
            "TEXT NOT NULL DEFAULT 'agy'",
        )?;
        ensure_column(&conn, "settings", "agy_model", "TEXT NOT NULL DEFAULT ''")?;
        ensure_column(
            &conn,
            "settings",
            "full_hd_download",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "recordings",
            "auto_pending",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(&conn, "recordings", "quota_resume_at", "INTEGER")?;
        ensure_column(&conn, "clips", "focus_x", "REAL NOT NULL DEFAULT 0.5")?;
        ensure_column(&conn, "clips", "section_start_sec", "REAL")?;
        ensure_column(&conn, "clips", "section_end_sec", "REAL")?;
        ensure_column(&conn, "clips", "revision", "INTEGER NOT NULL DEFAULT 0")?;

        let defaults = Settings::default();
        conn.execute(
            "
            INSERT OR IGNORE INTO settings (
                id, channel, poll_interval_sec, gemini_model,
                min_clip_sec, max_clip_sec, default_layout,
                cam_x, cam_y, cam_w, cam_h,
                analysis_backend, agy_model, full_hd_download
            ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
            ",
            params![
                defaults.channel,
                defaults.poll_interval_sec as i64,
                defaults.gemini_model,
                defaults.min_clip_sec as i64,
                defaults.max_clip_sec as i64,
                defaults.default_layout.as_str(),
                defaults.camera_rect.x,
                defaults.camera_rect.y,
                defaults.camera_rect.w,
                defaults.camera_rect.h,
                defaults.analysis_backend.as_str(),
                defaults.agy_model,
                i64::from(defaults.full_hd_download),
            ],
        )?;

        // One-time migration: switch settings rows that still hold an untouched former default
        // ('blur' or 'larkcia') to the new default layout 'wide'. Explicit later saves of
        // 'blur' or 'larkcia' are preserved because user_version is bumped to 3.
        let user_version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if user_version < 3 {
            conn.execute(
                "UPDATE settings SET default_layout = 'wide' WHERE id = 1 AND default_layout IN ('blur', 'larkcia')",
                [],
            )?;
            conn.execute_batch("PRAGMA user_version = 3;")?;
        }

        Ok(())
    }

    pub fn get_settings(&self) -> Result<Settings> {
        let conn = self.lock()?;
        conn.query_row(
            "
            SELECT channel, poll_interval_sec, gemini_model,
                   min_clip_sec, max_clip_sec, default_layout,
                   cam_x, cam_y, cam_w, cam_h,
                   analysis_backend, agy_model, full_hd_download
            FROM settings
            WHERE id = 1
            ",
            [],
            |row| {
                let layout_str: String = row.get(5)?;
                let layout = ClipLayout::parse(&layout_str).unwrap_or(ClipLayout::Wide);
                let backend_str: String = row.get(10)?;
                let analysis_backend =
                    AnalysisBackend::parse(&backend_str).unwrap_or(AnalysisBackend::Agy);
                Ok(Settings {
                    channel: row.get(0)?,
                    poll_interval_sec: row.get::<_, i64>(1)? as u64,
                    analysis_backend,
                    agy_model: row.get(11)?,
                    gemini_model: row.get(2)?,
                    full_hd_download: row.get::<_, i64>(12)? != 0,
                    min_clip_sec: row.get::<_, i64>(3)? as u32,
                    max_clip_sec: row.get::<_, i64>(4)? as u32,
                    default_layout: layout,
                    camera_rect: CameraRect {
                        x: row.get(6)?,
                        y: row.get(7)?,
                        w: row.get(8)?,
                        h: row.get(9)?,
                    },
                })
            },
        )
        .map_err(CoreError::from)
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<()> {
        settings.validate()?;
        let conn = self.lock()?;
        conn.execute(
            "
            UPDATE settings SET
                channel = ?1,
                poll_interval_sec = ?2,
                gemini_model = ?3,
                min_clip_sec = ?4,
                max_clip_sec = ?5,
                default_layout = ?6,
                cam_x = ?7,
                cam_y = ?8,
                cam_w = ?9,
                cam_h = ?10,
                analysis_backend = ?11,
                agy_model = ?12,
                full_hd_download = ?13
            WHERE id = 1
            ",
            params![
                settings.channel,
                settings.poll_interval_sec as i64,
                settings.gemini_model,
                settings.min_clip_sec as i64,
                settings.max_clip_sec as i64,
                settings.default_layout.as_str(),
                settings.camera_rect.x,
                settings.camera_rect.y,
                settings.camera_rect.w,
                settings.camera_rect.h,
                settings.analysis_backend.as_str(),
                settings.agy_model,
                i64::from(settings.full_hd_download),
            ],
        )?;
        Ok(())
    }

    pub fn apply_scan(&self, channel: &str, entries: &[ScannedEntry]) -> Result<ScanResult> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let now = Utc::now().timestamp();

        let initial_scan_done: bool = tx
            .query_row(
                "SELECT initial_scan_done FROM channel_state WHERE channel = ?1",
                params![channel],
                |row| row.get::<_, i64>(0).map(|v| v != 0),
            )
            .optional()?
            .unwrap_or(false);

        let is_first_scan = !initial_scan_done;
        let mut discovered = 0usize;
        let mut updated = 0usize;
        let mut enqueued = 0usize;

        for entry in entries {
            let existing: Option<(i64, bool, bool, String, bool, Option<f64>)> = tx
                .query_row(
                    "
                    SELECT id, is_live, auto_pending, status, queued, duration_sec
                    FROM recordings
                    WHERE channel = ?1 AND kick_id = ?2
                    ",
                    params![channel, entry.kick_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get::<_, i64>(1)? != 0,
                            row.get::<_, i64>(2)? != 0,
                            row.get(3)?,
                            row.get::<_, i64>(4)? != 0,
                            row.get(5)?,
                        ))
                    },
                )
                .optional()?;

            match existing {
                None => {
                    discovered += 1;
                    let eligible_for_auto = is_auto_enqueue_eligible(
                        entry.is_live,
                        &entry.availability,
                        entry.duration_sec,
                    );
                    let should_enqueue = !is_first_scan && eligible_for_auto;
                    // Recordings already finished at the first scan are never pending.
                    // Any recording seen live (even on the first scan) or newly discovered
                    // after the first scan that isn't eligible yet becomes auto_pending.
                    let auto_pending = if should_enqueue {
                        false
                    } else if is_first_scan {
                        entry.is_live
                    } else {
                        true
                    };
                    let queued_at = if should_enqueue { Some(now) } else { None };
                    let resume_step = if should_enqueue {
                        Some(PipelineStep::Downloading.as_str())
                    } else {
                        None
                    };
                    if should_enqueue {
                        enqueued += 1;
                    }

                    tx.execute(
                        "
                        INSERT INTO recordings (
                            channel, kick_id, title, duration_sec, published_at,
                            availability, is_live, auto_pending, status, queued, queued_at,
                            resume_step, download_done, analysis_done, quota_resume_at,
                            progress_percent, progress_message, error_message,
                            created_at, updated_at
                        ) VALUES (
                            ?1, ?2, ?3, ?4, ?5,
                            ?6, ?7, ?8, 'found', ?9, ?10,
                            ?11, 0, 0, NULL,
                            0.0, '', NULL,
                            ?12, ?12
                        )
                        ",
                        params![
                            channel,
                            entry.kick_id,
                            entry.title,
                            entry.duration_sec,
                            entry.published_at,
                            entry.availability,
                            i64::from(entry.is_live),
                            i64::from(auto_pending),
                            i64::from(should_enqueue),
                            queued_at,
                            resume_step,
                            now,
                        ],
                    )?;
                }
                Some((id, prev_is_live, prev_auto_pending, status_str, prev_queued, prev_dur)) => {
                    updated += 1;
                    let effective_dur = entry.duration_sec.or(prev_dur);
                    let eligible_for_auto =
                        is_auto_enqueue_eligible(entry.is_live, &entry.availability, effective_dur);
                    let is_found_un_queued =
                        status_str == RecordingStatus::Found.as_str() && !prev_queued;
                    let effective_pending = prev_auto_pending || prev_is_live || entry.is_live;
                    let should_enqueue =
                        is_found_un_queued && effective_pending && eligible_for_auto;
                    let next_auto_pending = if should_enqueue || !is_found_un_queued {
                        false
                    } else {
                        effective_pending
                    };

                    if should_enqueue {
                        enqueued += 1;
                        tx.execute(
                            "
                            UPDATE recordings SET
                                title = ?1,
                                duration_sec = COALESCE(?2, duration_sec),
                                published_at = COALESCE(?3, published_at),
                                availability = ?4,
                                is_live = ?5,
                                auto_pending = 0,
                                queued = 1,
                                queued_at = ?6,
                                resume_step = COALESCE(resume_step, 'downloading'),
                                updated_at = ?6
                            WHERE id = ?7
                            ",
                            params![
                                entry.title,
                                entry.duration_sec,
                                entry.published_at,
                                entry.availability,
                                i64::from(entry.is_live),
                                now,
                                id,
                            ],
                        )?;
                    } else {
                        tx.execute(
                            "
                            UPDATE recordings SET
                                title = ?1,
                                duration_sec = COALESCE(?2, duration_sec),
                                published_at = COALESCE(?3, published_at),
                                availability = ?4,
                                is_live = ?5,
                                auto_pending = ?6,
                                updated_at = ?7
                            WHERE id = ?8
                            ",
                            params![
                                entry.title,
                                entry.duration_sec,
                                entry.published_at,
                                entry.availability,
                                i64::from(entry.is_live),
                                i64::from(next_auto_pending),
                                now,
                                id,
                            ],
                        )?;
                    }
                }
            }
        }

        tx.execute(
            "
            INSERT INTO channel_state (channel, initial_scan_done, last_scan_at)
            VALUES (?1, 1, ?2)
            ON CONFLICT(channel) DO UPDATE SET
                initial_scan_done = 1,
                last_scan_at = excluded.last_scan_at
            ",
            params![channel, now],
        )?;

        tx.commit()?;

        Ok(ScanResult {
            channel: channel.to_string(),
            is_first_scan,
            discovered,
            updated,
            enqueued,
        })
    }

    pub fn list_recordings(&self) -> Result<Vec<Recording>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "
            SELECT id, channel, kick_id, title, duration_sec, published_at,
                   availability, is_live, auto_pending, status, queued, queued_at,
                   resume_step, download_done, analysis_done, quota_resume_at,
                   progress_percent, progress_message, error_message,
                   created_at, updated_at
            FROM recordings
            ORDER BY COALESCE(published_at, created_at) DESC, id DESC
            ",
        )?;
        let rows = stmt.query_map([], map_recording_row)?;
        let mut result = Vec::new();
        for row in rows {
            result.push(row?);
        }
        Ok(result)
    }

    pub fn get_recording(&self, id: i64) -> Result<Option<Recording>> {
        let conn = self.lock()?;
        conn.query_row(
            "
            SELECT id, channel, kick_id, title, duration_sec, published_at,
                   availability, is_live, auto_pending, status, queued, queued_at,
                   resume_step, download_done, analysis_done, quota_resume_at,
                   progress_percent, progress_message, error_message,
                   created_at, updated_at
            FROM recordings
            WHERE id = ?1
            ",
            params![id],
            map_recording_row,
        )
        .optional()
        .map_err(CoreError::from)
    }

    pub fn enqueue_recording(&self, id: i64) -> Result<Recording> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let rec = tx
            .query_row(
                "
                SELECT id, channel, kick_id, title, duration_sec, published_at,
                       availability, is_live, auto_pending, status, queued, queued_at,
                       resume_step, download_done, analysis_done, quota_resume_at,
                       progress_percent, progress_message, error_message,
                       created_at, updated_at
                FROM recordings
                WHERE id = ?1
                ",
                params![id],
                map_recording_row,
            )
            .optional()?
            .ok_or_else(|| CoreError::NotFound(format!("Kayıt bulunamadı (id={id}).")))?;

        if rec.is_live {
            return Err(CoreError::InvalidState(
                "Yayın hâlâ canlı, bittikten sonra kuyruğa alınabilir.".to_string(),
            ));
        }

        match rec.status {
            RecordingStatus::Found => {
                if rec.queued {
                    tx.commit()?;
                    return Ok(rec);
                }
                let now = Utc::now().timestamp();
                tx.execute(
                    "
                    UPDATE recordings SET
                        queued = 1,
                        auto_pending = 0,
                        queued_at = ?1,
                        resume_step = COALESCE(resume_step, 'downloading'),
                        error_message = NULL,
                        updated_at = ?1
                    WHERE id = ?2
                    ",
                    params![now, id],
                )?;
            }
            RecordingStatus::Failed => {
                return Err(CoreError::InvalidState(
                    "Hatalı kayıt için 'Tekrar dene' kullanılmalıdır.".to_string(),
                ));
            }
            RecordingStatus::Downloading
            | RecordingStatus::Analyzing
            | RecordingStatus::Cutting => {
                return Err(CoreError::InvalidState(
                    "Kayıt zaten işleniyor.".to_string(),
                ));
            }
            RecordingStatus::Done => {
                return Err(CoreError::InvalidState(
                    "Bu kayıt zaten tamamlandı.".to_string(),
                ));
            }
        }

        let updated = tx.query_row(
            "
            SELECT id, channel, kick_id, title, duration_sec, published_at,
                   availability, is_live, auto_pending, status, queued, queued_at,
                   resume_step, download_done, analysis_done, quota_resume_at,
                   progress_percent, progress_message, error_message,
                   created_at, updated_at
            FROM recordings
            WHERE id = ?1
            ",
            params![id],
            map_recording_row,
        )?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn retry_recording(&self, id: i64) -> Result<Recording> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let rec = tx
            .query_row(
                "
                SELECT id, channel, kick_id, title, duration_sec, published_at,
                       availability, is_live, auto_pending, status, queued, queued_at,
                       resume_step, download_done, analysis_done, quota_resume_at,
                       progress_percent, progress_message, error_message,
                       created_at, updated_at
                FROM recordings
                WHERE id = ?1
                ",
                params![id],
                map_recording_row,
            )
            .optional()?
            .ok_or_else(|| CoreError::NotFound(format!("Kayıt bulunamadı (id={id}).")))?;

        if rec.status != RecordingStatus::Failed {
            return Err(CoreError::InvalidState(
                "Yalnızca hatalı (failed) kayıtlar tekrar denenebilir.".to_string(),
            ));
        }

        let next_step = rec.resume_step.unwrap_or(if rec.analysis_done {
            PipelineStep::Cutting
        } else if rec.download_done {
            PipelineStep::Analyzing
        } else {
            PipelineStep::Downloading
        });

        let now = Utc::now().timestamp();
        tx.execute(
            "
            UPDATE recordings SET
                status = 'found',
                queued = 1,
                auto_pending = 0,
                queued_at = ?1,
                resume_step = ?2,
                quota_resume_at = NULL,
                error_message = NULL,
                progress_message = 'Tekrar denemek için kuyruğa alındı',
                updated_at = ?1
            WHERE id = ?3
            ",
            params![now, next_step.as_str(), id],
        )?;

        let updated = tx.query_row(
            "
            SELECT id, channel, kick_id, title, duration_sec, published_at,
                   availability, is_live, auto_pending, status, queued, queued_at,
                   resume_step, download_done, analysis_done, quota_resume_at,
                   progress_percent, progress_message, error_message,
                   created_at, updated_at
            FROM recordings
            WHERE id = ?1
            ",
            params![id],
            map_recording_row,
        )?;
        tx.commit()?;
        Ok(updated)
    }

    /// Picks either an already-active job (for resume after restart) or the oldest queued job.
    pub fn claim_next_job(&self) -> Result<Option<(Recording, PipelineStep)>> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;

        // 1. Resume any active job first (at most one exists).
        let active: Option<Recording> = tx
            .query_row(
                "
                SELECT id, channel, kick_id, title, duration_sec, published_at,
                       availability, is_live, auto_pending, status, queued, queued_at,
                       resume_step, download_done, analysis_done, quota_resume_at,
                       progress_percent, progress_message, error_message,
                       created_at, updated_at
                FROM recordings
                WHERE status IN ('downloading', 'analyzing', 'cutting')
                ORDER BY id ASC
                LIMIT 1
                ",
                [],
                map_recording_row,
            )
            .optional()?;

        if let Some(rec) = active {
            let step = match rec.status {
                RecordingStatus::Downloading => PipelineStep::Downloading,
                RecordingStatus::Analyzing => PipelineStep::Analyzing,
                RecordingStatus::Cutting => PipelineStep::Cutting,
                _ => PipelineStep::Downloading,
            };
            tx.commit()?;
            return Ok(Some((rec, step)));
        }

        // 2. Otherwise claim the oldest queued job.
        let queued: Option<Recording> = tx
            .query_row(
                "
                SELECT id, channel, kick_id, title, duration_sec, published_at,
                       availability, is_live, auto_pending, status, queued, queued_at,
                       resume_step, download_done, analysis_done, quota_resume_at,
                       progress_percent, progress_message, error_message,
                       created_at, updated_at
                FROM recordings
                WHERE status = 'found' AND queued = 1 AND is_live = 0
                ORDER BY COALESCE(queued_at, created_at) ASC, id ASC
                LIMIT 1
                ",
                [],
                map_recording_row,
            )
            .optional()?;

        let Some(rec) = queued else {
            tx.commit()?;
            return Ok(None);
        };

        let step = rec.resume_step.unwrap_or(if rec.analysis_done {
            PipelineStep::Cutting
        } else if rec.download_done {
            PipelineStep::Analyzing
        } else {
            PipelineStep::Downloading
        });

        let now = Utc::now().timestamp();
        tx.execute(
            "
            UPDATE recordings SET
                status = ?1,
                queued = 0,
                resume_step = ?2,
                error_message = NULL,
                updated_at = ?3
            WHERE id = ?4
            ",
            params![step.into_status().as_str(), step.as_str(), now, rec.id],
        )?;

        let claimed = tx.query_row(
            "
            SELECT id, channel, kick_id, title, duration_sec, published_at,
                   availability, is_live, auto_pending, status, queued, queued_at,
                   resume_step, download_done, analysis_done, quota_resume_at,
                   progress_percent, progress_message, error_message,
                   created_at, updated_at
            FROM recordings
            WHERE id = ?1
            ",
            params![rec.id],
            map_recording_row,
        )?;
        tx.commit()?;
        Ok(Some((claimed, step)))
    }

    pub fn update_progress(
        &self,
        recording_id: i64,
        status: RecordingStatus,
        percent: f64,
        message: &str,
    ) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        let clamped = percent.clamp(0.0, 100.0);
        conn.execute(
            "
            UPDATE recordings SET
                status = ?1,
                progress_percent = ?2,
                progress_message = ?3,
                updated_at = ?4
            WHERE id = ?5
            ",
            params![status.as_str(), clamped, message, now, recording_id],
        )?;
        Ok(())
    }

    pub fn set_quota_pause(
        &self,
        recording_id: i64,
        resume_at_unix: i64,
        percent: f64,
        message: &str,
    ) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        let clamped = percent.clamp(0.0, 100.0);
        conn.execute(
            "
            UPDATE recordings SET
                status = 'analyzing',
                resume_step = 'analyzing',
                quota_resume_at = ?1,
                progress_percent = ?2,
                progress_message = ?3,
                error_message = NULL,
                updated_at = ?4
            WHERE id = ?5
            ",
            params![resume_at_unix, clamped, message, now, recording_id],
        )?;
        Ok(())
    }

    pub fn clear_quota_pause(&self, recording_id: i64) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        conn.execute(
            "
            UPDATE recordings SET
                quota_resume_at = NULL,
                updated_at = ?1
            WHERE id = ?2
            ",
            params![now, recording_id],
        )?;
        Ok(())
    }

    /// Falls back from analyzing to downloading when the source file is missing,
    /// while preserving stored analysis chunks and clips.
    pub fn fallback_to_downloading(&self, recording_id: i64) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        conn.execute(
            "
            UPDATE recordings SET
                download_done = 0,
                status = 'downloading',
                resume_step = 'downloading',
                quota_resume_at = NULL,
                progress_percent = 0.0,
                progress_message = 'Kaynak video eksik, yeniden indiriliyor',
                error_message = NULL,
                updated_at = ?1
            WHERE id = ?2
            ",
            params![now, recording_id],
        )?;
        Ok(())
    }

    pub fn mark_download_complete(&self, recording_id: i64, duration_sec: f64) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        conn.execute(
            "
            UPDATE recordings SET
                duration_sec = ?1,
                download_done = 1,
                status = 'analyzing',
                resume_step = 'analyzing',
                progress_percent = 0.0,
                progress_message = 'Analize hazırlanıyor',
                error_message = NULL,
                updated_at = ?2
            WHERE id = ?3
            ",
            params![duration_sec, now, recording_id],
        )?;
        Ok(())
    }

    pub fn save_analysis_chunk(
        &self,
        recording_id: i64,
        chunk_index: u32,
        start_sec: f64,
        end_sec: f64,
        candidates: &[ClipCandidate],
    ) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        let json = serde_json::to_string(candidates)?;
        conn.execute(
            "
            INSERT OR REPLACE INTO analysis_chunks (
                recording_id, chunk_index, start_sec, end_sec, candidates_json, completed_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ",
            params![
                recording_id,
                i64::from(chunk_index),
                start_sec,
                end_sec,
                json,
                now,
            ],
        )?;
        Ok(())
    }

    pub fn load_analysis_chunks(&self, recording_id: i64) -> Result<Vec<StoredAnalysisChunk>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "
            SELECT chunk_index, start_sec, end_sec, candidates_json
            FROM analysis_chunks
            WHERE recording_id = ?1
            ORDER BY chunk_index ASC
            ",
        )?;
        let rows = stmt.query_map(params![recording_id], |row| {
            let chunk_index: i64 = row.get(0)?;
            let start_sec: f64 = row.get(1)?;
            let end_sec: f64 = row.get(2)?;
            let json: String = row.get(3)?;
            Ok((chunk_index as u32, start_sec, end_sec, json))
        })?;

        let mut chunks = Vec::new();
        for row in rows {
            let (chunk_index, start_sec, end_sec, json) = row?;
            let candidates: Vec<ClipCandidate> = serde_json::from_str(&json)?;
            chunks.push(StoredAnalysisChunk {
                chunk_index,
                start_sec,
                end_sec,
                candidates,
            });
        }
        Ok(chunks)
    }

    /// Saves deduplicated clips and advances the recording to `cutting` (or `done` if 0 clips).
    pub fn finish_analysis(
        &self,
        recording_id: i64,
        candidates: &[ClipCandidate],
        default_layout: ClipLayout,
    ) -> Result<Vec<Clip>> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let now = Utc::now().timestamp();

        let existing_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM clips WHERE recording_id = ?1",
            params![recording_id],
            |row| row.get(0),
        )?;

        if existing_count == 0 {
            for candidate in candidates {
                let focus_x = if candidate.focus_x.is_finite() {
                    candidate.focus_x.clamp(0.0, 1.0)
                } else {
                    0.5
                };
                tx.execute(
                    "
                    INSERT INTO clips (
                        recording_id, start_sec, end_sec, title, reason, score,
                        layout, focus_x, cut_done, created_at, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?9)
                    ",
                    params![
                        recording_id,
                        candidate.start_sec,
                        candidate.end_sec,
                        candidate.title,
                        candidate.reason,
                        candidate.score,
                        default_layout.as_str(),
                        focus_x,
                        now,
                    ],
                )?;
            }
        }

        if candidates.is_empty() && existing_count == 0 {
            tx.execute(
                "
                UPDATE recordings SET
                    analysis_done = 1,
                    status = 'done',
                    resume_step = NULL,
                    queued = 0,
                    quota_resume_at = NULL,
                    progress_percent = 100.0,
                    progress_message = 'Tamamlandı (uygun klip bulunamadı)',
                    error_message = NULL,
                    updated_at = ?1
                WHERE id = ?2
                ",
                params![now, recording_id],
            )?;
        } else {
            tx.execute(
                "
                UPDATE recordings SET
                    analysis_done = 1,
                    status = 'cutting',
                    resume_step = 'cutting',
                    quota_resume_at = NULL,
                    progress_percent = 0.0,
                    progress_message = 'Klipler kesiliyor',
                    error_message = NULL,
                    updated_at = ?1
                WHERE id = ?2
                ",
                params![now, recording_id],
            )?;
        }

        let mut stmt = tx.prepare(
            "
            SELECT id, recording_id, start_sec, end_sec, title, reason, score,
                   layout, focus_x, cut_done, section_start_sec, section_end_sec, created_at, updated_at, revision
            FROM clips
            WHERE recording_id = ?1
            ORDER BY start_sec ASC, id ASC
            ",
        )?;
        let rows = stmt.query_map(params![recording_id], map_clip_row)?;
        let mut clips = Vec::new();
        for row in rows {
            clips.push(row?);
        }
        drop(stmt);

        tx.commit()?;
        Ok(clips)
    }

    pub fn update_clip_section(
        &self,
        clip_id: i64,
        section_start_sec: f64,
        section_end_sec: f64,
    ) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        conn.execute(
            "
            UPDATE clips SET
                section_start_sec = ?1,
                section_end_sec = ?2,
                updated_at = ?3
            WHERE id = ?4
            ",
            params![section_start_sec, section_end_sec, now, clip_id],
        )?;
        Ok(())
    }

    pub fn update_clip_section_only(
        &self,
        clip_id: i64,
        section_start_sec: f64,
        section_end_sec: f64,
    ) -> Result<Clip> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        conn.execute(
            "
            UPDATE clips SET
                section_start_sec = ?1,
                section_end_sec = ?2,
                updated_at = ?3
            WHERE id = ?4
            ",
            params![section_start_sec, section_end_sec, now, clip_id],
        )?;
        conn.query_row(
            "
            SELECT id, recording_id, start_sec, end_sec, title, reason, score,
                   layout, focus_x, cut_done, section_start_sec, section_end_sec, created_at, updated_at, revision
            FROM clips
            WHERE id = ?1
            ",
            params![clip_id],
            map_clip_row,
        )
        .map_err(CoreError::from)
    }

    pub fn mark_clip_cut_done(&self, clip_id: i64) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        conn.execute(
            "UPDATE clips SET cut_done = 1, updated_at = ?1 WHERE id = ?2",
            params![now, clip_id],
        )?;
        Ok(())
    }

    pub fn mark_clip_cut_done_with_start(&self, clip_id: i64, real_start_sec: f64) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        conn.execute(
            "UPDATE clips SET start_sec = ?1, cut_done = 1, updated_at = ?2 WHERE id = ?3",
            params![real_start_sec, now, clip_id],
        )?;
        Ok(())
    }

    pub fn update_clip_title_only(&self, clip_id: i64, title: &str) -> Result<Clip> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        conn.execute(
            "UPDATE clips SET title = ?1, updated_at = ?2 WHERE id = ?3",
            params![title, now, clip_id],
        )?;
        conn.query_row(
            "
            SELECT id, recording_id, start_sec, end_sec, title, reason, score,
                   layout, focus_x, cut_done, section_start_sec, section_end_sec, created_at, updated_at, revision
            FROM clips
            WHERE id = ?1
            ",
            params![clip_id],
            map_clip_row,
        )
        .map_err(CoreError::from)
    }

    pub fn mark_recording_done(&self, recording_id: i64, message: &str) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        conn.execute(
            "
            UPDATE recordings SET
                status = 'done',
                resume_step = NULL,
                queued = 0,
                quota_resume_at = NULL,
                progress_percent = 100.0,
                progress_message = ?1,
                error_message = NULL,
                updated_at = ?2
            WHERE id = ?3
            ",
            params![message, now, recording_id],
        )?;
        Ok(())
    }

    pub fn mark_recording_failed(
        &self,
        recording_id: i64,
        failed_step: PipelineStep,
        error_message: &str,
    ) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        conn.execute(
            "
            UPDATE recordings SET
                status = 'failed',
                resume_step = ?1,
                queued = 0,
                quota_resume_at = NULL,
                error_message = ?2,
                progress_message = 'Hata oluştu',
                updated_at = ?3
            WHERE id = ?4
            ",
            params![failed_step.as_str(), error_message, now, recording_id],
        )?;
        Ok(())
    }

    pub fn list_clips(&self, recording_id: Option<i64>) -> Result<Vec<Clip>> {
        let conn = self.lock()?;
        let mut result = Vec::new();
        match recording_id {
            Some(rec_id) => {
                let mut stmt = conn.prepare(
                    "
                    SELECT id, recording_id, start_sec, end_sec, title, reason, score,
                           layout, focus_x, cut_done, section_start_sec, section_end_sec, created_at, updated_at, revision
                    FROM clips
                    WHERE recording_id = ?1
                    ORDER BY start_sec ASC, id ASC
                    ",
                )?;
                let rows = stmt.query_map(params![rec_id], map_clip_row)?;
                for row in rows {
                    result.push(row?);
                }
            }
            None => {
                let mut stmt = conn.prepare(
                    "
                    SELECT id, recording_id, start_sec, end_sec, title, reason, score,
                           layout, focus_x, cut_done, section_start_sec, section_end_sec, created_at, updated_at, revision
                    FROM clips
                    ORDER BY created_at DESC, id DESC
                    ",
                )?;
                let rows = stmt.query_map([], map_clip_row)?;
                for row in rows {
                    result.push(row?);
                }
            }
        }
        Ok(result)
    }

    pub fn get_clip(&self, clip_id: i64) -> Result<Option<Clip>> {
        let conn = self.lock()?;
        conn.query_row(
            "
            SELECT id, recording_id, start_sec, end_sec, title, reason, score,
                   layout, focus_x, cut_done, section_start_sec, section_end_sec, created_at, updated_at, revision
            FROM clips
            WHERE id = ?1
            ",
            params![clip_id],
            map_clip_row,
        )
        .optional()
        .map_err(CoreError::from)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_clip_after_recut(
        &self,
        clip_id: i64,
        start_sec: f64,
        end_sec: f64,
        layout: ClipLayout,
        focus_x: f64,
        title: Option<&str>,
        section_range: Option<(f64, f64)>,
    ) -> Result<Clip> {
        let conn = self.lock()?;
        let now = Utc::now().timestamp();
        let (sec_start, sec_end) = match section_range {
            Some((s, e)) => (Some(s), Some(e)),
            None => (None, None),
        };
        let clamped_focus = if focus_x.is_finite() {
            focus_x.clamp(0.0, 1.0)
        } else {
            0.5
        };
        match title {
            Some(new_title) => {
                conn.execute(
                    "
                    UPDATE clips SET
                        start_sec = ?1,
                        end_sec = ?2,
                        layout = ?3,
                        focus_x = ?4,
                        title = ?5,
                        cut_done = 1,
                        revision = revision + 1,
                        section_start_sec = COALESCE(?6, section_start_sec),
                        section_end_sec = COALESCE(?7, section_end_sec),
                        updated_at = ?8
                    WHERE id = ?9
                    ",
                    params![
                        start_sec,
                        end_sec,
                        layout.as_str(),
                        clamped_focus,
                        new_title,
                        sec_start,
                        sec_end,
                        now,
                        clip_id
                    ],
                )?;
            }
            None => {
                conn.execute(
                    "
                    UPDATE clips SET
                        start_sec = ?1,
                        end_sec = ?2,
                        layout = ?3,
                        focus_x = ?4,
                        cut_done = 1,
                        revision = revision + 1,
                        section_start_sec = COALESCE(?5, section_start_sec),
                        section_end_sec = COALESCE(?6, section_end_sec),
                        updated_at = ?7
                    WHERE id = ?8
                    ",
                    params![
                        start_sec,
                        end_sec,
                        layout.as_str(),
                        clamped_focus,
                        sec_start,
                        sec_end,
                        now,
                        clip_id
                    ],
                )?;
            }
        }

        conn.query_row(
            "
            SELECT id, recording_id, start_sec, end_sec, title, reason, score,
                   layout, focus_x, cut_done, section_start_sec, section_end_sec, created_at, updated_at, revision
            FROM clips
            WHERE id = ?1
            ",
            params![clip_id],
            map_clip_row,
        )
        .map_err(CoreError::from)
    }

    pub fn delete_clip(&self, clip_id: i64) -> Result<bool> {
        let conn = self.lock()?;
        let affected = conn.execute("DELETE FROM clips WHERE id = ?1", params![clip_id])?;
        Ok(affected > 0)
    }
}

fn ensure_column(conn: &Connection, table: &str, column: &str, definition: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let existing: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    if !existing.iter().any(|c| c == column) {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
            [],
        )?;
    }
    Ok(())
}

fn is_auto_enqueue_eligible(is_live: bool, availability: &str, duration_sec: Option<f64>) -> bool {
    if is_live {
        return false;
    }
    if availability != "public" {
        return false;
    }
    duration_sec.is_some_and(|d| d >= AUTO_ENQUEUE_MIN_DURATION_SEC)
}

fn map_recording_row(row: &Row<'_>) -> rusqlite::Result<Recording> {
    let status_str: String = row.get(9)?;
    let status = RecordingStatus::parse(&status_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let resume_step_opt: Option<String> = row.get(12)?;
    let resume_step = match resume_step_opt {
        Some(s) => Some(PipelineStep::parse(&s).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(12, rusqlite::types::Type::Text, Box::new(e))
        })?),
        None => None,
    };

    Ok(Recording {
        id: row.get(0)?,
        channel: row.get(1)?,
        kick_id: row.get(2)?,
        title: row.get(3)?,
        duration_sec: row.get(4)?,
        published_at: row.get(5)?,
        availability: row.get(6)?,
        is_live: row.get::<_, i64>(7)? != 0,
        auto_pending: row.get::<_, i64>(8)? != 0,
        status,
        queued: row.get::<_, i64>(10)? != 0,
        queued_at: row.get(11)?,
        resume_step,
        download_done: row.get::<_, i64>(13)? != 0,
        analysis_done: row.get::<_, i64>(14)? != 0,
        quota_resume_at: row.get(15)?,
        progress_percent: row.get(16)?,
        progress_message: row.get(17)?,
        error_message: row.get(18)?,
        created_at: row.get(19)?,
        updated_at: row.get(20)?,
    })
}

fn map_clip_row(row: &Row<'_>) -> rusqlite::Result<Clip> {
    let layout_str: String = row.get(7)?;
    let layout = ClipLayout::parse(&layout_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let raw_focus: f64 = row.get(8)?;
    let focus_x = if raw_focus.is_finite() {
        raw_focus.clamp(0.0, 1.0)
    } else {
        0.5
    };

    Ok(Clip {
        id: row.get(0)?,
        recording_id: row.get(1)?,
        start_sec: row.get(2)?,
        end_sec: row.get(3)?,
        title: row.get(4)?,
        reason: row.get(5)?,
        score: row.get(6)?,
        layout,
        focus_x,
        cut_done: row.get::<_, i64>(9)? != 0,
        section_start_sec: row.get(10)?,
        section_end_sec: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
        revision: row.get(14)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_existing_v1_sqlite_database_with_additive_migrations() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("legacy.db");

        // Create a v1 schema without analysis_backend, agy_model, full_hd_download,
        // auto_pending, quota_resume_at, section_start_sec, section_end_sec.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE settings (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    channel TEXT NOT NULL,
                    poll_interval_sec INTEGER NOT NULL,
                    gemini_model TEXT NOT NULL,
                    min_clip_sec INTEGER NOT NULL,
                    max_clip_sec INTEGER NOT NULL,
                    default_layout TEXT NOT NULL,
                    cam_x REAL NOT NULL,
                    cam_y REAL NOT NULL,
                    cam_w REAL NOT NULL,
                    cam_h REAL NOT NULL
                );
                INSERT INTO settings VALUES (1, 'eski_kanal', 300, 'gemini-2.5-flash', 20, 80, 'split', 0.1, 0.2, 0.3, 0.4);

                CREATE TABLE channel_state (
                    channel TEXT PRIMARY KEY,
                    initial_scan_done INTEGER NOT NULL DEFAULT 0,
                    last_scan_at INTEGER
                );

                CREATE TABLE recordings (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    channel TEXT NOT NULL,
                    kick_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    duration_sec REAL,
                    published_at INTEGER,
                    availability TEXT NOT NULL,
                    is_live INTEGER NOT NULL DEFAULT 0,
                    status TEXT NOT NULL,
                    queued INTEGER NOT NULL DEFAULT 0,
                    queued_at INTEGER,
                    resume_step TEXT,
                    download_done INTEGER NOT NULL DEFAULT 0,
                    analysis_done INTEGER NOT NULL DEFAULT 0,
                    progress_percent REAL NOT NULL DEFAULT 0.0,
                    progress_message TEXT NOT NULL DEFAULT '',
                    error_message TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    UNIQUE(channel, kick_id)
                );
                INSERT INTO recordings (
                    channel, kick_id, title, duration_sec, published_at, availability,
                    is_live, status, queued, queued_at, resume_step, download_done,
                    analysis_done, progress_percent, progress_message, error_message,
                    created_at, updated_at
                ) VALUES (
                    'eski_kanal', '11111111-1111-1111-1111-111111111111', 'Eski Kayıt',
                    1800.0, 1700000000, 'public', 0, 'done', 0, NULL, NULL, 1, 1,
                    100.0, 'Tamamlandı', NULL, 1700000000, 1700000000
                );

                CREATE TABLE clips (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    recording_id INTEGER NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
                    start_sec REAL NOT NULL,
                    end_sec REAL NOT NULL,
                    title TEXT NOT NULL,
                    reason TEXT NOT NULL,
                    score INTEGER NOT NULL,
                    layout TEXT NOT NULL,
                    cut_done INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                INSERT INTO clips (
                    recording_id, start_sec, end_sec, title, reason, score,
                    layout, cut_done, created_at, updated_at
                ) VALUES (1, 10.0, 40.0, 'Eski Klip', 'Komik', 88, 'blur', 1, 1700000000, 1700000000);
                ",
            )
            .unwrap();
        }

        let db = Database::open(&db_path).expect("open legacy DB");
        let settings = db.get_settings().unwrap();
        assert_eq!(settings.channel, "eski_kanal");
        assert_eq!(settings.default_layout, ClipLayout::Split);
        assert_eq!(settings.analysis_backend, AnalysisBackend::Agy);
        assert_eq!(settings.agy_model, "");
        assert!(!settings.full_hd_download);

        let recs = db.list_recordings().unwrap();
        assert_eq!(recs.len(), 1);
        assert!(!recs[0].auto_pending);
        assert_eq!(recs[0].quota_resume_at, None);

        let clips = db.list_clips(Some(recs[0].id)).unwrap();
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].title, "Eski Klip");
        assert!((clips[0].focus_x - 0.5).abs() < 1e-6);
        assert_eq!(clips[0].section_start_sec, None);
        assert_eq!(clips[0].section_end_sec, None);
    }

    #[test]
    fn migrates_old_defaults_blur_and_larkcia_to_wide_once_and_preserves_later_choices() {
        // 1. Legacy v1 DB with 'blur' -> migrates to 'wide'; existing clip keeps 'blur'
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("legacy_blur.db");

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE settings (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    channel TEXT NOT NULL,
                    poll_interval_sec INTEGER NOT NULL,
                    gemini_model TEXT NOT NULL,
                    min_clip_sec INTEGER NOT NULL,
                    max_clip_sec INTEGER NOT NULL,
                    default_layout TEXT NOT NULL,
                    cam_x REAL NOT NULL,
                    cam_y REAL NOT NULL,
                    cam_w REAL NOT NULL,
                    cam_h REAL NOT NULL
                );
                INSERT INTO settings VALUES (1, 'larkcia', 180, 'gemini-3.8-flash', 15, 90, 'blur', 0.72, 0.04, 0.26, 0.30);
                ",
            )
            .unwrap();
        }

        let db = Database::open(&db_path).expect("open legacy blur DB");
        let mut settings = db.get_settings().unwrap();
        assert_eq!(settings.default_layout, ClipLayout::Wide);

        // If user explicitly chooses 'blur' afterwards, reopening preserves 'blur'
        settings.default_layout = ClipLayout::Blur;
        db.save_settings(&settings).unwrap();
        drop(db);

        let reopened = Database::open(&db_path).expect("reopen DB");
        assert_eq!(
            reopened.get_settings().unwrap().default_layout,
            ClipLayout::Blur
        );

        // 2. v2 DB with untouched 'larkcia' -> migrates to 'wide'; later 'larkcia' choice preserved
        let db_path2 = dir.path().join("legacy_larkcia.db");
        {
            let conn = Connection::open(&db_path2).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE settings (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    channel TEXT NOT NULL,
                    poll_interval_sec INTEGER NOT NULL,
                    gemini_model TEXT NOT NULL,
                    min_clip_sec INTEGER NOT NULL,
                    max_clip_sec INTEGER NOT NULL,
                    default_layout TEXT NOT NULL,
                    cam_x REAL NOT NULL,
                    cam_y REAL NOT NULL,
                    cam_w REAL NOT NULL,
                    cam_h REAL NOT NULL
                );
                INSERT INTO settings VALUES (1, 'larkcia', 180, 'gemini-3.8-flash', 15, 90, 'larkcia', 0.72, 0.04, 0.26, 0.30);
                PRAGMA user_version = 2;
                ",
            )
            .unwrap();
        }

        let db2 = Database::open(&db_path2).expect("open v2 larkcia DB");
        let mut settings2 = db2.get_settings().unwrap();
        assert_eq!(settings2.default_layout, ClipLayout::Wide);
        settings2.default_layout = ClipLayout::Larkcia;
        db2.save_settings(&settings2).unwrap();
        drop(db2);

        let reopened2 = Database::open(&db_path2).expect("reopen v2 DB");
        assert_eq!(
            reopened2.get_settings().unwrap().default_layout,
            ClipLayout::Larkcia
        );
    }
}
