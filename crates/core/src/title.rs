use std::path::Path;
use std::sync::OnceLock;

use ab_glyph::{point, Font, FontVec, GlyphId, PxScale, ScaleFont, VariableFont};

use crate::error::{CoreError, Result};

pub const TITLE_PNG_WIDTH: u32 = 1080;
pub const TITLE_PNG_HEIGHT: u32 = 336;
pub const TITLE_MAX_TEXT_WIDTH: f32 = 1000.0;
pub const TITLE_BASE_FONT_PX: u32 = 78;
pub const TITLE_MIN_SINGLE_LINE_PX: u32 = 48;
pub const TITLE_MIN_MULTI_LINE_PX: u32 = 16;
pub const TITLE_LAST_BASELINE_Y: f32 = 306.0;
pub const TITLE_SAFE_BOTTOM_LIMIT_Y: i32 = 330;
pub const TITLE_WEIGHT: f32 = 800.0;

pub const RUBIK_FONT_BYTES: &[u8] = include_bytes!("../assets/rubik/Rubik-wght.ttf");
static RUBIK_BOLD_FONT: OnceLock<FontVec> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct RenderedTitle {
    pub width: u32,
    pub height: u32,
    pub font_size_px: f32,
    pub lines: Vec<String>,
    pub baselines: Vec<f32>,
    pub png_bytes: Vec<u8>,
}

/// Loads Rubik variable font with `wght` set to `weight` (when `Some`) or its default weight.
pub fn load_rubik_font(weight: Option<f32>) -> Result<FontVec> {
    let mut font = FontVec::try_from_vec(RUBIK_FONT_BYTES.to_vec())
        .map_err(|e| CoreError::Internal(format!("Rubik yazı tipi yüklenemedi: {e}")))?;
    if let Some(w) = weight {
        let applied = font.set_variation(b"wght", w);
        if !applied {
            return Err(CoreError::Internal(format!(
                "Rubik yazı tipinde wght={w} ekseni uygulanamadı."
            )));
        }
    }
    Ok(font)
}

fn bold_rubik_font() -> Result<&'static FontVec> {
    if let Some(font) = RUBIK_BOLD_FONT.get() {
        return Ok(font);
    }
    let loaded = load_rubik_font(Some(TITLE_WEIGHT))?;
    let _ = RUBIK_BOLD_FONT.set(loaded);
    Ok(RUBIK_BOLD_FONT.get().expect("initialized font"))
}

/// Turkish-aware lower-casing: `I` -> `ı`, `İ` (and decomposed `I` + `\u{0307}`) -> `i`,
/// other letters via standard Unicode lower-casing (`ŞĞÇÖÜ` -> `şğçöü`).
pub fn turkish_lowercase(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            'I' => {
                if chars.peek() == Some(&'\u{0307}') {
                    chars.next();
                    out.push('i');
                } else {
                    out.push('ı');
                }
            }
            'İ' => out.push('i'),
            other => {
                for lc in other.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

/// Applies Turkish lower-casing, drops control/invisible/unsupported characters (such as emoji)
/// so missing glyphs never render as boxes, and normalizes whitespace.
pub fn sanitize_title_text(raw: &str) -> Result<String> {
    let font = bold_rubik_font()?;
    Ok(sanitize_title_for_font(font, raw))
}

fn sanitize_title_for_font(font: &FontVec, raw: &str) -> String {
    let lowered = turkish_lowercase(raw);
    let mut filtered = String::with_capacity(lowered.len());
    for ch in lowered.chars() {
        if ch.is_whitespace() {
            filtered.push(' ');
            continue;
        }
        if ch.is_control()
            || matches!(
                ch,
                '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{206F}'
                    | '\u{FE00}'..='\u{FE0F}'
                    | '\u{FEFF}'
                    | '\u{E0100}'..='\u{E01EF}'
            )
        {
            continue;
        }
        if font.glyph_id(ch) != GlyphId(0) {
            filtered.push(ch);
        }
    }
    filtered.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Clone)]
struct MeasuredLine {
    advance_width: f32,
    ink_min_x: f32,
    ink_max_x: f32,
    has_ink: bool,
}

impl MeasuredLine {
    fn visual_width(&self) -> f32 {
        if self.has_ink {
            (self.ink_max_x - self.ink_min_x).max(0.0)
        } else {
            self.advance_width
        }
    }

    fn effective_width(&self) -> f32 {
        self.advance_width.max(self.visual_width())
    }
}

fn measure_line(font: &FontVec, text: &str, font_px: f32) -> MeasuredLine {
    let scale = PxScale::from(font_px);
    let scaled = font.as_scaled(scale);
    let mut caret_x = 0.0f32;
    let mut prev: Option<GlyphId> = None;
    let mut ink_min_x = f32::INFINITY;
    let mut ink_max_x = f32::NEG_INFINITY;
    let mut has_ink = false;

    for ch in text.chars() {
        let gid = font.glyph_id(ch);
        if gid == GlyphId(0) {
            continue;
        }
        if let Some(prev_gid) = prev {
            caret_x += scaled.kern(prev_gid, gid);
        }
        let glyph = gid.with_scale_and_position(scale, point(caret_x, 0.0));
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            ink_min_x = ink_min_x.min(bounds.min.x);
            ink_max_x = ink_max_x.max(bounds.max.x);
            has_ink = true;
        }
        caret_x += scaled.h_advance(gid);
        prev = Some(gid);
    }

    MeasuredLine {
        advance_width: caret_x,
        ink_min_x,
        ink_max_x,
        has_ink,
    }
}

fn fits_width(line: &MeasuredLine) -> bool {
    // 2 px margin accounts for integer pixel snapping after centering
    line.visual_width() <= (TITLE_MAX_TEXT_WIDTH - 2.0)
        && line.advance_width <= TITLE_MAX_TEXT_WIDTH
}

fn split_two_balanced_lines(font: &FontVec, text: &str, measure_px: f32) -> (String, String) {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() >= 2 {
        let mut best: Option<((f32, f32), String, String)> = None;
        for split_idx in 1..words.len() {
            let line1 = words[..split_idx].join(" ");
            let line2 = words[split_idx..].join(" ");
            let w1 = measure_line(font, &line1, measure_px).effective_width();
            let w2 = measure_line(font, &line2, measure_px).effective_width();
            let key = (w1.max(w2), (w1 - w2).abs());
            let replace = match &best {
                None => true,
                Some((best_key, _, _)) => {
                    key.0 < best_key.0 - 0.5
                        || ((key.0 - best_key.0).abs() <= 0.5 && key.1 < best_key.1)
                }
            };
            if replace {
                best = Some((key, line1, line2));
            }
        }
        if let Some((_, l1, l2)) = best {
            return (l1, l2);
        }
    }

    // Single unbroken token: split near the middle by character count.
    let chars: Vec<char> = text.chars().collect();
    let mid = (chars.len() / 2).max(1);
    let l1: String = chars[..mid].iter().collect();
    let l2: String = chars[mid..].iter().collect();
    (l1, l2)
}

fn choose_layout(font: &FontVec, sanitized: &str) -> (f32, Vec<String>) {
    // 1. Single line from 78 px down to 48 px until it fits within 1000 px.
    for size in (TITLE_MIN_SINGLE_LINE_PX..=TITLE_BASE_FONT_PX).rev() {
        let px = size as f32;
        let measured = measure_line(font, sanitized, px);
        if fits_width(&measured) {
            return (px, vec![sanitized.to_string()]);
        }
    }

    // 2. Wrap into two balanced lines, starting at 48 px and shrinking only if still > 1000 px.
    let (line1, line2) = split_two_balanced_lines(font, sanitized, TITLE_MIN_SINGLE_LINE_PX as f32);
    let lines = if line2.is_empty() {
        vec![line1]
    } else {
        vec![line1, line2]
    };

    for size in (TITLE_MIN_MULTI_LINE_PX..=TITLE_MIN_SINGLE_LINE_PX).rev() {
        let px = size as f32;
        if lines
            .iter()
            .all(|line| fits_width(&measure_line(font, line, px)))
        {
            return (px, lines);
        }
    }

    (TITLE_MIN_MULTI_LINE_PX as f32, lines)
}

fn layout_outlined_glyphs(
    font: &FontVec,
    lines: &[String],
    font_px: f32,
    baselines: &[f32],
) -> Vec<ab_glyph::OutlinedGlyph> {
    let scale = PxScale::from(font_px);
    let scaled = font.as_scaled(scale);
    let mut outlined_all = Vec::new();

    for (line, &baseline_y) in lines.iter().zip(baselines.iter()) {
        let measured = measure_line(font, line, font_px);
        let offset_x = if measured.has_ink {
            ((TITLE_PNG_WIDTH as f32) - (measured.ink_min_x + measured.ink_max_x)) * 0.5
        } else {
            ((TITLE_PNG_WIDTH as f32) - measured.advance_width) * 0.5
        };

        let mut caret_x = offset_x;
        let mut prev: Option<GlyphId> = None;
        for ch in line.chars() {
            let gid = font.glyph_id(ch);
            if gid == GlyphId(0) {
                continue;
            }
            if let Some(prev_gid) = prev {
                caret_x += scaled.kern(prev_gid, gid);
            }
            let glyph = gid.with_scale_and_position(scale, point(caret_x, baseline_y));
            if let Some(outlined) = font.outline_glyph(glyph) {
                outlined_all.push(outlined);
            }
            caret_x += scaled.h_advance(gid);
            prev = Some(gid);
        }
    }

    outlined_all
}

/// Renders `raw_title` to a transparent 1080x336 RGBA PNG with bold Rubik (`wght=800`).
/// Returns `Ok(None)` when the title is empty (or contains no renderable characters).
pub fn render_title_png(raw_title: &str) -> Result<Option<RenderedTitle>> {
    let font = bold_rubik_font()?;
    render_title_with_font(font, raw_title)
}

/// Renders `raw_title` with a specific `FontVec` (useful for tests comparing weights).
pub fn render_title_with_font(font: &FontVec, raw_title: &str) -> Result<Option<RenderedTitle>> {
    let sanitized = sanitize_title_for_font(font, raw_title);
    if sanitized.is_empty() {
        return Ok(None);
    }

    let (font_px, lines) = choose_layout(font, &sanitized);
    let scale = PxScale::from(font_px);
    let scaled = font.as_scaled(scale);
    let line_height = (scaled.ascent() - scaled.descent() + scaled.line_gap()).max(font_px * 1.15);

    let mut baselines = if lines.len() == 2 {
        vec![TITLE_LAST_BASELINE_Y - line_height, TITLE_LAST_BASELINE_Y]
    } else {
        vec![TITLE_LAST_BASELINE_Y]
    };

    let mut outlined = layout_outlined_glyphs(font, &lines, font_px, &baselines);
    if outlined.is_empty() {
        return Ok(None);
    }

    // Guarantee nothing touches y >= 330: shift baselines up if any descender reaches y >= 330.
    let max_bottom = outlined
        .iter()
        .map(|g| g.px_bounds().max.y)
        .fold(f32::NEG_INFINITY, f32::max);
    let safe_max_y = (TITLE_SAFE_BOTTOM_LIMIT_Y - 1) as f32;
    if max_bottom > safe_max_y {
        let shift = (max_bottom - safe_max_y).ceil();
        for y in &mut baselines {
            *y -= shift;
        }
        outlined = layout_outlined_glyphs(font, &lines, font_px, &baselines);
    }

    let width = TITLE_PNG_WIDTH as usize;
    let height = TITLE_PNG_HEIGHT as usize;
    let mut rgba = vec![0u8; width * height * 4];
    let mut any_pixel = false;

    for glyph in &outlined {
        let bounds = glyph.px_bounds();
        let origin_x = bounds.min.x.floor() as i32;
        let origin_y = bounds.min.y.floor() as i32;
        glyph.draw(|gx, gy, coverage| {
            let cov = coverage.clamp(0.0, 1.0);
            if cov <= 0.0 {
                return;
            }
            let px = origin_x + gx as i32;
            let py = origin_y + gy as i32;
            if !(0..TITLE_PNG_WIDTH as i32).contains(&px)
                || !(0..TITLE_SAFE_BOTTOM_LIMIT_Y).contains(&py)
            {
                return;
            }
            let idx = ((py as usize) * width + (px as usize)) * 4;
            let dst_a = f32::from(rgba[idx + 3]) / 255.0;
            let out_a = cov + dst_a * (1.0 - cov);
            let out_a_u8 = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
            if out_a_u8 > 0 {
                rgba[idx] = 255;
                rgba[idx + 1] = 255;
                rgba[idx + 2] = 255;
                rgba[idx + 3] = out_a_u8;
                any_pixel = true;
            }
        });
    }

    if !any_pixel {
        return Ok(None);
    }

    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, TITLE_PNG_WIDTH, TITLE_PNG_HEIGHT);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| CoreError::Internal(format!("Başlık PNG başlığı yazılamadı: {e}")))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| CoreError::Internal(format!("Başlık PNG verisi yazılamadı: {e}")))?;
    }

    Ok(Some(RenderedTitle {
        width: TITLE_PNG_WIDTH,
        height: TITLE_PNG_HEIGHT,
        font_size_px: font_px,
        lines,
        baselines,
        png_bytes,
    }))
}

/// Renders `raw_title` and writes the PNG to `dest_path`.
/// Returns `Ok(true)` if a PNG was written, or `Ok(false)` if the title is empty.
pub async fn write_title_png(raw_title: &str, dest_path: &Path) -> Result<bool> {
    let Some(rendered) = render_title_png(raw_title)? else {
        return Ok(false);
    };
    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(dest_path, &rendered.png_bytes).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_rgba(png_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(png_bytes);
        let mut reader = decoder.read_info().expect("read png info");
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).expect("decode png frame");
        assert_eq!(info.color_type, png::ColorType::Rgba);
        buf.truncate(info.buffer_size());
        (info.width, info.height, buf)
    }

    fn ink_bounds(width: u32, height: u32, rgba: &[u8]) -> Option<(u32, u32, u32, u32, u64)> {
        let mut min_x = u32::MAX;
        let mut max_x = 0u32;
        let mut min_y = u32::MAX;
        let mut max_y = 0u32;
        let mut alpha_sum = 0u64;
        for y in 0..height {
            for x in 0..width {
                let idx = ((y * width + x) * 4) as usize;
                let a = rgba[idx + 3];
                if a > 0 {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                    alpha_sum += u64::from(a);
                }
            }
        }
        if alpha_sum == 0 {
            None
        } else {
            Some((min_x, max_x, min_y, max_y, alpha_sum))
        }
    }

    #[test]
    fn turkish_lowercasing_handles_dotted_and_dotless_i() {
        assert_eq!(turkish_lowercase("ISTANBUL"), "ıstanbul");
        assert_eq!(turkish_lowercase("İSTANBUL"), "istanbul");
        assert_eq!(turkish_lowercase("I\u{0307}STANBUL"), "istanbul");
        assert_eq!(turkish_lowercase("Iİ ŞĞÇÖÜ"), "ıi şğçöü");
        assert_eq!(turkish_lowercase("SIYAH GİYME İŞİ"), "sıyah giyme işi");
    }

    #[test]
    fn turkish_characters_have_real_glyphs_and_render_ink() {
        let font = bold_rubik_font().expect("load rubik bold");
        for ch in ['ı', 'İ', 'i', 'ş', 'ğ', 'ç', 'ö', 'ü'] {
            let gid = font.glyph_id(ch);
            assert_ne!(
                gid,
                GlyphId(0),
                "Rubik font must have a real glyph for '{ch}'"
            );
            let outlined = font.outline_glyph(
                gid.with_scale_and_position(PxScale::from(78.0), point(100.0, 200.0)),
            );
            assert!(
                outlined.is_some(),
                "Rubik glyph for '{ch}' must produce an outline"
            );
        }

        let rendered = render_title_png("ıİşğçöü").unwrap().expect("rendered");
        assert_eq!(rendered.lines, vec!["ıişğçöü"]);
        let (w, h, rgba) = decode_rgba(&rendered.png_bytes);
        let (_, _, _, max_y, alpha_sum) = ink_bounds(w, h, &rgba).expect("ink");
        assert!(alpha_sum > 10_000);
        assert!(
            max_y < 330,
            "descenders must not touch y >= 330 (got {max_y})"
        );
    }

    #[test]
    fn quotes_colon_percent_backslash_and_emoji_render_cleanly() {
        let raw = r#""siyah": 100% \ giyme işi 😂🔥"#;
        let sanitized = sanitize_title_text(raw).unwrap();
        assert_eq!(sanitized, r#""siyah": 100% \ giyme işi"#);
        assert!(!sanitized.contains('😂'));
        assert!(!sanitized.contains('🔥'));

        let rendered = render_title_png(raw).unwrap().expect("rendered png");
        let (w, h, rgba) = decode_rgba(&rendered.png_bytes);
        assert_eq!((w, h), (1080, 336));
        let (min_x, max_x, _, max_y, alpha_sum) = ink_bounds(w, h, &rgba).expect("ink");
        assert!(alpha_sum > 50_000);
        assert!(max_x - min_x < 1000);
        assert!(max_y < 330);

        // Emoji-only and whitespace-only titles produce None (no overlay)
        assert!(render_title_png("").unwrap().is_none());
        assert!(render_title_png("   ").unwrap().is_none());
        assert!(render_title_png("😂🔥💯").unwrap().is_none());
    }

    #[test]
    fn bold_wght_800_is_wider_and_heavier_than_default_light() {
        let light_font = load_rubik_font(None).expect("default light font");
        let bold_font = load_rubik_font(Some(800.0)).expect("bold 800 font");

        let sample = "siyah giyme işi";
        let light_m = measure_line(&light_font, sample, 78.0);
        let bold_m = measure_line(&bold_font, sample, 78.0);
        assert!(
            bold_m.advance_width > light_m.advance_width,
            "bold advance ({}) must be wider than light ({})",
            bold_m.advance_width,
            light_m.advance_width
        );
        assert!(
            bold_m.visual_width() > light_m.visual_width(),
            "bold visual width ({}) must be wider than light ({})",
            bold_m.visual_width(),
            light_m.visual_width()
        );

        let light_png = render_title_with_font(&light_font, sample)
            .unwrap()
            .unwrap();
        let bold_png = render_title_with_font(&bold_font, sample).unwrap().unwrap();
        let (lw, lh, lrgba) = decode_rgba(&light_png.png_bytes);
        let (bw, bh, brgba) = decode_rgba(&bold_png.png_bytes);
        let (_, _, _, _, light_ink) = ink_bounds(lw, lh, &lrgba).unwrap();
        let (_, _, _, _, bold_ink) = ink_bounds(bw, bh, &brgba).unwrap();
        assert!(
            bold_ink > light_ink * 12 / 10,
            "bold ink ({bold_ink}) should be substantially heavier than light ({light_ink})"
        );
    }

    #[test]
    fn long_titles_shrink_wrap_to_two_balanced_lines_and_stay_within_1000px() {
        let short = render_title_png("ruhum 50 kanka").unwrap().unwrap();
        assert_eq!(short.lines.len(), 1);
        assert_eq!(short.font_size_px, 78.0);
        assert_eq!(short.baselines, vec![306.0]);

        let medium = render_title_png("gerçeklerin yüzümüze vuruş şekli")
            .unwrap()
            .unwrap();
        let (mw, mh, mrgba) = decode_rgba(&medium.png_bytes);
        let (m_min_x, m_max_x, _, m_max_y, _) = ink_bounds(mw, mh, &mrgba).unwrap();
        assert!(
            m_max_x - m_min_x < 1000,
            "medium width {} > 1000",
            m_max_x - m_min_x + 1
        );
        assert!(m_max_y < 330);

        let long = render_title_png(
            "her şeye bir şey bulma işi ve makarnayı abartma işi gerçekten çok komik",
        )
        .unwrap()
        .unwrap();
        assert_eq!(long.lines.len(), 2, "long title should wrap into 2 lines");
        assert!(long.font_size_px <= 48.0);
        let (lw, lh, lrgba) = decode_rgba(&long.png_bytes);
        let (l_min_x, l_max_x, l_min_y, l_max_y, _) = ink_bounds(lw, lh, &lrgba).unwrap();
        let span = l_max_x - l_min_x + 1;
        assert!(span <= 1000, "long title span {span} exceeds 1000 px");
        assert!(l_min_y < 306);
        assert!(
            l_max_y < 330,
            "long title bottom pixel {l_max_y} must stay < 330"
        );
        // Check horizontal centering (left margin and right margin roughly equal)
        let left_margin = l_min_x as i32;
        let right_margin = (1079 - l_max_x) as i32;
        assert!(
            (left_margin - right_margin).abs() <= 4,
            "expected centered title, left_margin={left_margin}, right_margin={right_margin}"
        );
    }
}
