pub mod agy;
pub mod analysis;
pub mod db;
pub mod disk;
pub mod error;
pub mod filename;
pub mod gemini;
pub mod kick;
pub mod media;
pub mod models;
pub mod pipeline;
pub mod process;
pub mod receiver;
pub mod settings;
pub mod title;

pub use agy::{
    build_agy_json_schema, build_agy_prompt, compute_target_fps, format_quota_pause_message,
    parse_usage_quota, AgyAnalyzer, AgyConfig, AgyRunner, AnalysisChunkInput, Analyzer,
    ChunkAnalysisOutcome, GeminiApiAnalyzer, ProcessAgyRunner, DEFAULT_AGY_MAX_RETRIES,
    DEFAULT_AGY_MIN_INTERVAL, DEFAULT_AGY_OUTER_TIMEOUT, DEFAULT_AGY_USAGE_TIMEOUT,
    DEFAULT_QUOTA_UNKNOWN_WAIT,
};
pub use analysis::{
    build_turkish_analysis_prompt, dedupe_candidates, parse_chunk_candidates_json,
    parse_chunk_candidates_value, parse_mm_ss, plan_chunks, plan_chunks_with_params, ChunkPlan,
    DEFAULT_CHUNK_DURATION_SEC, DEFAULT_CHUNK_OVERLAP_SEC,
};
pub use db::ScannedEntry;
pub use disk::{
    ensure_disk_space, ensure_disk_space_for_mode, estimate_required_bytes,
    estimate_required_bytes_for_mode, DiskSpaceChecker, FixedDiskSpaceChecker, OsDiskSpaceChecker,
};
pub use error::{redact_secret, CoreError, Result, SecretKey};
pub use gemini::{ApiKeySource, GeminiClient, RetryConfig, DEFAULT_GEMINI_BASE_URL};
pub use kick::{
    build_channel_videos_url, build_download_args, build_recording_url,
    build_section_download_args, classify_download_error, parse_yt_dlp_list_output,
    DownloadProgressFn, KickClient, YtDlpKickClient, FORMAT_1080P, FORMAT_360P,
    FORMAT_SECTION_1080P,
};
pub use media::{
    build_filter_complex, compute_larkcia_crop, EncodeProgressFn, FfmpegMedia, LarkciaCrop,
    MediaInfo, FILMSTRIP_FRAMES, FILMSTRIP_TILE_HEIGHT, FILMSTRIP_TILE_WIDTH,
    MAX_ANALYSIS_PART_BYTES, THUMB_WIDTH,
};
pub use models::{
    Clip, ClipCandidate, ClipEdit, ClipLayout, PipelineStep, ProgressEvent, Recording,
    RecordingStatus, ScanResult, DEFAULT_FOCUS_X,
};
pub use pipeline::low_disk::{LowDiskConfig, DEFAULT_MAX_TEMP_MB};
pub use pipeline::{
    compute_padded_section_range, CoreConfig, CoreService, RecutProgressFn,
    DEFAULT_SECTION_MARGIN_SEC, MAX_PARALLEL_SECTION_DOWNLOADS,
};
pub use process::{CommandOutput, ToolPaths};
pub use settings::{
    validate_agy_model, validate_channel_slug, validate_clip_times, validate_focus_x,
    validate_gemini_model, validate_uuid, AnalysisBackend, CameraRect, Settings, DEFAULT_CHANNEL,
    DEFAULT_GEMINI_MODEL, DEFAULT_MAX_CLIP_SEC, DEFAULT_MIN_CLIP_SEC, DEFAULT_POLL_INTERVAL_SEC,
};
pub use title::{
    render_title_png, sanitize_title_text, turkish_lowercase, write_title_png, RenderedTitle,
    RUBIK_FONT_BYTES,
};
