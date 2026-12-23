use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::HeaderValue;
use axum::response::{IntoResponse, Response};

const INDEX_HTML: &str = include_str!("../static/index.html");
const STYLES_CSS: &str = include_str!("../static/styles.css");
const APP_JS: &str = include_str!("../static/app.js");
const API_JS: &str = include_str!("../static/api.js");
const ICONS_JS: &str = include_str!("../static/icons.js");
const FORMAT_JS: &str = include_str!("../static/format.js");
const CLIPS_JS: &str = include_str!("../static/clips.js");
const EDITOR_JS: &str = include_str!("../static/editor.js");
const RECORDINGS_JS: &str = include_str!("../static/recordings.js");
const SETTINGS_JS: &str = include_str!("../static/settings.js");
const LOGIN_HTML: &str = include_str!("../static/login.html");
const LOGIN_JS: &str = include_str!("../static/login.js");
const FAVICON_SVG: &str = include_str!("../static/favicon.svg");

fn js_response(body: &'static str) -> Response {
    (
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("application/javascript; charset=utf-8"),
            ),
            (CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
        body,
    )
        .into_response()
}

pub async fn login_js() -> Response {
    js_response(LOGIN_JS)
}

pub async fn index_html() -> Response {
    html_response(INDEX_HTML)
}

pub async fn login_html() -> Response {
    html_response(LOGIN_HTML)
}

fn html_response(body: &'static str) -> Response {
    (
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
        body,
    )
        .into_response()
}

pub async fn styles_css() -> Response {
    (
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("text/css; charset=utf-8"),
            ),
            (CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
        STYLES_CSS,
    )
        .into_response()
}

pub async fn app_js() -> Response {
    js_response(APP_JS)
}

pub async fn api_js() -> Response {
    js_response(API_JS)
}

pub async fn icons_js() -> Response {
    js_response(ICONS_JS)
}

pub async fn format_js() -> Response {
    js_response(FORMAT_JS)
}

pub async fn clips_js() -> Response {
    js_response(CLIPS_JS)
}

pub async fn editor_js() -> Response {
    js_response(EDITOR_JS)
}

pub async fn recordings_js() -> Response {
    js_response(RECORDINGS_JS)
}

pub async fn settings_js() -> Response {
    js_response(SETTINGS_JS)
}

pub async fn favicon_svg() -> Response {
    (
        [
            (CONTENT_TYPE, HeaderValue::from_static("image/svg+xml")),
            (
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=3600"),
            ),
        ],
        FAVICON_SVG,
    )
        .into_response()
}

pub async fn rubik_ttf() -> Response {
    (
        [
            (CONTENT_TYPE, HeaderValue::from_static("font/ttf")),
            (
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            ),
        ],
        kicklarkcia_core::RUBIK_FONT_BYTES,
    )
        .into_response()
}
