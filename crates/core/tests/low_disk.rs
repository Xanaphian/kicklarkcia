use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use kicklarkcia_core::process::{run_command_capture, DEFAULT_STDERR_TAIL_BYTES};
use kicklarkcia_core::{
    AgyAnalyzer, AgyConfig, AgyRunner, AnalysisChunkInput, Analyzer, ChunkAnalysisOutcome,
    ClipCandidate, ClipEdit, ClipLayout, CommandOutput, CoreConfig, CoreError, CoreService,
    DownloadProgressFn, FfmpegMedia, FixedDiskSpaceChecker, KickClient, LowDiskConfig,
    RecordingStatus, Result, ScannedEntry, ToolPaths,
};
use tempfile::TempDir;

const KICK_ID: &str = "123e4567-e89b-12d3-a456-426614174000";
const MB: u64 = 1024 * 1024;

async fn ffmpeg(args: &[&str], dest: &Path) {
    let mut all: Vec<OsString> = ["-y", "-loglevel", "error"].map(OsString::from).to_vec();
    all.extend(args.iter().map(OsString::from));
    all.push(dest.into());
    let out = run_command_capture(Path::new("ffmpeg"), &all, DEFAULT_STDERR_TAIL_BYTES)
        .await
        .unwrap();
    assert!(out.success, "{}", out.stderr_tail);
}

async fn make_source(dest: &Path) {
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25:duration=50",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=50",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "25",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        dest,
    )
    .await;
}

/// Kick with one recording; notes every download and what lay in the work folder at that time.
struct FakeKick {
    source: PathBuf,
    work: PathBuf,
    pieces: Mutex<Vec<(f64, f64)>>,
    most_pieces_on_disk: Mutex<usize>,
    sections: Mutex<Vec<(f64, f64)>>,
}

impl FakeKick {
    async fn slice(&self, start: f64, end: f64, dest: &Path) {
        let (start, len) = (start.to_string(), (end - start).to_string());
        let source = self.source.to_string_lossy().into_owned();
        ffmpeg(
            &["-ss", &start, "-i", &source, "-t", &len, "-c", "copy"],
            dest,
        )
        .await;
    }
}

fn pieces_in(work: &Path) -> usize {
    let Ok(dirs) = std::fs::read_dir(work) else {
        return 0;
    };
    dirs.flatten()
        .flat_map(|d| std::fs::read_dir(d.path()).unwrap().flatten())
        .filter(|f| f.file_name().to_string_lossy().starts_with("parca_"))
        .count()
}

#[async_trait]
impl KickClient for FakeKick {
    async fn list_recordings(&self, _channel: &str) -> Result<Vec<ScannedEntry>> {
        Ok(vec![ScannedEntry {
            kick_id: KICK_ID.to_string(),
            title: "Deneme yayını".to_string(),
            duration_sec: Some(50.0),
            published_at: Some(1_760_000_000),
            availability: "public".to_string(),
            is_live: false,
        }])
    }

    async fn download_recording(
        &self,
        _channel: &str,
        _kick_id: &str,
        _dest: &Path,
        _full_hd: bool,
        _on_progress: DownloadProgressFn,
    ) -> Result<()> {
        panic!("the whole recording must never be downloaded");
    }

    async fn download_section(
        &self,
        _channel: &str,
        _kick_id: &str,
        start: f64,
        end: f64,
        dest: &Path,
    ) -> Result<()> {
        self.sections.lock().unwrap().push((start, end));
        self.slice(start, end, dest).await;
        Ok(())
    }

    async fn download_piece(
        &self,
        _channel: &str,
        _kick_id: &str,
        start: f64,
        end: f64,
        dest: &Path,
    ) -> Result<()> {
        self.pieces.lock().unwrap().push((start, end));
        self.slice(start, end, dest).await;
        let now = pieces_in(&self.work);
        let mut most = self.most_pieces_on_disk.lock().unwrap();
        *most = now.max(*most);
        Ok(())
    }
}

/// Finds one 6 second moment in every piece; fails on the piece named in `fail_on`.
#[derive(Default)]
struct FakeAnalyzer {
    fail_on: Mutex<Option<u32>>,
}

#[async_trait]
impl Analyzer for FakeAnalyzer {
    async fn analyze_chunk(&self, input: AnalysisChunkInput<'_>) -> Result<ChunkAnalysisOutcome> {
        assert!(input.part_file.exists());
        assert_eq!(input.video_duration_sec, 50.0);
        if *self.fail_on.lock().unwrap() == Some(input.chunk.index) {
            return Err(CoreError::Agy("deneme hatası".to_string()));
        }
        Ok(ChunkAnalysisOutcome::Candidates(vec![ClipCandidate {
            start_sec: input.chunk.start_sec + 5.0,
            end_sec: input.chunk.start_sec + 11.0,
            title: format!("Klip {}", input.chunk.index),
            reason: String::new(),
            score: 80,
            focus_x: 0.5,
        }]))
    }
}

struct Setup {
    dir: TempDir,
    kick: Arc<FakeKick>,
    analyzer: Arc<FakeAnalyzer>,
    core: CoreService,
    recording_id: i64,
}

impl Setup {
    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn files(&self, sub: &str) -> Vec<String> {
        let Ok(dir) = std::fs::read_dir(self.data().join(sub)) else {
            return Vec::new();
        };
        let mut names: Vec<_> = dir
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

async fn setup(free_mb: u64) -> Setup {
    let dir = TempDir::new().unwrap();
    let source = dir.path().join("yayin.mp4");
    make_source(&source).await;
    let data = dir.path().join("data");
    let mut config = CoreConfig::new(&data);
    config.chunk_duration_sec = 20.0;
    config.chunk_overlap_sec = 4.0;
    config.low_disk = Some(LowDiskConfig::from_mb(500).unwrap());
    let kick = Arc::new(FakeKick {
        source,
        work: data.join("work"),
        pieces: Mutex::default(),
        most_pieces_on_disk: Mutex::default(),
        sections: Mutex::default(),
    });
    let analyzer = Arc::new(FakeAnalyzer::default());
    let core = CoreService::with_analyzers(
        config,
        kick.clone(),
        Arc::new(FixedDiskSpaceChecker {
            available: free_mb * MB,
        }),
        analyzer.clone(),
        analyzer.clone(),
    )
    .unwrap();
    core.scan_channel().await.unwrap();
    let recording_id = core.list_recordings().unwrap()[0].id;
    core.enqueue_recording(recording_id).unwrap();
    Setup {
        dir,
        kick,
        analyzer,
        core,
        recording_id,
    }
}

#[tokio::test]
async fn a_recording_is_watched_piece_by_piece_and_nothing_big_stays() {
    let s = setup(100_000).await;
    let done = s.core.process_next_job().await.unwrap().unwrap();
    assert_eq!(done.status, RecordingStatus::Done, "{done:?}");

    let pieces = s.kick.pieces.lock().unwrap().clone();
    assert!(pieces.len() >= 3, "{pieces:?}");
    assert_eq!(*s.kick.most_pieces_on_disk.lock().unwrap(), 1);
    assert!(s.kick.sections.lock().unwrap().is_empty());
    for folder in ["work", "videos", "clips", "sections", "cache/clips"] {
        assert_eq!(s.files(folder), Vec::<String>::new(), "{folder}");
    }

    let clips = s.core.list_clips(Some(s.recording_id)).unwrap();
    assert_eq!(clips.len(), pieces.len());
    let pictures: Vec<_> = clips.iter().map(|c| format!("{}.jpg", c.id)).collect();
    assert_eq!(s.files("thumbs"), pictures);
}

#[tokio::test]
async fn after_a_failure_only_the_missing_pieces_are_fetched() {
    let s = setup(100_000).await;
    *s.analyzer.fail_on.lock().unwrap() = Some(1);
    let failed = s.core.process_next_job().await.unwrap().unwrap();
    assert_eq!(failed.status, RecordingStatus::Failed);
    assert_eq!(s.files("work"), Vec::<String>::new());

    *s.analyzer.fail_on.lock().unwrap() = None;
    s.kick.pieces.lock().unwrap().clear();
    s.core.retry_recording(s.recording_id).unwrap();
    let done = s.core.process_next_job().await.unwrap().unwrap();
    assert_eq!(done.status, RecordingStatus::Done, "{done:?}");
    let again = s.kick.pieces.lock().unwrap().clone();
    assert!(again.iter().all(|(start, _)| *start > 1.0), "{again:?}");
    let clips = s.core.list_clips(None).unwrap();
    assert_eq!(s.files("thumbs").len(), clips.len());
}

#[tokio::test]
async fn nothing_is_downloaded_without_enough_free_space() {
    let s = setup(210).await;
    let failed = s.core.process_next_job().await.unwrap().unwrap();
    assert_eq!(failed.status, RecordingStatus::Failed);
    let message = failed.error_message.unwrap();
    assert!(message.contains("boş disk alanı"), "{message}");
    assert!(s.kick.pieces.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_clip_is_made_when_asked_for_and_follows_edits() {
    let s = setup(100_000).await;
    s.core.process_next_job().await.unwrap();
    let clip = s.core.list_clips(None).unwrap()[0].clone();
    assert_eq!(clip.revision, 0);

    let file = s.core.ensure_clip_file(clip.id).await.unwrap();
    assert!(file.starts_with(s.data().join("cache")));
    let media = FfmpegMedia::new(&ToolPaths::default());
    let info = media.probe(&file).await.unwrap();
    assert!((6.0..8.5).contains(&info.duration_sec), "{info:?}");
    assert_eq!(s.kick.sections.lock().unwrap().len(), 1);
    // The second request uses the stored file.
    s.core.ensure_clip_file(clip.id).await.unwrap();
    assert_eq!(s.kick.sections.lock().unwrap().len(), 1);

    let edit = ClipEdit {
        start_sec: clip.start_sec + 1.0,
        end_sec: clip.end_sec - 2.0,
        layout: ClipLayout::Wide,
        focus_x: 0.5,
        title: None,
    };
    let edited = s.core.edit_and_recut_clip(clip.id, edit).await.unwrap();
    assert_eq!(edited.revision, 1);
    assert!(!file.exists(), "the old version must not be offered");
    s.core.ensure_clip_file(clip.id).await.unwrap();
    let info = media.probe(&file).await.unwrap();
    assert!((info.duration_sec - 3.0).abs() < 0.2, "{info:?}");

    // A range outside the stored section must come from Kick, not from that section.
    s.core
        .prepare_clip_source(clip.id, None, None)
        .await
        .unwrap();
    let section = s.data().join(format!("cache/sections/{}.mp4", clip.id));
    let from = s.core.get_clip(clip.id).unwrap().unwrap().section_start_sec;
    assert!(section.exists() && from.unwrap() > 2.0, "{from:?}");
    let edit = ClipEdit {
        start_sec: 1.0,
        end_sec: 6.5,
        layout: ClipLayout::Wide,
        focus_x: 0.5,
        title: None,
    };
    s.core.edit_and_recut_clip(clip.id, edit).await.unwrap();
    assert!(!section.exists());
    s.core.ensure_clip_file(clip.id).await.unwrap();
    let info = media.probe(&file).await.unwrap();
    assert!((info.duration_sec - 5.5).abs() < 0.2, "{info:?}");
    assert_eq!(s.files("work"), vec![s.recording_id.to_string()]);
    assert_eq!(
        s.files(&format!("work/{}", s.recording_id)),
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn old_cache_files_make_room_but_files_in_use_stay() {
    let s = setup(100_000).await;
    s.core.process_next_job().await.unwrap();
    let clip = s.core.list_clips(None).unwrap()[0].clone();
    let cache = s.data().join("cache").join("clips");
    std::fs::create_dir_all(&cache).unwrap();
    let put = |name: &str, minutes: u64| {
        let path = cache.join(name);
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(245 * MB).unwrap();
        let time = SystemTime::now() - Duration::from_secs(minutes * 60);
        file.set_modified(time).unwrap();
        path
    };

    // 490 of 500 MB used, but one file is ten minutes old and may go.
    let (old, fresh) = (put("901.mp4", 10), put("902.mp4", 0));
    s.core.ensure_clip_file(clip.id).await.unwrap();
    assert!(!old.exists() && fresh.exists());

    let second = put("903.mp4", 0);
    let other = s.core.list_clips(None).unwrap()[1].id;
    let err = s.core.ensure_clip_file(other).await.unwrap_err();
    assert!(
        matches!(err, CoreError::InsufficientDiskSpace { .. }),
        "{err}"
    );
    assert!(fresh.exists() && second.exists());
}

#[derive(Default)]
struct RecordingRunner {
    commands: Mutex<Vec<Vec<String>>>,
}

const RUN_ID: &str = "f47b17a9-a471-4307-b8fb-fc0409d3a115";

#[async_trait]
impl AgyRunner for RecordingRunner {
    async fn run_analyze(
        &self,
        _program: &Path,
        _args: &[OsString],
        _cwd: &Path,
        _timeout: Duration,
    ) -> Result<CommandOutput> {
        Ok(CommandOutput {
            status_code: Some(1),
            success: false,
            stdout: format!(r#"{{"event":"init","conversation_id":"{RUN_ID}","init":{{}}}}"#),
            stderr_tail: "deneme".to_string(),
        })
    }

    async fn run_usage(
        &self,
        _program: &Path,
        args: &[OsString],
        _timeout: Duration,
    ) -> Result<CommandOutput> {
        let args = args.iter().map(|a| a.to_string_lossy().into_owned());
        self.commands.lock().unwrap().push(args.collect());
        Ok(CommandOutput {
            status_code: Some(0),
            success: true,
            stdout: "{}".to_string(),
            stderr_tail: String::new(),
        })
    }
}

#[tokio::test]
async fn agy_deletes_its_copy_of_our_run_and_only_that_one() {
    for delete_runs in [true, false] {
        let dir = TempDir::new().unwrap();
        let runner = Arc::new(RecordingRunner::default());
        let config = AgyConfig {
            delete_runs,
            min_interval: Duration::ZERO,
            ..AgyConfig::default()
        };
        let analyzer = AgyAnalyzer::new(config, runner.clone());
        let part = dir.path().join("part.mp4");
        let result = analyzer
            .analyze_chunk(AnalysisChunkInput {
                recording_id: 1,
                part_file: &part,
                work_dir: dir.path(),
                schema_dir: dir.path(),
                chunk: kicklarkcia_core::plan_chunks(600.0)[0],
                part_duration_sec: 600.0,
                video_duration_sec: 600.0,
                settings: &Default::default(),
            })
            .await;
        assert!(result.is_err());
        let cleans: Vec<_> = runner.commands.lock().unwrap().clone();
        let cleans: Vec<_> = cleans.iter().filter(|c| c[0] == "conversations").collect();
        if delete_runs {
            assert_eq!(cleans, [&["conversations", "clean", "--yes", RUN_ID]]);
        } else {
            assert!(cleans.is_empty());
        }
    }
}
