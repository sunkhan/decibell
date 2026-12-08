//! Decibell's design tokens for the native GPUI client.
//!
//! - [`Palette`]: every design token of one theme (`PURE_BLACK` and `PURE_BLACK_OLED`).
//! - [`scaled`]: the type scale at the user's text size and list density (Settings → Appearance).
//! - [`scopes`]: component-local tokens (`.image-viewer`, `.picture-editor`, `.dsel-menu`, `.theme-preview`).
//! - [`tailwind`]: Tailwind's default spacing, type scale, and easing constants.
//!
//! # Fonts
//!
//! Both Pure Black themes use two bundled families: `"IBM Plex Sans"` (UI and prose) and
//! `"JetBrains Mono"` (code, fingerprints, `<kbd>`), four static weights 400–700 each.

use std::fmt;
use std::str::FromStr;

mod native;
mod tokens;

pub use native::{PURE_BLACK, PURE_BLACK_OLED, SyntaxColors, ThemeChromeStyle};
pub use tokens::*;

/// An sRGB colour with straight (not premultiplied) alpha, as `0xRRGGBBAA` — the layout of gpui's `rgba(u32)`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Color(pub u32);

impl Color {
    pub const TRANSPARENT: Color = Color(0);
    pub const BLACK: Color = Color(0x0000_00ff);
    pub const WHITE: Color = Color(0xffff_ffff);

    pub const fn from_rgba8(r: u8, g: u8, b: u8, a: u8) -> Color {
        Color((r as u32) << 24 | (g as u32) << 16 | (b as u32) << 8 | a as u32)
    }
    /// An opaque colour from `0xRRGGBB` (CSS `#rrggbb`).
    pub const fn from_rgb(rgb: u32) -> Color {
        Color(rgb << 8 | 0xff)
    }
    pub const fn r(self) -> u8 {
        (self.0 >> 24) as u8
    }
    pub const fn g(self) -> u8 {
        (self.0 >> 16) as u8
    }
    pub const fn b(self) -> u8 {
        (self.0 >> 8) as u8
    }
    pub const fn a(self) -> u8 {
        self.0 as u8
    }
    /// Alpha as 0–1.
    pub const fn alpha(self) -> f32 {
        self.a() as f32 / 255.0
    }
    /// The same colour at `alpha` (0–1, clamped; NaN reads as 0), rounded to 8 bits.
    pub const fn with_alpha(self, alpha: f32) -> Color {
        Color((self.0 & 0xffff_ff00) | unit_to_u8(alpha) as u32)
    }
    /// The alpha multiplied by `factor`. `color-mix(in srgb, c p%, transparent)` is `c.scale_alpha(p)` in any space.
    pub const fn scale_alpha(self, factor: f32) -> Color {
        self.with_alpha(self.alpha() * factor)
    }
    /// `[r, g, b, a]` in 0–1 (gpui's `Rgba`).
    pub const fn to_rgba_f32(self) -> [f32; 4] {
        [
            self.r() as f32 / 255.0,
            self.g() as f32 / 255.0,
            self.b() as f32 / 255.0,
            self.alpha(),
        ]
    }
    /// `[h, s, l, a]`, each in 0–1 (gpui's `Hsla` / `hsla(h, s, l, a)`: hue as a fraction of a turn).
    pub fn to_hsla(self) -> [f32; 4] {
        let [r, g, b, a] = self.to_rgba_f32().map(|c| c as f64);
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let l = (max + min) / 2.0;
        let d = max - min;
        if d == 0.0 {
            return [0.0, 0.0, l as f32, a as f32];
        }
        let s = if l > 0.5 {
            d / (2.0 - max - min)
        } else {
            d / (max + min)
        };
        let h = if max == r {
            ((g - b) / d).rem_euclid(6.0)
        } else if max == g {
            (b - r) / d + 2.0
        } else {
            (r - g) / d + 4.0
        } / 6.0;
        [h as f32, s as f32, l as f32, a as f32]
    }
    /// CSS `color-mix(in srgb, self <weight×100>%, other)`: premultiplied interpolation in sRGB, rounded to 8 bits.
    /// `weight` is clamped to 0–1.
    pub fn mix(self, other: Color, weight: f32) -> Color {
        let p = (weight as f64).clamp(0.0, 1.0);
        let q = 1.0 - p;
        let [r1, g1, b1, a1] = self.to_rgba_f32().map(|c| c as f64);
        let [r2, g2, b2, a2] = other.to_rgba_f32().map(|c| c as f64);
        let alpha = a1 * p + a2 * q;
        if alpha == 0.0 {
            return Color::TRANSPARENT;
        }
        let ch = |c1: f64, c2: f64| {
            ((c1 * a1 * p + c2 * a2 * q) / alpha * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Color::from_rgba8(
            ch(r1, r2),
            ch(g1, g2),
            ch(b1, b2),
            (alpha * 255.0).round().clamp(0.0, 255.0) as u8,
        )
    }
}

const fn unit_to_u8(x: f32) -> u8 {
    if x.is_nan() || x <= 0.0 {
        0
    } else if x >= 1.0 {
        255
    } else {
        (x * 255.0 + 0.5) as u8
    }
}

impl fmt::Debug for Color {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:08x}", self.0)
    }
}

impl fmt::Display for Color {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:08x}", self.0)
    }
}

/// One layer of a CSS `box-shadow`. Lengths in px; `blur` is the CSS blur radius (a Gaussian of σ = blur / 2).
/// A token's layers are listed as in CSS: the first paints on top.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShadowLayer {
    pub x: f32,
    pub y: f32,
    pub blur: f32,
    pub spread: f32,
    pub color: Color,
    pub inset: bool,
}

/// One CSS `filter` function.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FilterFn {
    /// `blur(px)`
    Blur(f32),
    /// `saturate(n)` (1 = unchanged)
    Saturate(f32),
    /// `brightness(n)` (1 = unchanged)
    Brightness(f32),
}

/// A CSS timing function.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Easing {
    /// `cubic-bezier(x1, y1, x2, y2)`
    CubicBezier(f32, f32, f32, f32),
}

/// A token's value, as [`Palette::tokens`] lists them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TokenValue {
    Color(Color),
    /// px, em, a unitless number, a fraction, or ms.
    Number(f32),
    /// A bundled font family name.
    Family(&'static str),
    Shadow(&'static [ShadowLayer]),
    Filter(&'static [FilterFn]),
    Easing(Easing),
}

/// A theme, as the settings file stores it (`theme: "pure-black"`).
/// The order is Settings → Appearance's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ThemeId {
    #[default]
    PureBlack,
    PureBlackOled,
}

impl ThemeId {
    pub const ALL: [ThemeId; 2] = [ThemeId::PureBlack, ThemeId::PureBlackOled];

    pub const fn index(self) -> usize {
        self as usize
    }

    /// The theme id, which is also the persisted setting value.
    pub const fn as_str(self) -> &'static str {
        match self {
            ThemeId::PureBlack => "pure-black",
            ThemeId::PureBlackOled => "pure-black-oled",
        }
    }

    /// A persisted setting value; anything unknown or removed falls back to the default theme.
    pub fn from_setting(value: &str) -> ThemeId {
        value.parse().unwrap_or_default()
    }

    /// The name Settings → Appearance shows.
    pub const fn display_name(self) -> &'static str {
        match self {
            ThemeId::PureBlack => "Pure Black",
            ThemeId::PureBlackOled => "Pure Black (OLED)",
        }
    }

    pub const fn palette(self) -> &'static Palette {
        match self {
            ThemeId::PureBlack => &native::PURE_BLACK,
            ThemeId::PureBlackOled => &native::PURE_BLACK_OLED,
        }
    }

    pub const fn scopes(self) -> &'static Scopes {
        match self {
            ThemeId::PureBlack => &native::PURE_BLACK_SCOPES,
            ThemeId::PureBlackOled => &native::PURE_BLACK_OLED_SCOPES,
        }
    }

    /// GPUI chrome styling parameters for this theme.
    pub const fn chrome_style(self) -> ThemeChromeStyle {
        match self {
            ThemeId::PureBlack => native::PURE_BLACK_STYLE,
            ThemeId::PureBlackOled => native::PURE_BLACK_OLED_STYLE,
        }
    }
}

/// An id that is not one of the known themes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownTheme(pub String);

impl fmt::Display for UnknownTheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown theme {:?}", self.0)
    }
}

impl std::error::Error for UnknownTheme {}

impl FromStr for ThemeId {
    type Err = UnknownTheme;
    fn from_str(s: &str) -> Result<ThemeId, UnknownTheme> {
        ThemeId::ALL
            .into_iter()
            .find(|t| t.as_str() == s)
            .ok_or_else(|| UnknownTheme(s.to_owned()))
    }
}

impl fmt::Display for ThemeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The theme's palette.
pub const fn palette(id: ThemeId) -> &'static Palette {
    id.palette()
}

/// The theme's component-local scopes.
pub const fn scopes(id: ThemeId) -> &'static Scopes {
    id.scopes()
}

/// The persisted text size: 0, negative or NaN is the default; otherwise snapped to the 0.5 px grid and clamped to 11–17.
pub fn clamp_text_size_px(value: f32) -> f32 {
    if value.is_nan() || value <= 0.0 || value.is_infinite() {
        return DEFAULT_TEXT_SIZE_PX;
    }
    let step = TEXT_SIZE_STEP_PX as f64;
    let snapped = js_round(value as f64 / step) * step;
    snapped.clamp(TEXT_SIZE_MIN_PX as f64, TEXT_SIZE_MAX_PX as f64) as f32
}

/// The persisted list density: clamped, then rounded to 2 dp.
pub fn clamp_row_scale(value: f32) -> f32 {
    if !value.is_finite() {
        return DEFAULT_ROW_SCALE;
    }
    let clamped = (value as f64).clamp(ROW_SCALE_MIN as f64, ROW_SCALE_MAX as f64);
    (js_round(clamped * 100.0) / 100.0) as f32
}

/// JavaScript's `Math.round`: halves go towards +∞.
fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// A CSS `<rounding-strategy>` for [`css_round`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundingStrategy {
    /// `round(a, b)` / `round(nearest, a, b)`: ties go to the upper multiple (towards +∞).
    Nearest,
    /// `round(up, a, b)`: the multiple towards +∞.
    Up,
    /// `round(down, a, b)`: the multiple towards −∞.
    Down,
    /// `round(to-zero, a, b)`.
    ToZero,
}

/// CSS `round(<strategy>, a, b)`: `a` rounded to a multiple of `b` (in f64).
pub fn css_round(strategy: RoundingStrategy, a: f64, b: f64) -> f64 {
    if b == 0.0 || a.is_nan() || b.is_nan() {
        return f64::NAN;
    }
    let b = b.abs();
    if a % b == 0.0 {
        return a;
    }
    let lower = (a / b).floor() * b;
    let upper = lower + b;
    match strategy {
        RoundingStrategy::Up => upper,
        RoundingStrategy::Down => lower,
        RoundingStrategy::ToZero => {
            if a < 0.0 {
                upper
            } else {
                lower
            }
        }
        RoundingStrategy::Nearest => {
            if (a - lower).abs() < (upper - a).abs() {
                lower
            } else {
                upper
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAMILIES: [&str; 2] = ["IBM Plex Sans", "JetBrains Mono"];

    fn all_palettes() -> Vec<(&'static str, &'static Palette)> {
        ThemeId::ALL
            .into_iter()
            .map(|id| (id.as_str(), id.palette()))
            .collect()
    }

    #[test]
    fn every_theme_resolves_every_field() {
        let reference: Vec<&str> = PURE_BLACK.tokens().iter().map(|t| t.0).collect();
        let unique: std::collections::HashSet<_> = reference.iter().collect();
        assert_eq!(unique.len(), reference.len(), "duplicate token names");
        assert!(reference.len() > 150, "only {} tokens", reference.len());
        for (name, p) in all_palettes() {
            let tokens = p.tokens();
            assert_eq!(
                tokens.iter().map(|t| t.0).collect::<Vec<_>>(),
                reference,
                "{name}"
            );
            for (css, v) in tokens {
                match v {
                    TokenValue::Number(n) => assert!(n.is_finite(), "{name} {css} = {n}"),
                    TokenValue::Family(f) => assert!(FAMILIES.contains(&f), "{name} {css} = {f:?}"),
                    TokenValue::Shadow(layers) => {
                        assert!(!layers.is_empty(), "{name} {css}: no layers");
                        for l in layers {
                            assert!(
                                [l.x, l.y, l.blur, l.spread].iter().all(|x| x.is_finite()),
                                "{name} {css}"
                            );
                            assert!(l.blur >= 0.0 && l.color.a() > 0, "{name} {css}: {l:?}");
                        }
                    }
                    TokenValue::Filter(f) => assert!(!f.is_empty(), "{name} {css}"),
                    TokenValue::Color(_) | TokenValue::Easing(_) => {}
                }
            }
        }
    }

    #[test]
    fn theme_ids_and_fallbacks() {
        for (i, id) in ThemeId::ALL.into_iter().enumerate() {
            assert_eq!(id.index(), i);
            assert_eq!(id.as_str().parse::<ThemeId>(), Ok(id));
        }
        assert_eq!(ThemeId::default(), ThemeId::PureBlack);
        assert_eq!(ThemeId::PureBlack.display_name(), "Pure Black");
        assert_eq!(ThemeId::PureBlackOled.display_name(), "Pure Black (OLED)");
        assert_eq!(
            ThemeId::from_setting("pure-black-oled"),
            ThemeId::PureBlackOled
        );
        // Removed / unknown themes fall back to the default (Pure Black).
        for removed in [
            "nocturne",
            "matinee",
            "graphite",
            "graphite-light",
            "console",
            "console-light",
            "console-split",
            "solarized",
            "",
        ] {
            assert_eq!(ThemeId::from_setting(removed), ThemeId::PureBlack, "{removed}");
            assert!(removed.parse::<ThemeId>().is_err(), "{removed}");
        }
    }

    #[test]
    fn all_themes_are_dark() {
        for id in ThemeId::ALL {
            let l = id.palette().color_bg_mid.to_hsla()[2];
            assert!(l < 0.5, "{id}: bg-mid lightness {l}");
        }
    }

    fn rgb(hex: u32) -> Color {
        Color::from_rgb(hex)
    }

    #[test]
    fn scope_color_mix_agrees_with_color_mix() {
        for id in ThemeId::ALL {
            let p = id.palette();
            let e = &id.scopes().picture_editor;
            assert_eq!(
                e.crop_veil,
                p.color_bg_darkest.mix(Color::TRANSPARENT, 0.78),
                "{id}"
            );
            assert_eq!(
                e.crop_corner,
                p.color_bg_darkest.mix(Color::TRANSPARENT, 0.42),
                "{id}"
            );
            assert_eq!(
                e.crop_edge,
                p.color_text_primary.mix(Color::TRANSPARENT, 0.80),
                "{id}"
            );
            assert_eq!(e.crop_grid, p.color_text_primary.scale_alpha(0.30), "{id}");
        }
    }

    #[test]
    fn scaled_at_the_default_and_the_extremes() {
        let close = |a: f32, b: f64| (a as f64 - b).abs() < 1e-5;
        let s = scaled(&PURE_BLACK, DEFAULT_TEXT_SIZE_PX, DEFAULT_ROW_SCALE);
        assert_eq!(
            (s.ui_text_scale, s.text_title, s.text_body, s.text_section),
            (1.0, 16.0, 14.5, 11.0)
        );
        assert_eq!(
            (s.text_meta, s.text_micro, s.list_row_avatar_scale),
            (11.5, 11.0, 1.0)
        );
        assert!(close(s.text_reply, 13.05));
        assert_eq!(s.text_reply_line_height, 18.0); // round(up, 13.05 × 1.375 = 17.94375, 1px)
        let s = scaled(&PURE_BLACK, 11.0, 0.85);
        assert!(
            close(s.text_title, 16.0 * 11.0 / 14.5) && close(s.text_section, 11.0 * 11.0 / 14.5)
        );
        assert!(close(s.text_body, 11.0) && close(s.text_reply, 9.9));
        assert_eq!(s.text_reply_line_height, 14.0); // 13.6125 → 14
        assert_eq!(s.list_row_avatar_scale, 0.85);
        let s = scaled(&PURE_BLACK_OLED, 17.0, 1.3);
        assert!(
            close(s.text_body, 17.0)
                && close(s.text_reply, 15.3)
                && close(s.text_title, 16.0 * 17.0 / 14.5)
        );
        assert_eq!(s.text_reply_line_height, 22.0); // 21.0375 → 22
        for id in ThemeId::ALL {
            assert_eq!(
                scaled(id.palette(), 16.5, 1.0).text_reply_line_height,
                21.0,
                "{id}"
            );
        }
    }

    #[test]
    fn css_round_semantics() {
        use RoundingStrategy::*;
        assert_eq!(css_round(Up, 17.94375, 1.0), 18.0);
        assert_eq!(css_round(Up, 18.0, 1.0), 18.0);
        assert_eq!(css_round(Down, 17.9, 1.0), 17.0);
        assert_eq!(css_round(Nearest, 2.5, 1.0), 3.0);
        assert_eq!(css_round(Nearest, -2.5, 1.0), -2.0); // ties towards +∞, unlike f64::round
        assert_eq!(css_round(Nearest, 2.4, 1.0), 2.0);
        assert_eq!(css_round(ToZero, -2.7, 1.0), -2.0);
        assert_eq!(css_round(Nearest, 7.0, 4.0), 8.0);
        assert!(css_round(Up, 1.0, 0.0).is_nan());
    }

    #[test]
    fn settings_clamps_follow_ui_store() {
        assert_eq!(clamp_text_size_px(0.0), 14.5);
        assert_eq!(clamp_text_size_px(f32::NAN), 14.5);
        assert_eq!(clamp_text_size_px(14.2), 14.0);
        assert_eq!(clamp_text_size_px(14.25), 14.5); // Math.round(28.5) = 29
        assert_eq!(clamp_text_size_px(30.0), 17.0);
        assert_eq!(clamp_text_size_px(3.0), 11.0);
        assert_eq!(clamp_row_scale(1.050_000_1), 1.05);
        assert_eq!(clamp_row_scale(2.0), 1.3);
        assert_eq!(clamp_row_scale(0.1), 0.85);
        assert_eq!(clamp_row_scale(f32::INFINITY), 1.0);
        assert_eq!(
            (TEXT_SIZE_MIN_PX, TEXT_SIZE_MAX_PX, TEXT_SIZE_STEP_PX),
            (11.0, 17.0, 0.5)
        );
        assert_eq!(
            (
                ROW_SCALE_MIN,
                ROW_SCALE_MAX,
                ROW_SCALE_STEP,
                DEFAULT_ROW_SCALE
            ),
            (0.85, 1.3, 0.05, 1.0)
        );
        assert!(ThemeId::ALL
            .iter()
            .all(|id| id.palette().ui_text_size_default == DEFAULT_TEXT_SIZE_PX));
    }

    #[test]
    fn color_conversions() {
        let c = Color(0x1122_3344);
        assert_eq!((c.r(), c.g(), c.b(), c.a()), (0x11, 0x22, 0x33, 0x44));
        assert_eq!(Color::from_rgba8(0x11, 0x22, 0x33, 0x44), c);
        assert_eq!(Color::from_rgb(0xe8b966), Color(0xe8b9_66ff));
        assert_eq!(c.with_alpha(0.5), Color(0x1122_3380)); // 127.5 → 128
        assert_eq!(c.with_alpha(2.0), Color(0x1122_33ff));
        assert_eq!(c.with_alpha(f32::NAN), Color(0x1122_3300));
        assert_eq!(Color::WHITE.scale_alpha(0.5), Color(0xffff_ff80));
        assert_eq!(
            c.to_rgba_f32(),
            [17.0 / 255.0, 34.0 / 255.0, 51.0 / 255.0, 68.0 / 255.0]
        );
        assert_eq!(rgb(0xff0000).to_hsla(), [0.0, 1.0, 0.5, 1.0]);
        let [h, s, l, a] = rgb(0x00ff00).to_hsla();
        assert!((h - 1.0 / 3.0).abs() < 1e-6 && s == 1.0 && l == 0.5 && a == 1.0);
        assert_eq!(rgb(0x808080).to_hsla(), [0.0, 0.0, 128.0 / 255.0, 1.0]);
        let [h, s, l, _] = rgb(0xe8b966).to_hsla();
        assert!(
            (h * 360.0 - 38.3077).abs() < 1e-3
                && (s - 0.738636).abs() < 1e-5
                && (l - 0.654902).abs() < 1e-5
        );
        assert_eq!(rgb(0xff0000).mix(rgb(0x0000ff), 0.5), Color(0x8000_80ff));
        assert_eq!(
            Color::TRANSPARENT.mix(Color::TRANSPARENT, 0.3),
            Color::TRANSPARENT
        );
        assert_eq!(format!("{:?}", c), "#11223344");
    }

    #[test]
    fn info_is_apart_from_warning() {
        let hue = |c: Color| -> f64 {
            let (r, g, b) = (c.r() as f64 / 255.0, c.g() as f64 / 255.0, c.b() as f64 / 255.0);
            let max = r.max(g).max(b);
            let min = r.min(g).min(b);
            let d = max - min;
            if d == 0.0 {
                return 0.0;
            }
            let h = if max == r {
                ((g - b) / d).rem_euclid(6.0)
            } else if max == g {
                (b - r) / d + 2.0
            } else {
                (r - g) / d + 4.0
            };
            h * 60.0
        };
        for id in ThemeId::ALL {
            let p = id.palette();
            let diff = (hue(p.color_accent_bright) - hue(p.color_warning)).abs();
            let dist = diff.min(360.0 - diff);
            assert!(
                dist >= 60.0,
                "{id}: info ({}) and warning ({}) hues are only {dist:.1}° apart",
                p.color_accent_bright,
                p.color_warning
            );
        }
    }
}
