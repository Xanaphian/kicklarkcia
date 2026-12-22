use std::fmt;

use thiserror::Error;

pub type Result<T> = std::result::Result<T, CoreError>;

/// Wraps a secret API key so it can never be accidentally logged or formatted.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretKey(String);

impl SecretKey {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Replaces every occurrence of `secret` in `input` with `[REDACTED]`.
pub fn redact_secret(input: &str, secret: &str) -> String {
    if secret.is_empty() {
        return input.to_string();
    }
    input.replace(secret, "[REDACTED]")
}

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("Veritabanı hatası: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("Dosya sistemi hatası: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON ayrıştırma hatası: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Doğrulama hatası: {0}")]
    Validation(String),

    #[error("Kayıt bulunamadı: {0}")]
    NotFound(String),

    #[error("Geçersiz durum: {0}")]
    InvalidState(String),

    #[error("yt-dlp sürümü eski ve Kick kayıt listesini desteklemiyor. Lütfen yt-dlp'yi güncelleyin (ör. yt-dlp -U).")]
    OutdatedYtDlp,

    #[error("Bu kayıt yalnızca abonelere özel olduğu için indirilemiyor.")]
    SubscriberOnly,

    #[error("Bu kayıt gizli (private) olduğu için indirilemiyor.")]
    PrivateRecording,

    #[error("Bu kayıt artık Kick'te bulunamadığı için indirilemiyor (silinmiş veya süresi dolmuş olabilir).")]
    RecordingUnavailable,

    #[error("Yeterli boş disk alanı yok. Gerekli tahmini alan: {required_mb} MB, mevcut boş alan: {available_mb} MB.")]
    InsufficientDiskSpace { required_mb: u64, available_mb: u64 },

    #[error("GEMINI_API_KEY ortam değişkeni tanımlı değil. Lütfen GEMINI_API_KEY ayarlayıp tekrar deneyin.")]
    MissingApiKey,

    #[error("Antigravity (agy) oturumu açık değil. Terminalde bir kez 'agy' komutunu çalıştırıp giriş yapın, ardından 'Tekrar dene' ile devam edin.")]
    AgyAuthRequired,

    #[error("Antigravity analiz hatası: {0}")]
    Agy(String),

    #[error(
        "Gerekli harici araç bulunamadı: {tool}. Lütfen PATH içinde kurulu olduğundan emin olun."
    )]
    ToolNotFound { tool: String },

    #[error("{tool} komutu başarısız oldu (çıkış kodu: {code:?}): {stderr}")]
    ExternalCommand {
        tool: String,
        code: Option<i32>,
        stderr: String,
    },

    #[error("Gemini API hatası: {0}")]
    Gemini(String),

    #[error("İç hata: {0}")]
    Internal(String),
}
