use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingStatus {
    Found,
    Downloading,
    Analyzing,
    Cutting,
    Done,
    Failed,
}

impl RecordingStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Found => "found",
            Self::Downloading => "downloading",
            Self::Analyzing => "analyzing",
            Self::Cutting => "cutting",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "found" => Ok(Self::Found),
            "downloading" => Ok(Self::Downloading),
            "analyzing" => Ok(Self::Analyzing),
            "cutting" => Ok(Self::Cutting),
            "done" => Ok(Self::Done),
            "failed" => Ok(Self::Failed),
            other => Err(CoreError::Internal(format!(
                "Bilinmeyen kayıt durumu: {other}"
            ))),
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Downloading | Self::Analyzing | Self::Cutting)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineStep {
    Downloading,
    Analyzing,
    Cutting,
}

impl PipelineStep {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Downloading => "downloading",
            Self::Analyzing => "analyzing",
            Self::Cutting => "cutting",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "downloading" => Ok(Self::Downloading),
            "analyzing" => Ok(Self::Analyzing),
            "cutting" => Ok(Self::Cutting),
            other => Err(CoreError::Internal(format!(
                "Bilinmeyen iş hattı adımı: {other}"
            ))),
        }
    }

    pub fn into_status(self) -> RecordingStatus {
        match self {
            Self::Downloading => RecordingStatus::Downloading,
            Self::Analyzing => RecordingStatus::Analyzing,
            Self::Cutting => RecordingStatus::Cutting,
        }
    }
}

pub const DEFAULT_FOCUS_X: f64 = 0.5;

fn default_focus_x() -> f64 {
    DEFAULT_FOCUS_X
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipLayout {
    #[default]
    Wide,
    Larkcia,
    Blur,
    Split,
}

impl ClipLayout {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wide => "wide",
            Self::Larkcia => "larkcia",
            Self::Blur => "blur",
            Self::Split => "split",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "wide" => Ok(Self::Wide),
            "larkcia" => Ok(Self::Larkcia),
            "blur" => Ok(Self::Blur),
            "split" => Ok(Self::Split),
            other => Err(CoreError::Validation(format!(
                "Geçersiz klip düzeni: {other}. 'wide', 'larkcia', 'blur' veya 'split' olmalıdır."
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recording {
    pub id: i64,
    pub channel: String,
    pub kick_id: String,
    pub title: String,
    pub duration_sec: Option<f64>,
    pub published_at: Option<i64>,
    pub availability: String,
    pub is_live: bool,
    pub auto_pending: bool,
    pub status: RecordingStatus,
    pub queued: bool,
    pub queued_at: Option<i64>,
    pub resume_step: Option<PipelineStep>,
    pub download_done: bool,
    pub analysis_done: bool,
    pub quota_resume_at: Option<i64>,
    pub progress_percent: f64,
    pub progress_message: String,
    pub error_message: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub id: i64,
    pub recording_id: i64,
    pub start_sec: f64,
    pub end_sec: f64,
    pub title: String,
    pub reason: String,
    pub score: i32,
    pub layout: ClipLayout,
    pub focus_x: f64,
    pub cut_done: bool,
    pub section_start_sec: Option<f64>,
    pub section_end_sec: Option<f64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Counts edits that change the video; 0 for a clip as it was found.
    #[serde(default)]
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipEdit {
    pub start_sec: f64,
    pub end_sec: f64,
    pub layout: ClipLayout,
    #[serde(default = "default_focus_x")]
    pub focus_x: f64,
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipCandidate {
    pub start_sec: f64,
    pub end_sec: f64,
    pub title: String,
    pub reason: String,
    pub score: i32,
    #[serde(default = "default_focus_x")]
    pub focus_x: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub recording_id: i64,
    pub status: RecordingStatus,
    pub percent: f64,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanResult {
    pub channel: String,
    pub is_first_scan: bool,
    pub discovered: usize,
    pub updated: usize,
    pub enqueued: usize,
}
