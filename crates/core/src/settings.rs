use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::models::ClipLayout;

pub const DEFAULT_CHANNEL: &str = "larkcia";
pub const DEFAULT_POLL_INTERVAL_SEC: u64 = 180;
pub const DEFAULT_GEMINI_MODEL: &str = "gemini-3.8-flash";
pub const DEFAULT_MIN_CLIP_SEC: u32 = 15;
pub const DEFAULT_MAX_CLIP_SEC: u32 = 90;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CameraRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Default for CameraRect {
    fn default() -> Self {
        Self {
            x: 0.72,
            y: 0.04,
            w: 0.26,
            h: 0.30,
        }
    }
}

impl CameraRect {
    pub fn validate(&self) -> Result<()> {
        if !self.x.is_finite() || !self.y.is_finite() || !self.w.is_finite() || !self.h.is_finite()
        {
            return Err(CoreError::Validation(
                "Kamera dikdörtgeni değerleri sonlu sayılar olmalıdır.".to_string(),
            ));
        }

        if self.x < 0.0 || self.x >= 1.0 || self.y < 0.0 || self.y >= 1.0 {
            return Err(CoreError::Validation(
                "Kamera x ve y değerleri 0 ile 1 arasında olmalıdır.".to_string(),
            ));
        }

        if self.w < 0.02 || self.w > 1.0 || self.h < 0.02 || self.h > 1.0 {
            return Err(CoreError::Validation(
                "Kamera genişlik ve yüksekliği 0.02 ile 1.0 arasında olmalıdır.".to_string(),
            ));
        }

        const EPS: f64 = 1e-6;
        if self.x + self.w > 1.0 + EPS || self.y + self.h > 1.0 + EPS {
            return Err(CoreError::Validation(
                "Kamera dikdörtgeni video sınırlarının (0-1) dışına taşamaz.".to_string(),
            ));
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisBackend {
    #[default]
    Agy,
    GeminiApi,
}

impl AnalysisBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::GeminiApi => "gemini_api",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "agy" => Ok(Self::Agy),
            "gemini_api" => Ok(Self::GeminiApi),
            other => Err(CoreError::Validation(format!(
                "Geçersiz analiz yöntemi: {other}. 'agy' veya 'gemini_api' olmalıdır."
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub channel: String,
    pub poll_interval_sec: u64,
    #[serde(default)]
    pub analysis_backend: AnalysisBackend,
    #[serde(default)]
    pub agy_model: String,
    #[serde(default = "default_gemini_model")]
    pub gemini_model: String,
    #[serde(default)]
    pub full_hd_download: bool,
    pub min_clip_sec: u32,
    pub max_clip_sec: u32,
    pub default_layout: ClipLayout,
    pub camera_rect: CameraRect,
}

fn default_gemini_model() -> String {
    DEFAULT_GEMINI_MODEL.to_string()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            channel: DEFAULT_CHANNEL.to_string(),
            poll_interval_sec: DEFAULT_POLL_INTERVAL_SEC,
            analysis_backend: AnalysisBackend::Agy,
            agy_model: String::new(),
            gemini_model: DEFAULT_GEMINI_MODEL.to_string(),
            full_hd_download: false,
            min_clip_sec: DEFAULT_MIN_CLIP_SEC,
            max_clip_sec: DEFAULT_MAX_CLIP_SEC,
            default_layout: ClipLayout::Larkcia,
            camera_rect: CameraRect::default(),
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        validate_channel_slug(&self.channel)?;

        if !(30..=86_400).contains(&self.poll_interval_sec) {
            return Err(CoreError::Validation(
                "Kontrol sıklığı 30 ile 86400 saniye arasında olmalıdır.".to_string(),
            ));
        }

        validate_agy_model(&self.agy_model)?;
        validate_gemini_model(&self.gemini_model)?;

        if !(5..=300).contains(&self.min_clip_sec) {
            return Err(CoreError::Validation(
                "En kısa klip süresi 5 ile 300 saniye arasında olmalıdır.".to_string(),
            ));
        }

        if !(5..=600).contains(&self.max_clip_sec) {
            return Err(CoreError::Validation(
                "En uzun klip süresi 5 ile 600 saniye arasında olmalıdır.".to_string(),
            ));
        }

        if self.min_clip_sec >= self.max_clip_sec {
            return Err(CoreError::Validation(
                "En kısa klip süresi, en uzun klip süresinden küçük olmalıdır.".to_string(),
            ));
        }

        self.camera_rect.validate()?;
        Ok(())
    }
}

pub fn validate_channel_slug(channel: &str) -> Result<()> {
    if channel.is_empty() || channel.len() > 64 {
        return Err(CoreError::Validation(
            "Kanal adı 1 ile 64 karakter arasında olmalıdır.".to_string(),
        ));
    }

    if channel.starts_with('-') {
        return Err(CoreError::Validation(
            "Kanal adı '-' ile başlayamaz.".to_string(),
        ));
    }

    if !channel
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(CoreError::Validation(
            "Kanal adı yalnızca İngilizce harf, rakam, '_' ve '-' içerebilir.".to_string(),
        ));
    }

    Ok(())
}

pub fn validate_uuid(value: &str) -> Result<()> {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return Err(CoreError::Validation(format!(
            "Geçersiz Kick kayıt kimliği (UUID bekleniyor): {value}"
        )));
    }

    for (idx, &b) in bytes.iter().enumerate() {
        let is_hyphen = matches!(idx, 8 | 13 | 18 | 23);
        if is_hyphen {
            if b != b'-' {
                return Err(CoreError::Validation(format!(
                    "Geçersiz Kick kayıt kimliği (UUID bekleniyor): {value}"
                )));
            }
        } else if !b.is_ascii_hexdigit() {
            return Err(CoreError::Validation(format!(
                "Geçersiz Kick kayıt kimliği (UUID bekleniyor): {value}"
            )));
        }
    }

    Ok(())
}

pub fn validate_agy_model(model: &str) -> Result<()> {
    if model.len() > 128 {
        return Err(CoreError::Validation(
            "Antigravity model adı en fazla 128 karakter olabilir.".to_string(),
        ));
    }

    if !model
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
    {
        return Err(CoreError::Validation(
            "Antigravity model adı yalnızca küçük İngilizce harf, rakam, '.' ve '-' içerebilir."
                .to_string(),
        ));
    }

    Ok(())
}

pub fn validate_gemini_model(model: &str) -> Result<()> {
    if model.is_empty() || model.len() > 128 {
        return Err(CoreError::Validation(
            "Gemini model adı 1 ile 128 karakter arasında olmalıdır.".to_string(),
        ));
    }

    if !model
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(CoreError::Validation(
            "Gemini model adı yalnızca harf, rakam, '.', '_' ve '-' içerebilir.".to_string(),
        ));
    }

    Ok(())
}

pub fn validate_focus_x(focus_x: f64) -> Result<()> {
    if !focus_x.is_finite() || !(0.0..=1.0).contains(&focus_x) {
        return Err(CoreError::Validation(
            "Kadraj (focus_x) 0 ile 1 arasında geçerli bir sayı olmalıdır.".to_string(),
        ));
    }
    Ok(())
}

pub fn validate_clip_times(start_sec: f64, end_sec: f64, video_duration_sec: f64) -> Result<()> {
    if !start_sec.is_finite() || !end_sec.is_finite() || !video_duration_sec.is_finite() {
        return Err(CoreError::Validation(
            "Klip zamanları geçerli sayılar olmalıdır.".to_string(),
        ));
    }

    if start_sec < 0.0 {
        return Err(CoreError::Validation(
            "Başlangıç zamanı negatif olamaz.".to_string(),
        ));
    }

    if start_sec >= end_sec {
        return Err(CoreError::Validation(
            "Başlangıç zamanı bitiş zamanından küçük olmalıdır.".to_string(),
        ));
    }

    if (end_sec - start_sec) < 1.0 {
        return Err(CoreError::Validation(
            "Klip süresi en az 1 saniye olmalıdır.".to_string(),
        ));
    }

    if end_sec > video_duration_sec + 1e-3 {
        return Err(CoreError::Validation(format!(
            "Bitiş zamanı ({end_sec:.1} sn) video uzunluğunu ({video_duration_sec:.1} sn) aşamaz."
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_settings_are_valid() {
        let s = Settings::default();
        assert!(s.validate().is_ok());
        assert_eq!(s.analysis_backend, AnalysisBackend::Agy);
        assert_eq!(s.default_layout, ClipLayout::Larkcia);
        assert!(s.agy_model.is_empty());
        assert!(!s.full_hd_download);
    }

    #[test]
    fn focus_x_validation() {
        assert!(validate_focus_x(0.0).is_ok());
        assert!(validate_focus_x(0.5).is_ok());
        assert!(validate_focus_x(1.0).is_ok());
        assert!(validate_focus_x(-0.01).is_err());
        assert!(validate_focus_x(1.01).is_err());
        assert!(validate_focus_x(f64::NAN).is_err());
        assert!(validate_focus_x(f64::INFINITY).is_err());
    }

    #[test]
    fn agy_model_validation() {
        assert!(validate_agy_model("").is_ok());
        assert!(validate_agy_model("gemini-2.5-flash").is_ok());
        assert!(validate_agy_model("model.v1-rc2").is_ok());
        assert!(validate_agy_model("Gemini-Upper").is_err());
        assert!(validate_agy_model("bad_underscore").is_err());
        assert!(validate_agy_model("bad/slash").is_err());
        assert!(validate_agy_model("has space").is_err());
    }

    #[test]
    fn channel_slug_validation() {
        assert!(validate_channel_slug("larkcia").is_ok());
        assert!(validate_channel_slug("kick_user-123").is_ok());
        assert!(validate_channel_slug("").is_err());
        assert!(validate_channel_slug("-bad").is_err());
        assert!(validate_channel_slug("a/b").is_err());
        assert!(validate_channel_slug("user?x=1").is_err());
        assert!(validate_channel_slug("user name").is_err());
    }

    #[test]
    fn uuid_validation() {
        assert!(validate_uuid("123e4567-e89b-12d3-a456-426614174000").is_ok());
        assert!(validate_uuid("123E4567-E89B-12D3-A456-426614174000").is_ok());
        assert!(validate_uuid("not-a-uuid").is_err());
        assert!(validate_uuid("123e4567-e89b-12d3-a456-42661417400g").is_err());
        assert!(validate_uuid("../etc/passwd").is_err());
    }

    #[test]
    fn camera_rect_validation() {
        assert!(CameraRect::default().validate().is_ok());
        assert!(CameraRect {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0
        }
        .validate()
        .is_ok());

        // Overflow > 1.0
        assert!(CameraRect {
            x: 0.8,
            y: 0.0,
            w: 0.3,
            h: 0.5
        }
        .validate()
        .is_err());

        // Negative
        assert!(CameraRect {
            x: -0.1,
            y: 0.0,
            w: 0.3,
            h: 0.5
        }
        .validate()
        .is_err());

        // Zero width
        assert!(CameraRect {
            x: 0.1,
            y: 0.1,
            w: 0.0,
            h: 0.5
        }
        .validate()
        .is_err());

        // NaN
        assert!(CameraRect {
            x: f64::NAN,
            y: 0.1,
            w: 0.3,
            h: 0.3
        }
        .validate()
        .is_err());
    }

    #[test]
    fn settings_bounds_validation() {
        let s = Settings {
            min_clip_sec: 90,
            max_clip_sec: 90,
            ..Default::default()
        };
        assert!(s.validate().is_err());

        let s = Settings {
            poll_interval_sec: 10,
            ..Default::default()
        };
        assert!(s.validate().is_err());

        let s = Settings {
            gemini_model: "models/bad/path".to_string(),
            ..Default::default()
        };
        assert!(s.validate().is_err());
    }

    #[test]
    fn clip_time_validation() {
        assert!(validate_clip_times(0.0, 15.0, 120.0).is_ok());
        assert!(validate_clip_times(-1.0, 15.0, 120.0).is_err());
        assert!(validate_clip_times(20.0, 20.0, 120.0).is_err());
        assert!(validate_clip_times(20.0, 15.0, 120.0).is_err());
        assert!(validate_clip_times(20.0, 20.5, 120.0).is_err());
        assert!(validate_clip_times(10.0, 125.0, 120.0).is_err());
    }
}
