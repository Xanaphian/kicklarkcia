use std::collections::VecDeque;
use std::convert::Infallible;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use kicklarkcia_core::db::Database;
use kicklarkcia_core::process::{run_command_capture, DEFAULT_STDERR_TAIL_BYTES};
use kicklarkcia_core::{
    AnalysisBackend, ApiKeySource, CameraRect, ClipCandidate, ClipEdit, ClipLayout, CoreConfig,
    CoreError, CoreService, DiskSpaceChecker, DownloadProgressFn, FfmpegMedia,
    FixedDiskSpaceChecker, KickClient, PipelineStep, RecordingStatus, Result, RetryConfig,
    ScannedEntry, SecretKey, ToolPaths,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::net::TcpListener;

const TEST_API_KEY: &str = "FAKE-GEMINI-SECRET-KEY-9876543210";

// ---- Helpers: lavfi video generator ----

async fn generate_lavfi_video(dest: &Path, duration_sec: u32, with_audio: bool) {
    let mut args: Vec<OsString> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("testsrc2=size=1280x720:rate=25:duration={duration_sec}").into(),
    ];

    if with_audio {
        args.extend([
            OsString::from("-f"),
            OsString::from("lavfi"),
            OsString::from("-i"),
            OsString::from(format!("sine=frequency=440:duration={duration_sec}")),
            OsString::from("-c:a"),
            OsString::from("aac"),
            OsString::from("-b:a"),
            OsString::from("96k"),
        ]);
    } else {
        args.push("-an".into());
    }

    args.extend([
        OsString::from("-c:v"),
        OsString::from("libx264"),
        OsString::from("-preset"),
        OsString::from("ultrafast"),
        OsString::from("-pix_fmt"),
        OsString::from("yuv420p"),
        OsString::from("-shortest"),
        dest.as_os_str().to_os_string(),
    ]);

    let out = run_command_capture(Path::new("ffmpeg"), &args, DEFAULT_STDERR_TAIL_BYTES)
        .await
        .expect("spawn ffmpeg for lavfi test video");
    assert!(
        out.success,
        "ffmpeg lavfi generation failed (code={:?}): {}",
        out.status_code, out.stderr_tail
    );
}

// ---- Fake KickClient ----

#[derive(Default)]
struct FakeKickState {
    list_results: VecDeque<Result<Vec<ScannedEntry>>>,
    source_video: Option<PathBuf>,
    download_calls: usize,
    fail_download_with: Option<String>,
}

#[derive(Clone, Default)]
struct FakeKickClient {
    state: Arc<Mutex<FakeKickState>>,
}

impl FakeKickClient {
    fn new(source_video: Option<PathBuf>) -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeKickState {
                source_video,
                ..Default::default()
            })),
        }
    }

    fn push_list_ok(&self, entries: Vec<ScannedEntry>) {
        self.state
            .lock()
            .unwrap()
            .list_results
            .push_back(Ok(entries));
    }

    fn push_list_err(&self, err: CoreError) {
        self.state.lock().unwrap().list_results.push_back(Err(err));
    }

    fn download_calls(&self) -> usize {
        self.state.lock().unwrap().download_calls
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
    ) -> Result<()> {
        self.download_section(channel, kick_id, start_sec, end_sec, dest_tmp_path)
            .await
    }

    async fn list_recordings(&self, _channel: &str) -> Result<Vec<ScannedEntry>> {
        let next = self.state.lock().unwrap().list_results.pop_front();
        next.unwrap_or_else(|| Ok(Vec::new()))
    }

    async fn download_recording(
        &self,
        _channel: &str,
        _kick_id: &str,
        dest_tmp_path: &Path,
        _full_hd: bool,
        mut on_progress: DownloadProgressFn,
    ) -> Result<()> {
        let (src, fail_msg) = {
            let mut guard = self.state.lock().unwrap();
            guard.download_calls += 1;
            (guard.source_video.clone(), guard.fail_download_with.clone())
        };

        if let Some(msg) = fail_msg {
            return Err(CoreError::ExternalCommand {
                tool: "yt-dlp".to_string(),
                code: Some(1),
                stderr: msg,
            });
        }

        let src = src.expect("FakeKickClient missing source_video");
        if let Some(parent) = dest_tmp_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        on_progress(50.0);
        tokio::fs::copy(&src, dest_tmp_path).await?;
        on_progress(100.0);
        Ok(())
    }

    async fn download_section(
        &self,
        _channel: &str,
        _kick_id: &str,
        start_sec: f64,
        end_sec: f64,
        dest_tmp_path: &Path,
    ) -> Result<()> {
        let src = self
            .state
            .lock()
            .unwrap()
            .source_video
            .clone()
            .expect("FakeKickClient missing source_video");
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
            "-c:v".into(),
            "libx264".into(),
            "-preset".into(),
            "ultrafast".into(),
            "-c:a".into(),
            "aac".into(),
            dest_tmp_path.as_os_str().to_os_string(),
        ];
        let out =
            run_command_capture(Path::new("ffmpeg"), &args, DEFAULT_STDERR_TAIL_BYTES).await?;
        assert!(
            out.success,
            "fake section ffmpeg failed: {}",
            out.stderr_tail
        );
        Ok(())
    }
}

// ---- Fake Gemini HTTP Server on 127.0.0.1 ----

#[derive(Clone)]
enum GeneratePlan {
    Return429ThenOk {
        retry_after: &'static str,
        json_body: String,
    },
    ReturnOk(String),
    EchoSecretError {
        status: StatusCode,
    },
    InvalidKey400,
    Always500,
}

struct FakeGeminiState {
    expected_key: String,
    key_in_url_seen: bool,
    bad_header_seen: bool,
    upload_count: usize,
    poll_count: usize,
    generate_count: usize,
    delete_count: usize,
    saw_low_res: bool,
    saw_response_schema: bool,
    saw_json_mime: bool,
    polls_before_active: usize,
    fail_file_processing: bool,
    generate_plans: VecDeque<GeneratePlan>,
    per_file_polls: std::collections::HashMap<String, usize>,
}

struct FakeGeminiServer {
    addr: SocketAddr,
    state: Arc<Mutex<FakeGeminiState>>,
    _handle: tokio::task::JoinHandle<()>,
}

impl FakeGeminiServer {
    async fn start(
        expected_key: &str,
        polls_before_active: usize,
        fail_file_processing: bool,
        generate_plans: Vec<GeneratePlan>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 127.0.0.1:0");
        let addr = listener.local_addr().expect("local_addr");

        let state = Arc::new(Mutex::new(FakeGeminiState {
            expected_key: expected_key.to_string(),
            key_in_url_seen: false,
            bad_header_seen: false,
            upload_count: 0,
            poll_count: 0,
            generate_count: 0,
            delete_count: 0,
            saw_low_res: false,
            saw_response_schema: false,
            saw_json_mime: false,
            polls_before_active,
            fail_file_processing,
            generate_plans: generate_plans.into(),
            per_file_polls: std::collections::HashMap::new(),
        }));

        let state_clone = state.clone();
        let file_counter = Arc::new(AtomicUsize::new(1));

        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let io = TokioIo::new(stream);
                let st = state_clone.clone();
                let fc = file_counter.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req| {
                        handle_fake_gemini_request(req, addr, st.clone(), fc.clone())
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        Self {
            addr,
            state,
            _handle: handle,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn push_generate_plan(&self, plan: GeneratePlan) {
        self.state.lock().unwrap().generate_plans.push_back(plan);
    }
}

async fn handle_fake_gemini_request(
    req: Request<hyper::body::Incoming>,
    addr: SocketAddr,
    state: Arc<Mutex<FakeGeminiState>>,
    file_counter: Arc<AtomicUsize>,
) -> std::result::Result<Response<Full<Bytes>>, Infallible> {
    let method = req.method().clone();
    let uri_str = req.uri().to_string();
    let path = req.uri().path().to_string();
    let api_key_hdr = req
        .headers()
        .get("x-goog-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let body_bytes = req
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes())
        .unwrap_or_default();

    {
        let mut st = state.lock().unwrap();
        if uri_str.contains(&st.expected_key) {
            st.key_in_url_seen = true;
        }
        if api_key_hdr.as_deref() != Some(st.expected_key.as_str()) {
            st.bad_header_seen = true;
        }
    }

    // 1. Resumable upload start
    if method == Method::POST && path == "/upload/v1beta/files" {
        let id = file_counter.fetch_add(1, Ordering::Relaxed);
        let upload_url = format!("http://{addr}/upload_session/{id}");
        let resp = Response::builder()
            .status(StatusCode::OK)
            .header("X-Goog-Upload-URL", upload_url)
            .body(Full::new(Bytes::new()))
            .unwrap();
        return Ok(resp);
    }

    // 2. Resumable upload finalize
    if method == Method::POST && path.starts_with("/upload_session/") {
        let id = path.trim_start_matches("/upload_session/");
        let file_name = format!("files/fake-{id}");
        let initial_state = {
            let mut st = state.lock().unwrap();
            st.upload_count += 1;
            if st.polls_before_active > 0 || st.fail_file_processing {
                "PROCESSING"
            } else {
                "ACTIVE"
            }
        };
        let payload = json!({
            "file": {
                "name": file_name,
                "uri": format!("http://{addr}/v1beta/{file_name}"),
                "state": initial_state,
                "mimeType": "video/mp4"
            }
        });
        return Ok(json_response(StatusCode::OK, &payload));
    }

    // 3. Poll file status
    if method == Method::GET && path.starts_with("/v1beta/files/") {
        let file_name = path.trim_start_matches("/v1beta/");
        let file_state = {
            let mut st = state.lock().unwrap();
            st.poll_count += 1;
            let count = st
                .per_file_polls
                .entry(file_name.to_string())
                .and_modify(|c| *c += 1)
                .or_insert(1);
            let current_poll = *count;
            if st.fail_file_processing {
                "FAILED"
            } else if current_poll <= st.polls_before_active {
                "PROCESSING"
            } else {
                "ACTIVE"
            }
        };
        let payload = json!({
            "name": file_name,
            "uri": format!("http://{addr}/v1beta/{file_name}"),
            "state": file_state,
            "mimeType": "video/mp4"
        });
        return Ok(json_response(StatusCode::OK, &payload));
    }

    // 4. Delete file
    if method == Method::DELETE && path.starts_with("/v1beta/files/") {
        state.lock().unwrap().delete_count += 1;
        return Ok(json_response(StatusCode::OK, &json!({})));
    }

    // 5. generateContent
    if method == Method::POST && path.contains(":generateContent") {
        let req_json: serde_json::Value =
            serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));

        let plan = {
            let mut st = state.lock().unwrap();
            st.generate_count += 1;
            let cfg = &req_json["generationConfig"];
            if cfg["mediaResolution"] == "MEDIA_RESOLUTION_LOW" {
                st.saw_low_res = true;
            }
            if cfg["responseMimeType"] == "application/json" {
                st.saw_json_mime = true;
            }
            if cfg["responseSchema"].is_object() {
                st.saw_response_schema = true;
            }

            match st.generate_plans.pop_front() {
                Some(GeneratePlan::Return429ThenOk {
                    retry_after,
                    json_body,
                }) => {
                    st.generate_plans
                        .push_front(GeneratePlan::ReturnOk(json_body));
                    Some(GeneratePlan::Return429ThenOk {
                        retry_after,
                        json_body: String::new(),
                    })
                }
                other => other,
            }
        };

        return match plan {
            Some(GeneratePlan::Return429ThenOk { retry_after, .. }) => {
                let resp = Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .header("Retry-After", retry_after)
                    .header("Content-Type", "application/json")
                    .body(Full::new(Bytes::from(
                        r#"{"error":{"code":429,"message":"rate limited"}}"#,
                    )))
                    .unwrap();
                Ok(resp)
            }
            Some(GeneratePlan::ReturnOk(text)) => {
                let payload = json!({
                    "candidates": [
                        {
                            "content": {
                                "parts": [
                                    { "text": text }
                                ]
                            }
                        }
                    ]
                });
                Ok(json_response(StatusCode::OK, &payload))
            }
            Some(GeneratePlan::EchoSecretError { status }) => {
                let leaked = state.lock().unwrap().expected_key.clone();
                let resp = Response::builder()
                    .status(status)
                    .body(Full::new(Bytes::from(format!(
                        "upstream failure echoing key={leaked}"
                    ))))
                    .unwrap();
                Ok(resp)
            }
            Some(GeneratePlan::InvalidKey400) => {
                let resp = Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(Full::new(Bytes::from(
                        r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key."}}"#,
                    )))
                    .unwrap();
                Ok(resp)
            }
            Some(GeneratePlan::Always500) | None => {
                let resp = Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Full::new(Bytes::from("internal error")))
                    .unwrap();
                Ok(resp)
            }
        };
    }

    Ok(Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Full::new(Bytes::from("not found")))
        .unwrap())
}

fn json_response(status: StatusCode, value: &serde_json::Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(value.to_string())))
        .unwrap()
}

fn fast_retry_config() -> RetryConfig {
    RetryConfig {
        max_retries: 3,
        base_delay: Duration::from_millis(20),
        max_delay: Duration::from_secs(5),
        poll_interval: Duration::from_millis(20),
        max_polls: 20,
        max_parse_retries: 1,
    }
}

fn plenty_disk() -> Arc<dyn DiskSpaceChecker> {
    Arc::new(FixedDiskSpaceChecker {
        available: 500 * 1024 * 1024 * 1024,
    })
}

fn make_entry(
    kick_id: &str,
    title: &str,
    duration_sec: Option<f64>,
    is_live: bool,
    availability: &str,
) -> ScannedEntry {
    ScannedEntry {
        kick_id: kick_id.to_string(),
        title: title.to_string(),
        duration_sec,
        published_at: Some(1_760_000_000),
        availability: availability.to_string(),
        is_live,
    }
}

// =========================================================================
// TEST 1: Live recording skipped on first/later scan, then picked up when done;
// failed network scan changes nothing; old yt-dlp error changes nothing.
// =========================================================================
#[tokio::test]
async fn live_recording_skipped_then_picked_up_and_scan_rules() {
    let dir = TempDir::new().unwrap();
    let kick = Arc::new(FakeKickClient::new(None));

    let id_old = "11111111-1111-1111-1111-111111111111";
    let id_live = "22222222-2222-2222-2222-222222222222";
    let id_short = "33333333-3333-3333-3333-333333333333";
    let id_sub = "44444444-4444-4444-4444-444444444444";
    let id_new_pub = "55555555-5555-5555-5555-555555555555";

    // Scan 0: fails with outdated yt-dlp -> DB must remain untouched (still awaiting first scan!)
    kick.push_list_err(CoreError::OutdatedYtDlp);

    // Scan 1 (first successful scan): one old VOD + one currently live stream
    kick.push_list_ok(vec![
        make_entry(id_old, "Eski Yayın", Some(7200.0), false, "public"),
        make_entry(id_live, "Canlı Yayın", None, true, "public"),
    ]);

    // Scan 2: network failure -> must change nothing
    kick.push_list_err(CoreError::ExternalCommand {
        tool: "yt-dlp".to_string(),
        code: Some(1),
        stderr: "network unreachable".to_string(),
    });

    // Scan 3: live stream is now finished (public, 3600s) + new short (<5m) + new sub_only + new public >=5m
    kick.push_list_ok(vec![
        make_entry(id_old, "Eski Yayın", Some(7200.0), false, "public"),
        make_entry(id_live, "Canlı Yayın", Some(3600.0), false, "public"),
        make_entry(id_short, "Kopuk 2dk Yayın", Some(120.0), false, "public"),
        make_entry(id_sub, "Abone Özel", Some(3600.0), false, "subscriber_only"),
        make_entry(id_new_pub, "Yeni Uzun Yayın", Some(1800.0), false, "public"),
    ]);

    let mut cfg = CoreConfig::new(dir.path());
    cfg.api_key_source = ApiKeySource::Missing;
    let core = CoreService::with_dependencies(cfg, kick.clone(), plenty_disk()).unwrap();

    // Outdated yt-dlp fails cleanly and leaves DB empty
    let err = core.scan_channel().await.unwrap_err();
    assert!(matches!(err, CoreError::OutdatedYtDlp));
    assert!(core.list_recordings().unwrap().is_empty());

    // First scan marks existing recordings as NOT auto-processed; live recording stored as live
    let s1 = core.scan_channel().await.unwrap();
    assert!(s1.is_first_scan);
    assert_eq!(s1.discovered, 2);
    assert_eq!(s1.enqueued, 0);

    let recs = core.list_recordings().unwrap();
    let old_rec = recs.iter().find(|r| r.kick_id == id_old).unwrap();
    let live_rec = recs.iter().find(|r| r.kick_id == id_live).unwrap();
    assert!(!old_rec.queued);
    assert!(live_rec.is_live);
    assert!(!live_rec.queued);

    // Manually enqueueing a live recording is rejected
    assert!(core.enqueue_recording(live_rec.id).is_err());

    // Failed network scan changes nothing
    assert!(core.scan_channel().await.is_err());
    let recs_after_err = core.list_recordings().unwrap();
    assert_eq!(recs_after_err.len(), 2);
    assert!(
        recs_after_err
            .iter()
            .find(|r| r.kick_id == id_live)
            .unwrap()
            .is_live
    );

    // Third scan: previously-live stream finished -> auto-enqueued! New >=5m public -> auto-enqueued!
    // Short (<5m) and subscriber_only -> NOT auto-enqueued!
    let s3 = core.scan_channel().await.unwrap();
    assert!(!s3.is_first_scan);
    assert_eq!(s3.enqueued, 2);

    let recs3 = core.list_recordings().unwrap();
    assert!(!recs3.iter().find(|r| r.kick_id == id_old).unwrap().queued);
    let live_now_done = recs3.iter().find(|r| r.kick_id == id_live).unwrap();
    assert!(!live_now_done.is_live);
    assert!(live_now_done.queued);
    assert!(!recs3.iter().find(|r| r.kick_id == id_short).unwrap().queued);
    assert!(!recs3.iter().find(|r| r.kick_id == id_sub).unwrap().queued);
    assert!(
        recs3
            .iter()
            .find(|r| r.kick_id == id_new_pub)
            .unwrap()
            .queued
    );
}

// =========================================================================
// TEST 2: End-to-end flow with fake Gemini server on 127.0.0.1 (429 with Retry-After,
// PROCESSING -> ACTIVE poll, DELETE cleanup), ffmpeg lavfi video, ffprobe verification
// (1080x1920, h264, yuv420p, aac), clip edit/recut (split), and delete.
// =========================================================================
#[tokio::test]
async fn end_to_end_fake_gemini_lavfi_ffprobe_and_recut() {
    let dir = TempDir::new().unwrap();
    let src_video = dir.path().join("lavfi_source.mp4");
    generate_lavfi_video(&src_video, 20, true).await;

    let gemini_json = json!({
        "clips": [
            {
                "start": "00:01",
                "end": "00:17",
                "title": "Sohbette Kahkaha Tufanı",
                "reason": "İzleyici yorumuna çok komik tepki veriyor",
                "score": 92
            },
            {
                "start": "00:05",
                "end": "00:08",
                "title": "Çok kısa (elenmeli)",
                "reason": "15 saniyeden kısa",
                "score": 99
            },
            {
                "start": "bad-ts",
                "end": "00:18",
                "title": "Bozuk zaman (elenmeli)",
                "reason": "geçersiz",
                "score": 50
            }
        ]
    })
    .to_string();

    let server = FakeGeminiServer::start(
        TEST_API_KEY,
        1, // 1 PROCESSING poll before ACTIVE
        false,
        vec![GeneratePlan::Return429ThenOk {
            retry_after: "1",
            json_body: gemini_json,
        }],
    )
    .await;

    let kick = Arc::new(FakeKickClient::new(Some(src_video.clone())));
    let vod_id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
    kick.push_list_ok(vec![]); // first scan empty
    kick.push_list_ok(vec![make_entry(
        vod_id,
        "Just Chatting Test Yayını",
        Some(600.0), // >= 5 min so auto-enqueued on 2nd scan
        false,
        "public",
    )]);

    let mut cfg = CoreConfig::new(dir.path().join("data"));
    cfg.gemini_base_url = server.base_url();
    cfg.gemini_retry = fast_retry_config();
    cfg.api_key_source = ApiKeySource::Fixed(SecretKey::new(TEST_API_KEY));

    let core = CoreService::with_dependencies(cfg, kick.clone(), plenty_disk()).unwrap();
    let mut s = core.get_settings().unwrap();
    s.analysis_backend = AnalysisBackend::GeminiApi;
    s.full_hd_download = true;
    core.update_settings(s).unwrap();
    let mut progress_rx = core.subscribe_progress();

    // First scan + second scan auto-enqueues
    core.scan_channel().await.unwrap();
    let scan = core.scan_channel().await.unwrap();
    assert_eq!(scan.enqueued, 1);

    let start = Instant::now();
    let processed = core
        .process_next_job()
        .await
        .unwrap()
        .expect("processed job");
    let elapsed = start.elapsed();

    assert_eq!(processed.status, RecordingStatus::Done);
    assert!(processed.download_done);
    assert!(processed.analysis_done);
    assert_eq!(kick.download_calls(), 1);
    assert!(
        elapsed >= Duration::from_millis(850),
        "Retry-After: 1 should have been honoured (elapsed={elapsed:?})"
    );

    // Verify fake Gemini server interactions & key safety
    {
        let st = server.state.lock().unwrap();
        assert!(!st.key_in_url_seen, "API key must NEVER appear in URL");
        assert!(!st.bad_header_seen, "x-goog-api-key header must be sent");
        assert_eq!(st.upload_count, 1);
        assert!(st.poll_count >= 2, "must poll PROCESSING then ACTIVE");
        assert_eq!(st.generate_count, 2, "429 retry then 200 OK");
        assert_eq!(st.delete_count, 1, "uploaded file must be deleted");
        assert!(st.saw_low_res);
        assert!(st.saw_json_mime);
        assert!(st.saw_response_schema);
    }

    // Verify source video was NEVER auto-deleted
    let saved_source = core.recording_file_path(processed.id).unwrap();
    assert!(saved_source.exists());
    assert_eq!(
        saved_source.file_name().unwrap().to_str().unwrap(),
        format!("{}.mp4", processed.id)
    );

    // Verify resulting clip with real ffprobe (default layout is now `wide`)
    let clips = core.list_clips(Some(processed.id)).unwrap();
    assert_eq!(clips.len(), 1);
    let clip = &clips[0];
    assert_eq!(clip.title, "Sohbette Kahkaha Tufanı");
    assert_eq!(clip.score, 92);
    assert!(clip.cut_done);
    assert_eq!(clip.layout, ClipLayout::Wide);

    let clip_path = core.clip_file_path(clip.id).unwrap();
    assert!(clip_path.exists());
    assert_eq!(
        clip_path.file_name().unwrap().to_str().unwrap(),
        format!("{}.mp4", clip.id)
    );

    let media = FfmpegMedia::new(&ToolPaths::default());
    let probed = media.probe(&clip_path).await.expect("ffprobe clip");
    assert_eq!(probed.width, 1280);
    assert_eq!(probed.height, 720);
    assert_eq!(probed.video_codec.as_deref(), Some("h264"));
    assert_eq!(probed.pix_fmt.as_deref(), Some("yuv420p"));
    assert_eq!(probed.audio_codec.as_deref(), Some("aac"));
    assert!(probed.has_audio);
    assert!(media.first_frame_is_keyframe(&clip_path).await.unwrap());

    // Verify progress events were broadcast
    assert!(progress_rx.try_recv().is_ok());

    // Editing clip with out-of-bounds end time must fail validation
    let bad_edit = core
        .edit_and_recut_clip(
            clip.id,
            ClipEdit {
                start_sec: 1.0,
                end_sec: 99.0,
                layout: ClipLayout::Split,
                focus_x: 0.5,
                title: None,
            },
        )
        .await;
    assert!(matches!(bad_edit, Err(CoreError::Validation(_))));

    // Valid edit + recut with `split` layout updates clip and preserves valid 1080x1920 h264/aac
    let recut = core
        .edit_and_recut_clip(
            clip.id,
            ClipEdit {
                start_sec: 2.0,
                end_sec: 18.0,
                layout: ClipLayout::Split,
                focus_x: 0.5,
                title: Some("Yeniden Kesilmiş Başlık".to_string()),
            },
        )
        .await
        .expect("recut clip");
    assert_eq!(recut.layout, ClipLayout::Split);
    assert_eq!(recut.title, "Yeniden Kesilmiş Başlık");
    let probed_split = media.probe(&clip_path).await.expect("ffprobe split clip");
    assert_eq!(probed_split.width, 1080);
    assert_eq!(probed_split.height, 1920);
    assert_eq!(probed_split.video_codec.as_deref(), Some("h264"));
    assert_eq!(probed_split.audio_codec.as_deref(), Some("aac"));

    // Delete clip removes DB row and file, but keeps source video
    core.delete_clip(clip.id).await.unwrap();
    assert!(!clip_path.exists());
    assert!(core.list_clips(Some(processed.id)).unwrap().is_empty());
    assert!(saved_source.exists());
}

// =========================================================================
// TEST 3: Missing GEMINI_API_KEY fails at analyzing step with clear Turkish error,
// keeps download, and retry resumes from analyzing without re-downloading.
// Also tests that secret key NEVER appears in error messages even if server echoes it.
// =========================================================================
#[tokio::test]
async fn missing_api_key_keeps_download_and_key_never_in_errors() {
    let dir = TempDir::new().unwrap();
    let src_video = dir.path().join("src.mp4");
    generate_lavfi_video(&src_video, 18, true).await;

    let vod_id = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
    let kick = Arc::new(FakeKickClient::new(Some(src_video)));
    kick.push_list_ok(vec![]);
    kick.push_list_ok(vec![make_entry(
        vod_id,
        "Anahtar Testi",
        Some(600.0),
        false,
        "public",
    )]);

    // 1. Run with Missing API key
    let data_dir = dir.path().join("data");
    {
        let mut cfg = CoreConfig::new(&data_dir);
        cfg.api_key_source = ApiKeySource::Missing;
        let core = CoreService::with_dependencies(cfg, kick.clone(), plenty_disk()).unwrap();
        let mut s = core.get_settings().unwrap();
        s.analysis_backend = AnalysisBackend::GeminiApi;
        core.update_settings(s).unwrap();
        core.scan_channel().await.unwrap();
        core.scan_channel().await.unwrap();

        let rec = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(rec.status, RecordingStatus::Failed);
        assert_eq!(rec.resume_step, Some(PipelineStep::Analyzing));
        assert!(rec.download_done);
        let msg = rec.error_message.as_deref().unwrap_or("");
        assert!(msg.contains("GEMINI_API_KEY"));
        assert!(core.recording_file_path(rec.id).unwrap().exists());
        assert_eq!(kick.download_calls(), 1);
    }

    // 2. Restart with a server that echoes the secret key on HTTP 400 -> verify key is redacted!
    // And then test HTTP 400 "API key not valid" gets the same clear message as 401/403!
    let server = FakeGeminiServer::start(
        TEST_API_KEY,
        0,
        false,
        vec![
            GeneratePlan::EchoSecretError {
                status: StatusCode::BAD_REQUEST,
            },
            GeneratePlan::InvalidKey400,
        ],
    )
    .await;

    {
        let mut cfg = CoreConfig::new(&data_dir);
        cfg.gemini_base_url = server.base_url();
        cfg.gemini_retry = fast_retry_config();
        cfg.api_key_source = ApiKeySource::Fixed(SecretKey::new(TEST_API_KEY));
        let core = CoreService::with_dependencies(cfg, kick.clone(), plenty_disk()).unwrap();

        let rec = core.list_recordings().unwrap().remove(0);
        core.retry_recording(rec.id).unwrap();

        let after_fail = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(after_fail.status, RecordingStatus::Failed);
        assert_eq!(after_fail.resume_step, Some(PipelineStep::Analyzing));
        assert_eq!(kick.download_calls(), 1, "must NOT re-download on retry");

        let err_msg = after_fail.error_message.as_deref().unwrap_or("");
        assert!(
            !err_msg.contains(TEST_API_KEY),
            "Secret key leaked into error message: {err_msg}"
        );
        assert!(
            err_msg.contains("[REDACTED]"),
            "Echoed secret should be redacted: {err_msg}"
        );
        assert_eq!(
            server.state.lock().unwrap().delete_count,
            1,
            "uploaded file must be deleted even on generateContent failure"
        );

        // Retry again: HTTP 400 "API key not valid" gets clear auth message
        core.retry_recording(rec.id).unwrap();
        let invalid_key_fail = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(invalid_key_fail.status, RecordingStatus::Failed);
        assert!(
            invalid_key_fail
                .error_message
                .as_deref()
                .unwrap_or("")
                .contains("Gemini API anahtarı geçersiz veya yetkisiz"),
            "400 API key not valid should produce clear message, got: {:?}",
            invalid_key_fail.error_message
        );
    }
}

// =========================================================================
// TEST 4: Resume after restart for EACH state: downloading, analyzing (with chunk
// persistence so completed chunks are NOT re-sent), and cutting (finished clips skipped).
// =========================================================================
#[tokio::test]
async fn resume_after_restart_for_downloading_analyzing_and_cutting() {
    let dir = TempDir::new().unwrap();
    let src_video = dir.path().join("src20.mp4");
    generate_lavfi_video(&src_video, 20, true).await;

    // --- 4A: Resume from `downloading` ---
    {
        let data_dir = dir.path().join("resume_dl");
        let kick = Arc::new(FakeKickClient::new(Some(src_video.clone())));
        let vod_id = "cccccccc-1111-1111-1111-111111111111";
        kick.push_list_ok(vec![make_entry(
            vod_id,
            "Download Resume",
            Some(600.0),
            false,
            "public",
        )]);

        let server = FakeGeminiServer::start(
            TEST_API_KEY,
            0,
            false,
            vec![GeneratePlan::ReturnOk(r#"{"clips": []}"#.to_string())],
        )
        .await;

        let mut cfg = CoreConfig::new(&data_dir);
        cfg.gemini_base_url = server.base_url();
        cfg.gemini_retry = fast_retry_config();
        cfg.api_key_source = ApiKeySource::Fixed(SecretKey::new(TEST_API_KEY));

        {
            let core =
                CoreService::with_dependencies(cfg.clone(), kick.clone(), plenty_disk()).unwrap();
            let mut s = core.get_settings().unwrap();
            s.analysis_backend = AnalysisBackend::GeminiApi;
            core.update_settings(s).unwrap();
            core.scan_channel().await.unwrap();
            let rec = core.list_recordings().unwrap().remove(0);
            core.enqueue_recording(rec.id).unwrap();
            // Simulate crash mid-downloading: claim job in DB so status='downloading', then drop CoreService
            let db = Database::open(&data_dir.join("kicklarkcia.db")).unwrap();
            let claimed = db.claim_next_job().unwrap().unwrap();
            assert_eq!(claimed.0.status, RecordingStatus::Downloading);
        }

        // Fresh CoreService after restart resumes directly from `downloading`
        let core_restarted =
            CoreService::with_dependencies(cfg, kick.clone(), plenty_disk()).unwrap();
        let rec = core_restarted.process_next_job().await.unwrap().unwrap();
        assert_eq!(rec.status, RecordingStatus::Done);
        assert_eq!(kick.download_calls(), 1);
    }

    // --- 4B: Resume from `analyzing` with persisted chunks (completed chunk 0 NOT paid for again) ---
    {
        let data_dir = dir.path().join("resume_analyze");
        let kick = Arc::new(FakeKickClient::new(Some(src_video.clone())));
        let vod_id = "cccccccc-2222-2222-2222-222222222222";
        kick.push_list_ok(vec![make_entry(
            vod_id,
            "Analyze Resume",
            Some(600.0),
            false,
            "public",
        )]);

        // 20s video with 12s chunks and 2s overlap -> 2 chunks: [0, 12] and [10, 20].
        // Chunk 0 succeeds (returns 0 clips), Chunk 1 fails with 500 across retries.
        let server = FakeGeminiServer::start(
            TEST_API_KEY,
            0,
            false,
            vec![
                GeneratePlan::ReturnOk(r#"{"clips": []}"#.to_string()),
                GeneratePlan::Always500,
                GeneratePlan::Always500,
            ],
        )
        .await;

        let mut cfg = CoreConfig::new(&data_dir);
        cfg.gemini_base_url = server.base_url();
        cfg.gemini_retry = RetryConfig {
            max_retries: 1,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(50),
            poll_interval: Duration::from_millis(10),
            max_polls: 10,
            max_parse_retries: 0,
        };
        cfg.api_key_source = ApiKeySource::Fixed(SecretKey::new(TEST_API_KEY));
        cfg.chunk_duration_sec = 12.0;
        cfg.chunk_overlap_sec = 2.0;

        let rec_id = {
            let core =
                CoreService::with_dependencies(cfg.clone(), kick.clone(), plenty_disk()).unwrap();
            let mut s = core.get_settings().unwrap();
            s.analysis_backend = AnalysisBackend::GeminiApi;
            core.update_settings(s).unwrap();
            core.scan_channel().await.unwrap();
            let rec = core.list_recordings().unwrap().remove(0);
            core.enqueue_recording(rec.id).unwrap();
            let failed = core.process_next_job().await.unwrap().unwrap();
            assert_eq!(failed.status, RecordingStatus::Failed);
            assert_eq!(failed.resume_step, Some(PipelineStep::Analyzing));
            assert_eq!(kick.download_calls(), 1);
            assert_eq!(server.state.lock().unwrap().upload_count, 2);
            failed.id
        };

        // Now chunk 1 succeeds on restart; chunk 0 MUST be loaded from SQLite and NOT uploaded again!
        server.push_generate_plan(GeneratePlan::ReturnOk(r#"{"clips": []}"#.to_string()));

        // Simulate crash mid-analyzing by putting status back to `analyzing` directly in DB
        {
            let db = Database::open(&data_dir.join("kicklarkcia.db")).unwrap();
            db.mark_download_complete(rec_id, 20.0).unwrap();
        }

        let core_restarted =
            CoreService::with_dependencies(cfg, kick.clone(), plenty_disk()).unwrap();
        let done = core_restarted.process_next_job().await.unwrap().unwrap();
        assert_eq!(done.status, RecordingStatus::Done);
        assert_eq!(kick.download_calls(), 1, "download must NOT be repeated");
        assert_eq!(
            server.state.lock().unwrap().upload_count,
            3,
            "chunk 0 must NOT be re-uploaded; only chunk 1 should upload once more (2 + 1 = 3)"
        );
    }

    // --- 4C: Resume from `cutting` (already-cut clip 1 is NOT recut; clip 2 is cut) ---
    {
        let data_dir = dir.path().join("resume_cut");
        let kick = Arc::new(FakeKickClient::new(Some(src_video.clone())));
        let vod_id = "cccccccc-3333-3333-3333-333333333333";
        kick.push_list_ok(vec![make_entry(
            vod_id,
            "Cut Resume",
            Some(600.0),
            false,
            "public",
        )]);

        let mut cfg = CoreConfig::new(&data_dir);
        cfg.api_key_source = ApiKeySource::Missing; // Must never be needed in cutting!

        let (clip1_id, clip2_id, clip1_sentinel) = {
            let core =
                CoreService::with_dependencies(cfg.clone(), kick.clone(), plenty_disk()).unwrap();
            let mut s = core.get_settings().unwrap();
            s.full_hd_download = true;
            core.update_settings(s).unwrap();
            core.scan_channel().await.unwrap();
            let rec = core.list_recordings().unwrap().remove(0);

            // Place finished source video & set DB to `cutting` with 2 clips (clip 1 already cut!)
            tokio::fs::copy(
                &src_video,
                data_dir.join("videos").join(format!("{}.mp4", rec.id)),
            )
            .await
            .unwrap();

            let db = Database::open(&data_dir.join("kicklarkcia.db")).unwrap();
            db.mark_download_complete(rec.id, 20.0).unwrap();
            let clips = db
                .finish_analysis(
                    rec.id,
                    &[
                        ClipCandidate {
                            start_sec: 0.0,
                            end_sec: 15.0,
                            title: "Klip 1".to_string(),
                            reason: "İlk".to_string(),
                            score: 90,
                            focus_x: 0.5,
                        },
                        ClipCandidate {
                            start_sec: 4.0,
                            end_sec: 19.0,
                            title: "Klip 2".to_string(),
                            reason: "İkinci".to_string(),
                            score: 80,
                            focus_x: 0.5,
                        },
                    ],
                    ClipLayout::Larkcia,
                )
                .unwrap();

            let sentinel = b"ALREADY_CUT_CLIP_SENTINEL".to_vec();
            tokio::fs::write(
                data_dir.join("clips").join(format!("{}.mp4", clips[0].id)),
                &sentinel,
            )
            .await
            .unwrap();
            db.mark_clip_cut_done(clips[0].id).unwrap();

            (clips[0].id, clips[1].id, sentinel)
        };

        // Restart fresh CoreService -> resumes directly in `cutting`
        let core_restarted =
            CoreService::with_dependencies(cfg, kick.clone(), plenty_disk()).unwrap();
        let done = core_restarted.process_next_job().await.unwrap().unwrap();
        assert_eq!(done.status, RecordingStatus::Done);
        assert_eq!(kick.download_calls(), 0, "must not re-download");

        // Clip 1 must NOT have been overwritten
        let clip1_bytes = tokio::fs::read(core_restarted.clip_file_path(clip1_id).unwrap())
            .await
            .unwrap();
        assert_eq!(clip1_bytes, clip1_sentinel);

        // Clip 2 must be freshly cut and valid 1080x1920 h264/aac
        let clip2_path = core_restarted.clip_file_path(clip2_id).unwrap();
        assert!(clip2_path.exists());
        let media = FfmpegMedia::new(&ToolPaths::default());
        let probed = media.probe(&clip2_path).await.unwrap();
        assert_eq!(probed.width, 1080);
        assert_eq!(probed.height, 1920);
        assert_eq!(probed.video_codec.as_deref(), Some("h264"));
        assert_eq!(probed.audio_codec.as_deref(), Some("aac"));
    }
}

// =========================================================================
// TEST 5: Silent video (no audio), subscriber-only error, disk-full error,
// and Gemini file FAILED still deletes the uploaded file.
// =========================================================================
#[tokio::test]
async fn silent_video_cut_and_error_cases() {
    let dir = TempDir::new().unwrap();

    // 5A: Silent video (no audio) cuts cleanly in both blur and split layouts
    let silent_src = dir.path().join("silent.mp4");
    generate_lavfi_video(&silent_src, 6, false).await;
    let media = FfmpegMedia::new(&ToolPaths::default());
    let info = media.probe(&silent_src).await.unwrap();
    assert!(!info.has_audio);

    for (name, layout) in [
        ("larkcia", ClipLayout::Larkcia),
        ("blur", ClipLayout::Blur),
        ("split", ClipLayout::Split),
    ] {
        let tmp = dir.path().join(format!("{name}.tmp.mp4"));
        let out = dir.path().join(format!("{name}.mp4"));
        media
            .cut_clip(
                &silent_src,
                &info,
                &tmp,
                &out,
                0.5,
                4.5,
                layout,
                CameraRect::default(),
                0.5,
                "sessiz test",
            )
            .await
            .expect("silent cut");
        let probed = media.probe(&out).await.unwrap();
        assert_eq!(probed.width, 1080);
        assert_eq!(probed.height, 1920);
        assert_eq!(probed.video_codec.as_deref(), Some("h264"));
        assert_eq!(probed.pix_fmt.as_deref(), Some("yuv420p"));
        assert!(!probed.has_audio);
    }

    // 5B: Subscriber-only recording gives clear Turkish error when manually enqueued
    {
        let data_dir = dir.path().join("sub_only");
        let kick = Arc::new(FakeKickClient::new(None));
        kick.push_list_ok(vec![make_entry(
            "dddddddd-1111-1111-1111-111111111111",
            "Abone Özel Yayın",
            Some(1200.0),
            false,
            "subscriber_only",
        )]);
        let core = CoreService::with_dependencies(CoreConfig::new(&data_dir), kick, plenty_disk())
            .unwrap();
        core.scan_channel().await.unwrap();
        let rec = core.list_recordings().unwrap().remove(0);
        core.enqueue_recording(rec.id).unwrap();
        let failed = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(failed.status, RecordingStatus::Failed);
        assert!(failed
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("abonelere özel"));
    }

    // 5C: Insufficient disk space gives clear Turkish error before downloading
    {
        let data_dir = dir.path().join("disk_full");
        let kick = Arc::new(FakeKickClient::new(Some(silent_src.clone())));
        kick.push_list_ok(vec![make_entry(
            "dddddddd-2222-2222-2222-222222222222",
            "Büyük Yayın",
            Some(3600.0),
            false,
            "public",
        )]);
        let low_disk = Arc::new(FixedDiskSpaceChecker {
            available: 10 * 1024 * 1024,
        });
        let core =
            CoreService::with_dependencies(CoreConfig::new(&data_dir), kick.clone(), low_disk)
                .unwrap();
        core.scan_channel().await.unwrap();
        let rec = core.list_recordings().unwrap().remove(0);
        core.enqueue_recording(rec.id).unwrap();
        let failed = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(failed.status, RecordingStatus::Failed);
        assert_eq!(kick.download_calls(), 0, "must fail BEFORE downloading");
        assert!(failed
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("boş disk alanı"));
    }

    // 5D: Gemini file state=FAILED returns error AND still deletes the uploaded file
    {
        let data_dir = dir.path().join("gemini_file_failed");
        let server = FakeGeminiServer::start(TEST_API_KEY, 0, true, vec![]).await;
        let kick = Arc::new(FakeKickClient::new(Some(silent_src)));
        kick.push_list_ok(vec![make_entry(
            "dddddddd-3333-3333-3333-333333333333",
            "Gemini Failed Dosya",
            Some(600.0),
            false,
            "public",
        )]);
        let mut cfg = CoreConfig::new(&data_dir);
        cfg.gemini_base_url = server.base_url();
        cfg.gemini_retry = fast_retry_config();
        cfg.api_key_source = ApiKeySource::Fixed(SecretKey::new(TEST_API_KEY));
        let core = CoreService::with_dependencies(cfg, kick, plenty_disk()).unwrap();
        let mut s = core.get_settings().unwrap();
        s.analysis_backend = AnalysisBackend::GeminiApi;
        core.update_settings(s).unwrap();
        core.scan_channel().await.unwrap();
        let rec = core.list_recordings().unwrap().remove(0);
        core.enqueue_recording(rec.id).unwrap();
        let failed = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(failed.status, RecordingStatus::Failed);
        assert_eq!(
            server.state.lock().unwrap().delete_count,
            1,
            "uploaded file must be deleted even when file processing state is FAILED"
        );
    }
}
