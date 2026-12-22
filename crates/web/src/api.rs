use std::collections::HashMap;
use std::convert::Infallible;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Path as AxumPath, Query, Request, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kicklarkcia_core::{
    validate_focus_x, AnalysisBackend, Clip, ClipEdit, ClipLayout, CoreError, ProgressEvent,
    Recording, ScanResult, Settings, ToolPaths,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::range::{build_content_disposition, stream_mp4_file};
use crate::AppState;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolsStatus {
    pub yt_dlp: bool,
    pub ffmpeg: bool,
    pub ffprobe: bool,
    pub agy: bool,
}

impl ToolsStatus {
    pub fn all_present() -> Self {
        Self {
            yt_dlp: true,
            ffmpeg: true,
            ffprobe: true,
            agy: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecutPhase {
    Running,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecutState {
    pub clip_id: i64,
    pub status: RecutPhase,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WebEvent {
    Recut(RecutState),
    RecutDone { clip: Clip },
    Scan(ScanResult),
}

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub analysis_backend: AnalysisBackend,
    pub has_gemini_api_key: bool,
    pub tools: ToolsStatus,
    pub warnings: Vec<String>,
    pub active_progress: Option<ProgressEvent>,
    pub recuts: HashMap<i64, RecutState>,
}

#[derive(Debug, Serialize)]
pub struct RecordingDto {
    #[serde(flatten)]
    pub recording: Recording,
    pub clip_count: usize,
}

#[derive(Debug, Serialize)]
pub struct ClipDto {
    #[serde(flatten)]
    pub clip: Clip,
    pub recording_title: Option<String>,
    pub recut: Option<RecutState>,
    pub file_exists: bool,
}

#[derive(Debug, Deserialize)]
pub struct ClipListQuery {
    pub recording_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct RecutRequest {
    pub start_sec: f64,
    pub end_sec: f64,
    pub layout: ClipLayout,
    pub focus_x: Option<f64>,
    pub title: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RecutAcceptedResponse {
    pub clip: Clip,
    pub recut: RecutState,
}

#[derive(Debug, Serialize)]
pub struct DeleteResponse {
    pub deleted: bool,
    pub id: i64,
}

pub async fn check_tools(tools: &ToolPaths) -> ToolsStatus {
    let (yt_dlp, ffmpeg, ffprobe, agy) = tokio::join!(
        probe_tool(&tools.yt_dlp, "--version"),
        probe_tool(&tools.ffmpeg, "-version"),
        probe_tool(&tools.ffprobe, "-version"),
        probe_tool(&tools.agy, "--version"),
    );
    ToolsStatus {
        yt_dlp,
        ffmpeg,
        ffprobe,
        agy,
    }
}

async fn probe_tool(program: &Path, version_arg: &str) -> bool {
    let mut cmd = Command::new(program);
    cmd.arg(version_arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let Ok(mut child) = cmd.spawn() else {
        return false;
    };

    match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(Ok(status)) => status.success(),
        _ => false,
    }
}

pub fn build_startup_warnings(
    backend: AnalysisBackend,
    has_gemini_api_key: bool,
    tools: &ToolsStatus,
) -> Vec<String> {
    let mut warnings = Vec::new();
    match backend {
        AnalysisBackend::Agy => {
            if !tools.agy {
                warnings.push(
                    "Antigravity CLI (agy) bulunamadı. Otomatik analiz için 'agy' PATH içinde kurulu olmalı ve oturum açılmış olmalıdır."
                        .to_string(),
                );
            }
        }
        AnalysisBackend::GeminiApi => {
            if !has_gemini_api_key {
                warnings.push(
                    "GEMINI_API_KEY ortam değişkeni tanımlı değil. Gemini API modu için anahtarı ayarlayıp uygulamayı yeniden başlatın."
                        .to_string(),
                );
            }
        }
    }
    if !tools.yt_dlp {
        warnings.push(
            "yt-dlp bulunamadı. Kick yayınlarını taramak ve indirmek için yt-dlp (curl-cffi ile) PATH içinde kurulu olmalıdır."
                .to_string(),
        );
    }
    if !tools.ffmpeg {
        warnings.push(
            "ffmpeg bulunamadı. Video dönüştürme ve klip kesme için ffmpeg PATH içinde kurulu olmalıdır."
                .to_string(),
        );
    }
    if !tools.ffprobe {
        warnings.push(
            "ffprobe bulunamadı. Video bilgilerini okumak için ffprobe PATH içinde kurulu olmalıdır."
                .to_string(),
        );
    }
    warnings
}

pub async fn get_status(State(state): State<AppState>) -> Response {
    let analysis_backend = state
        .core
        .get_settings()
        .map(|s| s.analysis_backend)
        .unwrap_or_default();
    let has_gemini_api_key = state.api_key_source.resolve().is_ok();
    let tools = state
        .tools_status
        .read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| ToolsStatus {
            yt_dlp: false,
            ffmpeg: false,
            ffprobe: false,
            agy: false,
        });
    let warnings = build_startup_warnings(analysis_backend, has_gemini_api_key, &tools);
    let active_progress = state.core.current_progress();
    let recuts = state
        .recut_states
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();

    json_no_store(
        StatusCode::OK,
        &StatusResponse {
            analysis_backend,
            has_gemini_api_key,
            tools,
            warnings,
            active_progress,
            recuts,
        },
    )
}

pub async fn list_recordings(State(state): State<AppState>) -> Response {
    let recordings = match state.core.list_recordings() {
        Ok(list) => list,
        Err(err) => return map_core_error(err),
    };
    let clips = match state.core.list_clips(None) {
        Ok(list) => list,
        Err(err) => return map_core_error(err),
    };

    let mut counts: HashMap<i64, usize> = HashMap::new();
    for clip in clips {
        *counts.entry(clip.recording_id).or_insert(0) += 1;
    }

    let dtos: Vec<RecordingDto> = recordings
        .into_iter()
        .map(|recording| {
            let clip_count = counts.get(&recording.id).copied().unwrap_or(0);
            RecordingDto {
                recording,
                clip_count,
            }
        })
        .collect();

    json_no_store(StatusCode::OK, &dtos)
}

pub async fn scan_recordings(State(state): State<AppState>) -> Response {
    match state.core.scan_channel().await {
        Ok(result) => {
            let _ = state.web_events_tx.send(WebEvent::Scan(result.clone()));
            json_no_store(StatusCode::OK, &result)
        }
        Err(err) => map_core_error(err),
    }
}

pub async fn enqueue_recording(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    match state.core.enqueue_recording(id) {
        Ok(rec) => json_no_store(StatusCode::OK, &rec),
        Err(err) => map_core_error(err),
    }
}

pub async fn retry_recording(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    match state.core.retry_recording(id) {
        Ok(rec) => json_no_store(StatusCode::OK, &rec),
        Err(err) => map_core_error(err),
    }
}

pub async fn list_clips(
    State(state): State<AppState>,
    Query(query): Query<ClipListQuery>,
) -> Response {
    let clips = match state.core.list_clips(query.recording_id) {
        Ok(list) => list,
        Err(err) => return map_core_error(err),
    };
    let recordings = match state.core.list_recordings() {
        Ok(list) => list,
        Err(err) => return map_core_error(err),
    };

    let rec_titles: HashMap<i64, String> =
        recordings.into_iter().map(|r| (r.id, r.title)).collect();

    let recuts = state
        .recut_states
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();

    let dtos: Vec<ClipDto> = clips
        .into_iter()
        .map(|clip| {
            let recording_title = rec_titles.get(&clip.recording_id).cloned();
            let recut = recuts.get(&clip.id).cloned();
            let file_exists = state
                .core
                .clip_file_path(clip.id)
                .map(|p| p.exists())
                .unwrap_or(false);
            ClipDto {
                clip,
                recording_title,
                recut,
                file_exists,
            }
        })
        .collect();

    json_no_store(StatusCode::OK, &dtos)
}

pub async fn get_clip(State(state): State<AppState>, AxumPath(id): AxumPath<i64>) -> Response {
    let clip = match state.core.get_clip(id) {
        Ok(Some(c)) => c,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                &format!("Klip bulunamadı (id={id})."),
            );
        }
        Err(err) => return map_core_error(err),
    };

    let recording_title = state
        .core
        .get_recording(clip.recording_id)
        .ok()
        .flatten()
        .map(|r| r.title);

    let recut = state
        .recut_states
        .read()
        .ok()
        .and_then(|g| g.get(&clip.id).cloned());

    let file_exists = state
        .core
        .clip_file_path(clip.id)
        .map(|p| p.exists())
        .unwrap_or(false);

    json_no_store(
        StatusCode::OK,
        &ClipDto {
            clip,
            recording_title,
            recut,
            file_exists,
        },
    )
}

pub struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => {
                let (status, msg) = match rejection {
                    JsonRejection::MissingJsonContentType(_) => (
                        StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        "Yalnızca application/json içerik türü desteklenir.",
                    ),
                    JsonRejection::BytesRejection(_) => (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "İstek gövdesi izin verilen boyutu aşıyor.",
                    ),
                    JsonRejection::JsonDataError(_) | JsonRejection::JsonSyntaxError(_) => (
                        StatusCode::BAD_REQUEST,
                        "Geçersiz JSON verisi veya beklenen alan türüyle uyumsuz değer.",
                    ),
                    _ => (StatusCode::BAD_REQUEST, "İstek gövdesi okunamadı."),
                };
                Err(error_response(status, msg))
            }
        }
    }
}

pub async fn recut_clip(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<i64>,
    ApiJson(req): ApiJson<RecutRequest>,
) -> Response {
    let clip = match state.core.get_clip(id) {
        Ok(Some(c)) => c,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                &format!("Klip bulunamadı (id={id})."),
            );
        }
        Err(err) => return map_core_error(err),
    };

    if !req.start_sec.is_finite() || !req.end_sec.is_finite() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Klip başlangıç ve bitiş zamanları geçerli sayılar olmalıdır.",
        );
    }
    if req.start_sec < 0.0 {
        return error_response(StatusCode::BAD_REQUEST, "Başlangıç zamanı negatif olamaz.");
    }
    if req.start_sec >= req.end_sec {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Başlangıç zamanı bitiş zamanından küçük olmalıdır.",
        );
    }
    if (req.end_sec - req.start_sec) < 1.0 {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Klip süresi en az 1 saniye olmalıdır.",
        );
    }

    let focus_x = req.focus_x.unwrap_or(clip.focus_x);
    if let Err(err) = validate_focus_x(focus_x) {
        return map_core_error(err);
    }

    let clean_title = match req.title {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty() {
                return error_response(StatusCode::BAD_REQUEST, "Klip başlığı boş olamaz.");
            }
            Some(trimmed)
        }
        None => None,
    };

    let full_hd_download = state
        .core
        .get_settings()
        .map(|s| s.full_hd_download)
        .unwrap_or(false);

    if full_hd_download {
        match state.core.recording_file_path(clip.recording_id) {
            Ok(source_path) => {
                if !source_path.exists() {
                    return error_response(
                        StatusCode::NOT_FOUND,
                        "Kaynak video dosyası bulunamadığı için klip yeniden kesilemiyor.",
                    );
                }
            }
            Err(err) => return map_core_error(err),
        }
    }

    let running_state = RecutState {
        clip_id: id,
        status: RecutPhase::Running,
        error: None,
    };

    {
        let Ok(mut guard) = state.recut_states.write() else {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "Durum kilidi alınamadı.");
        };
        if let Some(existing) = guard.get(&id) {
            if existing.status == RecutPhase::Running {
                return error_response(StatusCode::CONFLICT, "Bu klip zaten yeniden kesiliyor.");
            }
        }
        guard.insert(id, running_state.clone());
    }

    let _ = state
        .web_events_tx
        .send(WebEvent::Recut(running_state.clone()));

    let edit = ClipEdit {
        start_sec: req.start_sec,
        end_sec: req.end_sec,
        layout: req.layout,
        focus_x,
        title: clean_title,
    };

    let bg_state = state.clone();
    tokio::spawn(async move {
        match bg_state.core.edit_and_recut_clip(id, edit).await {
            Ok(updated_clip) => {
                if let Ok(mut guard) = bg_state.recut_states.write() {
                    guard.remove(&id);
                }
                let _ = bg_state
                    .web_events_tx
                    .send(WebEvent::RecutDone { clip: updated_clip });
            }
            Err(err) => {
                let failed = RecutState {
                    clip_id: id,
                    status: RecutPhase::Failed,
                    error: Some(err.to_string()),
                };
                if let Ok(mut guard) = bg_state.recut_states.write() {
                    guard.insert(id, failed.clone());
                }
                let _ = bg_state.web_events_tx.send(WebEvent::Recut(failed));
            }
        }
    });

    json_no_store(
        StatusCode::ACCEPTED,
        &RecutAcceptedResponse {
            clip,
            recut: running_state,
        },
    )
}

pub async fn delete_clip(State(state): State<AppState>, AxumPath(id): AxumPath<i64>) -> Response {
    if let Ok(guard) = state.recut_states.read() {
        if let Some(recut) = guard.get(&id) {
            if recut.status == RecutPhase::Running {
                return error_response(
                    StatusCode::CONFLICT,
                    "Yeniden kesilmekte olan klip silinemez.",
                );
            }
        }
    }

    match state.core.delete_clip(id).await {
        Ok(()) => {
            if let Ok(mut guard) = state.recut_states.write() {
                guard.remove(&id);
            }
            json_no_store(StatusCode::OK, &DeleteResponse { deleted: true, id })
        }
        Err(err) => map_core_error(err),
    }
}

pub async fn stream_clip_video(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<i64>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let path = match state.core.clip_file_path(id) {
        Ok(p) => p,
        Err(err) => return map_core_error(err),
    };
    stream_mp4_file(&path, &method, &headers, None).await
}

pub async fn download_clip_video(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<i64>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let clip = match state.core.get_clip(id) {
        Ok(Some(c)) => c,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                &format!("Klip bulunamadı (id={id})."),
            );
        }
        Err(err) => return map_core_error(err),
    };
    let path = match state.core.clip_file_path(id) {
        Ok(p) => p,
        Err(err) => return map_core_error(err),
    };
    let cd = build_content_disposition(clip.id, &clip.title);
    stream_mp4_file(&path, &method, &headers, Some(cd)).await
}

pub async fn get_settings(State(state): State<AppState>) -> Response {
    match state.core.get_settings() {
        Ok(settings) => json_no_store(StatusCode::OK, &settings),
        Err(err) => map_core_error(err),
    }
}

pub async fn update_settings(
    State(state): State<AppState>,
    ApiJson(settings): ApiJson<Settings>,
) -> Response {
    match state.core.update_settings(settings) {
        Ok(saved) => json_no_store(StatusCode::OK, &saved),
        Err(err) => map_core_error(err),
    }
}

pub async fn events_sse(State(state): State<AppState>) -> impl IntoResponse {
    let mut progress_rx = state.core.subscribe_progress();
    let mut web_rx = state.web_events_tx.subscribe();
    let mut shutdown_rx = state.shutdown_tx.subscribe();
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(64);

    if *shutdown_rx.borrow() {
        drop(tx);
        return Sse::new(ReceiverStream::new(rx)).keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("ping"),
        );
    }

    if let Some(current) = state.core.current_progress() {
        if let Ok(data) = serde_json::to_string(&current) {
            let _ = tx.try_send(Ok(Event::default().event("progress").data(data)));
        }
    }

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut shutdown_rx) => break,
                res = progress_rx.recv() => {
                    match res {
                        Ok(evt) => {
                            if let Ok(data) = serde_json::to_string(&evt) {
                                if tx.send(Ok(Event::default().event("progress").data(data))).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                res = web_rx.recv() => {
                    match res {
                        Ok(evt) => {
                            let event_name = match &evt {
                                WebEvent::Recut(_) => "recut",
                                WebEvent::RecutDone { .. } => "recut_done",
                                WebEvent::Scan(_) => "scan",
                            };
                            if let Ok(data) = serde_json::to_string(&evt) {
                                if tx.send(Ok(Event::default().event(event_name).data(data))).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    Sse::new(ReceiverStream::new(rx)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    )
}

async fn wait_for_shutdown(shutdown_rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    while shutdown_rx.changed().await.is_ok() {
        if *shutdown_rx.borrow() {
            return;
        }
    }
}

fn json_no_store<T: Serialize>(status: StatusCode, payload: &T) -> Response {
    match serde_json::to_string(payload) {
        Ok(body) => (
            status,
            [
                (
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/json; charset=utf-8"),
                ),
                (CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
            body,
        )
            .into_response(),
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "JSON yanıtı oluşturulamadı.",
        ),
    }
}

fn error_response(status: StatusCode, message: &str) -> Response {
    json_no_store(status, &json!({ "error": message }))
}

fn map_core_error(err: CoreError) -> Response {
    let status = match &err {
        CoreError::Validation(_) => StatusCode::BAD_REQUEST,
        CoreError::NotFound(_) => StatusCode::NOT_FOUND,
        CoreError::InvalidState(_) => StatusCode::CONFLICT,
        CoreError::MissingApiKey
        | CoreError::AgyAuthRequired
        | CoreError::ToolNotFound { .. }
        | CoreError::OutdatedYtDlp
        | CoreError::SubscriberOnly
        | CoreError::PrivateRecording
        | CoreError::RecordingUnavailable
        | CoreError::InsufficientDiskSpace { .. } => StatusCode::UNPROCESSABLE_ENTITY,
        CoreError::ExternalCommand { .. } | CoreError::Gemini(_) | CoreError::Agy(_) => {
            StatusCode::BAD_GATEWAY
        }
        CoreError::Database(_) | CoreError::Io(_) | CoreError::Json(_) | CoreError::Internal(_) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    error_response(status, &err.to_string())
}
