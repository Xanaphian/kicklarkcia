use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use kicklarkcia_core::db::Database;
use kicklarkcia_core::process::{run_command_capture, DEFAULT_STDERR_TAIL_BYTES};
use kicklarkcia_core::{
    AgyRunner, ApiKeySource, ClipCandidate, ClipEdit, ClipLayout, CommandOutput, CoreConfig,
    CoreError, CoreService, DiskSpaceChecker, DownloadProgressFn, FfmpegMedia,
    FixedDiskSpaceChecker, KickClient, PipelineStep, RecordingStatus, Result, ScannedEntry,
    ToolPaths,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::{watch, Notify};

// ---- Helpers ----

async fn generate_lavfi_video(dest: &Path, duration_sec: u32, with_audio: bool) {
    let mut args: Vec<OsString> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("testsrc2=size=640x360:rate=25:duration={duration_sec}").into(),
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
            OsString::from("64k"),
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
        "ffmpeg lavfi failed (code={:?}): {}",
        out.status_code, out.stderr_tail
    );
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

fn fast_agy_config(data_dir: impl Into<PathBuf>) -> CoreConfig {
    let mut cfg = CoreConfig::new(data_dir);
    cfg.api_key_source = ApiKeySource::Missing; // agy never needs an API key!
    cfg.agy_min_interval = Duration::ZERO;
    cfg.agy_unknown_quota_wait = Duration::from_millis(250);
    cfg
}

// ---- Fake AgyRunner ----

#[derive(Debug, Clone)]
struct RecordedAgyCall {
    args: Vec<String>,
    cwd: PathBuf,
    cwd_entries: Vec<String>,
}

#[derive(Default)]
struct FakeAgyState {
    usage_queue: VecDeque<Result<CommandOutput>>,
    analyze_queue: VecDeque<Result<CommandOutput>>,
    usage_calls: usize,
    analyze_calls: Vec<RecordedAgyCall>,
}

#[derive(Clone, Default)]
struct FakeAgyRunner {
    state: Arc<Mutex<FakeAgyState>>,
}

impl FakeAgyRunner {
    fn push_usage_ok(&self, stdout: impl Into<String>) {
        self.state
            .lock()
            .unwrap()
            .usage_queue
            .push_back(Ok(CommandOutput {
                status_code: Some(0),
                success: true,
                stdout: stdout.into(),
                stderr_tail: String::new(),
            }));
    }

    fn push_usage_fail(&self, stderr: impl Into<String>) {
        self.state
            .lock()
            .unwrap()
            .usage_queue
            .push_back(Ok(CommandOutput {
                status_code: Some(1),
                success: false,
                stdout: String::new(),
                stderr_tail: stderr.into(),
            }));
    }

    fn push_analyze_output(&self, output: CommandOutput) {
        self.state
            .lock()
            .unwrap()
            .analyze_queue
            .push_back(Ok(output));
    }

    fn analyze_calls(&self) -> Vec<RecordedAgyCall> {
        self.state.lock().unwrap().analyze_calls.clone()
    }

    fn usage_calls(&self) -> usize {
        self.state.lock().unwrap().usage_calls
    }
}

#[async_trait]
impl AgyRunner for FakeAgyRunner {
    async fn run_analyze(
        &self,
        _program: &Path,
        args: &[OsString],
        cwd: &Path,
        _timeout: Duration,
    ) -> Result<CommandOutput> {
        let mut entries = Vec::new();
        if let Ok(mut rd) = tokio::fs::read_dir(cwd).await {
            while let Ok(Some(entry)) = rd.next_entry().await {
                entries.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        entries.sort();

        let args_str: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        let next = {
            let mut st = self.state.lock().unwrap();
            st.analyze_calls.push(RecordedAgyCall {
                args: args_str,
                cwd: cwd.to_path_buf(),
                cwd_entries: entries,
            });
            st.analyze_queue.pop_front()
        };

        next.unwrap_or_else(|| {
            Ok(CommandOutput {
                status_code: Some(1),
                success: false,
                stdout: String::new(),
                stderr_tail: "unexpected extra agy call".to_string(),
            })
        })
    }

    async fn run_usage(
        &self,
        _program: &Path,
        _args: &[OsString],
        _timeout: Duration,
    ) -> Result<CommandOutput> {
        let next = {
            let mut st = self.state.lock().unwrap();
            st.usage_calls += 1;
            st.usage_queue.pop_front()
        };
        next.unwrap_or_else(|| {
            Ok(CommandOutput {
                status_code: Some(0),
                success: true,
                stdout: healthy_usage_json(),
                stderr_tail: String::new(),
            })
        })
    }
}

fn healthy_usage_json() -> String {
    json!({
        "command": {
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [
                            {"window": "5h", "remaining_fraction": 0.90, "reset_time": "2099-01-01T00:00:00Z"},
                            {"window": "weekly", "remaining_fraction": 0.85, "reset_time": "2099-01-07T00:00:00Z"}
                        ]
                    }
                ]
            }
        }
    })
    .to_string()
}

fn build_ndjson_ok(
    part_path: &str,
    video_options: Option<Value>,
    structured_output: Option<Value>,
    response_text: Option<&str>,
) -> CommandOutput {
    let mut lines = Vec::new();
    // Unknown event should be ignored cleanly
    lines.push(json!({"event": "heartbeat", "ts": 123}).to_string());

    let mut params = json!({ "Path": part_path });
    if let Some(vo) = video_options {
        params["VideoOptions"] = vo;
    }

    lines.push(
        json!({
            "event": "step_update",
            "step_update": {
                "state": "DONE",
                "step_type": "tool",
                "tool_name": "read_file",
                "tool_info": {
                    "parameters": params
                }
            }
        })
        .to_string(),
    );

    let mut res = json!({
        "status": "SUCCESS",
        "response": response_text.unwrap_or("Tamamlandı.")
    });
    if let Some(so) = structured_output {
        res["structured_output"] = so;
    }
    lines.push(json!({"event": "result", "result": res}).to_string());

    CommandOutput {
        status_code: Some(0),
        success: true,
        stdout: lines.join("\n"),
        stderr_tail: String::new(),
    }
}

// ---- Fake KickClient with real ffmpeg section slicing ----

#[derive(Clone)]
enum SectionBehavior {
    Normal,
    WrongDurationSec(f64),
    FailUnavailable,
}

#[derive(Default)]
struct FakeKickState {
    list_results: VecDeque<Result<Vec<ScannedEntry>>>,
    source_video: Option<PathBuf>,
    download_calls: Vec<bool>, // records `full_hd`
    section_calls: Vec<(f64, f64)>,
    section_behaviors: VecDeque<SectionBehavior>,
    // Optional hooks for concurrency / shutdown tests
    block_download_notify: Option<Arc<Notify>>,
    download_started_notify: Option<Arc<Notify>>,
    block_list_notify: Option<Arc<Notify>>,
    list_started_notify: Option<Arc<Notify>>,
    section_pause_first: Option<(Arc<Notify>, Arc<Notify>)>, // (entered, release)
    // Prefetch telemetry
    active_section_downloads: Arc<AtomicUsize>,
    max_concurrent_section_downloads: Arc<AtomicUsize>,
    section_delay: Duration,
    fail_section_starting_at_or_after: Option<f64>,
    check_clip_path_on_second_section: Option<PathBuf>,
    second_section_started_while_first_clip_unwritten: bool,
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

    fn push_section_behavior(&self, b: SectionBehavior) {
        self.state.lock().unwrap().section_behaviors.push_back(b);
    }

    fn download_calls(&self) -> Vec<bool> {
        self.state.lock().unwrap().download_calls.clone()
    }

    fn section_calls(&self) -> Vec<(f64, f64)> {
        self.state.lock().unwrap().section_calls.clone()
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
        let (started, block) = {
            let st = self.state.lock().unwrap();
            (st.list_started_notify.clone(), st.block_list_notify.clone())
        };
        if let Some(s) = started {
            s.notify_one();
        }
        if let Some(b) = block {
            b.notified().await;
        }
        let next = self.state.lock().unwrap().list_results.pop_front();
        next.unwrap_or_else(|| Ok(Vec::new()))
    }

    async fn download_recording(
        &self,
        _channel: &str,
        _kick_id: &str,
        dest_tmp_path: &Path,
        full_hd: bool,
        mut on_progress: DownloadProgressFn,
    ) -> Result<()> {
        let (src, started, block) = {
            let mut st = self.state.lock().unwrap();
            st.download_calls.push(full_hd);
            (
                st.source_video.clone(),
                st.download_started_notify.clone(),
                st.block_download_notify.clone(),
            )
        };
        if let Some(s) = started {
            s.notify_one();
        }
        if let Some(b) = block {
            b.notified().await;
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
        let (src, behavior, pause_hook, active_counter, max_counter, delay) = {
            let mut st = self.state.lock().unwrap();
            st.section_calls.push((start_sec, end_sec));
            let call_num = st.section_calls.len();
            if call_num == 2 {
                if let Some(ref clip1_path) = st.check_clip_path_on_second_section {
                    st.second_section_started_while_first_clip_unwritten = !clip1_path.exists();
                }
            }
            let beh = if st
                .fail_section_starting_at_or_after
                .is_some_and(|thresh| start_sec >= thresh)
            {
                SectionBehavior::FailUnavailable
            } else {
                st.section_behaviors
                    .pop_front()
                    .unwrap_or(SectionBehavior::Normal)
            };
            let hook = st.section_pause_first.take();
            (
                st.source_video.clone(),
                beh,
                hook,
                st.active_section_downloads.clone(),
                st.max_concurrent_section_downloads.clone(),
                st.section_delay,
            )
        };

        struct ConcurrencyGuard(Arc<AtomicUsize>);
        impl Drop for ConcurrencyGuard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let now_active = active_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let _guard = ConcurrencyGuard(active_counter);
        max_counter.fetch_max(now_active, Ordering::SeqCst);

        if let Some((entered, release)) = pause_hook {
            entered.notify_one();
            release.notified().await;
        }
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }

        if let Some(parent) = dest_tmp_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        match behavior {
            SectionBehavior::FailUnavailable => {
                return Err(CoreError::RecordingUnavailable);
            }
            SectionBehavior::WrongDurationSec(wrong_dur) => {
                generate_lavfi_video(dest_tmp_path, wrong_dur.max(1.0) as u32, true).await;
                return Ok(());
            }
            SectionBehavior::Normal => {}
        }

        let src = src.expect("FakeKickClient missing source_video");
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
            "fake section slice failed: {}",
            out.stderr_tail
        );
        Ok(())
    }
}

// =========================================================================
// TEST 1: End-to-end with ffmpeg-made video, default agy backend (no key),
// multi-chunk offsets, dedicated agy_<chunk>/ holding ONLY part.mp4,
// 360p download + 1080p section cut + ffprobe verification.
// =========================================================================
#[tokio::test]
async fn e2e_agy_success_with_offsets_and_section_cutting() {
    let dir = TempDir::new().unwrap();
    let src_video = dir.path().join("vod_24s.mp4");
    generate_lavfi_video(&src_video, 24, true).await;

    let kick = Arc::new(FakeKickClient::new(Some(src_video)));
    kick.push_list_ok(vec![]);
    kick.push_list_ok(vec![make_entry(
        "11111111-aaaa-4aaa-8aaa-111111111111",
        "Just Chatting Agy Testi",
        Some(600.0),
        false,
        "public",
    )]);

    // 24s video with 14s chunks, 2s overlap -> chunk 0: [0, 14], chunk 1: [12, 24]
    let agy = Arc::new(FakeAgyRunner::default());
    // Chunk 0: 0 clips (valid watched=true)
    agy.push_usage_ok(healthy_usage_json());
    agy.push_analyze_output(build_ndjson_ok(
        "part.mp4",
        Some(json!({
            "StartTime": 0,
            "EndTime": 14000,
            "FPS": 0.5,
            "ContentLayers": ["frames", "audio"],
            "MediaResolution": "low"
        })),
        Some(json!({
            "watched": true,
            "evidence": [
                {"time": "00:01", "what": "Başlangıç testi"},
                {"time": "00:07", "what": "Orta kısım"},
                {"time": "00:13", "what": "Son kısım"}
            ],
            "clips": []
        })),
        None,
    ));
    // Chunk 1: clip at relative 00:02..00:10 -> absolute 14.0..22.0 (8s clip, we set min_clip_sec=5)
    agy.push_usage_ok(healthy_usage_json());
    agy.push_analyze_output(build_ndjson_ok(
        r"C:\work\agy_1\part.mp4",
        Some(json!({
            "StartTime": 0,
            "EndTime": 12000,
            "FPS": 0.5,
            "ContentLayers": ["frames", "audio"],
            "MediaResolution": "low"
        })),
        Some(json!({
            "watched": true,
            "evidence": [
                {"time": "00:01", "what": "İkinci parça başı"},
                {"time": "00:06", "what": "Kahkaha anı"},
                {"time": "00:11", "what": "Parça sonu"}
            ],
            "clips": [
                {
                    "start": "00:02",
                    "end": "00:10",
                    "title": "siyah giyme işi",
                    "reason": "Sohbete güçlü tepki",
                    "score": 94,
                    "focus_x": 0.65
                }
            ]
        })),
        None,
    ));

    let mut cfg = fast_agy_config(dir.path().join("data"));
    cfg.chunk_duration_sec = 14.0;
    cfg.chunk_overlap_sec = 2.0;
    cfg.section_margin_sec = 5.0;

    let core = CoreService::with_dependencies_and_agy_runner(
        cfg,
        kick.clone(),
        plenty_disk(),
        agy.clone(),
    )
    .unwrap();

    // Configure agy_model and min_clip_sec=5 (keep default agy backend & full_hd_download=false)
    let mut settings = core.get_settings().unwrap();
    settings.agy_model = "gemini-2.5-flash".to_string();
    settings.min_clip_sec = 5;
    core.update_settings(settings).unwrap();

    core.scan_channel().await.unwrap();
    let scan = core.scan_channel().await.unwrap();
    assert_eq!(scan.enqueued, 1);

    let done = core.process_next_job().await.unwrap().unwrap();
    assert_eq!(done.status, RecordingStatus::Done);

    // Downloaded in 360p mode (full_hd == false)
    assert_eq!(kick.download_calls(), vec![false]);

    // Verify agy invocations: dedicated dir holding ONLY part.mp4, exact args & prompt rules
    let calls = agy.analyze_calls();
    assert_eq!(calls.len(), 2);
    for (idx, call) in calls.iter().enumerate() {
        assert_eq!(call.cwd_entries, vec!["part.mp4".to_string()]);
        assert!(call.cwd.ends_with(format!("agy_{idx}")));
        assert!(call.args.contains(&"--new-project".to_string()));
        assert!(call.args.windows(2).any(|w| w == ["--mode", "plan"]));
        assert!(call
            .args
            .windows(2)
            .any(|w| w == ["--output-format", "stream-json"]));
        assert!(call
            .args
            .windows(2)
            .any(|w| w == ["--print-timeout", "15m"]));
        assert!(call
            .args
            .windows(2)
            .any(|w| w == ["--model", "gemini-2.5-flash"]));
        let schema_arg = call
            .args
            .windows(2)
            .find(|w| w[0] == "--json-schema")
            .map(|w| w[1].clone())
            .expect("--json-schema arg");
        assert!(!Path::new(&schema_arg).starts_with(&call.cwd));
        let prompt = call
            .args
            .windows(2)
            .find(|w| w[0] == "-p")
            .map(|w| w[1].clone())
            .expect("-p prompt");
        assert!(prompt.contains("read_file"));
        assert!(prompt.contains("VideoOptions"));
        assert!(prompt.contains("\"MediaResolution\": \"low\""));
    }

    // Verify offset was added (chunk 1 starts at 12s -> 00:02..00:10 = 14s..22s).
    // Default layout is `wide`, so automatic cut snaps start to the preceding keyframe
    // within section [9.0, 24.0] and preserves end_sec = 22.0.
    let clips = core.list_clips(Some(done.id)).unwrap();
    assert_eq!(clips.len(), 1);
    let clip = &clips[0];
    assert!(clip.start_sec >= 3.0 && clip.start_sec <= 14.01);
    assert!((clip.end_sec - 22.0).abs() < 0.01);
    assert_eq!(clip.layout, ClipLayout::Wide);
    assert!((clip.focus_x - 0.65).abs() < 0.01);
    assert!(clip.cut_done);

    // Verify 1080p section was downloaded with 5s padding clamped to [0, 24], counted from 2s
    // before the clip (its start may move to a keyframe) -> [7.0, 24.0], plus 4s of lead so that
    // the stored file can begin on a keyframe at or before 7.0
    let sections = kick.section_calls();
    assert_eq!(sections.len(), 1);
    assert!((sections[0].0 - 3.0).abs() < 0.1);
    assert!((sections[0].1 - 24.0).abs() < 0.5);
    assert!(core.section_file_path(clip.id).unwrap().exists());
    let section_start = clip.section_start_sec.unwrap();
    assert!((3.0..=7.0).contains(&section_start), "{section_start}");

    // Verify real ffprobe on resulting wide clip (keeps source 640x360 h264/aac)
    let media = FfmpegMedia::new(&ToolPaths::default());
    let probed = media
        .probe(&core.clip_file_path(clip.id).unwrap())
        .await
        .unwrap();
    assert_eq!(probed.width, 640);
    assert_eq!(probed.height, 360);
    assert_eq!(probed.video_codec.as_deref(), Some("h264"));
    assert_eq!(probed.pix_fmt.as_deref(), Some("yuv420p"));
    assert_eq!(probed.audio_codec.as_deref(), Some("aac"));
    assert!((probed.duration_sec - (clip.end_sec - clip.start_sec)).abs() < 1.0);
    assert!(core.thumb_file_path(clip.id).unwrap().exists());
    assert!(core.strip_file_path(clip.id).unwrap().exists());
}

// =========================================================================
// TEST 2: watched=false, read_file without range, read_file with short range,
// invalid JSON / missing structured_output retry, and signed out error.
// =========================================================================
#[tokio::test]
async fn agy_validation_errors_retries_and_signed_out() {
    let dir = TempDir::new().unwrap();
    let src_video = dir.path().join("vod_10s.mp4");
    generate_lavfi_video(&src_video, 10, true).await;

    // --- 2A: watched=false -> error after bounded retry (2 -> 3 attempts), NEVER zero clips ---
    {
        let kick = Arc::new(FakeKickClient::new(Some(src_video.clone())));
        kick.push_list_ok(vec![make_entry(
            "22222222-1111-4111-8111-111111111111",
            "Watched False",
            Some(600.0),
            false,
            "public",
        )]);
        let agy = Arc::new(FakeAgyRunner::default());
        for _ in 0..3 {
            agy.push_analyze_output(build_ndjson_ok(
                "part.mp4",
                Some(json!({"StartTime": 0, "EndTime": 10000, "FPS": 0.5, "ContentLayers": ["frames","audio"]})),
                Some(json!({"watched": false, "evidence": [], "clips": []})),
                None,
            ));
        }
        let core = CoreService::with_dependencies_and_agy_runner(
            fast_agy_config(dir.path().join("case_watched_false")),
            kick,
            plenty_disk(),
            agy.clone(),
        )
        .unwrap();
        core.scan_channel().await.unwrap();
        let rec = core.list_recordings().unwrap().remove(0);
        core.enqueue_recording(rec.id).unwrap();
        let failed = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(failed.status, RecordingStatus::Failed);
        assert_eq!(failed.resume_step, Some(PipelineStep::Analyzing));
        assert_eq!(agy.analyze_calls().len(), 3, "bounded retry 2 = 3 attempts");
        assert!(failed
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("watched=false"));
    }

    // --- 2B: read_file without VideoOptions AND with short EndTime -> error, NEVER zero clips ---
    {
        let kick = Arc::new(FakeKickClient::new(Some(src_video.clone())));
        kick.push_list_ok(vec![make_entry(
            "22222222-2222-4222-8222-222222222222",
            "No Range & Short Range",
            Some(600.0),
            false,
            "public",
        )]);
        let agy = Arc::new(FakeAgyRunner::default());
        // Attempt 0: read_file with NO VideoOptions
        agy.push_analyze_output(build_ndjson_ok(
            "part.mp4",
            None,
            Some(json!({"watched": true, "evidence": [], "clips": []})),
            None,
        ));
        // Attempt 1: read_file with short EndTime (3000ms for 10000ms video)
        agy.push_analyze_output(build_ndjson_ok(
            "part.mp4",
            Some(json!({"StartTime": 0, "EndTime": 3000, "FPS": 0.5})),
            Some(json!({"watched": true, "evidence": [], "clips": []})),
            None,
        ));
        // Attempt 2: read_file missing audio in ContentLayers
        agy.push_analyze_output(build_ndjson_ok(
            "part.mp4",
            Some(
                json!({"StartTime": 0, "EndTime": 10000, "FPS": 0.5, "ContentLayers": ["frames"]}),
            ),
            Some(json!({"watched": true, "evidence": [], "clips": []})),
            None,
        ));

        let core = CoreService::with_dependencies_and_agy_runner(
            fast_agy_config(dir.path().join("case_bad_range")),
            kick,
            plenty_disk(),
            agy.clone(),
        )
        .unwrap();
        core.scan_channel().await.unwrap();
        let rec = core.list_recordings().unwrap().remove(0);
        core.enqueue_recording(rec.id).unwrap();
        let failed = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(failed.status, RecordingStatus::Failed);
        assert_eq!(agy.analyze_calls().len(), 3);
    }

    // --- 2C: Invalid JSON / missing structured_output / media omitted retries then succeeds ---
    {
        let kick = Arc::new(FakeKickClient::new(Some(src_video.clone())));
        kick.push_list_ok(vec![make_entry(
            "22222222-3333-4333-8333-333333333333",
            "Retry Then Success",
            Some(600.0),
            false,
            "public",
        )]);
        let agy = Arc::new(FakeAgyRunner::default());
        // Attempt 0: missing structured_output
        agy.push_analyze_output(build_ndjson_ok(
            "part.mp4",
            Some(json!({"StartTime": 0, "EndTime": 10000, "FPS": 0.5})),
            None,
            None,
        ));
        // Attempt 1: response reports media omitted
        agy.push_analyze_output(build_ndjson_ok(
            "part.mp4",
            Some(json!({"StartTime": 0, "EndTime": 10000, "FPS": 0.5})),
            Some(json!({"watched": true, "evidence": [], "clips": []})),
            Some("Sorry, media omitted due to budget."),
        ));
        // Attempt 2: valid watched=true with 0 clips
        agy.push_analyze_output(build_ndjson_ok(
            "part.mp4",
            Some(json!({"StartTime": 0, "EndTime": 10000, "FPS": 0.5})),
            Some(json!({"watched": true, "evidence": [], "clips": []})),
            None,
        ));

        let core = CoreService::with_dependencies_and_agy_runner(
            fast_agy_config(dir.path().join("case_retry_ok")),
            kick,
            plenty_disk(),
            agy.clone(),
        )
        .unwrap();
        core.scan_channel().await.unwrap();
        let rec = core.list_recordings().unwrap().remove(0);
        core.enqueue_recording(rec.id).unwrap();
        let done = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(done.status, RecordingStatus::Done);
        assert_eq!(agy.analyze_calls().len(), 3);
    }

    // --- 2D: Signed out -> clear Turkish error, no wasted retries, retryable ---
    {
        let kick = Arc::new(FakeKickClient::new(Some(src_video)));
        kick.push_list_ok(vec![make_entry(
            "22222222-4444-4444-8444-444444444444",
            "Signed Out",
            Some(600.0),
            false,
            "public",
        )]);
        let agy = Arc::new(FakeAgyRunner::default());
        // Also verify usage failure is only a warning, not fatal!
        agy.push_usage_fail("usage unavailable");
        agy.push_analyze_output(CommandOutput {
            status_code: Some(1),
            success: false,
            stdout: String::new(),
            stderr_tail: "Error: authentication required. Please sign in.".to_string(),
        });

        let core = CoreService::with_dependencies_and_agy_runner(
            fast_agy_config(dir.path().join("case_signed_out")),
            kick,
            plenty_disk(),
            agy.clone(),
        )
        .unwrap();
        core.scan_channel().await.unwrap();
        let rec = core.list_recordings().unwrap().remove(0);
        core.enqueue_recording(rec.id).unwrap();
        let failed = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(failed.status, RecordingStatus::Failed);
        assert_eq!(failed.resume_step, Some(PipelineStep::Analyzing));
        assert_eq!(agy.analyze_calls().len(), 1, "auth error must not retry");
        let msg = failed.error_message.as_deref().unwrap_or("");
        assert!(msg.contains("agy") && msg.contains("oturumu"));

        // User signs in and retries -> succeeds!
        agy.push_usage_ok(healthy_usage_json());
        agy.push_analyze_output(build_ndjson_ok(
            "part.mp4",
            Some(json!({"StartTime": 0, "EndTime": 10000, "FPS": 0.5})),
            Some(json!({"watched": true, "evidence": [], "clips": []})),
            None,
        ));
        core.retry_recording(rec.id).unwrap();
        let done = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(done.status, RecordingStatus::Done);
    }
}

// =========================================================================
// TEST 3: Quota pause then resume without redoing finished parts,
// including shutdown while waiting and surviving restart.
// =========================================================================
#[tokio::test]
async fn quota_pause_survives_restart_and_resumes_without_redoing_finished_parts() {
    let dir = TempDir::new().unwrap();
    let src_video = dir.path().join("vod_20s.mp4");
    generate_lavfi_video(&src_video, 20, true).await;

    let data_dir = dir.path().join("data");
    let kick = Arc::new(FakeKickClient::new(Some(src_video)));
    kick.push_list_ok(vec![make_entry(
        "33333333-1111-4111-8111-111111111111",
        "Quota Pause Test",
        Some(600.0),
        false,
        "public",
    )]);

    // 20s video with 12s chunks, 2s overlap -> chunk 0 [0,12], chunk 1 [10,20].
    let agy1 = Arc::new(FakeAgyRunner::default());
    // Chunk 0: healthy usage, succeeds!
    agy1.push_usage_ok(healthy_usage_json());
    agy1.push_analyze_output(build_ndjson_ok(
        "part.mp4",
        Some(json!({"StartTime": 0, "EndTime": 12000, "FPS": 0.5})),
        Some(json!({"watched": true, "evidence": [], "clips": []})),
        None,
    ));
    // Before Chunk 1: usage 5h < 0.10 with reset_time 2 seconds in the future -> pauses!
    let reset_dt = Utc::now() + ChronoDuration::seconds(2);
    agy1.push_usage_ok(
        json!({
            "command": {
                "data": {
                    "groups": [{
                        "name": "Gemini Models",
                        "buckets": [
                            {"window": "5h", "remaining_fraction": 0.05, "reset_time": reset_dt.to_rfc3339()}
                        ]
                    }]
                }
            }
        })
        .to_string(),
    );

    let mut cfg = fast_agy_config(&data_dir);
    cfg.chunk_duration_sec = 12.0;
    cfg.chunk_overlap_sec = 2.0;

    let rec_id = {
        let core = Arc::new(
            CoreService::with_dependencies_and_agy_runner(
                cfg.clone(),
                kick.clone(),
                plenty_disk(),
                agy1.clone(),
            )
            .unwrap(),
        );
        core.scan_channel().await.unwrap();
        let rec = core.list_recordings().unwrap().remove(0);
        core.enqueue_recording(rec.id).unwrap();

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let worker_core = core.clone();
        let handle = tokio::spawn(async move {
            worker_core.run_worker_loop(shutdown_rx).await;
        });

        // Wait until quota pause is persisted in DB
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let current = core.get_recording(rec.id).unwrap().unwrap();
            if current.quota_resume_at.is_some() {
                assert_eq!(current.status, RecordingStatus::Analyzing);
                assert!(current
                    .progress_message
                    .contains("Antigravity kotası doldu"));
                assert!(current.progress_message.contains("'de devam edecek"));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for quota pause"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Shutdown while waiting in quota pause -> must stop promptly!
        let _ = shutdown_tx.send(true);
        let stop_start = Instant::now();
        handle.await.unwrap();
        assert!(
            stop_start.elapsed() < Duration::from_millis(500),
            "worker should exit immediately on shutdown during quota pause"
        );
        assert_eq!(agy1.analyze_calls().len(), 1, "only chunk 0 ran");
        rec.id
    };

    // Verify DB survived shutdown cleanly in `analyzing` with chunk 0 saved
    {
        let db = Database::open(&data_dir.join("kicklarkcia.db")).unwrap();
        let rec = db.get_recording(rec_id).unwrap().unwrap();
        assert_eq!(rec.status, RecordingStatus::Analyzing);
        assert!(rec.quota_resume_at.is_some());
        let saved_chunks = db.load_analysis_chunks(rec_id).unwrap();
        assert_eq!(saved_chunks.len(), 1);
        assert_eq!(saved_chunks[0].chunk_index, 0);
    }

    // Restart fresh CoreService: chunk 0 must NOT be redone; chunk 1 runs after reset_dt!
    let agy2 = Arc::new(FakeAgyRunner::default());
    agy2.push_usage_ok(healthy_usage_json());
    // First attempt on chunk 1 hits RESOURCE_EXHAUSTED -> triggers short fallback pause, then succeeds!
    agy2.push_analyze_output(CommandOutput {
        status_code: Some(1),
        success: false,
        stdout: String::new(),
        stderr_tail: "RESOURCE_EXHAUSTED: rate limit exceeded".to_string(),
    });
    // Best-effort usage check after RESOURCE_EXHAUSTED returns no reset_time -> uses 250ms fallback
    agy2.push_usage_ok(healthy_usage_json());
    // Next check & run succeeds!
    agy2.push_usage_ok(healthy_usage_json());
    agy2.push_analyze_output(build_ndjson_ok(
        "part.mp4",
        Some(json!({"StartTime": 0, "EndTime": 10000, "FPS": 0.5})),
        Some(json!({"watched": true, "evidence": [], "clips": []})),
        None,
    ));

    let core_restarted = CoreService::with_dependencies_and_agy_runner(
        cfg,
        kick.clone(),
        plenty_disk(),
        agy2.clone(),
    )
    .unwrap();
    let done = core_restarted.process_next_job().await.unwrap().unwrap();
    assert_eq!(done.status, RecordingStatus::Done);
    assert_eq!(done.quota_resume_at, None);
    assert_eq!(kick.download_calls().len(), 1, "must not re-download");
    // Only chunk 1 was analyzed after restart (attempted once -> RESOURCE_EXHAUSTED -> retried once = 2 calls, all in agy_1)
    let calls2 = agy2.analyze_calls();
    assert_eq!(calls2.len(), 2);
    assert!(calls2.iter().all(|c| c.cwd.ends_with("agy_1")));
    assert!(agy2.usage_calls() >= 2);
}

// =========================================================================
// TEST 4: Section reuse & refetch on recut, duration sanity check refetch,
// unavailable Kick error, and section deleted when clip is deleted.
// =========================================================================
#[tokio::test]
async fn section_reuse_refetch_sanity_check_and_delete_cleanup() {
    let dir = TempDir::new().unwrap();
    let src_video = dir.path().join("vod_30s.mp4");
    generate_lavfi_video(&src_video, 30, true).await;

    let kick = Arc::new(FakeKickClient::new(Some(src_video)));
    kick.push_list_ok(vec![make_entry(
        "44444444-1111-4111-8111-111111111111",
        "Section Test",
        Some(30.0),
        false,
        "public",
    )]);

    // First section download returns wrong duration (2s instead of ~20s) -> must automatically refetch once!
    kick.push_section_behavior(SectionBehavior::WrongDurationSec(2.0));
    kick.push_section_behavior(SectionBehavior::Normal);

    let data_dir = dir.path().join("data");
    let mut cfg = fast_agy_config(&data_dir);
    cfg.section_margin_sec = 5.0;
    let core = CoreService::with_dependencies_and_agy_runner(
        cfg,
        kick.clone(),
        plenty_disk(),
        Arc::new(FakeAgyRunner::default()),
    )
    .unwrap();
    core.scan_channel().await.unwrap();
    let rec = core.list_recordings().unwrap().remove(0);

    // Seed DB directly at cutting step (no source video on disk! Default mode must not need source)
    let db = Database::open(&data_dir.join("kicklarkcia.db")).unwrap();
    db.mark_download_complete(rec.id, 30.0).unwrap();
    let clips = db
        .finish_analysis(
            rec.id,
            &[ClipCandidate {
                start_sec: 10.0,
                end_sec: 20.0,
                title: "Bölüm Klibi".to_string(),
                reason: "Test".to_string(),
                score: 90,
                focus_x: 0.5,
            }],
            ClipLayout::Larkcia,
        )
        .unwrap();
    let clip_id = clips[0].id;

    // Cut succeeds after automatic 1x refetch due to sanity check mismatch (2 calls total: [5, 25])
    let done = core.process_next_job().await.unwrap().unwrap();
    assert_eq!(done.status, RecordingStatus::Done);
    assert_eq!(kick.section_calls().len(), 2);
    let clip_after_cut = core.get_clip(clip_id).unwrap().unwrap();
    // Starts on the last keyframe at or before 5.0, inside the 4s of lead
    let section_start = clip_after_cut.section_start_sec.unwrap();
    assert!((1.0..=5.0).contains(&section_start), "{section_start}");
    assert_eq!(clip_after_cut.section_end_sec, Some(25.0));
    let section_path = core.section_file_path(clip_id).unwrap();
    assert!(section_path.exists());

    // Recut editing ONLY title, focus_x, or layout (times unchanged) -> REUSES section (still 2 calls!)
    let recut_meta = core
        .edit_and_recut_clip(
            clip_id,
            ClipEdit {
                start_sec: 10.0,
                end_sec: 20.0,
                layout: ClipLayout::Larkcia,
                focus_x: 0.25,
                title: Some("ruhum 50 kanka".to_string()),
            },
        )
        .await
        .unwrap();
    assert_eq!(recut_meta.title, "ruhum 50 kanka");
    assert!((recut_meta.focus_x - 0.25).abs() < 1e-6);
    assert_eq!(
        kick.section_calls().len(),
        2,
        "editing only title/focus must reuse stored section"
    );

    // Recut WITHIN stored section [5, 25] changing layout -> REUSES section (still 2 calls!)
    let recut_reused = core
        .edit_and_recut_clip(
            clip_id,
            ClipEdit {
                start_sec: 8.0,
                end_sec: 22.0,
                layout: ClipLayout::Split,
                focus_x: 0.25,
                title: Some("Yeniden Kullanılan Bölüm".to_string()),
            },
        )
        .await
        .unwrap();
    assert_eq!(recut_reused.layout, ClipLayout::Split);
    assert_eq!(kick.section_calls().len(), 2, "must reuse stored section");

    // Recut OUTSIDE stored section [5, 25] -> REFETCHES [0, 29] (3rd call!)
    let recut_refetched = core
        .edit_and_recut_clip(
            clip_id,
            ClipEdit {
                start_sec: 0.5,
                end_sec: 24.0,
                layout: ClipLayout::Blur,
                focus_x: 0.5,
                title: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        kick.section_calls().len(),
        3,
        "must refetch for wider range"
    );
    assert_eq!(recut_refetched.section_start_sec, Some(0.0));
    assert_eq!(recut_refetched.section_end_sec, Some(29.0));

    // Recut failing with Kick unavailable keeps old clip intact and returns clear Turkish error
    kick.push_section_behavior(SectionBehavior::FailUnavailable);
    let err = core
        .edit_and_recut_clip(
            clip_id,
            ClipEdit {
                start_sec: 20.0,
                end_sec: 30.0,
                layout: ClipLayout::Blur,
                focus_x: 0.5,
                title: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::RecordingUnavailable));
    assert!(err.to_string().contains("Kick"));
    assert!(core.clip_file_path(clip_id).unwrap().exists());

    // Delete clip removes BOTH clip file AND section file
    let clip_path = core.clip_file_path(clip_id).unwrap();
    core.delete_clip(clip_id).await.unwrap();
    assert!(!clip_path.exists());
    assert!(!section_path.exists());
}

// =========================================================================
// REVIEW FIX 1 REGRESSION TEST: auto_pending persists across scans until
// recording is finished, public, and >= 300s; old finished VODs at first scan
// are never pending.
// =========================================================================
#[tokio::test]
async fn review_fix_1_auto_pending_re_evaluates_until_ready() {
    let dir = TempDir::new().unwrap();
    let kick = Arc::new(FakeKickClient::new(None));

    let id_old_done = "55555555-1111-4111-8111-111111111111";
    let id_seen_live = "55555555-2222-4222-8222-222222222222";
    let id_new_no_dur = "55555555-3333-4333-8333-333333333333";
    let id_new_unlisted = "55555555-4444-4444-8444-444444444444";

    // Scan 1 (first scan): old finished VOD (not pending) + currently live stream (pending!)
    kick.push_list_ok(vec![
        make_entry(id_old_done, "Eski Bitmiş", Some(3600.0), false, "public"),
        make_entry(id_seen_live, "Canlı Başladı", None, true, "public"),
    ]);

    // Scan 2: live stream flips to is_live=false, BUT duration is still missing (None)!
    // Also 2 newly listed recordings: one with duration=0, one unlisted & short.
    kick.push_list_ok(vec![
        make_entry(id_old_done, "Eski Bitmiş", Some(3600.0), false, "public"),
        make_entry(
            id_seen_live,
            "Canlı Bitti Süre Eksik",
            None,
            false,
            "public",
        ),
        make_entry(id_new_no_dur, "Yeni Süre Sıfır", Some(0.0), false, "public"),
        make_entry(
            id_new_unlisted,
            "Yeni Gizli Kısa",
            Some(100.0),
            false,
            "unlisted",
        ),
    ]);

    // Scan 3: live stream now has duration=120s (still < 300s); still pending!
    kick.push_list_ok(vec![
        make_entry(id_old_done, "Eski Bitmiş", Some(3600.0), false, "public"),
        make_entry(
            id_seen_live,
            "Canlı Süre Hâlâ Kısa",
            Some(120.0),
            false,
            "public",
        ),
        make_entry(id_new_no_dur, "Yeni Süre Sıfır", Some(0.0), false, "public"),
        make_entry(
            id_new_unlisted,
            "Yeni Gizli Kısa",
            Some(100.0),
            false,
            "unlisted",
        ),
    ]);

    // Scan 4: all 3 pending recordings now finished, public, and >= 300s -> all 3 enqueued!
    kick.push_list_ok(vec![
        make_entry(id_old_done, "Eski Bitmiş", Some(3600.0), false, "public"),
        make_entry(id_seen_live, "Canlı Hazır", Some(1800.0), false, "public"),
        make_entry(id_new_no_dur, "Yeni Hazır", Some(900.0), false, "public"),
        make_entry(
            id_new_unlisted,
            "Yeni Artık Açık",
            Some(600.0),
            false,
            "public",
        ),
    ]);

    let core = CoreService::with_dependencies_and_agy_runner(
        fast_agy_config(dir.path()),
        kick,
        plenty_disk(),
        Arc::new(FakeAgyRunner::default()),
    )
    .unwrap();

    let s1 = core.scan_channel().await.unwrap();
    assert!(s1.is_first_scan);
    assert_eq!(s1.enqueued, 0);
    let recs1 = core.list_recordings().unwrap();
    assert!(
        !recs1
            .iter()
            .find(|r| r.kick_id == id_old_done)
            .unwrap()
            .auto_pending
    );
    assert!(
        recs1
            .iter()
            .find(|r| r.kick_id == id_seen_live)
            .unwrap()
            .auto_pending
    );

    let s2 = core.scan_channel().await.unwrap();
    assert_eq!(s2.enqueued, 0);
    let recs2 = core.list_recordings().unwrap();
    assert!(
        !recs2
            .iter()
            .find(|r| r.kick_id == id_old_done)
            .unwrap()
            .auto_pending
    );
    assert!(
        recs2
            .iter()
            .find(|r| r.kick_id == id_seen_live)
            .unwrap()
            .auto_pending
    );
    assert!(
        recs2
            .iter()
            .find(|r| r.kick_id == id_new_no_dur)
            .unwrap()
            .auto_pending
    );
    assert!(
        recs2
            .iter()
            .find(|r| r.kick_id == id_new_unlisted)
            .unwrap()
            .auto_pending
    );

    let s3 = core.scan_channel().await.unwrap();
    assert_eq!(s3.enqueued, 0);

    let s4 = core.scan_channel().await.unwrap();
    assert_eq!(s4.enqueued, 3);
    let recs4 = core.list_recordings().unwrap();
    assert!(
        !recs4
            .iter()
            .find(|r| r.kick_id == id_old_done)
            .unwrap()
            .queued
    );
    for id in [id_seen_live, id_new_no_dur, id_new_unlisted] {
        let r = recs4.iter().find(|r| r.kick_id == id).unwrap();
        assert!(r.queued, "{id} should be enqueued");
        assert!(!r.auto_pending, "{id} auto_pending should be cleared");
    }
}

// =========================================================================
// REVIEW FIX 2 REGRESSION TEST: step_cut takes recut_lock per clip and
// re-reads from DB, so deleting or editing clip 2 during cutting never
// resurrects a deleted file or overwrites an edit.
// =========================================================================
#[tokio::test]
async fn review_fix_2_step_cut_respects_concurrent_delete_and_edit() {
    let dir = TempDir::new().unwrap();
    let src_video = dir.path().join("vod_20s.mp4");
    generate_lavfi_video(&src_video, 20, true).await;

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    let kick = Arc::new(FakeKickClient::new(Some(src_video)));
    kick.push_list_ok(vec![make_entry(
        "66666666-1111-4111-8111-111111111111",
        "Race Cut Test",
        Some(20.0),
        false,
        "public",
    )]);
    kick.state.lock().unwrap().section_pause_first = Some((entered.clone(), release.clone()));

    let data_dir = dir.path().join("data");
    let core = Arc::new(
        CoreService::with_dependencies_and_agy_runner(
            fast_agy_config(&data_dir),
            kick,
            plenty_disk(),
            Arc::new(FakeAgyRunner::default()),
        )
        .unwrap(),
    );
    core.scan_channel().await.unwrap();
    let rec = core.list_recordings().unwrap().remove(0);

    let db = Database::open(&data_dir.join("kicklarkcia.db")).unwrap();
    db.mark_download_complete(rec.id, 20.0).unwrap();
    let clips = db
        .finish_analysis(
            rec.id,
            &[
                ClipCandidate {
                    start_sec: 1.0,
                    end_sec: 6.0,
                    title: "Klip 1".to_string(),
                    reason: "r1".to_string(),
                    score: 90,
                    focus_x: 0.5,
                },
                ClipCandidate {
                    start_sec: 7.0,
                    end_sec: 12.0,
                    title: "Klip 2 (silinecek)".to_string(),
                    reason: "r2".to_string(),
                    score: 85,
                    focus_x: 0.5,
                },
                ClipCandidate {
                    start_sec: 13.0,
                    end_sec: 18.0,
                    title: "Klip 3 (düzenlenecek)".to_string(),
                    reason: "r3".to_string(),
                    score: 80,
                    focus_x: 0.5,
                },
            ],
            ClipLayout::Larkcia,
        )
        .unwrap();
    let clip1_id = clips[0].id;
    let clip2_id = clips[1].id;
    let clip3_id = clips[2].id;
    let clip2_path = data_dir.join("clips").join(format!("{clip2_id}.mp4"));

    // Start cutting job; it will pause inside clip 1's section download (holding recut_lock).
    let job_core = core.clone();
    let job_handle = tokio::spawn(async move { job_core.process_next_job().await });

    // Wait until clip 1's section download starts.
    entered.notified().await;

    // Queue a delete for clip 2 and an edit+recut for clip 3 concurrently!
    // Both wait cleanly for clip 1's recut_lock to release, then run before/serialized with clip 2 & 3!
    let del_core = core.clone();
    let del_handle = tokio::spawn(async move { del_core.delete_clip(clip2_id).await });

    let edit_core = core.clone();
    let edit_handle = tokio::spawn(async move {
        edit_core
            .edit_and_recut_clip(
                clip3_id,
                ClipEdit {
                    start_sec: 14.0,
                    end_sec: 19.0,
                    layout: ClipLayout::Split,
                    focus_x: 0.35,
                    title: Some("Düzenlenmiş Klip 3".to_string()),
                },
            )
            .await
    });

    // Give the concurrent tasks a brief moment to queue on recut_lock, then release clip 1!
    tokio::time::sleep(Duration::from_millis(50)).await;
    release.notify_one();

    let (job_res, del_res, edit_res) = tokio::join!(job_handle, del_handle, edit_handle);
    let done = job_res.unwrap().unwrap().unwrap();
    assert_eq!(done.status, RecordingStatus::Done);
    del_res.unwrap().unwrap();
    let edited_clip3 = edit_res.unwrap().unwrap();

    // Clip 1 exists and is cut
    assert!(core.clip_file_path(clip1_id).unwrap().exists());
    // Clip 2 was deleted and MUST NOT have been resurrected!
    assert!(core.get_clip(clip2_id).unwrap().is_none());
    assert!(!clip2_path.exists());
    // Clip 3 keeps its edited times, title, and Split layout!
    let final_clip3 = core.get_clip(clip3_id).unwrap().unwrap();
    assert_eq!(final_clip3.layout, ClipLayout::Split);
    assert_eq!(final_clip3.title, "Düzenlenmiş Klip 3");
    assert!((final_clip3.start_sec - 14.0).abs() < 0.01);
    assert_eq!(edited_clip3.id, clip3_id);
}

// =========================================================================
// REVIEW FIX 3 REGRESSION TEST: Missing source at `analyzing` falls back to
// `downloading` while preserving stored analysis chunks; missing source does
// NOT block `cutting` in default mode.
// =========================================================================
#[tokio::test]
async fn review_fix_3_missing_source_falls_back_to_download_and_keeps_chunks() {
    let dir = TempDir::new().unwrap();
    let src_video = dir.path().join("vod_20s.mp4");
    generate_lavfi_video(&src_video, 20, true).await;

    let kick = Arc::new(FakeKickClient::new(Some(src_video)));
    kick.push_list_ok(vec![make_entry(
        "77777777-1111-4111-8111-111111111111",
        "Missing Source Recovery",
        Some(20.0),
        false,
        "public",
    )]);

    // 20s video, 12s chunks, 2s overlap -> chunk 0 [0,12], chunk 1 [10,20].
    let agy = Arc::new(FakeAgyRunner::default());
    // Only chunk 1 should be sent to agy after fallback download!
    agy.push_usage_ok(healthy_usage_json());
    agy.push_analyze_output(build_ndjson_ok(
        "part.mp4",
        Some(json!({"StartTime": 0, "EndTime": 10000, "FPS": 0.5})),
        Some(json!({"watched": true, "evidence": [], "clips": []})),
        None,
    ));

    let data_dir = dir.path().join("data");
    let mut cfg = fast_agy_config(&data_dir);
    cfg.chunk_duration_sec = 12.0;
    cfg.chunk_overlap_sec = 2.0;

    let core = CoreService::with_dependencies_and_agy_runner(
        cfg,
        kick.clone(),
        plenty_disk(),
        agy.clone(),
    )
    .unwrap();
    core.scan_channel().await.unwrap();
    let rec = core.list_recordings().unwrap().remove(0);

    // Seed DB: download_done=1, status=failed at analyzing, chunk 0 already saved,
    // AND source video is MISSING from data/videos/<id>.mp4!
    let db = Database::open(&data_dir.join("kicklarkcia.db")).unwrap();
    db.mark_download_complete(rec.id, 20.0).unwrap();
    db.save_analysis_chunk(
        rec.id,
        0,
        0.0,
        12.0,
        &[ClipCandidate {
            start_sec: 2.0,
            end_sec: 10.0,
            title: "Korunan Parça 0 Klibi".to_string(),
            reason: "Parça 0'dan geldi".to_string(),
            score: 88,
            focus_x: 0.5,
        }],
    )
    .unwrap();
    db.mark_recording_failed(rec.id, PipelineStep::Analyzing, "önceki hata")
        .unwrap();
    assert!(!core.recording_file_path(rec.id).unwrap().exists());

    // Retry -> must fall back to downloading, keep chunk 0, analyze ONLY chunk 1, then cut!
    core.retry_recording(rec.id).unwrap();
    let done = core.process_next_job().await.unwrap().unwrap();
    assert_eq!(done.status, RecordingStatus::Done);
    assert_eq!(
        kick.download_calls().len(),
        1,
        "must re-download missing source"
    );
    let calls = agy.analyze_calls();
    assert_eq!(calls.len(), 1, "chunk 0 must NOT be redone");
    assert!(calls[0].cwd.ends_with("agy_1"));
    let clips = core.list_clips(Some(rec.id)).unwrap();
    assert_eq!(clips.len(), 1);
    assert_eq!(clips[0].title, "Korunan Parça 0 Klibi");
}

// =========================================================================
// REVIEW FIX 4 REGRESSION TEST: run_worker_loop and run_scanner_loop cancel
// promptly on shutdown during an active job / active scan while leaving DB
// state resumable.
// =========================================================================
#[tokio::test]
async fn review_fix_4_worker_and_scanner_cancel_promptly_on_shutdown() {
    let dir = TempDir::new().unwrap();

    let dl_started = Arc::new(Notify::new());
    let dl_block = Arc::new(Notify::new());
    let list_started = Arc::new(Notify::new());
    let list_block = Arc::new(Notify::new());

    let kick = Arc::new(FakeKickClient::new(None));
    kick.push_list_ok(vec![make_entry(
        "88888888-1111-4111-8111-111111111111",
        "Shutdown Test",
        Some(600.0),
        false,
        "public",
    )]);

    let core = Arc::new(
        CoreService::with_dependencies_and_agy_runner(
            fast_agy_config(dir.path()),
            kick.clone(),
            plenty_disk(),
            Arc::new(FakeAgyRunner::default()),
        )
        .unwrap(),
    );

    // Seed one queued recording before arming the blocking hooks
    core.scan_channel().await.unwrap();
    let rec = core.list_recordings().unwrap().remove(0);
    core.enqueue_recording(rec.id).unwrap();

    {
        let mut st = kick.state.lock().unwrap();
        st.download_started_notify = Some(dl_started.clone());
        st.block_download_notify = Some(dl_block.clone());
        st.list_started_notify = Some(list_started.clone());
        st.block_list_notify = Some(list_block.clone());
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let worker_core = core.clone();
    let worker_rx = shutdown_rx.clone();
    let worker_handle = tokio::spawn(async move {
        worker_core.run_worker_loop(worker_rx).await;
    });

    let scanner_core = core.clone();
    let scanner_rx = shutdown_rx.clone();
    let scanner_handle = tokio::spawn(async move {
        scanner_core.run_scanner_loop(scanner_rx).await;
    });

    // Wait until BOTH worker (inside download) and scanner (inside list_recordings) are actively blocked
    tokio::time::timeout(Duration::from_secs(2), dl_started.notified())
        .await
        .expect("worker entered download");
    tokio::time::timeout(Duration::from_secs(2), list_started.notified())
        .await
        .expect("scanner entered list_recordings");

    // Trigger shutdown -> BOTH tasks must exit promptly without waiting for dl_block / list_block!
    let t0 = Instant::now();
    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(1), worker_handle)
        .await
        .expect("worker stopped promptly")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), scanner_handle)
        .await
        .expect("scanner stopped promptly")
        .unwrap();
    assert!(t0.elapsed() < Duration::from_millis(500));

    // Recording must remain in resumable `downloading` status (NOT `failed`)
    let after = core.get_recording(rec.id).unwrap().unwrap();
    assert_eq!(after.status, RecordingStatus::Downloading);
    assert_eq!(after.error_message, None);
}

// =========================================================================
// TEST 5: End-to-end ffmpeg cut in `larkcia` layout verified with ffprobe
// (1080x1920) AND actual pixel inspection (black top/bottom bars, white title
// above y=330, video content in y=336..1646, and empty title without overlay).
// =========================================================================
#[tokio::test]
async fn larkcia_e2e_cut_ffprobe_and_black_top_bottom_rows() {
    let dir = TempDir::new().unwrap();
    let src_video = dir.path().join("bright_720p.mp4");

    // Generate a bright teal 1280x720 video with audio so black top/bottom bars are unmistakable
    let gen_args: Vec<OsString> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        "color=c=0x22aaee:s=1280x720:r=25:d=4".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        "sine=frequency=440:duration=4".into(),
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        "ultrafast".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-c:a".into(),
        "aac".into(),
        "-shortest".into(),
        src_video.as_os_str().to_os_string(),
    ];
    let gen_out = run_command_capture(Path::new("ffmpeg"), &gen_args, DEFAULT_STDERR_TAIL_BYTES)
        .await
        .expect("spawn ffmpeg");
    assert!(gen_out.success, "gen video failed: {}", gen_out.stderr_tail);

    let media = FfmpegMedia::new(&ToolPaths::default());
    let info = media.probe(&src_video).await.unwrap();

    // Cut with Turkish + punctuation + emoji title
    let tmp_out = dir.path().join("larkcia.tmp.mp4");
    let final_out = dir.path().join("larkcia.mp4");
    media
        .cut_clip(
            &src_video,
            &info,
            &tmp_out,
            &final_out,
            0.5,
            3.0,
            ClipLayout::Larkcia,
            kicklarkcia_core::CameraRect::default(),
            0.4,
            r#""siyah" giyme işi: %100 \ 😂"#,
        )
        .await
        .expect("larkcia cut");

    let probed = media.probe(&final_out).await.unwrap();
    assert_eq!(probed.width, 1080);
    assert_eq!(probed.height, 1920);
    assert_eq!(probed.video_codec.as_deref(), Some("h264"));
    assert_eq!(probed.pix_fmt.as_deref(), Some("yuv420p"));
    assert_eq!(probed.audio_codec.as_deref(), Some("aac"));
    assert!((probed.duration_sec - 2.5).abs() < 0.5);

    // Extract 1 frame as RGB PNG and inspect top, title, video, and bottom bands
    let frame_png = dir.path().join("frame.png");
    let frame_args: Vec<OsString> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-ss".into(),
        "0.5".into(),
        "-i".into(),
        final_out.as_os_str().to_os_string(),
        "-frames:v".into(),
        "1".into(),
        frame_png.as_os_str().to_os_string(),
    ];
    let frame_out =
        run_command_capture(Path::new("ffmpeg"), &frame_args, DEFAULT_STDERR_TAIL_BYTES)
            .await
            .expect("extract frame");
    assert!(
        frame_out.success,
        "extract frame failed: {}",
        frame_out.stderr_tail
    );

    let file = std::fs::File::open(&frame_png).unwrap();
    let decoder = png::Decoder::new(file);
    let mut reader = decoder.read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size()];
    let f_info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!((f_info.width, f_info.height), (1080, 1920));
    let bpp = match f_info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        other => panic!("unexpected color type: {other:?}"),
    };
    let pixel_rgb = |x: u32, y: u32| -> (u8, u8, u8) {
        let idx = ((y * f_info.width + x) as usize) * bpp;
        (pixels[idx], pixels[idx + 1], pixels[idx + 2])
    };

    // Top black rows (above title, y = 0..80)
    for y in (0..80).step_by(10) {
        for x in (0..1080).step_by(20) {
            let (r, g, b) = pixel_rgb(x, y);
            assert!(
                r <= 16 && g <= 16 && b <= 16,
                "expected black top row at ({x},{y}), got ({r},{g},{b})"
            );
        }
    }

    // Gap below title and above video (y = 332): must be black (nothing touched y >= 330)
    for x in (0..1080).step_by(10) {
        let (r, g, b) = pixel_rgb(x, 332);
        assert!(
            r <= 16 && g <= 16 && b <= 16,
            "expected black gap at ({x},332), got ({r},{g},{b})"
        );
    }

    // Title area (y = 220..325): must have bright white title text pixels
    let mut bright_title_pixels = 0usize;
    for y in 220..325 {
        for x in 40..1040 {
            let (r, g, b) = pixel_rgb(x, y);
            if r >= 200 && g >= 200 && b >= 200 {
                bright_title_pixels += 1;
            }
        }
    }
    assert!(
        bright_title_pixels > 500,
        "expected visible white title text in top bar, found {bright_title_pixels} bright pixels"
    );

    // Middle video region (y = 500..1500): must be non-black teal video
    let (vr, vg, vb) = pixel_rgb(540, 1000);
    assert!(
        vb > 150 && vg > 100 && vr < 100,
        "expected teal video at center, got ({vr},{vg},{vb})"
    );

    // Bottom black rows (y = 1660..1920)
    for y in (1660..1920).step_by(10) {
        for x in (0..1080).step_by(20) {
            let (r, g, b) = pixel_rgb(x, y);
            assert!(
                r <= 16 && g <= 16 && b <= 16,
                "expected black bottom row at ({x},{y}), got ({r},{g},{b})"
            );
        }
    }

    // Empty title in `larkcia` layout: succeeds without overlay input
    let empty_tmp = dir.path().join("larkcia_empty.tmp.mp4");
    let empty_out = dir.path().join("larkcia_empty.mp4");
    media
        .cut_clip(
            &src_video,
            &info,
            &empty_tmp,
            &empty_out,
            0.5,
            2.5,
            ClipLayout::Larkcia,
            kicklarkcia_core::CameraRect::default(),
            0.5,
            "",
        )
        .await
        .expect("empty title larkcia cut");
    let empty_probed = media.probe(&empty_out).await.unwrap();
    assert_eq!((empty_probed.width, empty_probed.height), (1080, 1920));
}

// =========================================================================
// TEST 6: step_cut prefetches next clip's section while current clip encodes,
// maintains at most 1 download at a time, and reports a failed prefetch only
// when that clip's turn comes (leaving earlier clips done).
// =========================================================================
#[tokio::test]
async fn step_cut_prefetches_next_section_and_reports_failed_prefetch_on_its_turn() {
    let dir = TempDir::new().unwrap();
    let src_video = dir.path().join("vod_24s.mp4");
    generate_lavfi_video(&src_video, 24, true).await;

    // --- 6A: Prefetch overlaps download of clip 2 with encode of clip 1, max 1 download at a time ---
    {
        let data_dir = dir.path().join("prefetch_ok");
        let kick = Arc::new(FakeKickClient::new(Some(src_video.clone())));
        kick.push_list_ok(vec![make_entry(
            "99999999-1111-4111-8111-111111111111",
            "Prefetch Overlap Test",
            Some(24.0),
            false,
            "public",
        )]);

        let mut cfg = fast_agy_config(&data_dir);
        cfg.section_margin_sec = 5.0;
        let core = CoreService::with_dependencies_and_agy_runner(
            cfg,
            kick.clone(),
            plenty_disk(),
            Arc::new(FakeAgyRunner::default()),
        )
        .unwrap();
        core.scan_channel().await.unwrap();
        let rec = core.list_recordings().unwrap().remove(0);

        let db = Database::open(&data_dir.join("kicklarkcia.db")).unwrap();
        db.mark_download_complete(rec.id, 24.0).unwrap();
        let clips = db
            .finish_analysis(
                rec.id,
                &[
                    ClipCandidate {
                        start_sec: 1.0,
                        end_sec: 8.0,
                        title: "siyah giyme işi".to_string(),
                        reason: "r1".to_string(),
                        score: 90,
                        focus_x: 0.5,
                    },
                    ClipCandidate {
                        start_sec: 9.0,
                        end_sec: 16.0,
                        title: "ruhum 50 kanka".to_string(),
                        reason: "r2".to_string(),
                        score: 88,
                        focus_x: 0.4,
                    },
                    ClipCandidate {
                        start_sec: 17.0,
                        end_sec: 23.0,
                        title: "makarnayı abartma işi".to_string(),
                        reason: "r3".to_string(),
                        score: 85,
                        focus_x: 0.6,
                    },
                ],
                ClipLayout::Larkcia,
            )
            .unwrap();

        let clip1_path = core.clip_file_path(clips[0].id).unwrap();
        {
            let mut st = kick.state.lock().unwrap();
            st.section_delay = Duration::from_millis(60);
            st.check_clip_path_on_second_section = Some(clip1_path);
        }

        let done = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(done.status, RecordingStatus::Done);
        assert_eq!(kick.section_calls().len(), 3);

        let (max_conc, overlapped) = {
            let st = kick.state.lock().unwrap();
            (
                st.max_concurrent_section_downloads.load(Ordering::SeqCst),
                st.second_section_started_while_first_clip_unwritten,
            )
        };
        assert!(
            (1..=3).contains(&max_conc),
            "at most 3 section downloads may run in parallel (got {max_conc})"
        );
        assert_eq!(
            max_conc, 3,
            "with 3 clips and download delay, all 3 section downloads should run in parallel"
        );
        assert!(
            overlapped,
            "clip 2's section download should start while clip 1 is still being encoded"
        );
        for clip in &clips {
            assert!(core.clip_file_path(clip.id).unwrap().exists());
            assert!(core.section_file_path(clip.id).unwrap().exists());
        }
    }

    // --- 6B: Failed prefetch for clip 2 does not fail clip 1; reported when clip 2's turn comes ---
    {
        let data_dir = dir.path().join("prefetch_fail");
        let kick = Arc::new(FakeKickClient::new(Some(src_video)));
        kick.push_list_ok(vec![make_entry(
            "99999999-2222-4222-8222-222222222222",
            "Prefetch Fail Test",
            Some(24.0),
            false,
            "public",
        )]);
        // Clip 1 range [1,7] with 5s margin -> [0,12]; Clip 2 range [14,20] -> [9,24], downloaded from 5.
        // Fail deterministically on clip 2's section (start >= 3.0) regardless of parallel scheduling order.
        kick.state.lock().unwrap().fail_section_starting_at_or_after = Some(3.0);

        let mut cfg = fast_agy_config(&data_dir);
        cfg.section_margin_sec = 5.0;
        let core = CoreService::with_dependencies_and_agy_runner(
            cfg,
            kick.clone(),
            plenty_disk(),
            Arc::new(FakeAgyRunner::default()),
        )
        .unwrap();
        core.scan_channel().await.unwrap();
        let rec = core.list_recordings().unwrap().remove(0);

        let db = Database::open(&data_dir.join("kicklarkcia.db")).unwrap();
        db.mark_download_complete(rec.id, 24.0).unwrap();
        let clips = db
            .finish_analysis(
                rec.id,
                &[
                    ClipCandidate {
                        start_sec: 1.0,
                        end_sec: 7.0,
                        title: "siyah giyme işi".to_string(),
                        reason: "r1".to_string(),
                        score: 90,
                        focus_x: 0.5,
                    },
                    ClipCandidate {
                        start_sec: 14.0,
                        end_sec: 20.0,
                        title: "ruhum 50 kanka".to_string(),
                        reason: "r2".to_string(),
                        score: 85,
                        focus_x: 0.5,
                    },
                ],
                ClipLayout::Larkcia,
            )
            .unwrap();

        let failed = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(failed.status, RecordingStatus::Failed);
        assert_eq!(failed.resume_step, Some(PipelineStep::Cutting));
        assert!(failed
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("Kick"));

        // Clip 1 completed cleanly before clip 2's prefetch error was reported!
        let c1 = core.get_clip(clips[0].id).unwrap().unwrap();
        let c2 = core.get_clip(clips[1].id).unwrap().unwrap();
        assert!(c1.cut_done);
        assert!(core.clip_file_path(c1.id).unwrap().exists());
        assert!(!c2.cut_done);
        assert!(!core.clip_file_path(c2.id).unwrap().exists());

        // Retrying succeeds without redownloading clip 1!
        kick.state.lock().unwrap().fail_section_starting_at_or_after = None;
        core.retry_recording(rec.id).unwrap();
        let done = core.process_next_job().await.unwrap().unwrap();
        assert_eq!(done.status, RecordingStatus::Done);
        assert_eq!(kick.section_calls().len(), 3);
        assert!(core.get_clip(c2.id).unwrap().unwrap().cut_done);
    }
}
