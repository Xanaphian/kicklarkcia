pub mod api;
pub mod range;
pub mod receiver;
pub mod remote;
pub mod security;
pub mod static_files;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::routing::{get, post, put};
use axum::Router;
use kicklarkcia_core::{ApiKeySource, CoreService};
use tokio::sync::{broadcast, watch};

use crate::api::{RecutState, SourcePrepareState, ToolsStatus, WebEvent};
use crate::receiver::ReceiverAccess;
use crate::remote::RemoteAccess;
use crate::security::security_middleware;

pub const DEFAULT_PORT: u16 = 4950;
pub const MAX_JSON_BODY_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub core: Arc<CoreService>,
    pub port: u16,
    pub api_key_source: ApiKeySource,
    pub tools_status: Arc<RwLock<ToolsStatus>>,
    pub recut_states: Arc<RwLock<HashMap<i64, RecutState>>>,
    pub prepare_states: Arc<RwLock<HashMap<i64, SourcePrepareState>>>,
    pub web_events_tx: broadcast::Sender<WebEvent>,
    pub shutdown_tx: watch::Sender<bool>,
    pub remote: Arc<RemoteAccess>,
    pub receiver: Arc<ReceiverAccess>,
}

impl AppState {
    pub fn new(
        core: Arc<CoreService>,
        port: u16,
        api_key_source: ApiKeySource,
        tools_status: ToolsStatus,
    ) -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        Self::with_shutdown(core, port, api_key_source, tools_status, shutdown_tx)
    }

    pub fn with_shutdown(
        core: Arc<CoreService>,
        port: u16,
        api_key_source: ApiKeySource,
        tools_status: ToolsStatus,
        shutdown_tx: watch::Sender<bool>,
    ) -> Self {
        let (web_events_tx, _) = broadcast::channel(64);
        let remote = Arc::new(RemoteAccess::load(core.data_dir()));
        let receiver = Arc::new(ReceiverAccess::load(core.data_dir()));
        Self {
            core,
            port,
            api_key_source,
            tools_status: Arc::new(RwLock::new(tools_status)),
            recut_states: Arc::new(RwLock::new(HashMap::new())),
            prepare_states: Arc::new(RwLock::new(HashMap::new())),
            web_events_tx,
            shutdown_tx,
            remote,
            receiver,
        }
    }
}

/// Router for the local site at `127.0.0.1`, without a login.
pub fn build_router(state: AppState) -> Router {
    app_routes()
        .route("/api/remote", get(remote::local_status))
        .route("/api/remote/password", put(remote::local_set_password))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_middleware,
        ))
        .with_state(state)
}

/// Pages and API shared by the local and the public site; callers add their own access checks.
pub(crate) fn app_routes() -> Router<AppState> {
    Router::new()
        // Static assets (embedded in binary)
        .route("/", get(static_files::index_html))
        .route("/static/styles.css", get(static_files::styles_css))
        .route("/static/app.js", get(static_files::app_js))
        .route("/static/api.js", get(static_files::api_js))
        .route("/static/icons.js", get(static_files::icons_js))
        .route("/static/format.js", get(static_files::format_js))
        .route("/static/clips.js", get(static_files::clips_js))
        .route("/static/editor.js", get(static_files::editor_js))
        .route("/static/recordings.js", get(static_files::recordings_js))
        .route("/static/settings.js", get(static_files::settings_js))
        .route("/static/favicon.svg", get(static_files::favicon_svg))
        .route("/static/rubik.ttf", get(static_files::rubik_ttf))
        // The receiver on the person's own computer
        .route("/api/receiver", get(receiver::status))
        .route(
            "/api/receiver/token",
            post(receiver::create_token).delete(receiver::delete_token),
        )
        .route("/api/receiver/clips", get(receiver::list_clips))
        // JSON API
        .route("/api/status", get(api::get_status))
        .route("/api/events", get(api::events_sse))
        .route("/api/recordings", get(api::list_recordings))
        .route("/api/recordings/scan", post(api::scan_recordings))
        .route("/api/recordings/{id}/enqueue", post(api::enqueue_recording))
        .route("/api/recordings/{id}/retry", post(api::retry_recording))
        .route("/api/clips", get(api::list_clips))
        .route(
            "/api/clips/{id}",
            get(api::get_clip).delete(api::delete_clip),
        )
        .route("/api/clips/{id}/recut", post(api::recut_clip))
        .route("/api/clips/{id}/prepare", post(api::prepare_clip_file))
        .route(
            "/api/clips/{id}/thumb",
            get(api::get_clip_thumb).head(api::get_clip_thumb),
        )
        .route(
            "/api/clips/{id}/strip",
            get(api::get_clip_strip).head(api::get_clip_strip),
        )
        .route(
            "/api/clips/{id}/source",
            get(api::stream_clip_source).head(api::stream_clip_source),
        )
        .route(
            "/api/clips/{id}/source/download",
            get(api::download_clip_source).head(api::download_clip_source),
        )
        .route(
            "/api/clips/{id}/source/prepare",
            post(api::prepare_clip_source),
        )
        .route(
            "/api/clips/{id}/video",
            get(api::stream_clip_video).head(api::stream_clip_video),
        )
        .route(
            "/api/clips/{id}/download",
            get(api::download_clip_video).head(api::download_clip_video),
        )
        .route(
            "/api/settings",
            get(api::get_settings).put(api::update_settings),
        )
        .fallback(not_found_handler)
        .layer(DefaultBodyLimit::max(MAX_JSON_BODY_BYTES))
}

async fn not_found_handler() -> impl axum::response::IntoResponse {
    (
        axum::http::StatusCode::NOT_FOUND,
        [(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json; charset=utf-8"),
        )],
        r#"{"error":"İstenen yol bulunamadı."}"#,
    )
}
