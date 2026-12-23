//! Access from the internet: a second loopback listener where every request needs a login.
//!
//! The tunnel only ever points at this listener, so what is public does not depend on a header.
//! `uzak-erisim.json` turns it on, `uzak-giris.json` holds the password hash and failed attempts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::header::{CACHE_CONTROL, COOKIE, HOST, LOCATION, ORIGIN, RETRY_AFTER, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tower::ServiceExt;

use crate::security::{is_allowed_json_body, json_error, single_header, with_security_headers};
use crate::{app_routes, static_files, AppState};

const CONFIG_FILE: &str = "uzak-erisim.json";
const LOGIN_FILE: &str = "uzak-giris.json";
const COOKIE_NAME: &str = "__Secure-kicklarkcia";
const SESSION_SEC: u64 = 7 * 24 * 60 * 60;
const MAX_SESSIONS: usize = 200;
const MAX_LOGIN_BODY: usize = 4 * 1024;
const MIN_PASSWORD_CHARS: usize = 6;
const MAX_PASSWORD_CHARS: usize = 128;
const DAY_SEC: i64 = 24 * 60 * 60;
const MAX_TRACKED_ADDRESSES: usize = 5_000;

/// Failures allowed before waiting starts; then the wait doubles with every failure.
struct Limit {
    free_failures: u32,
    first_wait_sec: i64,
    max_wait_sec: i64,
}

const ADDRESS_LIMIT: Limit = Limit {
    free_failures: 5,
    first_wait_sec: 60,
    max_wait_sec: DAY_SEC,
};
const GLOBAL_LIMIT: Limit = Limit {
    free_failures: 20,
    first_wait_sec: 5 * 60,
    max_wait_sec: 6 * 60 * 60,
};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RawConfig {
    public_url: String,
    port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteConfig {
    /// `https://xanaphian.com`
    pub origin: String,
    /// `xanaphian.com`
    pub host: String,
    /// `/larkcia`, without a slash at the end; empty for the root of a domain.
    pub base_path: String,
    pub port: u16,
}

impl RemoteConfig {
    pub fn new(public_url: &str, port: u16) -> Result<Self, String> {
        let rest = public_url
            .strip_prefix("https://")
            .ok_or("Uzak adres https:// ile başlamalıdır.")?;
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host_ok = !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'));
        let path = path.trim_end_matches('/');
        let path_ok = path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if !host_ok || !path_ok || port == 0 {
            return Err("Uzak adres geçersiz (örnek: https://ornek.com/klipler).".to_string());
        }
        Ok(Self {
            origin: format!("https://{host}"),
            host: host.to_string(),
            base_path: if path.is_empty() {
                String::new()
            } else {
                format!("/{path}")
            },
            port,
        })
    }

    pub fn public_url(&self) -> String {
        format!("{}{}/", self.origin, self.base_path)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Failures {
    count: u32,
    locked_until: i64,
    last: i64,
}

impl Failures {
    fn wait_sec(&self, now: i64) -> i64 {
        (self.locked_until - now).max(0)
    }

    fn forget_if_old(&mut self, now: i64) {
        if self.wait_sec(now) == 0 && now - self.last > DAY_SEC {
            *self = Self::default();
        }
    }

    fn add(&mut self, limit: &Limit, now: i64) {
        self.count = self.count.saturating_add(1);
        self.last = now;
        if self.count >= limit.free_failures {
            let doublings = (self.count - limit.free_failures).min(20);
            let wait = (limit.first_wait_sec << doublings).min(limit.max_wait_sec);
            self.locked_until = now + wait;
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct LoginData {
    password_hash: Option<String>,
    #[serde(default)]
    all: Failures,
    #[serde(default)]
    addresses: HashMap<String, Failures>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoginError {
    NoPassword,
    Wrong,
    Wait(i64),
    Internal,
}

pub struct RemoteAccess {
    login_path: PathBuf,
    config: Option<RemoteConfig>,
    config_error: Option<String>,
    /// Held during a whole attempt, so parallel guesses cannot slip past the counters.
    login: tokio::sync::Mutex<LoginData>,
    sessions: Mutex<HashMap<String, Instant>>,
}

impl RemoteAccess {
    pub fn load(data_dir: &Path) -> Self {
        let (config, config_error) = match std::fs::read_to_string(data_dir.join(CONFIG_FILE)) {
            Ok(raw) => match serde_json::from_str::<RawConfig>(&raw)
                .map_err(|e| e.to_string())
                .and_then(|c| RemoteConfig::new(&c.public_url, c.port))
            {
                Ok(config) => (Some(config), None),
                Err(err) => (None, Some(format!("{CONFIG_FILE} okunamadı: {err}"))),
            },
            Err(_) => (None, None),
        };
        // An unreadable file means "no password", and without a password nobody can sign in.
        let login_path = data_dir.join(LOGIN_FILE);
        let login = std::fs::read_to_string(&login_path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        Self {
            login_path,
            config,
            config_error,
            login: tokio::sync::Mutex::new(login),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> Option<&RemoteConfig> {
        self.config.as_ref()
    }

    pub fn config_error(&self) -> Option<&str> {
        self.config_error.as_deref()
    }

    fn save(&self, data: &LoginData) -> std::io::Result<()> {
        let tmp = self.login_path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(data)?)?;
        std::fs::rename(&tmp, &self.login_path)
    }

    /// Sets the password, signs everybody out and clears all waiting times.
    pub async fn set_password(&self, password: String) -> Result<(), String> {
        let chars = password.chars().count();
        if !(MIN_PASSWORD_CHARS..=MAX_PASSWORD_CHARS).contains(&chars) {
            return Err(format!(
                "Şifre {MIN_PASSWORD_CHARS} ile {MAX_PASSWORD_CHARS} karakter arasında olmalıdır."
            ));
        }
        let hash = tokio::task::spawn_blocking(move || hash_password(&password))
            .await
            .ok()
            .flatten()
            .ok_or("Şifre kaydedilemedi.")?;
        let mut login = self.login.lock().await;
        let next = LoginData {
            password_hash: Some(hash),
            ..LoginData::default()
        };
        self.save(&next)
            .map_err(|_| "Şifre dosyaya yazılamadı.".to_string())?;
        *login = next;
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.clear();
        }
        Ok(())
    }

    /// Returns a new session token if `password` is right and `address` may try now.
    pub async fn sign_in(
        &self,
        password: String,
        address: &str,
        now: i64,
    ) -> Result<String, LoginError> {
        let mut login = self.login.lock().await;
        let hash = login.password_hash.clone().ok_or(LoginError::NoPassword)?;

        login.all.forget_if_old(now);
        login
            .addresses
            .retain(|_, f| f.wait_sec(now) > 0 || now - f.last <= DAY_SEC);
        let address_wait = login.addresses.get(address).map_or(0, |f| f.wait_sec(now));
        let wait = login.all.wait_sec(now).max(address_wait);
        if wait > 0 {
            return Err(LoginError::Wait(wait));
        }

        // Counted and stored as a failure first: a crash or restart cannot give free guesses.
        let before = login.all.clone();
        login.all.add(&GLOBAL_LIMIT, now);
        if login.addresses.len() < MAX_TRACKED_ADDRESSES || login.addresses.contains_key(address) {
            login
                .addresses
                .entry(address.to_string())
                .or_default()
                .add(&ADDRESS_LIMIT, now);
        }
        self.save(&login).map_err(|_| LoginError::Internal)?;

        let right = tokio::task::spawn_blocking(move || verify_password(&password, &hash))
            .await
            .unwrap_or(false);
        if !right {
            return Err(LoginError::Wrong);
        }

        login.all = before;
        login.addresses.remove(address);
        self.save(&login).map_err(|_| LoginError::Internal)?;
        self.new_session().ok_or(LoginError::Internal)
    }

    fn new_session(&self) -> Option<String> {
        let token = random_token()?;
        let mut sessions = self.sessions.lock().ok()?;
        let now = Instant::now();
        sessions.retain(|_, until| *until > now);
        if sessions.len() >= MAX_SESSIONS {
            let oldest = sessions.iter().min_by_key(|(_, t)| **t)?.0.clone();
            sessions.remove(&oldest);
        }
        sessions.insert(token.clone(), now + Duration::from_secs(SESSION_SEC));
        Some(token)
    }

    fn session_is_valid(&self, headers: &HeaderMap) -> bool {
        session_token(headers).is_some_and(|token| {
            self.sessions
                .lock()
                .is_ok_and(|s| s.get(token).is_some_and(|until| *until > Instant::now()))
        })
    }

    fn sign_out(&self, headers: &HeaderMap) {
        if let (Some(token), Ok(mut sessions)) = (session_token(headers), self.sessions.lock()) {
            sessions.remove(token);
        }
    }
}

/// 256 random bits as 64 hex digits.
pub(crate) fn random_token() -> Option<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn hash_password(password: &str) -> Option<String> {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).ok()?;
    let salt = SaltString::encode_b64(&salt).ok()?;
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .ok()
        .map(|h| h.to_string())
}

fn verify_password(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|parsed| {
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    })
}

fn session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| {
            pair.trim()
                .strip_prefix(COOKIE_NAME)
                .and_then(|r| r.strip_prefix('='))
        })
}

/// The visitor's address as reported by our own Worker (`cloudflare/worker.js`); IPv6 is counted per /64 network.
fn visitor_address(headers: &HeaderMap) -> String {
    match single_header(headers, "x-kicklarkcia-adres").and_then(|v| v.parse().ok()) {
        Some(std::net::IpAddr::V4(ip)) => ip.to_string(),
        Some(std::net::IpAddr::V6(ip)) => {
            let s = ip.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
        None => "bilinmiyor".to_string(),
    }
}

// ---- Local site: show the state and set the password --------------------------------------

#[derive(Deserialize)]
pub struct PasswordBody {
    password: String,
}

pub async fn local_status(State(state): State<AppState>) -> Response {
    let remote = &state.remote;
    let login = remote.login.lock().await;
    let wait = login.all.wait_sec(now_sec());
    no_store(
        Json(json!({
            "remote": false,
            "public_url": remote.config().map(RemoteConfig::public_url),
            "password_set": login.password_hash.is_some(),
            "locked_sec": wait,
        }))
        .into_response(),
    )
}

pub async fn local_set_password(
    State(state): State<AppState>,
    body: Result<Json<PasswordBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return json_error(StatusCode::BAD_REQUEST, "Geçersiz istek.");
    };
    match state.remote.set_password(body.password).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(message) => json_error(StatusCode::BAD_REQUEST, &message),
    }
}

// ---- Public site --------------------------------------------------------------------------

#[derive(Clone)]
struct PublicState {
    app: AppState,
    config: RemoteConfig,
    inner: Router,
}

/// Router for the listener behind the tunnel.
pub fn build_public_router(state: AppState, config: RemoteConfig) -> Router {
    let inner = app_routes().with_state(state.clone());
    Router::new()
        .fallback(public_entry)
        .with_state(PublicState {
            app: state,
            config,
            inner,
        })
}

async fn public_entry(State(public): State<PublicState>, req: Request) -> Response {
    let mut response = handle_public(public, req).await;
    // Nothing behind the login may stay in a shared cache.
    let headers = response.headers_mut();
    let private = headers
        .get(CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .map_or("private, no-store".to_string(), |v| {
            v.replace("public", "private")
        });
    if let Ok(value) = HeaderValue::from_str(&private) {
        headers.insert(CACHE_CONTROL, value);
    }
    with_security_headers(response)
}

async fn handle_public(public: PublicState, mut req: Request) -> Response {
    let config = &public.config;
    let remote = &public.app.remote;
    let headers = req.headers();

    let host = single_header(headers, HOST);
    let local_host = format!("127.0.0.1:{}", config.port);
    if host != Some(config.host.as_str()) && host != Some(local_host.as_str()) {
        return json_error(StatusCode::FORBIDDEN, "Geçersiz Host başlığı.");
    }

    let full_path = req.uri().path().to_string();
    if !config.base_path.is_empty() && full_path == config.base_path {
        return redirect(&format!("{}/", config.base_path));
    }
    let Some(path) = full_path
        .strip_prefix(&config.base_path)
        .filter(|p| p.starts_with('/'))
        .map(str::to_string)
    else {
        return json_error(StatusCode::NOT_FOUND, "İstenen yol bulunamadı.");
    };

    let reading = matches!(*req.method(), Method::GET | Method::HEAD);
    if !reading {
        if single_header(headers, ORIGIN) != Some(config.origin.as_str()) {
            return json_error(StatusCode::FORBIDDEN, "Geçersiz veya eksik Origin başlığı.");
        }
        if !is_allowed_json_body(headers) {
            return json_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Yalnızca application/json içerik türü desteklenir.",
            );
        }
    }

    let signed_in = remote.session_is_valid(headers);
    match (reading, path.as_str()) {
        (true, "/giris") if signed_in => return redirect(&format!("{}/", config.base_path)),
        (true, "/giris") => return static_files::login_html().await,
        (true, "/static/login.js") => return static_files::login_js().await,
        (true, "/static/styles.css") => return static_files::styles_css().await,
        (true, "/static/rubik.ttf") => return static_files::rubik_ttf().await,
        (true, "/static/favicon.svg") => return static_files::favicon_svg().await,
        (false, "/api/login") if *req.method() == Method::POST => return login(&public, req).await,
        _ => {}
    }

    // Checks its own token, and gives nothing but the list of clips.
    let for_receiver = reading && path == "/api/receiver/clips";
    if !signed_in && !for_receiver {
        return if reading && path == "/" {
            redirect(&format!("{}/giris", config.base_path))
        } else {
            json_error(StatusCode::UNAUTHORIZED, "Giriş yapmalısın.")
        };
    }

    match (reading, path.as_str()) {
        (true, "/api/remote") => return no_store(Json(json!({ "remote": true })).into_response()),
        (false, "/api/logout") if *req.method() == Method::POST => {
            remote.sign_out(headers);
            return with_cookie(StatusCode::NO_CONTENT.into_response(), config, "", 0);
        }
        _ => {}
    }

    let path_and_query = match req.uri().query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    };
    let Ok(uri) = path_and_query.parse::<Uri>() else {
        return json_error(StatusCode::BAD_REQUEST, "Geçersiz adres.");
    };
    *req.uri_mut() = uri;
    match public.inner.oneshot(req).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

async fn login(public: &PublicState, req: Request<Body>) -> Response {
    let address = visitor_address(req.headers());
    let Some(body) = to_bytes(req.into_body(), MAX_LOGIN_BODY)
        .await
        .ok()
        .and_then(|b| serde_json::from_slice::<PasswordBody>(&b).ok())
    else {
        return json_error(StatusCode::BAD_REQUEST, "Geçersiz istek.");
    };

    let remote = &public.app.remote;
    match remote.sign_in(body.password, &address, now_sec()).await {
        Ok(token) => with_cookie(
            StatusCode::NO_CONTENT.into_response(),
            &public.config,
            &token,
            SESSION_SEC,
        ),
        Err(LoginError::NoPassword) => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Henüz şifre belirlenmedi. Şifre, sitenin çalıştığı bilgisayardaki Ayarlar sayfasından yazılır.",
        ),
        Err(LoginError::Wrong) => json_error(StatusCode::UNAUTHORIZED, "Şifre yanlış."),
        Err(LoginError::Wait(sec)) => {
            let mut response = json_error(
                StatusCode::TOO_MANY_REQUESTS,
                &format!(
                    "Çok fazla yanlış deneme oldu. {} sonra tekrar dene.",
                    wait_text(sec)
                ),
            );
            if let Ok(value) = HeaderValue::from_str(&sec.to_string()) {
                response.headers_mut().insert(RETRY_AFTER, value);
            }
            response
        }
        Err(LoginError::Internal) => {
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Giriş yapılamadı.")
        }
    }
}

fn wait_text(sec: i64) -> String {
    if sec > 5400 {
        format!("Yaklaşık {} saat", (sec + 1800) / 3600)
    } else {
        format!("{} dakika", (sec + 59) / 60)
    }
}

fn with_cookie(
    mut response: Response,
    config: &RemoteConfig,
    token: &str,
    max_age: u64,
) -> Response {
    let path = if config.base_path.is_empty() {
        "/"
    } else {
        &config.base_path
    };
    let cookie = format!(
        "{COOKIE_NAME}={token}; Path={path}; Max-Age={max_age}; HttpOnly; Secure; SameSite=Lax"
    );
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(SET_COOKIE, value);
    }
    no_store(response)
}

fn redirect(to: &str) -> Response {
    let mut response = StatusCode::SEE_OTHER.into_response();
    if let Ok(value) = HeaderValue::from_str(to) {
        response.headers_mut().insert(LOCATION, value);
    }
    no_store(response)
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(crate) fn now_sec() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}
