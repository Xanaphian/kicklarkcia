//! Picture and sound must stay together in every file the app writes, also in programs that
//! ignore MP4 edit lists (some video editors do).

use std::path::Path;
use std::process::Command;

use kicklarkcia_core::media::FfmpegMedia;
use kicklarkcia_core::process::ToolPaths;
use kicklarkcia_core::settings::CameraRect;
use kicklarkcia_core::ClipLayout;
use tempfile::TempDir;

const PERIOD_SEC: f64 = 3.0;
const MAX_OFFSET_SEC: f64 = 0.040;
const AUDIO_RATE: f64 = 16_000.0;
const GRID_FPS: f64 = 100.0;

fn ffmpeg(args: &[&str]) -> Vec<u8> {
    let out = Command::new("ffmpeg")
        .args(["-y", "-v", "error"])
        .args(args)
        .output()
        .expect("ffmpeg");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn rising_edges(active: impl Iterator<Item = bool>, rate: f64, quiet_sec: f64) -> Vec<f64> {
    let mut edges = Vec::new();
    let mut last_active = f64::NEG_INFINITY;
    for (i, on) in active.enumerate() {
        let t = i as f64 / rate;
        if on {
            if t - last_active > quiet_sec {
                edges.push(t);
            }
            last_active = t;
        }
    }
    edges
}

/// Times at which the picture flashes.
fn flashes(file: &Path, ignore_edit_list: bool) -> Vec<f64> {
    let ignore = if ignore_edit_list { "1" } else { "0" };
    let args = [
        "-ignore_editlist",
        ignore,
        "-i",
        file.to_str().unwrap(),
        "-an",
        "-vf",
        "crop=iw/4:ih/8,scale=1:1:flags=area,format=gray,fps=100:start_time=0",
        "-f",
        "rawvideo",
        "-",
    ];
    rising_edges(ffmpeg(&args).iter().map(|&y| y > 110), GRID_FPS, 1.0)
}

/// (sound - picture) in seconds for the first and the last flash/beep pair of `file`.
fn offsets(file: &Path, ignore_edit_list: bool) -> (f64, f64) {
    let flashes = flashes(file, ignore_edit_list);
    let file = file.to_str().unwrap();
    let ignore = if ignore_edit_list { "1" } else { "0" };
    let input = ["-ignore_editlist", ignore, "-i", file];

    let audio = [
        &input[..],
        &[
            "-vn",
            "-af",
            "aresample=16000:async=1:first_pts=0",
            "-ac",
            "1",
            "-f",
            "s16le",
            "-",
        ],
    ]
    .concat();
    let samples = ffmpeg(&audio);
    let beeps = rising_edges(
        samples
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b).unsigned_abs() > 4000),
        AUDIO_RATE,
        1.0,
    );

    assert!(
        flashes.len() >= 3 && beeps.len() >= 3,
        "{flashes:?} {beeps:?}"
    );
    let nearest = |flash: f64| {
        beeps
            .iter()
            .map(|b| b - flash)
            .min_by(|a, b| a.abs().total_cmp(&b.abs()))
            .unwrap()
    };
    // Skip pairs cut in half by the file's edges.
    (nearest(flashes[1]), nearest(flashes[flashes.len() - 2]))
}

fn assert_in_sync(label: &str, file: &Path) {
    for ignore in [false, true] {
        let (first, last) = offsets(file, ignore);
        assert!(
            first.abs() <= MAX_OFFSET_SEC && last.abs() <= MAX_OFFSET_SEC,
            "{label}: sound off by {first:.3}s at the start and {last:.3}s near the end \
             (edit list ignored: {ignore})"
        );
    }
}

/// Flash and beep at the same instant every three seconds, 2 s keyframes and B-frames like Kick.
fn make_source(path: &Path) {
    let video = format!(
        "color=black:s=320x180:r=50:d=30,drawbox=color=white:t=fill:enable='lt(mod(t,{PERIOD_SEC}),0.1)'"
    );
    let audio =
        format!("aevalsrc='if(lt(mod(t,{PERIOD_SEC}),0.1),0.8*sin(2*PI*1000*t),0)':s=48000:d=30");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &video,
        "-f",
        "lavfi",
        "-i",
        &audio,
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-g",
        "100",
        "-keyint_min",
        "100",
        "-sc_threshold",
        "0",
        "-bf",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        path.to_str().unwrap(),
    ]);
}

/// A section as the downloader stores it: hidden lead-in of about 1.5 s of picture, almost no sound.
fn make_uneven_section(source: &Path, path: &Path) {
    // Taken from its own file, the sound track is cut at 3.5 s instead of at the picture's keyframe.
    let sound = path.with_extension("m4a");
    let source = source.to_str().unwrap();
    let sound = sound.to_str().unwrap();
    ffmpeg(&["-i", source, "-vn", "-c", "copy", sound]);
    ffmpeg(&[
        "-ss",
        "3.5",
        "-i",
        source,
        "-ss",
        "3.5",
        "-i",
        sound,
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-t",
        "24",
        "-c",
        "copy",
        path.to_str().unwrap(),
    ]);
}

#[tokio::test]
async fn every_cut_keeps_sound_and_picture_together() {
    let dir = TempDir::new().unwrap();
    let source = dir.path().join("source.mp4");
    let section = dir.path().join("section.mp4");
    make_source(&source);
    make_uneven_section(&source, &section);

    // The measurement must see the fault this test guards against.
    assert!(offsets(&section, false).0.abs() <= MAX_OFFSET_SEC);
    assert!(offsets(&section, true).0.abs() > 0.5);

    let media = FfmpegMedia::new(&ToolPaths::default());
    let info = media.probe(&section).await.unwrap();
    let tmp = dir.path().join("cut.tmp.mp4");

    let copied = dir.path().join("copied.mp4");
    let start = media
        .cut_wide_auto(&section, &info, &tmp, &copied, 4.0, 20.0)
        .await
        .unwrap();
    // Section time 0 is 3.5 s in the source, so keyframes lie at 0.5, 2.5, 4.5...
    assert!((start - 2.5).abs() < 0.05, "stream copy started at {start}");
    assert_in_sync("stream copy", &copied);

    // No visible keyframe before the wanted start: the cut must still begin exactly there.
    let early = dir.path().join("early.mp4");
    let start = media
        .cut_wide_auto(&section, &info, &tmp, &early, 0.2, 16.0)
        .await
        .unwrap();
    assert!(
        (start - 0.2).abs() < 0.001,
        "encoded cut started at {start}"
    );
    assert_in_sync("encoded automatic cut", &early);

    for (label, layout) in [
        ("edited 16:9 clip", ClipLayout::Wide),
        ("vertical clip", ClipLayout::Blur),
    ] {
        let edited = dir.path().join("edited.mp4");
        media
            .cut_clip(
                &section,
                &info,
                &tmp,
                &edited,
                3.3,
                19.3,
                layout,
                CameraRect::default(),
                0.5,
                "",
            )
            .await
            .unwrap();
        assert_in_sync(label, &edited);
    }
}

/// Downloads sometimes start later than time zero. Cuts must still show the asked moment.
#[tokio::test]
async fn cuts_from_a_late_starting_download_show_the_right_moment() {
    let dir = TempDir::new().unwrap();
    let source = dir.path().join("source.mp4");
    let late = dir.path().join("late.mp4");
    make_source(&source);
    // Holds the source from 4 s on, still at time 4 s.
    ffmpeg(&[
        "-ss",
        "4.1",
        "-copyts",
        "-i",
        source.to_str().unwrap(),
        "-c",
        "copy",
        late.to_str().unwrap(),
    ]);

    let media = FfmpegMedia::new(&ToolPaths::default());
    let info = media.probe(&late).await.unwrap();
    assert!((info.start_sec - 4.0).abs() < 0.05, "{}", info.start_sec);
    assert!((info.end_sec() - 30.0).abs() < 0.1, "{}", info.end_sec());
    let tmp = dir.path().join("cut.tmp.mp4");
    let cut = dir.path().join("cut.mp4");

    let assert_moment = |label: &str, start: f64| {
        assert_in_sync(label, &cut);
        let first = flashes(&cut, false)[1];
        let phase = (start + first).rem_euclid(PERIOD_SEC);
        let error = phase.min(PERIOD_SEC - phase);
        assert!(error < 0.06, "{label}: off by {error:.3}s");
    };

    let start = media
        .cut_wide_auto(&late, &info, &tmp, &cut, 9.0, 25.0)
        .await
        .unwrap();
    assert!((start - 8.0).abs() < 0.05, "stream copy started at {start}");
    assert_moment("stream copy", start);

    media
        .cut_clip(
            &late,
            &info,
            &tmp,
            &cut,
            9.0,
            25.0,
            ClipLayout::Wide,
            CameraRect::default(),
            0.5,
            "",
        )
        .await
        .unwrap();
    assert_moment("edited clip", 9.0);
}
