use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::header::{AUTHORIZATION, HOST};
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use kicklarkcia_core::db::Database;
use kicklarkcia_core::process::{run_command_capture, DEFAULT_STDERR_TAIL_BYTES};
use kicklarkcia_core::receiver::{Receiver, ReceiverConfig, SyncReport};
use kicklarkcia_core::{
    ApiKeySource, ClipCandidate, ClipEdit, ClipLayout, CoreConfig, CoreError, CoreService,
    DownloadProgressFn, FfmpegMedia, FixedDiskSpaceChecker, KickClient, LowDiskConfig, Result,
    ScannedEntry, ToolPaths,
};
use kicklarkcia_web::api::ToolsStatus;
use kicklarkcia_web::remote::{build_public_router, RemoteConfig};
use kicklarkcia_web::{build_router, AppState};
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

async fn ffmpeg(args: &[&str], dest: &Path) {
    let mut all: Vec<OsString> = ["-y", "-loglevel", "error"].map(OsString::from).to_vec();
    all.extend(args.iter().map(OsString::from));
    all.push(dest.into());
    let out = run_command_capture(Path::new("ffmpeg"), &all, DEFAULT_STDERR_TAIL_BYTES)
        .await
        .unwrap();
    assert!(out.success, "{}", out.stderr_tail);
}

struct FakeKick {
    source: PathBuf,
    downloads: AtomicUsize,
    gone: AtomicBool,
    broken: AtomicBool,
}

#[async_trait]
impl KickClient for FakeKick {
    async fn list_recordings(&self, _channel: &str) -> Result<Vec<ScannedEntry>> {
        Ok(Vec::new())
    }

    async fn download_recording(
        &self,
        _channel: &str,
        _kick_id: &str,
        _dest: &Path,
        _full_hd: bool,
        _on_progress: DownloadProgressFn,
    ) -> Result<()> {
        unreachable!()
    }

    async fn download_piece(
        &self,
        _channel: &str,
        _kick_id: &str,
        _start: f64,
        _end: f64,
        _dest: &Path,
    ) -> Result<()> {
        unreachable!()
    }

    async fn download_section(
        &self,
        _channel: &str,
        _kick_id: &str,
        start: f64,
        end: f64,
        dest: &Path,
    ) -> Result<()> {
        if self.gone.load(Ordering::SeqCst) {
            return Err(CoreError::RecordingUnavailable);
        }
        if self.broken.load(Ordering::SeqCst) {
            return Err(CoreError::Internal("bağlantı koptu".to_string()));
        }
        self.downloads.fetch_add(1, Ordering::SeqCst);
        let (start, len) = (start.to_string(), (end - start).to_string());
        let source = self.source.to_string_lossy().into_owned();
        ffmpeg(
            &["-ss", &start, "-i", &source, "-t", &len, "-c", "copy"],
            dest,
        )
        .await;
        Ok(())
    }
}

struct Setup {
    dir: TempDir,
    kick: Arc<FakeKick>,
    state: AppState,
    url: String,
    token: String,
}

async fn body(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// A server with two found clips of the same title, listening on a real port.
async fn setup() -> Setup {
    let dir = TempDir::new().unwrap();
    let source = dir.path().join("yayin.mp4");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25:duration=60",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "25",
            "-pix_fmt",
            "yuv420p",
        ],
        &source,
    )
    .await;
    let kick = Arc::new(FakeKick {
        source,
        downloads: AtomicUsize::new(0),
        gone: AtomicBool::new(false),
        broken: AtomicBool::new(false),
    });
    let mut config = CoreConfig::new(dir.path().join("sunucu"));
    config.low_disk = Some(LowDiskConfig::from_mb(500).unwrap());
    let disk = Arc::new(FixedDiskSpaceChecker { available: 1 << 40 });
    let core = Arc::new(CoreService::with_dependencies(config, kick.clone(), disk).unwrap());

    let db = Database::open(&core.data_dir().join("kicklarkcia.db")).unwrap();
    db.apply_scan(
        "larkcia",
        &[ScannedEntry {
            kick_id: "123e4567-e89b-12d3-a456-426614174000".to_string(),
            title: "../../Akşam yayını: \"son\"".to_string(),
            duration_sec: Some(60.0),
            published_at: Some(1_760_000_000),
            availability: "public".to_string(),
            is_live: false,
        }],
    )
    .unwrap();
    let id = db.list_recordings().unwrap()[0].id;
    let moment = |start: f64| ClipCandidate {
        start_sec: start,
        end_sec: start + 6.0,
        title: "Güzel an".to_string(),
        reason: String::new(),
        score: 80,
        focus_x: 0.5,
    };
    db.finish_analysis(id, &[moment(10.0), moment(30.0)], ClipLayout::Wide)
        .unwrap();
    db.mark_recording_done(id, "Tamamlandı").unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = AppState::new(
        core,
        port,
        ApiKeySource::Missing,
        ToolsStatus::all_present(),
    );
    let router = build_router(state.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let token = new_token(&state).await;
    Setup {
        dir,
        kick,
        state,
        url: format!("http://127.0.0.1:{port}"),
        token,
    }
}

async fn new_token(state: &AppState) -> String {
    let origin = format!("127.0.0.1:{}", state.port);
    let req = Request::post("/api/receiver/token")
        .header(HOST, &origin)
        .header("origin", format!("http://{origin}"))
        .body(Body::empty())
        .unwrap();
    let reply = body(build_router(state.clone()).oneshot(req).await.unwrap()).await;
    reply["token"].as_str().unwrap().to_string()
}

impl Setup {
    fn receiver(&self, padded: bool) -> Arc<Receiver> {
        let folder = self.dir.path().join("Klipler");
        let config = ReceiverConfig::new(&self.url, &self.token, folder, padded).unwrap();
        let data = self.dir.path().join("pc");
        config.save(&data).unwrap();
        assert!(ReceiverConfig::load(&data).unwrap().unwrap() == config);
        Arc::new(
            Receiver::new(
                config,
                &data,
                self.kick.clone(),
                Arc::new(FixedDiskSpaceChecker { available: 1 << 40 }),
                FfmpegMedia::new(&ToolPaths::default()),
            )
            .unwrap(),
        )
    }

    /// File names in the folder of the recording; there must be no other folder.
    fn saved(&self) -> Vec<String> {
        let mut dirs: Vec<_> = std::fs::read_dir(self.dir.path().join("Klipler"))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(dirs.len(), 1, "{dirs:?}");
        let dir = dirs.remove(0);
        assert_eq!(dir.file_name(), "2025-10-09 aksam-yayini-son");
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir
            .path()
            .join("Klipler/2025-10-09 aksam-yayini-son")
            .join(name)
    }

    async fn trim(&self, clip_id: i64, by: f64) {
        let clip = self.state.core.get_clip(clip_id).unwrap().unwrap();
        let edit = ClipEdit {
            start_sec: clip.start_sec + by,
            end_sec: clip.end_sec,
            layout: clip.layout,
            focus_x: clip.focus_x,
            title: None,
        };
        self.state
            .core
            .edit_and_recut_clip(clip_id, edit)
            .await
            .unwrap();
    }
}

const ONE: &str = "larkcia-2025-10-09-guzel-an.mp4";
const TWO: &str = "larkcia-2025-10-09-guzel-an-2.mp4";
const THREE: &str = "larkcia-2025-10-09-guzel-an-3.mp4";

fn saved(n: usize) -> SyncReport {
    SyncReport {
        saved: n,
        ..SyncReport::default()
    }
}

#[tokio::test]
async fn clips_arrive_once_and_trims_arrive_too() {
    let s = setup().await;
    let receiver = s.receiver(false);
    assert_eq!(receiver.sync_once().await.unwrap(), saved(2));
    assert_eq!(s.saved(), [TWO, ONE]);
    assert_eq!(receiver.sync_once().await.unwrap(), saved(0));
    // A restarted program remembers what it has, also when the person moved a file away.
    std::fs::remove_file(s.path(ONE)).unwrap();
    let receiver = s.receiver(false);
    assert_eq!(receiver.sync_once().await.unwrap(), saved(0));
    assert_eq!(s.kick.downloads.load(Ordering::SeqCst), 2);

    // Trim both: untouched files are replaced, the length is the new one.
    for clip in s.state.core.list_clips(None).unwrap() {
        s.trim(clip.id, 2.0).await;
    }
    assert_eq!(receiver.sync_once().await.unwrap(), saved(2));
    let names = s.saved();
    assert_eq!(names.len(), 2, "{names:?}");
    let media = FfmpegMedia::new(&ToolPaths::default());
    for name in names {
        let info = media.probe(&s.path(&name)).await.unwrap();
        assert!((info.duration_sec - 4.0).abs() < 0.2, "{info:?}");
    }
}

#[tokio::test]
async fn a_file_the_person_edited_is_never_replaced() {
    let s = setup().await;
    let receiver = s.receiver(false);
    receiver.sync_once().await.unwrap();
    for name in [ONE, TWO] {
        std::fs::write(s.path(name), "benim montajım").unwrap();
    }
    let first = s.state.core.list_clips(None).unwrap()[0].id;
    s.trim(first, 1.0).await;
    assert_eq!(receiver.sync_once().await.unwrap(), saved(1));
    assert_eq!(s.saved(), [TWO, THREE, ONE]);
    for name in [ONE, TWO] {
        assert_eq!(
            std::fs::read_to_string(s.path(name)).unwrap(),
            "benim montajım"
        );
    }
}

#[tokio::test]
async fn a_padded_copy_comes_along_if_wanted() {
    let s = setup().await;
    let clip = s.state.core.list_clips(None).unwrap()[0].id;
    s.state.core.delete_clip(clip).await.unwrap();
    assert_eq!(s.receiver(true).sync_once().await.unwrap(), saved(1));
    let padded = "larkcia-2025-10-09-guzel-an-payli.mp4";
    assert_eq!(s.saved(), [padded, ONE]);
    let media = FfmpegMedia::new(&ToolPaths::default());
    let long = media.probe(&s.path(padded)).await.unwrap().duration_sec;
    let short = media.probe(&s.path(ONE)).await.unwrap().duration_sec;
    assert!(long > short + 20.0, "{long} {short}");
}

#[tokio::test]
async fn failures_wait_and_missing_recordings_are_given_up() {
    let s = setup().await;
    let receiver = s.receiver(false);
    s.kick.broken.store(true, Ordering::SeqCst);
    let report = receiver.sync_once().await.unwrap();
    assert_eq!((report.saved, report.failed), (0, 2));
    let report = receiver.sync_once().await.unwrap();
    assert_eq!((report.failed, report.waiting), (0, 2));

    let s = setup().await;
    let receiver = s.receiver(false);
    s.kick.gone.store(true, Ordering::SeqCst);
    assert_eq!(receiver.sync_once().await.unwrap().gone, 2);
    assert_eq!(receiver.sync_once().await.unwrap(), saved(0));
}

#[tokio::test]
async fn the_token_opens_the_list_and_nothing_else() {
    let s = setup().await;
    let config = RemoteConfig::new("https://ornek.com/larkcia", 4952).unwrap();
    let public = build_public_router(s.state.clone(), config);
    let ask = |path: &str, token: Option<&str>| {
        let mut req = Request::get(format!("/larkcia{path}")).header(HOST, "ornek.com");
        if let Some(token) = token {
            req = req.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        public.clone().oneshot(req.body(Body::empty()).unwrap())
    };
    let list = "/api/receiver/clips";
    let reply = ask(list, Some(&s.token)).await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(body(reply).await["clips"].as_array().unwrap().len(), 2);
    for (path, token) in [
        (list, None),
        (list, Some("0".repeat(64).as_str())),
        ("/api/receiver", Some(s.token.as_str())),
        ("/api/clips", Some(s.token.as_str())),
        ("/api/clips/1/download", Some(s.token.as_str())),
        ("/api/settings", Some(s.token.as_str())),
    ] {
        let status = ask(path, token).await.unwrap().status();
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }

    // Only a hash is stored, and a new token ends the old one.
    let stored = s.state.core.data_dir().join("alici-anahtar.json");
    assert!(!std::fs::read_to_string(&stored).unwrap().contains(&s.token));
    let receiver = s.receiver(false);
    new_token(&s.state).await;
    let err = receiver.sync_once().await.unwrap_err().to_string();
    assert!(err.contains("anahtarı kabul etmedi"), "{err}");
    assert_eq!(s.kick.downloads.load(Ordering::SeqCst), 0);
}

#[test]
fn the_receiver_refuses_unsafe_settings() {
    let folder = std::env::temp_dir();
    let token = "a".repeat(64);
    for url in [
        "http://ornek.com",
        "http://127.0.0.1.ornek.com:80",
        "ornek.com",
    ] {
        assert!(
            ReceiverConfig::new(url, &token, folder.clone(), false).is_err(),
            "{url}"
        );
    }
    assert!(ReceiverConfig::new("https://ornek.com/a/", "kısa", folder, false).is_err());
    assert!(ReceiverConfig::new("https://ornek.com", &token, "klipler".into(), false).is_err());
}
