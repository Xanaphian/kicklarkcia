use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::header::{HeaderMap, CONTENT_LENGTH, CONTENT_TYPE, RETRY_AFTER};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::json;
use tracing::{debug, warn};

use crate::analysis::{build_turkish_analysis_prompt, parse_chunk_candidates_json, ChunkPlan};
use crate::error::{redact_secret, CoreError, Result, SecretKey};
use crate::models::ClipCandidate;
use crate::settings::validate_gemini_model;

pub const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";
const API_KEY_HEADER: &str = "x-goog-api-key";

#[derive(Debug, Clone)]
pub enum ApiKeySource {
    Env,
    Fixed(SecretKey),
    Missing,
}

impl ApiKeySource {
    pub fn resolve(&self) -> Result<SecretKey> {
        match self {
            Self::Env => match std::env::var("GEMINI_API_KEY") {
                Ok(val) if !val.trim().is_empty() => Ok(SecretKey::new(val.trim().to_string())),
                _ => Err(CoreError::MissingApiKey),
            },
            Self::Fixed(key) => {
                if key.expose().trim().is_empty() {
                    Err(CoreError::MissingApiKey)
                } else {
                    Ok(key.clone())
                }
            }
            Self::Missing => Err(CoreError::MissingApiKey),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RetryConfig {
    pub max_retries: usize,
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub poll_interval: Duration,
    pub max_polls: usize,
    pub max_parse_retries: usize,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 4,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(60),
            poll_interval: Duration::from_secs(2),
            max_polls: 180,
            max_parse_retries: 2,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GeminiClient {
    http: Client,
    base_url: String,
    retry: RetryConfig,
}

#[derive(Debug, Clone)]
struct UploadedFile {
    name: String,
    uri: String,
    state: String,
}

impl GeminiClient {
    pub fn new(base_url: impl Into<String>, retry: RetryConfig) -> Result<Self> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(600))
            .build()
            .map_err(|e| CoreError::Internal(format!("HTTP istemcisi başlatılamadı: {e}")))?;

        let base = base_url.into().trim_end_matches('/').to_string();
        Ok(Self {
            http,
            base_url: base,
            retry,
        })
    }

    /// Uploads a chunk via resumable upload, polls until ACTIVE, calls generateContent
    /// with structured JSON output and low media resolution, and ALWAYS deletes the uploaded file.
    #[allow(clippy::too_many_arguments)]
    pub async fn analyze_chunk(
        &self,
        api_key: &SecretKey,
        model: &str,
        chunk_file: &Path,
        display_name: &str,
        chunk: ChunkPlan,
        video_duration_sec: f64,
        min_clip_sec: u32,
        max_clip_sec: u32,
    ) -> Result<Vec<ClipCandidate>> {
        validate_gemini_model(model)?;

        let uploaded = self
            .resumable_upload(api_key, chunk_file, display_name)
            .await?;

        let result = self
            .poll_and_generate(
                api_key,
                model,
                &uploaded,
                chunk,
                video_duration_sec,
                min_clip_sec,
                max_clip_sec,
            )
            .await;

        if let Err(del_err) = self.delete_file(api_key, &uploaded.name).await {
            let safe_msg = redact_secret(&del_err.to_string(), api_key.expose());
            warn!(
                file_name = %uploaded.name,
                error = %safe_msg,
                "Gemini yüklenen dosyası silinemedi"
            );
        }

        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn poll_and_generate(
        &self,
        api_key: &SecretKey,
        model: &str,
        uploaded: &UploadedFile,
        chunk: ChunkPlan,
        video_duration_sec: f64,
        min_clip_sec: u32,
        max_clip_sec: u32,
    ) -> Result<Vec<ClipCandidate>> {
        let active_file = self.wait_until_active(api_key, uploaded).await?;
        let prompt =
            build_turkish_analysis_prompt(chunk.duration_sec(), min_clip_sec, max_clip_sec);

        let mut last_parse_err: Option<CoreError> = None;
        for attempt in 0..=self.retry.max_parse_retries {
            let raw_text = self
                .generate_content(api_key, model, &active_file.uri, &prompt)
                .await?;

            match parse_chunk_candidates_json(
                &raw_text,
                chunk,
                video_duration_sec,
                min_clip_sec,
                max_clip_sec,
            ) {
                Ok(candidates) => return Ok(candidates),
                Err(err) => {
                    warn!(
                        attempt,
                        max_parse_retries = self.retry.max_parse_retries,
                        error = %err,
                        "Gemini JSON yanıtı ayrıştırılamadı, tekrar denenecek"
                    );
                    last_parse_err = Some(err);
                }
            }
        }

        Err(last_parse_err
            .unwrap_or_else(|| CoreError::Gemini("Gemini yanıtı ayrıştırılamadı.".to_string())))
    }

    async fn resumable_upload(
        &self,
        api_key: &SecretKey,
        chunk_file: &Path,
        display_name: &str,
    ) -> Result<UploadedFile> {
        let meta = tokio::fs::metadata(chunk_file).await?;
        let num_bytes = meta.len();

        let start_url = format!("{}/upload/v1beta/files", self.base_url);
        let init_body = json!({
            "file": {
                "display_name": display_name
            }
        });

        let mut attempt = 0usize;
        loop {
            let start_resp = self
                .http
                .post(&start_url)
                .header(API_KEY_HEADER, api_key.expose())
                .header("X-Goog-Upload-Protocol", "resumable")
                .header("X-Goog-Upload-Command", "start")
                .header("X-Goog-Upload-Header-Content-Length", num_bytes.to_string())
                .header("X-Goog-Upload-Header-Content-Type", "video/mp4")
                .header(CONTENT_TYPE, "application/json")
                .json(&init_body)
                .send()
                .await;

            let upload_url = match self
                .handle_response_or_retry(start_resp, api_key, attempt, "Dosya yükleme başlatma")
                .await?
            {
                RetryAction::Retry(delay) => {
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                    continue;
                }
                RetryAction::Success(resp) => resp
                    .headers()
                    .get("x-goog-upload-url")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        CoreError::Gemini(
                            "Gemini yanıtında X-Goog-Upload-URL başlığı eksik.".to_string(),
                        )
                    })?,
            };

            let file = tokio::fs::File::open(chunk_file).await?;
            let upload_resp = self
                .http
                .post(&upload_url)
                .header(API_KEY_HEADER, api_key.expose())
                .header(CONTENT_LENGTH, num_bytes)
                .header("X-Goog-Upload-Offset", "0")
                .header("X-Goog-Upload-Command", "upload, finalize")
                .body(reqwest::Body::from(file))
                .send()
                .await;

            match self
                .handle_response_or_retry(upload_resp, api_key, attempt, "Dosya yükleme")
                .await?
            {
                RetryAction::Retry(delay) => {
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                }
                RetryAction::Success(resp) => {
                    let body = resp
                        .text()
                        .await
                        .map_err(|e| sanitize_reqwest_error(e, api_key, "Dosya yükleme yanıtı"))?;
                    return parse_file_resource(&body, api_key);
                }
            }
        }
    }

    async fn wait_until_active(
        &self,
        api_key: &SecretKey,
        initial: &UploadedFile,
    ) -> Result<UploadedFile> {
        let mut current = initial.clone();

        for poll_idx in 0..=self.retry.max_polls {
            match current.state.as_str() {
                "ACTIVE" => return Ok(current),
                "FAILED" => {
                    return Err(CoreError::Gemini(format!(
                        "Gemini yüklenen videoyu işleyemedi (state=FAILED, dosya={}).",
                        current.name
                    )));
                }
                _ => {
                    if poll_idx == self.retry.max_polls {
                        return Err(CoreError::Gemini(
                            "Gemini dosya işleme zaman aşımına uğradı.".to_string(),
                        ));
                    }
                    debug!(
                        file_name = %current.name,
                        state = %current.state,
                        poll_idx,
                        "Gemini dosyasının ACTIVE olması bekleniyor"
                    );
                    tokio::time::sleep(self.retry.poll_interval).await;
                    current = self.get_file(api_key, &current.name).await?;
                }
            }
        }

        Err(CoreError::Gemini(
            "Gemini dosya durumu doğrulanamadı.".to_string(),
        ))
    }

    async fn get_file(&self, api_key: &SecretKey, file_name: &str) -> Result<UploadedFile> {
        let normalized = normalize_file_resource_path(file_name);
        let url = format!("{}/v1beta/{normalized}", self.base_url);

        let mut attempt = 0usize;
        loop {
            let resp = self
                .http
                .get(&url)
                .header(API_KEY_HEADER, api_key.expose())
                .send()
                .await;

            match self
                .handle_response_or_retry(resp, api_key, attempt, "Dosya durumu sorgulama")
                .await?
            {
                RetryAction::Retry(delay) => {
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                }
                RetryAction::Success(ok_resp) => {
                    let body = ok_resp
                        .text()
                        .await
                        .map_err(|e| sanitize_reqwest_error(e, api_key, "Dosya durumu yanıtı"))?;
                    return parse_file_resource(&body, api_key);
                }
            }
        }
    }

    async fn generate_content(
        &self,
        api_key: &SecretKey,
        model: &str,
        file_uri: &str,
        prompt: &str,
    ) -> Result<String> {
        let url = format!("{}/v1beta/models/{model}:generateContent", self.base_url);
        let body = build_generate_content_request(file_uri, prompt);

        let mut attempt = 0usize;
        loop {
            let resp = self
                .http
                .post(&url)
                .header(API_KEY_HEADER, api_key.expose())
                .header(CONTENT_TYPE, "application/json")
                .json(&body)
                .send()
                .await;

            match self
                .handle_response_or_retry(resp, api_key, attempt, "İçerik analizi")
                .await?
            {
                RetryAction::Retry(delay) => {
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                }
                RetryAction::Success(ok_resp) => {
                    let text = ok_resp
                        .text()
                        .await
                        .map_err(|e| sanitize_reqwest_error(e, api_key, "İçerik analizi yanıtı"))?;
                    return extract_generated_text(&text, api_key);
                }
            }
        }
    }

    async fn delete_file(&self, api_key: &SecretKey, file_name: &str) -> Result<()> {
        let normalized = normalize_file_resource_path(file_name);
        let url = format!("{}/v1beta/{normalized}", self.base_url);

        let mut attempt = 0usize;
        loop {
            let resp = self
                .http
                .delete(&url)
                .header(API_KEY_HEADER, api_key.expose())
                .send()
                .await;

            match resp {
                Ok(r) if r.status().is_success() || r.status() == StatusCode::NOT_FOUND => {
                    return Ok(());
                }
                other => match self
                    .handle_response_or_retry(other, api_key, attempt, "Dosya silme")
                    .await?
                {
                    RetryAction::Retry(delay) => {
                        attempt += 1;
                        tokio::time::sleep(delay).await;
                    }
                    RetryAction::Success(_) => return Ok(()),
                },
            }
        }
    }

    async fn handle_response_or_retry(
        &self,
        resp: std::result::Result<reqwest::Response, reqwest::Error>,
        api_key: &SecretKey,
        attempt: usize,
        context: &str,
    ) -> Result<RetryAction> {
        match resp {
            Ok(r) => {
                let status = r.status();
                if status.is_success() {
                    return Ok(RetryAction::Success(r));
                }

                let headers = r.headers().clone();
                let body_snippet = r.text().await.unwrap_or_default();
                let safe_body =
                    redact_secret(&truncate_snippet(&body_snippet, 512), api_key.expose());

                if is_retryable_status(status) && attempt < self.retry.max_retries {
                    let delay = compute_retry_delay(
                        &headers,
                        attempt,
                        self.retry.base_delay,
                        self.retry.max_delay,
                    );
                    warn!(
                        status = status.as_u16(),
                        attempt,
                        delay_ms = delay.as_millis() as u64,
                        context,
                        "Gemini geçici hata döndü, tekrar denenecek"
                    );
                    return Ok(RetryAction::Retry(delay));
                }

                let is_invalid_key_400 = status == StatusCode::BAD_REQUEST
                    && body_snippet
                        .to_ascii_lowercase()
                        .contains("api key not valid");

                if status == StatusCode::UNAUTHORIZED
                    || status == StatusCode::FORBIDDEN
                    || is_invalid_key_400
                {
                    return Err(CoreError::Gemini(
                        "Gemini API anahtarı geçersiz veya yetkisiz.".to_string(),
                    ));
                }

                Err(CoreError::Gemini(format!(
                    "{context} başarısız oldu (HTTP {}): {safe_body}",
                    status.as_u16()
                )))
            }
            Err(err) => {
                let retryable = err.is_connect() || err.is_timeout() || err.is_request();
                if retryable && attempt < self.retry.max_retries {
                    let delay =
                        exponential_backoff(attempt, self.retry.base_delay, self.retry.max_delay);
                    warn!(
                        attempt,
                        delay_ms = delay.as_millis() as u64,
                        context,
                        "Gemini bağlantı hatası, tekrar denenecek"
                    );
                    return Ok(RetryAction::Retry(delay));
                }

                Err(sanitize_reqwest_error(err, api_key, context))
            }
        }
    }
}

enum RetryAction {
    Success(reqwest::Response),
    Retry(Duration),
}

fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn exponential_backoff(attempt: usize, base: Duration, max: Duration) -> Duration {
    let shift = attempt.min(10) as u32;
    let factor = 1u32 << shift;
    base.saturating_mul(factor).min(max)
}

pub(crate) fn compute_retry_delay(
    headers: &HeaderMap,
    attempt: usize,
    base: Duration,
    max: Duration,
) -> Duration {
    if let Some(ra) = parse_retry_after(headers, Utc::now()) {
        return ra.min(max);
    }
    exponential_backoff(attempt, base, max)
}

pub(crate) fn parse_retry_after(headers: &HeaderMap, now: DateTime<Utc>) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(raw) {
        let diff = dt.with_timezone(&Utc) - now;
        let secs = diff.num_seconds().max(0) as u64;
        return Some(Duration::from_secs(secs));
    }
    None
}

fn normalize_file_resource_path(file_name: &str) -> String {
    let trimmed = file_name.trim_start_matches('/');
    if trimmed.starts_with("files/") {
        trimmed.to_string()
    } else {
        format!("files/{trimmed}")
    }
}

fn build_generate_content_request(file_uri: &str, prompt: &str) -> serde_json::Value {
    json!({
        "contents": [
            {
                "parts": [
                    {
                        "fileData": {
                            "mimeType": "video/mp4",
                            "fileUri": file_uri
                        }
                    },
                    {
                        "text": prompt
                    }
                ]
            }
        ],
        "generationConfig": {
            "responseMimeType": "application/json",
            "responseSchema": {
                "type": "OBJECT",
                "properties": {
                    "clips": {
                        "type": "ARRAY",
                        "items": {
                            "type": "OBJECT",
                            "properties": {
                                "start": { "type": "STRING" },
                                "end": { "type": "STRING" },
                                "title": { "type": "STRING" },
                                "reason": { "type": "STRING" },
                                "score": { "type": "INTEGER" },
                                "focus_x": { "type": "NUMBER" }
                            },
                            "required": ["start", "end", "title", "reason", "score", "focus_x"]
                        }
                    }
                },
                "required": ["clips"]
            },
            "mediaResolution": "MEDIA_RESOLUTION_LOW"
        }
    })
}

#[derive(Debug, Deserialize)]
struct FileResourceEnvelope {
    file: Option<FileResourceBody>,
    name: Option<String>,
    uri: Option<String>,
    state: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FileResourceBody {
    name: Option<String>,
    uri: Option<String>,
    state: Option<String>,
}

fn parse_file_resource(body: &str, api_key: &SecretKey) -> Result<UploadedFile> {
    let parsed: FileResourceEnvelope = serde_json::from_str(body).map_err(|e| {
        let safe = redact_secret(&e.to_string(), api_key.expose());
        CoreError::Gemini(format!("Gemini dosya yanıtı ayrıştırılamadı: {safe}"))
    })?;

    let (name, uri, state) = if let Some(f) = parsed.file {
        (f.name, f.uri, f.state)
    } else {
        (parsed.name, parsed.uri, parsed.state)
    };

    let name = name.ok_or_else(|| {
        CoreError::Gemini("Gemini dosya yanıtında 'name' alanı eksik.".to_string())
    })?;
    let uri = uri.ok_or_else(|| {
        CoreError::Gemini("Gemini dosya yanıtında 'uri' alanı eksik.".to_string())
    })?;
    let state = state.unwrap_or_else(|| "PROCESSING".to_string());

    Ok(UploadedFile { name, uri, state })
}

#[derive(Debug, Deserialize)]
struct GenerateContentResponse {
    candidates: Option<Vec<GenerateCandidate>>,
}

#[derive(Debug, Deserialize)]
struct GenerateCandidate {
    content: Option<GenerateContent>,
}

#[derive(Debug, Deserialize)]
struct GenerateContent {
    parts: Option<Vec<GeneratePart>>,
}

#[derive(Debug, Deserialize)]
struct GeneratePart {
    text: Option<String>,
}

fn extract_generated_text(body: &str, api_key: &SecretKey) -> Result<String> {
    let parsed: GenerateContentResponse = serde_json::from_str(body).map_err(|e| {
        let safe = redact_secret(&e.to_string(), api_key.expose());
        CoreError::Gemini(format!("Gemini üretim yanıtı ayrıştırılamadı: {safe}"))
    })?;

    let text = parsed
        .candidates
        .into_iter()
        .flatten()
        .filter_map(|c| c.content)
        .filter_map(|c| c.parts)
        .flatten()
        .filter_map(|p| p.text)
        .collect::<Vec<_>>()
        .join("");

    if text.trim().is_empty() {
        return Err(CoreError::Gemini(
            "Gemini yanıtı boş metin döndürdü.".to_string(),
        ));
    }

    Ok(text)
}

fn sanitize_reqwest_error(err: reqwest::Error, api_key: &SecretKey, context: &str) -> CoreError {
    let sanitized = redact_secret(&err.to_string(), api_key.expose());
    CoreError::Gemini(format!("{context} bağlantı hatası: {sanitized}"))
}

fn truncate_snippet(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let prefix: String = trimmed.chars().take(max_chars).collect();
        format!("{prefix}...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn secret_key_debug_is_redacted() {
        let secret = SecretKey::new("fake-test-key-99999");
        let debug_str = format!("{secret:?}");
        assert!(!debug_str.contains("fake-test-key-99999"));
        assert_eq!(debug_str, "[REDACTED]");
    }

    #[test]
    fn redact_secret_strips_key_everywhere() {
        let key = "SECRET_TOKEN_XYZ";
        let raw = "Upstream echoed SECRET_TOKEN_XYZ in body and SECRET_TOKEN_XYZ again";
        let redacted = redact_secret(raw, key);
        assert!(!redacted.contains(key));
        assert_eq!(
            redacted,
            "Upstream echoed [REDACTED] in body and [REDACTED] again"
        );
    }

    #[test]
    fn parses_retry_after_seconds_and_http_date() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("7"));
        let delay =
            compute_retry_delay(&headers, 0, Duration::from_secs(1), Duration::from_secs(60));
        assert_eq!(delay, Duration::from_secs(7));

        let now = DateTime::parse_from_rfc2822("Tue, 22 Dec 2026 12:00:00 GMT")
            .expect("now")
            .with_timezone(&Utc);
        let mut date_headers = HeaderMap::new();
        date_headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Tue, 22 Dec 2026 12:00:15 GMT"),
        );
        let parsed = parse_retry_after(&date_headers, now).expect("parsed date");
        assert_eq!(parsed, Duration::from_secs(15));
    }

    #[test]
    fn generate_content_payload_has_required_schema_and_low_res() {
        let payload = build_generate_content_request("https://example/files/1", "Test");
        let cfg = &payload["generationConfig"];
        assert_eq!(cfg["responseMimeType"], "application/json");
        assert_eq!(cfg["mediaResolution"], "MEDIA_RESOLUTION_LOW");
        assert!(cfg["responseSchema"]["properties"]["clips"].is_object());
    }
}
