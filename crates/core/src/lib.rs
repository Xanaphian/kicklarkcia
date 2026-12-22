pub mod analysis;
pub mod db;
pub mod disk;
pub mod error;
pub mod gemini;
pub mod kick;
pub mod media;
pub mod models;
pub mod pipeline;
pub mod process;
pub mod settings;

pub use analysis::{
    build_turkish_analysis_prompt, dedupe_candidates, parse_chunk_candidates_json, parse_mm_ss,
    plan_chunks, plan_chunks_with_params, ChunkPlan, DEFAULT_CHUNK_DURATION_SEC,
    DEFAULT_CHUNK_OVERLAP_SEC,
};
pub use db::ScannedEntry;
pub use disk::{
    ensure_disk_space, estimate_required_bytes, DiskSpaceChecker, FixedDiskSpaceChecker,
    OsDiskSpaceChecker,
};
pub use error::{redact_secret, CoreError, Result, SecretKey};
pub use gemini::{ApiKeySource, GeminiClient, RetryConfig, DEFAULT_GEMINI_BASE_URL};
pub use kick::{
    build_channel_videos_url, build_recording_url, classify_download_error,
    parse_yt_dlp_list_output, DownloadProgressFn, KickClient, YtDlpKickClient,
};
pub use media::{build_filter_complex, FfmpegMedia, MediaInfo};
pub use models::{
    Clip, ClipCandidate, ClipEdit, ClipLayout, PipelineStep, ProgressEvent, Recording,
    RecordingStatus, ScanResult,
};
pub use pipeline::{CoreConfig, CoreService};
pub use process::ToolPaths;
pub use settings::{
    validate_channel_slug, validate_clip_times, validate_gemini_model, validate_uuid, CameraRect,
    Settings, DEFAULT_CHANNEL, DEFAULT_GEMINI_MODEL, DEFAULT_MAX_CLIP_SEC, DEFAULT_MIN_CLIP_SEC,
    DEFAULT_POLL_INTERVAL_SEC,
};
