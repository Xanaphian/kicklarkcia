use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Local, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::analysis::{format_mm_ss, parse_chunk_candidates_value, ChunkPlan};
use crate::error::{CoreError, Result};
use crate::gemini::{ApiKeySource, GeminiClient};
use crate::models::ClipCandidate;
use crate::process::{run_command_capture_in_dir, CommandOutput, DEFAULT_STDERR_TAIL_BYTES};
use crate::settings::{validate_agy_model, Settings};

pub const DEFAULT_AGY_MIN_INTERVAL: Duration = Duration::from_secs(10);
pub const DEFAULT_AGY_OUTER_TIMEOUT: Duration = Duration::from_secs(18 * 60);
pub const DEFAULT_AGY_USAGE_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_QUOTA_UNKNOWN_WAIT: Duration = Duration::from_secs(15 * 60);
pub const DEFAULT_AGY_MAX_RETRIES: usize = 2;

const QUOTA_5H_THRESHOLD: f64 = 0.10;
const QUOTA_WEEKLY_THRESHOLD: f64 = 0.05;
const EVIDENCE_MIN_PART_SEC: f64 = 120.0;
const EVIDENCE_MIN_COUNT: usize = 3;

#[derive(Debug, Clone)]
pub struct AnalysisChunkInput<'a> {
    pub recording_id: i64,
    pub part_file: &'a Path,
    /// Dedicated working directory containing ONLY `part.mp4`.
    pub work_dir: &'a Path,
    /// Directory outside `work_dir` where the JSON schema file is stored.
    pub schema_dir: &'a Path,
    pub chunk: ChunkPlan,
    /// Probed duration of `part_file` in seconds.
    pub part_duration_sec: f64,
    pub video_duration_sec: f64,
    pub settings: &'a Settings,
}

#[derive(Debug, Clone)]
pub enum ChunkAnalysisOutcome {
    Candidates(Vec<ClipCandidate>),
    QuotaPaused { resume_at: DateTime<Utc> },
}

#[async_trait]
pub trait Analyzer: Send + Sync {
    async fn preflight(&self, _settings: &Settings) -> Result<()> {
        Ok(())
    }

    async fn analyze_chunk(&self, input: AnalysisChunkInput<'_>) -> Result<ChunkAnalysisOutcome>;
}

/// Abstracts spawning the `agy` CLI so tests can inject a fake runner without running `agy`.
#[async_trait]
pub trait AgyRunner: Send + Sync {
    async fn run_analyze(
        &self,
        program: &Path,
        args: &[OsString],
        cwd: &Path,
        timeout: Duration,
    ) -> Result<CommandOutput>;

    async fn run_usage(
        &self,
        program: &Path,
        args: &[OsString],
        timeout: Duration,
    ) -> Result<CommandOutput>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessAgyRunner;

#[async_trait]
impl AgyRunner for ProcessAgyRunner {
    async fn run_analyze(
        &self,
        program: &Path,
        args: &[OsString],
        cwd: &Path,
        timeout: Duration,
    ) -> Result<CommandOutput> {
        match tokio::time::timeout(
            timeout,
            run_command_capture_in_dir(program, args, Some(cwd), DEFAULT_STDERR_TAIL_BYTES),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Err(CoreError::Agy(
                "Antigravity (agy) işlemi zaman aşımına uğradı ve sonlandırıldı.".to_string(),
            )),
        }
    }

    async fn run_usage(
        &self,
        program: &Path,
        args: &[OsString],
        timeout: Duration,
    ) -> Result<CommandOutput> {
        match tokio::time::timeout(
            timeout,
            run_command_capture_in_dir(program, args, None, DEFAULT_STDERR_TAIL_BYTES),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Err(CoreError::Agy(
                "agy usage komutu zaman aşımına uğradı.".to_string(),
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgyConfig {
    pub agy_path: PathBuf,
    pub min_interval: Duration,
    pub outer_timeout: Duration,
    pub usage_timeout: Duration,
    pub unknown_quota_wait: Duration,
    pub max_validation_retries: usize,
    /// Delete what agy keeps of our own runs: a copy of each piece, about 10 MB.
    pub delete_runs: bool,
}

impl Default for AgyConfig {
    fn default() -> Self {
        Self {
            agy_path: PathBuf::from("agy"),
            min_interval: DEFAULT_AGY_MIN_INTERVAL,
            outer_timeout: DEFAULT_AGY_OUTER_TIMEOUT,
            usage_timeout: DEFAULT_AGY_USAGE_TIMEOUT,
            unknown_quota_wait: DEFAULT_QUOTA_UNKNOWN_WAIT,
            max_validation_retries: DEFAULT_AGY_MAX_RETRIES,
            delete_runs: false,
        }
    }
}

pub struct AgyAnalyzer {
    config: AgyConfig,
    runner: Arc<dyn AgyRunner>,
    /// Global app-wide gate ensuring only one `agy` process runs at a time with spacing.
    run_gate: Arc<Mutex<Option<Instant>>>,
}

impl AgyAnalyzer {
    pub fn new(config: AgyConfig, runner: Arc<dyn AgyRunner>) -> Self {
        Self {
            config,
            runner,
            run_gate: Arc::new(Mutex::new(None)),
        }
    }

    async fn check_quota(&self) -> Option<DateTime<Utc>> {
        let args: Vec<OsString> = vec!["usage".into(), "--output-format".into(), "json".into()];
        let out = match self
            .runner
            .run_usage(&self.config.agy_path, &args, self.config.usage_timeout)
            .await
        {
            Ok(o) => o,
            Err(err) => {
                warn!(error = %err, "agy usage okunamadı, uyarı olarak geçiliyor");
                return None;
            }
        };

        if !out.success {
            warn!(
                code = ?out.status_code,
                stderr = %out.stderr_tail.trim(),
                "agy usage başarısız oldu, uyarı olarak geçiliyor"
            );
            return None;
        }

        match parse_usage_quota(&out.stdout, Utc::now(), self.config.unknown_quota_wait) {
            Ok(pause_opt) => pause_opt,
            Err(err) => {
                warn!(error = %err, "agy usage JSON çıktısı ayrıştırılamadı, uyarı olarak geçiliyor");
                None
            }
        }
    }

    async fn fetch_quota_resume_time_best_effort(&self) -> DateTime<Utc> {
        let now = Utc::now();
        let fallback = now
            + chrono::Duration::from_std(self.config.unknown_quota_wait)
                .unwrap_or_else(|_| chrono::Duration::minutes(15));

        let args: Vec<OsString> = vec!["usage".into(), "--output-format".into(), "json".into()];
        let Ok(out) = self
            .runner
            .run_usage(&self.config.agy_path, &args, self.config.usage_timeout)
            .await
        else {
            return fallback;
        };

        if !out.success {
            return fallback;
        }

        if let Ok(Some(dt)) = parse_usage_quota(&out.stdout, now, self.config.unknown_quota_wait) {
            return dt;
        }

        fallback
    }

    async fn ensure_schema_file(&self, schema_dir: &Path) -> Result<PathBuf> {
        tokio::fs::create_dir_all(schema_dir).await?;
        let schema_path = schema_dir.join("agy_clip_schema.json");
        let schema_json = serde_json::to_string_pretty(&build_agy_json_schema())?;
        tokio::fs::write(&schema_path, schema_json).await?;
        Ok(schema_path)
    }

    async fn execute_single_agy_run(&self, args: &[OsString], cwd: &Path) -> Result<CommandOutput> {
        let mut last_finished = self.run_gate.lock().await;
        if let Some(prev) = *last_finished {
            let elapsed = prev.elapsed();
            if elapsed < self.config.min_interval {
                let wait = self.config.min_interval - elapsed;
                debug!(
                    wait_ms = wait.as_millis() as u64,
                    "agy çalıştırma aralığı bekleniyor"
                );
                tokio::time::sleep(wait).await;
            }
        }

        let res = self
            .runner
            .run_analyze(&self.config.agy_path, args, cwd, self.config.outer_timeout)
            .await;
        if self.config.delete_runs {
            if let Some(id) = res.as_ref().ok().and_then(|out| run_id(&out.stdout)) {
                self.delete_run(id).await;
            }
        }
        *last_finished = Some(Instant::now());
        res
    }

    /// Uses agy's own command and names exactly one conversation, the one we just started.
    async fn delete_run(&self, id: String) {
        let args: Vec<OsString> = vec![
            "conversations".into(),
            "clean".into(),
            "--yes".into(),
            id.into(),
        ];
        let res = self
            .runner
            .run_usage(&self.config.agy_path, &args, self.config.usage_timeout)
            .await;
        match res {
            Ok(out) if out.success => {}
            Ok(out) => warn!(error = %out.stderr_tail, "agy kaydı silinemedi"),
            Err(err) => warn!(error = %err, "agy kaydı silinemedi"),
        }
    }
}

/// The conversation id agy announces in its first event.
fn run_id(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["event"] == "init")
        .find_map(|event| event["conversation_id"].as_str().map(str::to_string))
        .filter(|id| crate::settings::validate_uuid(id).is_ok())
}

#[async_trait]
impl Analyzer for AgyAnalyzer {
    async fn analyze_chunk(&self, input: AnalysisChunkInput<'_>) -> Result<ChunkAnalysisOutcome> {
        validate_agy_model(&input.settings.agy_model)?;

        if let Some(resume_at) = self.check_quota().await {
            return Ok(ChunkAnalysisOutcome::QuotaPaused { resume_at });
        }

        let schema_path = self.ensure_schema_file(input.schema_dir).await?;
        let part_len_sec = input.part_duration_sec.max(1.0);
        let prompt = build_agy_prompt(
            input.part_file,
            part_len_sec,
            input.settings.min_clip_sec,
            input.settings.max_clip_sec,
        );

        let mut args: Vec<OsString> = vec![
            "--new-project".into(),
            "--mode".into(),
            "plan".into(),
            "--output-format".into(),
            "stream-json".into(),
            "--json-schema".into(),
            schema_path.as_os_str().to_os_string(),
            "--print-timeout".into(),
            "15m".into(),
        ];

        if !input.settings.agy_model.is_empty() {
            args.push("--model".into());
            args.push(input.settings.agy_model.clone().into());
        }

        args.push("-p".into());
        args.push(prompt.into());

        let mut last_err: Option<CoreError> = None;

        for attempt in 0..=self.config.max_validation_retries {
            let out = self.execute_single_agy_run(&args, input.work_dir).await?;

            // Parse whatever NDJSON events are present even on non-zero exit so we can
            // classify authentication and quota errors accurately.
            let parsed_stream = parse_agy_ndjson(&out.stdout);
            let result_err_text = parsed_stream
                .result
                .as_ref()
                .and_then(|r| r.error.as_deref())
                .unwrap_or("");
            let result_resp_text = parsed_stream
                .result
                .as_ref()
                .and_then(|r| r.response.as_deref())
                .unwrap_or("");

            if is_auth_required_error(&out.stderr_tail, result_err_text, result_resp_text) {
                return Err(CoreError::AgyAuthRequired);
            }

            if is_quota_error(&out.stderr_tail, result_err_text, result_resp_text) {
                let resume_at = self.fetch_quota_resume_time_best_effort().await;
                return Ok(ChunkAnalysisOutcome::QuotaPaused { resume_at });
            }

            if !out.success {
                let reason = if !out.stderr_tail.trim().is_empty() {
                    out.stderr_tail.trim().to_string()
                } else if !result_err_text.trim().is_empty() {
                    result_err_text.trim().to_string()
                } else {
                    format!("çıkış kodu {:?}", out.status_code)
                };
                return Err(CoreError::Agy(format!("agy başarısız oldu: {reason}")));
            }

            match validate_agy_stream_and_extract(
                &parsed_stream,
                input.chunk,
                part_len_sec,
                input.video_duration_sec,
                input.settings.min_clip_sec,
                input.settings.max_clip_sec,
            ) {
                Ok(candidates) => return Ok(ChunkAnalysisOutcome::Candidates(candidates)),
                Err(err) => {
                    warn!(
                        recording_id = input.recording_id,
                        chunk_index = input.chunk.index,
                        attempt,
                        max_retries = self.config.max_validation_retries,
                        error = %err,
                        "agy analiz çıktısı doğrulanamadı"
                    );
                    last_err = Some(err);
                }
            }
        }

        Err(last_err
            .unwrap_or_else(|| CoreError::Agy("agy analiz çıktısı doğrulanamadı.".to_string())))
    }
}

/// Secondary analyzer implementation using the Gemini HTTP API (`GEMINI_API_KEY`).
pub struct GeminiApiAnalyzer {
    client: GeminiClient,
    api_key_source: ApiKeySource,
}

impl GeminiApiAnalyzer {
    pub fn new(client: GeminiClient, api_key_source: ApiKeySource) -> Self {
        Self {
            client,
            api_key_source,
        }
    }
}

#[async_trait]
impl Analyzer for GeminiApiAnalyzer {
    async fn preflight(&self, _settings: &Settings) -> Result<()> {
        let _ = self.api_key_source.resolve()?;
        Ok(())
    }

    async fn analyze_chunk(&self, input: AnalysisChunkInput<'_>) -> Result<ChunkAnalysisOutcome> {
        let api_key = self.api_key_source.resolve()?;
        let display_name = format!("rec-{}-chunk-{}", input.recording_id, input.chunk.index);
        let candidates = self
            .client
            .analyze_chunk(
                &api_key,
                &input.settings.gemini_model,
                input.part_file,
                &display_name,
                input.chunk,
                input.video_duration_sec,
                input.settings.min_clip_sec,
                input.settings.max_clip_sec,
            )
            .await?;
        Ok(ChunkAnalysisOutcome::Candidates(candidates))
    }
}

pub fn format_quota_pause_message(resume_at: DateTime<Utc>) -> String {
    let local_dt: DateTime<Local> = DateTime::from(resume_at);
    let hhmm = local_dt.format("%H:%M");
    format!("Antigravity kotası doldu, {hhmm}'de devam edecek")
}

/// Computes target FPS: `min(0.5, 600 / len_sec)`, floored to 4 decimals so `FPS * len_sec <= 600`.
pub fn compute_target_fps(part_len_sec: f64) -> f64 {
    let safe_len = part_len_sec.max(1.0);
    let raw = (600.0 / safe_len).min(0.5);
    let floored = (raw * 10_000.0).floor() / 10_000.0;
    floored.clamp(0.01, 0.5)
}

pub fn build_agy_json_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "watched": { "type": "boolean" },
            "evidence": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "time": { "type": "string" },
                        "what": { "type": "string" }
                    },
                    "required": ["time", "what"]
                }
            },
            "clips": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "start": { "type": "string" },
                        "end": { "type": "string" },
                        "title": { "type": "string" },
                        "reason": { "type": "string" },
                        "score": { "type": "integer" },
                        "focus_x": { "type": "number" }
                    },
                    "required": ["start", "end", "title", "reason", "score", "focus_x"]
                }
            }
        },
        "required": ["watched", "evidence", "clips"]
    })
}

pub fn build_agy_prompt(
    part_file: &Path,
    part_len_sec: f64,
    min_clip_sec: u32,
    max_clip_sec: u32,
) -> String {
    let end_time_ms = (part_len_sec.max(1.0) * 1000.0).ceil() as u64;
    let fps = compute_target_fps(part_len_sec);
    let max_mm_ss = format_mm_ss(part_len_sec);
    let part_path_str = part_file.display();

    let fps_str = if (fps - 0.5).abs() < 1e-6 {
        "0.5".to_string()
    } else {
        format!("{fps:.4}")
    };

    format!(
        "Çalışma klasöründe yalnızca `part.mp4` dosyası var (tam yol: `{part_path_str}`).\n\
         ZORUNLU İLK ADIM: `read_file` aracını TAM OLARAK BİR KEZ, aşağıdaki seçeneklerle çağır:\n\
         - Path: `{part_path_str}`\n\
         - VideoOptions: {{\"StartTime\": 0, \"EndTime\": {end_time_ms}, \"FPS\": {fps_str}, \"ContentLayers\": [\"frames\",\"audio\"], \"MediaResolution\": \"low\"}}\n\
         KESİN YASAKLAR:\n\
         - Dosyayı ASLA ikinci kez açma (ikinci okuma medya bütçesini aşar).\n\
         - Hiçbir terminal/kabuk komutu çalıştırma.\n\
         - Hiçbir dosya oluşturma, düzenleme veya yazma.\n\
         - Videoyu gerçekten izleyip dinlemeden ASLA tahmin yürütme veya uydurma.\n\n\
         GÖREV: Bu video bir Kick \"Just Chatting\" (sohbet) yayınından alınmış {max_mm_ss} uzunluğunda bir bölümdür. \
         Dikey kısa video (Shorts/Reels/TikTok) olabilecek en iyi sohbet, tepki, kahkaha ve komik anları seç. \
         Mümkün olduğunca 15-45 saniyelik klipleri tercih et; klip tam ilk cümleyle başlasın ve esprinin/tepkinin vurucu noktasında (punchline) bitsin.\n\
         JSON ÇIKTI ALANLARI:\n\
         - `watched` (boolean): Videonun görüntülerini ve sesini gerçekten okuyup incelediysen `true`, okuyamadıysan veya medya atlandıysa mutlaka `false` yaz.\n\
         - `evidence` (dizi): Videoyu gerçekten izlediğinin kanıtı olarak bölümün başı, ortası ve sonuna yayılmış EN AZ 3 somut gözlem yaz (her öğe: `{{\"time\": \"MM:SS\", \"what\": \"görülen/duyulan somut olay\"}}`). Tahmin etme.\n\
         - `clips` (dizi): Her klip {min_clip_sec} ile {max_clip_sec} saniye arasında olmalı (tercihen 15-45 sn); `start` ve `end` bu bölümün başına göre `MM:SS` (00:00 ile {max_mm_ss} arasında, start < end); \
         `title` 2-5 kelimelik, tamamı küçük harfli, kuru ve komik Türkçe başlık olmalı (örnekler: \"siyah giyme işi\", \"ruhum 50 kanka\", \"gerçeklerin yüzümüze vuruş şekli\", \"her şeye bir şey bulma işi\", \"makarnayı abartma işi\"), clickbait, BÜYÜK HARF ve emoji KULLANMA; \
         `reason` Türkçe kısa açıklama; `score` 0-100 tam sayı; `focus_x` 0.0 ile 1.0 arasında yayıncının yüzünün yatay merkez konumu (0.0 en sol, 0.5 tam orta, 1.0 en sağ; yüz görünmüyorsa 0.5). \
         Videoyu gerçekten izlediysen ve kayda değer an yoksa `clips: []` döndür."
    )
}

#[derive(Debug, Default)]
struct ParsedAgyStream {
    done_read_files: Vec<ReadFileCall>,
    result: Option<AgyResultEvent>,
}

#[derive(Debug, Clone)]
struct ReadFileCall {
    path: String,
    video_options: Option<VideoOptionsParam>,
}

#[derive(Debug, Clone)]
struct VideoOptionsParam {
    start_time_ms: Option<f64>,
    end_time_ms: Option<f64>,
    fps: Option<f64>,
    content_layers: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
struct AgyResultEvent {
    status: String,
    error: Option<String>,
    response: Option<String>,
    structured_output: Option<Value>,
}

fn parse_agy_ndjson(stdout: &str) -> ParsedAgyStream {
    let mut parsed = ParsedAgyStream::default();

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(event) = val.get("event").and_then(Value::as_str) else {
            continue;
        };

        match event {
            "step_update" => {
                if let Some(call) = parse_done_read_file_step(&val) {
                    parsed.done_read_files.push(call);
                }
            }
            "result" => {
                if let Some(res_obj) = val.get("result").and_then(Value::as_object) {
                    let status = res_obj
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let error = res_obj.get("error").and_then(|v| {
                        v.as_str().map(str::to_string).or_else(|| {
                            if v.is_null() {
                                None
                            } else {
                                Some(v.to_string())
                            }
                        })
                    });
                    let response = res_obj
                        .get("response")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let structured_output = res_obj
                        .get("structured_output")
                        .filter(|v| !v.is_null())
                        .cloned();

                    parsed.result = Some(AgyResultEvent {
                        status,
                        error,
                        response,
                        structured_output,
                    });
                }
            }
            _ => {
                // Ignore unknown events per spec.
            }
        }
    }

    parsed
}

fn parse_done_read_file_step(val: &Value) -> Option<ReadFileCall> {
    let step = val.get("step_update")?.as_object()?;
    let state = step.get("state")?.as_str()?;
    if !state.eq_ignore_ascii_case("DONE") {
        return None;
    }

    if let Some(step_type) = step.get("step_type").and_then(Value::as_str) {
        if !step_type.eq_ignore_ascii_case("tool") {
            return None;
        }
    }

    let tool_name = step.get("tool_name")?.as_str()?;
    if tool_name != "read_file" {
        return None;
    }

    let params = step
        .get("tool_info")
        .and_then(|ti| ti.get("parameters"))
        .and_then(Value::as_object)?;

    let path = params
        .get("Path")
        .or_else(|| params.get("path"))
        .and_then(Value::as_str)?
        .to_string();

    let video_options = params
        .get("VideoOptions")
        .or_else(|| params.get("video_options"))
        .and_then(Value::as_object)
        .map(|vo| {
            let start_time_ms = vo.get("StartTime").and_then(Value::as_f64);
            let end_time_ms = vo.get("EndTime").and_then(Value::as_f64);
            let fps = vo.get("FPS").and_then(Value::as_f64);
            let content_layers = vo
                .get("ContentLayers")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                });
            VideoOptionsParam {
                start_time_ms,
                end_time_ms,
                fps,
                content_layers,
            }
        });

    Some(ReadFileCall {
        path,
        video_options,
    })
}

fn validate_agy_stream_and_extract(
    stream: &ParsedAgyStream,
    chunk: ChunkPlan,
    part_len_sec: f64,
    video_duration_sec: f64,
    min_clip_sec: u32,
    max_clip_sec: u32,
) -> Result<Vec<ClipCandidate>> {
    let result = stream.result.as_ref().ok_or_else(|| {
        CoreError::Agy("agy akışında sonuç (result) olayı bulunamadı.".to_string())
    })?;

    if !result.status.eq_ignore_ascii_case("SUCCESS") {
        let reason = result
            .error
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("bilinmeyen hata");
        return Err(CoreError::Agy(format!(
            "agy başarısız durum döndü ({}): {reason}",
            result.status
        )));
    }

    if let Some(resp_text) = result.response.as_deref() {
        if response_reports_media_omitted(resp_text) {
            return Err(CoreError::Agy(
                "agy yanıtı videonun atlandığını veya okunamadığını bildirdi.".to_string(),
            ));
        }
    }

    verify_proof_of_watching(&stream.done_read_files, part_len_sec)?;

    let raw_structured = result.structured_output.as_ref().ok_or_else(|| {
        CoreError::Agy("agy yanıtında structured_output alanı eksik.".to_string())
    })?;

    let structured: Value = match raw_structured {
        Value::String(s) => serde_json::from_str(s.trim()).map_err(|e| {
            CoreError::Agy(format!("agy structured_output geçerli JSON değil: {e}"))
        })?,
        other => other.clone(),
    };

    let obj = structured.as_object().ok_or_else(|| {
        CoreError::Agy("agy structured_output bir JSON nesnesi değil.".to_string())
    })?;

    let watched = obj.get("watched").and_then(Value::as_bool).unwrap_or(false);
    if !watched {
        return Err(CoreError::Agy(
            "agy videoyu izlemediğini bildirdi (watched=false).".to_string(),
        ));
    }

    let evidence_arr = obj
        .get("evidence")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreError::Agy("agy yanıtında 'evidence' dizisi bulunamadı.".to_string()))?;

    let valid_evidence_count = evidence_arr
        .iter()
        .filter(|entry| {
            entry.as_object().is_some_and(|e| {
                let has_time = e
                    .get("time")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                let has_what = e
                    .get("what")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                has_time && has_what
            })
        })
        .count();

    if part_len_sec > EVIDENCE_MIN_PART_SEC && valid_evidence_count < EVIDENCE_MIN_COUNT {
        return Err(CoreError::Agy(format!(
            "agy 2 dakikadan uzun parça için yeterli izleme kanıtı döndürmedi (bulunan: {valid_evidence_count}, gerekli: {EVIDENCE_MIN_COUNT})."
        )));
    }

    parse_chunk_candidates_value(
        &structured,
        chunk,
        video_duration_sec,
        min_clip_sec,
        max_clip_sec,
    )
    .map_err(|e| CoreError::Agy(e.to_string()))
}

fn verify_proof_of_watching(calls: &[ReadFileCall], part_len_sec: f64) -> Result<()> {
    let required_end_ms = ((part_len_sec - 1.0).max(0.0)) * 1000.0;

    let satisfied = calls.iter().any(|call| {
        if !path_ends_with_part_mp4(&call.path) {
            return false;
        }
        let Some(vo) = &call.video_options else {
            return false;
        };

        // StartTime must be 0 or absent.
        if let Some(start) = vo.start_time_ms {
            if !start.is_finite() || start > 1e-3 || start < -1e-3 {
                return false;
            }
        }

        // EndTime must be present and >= part_length - 1 s.
        let Some(end_ms) = vo.end_time_ms else {
            return false;
        };
        if !end_ms.is_finite() || end_ms + 1e-3 < required_end_ms {
            return false;
        }

        // FPS * length <= 600.5 (default FPS is 1.0 when omitted).
        let fps = vo.fps.unwrap_or(1.0);
        if !fps.is_finite() || fps <= 0.0 || (fps * part_len_sec) > 600.5 {
            return false;
        }

        // audio must be in ContentLayers (or ContentLayers absent).
        if let Some(layers) = &vo.content_layers {
            if !layers.iter().any(|l| l.eq_ignore_ascii_case("audio")) {
                return false;
            }
        }

        true
    });

    if !satisfied {
        return Err(CoreError::Agy(
            "agy part.mp4 dosyasını tam aralık, geçerli FPS ve ses ile açtığını doğrulayamadı."
                .to_string(),
        ));
    }

    Ok(())
}

fn path_ends_with_part_mp4(path: &str) -> bool {
    let trimmed = path.trim();
    let file_name = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    file_name.eq_ignore_ascii_case("part.mp4")
}

fn response_reports_media_omitted(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let phrases = [
        "media omitted",
        "media was omitted",
        "media unavailable",
        "video omitted",
        "video was omitted",
        "video unavailable",
        "media budget",
        "attachments omitted",
        "omitted from context",
        "could not view the video",
        "cannot view the video",
        "unable to view the video",
        "unable to watch the video",
        "video could not be loaded",
        "video okunamadı",
        "medya atlandı",
    ];
    phrases.iter().any(|p| lower.contains(p))
}

fn is_auth_required_error(stderr: &str, result_err: &str, result_resp: &str) -> bool {
    let combined = format!("{stderr}\n{result_err}\n{result_resp}").to_ascii_lowercase();
    combined.contains("authentication required")
        || combined.contains("not authenticated")
        || combined.contains("not signed in")
        || combined.contains("sign in required")
}

fn is_quota_error(stderr: &str, result_err: &str, result_resp: &str) -> bool {
    let combined = format!("{stderr}\n{result_err}\n{result_resp}").to_ascii_lowercase();
    combined.contains("resource_exhausted")
        || combined.contains("quota exceeded")
        || combined.contains("quota limit")
        || combined.contains("rate limit")
        || combined.contains("rate_limit")
        || combined.contains("too many requests")
        || combined.contains("exhausted your capacity")
        || combined.contains("insufficient quota")
}

#[derive(Debug, Deserialize)]
struct UsageEnvelope {
    command: Option<UsageCommand>,
}

#[derive(Debug, Deserialize)]
struct UsageCommand {
    data: Option<UsageData>,
}

#[derive(Debug, Deserialize)]
struct UsageData {
    groups: Option<Vec<UsageGroup>>,
}

#[derive(Debug, Deserialize)]
struct UsageGroup {
    name: Option<String>,
    buckets: Option<Vec<UsageBucket>>,
}

#[derive(Debug, Deserialize)]
struct UsageBucket {
    window: Option<String>,
    remaining_fraction: Option<f64>,
    reset_time: Option<String>,
}

/// Parses `agy usage --output-format json`. Returns `Ok(Some(resume_at))` if Gemini Models
/// quota is below threshold (`5h < 0.10` or `weekly < 0.05`).
pub fn parse_usage_quota(
    stdout: &str,
    now: DateTime<Utc>,
    unknown_fallback: Duration,
) -> std::result::Result<Option<DateTime<Utc>>, String> {
    let parsed: UsageEnvelope =
        serde_json::from_str(stdout.trim()).map_err(|e| format!("JSON hatası: {e}"))?;

    let groups = parsed
        .command
        .and_then(|c| c.data)
        .and_then(|d| d.groups)
        .unwrap_or_default();

    let fallback = now
        + chrono::Duration::from_std(unknown_fallback)
            .unwrap_or_else(|_| chrono::Duration::minutes(15));

    let mut triggered = false;
    let mut latest_reset: Option<DateTime<Utc>> = None;

    for group in groups {
        let is_gemini = group
            .name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case("Gemini Models"));
        if !is_gemini {
            continue;
        }

        for bucket in group.buckets.unwrap_or_default() {
            let Some(window) = bucket.window.as_deref() else {
                continue;
            };
            let Some(remaining) = bucket.remaining_fraction else {
                continue;
            };
            if !remaining.is_finite() {
                continue;
            }

            let below = (window.eq_ignore_ascii_case("5h") && remaining < QUOTA_5H_THRESHOLD)
                || (window.eq_ignore_ascii_case("weekly") && remaining < QUOTA_WEEKLY_THRESHOLD);

            if below {
                triggered = true;
                if let Some(reset_str) = bucket.reset_time.as_deref() {
                    if let Ok(dt) = DateTime::parse_from_rfc3339(reset_str.trim()) {
                        let utc_dt = dt.with_timezone(&Utc);
                        if utc_dt > now {
                            latest_reset = Some(match latest_reset {
                                Some(prev) => prev.max(utc_dt),
                                None => utc_dt,
                            });
                        }
                    }
                }
            }
        }
    }

    if triggered {
        Ok(Some(latest_reset.unwrap_or(fallback)))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_target_fps_respects_600_frame_limit() {
        assert_eq!(compute_target_fps(20.0), 0.5);
        assert_eq!(compute_target_fps(1200.0), 0.5);
        assert!(compute_target_fps(1200.0) * 1200.0 <= 600.0);

        let fps_1250 = compute_target_fps(1250.0);
        assert!(fps_1250 < 0.5);
        assert!(fps_1250 * 1250.0 <= 600.0);
    }

    #[test]
    fn parses_usage_quota_thresholds_and_reset_time() {
        let now = DateTime::parse_from_rfc3339("2026-12-22T20:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let fallback = Duration::from_secs(900);

        // Healthy usage -> None
        let ok_json = r#"{
            "command": {
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {"window": "5h", "remaining_fraction": 0.50, "reset_time": "2026-12-22T23:00:00Z"},
                                {"window": "weekly", "remaining_fraction": 0.80, "reset_time": "2026-12-28T00:00:00Z"}
                            ]
                        }
                    ]
                }
            }
        }"#;
        assert_eq!(parse_usage_quota(ok_json, now, fallback).unwrap(), None);

        // Low 5h (< 0.10) -> pauses until 5h reset_time
        let low_5h = r#"{
            "command": {
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {"window": "5h", "remaining_fraction": 0.09, "reset_time": "2026-12-22T22:30:00Z"},
                                {"window": "weekly", "remaining_fraction": 0.50}
                            ]
                        }
                    ]
                }
            }
        }"#;
        let resume = parse_usage_quota(low_5h, now, fallback).unwrap().unwrap();
        assert_eq!(resume.to_rfc3339(), "2026-12-22T22:30:00+00:00");

        // Low weekly (< 0.05) without reset_time -> fallback 15m
        let low_weekly = r#"{
            "command": {
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {"window": "5h", "remaining_fraction": 0.50},
                                {"window": "weekly", "remaining_fraction": 0.04}
                            ]
                        }
                    ]
                }
            }
        }"#;
        let resume_fb = parse_usage_quota(low_weekly, now, fallback)
            .unwrap()
            .unwrap();
        assert_eq!(resume_fb, now + chrono::Duration::minutes(15));

        // Missing remaining_fraction is not treated as exhausted
        let absent_frac = r#"{
            "command": {
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {"window": "5h", "reset_time": "2026-12-22T22:30:00Z"}
                            ]
                        }
                    ]
                }
            }
        }"#;
        assert_eq!(parse_usage_quota(absent_frac, now, fallback).unwrap(), None);
    }

    #[test]
    fn proof_of_watching_rejects_missing_or_short_range_and_accepts_valid() {
        let valid = vec![ReadFileCall {
            path: r"C:\work\agy_0\part.mp4".to_string(),
            video_options: Some(VideoOptionsParam {
                start_time_ms: Some(0.0),
                end_time_ms: Some(1_200_000.0),
                fps: Some(0.5),
                content_layers: Some(vec!["frames".into(), "audio".into()]),
            }),
        }];
        assert!(verify_proof_of_watching(&valid, 1200.0).is_ok());

        // Missing VideoOptions
        let no_opts = vec![ReadFileCall {
            path: "part.mp4".to_string(),
            video_options: None,
        }];
        assert!(verify_proof_of_watching(&no_opts, 1200.0).is_err());

        // Short EndTime (60s for 1200s part)
        let short_end = vec![ReadFileCall {
            path: "part.mp4".to_string(),
            video_options: Some(VideoOptionsParam {
                start_time_ms: Some(0.0),
                end_time_ms: Some(60_000.0),
                fps: Some(0.5),
                content_layers: None,
            }),
        }];
        assert!(verify_proof_of_watching(&short_end, 1200.0).is_err());

        // FPS * len > 600.5
        let too_many_frames = vec![ReadFileCall {
            path: "part.mp4".to_string(),
            video_options: Some(VideoOptionsParam {
                start_time_ms: Some(0.0),
                end_time_ms: Some(1_200_000.0),
                fps: Some(1.0),
                content_layers: Some(vec!["frames".into(), "audio".into()]),
            }),
        }];
        assert!(verify_proof_of_watching(&too_many_frames, 1200.0).is_err());

        // Missing audio in ContentLayers
        let no_audio = vec![ReadFileCall {
            path: "part.mp4".to_string(),
            video_options: Some(VideoOptionsParam {
                start_time_ms: Some(0.0),
                end_time_ms: Some(1_200_000.0),
                fps: Some(0.5),
                content_layers: Some(vec!["frames".into()]),
            }),
        }];
        assert!(verify_proof_of_watching(&no_audio, 1200.0).is_err());
    }
}
