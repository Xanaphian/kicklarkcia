use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, ORIGIN, RANGE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use kicklarkcia_core::db::Database;
use kicklarkcia_core::process::{run_command_capture, DEFAULT_STDERR_TAIL_BYTES};
use kicklarkcia_core::{
    AnalysisBackend, ApiKeySource, Clip, ClipCandidate, ClipLayout, CoreConfig, CoreService,
    DownloadProgressFn, FixedDiskSpaceChecker, KickClient, Result as CoreResult, ScannedEntry,
    SecretKey, Settings,
};
use kicklarkcia_web::api::ToolsStatus;
use kicklarkcia_web::{build_router, AppState};
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

const TEST_PORT: u16 = 4949;
const TEST_HOST: &str = "127.0.0.1:4949";
const TEST_ORIGIN: &str = "http://127.0.0.1:4949";
const TEST_SECRET_KEY: &str = "FAKE-TEST-KEY-DO-NOT-LEAK-998877";

struct FakeKickClient {
    entries: Vec<ScannedEntry>,
    source_video: Option<PathBuf>,
    section_calls: Arc<Mutex<Vec<(f64, f64)>>>,
    section_delay: std::time::Duration,
}

impl FakeKickClient {
    fn with_entries(entries: Vec<ScannedEntry>) -> Self {
        Self {
            entries,
            source_video: None,
            section_calls: Arc::new(Mutex::new(Vec::new())),
            section_delay: std::time::Duration::ZERO,
        }
    }
}

#[async_trait]
impl KickClient for FakeKickClient {
    async fn download_piece(
        &self,
        channel: &str,
        kick_id: &str,
        start_sec: f64,
        end_sec: f64,
        dest_tmp_path: &Path,
    ) -> CoreResult<()> {
        self.download_section(channel, kick_id, start_sec, end_sec, dest_tmp_path)
            .await
    }

    async fn list_recordings(&self, _channel: &str) -> CoreResult<Vec<ScannedEntry>> {
        Ok(self.entries.clone())
    }

    async fn download_recording(
        &self,
        _channel: &str,
        _kick_id: &str,
        _output_path: &Path,
        _full_hd: bool,
        _on_progress: DownloadProgressFn,
    ) -> CoreResult<()> {
        Ok(())
    }

    async fn download_section(
        &self,
        _channel: &str,
        _kick_id: &str,
        start_sec: f64,
        end_sec: f64,
        dest_tmp_path: &Path,
    ) -> CoreResult<()> {
        self.section_calls
            .lock()
            .unwrap()
            .push((start_sec, end_sec));
        if !self.section_delay.is_zero() {
            tokio::time::sleep(self.section_delay).await;
        }
        if let Some(ref src) = self.source_video {
            if let Some(parent) = dest_tmp_path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let dur = (end_sec - start_sec).max(0.5);
            let args: Vec<OsString> = vec![
                "-y".into(),
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-ss".into(),
                format!("{start_sec:.3}").into(),
                "-i".into(),
                src.as_os_str().to_os_string(),
                "-t".into(),
                format!("{dur:.3}").into(),
                "-c".into(),
                "copy".into(),
                dest_tmp_path.as_os_str().to_os_string(),
            ];
            let out =
                run_command_capture(Path::new("ffmpeg"), &args, DEFAULT_STDERR_TAIL_BYTES).await?;
            assert!(out.success, "fake section failed: {}", out.stderr_tail);
        }
        Ok(())
    }
}

struct TestHarness {
    _tmp: TempDir,
    data_dir: std::path::PathBuf,
    core: Arc<CoreService>,
    router: axum::Router,
}

impl TestHarness {
    fn new(api_key_source: ApiKeySource, tools_status: ToolsStatus) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let data_dir = tmp.path().to_path_buf();

        let mut cfg = CoreConfig::new(&data_dir);
        cfg.api_key_source = api_key_source.clone();

        let kick = Arc::new(FakeKickClient::with_entries(vec![ScannedEntry {
            kick_id: "123e4567-e89b-12d3-a456-426614174000".to_string(),
            title: "Sohbet ve tepki yayını".to_string(),
            duration_sec: Some(3600.0),
            published_at: Some(1_730_000_000),
            availability: "public".to_string(),
            is_live: false,
        }]));
        let disk = Arc::new(FixedDiskSpaceChecker {
            available: 100 * 1024 * 1024 * 1024,
        });

        let core =
            Arc::new(CoreService::with_dependencies(cfg, kick, disk).expect("CoreService init"));
        let state = AppState::new(core.clone(), TEST_PORT, api_key_source, tools_status);
        let router = build_router(state);

        Self {
            _tmp: tmp,
            data_dir,
            core,
            router,
        }
    }

    fn seed_clip(&self, title: &str, file_bytes: &[u8]) -> (i64, Clip) {
        let db = Database::open(&self.data_dir.join("kicklarkcia.db")).expect("db open");
        let entries = vec![ScannedEntry {
            kick_id: "223e4567-e89b-12d3-a456-426614174001".to_string(),
            title: "Örnek Yayın".to_string(),
            duration_sec: Some(1800.0),
            published_at: Some(1_730_100_000),
            availability: "public".to_string(),
            is_live: false,
        }];
        db.apply_scan("larkcia", &entries).expect("apply_scan");
        let rec_id = db.list_recordings().expect("list")[0].id;
        let clips = db
            .finish_analysis(
                rec_id,
                &[ClipCandidate {
                    start_sec: 12.0,
                    end_sec: 42.0,
                    title: title.to_string(),
                    reason: "Komik tepki".to_string(),
                    score: 91,
                    focus_x: 0.5,
                }],
                ClipLayout::Larkcia,
            )
            .expect("finish_analysis");
        let clip = clips[0].clone();
        let clip_path = self.core.clip_file_path(clip.id).expect("clip path");
        std::fs::write(&clip_path, file_bytes).expect("write fake mp4");
        db.mark_clip_cut_done(clip.id).expect("mark cut done");
        (rec_id, clip)
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let resp = self
            .router
            .clone()
            .oneshot(req)
            .await
            .expect("router oneshot");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("collect body")
            .to_bytes()
            .to_vec();
        (status, headers, bytes)
    }
}

fn get_req(uri: &str, host: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().method(Method::GET).uri(uri);
    if let Some(h) = host {
        b = b.header(HOST, h);
    }
    b.body(Body::empty()).expect("build req")
}

#[tokio::test]
async fn host_and_origin_checks_reject_rebinding_and_csrf() {
    let harness = TestHarness::new(
        ApiKeySource::Fixed(SecretKey::new(TEST_SECRET_KEY)),
        ToolsStatus::all_present(),
    );

    // Missing Host -> 403
    let (status, headers, _) = harness.send(get_req("/api/status", None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_security_headers(&headers);

    // Evil Host -> 403
    let (status, _, _) = harness
        .send(get_req("/api/status", Some("evil.example:4949")))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Wrong port in Host -> 403
    let (status, _, _) = harness
        .send(get_req("/api/status", Some("127.0.0.1:9999")))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Valid loopback hosts -> 200
    let (status, headers, _) = harness
        .send(get_req("/api/status", Some("127.0.0.1:4949")))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers);

    let (status, _, _) = harness
        .send(get_req("/api/status", Some("localhost:4949")))
        .await;
    assert_eq!(status, StatusCode::OK);

    // State-changing POST with missing Origin -> 403
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/recordings/scan")
        .header(HOST, TEST_HOST)
        .body(Body::empty())
        .unwrap();
    let (status, headers, _) = harness.send(req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_security_headers(&headers);

    // State-changing POST with wrong Origin -> 403
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/recordings/scan")
        .header(HOST, TEST_HOST)
        .header(ORIGIN, "http://evil.example")
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = harness.send(req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // State-changing POST with https scheme Origin -> 403
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/recordings/scan")
        .header(HOST, TEST_HOST)
        .header(ORIGIN, "https://127.0.0.1:4949")
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = harness.send(req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // State-changing POST with valid Host and Origin -> 200
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/recordings/scan")
        .header(HOST, TEST_HOST)
        .header(ORIGIN, "http://localhost:4949")
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = harness.send(req).await;
    assert_eq!(status, StatusCode::OK);

    // Non-JSON Content-Type on state-changing request -> 415
    let req = Request::builder()
        .method(Method::PUT)
        .uri("/api/settings")
        .header(HOST, TEST_HOST)
        .header(ORIGIN, TEST_ORIGIN)
        .header(CONTENT_TYPE, "text/plain")
        .body(Body::from("channel=larkcia"))
        .unwrap();
    let (status, _, _) = harness.send(req).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn range_requests_and_download_content_disposition_work_correctly() {
    let harness = TestHarness::new(ApiKeySource::Missing, ToolsStatus::all_present());
    let sample_bytes: Vec<u8> = (0u8..100u8).collect();
    let (_rec_id, clip) = harness.seed_clip("Çok komik \"anlar\" / şaşırdı", &sample_bytes);
    let video_uri = format!("/api/clips/{}/video", clip.id);
    let download_uri = format!("/api/clips/{}/download", clip.id);

    // Full GET -> 200
    let (status, headers, body) = harness.send(get_req(&video_uri, Some(TEST_HOST))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(ACCEPT_RANGES).unwrap(), "bytes");
    assert_eq!(headers.get(CONTENT_TYPE).unwrap(), "video/mp4");
    assert_eq!(headers.get(CONTENT_LENGTH).unwrap(), "100");
    assert_eq!(body, sample_bytes);

    // HEAD -> 200 with empty body and Content-Length
    let req = Request::builder()
        .method(Method::HEAD)
        .uri(&video_uri)
        .header(HOST, TEST_HOST)
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = harness.send(req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(CONTENT_LENGTH).unwrap(), "100");
    assert!(body.is_empty());

    // Bounded range -> 206
    let req = Request::builder()
        .method(Method::GET)
        .uri(&video_uri)
        .header(HOST, TEST_HOST)
        .header(RANGE, "bytes=10-19")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = harness.send(req).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers.get(CONTENT_RANGE).unwrap(), "bytes 10-19/100");
    assert_eq!(headers.get(CONTENT_LENGTH).unwrap(), "10");
    assert_eq!(body, &sample_bytes[10..=19]);

    // Open-ended range -> 206
    let req = Request::builder()
        .method(Method::GET)
        .uri(&video_uri)
        .header(HOST, TEST_HOST)
        .header(RANGE, "bytes=90-")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = harness.send(req).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers.get(CONTENT_RANGE).unwrap(), "bytes 90-99/100");
    assert_eq!(body, &sample_bytes[90..]);

    // Suffix range -> 206
    let req = Request::builder()
        .method(Method::GET)
        .uri(&video_uri)
        .header(HOST, TEST_HOST)
        .header(RANGE, "bytes=-15")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = harness.send(req).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers.get(CONTENT_RANGE).unwrap(), "bytes 85-99/100");
    assert_eq!(headers.get(CONTENT_LENGTH).unwrap(), "15");
    assert_eq!(body, &sample_bytes[85..]);

    // Suffix range larger than file -> 206 entire file
    let req = Request::builder()
        .method(Method::GET)
        .uri(&video_uri)
        .header(HOST, TEST_HOST)
        .header(RANGE, "bytes=-500")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = harness.send(req).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers.get(CONTENT_RANGE).unwrap(), "bytes 0-99/100");
    assert_eq!(body, sample_bytes);

    // Unsatisfiable ranges -> 416
    for bad in ["bytes=100-120", "bytes=30-10", "bytes=-0", "bytes=bad"] {
        let req = Request::builder()
            .method(Method::GET)
            .uri(&video_uri)
            .header(HOST, TEST_HOST)
            .header(RANGE, bad)
            .body(Body::empty())
            .unwrap();
        let (status, headers, _) = harness.send(req).await;
        assert_eq!(
            status,
            StatusCode::RANGE_NOT_SATISFIABLE,
            "expected 416 for {bad}"
        );
        assert_eq!(headers.get(CONTENT_RANGE).unwrap(), "bytes */100");
    }

    // Download endpoint -> safe <channel>-<date>-<title slug>.mp4 + Range support
    let req = Request::builder()
        .method(Method::GET)
        .uri(&download_uri)
        .header(HOST, TEST_HOST)
        .header(RANGE, "bytes=0-4")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = harness.send(req).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &sample_bytes[0..=4]);
    let cd = headers
        .get(CONTENT_DISPOSITION)
        .expect("Content-Disposition")
        .to_str()
        .unwrap();
    // Recording published_at = 1_730_100_000 -> 2024-10-28 UTC
    assert_eq!(
        cd,
        "attachment; filename=\"larkcia-2024-10-28-cok-komik-anlar-sasirdi.mp4\"; filename*=UTF-8''larkcia-2024-10-28-cok-komik-anlar-sasirdi.mp4"
    );
    assert!(!cd.contains('/'));
    assert!(!cd.contains('\r'));
    assert!(!cd.contains('\n'));
}

#[tokio::test]
async fn unknown_ids_return_404() {
    let harness = TestHarness::new(ApiKeySource::Missing, ToolsStatus::all_present());

    for uri in [
        "/api/clips/99999",
        "/api/clips/99999/video",
        "/api/clips/99999/download",
        "/api/clips/99999/thumb",
        "/api/clips/99999/strip",
        "/api/clips/99999/source",
        "/api/clips/99999/source/download",
    ] {
        let (status, _, _) = harness.send(get_req(uri, Some(TEST_HOST))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "GET {uri}");
    }

    for (method, uri, body) in [
        (Method::DELETE, "/api/clips/99999", None),
        (
            Method::POST,
            "/api/clips/99999/recut",
            Some(r#"{"start_sec":1,"end_sec":10,"layout":"blur","title":"x"}"#),
        ),
        (Method::POST, "/api/clips/99999/source/prepare", None),
        (Method::POST, "/api/recordings/99999/enqueue", None),
        (Method::POST, "/api/recordings/99999/retry", None),
    ] {
        let mut builder = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header(HOST, TEST_HOST)
            .header(ORIGIN, TEST_ORIGIN);
        let req = if let Some(json_body) = body {
            builder = builder.header(CONTENT_TYPE, "application/json");
            builder.body(Body::from(json_body)).unwrap()
        } else {
            builder.body(Body::empty()).unwrap()
        };
        let (status, _, _) = harness.send(req).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
    }
}

#[tokio::test]
async fn settings_validation_rejects_invalid_values_and_persists_valid_values() {
    let harness = TestHarness::new(ApiKeySource::Missing, ToolsStatus::all_present());

    // Invalid channel slug + min >= max
    let invalid = Settings {
        channel: "bad/channel".to_string(),
        ..Default::default()
    };
    let req = Request::builder()
        .method(Method::PUT)
        .uri("/api/settings")
        .header(HOST, TEST_HOST)
        .header(ORIGIN, TEST_ORIGIN)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&invalid).unwrap()))
        .unwrap();
    let (status, _, body) = harness.send(req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert!(parsed.get("error").and_then(|v| v.as_str()).is_some());

    // Invalid camera rect (> 1.0)
    let mut bad_cam = Settings::default();
    bad_cam.camera_rect.x = 0.8;
    bad_cam.camera_rect.w = 0.5;
    let req = Request::builder()
        .method(Method::PUT)
        .uri("/api/settings")
        .header(HOST, TEST_HOST)
        .header(ORIGIN, TEST_ORIGIN)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&bad_cam).unwrap()))
        .unwrap();
    let (status, _, _) = harness.send(req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Invalid agy_model (uppercase / slash)
    let bad_agy = Settings {
        agy_model: "Bad/Model".to_string(),
        ..Default::default()
    };
    let req = Request::builder()
        .method(Method::PUT)
        .uri("/api/settings")
        .header(HOST, TEST_HOST)
        .header(ORIGIN, TEST_ORIGIN)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&bad_agy).unwrap()))
        .unwrap();
    let (status, _, _) = harness.send(req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Valid update persists (including analysis_backend, agy_model, full_hd_download)
    let valid = Settings {
        channel: "yeni_kanal".to_string(),
        poll_interval_sec: 240,
        analysis_backend: AnalysisBackend::GeminiApi,
        agy_model: "gemini-2.5-flash".to_string(),
        full_hd_download: true,
        min_clip_sec: 20,
        max_clip_sec: 75,
        default_layout: ClipLayout::Split,
        ..Default::default()
    };
    let req = Request::builder()
        .method(Method::PUT)
        .uri("/api/settings")
        .header(HOST, TEST_HOST)
        .header(ORIGIN, TEST_ORIGIN)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&valid).unwrap()))
        .unwrap();
    let (status, _, body) = harness.send(req).await;
    assert_eq!(status, StatusCode::OK);
    let saved: Settings = serde_json::from_slice(&body).unwrap();
    assert_eq!(saved, valid);

    // Subsequent GET returns updated settings
    let (status, _, body) = harness
        .send(get_req("/api/settings", Some(TEST_HOST)))
        .await;
    assert_eq!(status, StatusCode::OK);
    let fetched: Settings = serde_json::from_slice(&body).unwrap();
    assert_eq!(fetched, valid);
}

#[tokio::test]
async fn gemini_api_key_never_appears_in_any_response_and_status_warnings_match_backend() {
    let harness = TestHarness::new(
        ApiKeySource::Fixed(SecretKey::new(TEST_SECRET_KEY)),
        ToolsStatus {
            yt_dlp: false,
            ffmpeg: true,
            ffprobe: true,
            agy: true,
        },
    );
    harness.seed_clip("Deneme klip", b"fake-mp4");

    let endpoints = [
        "/",
        "/static/styles.css",
        "/static/app.js",
        "/api/status",
        "/api/settings",
        "/api/recordings",
        "/api/clips",
        "/api/clips/99999",
        "/nonexistent",
    ];

    for uri in endpoints {
        let (_status, headers, body) = harness.send(get_req(uri, Some(TEST_HOST))).await;
        let body_str = String::from_utf8_lossy(&body);
        assert!(
            !body_str.contains(TEST_SECRET_KEY),
            "API key leaked in body of {uri}"
        );
        for (name, val) in &headers {
            let v = val.to_str().unwrap_or("");
            assert!(
                !v.contains(TEST_SECRET_KEY),
                "API key leaked in header {name} of {uri}"
            );
        }
    }

    // Verify /api/status returns boolean true for has_gemini_api_key and warns only for missing yt-dlp
    let (status, _, body) = harness.send(get_req("/api/status", Some(TEST_HOST))).await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["analysis_backend"], Value::String("agy".to_string()));
    assert_eq!(json["has_gemini_api_key"], Value::Bool(true));
    assert_eq!(json["tools"]["yt_dlp"], Value::Bool(false));
    assert_eq!(json["tools"]["agy"], Value::Bool(true));
    let warnings = json["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].as_str().unwrap().contains("yt-dlp"));

    // Default backend is `agy`: missing GEMINI_API_KEY produces NO warning when all tools (including agy) are present!
    let agy_no_key = TestHarness::new(ApiKeySource::Missing, ToolsStatus::all_present());
    let (status, _, body) = agy_no_key
        .send(get_req("/api/status", Some(TEST_HOST)))
        .await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["has_gemini_api_key"], Value::Bool(false));
    assert!(
        json["warnings"].as_array().unwrap().is_empty(),
        "agy backend must not warn about missing GEMINI_API_KEY"
    );

    // Missing agy tool in agy mode DOES produce an agy warning
    let missing_agy = TestHarness::new(
        ApiKeySource::Missing,
        ToolsStatus {
            yt_dlp: true,
            ffmpeg: true,
            ffprobe: true,
            agy: false,
        },
    );
    let (status, _, body) = missing_agy
        .send(get_req("/api/status", Some(TEST_HOST)))
        .await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).unwrap();
    let warnings = json["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].as_str().unwrap().contains("agy"));

    // Switching to gemini_api with missing key DOES warn about GEMINI_API_KEY (and not agy)
    let mut s = missing_agy.core.get_settings().unwrap();
    s.analysis_backend = AnalysisBackend::GeminiApi;
    missing_agy.core.update_settings(s).unwrap();
    let (status, _, body) = missing_agy
        .send(get_req("/api/status", Some(TEST_HOST)))
        .await;
    assert_eq!(status, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).unwrap();
    let warnings = json["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].as_str().unwrap().contains("GEMINI_API_KEY"));
}

#[tokio::test]
async fn sse_stream_ends_cleanly_on_shutdown() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg = CoreConfig::new(tmp.path());
    let kick = Arc::new(FakeKickClient::with_entries(vec![]));
    let disk = Arc::new(FixedDiskSpaceChecker {
        available: 100 * 1024 * 1024 * 1024,
    });
    let core = Arc::new(CoreService::with_dependencies(cfg, kick, disk).unwrap());
    let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
    let state = AppState::with_shutdown(
        core,
        TEST_PORT,
        ApiKeySource::Missing,
        ToolsStatus::all_present(),
        shutdown_tx.clone(),
    );
    let router = build_router(state);

    let resp = router
        .oneshot(get_req("/api/events", Some(TEST_HOST)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Signal shutdown -> SSE body stream must finish promptly rather than hanging forever.
    let _ = shutdown_tx.send(true);
    let finished = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        resp.into_body().collect(),
    )
    .await;
    assert!(
        finished.is_ok(),
        "SSE stream should close immediately on shutdown"
    );
}

#[tokio::test]
async fn clip_delete_removes_record_and_file() {
    let harness = TestHarness::new(ApiKeySource::Missing, ToolsStatus::all_present());
    let (_rec_id, clip) = harness.seed_clip("Silinecek klip", b"mp4-bytes");
    let path = harness.core.clip_file_path(clip.id).unwrap();
    assert!(path.exists());

    let req = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/api/clips/{}", clip.id))
        .header(HOST, TEST_HOST)
        .header(ORIGIN, TEST_ORIGIN)
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = harness.send(req).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!path.exists());

    // Second delete -> 404
    let req = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/api/clips/{}", clip.id))
        .header(HOST, TEST_HOST)
        .header(ORIGIN, TEST_ORIGIN)
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = harness.send(req).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn oversized_json_body_is_rejected_and_scan_enqueue_flow_works() {
    let harness = TestHarness::new(ApiKeySource::Missing, ToolsStatus::all_present());

    // Oversized JSON body (> 64 KiB) -> 413 Payload Too Large
    let huge = format!("{{\"channel\":\"{}\"}}", "a".repeat(70 * 1024));
    let req = Request::builder()
        .method(Method::PUT)
        .uri("/api/settings")
        .header(HOST, TEST_HOST)
        .header(ORIGIN, TEST_ORIGIN)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(huge))
        .unwrap();
    let (status, headers, _) = harness.send(req).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_security_headers(&headers);

    // Scan channel discovers the fake recording
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/recordings/scan")
        .header(HOST, TEST_HOST)
        .header(ORIGIN, TEST_ORIGIN)
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = harness.send(req).await;
    assert_eq!(status, StatusCode::OK);
    let scan: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(scan["discovered"], Value::from(1));

    // List recordings and enqueue the discovered recording
    let (status, _, body) = harness
        .send(get_req("/api/recordings", Some(TEST_HOST)))
        .await;
    assert_eq!(status, StatusCode::OK);
    let recs: Value = serde_json::from_slice(&body).unwrap();
    let rec_id = recs[0]["id"].as_i64().unwrap();

    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/recordings/{rec_id}/enqueue"))
        .header(HOST, TEST_HOST)
        .header(ORIGIN, TEST_ORIGIN)
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = harness.send(req).await;
    assert_eq!(status, StatusCode::OK);
    let updated: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(updated["queued"], Value::Bool(true));
}

#[tokio::test]
async fn recut_validates_focus_x_and_ui_exposes_larkcia_and_focus_slider() {
    let harness = TestHarness::new(ApiKeySource::Missing, ToolsStatus::all_present());
    let (_rec_id, clip) = harness.seed_clip("siyah giyme işi", b"mp4-bytes");

    // Out-of-range focus_x -> 400 Bad Request
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/clips/{}/recut", clip.id))
        .header(HOST, TEST_HOST)
        .header(ORIGIN, TEST_ORIGIN)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"start_sec":12,"end_sec":42,"layout":"larkcia","focus_x":1.5,"title":"siyah giyme işi"}"#,
        ))
        .unwrap();
    let (status, _, _) = harness.send(req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Negative focus_x -> 400 Bad Request
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/clips/{}/recut", clip.id))
        .header(HOST, TEST_HOST)
        .header(ORIGIN, TEST_ORIGIN)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"start_sec":12,"end_sec":42,"layout":"larkcia","focus_x":-0.1,"title":"siyah giyme işi"}"#,
        ))
        .unwrap();
    let (status, _, _) = harness.send(req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Embedded UI modules serve cleanly and expose wide/larkcia layouts and focus slider
    for static_path in [
        "/",
        "/static/styles.css",
        "/static/app.js",
        "/static/api.js",
        "/static/icons.js",
        "/static/format.js",
        "/static/clips.js",
        "/static/editor.js",
        "/static/recordings.js",
        "/static/settings.js",
    ] {
        let (status, _, _) = harness.send(get_req(static_path, Some(TEST_HOST))).await;
        assert_eq!(status, StatusCode::OK, "GET {static_path}");
    }

    let (status, _, editor_js) = harness
        .send(get_req("/static/editor.js", Some(TEST_HOST)))
        .await;
    assert_eq!(status, StatusCode::OK);
    let editor_str = String::from_utf8_lossy(&editor_js);
    assert!(editor_str.contains("wide"));
    assert!(editor_str.contains("larkcia"));
    assert!(editor_str.contains("Kadraj (sol - sağ)"));
    assert!(editor_str.contains("focus_x"));
    assert!(editor_str.contains("Paylı indir"));
}

#[tokio::test]
async fn new_media_routes_source_prepare_and_rubik_font() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let vod = tmp.path().join("tiny_vod.mp4");

    // Generate tiny 24s 320x180 10fps h264/aac video (fast!)
    let gen_args: Vec<OsString> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        "testsrc2=size=320x180:rate=10:duration=24".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        "sine=frequency=440:duration=24".into(),
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        "ultrafast".into(),
        "-g".into(),
        "20".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-c:a".into(),
        "aac".into(),
        "-shortest".into(),
        vod.as_os_str().to_os_string(),
    ];
    let out = run_command_capture(Path::new("ffmpeg"), &gen_args, DEFAULT_STDERR_TAIL_BYTES)
        .await
        .expect("gen vod");
    assert!(out.success, "gen vod failed: {}", out.stderr_tail);

    let mut cfg = CoreConfig::new(&data_dir);
    cfg.api_key_source = ApiKeySource::Missing;
    cfg.section_margin_sec = 8.0;

    let section_calls = Arc::new(Mutex::new(Vec::new()));
    let kick = Arc::new(FakeKickClient {
        entries: vec![],
        source_video: Some(vod.clone()),
        section_calls: section_calls.clone(),
        section_delay: std::time::Duration::from_millis(80),
    });
    let disk = Arc::new(FixedDiskSpaceChecker {
        available: 100 * 1024 * 1024 * 1024,
    });
    let core = Arc::new(CoreService::with_dependencies(cfg, kick, disk).unwrap());
    let state = AppState::new(
        core.clone(),
        TEST_PORT,
        ApiKeySource::Missing,
        ToolsStatus::all_present(),
    );
    let router = build_router(state);

    // Seed old clip with 3s margins [7.0, 15.0] inside 24s recording (less than 8s full margin!)
    let db = Database::open(&data_dir.join("kicklarkcia.db")).unwrap();
    db.apply_scan(
        "larkcia",
        &[ScannedEntry {
            kick_id: "333e4567-e89b-12d3-a456-426614174001".to_string(),
            title: "Gece Yayını".to_string(),
            duration_sec: Some(24.0),
            published_at: Some(1_730_100_000),
            availability: "public".to_string(),
            is_live: false,
        }],
    )
    .unwrap();
    let rec_id = db.list_recordings().unwrap()[0].id;
    let clip = db
        .finish_analysis(
            rec_id,
            &[ClipCandidate {
                start_sec: 10.0,
                end_sec: 14.0,
                title: "Siyah Giyme İşi".to_string(),
                reason: "Komik".to_string(),
                score: 90,
                focus_x: 0.5,
            }],
            ClipLayout::Larkcia,
        )
        .unwrap()
        .remove(0);

    let clip_sentinel = b"KEEP_OLD_CLIP_FILE".to_vec();
    tokio::fs::write(core.clip_file_path(clip.id).unwrap(), &clip_sentinel)
        .await
        .unwrap();
    tokio::fs::copy(&vod, core.section_file_path(clip.id).unwrap())
        .await
        .unwrap();
    db.update_clip_section(clip.id, 7.0, 17.0).unwrap();
    db.mark_clip_cut_done(clip.id).unwrap();

    // 1. GET /static/rubik.ttf -> 200 OK, font/ttf, long cache
    let resp = router
        .clone()
        .oneshot(get_req("/static/rubik.ttf", Some(TEST_HOST)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get(CONTENT_TYPE).unwrap(), "font/ttf");
    assert!(resp
        .headers()
        .get(CACHE_CONTROL)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("max-age=31536000"));
    let font_bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(font_bytes.len() > 10_000);

    // 2. GET /api/clips/{id} -> includes source_ready=false and video_duration_sec=24.0
    let resp = router
        .clone()
        .oneshot(get_req(&format!("/api/clips/{}", clip.id), Some(TEST_HOST)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let clip_json: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(clip_json["source_ready"], Value::Bool(false));
    assert_eq!(clip_json["video_duration_sec"], Value::from(24.0));

    // 3. GET /api/clips/{id}/thumb and /strip -> lazy generation, image/jpeg
    for path in [
        format!("/api/clips/{}/thumb?v=1", clip.id),
        format!("/api/clips/{}/strip?v=1", clip.id),
    ] {
        let resp = router
            .clone()
            .oneshot(get_req(&path, Some(TEST_HOST)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "GET {path}");
        assert_eq!(resp.headers().get(CONTENT_TYPE).unwrap(), "image/jpeg");
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(bytes.len() > 100 && bytes[0] == 0xFF && bytes[1] == 0xD8);
    }

    // 4. GET /api/clips/{id}/source -> supports byte ranges (206)
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/clips/{}/source", clip.id))
        .header(HOST, TEST_HOST)
        .header(RANGE, "bytes=0-31")
        .body(Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(resp.headers().get(CONTENT_TYPE).unwrap(), "video/mp4");
    assert_eq!(resp.headers().get(CONTENT_LENGTH).unwrap(), "32");

    // 5. GET /api/clips/{id}/source/download -> -payli.mp4 Content-Disposition
    let resp = router
        .clone()
        .oneshot(get_req(
            &format!("/api/clips/{}/source/download", clip.id),
            Some(TEST_HOST),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cd = resp
        .headers()
        .get(CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(
        cd,
        "attachment; filename=\"larkcia-2024-10-28-siyah-giyme-isi-payli.mp4\"; filename*=UTF-8''larkcia-2024-10-28-siyah-giyme-isi-payli.mp4"
    );

    // 6. POST /api/clips/{id}/source/prepare without Origin -> 403
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/clips/{}/source/prepare", clip.id))
        .header(HOST, TEST_HOST)
        .body(Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 7. POST /api/clips/{id}/source/prepare with Origin -> 202 preparing, idempotent on 2nd call!
    let make_prepare_req = || {
        Request::builder()
            .method(Method::POST)
            .uri(format!("/api/clips/{}/source/prepare", clip.id))
            .header(HOST, TEST_HOST)
            .header(ORIGIN, TEST_ORIGIN)
            .body(Body::empty())
            .unwrap()
    };
    let resp1 = router.clone().oneshot(make_prepare_req()).await.unwrap();
    assert_eq!(resp1.status(), StatusCode::ACCEPTED);
    let body1: Value =
        serde_json::from_slice(&resp1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body1["state"], Value::String("preparing".to_string()));

    let resp2 = router.clone().oneshot(make_prepare_req()).await.unwrap();
    assert_eq!(resp2.status(), StatusCode::ACCEPTED);
    let body2: Value =
        serde_json::from_slice(&resp2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body2["state"], Value::String("preparing".to_string()));

    // Wait for prepare to finish -> POST returns 200 ready, only 1 download happened, clip file untouched!
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let resp = router
            .clone()
            .oneshot(get_req(&format!("/api/clips/{}", clip.id), Some(TEST_HOST)))
            .await
            .unwrap();
        let val: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        if val["source_ready"] == Value::Bool(true) {
            assert_eq!(val["start_sec"], Value::from(10.0));
            assert_eq!(val["end_sec"], Value::from(14.0));
            assert_eq!(val["section_start_sec"], Value::from(2.0));
            assert_eq!(val["section_end_sec"], Value::from(22.0));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for source/prepare to complete"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    assert_eq!(
        section_calls.lock().unwrap().len(),
        1,
        "idempotent prepare must trigger only one download"
    );
    assert_eq!(
        tokio::fs::read(core.clip_file_path(clip.id).unwrap())
            .await
            .unwrap(),
        clip_sentinel
    );

    // Subsequent prepare call returns 200 ready immediately!
    let resp3 = router.clone().oneshot(make_prepare_req()).await.unwrap();
    assert_eq!(resp3.status(), StatusCode::OK);
    let body3: Value =
        serde_json::from_slice(&resp3.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body3["state"], Value::String("ready".to_string()));
}

fn assert_security_headers(headers: &axum::http::HeaderMap) {
    let csp = headers
        .get(CONTENT_SECURITY_POLICY)
        .expect("CSP header")
        .to_str()
        .unwrap();
    assert!(csp.contains("default-src 'self'"));
    assert!(csp.contains("frame-ancestors 'none'"));
    assert!(!csp.contains("unsafe-inline"));
    assert_eq!(
        headers
            .get(X_CONTENT_TYPE_OPTIONS)
            .expect("X-Content-Type-Options"),
        "nosniff"
    );
}
