pub mod api;
pub mod range;
pub mod security;
pub mod static_files;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::routing::{get, post};
use axum::Router;
use kicklarkcia_core::{ApiKeySource, CoreService};
use tokio::sync::{broadcast, watch};

use crate::api::{RecutState, ToolsStatus, WebEvent};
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
    pub web_events_tx: broadcast::Sender<WebEvent>,
    pub shutdown_tx: watch::Sender<bool>,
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
        Self {
            core,
            port,
            api_key_source,
            tools_status: Arc::new(RwLock::new(tools_status)),
            recut_states: Arc::new(RwLock::new(HashMap::new())),
            web_events_tx,
            shutdown_tx,
        }
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        // Static assets (embedded in binary)
        .route("/", get(static_files::index_html))
        .route("/static/styles.css", get(static_files::styles_css))
        .route("/static/app.js", get(static_files::app_js))
        .route("/static/favicon.svg", get(static_files::favicon_svg))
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
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_middleware,
        ))
        .with_state(state)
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
