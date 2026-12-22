use serde_json::Value;
use tracing::warn;

use crate::error::{CoreError, Result};
use crate::models::{ClipCandidate, DEFAULT_FOCUS_X};

pub const DEFAULT_CHUNK_DURATION_SEC: f64 = 20.0 * 60.0;
pub const DEFAULT_CHUNK_OVERLAP_SEC: f64 = 60.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChunkPlan {
    pub index: u32,
    pub start_sec: f64,
    pub end_sec: f64,
}

impl ChunkPlan {
    pub fn duration_sec(&self) -> f64 {
        (self.end_sec - self.start_sec).max(0.0)
    }
}

/// Splits a video of `video_duration_sec` into 20-minute chunks with 1-minute overlap.
pub fn plan_chunks(video_duration_sec: f64) -> Vec<ChunkPlan> {
    plan_chunks_with_params(
        video_duration_sec,
        DEFAULT_CHUNK_DURATION_SEC,
        DEFAULT_CHUNK_OVERLAP_SEC,
    )
}

pub fn plan_chunks_with_params(
    video_duration_sec: f64,
    chunk_duration_sec: f64,
    overlap_sec: f64,
) -> Vec<ChunkPlan> {
    if !video_duration_sec.is_finite() || video_duration_sec <= 0.0 {
        return Vec::new();
    }

    let step = (chunk_duration_sec - overlap_sec).max(1.0);
    let mut chunks = Vec::new();
    let mut start = 0.0;
    let mut index = 0u32;

    loop {
        let end = (start + chunk_duration_sec).min(video_duration_sec);
        chunks.push(ChunkPlan {
            index,
            start_sec: start,
            end_sec: end,
        });
        if end >= video_duration_sec - 1e-6 {
            break;
        }
        start += step;
        index += 1;
    }

    chunks
}

/// Parses a chunk-relative `MM:SS` timestamp (up to 60:00) into seconds.
pub fn parse_mm_ss(input: &str) -> Option<f64> {
    let trimmed = input.trim();
    let mut parts = trimmed.split(':');
    let mins_str = parts.next()?;
    let secs_str = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    if mins_str.is_empty()
        || mins_str.len() > 2
        || secs_str.len() != 2
        || !mins_str.bytes().all(|b| b.is_ascii_digit())
        || !secs_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }

    let mins: u32 = mins_str.parse().ok()?;
    let secs: u32 = secs_str.parse().ok()?;

    if secs >= 60 || mins > 60 || (mins == 60 && secs > 0) {
        return None;
    }

    Some(f64::from(mins * 60 + secs))
}

/// Formats seconds as `MM:SS` for prompts.
pub fn format_mm_ss(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let mins = total / 60;
    let secs = total % 60;
    format!("{mins:02}:{secs:02}")
}

/// Builds the Turkish prompt for Gemini, tailored to Kick Just Chatting streams.
pub fn build_turkish_analysis_prompt(
    chunk_duration_sec: f64,
    min_clip_sec: u32,
    max_clip_sec: u32,
) -> String {
    let max_mm_ss = format_mm_ss(chunk_duration_sec);
    format!(
        "Bu video bir Kick \"Just Chatting\" (sohbet) yayınından alınmış {max_mm_ss} uzunluğunda bir bölümdür.\n\
         Görevin, dikey kısa video (Shorts/Reels/TikTok) olabilecek en iyi anları seçmektir.\n\
         Öncelikler:\n\
         - Komik anlar, beklenmedik tepkiler, kahkahalar ve espriler\n\
         - İzleyicilerle (sohbet/chat) eğlenceli etkileşimler ve diyaloglar\n\
         - Mümkün olduğunca 15-45 saniyelik klipleri tercih et; klip tam ilk cümleyle başlasın ve esprinin/tepkinin vurucu noktasında (punchline) bitsin\n\
         Kurallar:\n\
         - Her klip {min_clip_sec} ile {max_clip_sec} saniye arasında olmalıdır.\n\
         - `start` ve `end` değerleri BU VİDEO BÖLÜMÜNÜN BAŞINA GÖRE `MM:SS` biçiminde olmalıdır (00:00 ile {max_mm_ss} arasında, start < end).\n\
         - `title`: 2-5 kelimelik, tamamı küçük harfli, kuru ve komik Türkçe başlık yaz (örnekler: \"siyah giyme işi\", \"ruhum 50 kanka\", \"gerçeklerin yüzümüze vuruş şekli\", \"her şeye bir şey bulma işi\", \"makarnayı abartma işi\"). Clickbait, abartılı ünlem, BÜYÜK HARF ve emoji KULLANMA.\n\
         - `reason`: neden seçildiğinin kısa Türkçe açıklaması.\n\
         - `focus_x`: 0.0 ile 1.0 arasında ondalıklı sayı — klipte yayıncının yüzünün yatay merkez konumu (0.0 en sol, 0.5 tam orta, 1.0 en sağ; yüz görünmüyorsa 0.5).\n\
         - `score`: 0 ile 100 arasında bir tam sayıdır (100 en güçlü klip).\n\
         - Kayda değer bir an yoksa boş liste döndür: {{\"clips\": []}}."
    )
}

/// Parses a JSON payload for a single chunk into validated clip candidates.
///
/// - An unparsable JSON payload or missing clips array returns an error.
/// - Any single malformed or out-of-bounds candidate is dropped with a warning, not fatal.
pub fn parse_chunk_candidates_json(
    raw_json: &str,
    chunk: ChunkPlan,
    video_duration_sec: f64,
    min_clip_sec: u32,
    max_clip_sec: u32,
) -> Result<Vec<ClipCandidate>> {
    let root: Value = serde_json::from_str(raw_json.trim())
        .map_err(|e| CoreError::Gemini(format!("Analiz yanıtı geçerli JSON değil: {e}")))?;

    parse_chunk_candidates_value(&root, chunk, video_duration_sec, min_clip_sec, max_clip_sec)
}

/// Parses an already-decoded JSON `Value` for a single chunk into validated clip candidates.
pub fn parse_chunk_candidates_value(
    root: &Value,
    chunk: ChunkPlan,
    video_duration_sec: f64,
    min_clip_sec: u32,
    max_clip_sec: u32,
) -> Result<Vec<ClipCandidate>> {
    let items = if let Some(arr) = root.as_array() {
        arr
    } else if let Some(arr) = root.get("clips").and_then(Value::as_array) {
        arr
    } else {
        return Err(CoreError::Gemini(
            "Analiz yanıtında 'clips' dizisi bulunamadı.".to_string(),
        ));
    };

    let chunk_dur = chunk.duration_sec();
    let min_dur = f64::from(min_clip_sec);
    let max_dur = f64::from(max_clip_sec);
    let mut accepted = Vec::new();

    for (idx, item) in items.iter().enumerate() {
        match parse_single_candidate(item, chunk, chunk_dur, video_duration_sec, min_dur, max_dur) {
            Some(candidate) => accepted.push(candidate),
            None => {
                warn!(
                    chunk_index = chunk.index,
                    candidate_index = idx,
                    "Geçersiz klip adayı atlandı"
                );
            }
        }
    }

    Ok(accepted)
}

fn parse_single_candidate(
    item: &Value,
    chunk: ChunkPlan,
    chunk_dur: f64,
    video_duration_sec: f64,
    min_dur: f64,
    max_dur: f64,
) -> Option<ClipCandidate> {
    let obj = item.as_object()?;
    let start_str = obj.get("start")?.as_str()?;
    let end_str = obj.get("end")?.as_str()?;
    let title = obj.get("title")?.as_str()?.trim();
    let reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    let score_val = obj.get("score")?;
    let score_i64 = score_val
        .as_i64()
        .or_else(|| score_val.as_f64().map(|f| f.round() as i64))?;

    if title.is_empty() || !(0..=100).contains(&score_i64) {
        return None;
    }

    let rel_start = parse_mm_ss(start_str)?;
    let rel_end = parse_mm_ss(end_str)?;

    if rel_start >= rel_end {
        return None;
    }
    if rel_end > chunk_dur + 1.0 {
        return None;
    }

    let abs_start = chunk.start_sec + rel_start;
    let abs_end = (chunk.start_sec + rel_end).min(video_duration_sec);

    if abs_start < 0.0 || abs_start >= abs_end || abs_end > video_duration_sec + 1e-6 {
        return None;
    }

    let clip_len = abs_end - abs_start;
    if clip_len < min_dur || clip_len > max_dur {
        return None;
    }

    let focus_x = match obj.get("focus_x") {
        Some(v) => v
            .as_f64()
            .filter(|f| f.is_finite())
            .map(|f| f.clamp(0.0, 1.0))
            .unwrap_or(DEFAULT_FOCUS_X),
        None => DEFAULT_FOCUS_X,
    };

    Some(ClipCandidate {
        start_sec: abs_start,
        end_sec: abs_end,
        title: title.to_string(),
        reason: reason.to_string(),
        score: score_i64 as i32,
        focus_x,
    })
}

/// Deduplicates overlapping candidates by keeping the highest-scored non-overlapping set,
/// then orders the result chronologically by start time.
pub fn dedupe_candidates(mut candidates: Vec<ClipCandidate>) -> Vec<ClipCandidate> {
    candidates.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.start_sec.total_cmp(&b.start_sec))
            .then_with(|| a.end_sec.total_cmp(&b.end_sec))
    });

    let mut kept: Vec<ClipCandidate> = Vec::new();
    for candidate in candidates {
        let overlaps = kept.iter().any(|existing| {
            intervals_overlap(
                existing.start_sec,
                existing.end_sec,
                candidate.start_sec,
                candidate.end_sec,
            )
        });
        if !overlaps {
            kept.push(candidate);
        }
    }

    kept.sort_by(|a, b| {
        a.start_sec
            .total_cmp(&b.start_sec)
            .then_with(|| a.end_sec.total_cmp(&b.end_sec))
    });
    kept
}

fn intervals_overlap(a_start: f64, a_end: f64, b_start: f64, b_end: f64) -> bool {
    a_start < b_end && b_start < a_end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mm_ss_correctly() {
        assert_eq!(parse_mm_ss("00:00"), Some(0.0));
        assert_eq!(parse_mm_ss("00:45"), Some(45.0));
        assert_eq!(parse_mm_ss("12:34"), Some(754.0));
        assert_eq!(parse_mm_ss("5:09"), Some(309.0));
        assert_eq!(parse_mm_ss("45:00"), Some(2700.0));
        assert_eq!(parse_mm_ss("60:00"), Some(3600.0));

        assert_eq!(parse_mm_ss("60:01"), None);
        assert_eq!(parse_mm_ss("01:60"), None);
        assert_eq!(parse_mm_ss("01:02:03"), None);
        assert_eq!(parse_mm_ss("-01:10"), None);
        assert_eq!(parse_mm_ss("12:5"), None);
        assert_eq!(parse_mm_ss("abc"), None);
    }

    #[test]
    fn plans_20min_chunks_with_1min_overlap() {
        // Short video -> 1 chunk
        let short = plan_chunks(120.0);
        assert_eq!(short.len(), 1);
        assert_eq!(short[0].start_sec, 0.0);
        assert_eq!(short[0].end_sec, 120.0);

        // 40 minutes (2400s) -> 3 chunks: [0, 1200], [1140, 2340], [2280, 2400]
        let long = plan_chunks(2400.0);
        assert_eq!(long.len(), 3);
        assert_eq!((long[0].start_sec, long[0].end_sec), (0.0, 1200.0));
        assert_eq!((long[1].start_sec, long[1].end_sec), (1140.0, 2340.0));
        assert_eq!((long[2].start_sec, long[2].end_sec), (2280.0, 2400.0));
    }

    #[test]
    fn adds_chunk_offset_and_drops_malformed_candidates() {
        let chunk = ChunkPlan {
            index: 1,
            start_sec: 2640.0,
            end_sec: 5340.0,
        };
        let raw = r#"{
            "clips": [
                {"start": "01:00", "end": "01:30", "title": "siyah giyme işi", "reason": "Sohbet tepkisi", "score": 85, "focus_x": 0.72},
                {"start": "01:40", "end": "02:05", "title": "ruhum 50 kanka", "reason": "Tepki", "score": 80, "focus_x": 1.8},
                {"start": "02:00", "end": "02:05", "title": "Çok kısa", "reason": "5 sn", "score": 90},
                {"start": "03:00", "end": "05:00", "title": "Çok uzun", "reason": "120 sn", "score": 90},
                {"start": "04:00", "end": "03:50", "title": "Ters", "reason": "Hatalı", "score": 50},
                {"start": "bad", "end": "04:30", "title": "Bozuk", "reason": "Hatalı", "score": 50},
                {"start": "05:00", "end": "05:20", "title": "", "reason": "Boş başlık", "score": 50},
                {"start": "06:00", "end": "06:20", "title": "Skor dışı", "reason": "Hatalı", "score": 150},
                {"start": "44:50", "end": "45:20", "title": "Sınır dışı", "reason": "Hatalı", "score": 70}
            ]
        }"#;

        let parsed = parse_chunk_candidates_json(raw, chunk, 5400.0, 15, 90).expect("parse");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].start_sec, 2700.0);
        assert_eq!(parsed[0].end_sec, 2730.0);
        assert_eq!(parsed[0].title, "siyah giyme işi");
        assert_eq!(parsed[0].score, 85);
        assert!((parsed[0].focus_x - 0.72).abs() < 1e-6);
        assert!(
            (parsed[1].focus_x - 1.0).abs() < 1e-6,
            "focus_x > 1 clamps to 1.0"
        );
    }

    #[test]
    fn unparsable_json_is_error_but_empty_clips_is_ok() {
        let chunk = ChunkPlan {
            index: 0,
            start_sec: 0.0,
            end_sec: 600.0,
        };
        assert!(parse_chunk_candidates_json("not json", chunk, 600.0, 15, 90).is_err());
        assert!(parse_chunk_candidates_json(r#"{"other": 1}"#, chunk, 600.0, 15, 90).is_err());

        let empty = parse_chunk_candidates_json(r#"{"clips": []}"#, chunk, 600.0, 15, 90)
            .expect("empty clips is ok");
        assert!(empty.is_empty());
    }

    #[test]
    fn dedupes_overlapping_candidates_by_score() {
        let input = vec![
            ClipCandidate {
                start_sec: 100.0,
                end_sec: 140.0,
                title: "A".to_string(),
                reason: "r".to_string(),
                score: 70,
                focus_x: DEFAULT_FOCUS_X,
            },
            ClipCandidate {
                start_sec: 120.0,
                end_sec: 160.0,
                title: "B (en yüksek)".to_string(),
                reason: "r".to_string(),
                score: 95,
                focus_x: DEFAULT_FOCUS_X,
            },
            ClipCandidate {
                start_sec: 155.0,
                end_sec: 190.0,
                title: "C (B ile çakışır)".to_string(),
                reason: "r".to_string(),
                score: 80,
                focus_x: DEFAULT_FOCUS_X,
            },
            ClipCandidate {
                start_sec: 160.0,
                end_sec: 195.0,
                title: "D (tam bitişik, çakışmaz)".to_string(),
                reason: "r".to_string(),
                score: 60,
                focus_x: DEFAULT_FOCUS_X,
            },
            ClipCandidate {
                start_sec: 20.0,
                end_sec: 50.0,
                title: "E (ayrı)".to_string(),
                reason: "r".to_string(),
                score: 50,
                focus_x: DEFAULT_FOCUS_X,
            },
        ];

        let out = dedupe_candidates(input);
        let titles: Vec<&str> = out.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["E (ayrı)", "B (en yüksek)", "D (tam bitişik, çakışmaz)"]
        );
    }
}
