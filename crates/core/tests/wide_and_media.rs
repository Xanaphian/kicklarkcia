use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use kicklarkcia_core::db::Database;
use kicklarkcia_core::process::{run_command_capture, DEFAULT_STDERR_TAIL_BYTES};
use kicklarkcia_core::{
    compute_padded_section_range, ApiKeySource, ClipCandidate, ClipEdit, ClipLayout, CoreConfig,
    CoreService, DiskSpaceChecker, DownloadProgressFn, FfmpegMedia, FixedDiskSpaceChecker,
    KickClient, RecordingStatus, Result, ScannedEntry, ToolPaths, FILMSTRIP_FRAMES,
    FILMSTRIP_TILE_HEIGHT, FILMSTRIP_TILE_WIDTH, THUMB_WIDTH,
};
use tempfile::TempDir;

async fn generate_gop_video(
    dest: &Path,
    duration_sec: u32,
    fps: u32,
    gop_sec: u32,
    width: u32,
    height: u32,
    codec: &str,
) {
    let gop_frames = (fps * gop_sec).max(1);
    let mut args: Vec<OsString> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("testsrc2=size={width}x{height}:rate={fps}:duration={duration_sec}").into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("sine=frequency=440:duration={duration_sec}").into(),
        "-c:v".into(),
        codec.into(),
    ];

    if codec == "libx264" {
        args.extend([
            OsString::from("-preset"),
            OsString::from("ultrafast"),
            OsString::from("-g"),
            OsString::from(gop_frames.to_string()),
            OsString::from("-keyint_min"),
            OsString::from(gop_frames.to_string()),
            OsString::from("-sc_threshold"),
            OsString::from("0"),
            OsString::from("-pix_fmt"),
            OsString::from("yuv420p"),
        ]);
    } else {
        args.extend([OsString::from("-g"), OsString::from(gop_frames.to_string())]);
    }

    args.extend([
        OsString::from("-c:a"),
        OsString::from("aac"),
        OsString::from("-b:a"),
        OsString::from("64k"),
        OsString::from("-shortest"),
        dest.as_os_str().to_os_string(),
    ]);

    let out = run_command_capture(Path::new("ffmpeg"), &args, DEFAULT_STDERR_TAIL_BYTES)
        .await
        .expect("spawn ffmpeg");
    assert!(
        out.success,
        "ffmpeg fixture generation failed: {}",
        out.stderr_tail
    );
}

#[derive(Default)]
struct CountingKickState {
    source_video: Option<PathBuf>,
    section_calls: Vec<(f64, f64)>,
    section_delay: Duration,
    active_downloads: Arc<AtomicUsize>,
    max_concurrent: Arc<AtomicUsize>,
    use_stream_copy_slice: bool,
}

#[derive(Clone, Default)]
struct CountingKickClient {
    state: Arc<Mutex<CountingKickState>>,
}

impl CountingKickClient {
    fn new(source_video: PathBuf) -> Self {
        Self {
            state: Arc::new(Mutex::new(CountingKickState {
                source_video: Some(source_video),
                use_stream_copy_slice: false,
                ..Default::default()
            })),
        }
    }

    fn section_calls(&self) -> Vec<(f64, f64)> {
        self.state.lock().unwrap().section_calls.clone()
    }

    fn max_concurrent(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .max_concurrent
            .load(Ordering::SeqCst)
    }
}

#[async_trait]
impl KickClient for CountingKickClient {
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
        Ok(vec![])
    }

    async fn download_recording(
        &self,
        _channel: &str,
        _kick_id: &str,
        dest_tmp_path: &Path,
        _full_hd: bool,
        mut on_progress: DownloadProgressFn,
    ) -> Result<()> {
        let src = self.state.lock().unwrap().source_video.clone().unwrap();
        if let Some(parent) = dest_tmp_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        on_progress(100.0);
        tokio::fs::copy(&src, dest_tmp_path).await?;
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
        let (src, delay, active, max_conc, copy_slice) = {
            let mut st = self.state.lock().unwrap();
            st.section_calls.push((start_sec, end_sec));
            (
                st.source_video.clone().unwrap(),
                st.section_delay,
                st.active_downloads.clone(),
                st.max_concurrent.clone(),
                st.use_stream_copy_slice,
            )
        };

        struct Guard(Arc<AtomicUsize>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
        let _guard = Guard(active);
        max_conc.fetch_max(now, Ordering::SeqCst);

        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }

        if let Some(parent) = dest_tmp_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let dur = (end_sec - start_sec).max(0.5);
        let mut args: Vec<OsString> = vec![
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
        ];
        if copy_slice {
            args.extend([OsString::from("-c"), OsString::from("copy")]);
        } else {
            args.extend([
                OsString::from("-c:v"),
                OsString::from("libx264"),
                OsString::from("-preset"),
                OsString::from("ultrafast"),
                OsString::from("-g"),
                OsString::from("50"),
                OsString::from("-keyint_min"),
                OsString::from("50"),
                OsString::from("-sc_threshold"),
                OsString::from("0"),
                OsString::from("-pix_fmt"),
                OsString::from("yuv420p"),
                OsString::from("-c:a"),
                OsString::from("aac"),
            ]);
        }
        args.push(dest_tmp_path.as_os_str().to_os_string());

        let out =
            run_command_capture(Path::new("ffmpeg"), &args, DEFAULT_STDERR_TAIL_BYTES).await?;
        assert!(out.success, "fake section failed: {}", out.stderr_tail);
        Ok(())
    }
}

fn plenty_disk() -> Arc<dyn DiskSpaceChecker> {
    Arc::new(FixedDiskSpaceChecker {
        available: 500 * 1024 * 1024 * 1024,
    })
}

fn seed_recording_and_clips(
    data_dir: &Path,
    kick_id: &str,
    duration_sec: f64,
    candidates: &[ClipCandidate],
    layout: ClipLayout,
) -> (i64, Vec<kicklarkcia_core::Clip>) {
    let db = Database::open(&data_dir.join("kicklarkcia.db")).unwrap();
    db.apply_scan(
        "larkcia",
        &[ScannedEntry {
            kick_id: kick_id.to_string(),
            title: "Test Yayını".to_string(),
            duration_sec: Some(duration_sec),
            published_at: Some(1_760_000_000),
            availability: "public".to_string(),
            is_live: false,
        }],
    )
    .unwrap();
    let rec_id = db.list_recordings().unwrap()[0].id;
    db.mark_download_complete(rec_id, duration_sec).unwrap();
    let clips = db.finish_analysis(rec_id, candidates, layout).unwrap();
    (rec_id, clips)
}

async fn probe_image_dimensions(path: &Path) -> (u32, u32) {
    let media = FfmpegMedia::new(&ToolPaths::default());
    // ffprobe reads JPEG stream width/height cleanly via probe_image helper
    let args: Vec<OsString> = vec![
        "-v".into(),
        "error".into(),
        "-select_streams".into(),
        "v:0".into(),
        "-show_entries".into(),
        "stream=width,height".into(),
        "-print_format".into(),
        "json".into(),
        "-i".into(),
        path.as_os_str().to_os_string(),
    ];
    let _ = media;
    let out = run_command_capture(Path::new("ffprobe"), &args, DEFAULT_STDERR_TAIL_BYTES)
        .await
        .expect("ffprobe image");
    assert!(out.success, "ffprobe image failed: {}", out.stderr_tail);
    let val: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let stream = &val["streams"][0];
    (
        stream["width"].as_u64().unwrap() as u32,
        stream["height"].as_u64().unwrap() as u32,
    )
}

// =========================================================================
// 1. Keyframe snap (2 s GOP), stream copy preserves size/fps/codec and starts
//    on a keyframe, plus non-h264 fallback to encode.
// =========================================================================
#[tokio::test]
async fn wide_auto_keyframe_snap_preserves_size_fps_codec_and_fallback_encodes() {
    let dir = TempDir::new().unwrap();
    let section_2s_gop = dir.path().join("section_2s_gop.mp4");
    generate_gop_video(&section_2s_gop, 10, 25, 2, 320, 180, "libx264").await;

    let media = FfmpegMedia::new(&ToolPaths::default());
    let info = media.probe(&section_2s_gop).await.unwrap();
    assert_eq!((info.width, info.height), (320, 180));
    assert!((info.fps.unwrap() - 25.0).abs() < 0.1);

    // Keyframe at 0, 2, 4, 6, 8s -> target 3.4s must snap back to 2.0s; end 7.6s stays!
    let kf = media
        .find_last_keyframe_at_or_before(&section_2s_gop, 3.4)
        .await
        .unwrap()
        .expect("keyframe");
    assert!(
        (kf - 2.0).abs() < 0.05,
        "expected keyframe snap to 2.0s, got {kf}"
    );

    let tmp = dir.path().join("copied.tmp.mp4");
    let out = dir.path().join("copied.mp4");
    let actual_start = media
        .cut_wide_auto(&section_2s_gop, &info, &tmp, &out, 3.4, 7.6)
        .await
        .unwrap();
    assert!(
        (actual_start - 2.0).abs() < 0.05,
        "expected actual_start ~2.0, got {actual_start}"
    );

    let copied = media.probe(&out).await.unwrap();
    assert_eq!(copied.width, 320);
    assert_eq!(copied.height, 180);
    assert_eq!(copied.video_codec.as_deref(), Some("h264"));
    assert_eq!(copied.audio_codec.as_deref(), Some("aac"));
    assert!((copied.fps.unwrap() - 25.0).abs() < 0.5);
    // Duration should be 7.6 - 2.0 = 5.6s
    assert!(
        (copied.duration_sec - 5.6).abs() < 0.25,
        "expected ~5.6s duration, got {}",
        copied.duration_sec
    );
    assert!(
        media.first_frame_is_keyframe(&out).await.unwrap(),
        "stream-copied wide clip must start on a keyframe"
    );

    // Non-h264 section (mpeg4) must fall back to h264 encode
    let mpeg4_sec = dir.path().join("mpeg4_sec.mp4");
    generate_gop_video(&mpeg4_sec, 6, 25, 2, 320, 180, "mpeg4").await;
    let mpeg4_info = media.probe(&mpeg4_sec).await.unwrap();
    assert_ne!(mpeg4_info.video_codec.as_deref(), Some("h264"));

    let fb_tmp = dir.path().join("fb.tmp.mp4");
    let fb_out = dir.path().join("fb.mp4");
    let fb_start = media
        .cut_wide_auto(&mpeg4_sec, &mpeg4_info, &fb_tmp, &fb_out, 1.3, 4.3)
        .await
        .unwrap();
    assert!((fb_start - 1.3).abs() < 0.01);
    let fb_probed = media.probe(&fb_out).await.unwrap();
    assert_eq!(fb_probed.video_codec.as_deref(), Some("h264"));
    assert_eq!((fb_probed.width, fb_probed.height), (320, 180));
}

// =========================================================================
// 2. Exact recut duration within 0.1 s, title-only edit leaves mtime alone,
//    edit inside margin causes zero Kick downloads, plus thumbs/strip sizing & delete cleanup.
// =========================================================================
#[tokio::test]
async fn wide_exact_recut_title_only_mtime_no_download_and_thumbs_cleanup() {
    let dir = TempDir::new().unwrap();
    let vod = dir.path().join("vod_14s.mp4");
    generate_gop_video(&vod, 14, 25, 2, 320, 180, "libx264").await;

    let data_dir = dir.path().join("data");
    let kick = Arc::new(CountingKickClient::new(vod));

    let mut cfg = CoreConfig::new(&data_dir);
    cfg.api_key_source = ApiKeySource::Missing;
    cfg.section_margin_sec = 3.0;
    let core = CoreService::with_dependencies(cfg, kick.clone(), plenty_disk()).unwrap();

    // Clip [5.3, 9.3] -> margins from 0.3 to 12.3, stored from the keyframe at 0 (2s GOP)
    let (_rec_id, clips) = seed_recording_and_clips(
        &data_dir,
        "11111111-1111-4111-8111-111111111111",
        14.0,
        &[ClipCandidate {
            start_sec: 5.3,
            end_sec: 9.3,
            title: "İlk Başlık".to_string(),
            reason: "Komik an".to_string(),
            score: 88,
            focus_x: 0.5,
        }],
        ClipLayout::Wide,
    );
    let clip_id = clips[0].id;

    let done = core.process_next_job().await.unwrap().unwrap();
    assert_eq!(done.status, RecordingStatus::Done);
    assert_eq!(kick.section_calls().len(), 1);

    let after_auto = core.get_clip(clip_id).unwrap().unwrap();
    assert_eq!(after_auto.layout, ClipLayout::Wide);
    let section_start = after_auto.section_start_sec.unwrap();
    assert!(section_start.abs() < 0.05, "{section_start}");
    // The full margin is there although the clip itself moved to an earlier keyframe
    assert!(core.is_clip_source_ready(&after_auto, Some(14.0)));
    // Keyframes lie at 2, 4, 6 s of the recording -> the clip starts at 4.0
    assert!(
        (after_auto.start_sec - 4.0).abs() < 0.05,
        "expected snapped real start ~4.0, got {}",
        after_auto.start_sec
    );
    assert!((after_auto.end_sec - 9.3).abs() < 0.01);

    // Verify thumbnail (640x360) and filmstrip (3840x90) exist right after cutting!
    let thumb_path = core.thumb_file_path(clip_id).unwrap();
    let strip_path = core.strip_file_path(clip_id).unwrap();
    assert!(thumb_path.exists());
    assert!(strip_path.exists());
    assert_eq!(
        probe_image_dimensions(&thumb_path).await,
        (THUMB_WIDTH, 360)
    );
    assert_eq!(
        probe_image_dimensions(&strip_path).await,
        (
            FILMSTRIP_TILE_WIDTH * FILMSTRIP_FRAMES as u32,
            FILMSTRIP_TILE_HEIGHT
        )
    );

    // Lazy generation check: remove both and ensure they regenerate with exact dimensions
    tokio::fs::remove_file(&thumb_path).await.unwrap();
    tokio::fs::remove_file(&strip_path).await.unwrap();
    assert!(!thumb_path.exists() && !strip_path.exists());
    core.ensure_clip_thumbnail(clip_id).await.unwrap();
    core.ensure_clip_filmstrip(clip_id).await.unwrap();
    assert_eq!(
        probe_image_dimensions(&thumb_path).await,
        (THUMB_WIDTH, 360)
    );
    assert_eq!(
        probe_image_dimensions(&strip_path).await,
        (
            FILMSTRIP_TILE_WIDTH * FILMSTRIP_FRAMES as u32,
            FILMSTRIP_TILE_HEIGHT
        )
    );

    // Exact recut inside the stored section [0.0, 12.3] -> NO new download!
    let saw_progress = Arc::new(Mutex::new(Vec::<f64>::new()));
    let sp = saw_progress.clone();
    let recut = core
        .edit_and_recut_clip_with_progress(
            clip_id,
            ClipEdit {
                start_sec: 3.4,
                end_sec: 7.9,
                layout: ClipLayout::Wide,
                focus_x: 0.5,
                title: None,
            },
            Some(Box::new(move |pct, _msg| {
                sp.lock().unwrap().push(pct);
            })),
        )
        .await
        .unwrap();
    assert_eq!(
        kick.section_calls().len(),
        1,
        "edit inside stored section must NEVER download again"
    );
    assert!((recut.start_sec - 3.4).abs() < 1e-3);
    assert!((recut.end_sec - 7.9).abs() < 1e-3);
    assert!(
        !saw_progress.lock().unwrap().is_empty(),
        "recut should emit real ffmpeg progress"
    );

    let media = FfmpegMedia::new(&ToolPaths::default());
    let clip_path = core.clip_file_path(clip_id).unwrap();
    let recut_info = media.probe(&clip_path).await.unwrap();
    assert!(
        (recut_info.duration_sec - 4.5).abs() <= 0.1,
        "exact wide recut duration must be within 0.1s of 4.5s (got {:.3}s)",
        recut_info.duration_sec
    );
    assert_eq!((recut_info.width, recut_info.height), (320, 180));
    assert_eq!(recut_info.video_codec.as_deref(), Some("h264"));
    assert_eq!(recut_info.audio_codec.as_deref(), Some("aac"));

    // Title-only edit must leave the video file's mtime completely untouched!
    let mtime_before = tokio::fs::metadata(&clip_path)
        .await
        .unwrap()
        .modified()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let renamed = core
        .edit_and_recut_clip(
            clip_id,
            ClipEdit {
                start_sec: 3.4,
                end_sec: 7.9,
                layout: ClipLayout::Wide,
                focus_x: 0.5,
                title: Some("Sadece Başlık Değişti".to_string()),
            },
        )
        .await
        .unwrap();
    let mtime_after = tokio::fs::metadata(&clip_path)
        .await
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(renamed.title, "Sadece Başlık Değişti");
    assert_eq!(
        mtime_before, mtime_after,
        "title-only edit must NOT touch the video file"
    );
    assert_eq!(kick.section_calls().len(), 1);

    // Deleting clip removes clip, section, thumb, AND strip!
    let section_path = core.section_file_path(clip_id).unwrap();
    core.delete_clip(clip_id).await.unwrap();
    assert!(!clip_path.exists());
    assert!(!section_path.exists());
    assert!(!thumb_path.exists());
    assert!(!strip_path.exists());
}

// =========================================================================
// 3. Old clip with 5 s margins: prepare fetches wider section and leaves
//    clip range and clip file completely untouched.
// =========================================================================
#[tokio::test]
async fn old_clip_with_5s_margins_prepare_fetches_wider_section_leaving_clip_unchanged() {
    let dir = TempDir::new().unwrap();
    let vod = dir.path().join("vod_30s.mp4");
    generate_gop_video(&vod, 30, 10, 2, 320, 180, "libx264").await;

    let data_dir = dir.path().join("data");
    let kick = Arc::new(CountingKickClient::new(vod.clone()));

    let mut cfg = CoreConfig::new(&data_dir);
    cfg.api_key_source = ApiKeySource::Missing;
    cfg.section_margin_sec = 10.0; // full margin = 10s, old clip only has 5s!
    let core = CoreService::with_dependencies(cfg, kick.clone(), plenty_disk()).unwrap();

    let (_rec_id, clips) = seed_recording_and_clips(
        &data_dir,
        "22222222-2222-4222-8222-222222222222",
        30.0,
        &[ClipCandidate {
            start_sec: 12.0,
            end_sec: 17.0,
            title: "Eski Dikey Klip".to_string(),
            reason: "Eski düzen".to_string(),
            score: 85,
            focus_x: 0.42,
        }],
        ClipLayout::Larkcia,
    );
    let clip_id = clips[0].id;

    // Seed old 5s-margin section [7.0, 22.0] and sentinel bytes in clip file
    let sentinel = b"EXISTING_OLD_CLIP_FILE_MUST_NOT_CHANGE".to_vec();
    let clip_path = core.clip_file_path(clip_id).unwrap();
    tokio::fs::write(&clip_path, &sentinel).await.unwrap();

    let section_path = core.section_file_path(clip_id).unwrap();
    tokio::fs::copy(&vod, &section_path).await.unwrap();

    let db = Database::open(&data_dir.join("kicklarkcia.db")).unwrap();
    db.update_clip_section(clip_id, 7.0, 22.0).unwrap();
    db.mark_clip_cut_done(clip_id).unwrap();

    let before = core.get_clip(clip_id).unwrap().unwrap();
    assert!(!core.is_clip_source_ready(&before, Some(30.0)));

    // Prepare fetches the wider [2.0, 27.0] section (plus 4s of lead, here cut off at 0) without touching clip data or clip file!
    let updated = core.prepare_clip_source(clip_id, None, None).await.unwrap();
    assert_eq!(kick.section_calls().len(), 1);
    assert!(kick.section_calls()[0].0.abs() < 0.01);
    assert!((kick.section_calls()[0].1 - 27.0).abs() < 0.01);

    assert!(core.is_clip_source_ready(&updated, Some(30.0)));
    assert_eq!(updated.start_sec, 12.0);
    assert_eq!(updated.end_sec, 17.0);
    assert_eq!(updated.title, "Eski Dikey Klip");
    assert_eq!(updated.layout, ClipLayout::Larkcia);
    assert!((updated.focus_x - 0.42).abs() < 1e-6);
    // The fake download has a keyframe every 5s, so the stored file begins at the one at 0
    assert!((0.0..=2.0).contains(&updated.section_start_sec.unwrap()));
    assert_eq!(updated.section_end_sec, Some(27.0));
    assert_eq!(tokio::fs::read(&clip_path).await.unwrap(), sentinel);

    // Strip and thumb generated from the new wider section
    assert!(core.thumb_file_path(clip_id).unwrap().exists());
    assert!(core.strip_file_path(clip_id).unwrap().exists());

    // Calling prepare again is a no-op (no extra download)
    let _ = core.prepare_clip_source(clip_id, None, None).await.unwrap();
    assert_eq!(kick.section_calls().len(), 1);
}

// =========================================================================
// 4. Clamping at both ends of the recording.
// =========================================================================
#[test]
fn section_margin_clamping_at_both_ends_of_recording() {
    // Near start
    assert_eq!(
        compute_padded_section_range(10.0, 25.0, Some(600.0), 30.0),
        (0.0, 55.0)
    );
    // Near end
    assert_eq!(
        compute_padded_section_range(575.0, 590.0, Some(600.0), 30.0),
        (545.0, 600.0)
    );
    // Both ends clamped on a short recording
    assert_eq!(
        compute_padded_section_range(5.0, 20.0, Some(35.0), 30.0),
        (0.0, 35.0)
    );
    // Middle (unclamped)
    assert_eq!(
        compute_padded_section_range(120.0, 150.0, Some(600.0), 30.0),
        (90.0, 180.0)
    );
}

// =========================================================================
// 5. 3 parallel section downloads in step_cut and NEVER 4.
// =========================================================================
#[tokio::test]
async fn step_cut_runs_3_parallel_section_downloads_and_never_4() {
    let dir = TempDir::new().unwrap();
    let vod = dir.path().join("vod_12s.mp4");
    generate_gop_video(&vod, 12, 15, 2, 320, 180, "libx264").await;

    let data_dir = dir.path().join("data");
    let kick = Arc::new(CountingKickClient::new(vod));
    {
        let mut st = kick.state.lock().unwrap();
        st.section_delay = Duration::from_millis(120);
        st.use_stream_copy_slice = true;
    }

    let mut cfg = CoreConfig::new(&data_dir);
    cfg.api_key_source = ApiKeySource::Missing;
    cfg.section_margin_sec = 2.0;
    let core = CoreService::with_dependencies(cfg, kick.clone(), plenty_disk()).unwrap();

    // 6 clips so there is plenty of work to saturate concurrency past 3 if unbounded
    let candidates: Vec<ClipCandidate> = (0..6)
        .map(|i| ClipCandidate {
            start_sec: 2.0 + (i as f64) * 1.0,
            end_sec: 4.0 + (i as f64) * 1.0,
            title: format!("Klip {}", i + 1),
            reason: "Test".to_string(),
            score: 80 + i,
            focus_x: 0.5,
        })
        .collect();

    let (_rec_id, clips) = seed_recording_and_clips(
        &data_dir,
        "33333333-3333-4333-8333-333333333333",
        12.0,
        &candidates,
        ClipLayout::Wide,
    );

    let done = core.process_next_job().await.unwrap().unwrap();
    assert_eq!(done.status, RecordingStatus::Done);
    assert_eq!(kick.section_calls().len(), 6);
    assert_eq!(
        kick.max_concurrent(),
        3,
        "step_cut must run up to 3 parallel downloads and never 4"
    );

    for c in clips {
        assert!(core.clip_file_path(c.id).unwrap().exists());
        assert!(core.section_file_path(c.id).unwrap().exists());
    }
}
