//! Theme token structs, scale calculations, component scopes, and Tailwind layout constants.

use crate::{Color, FilterFn, ShadowLayer};

/// Every design token of one theme. Field names match the `--*` design tokens snake-cased.
#[derive(Debug, Clone, PartialEq)]
pub struct Palette {
    pub color_bg_darkest: Color,
    pub color_bg_dark: Color,
    pub color_bg_mid: Color,
    pub color_bg_light: Color,
    pub color_bg_lighter: Color,
    pub color_bg_surface: Color,
    pub color_bg_titlebar: Color,
    pub color_bg_primary: Color,
    pub color_bg_secondary: Color,
    pub color_bg_tertiary: Color,
    pub color_bg_input: Color,
    pub color_bg_dmbar: Color,
    pub color_border: Color,
    pub color_border_divider: Color,
    pub color_accent: Color,
    pub color_accent_bright: Color,
    pub color_accent_hover: Color,
    pub color_accent_pressed: Color,
    pub color_accent_soft: Color,
    pub color_accent_mid: Color,
    pub color_on_accent: Color,
    pub color_success: Color,
    pub color_warning: Color,
    pub color_error: Color,
    pub color_danger: Color,
    pub color_on_error: Color,
    pub color_live: Color,
    pub color_text_primary: Color,
    pub color_text_bright: Color,
    pub color_text_secondary: Color,
    pub color_text_muted: Color,
    pub color_text_faint: Color,
    pub color_surface_hover: Color,
    pub color_surface_active: Color,
    pub color_row_hover: Color,
    pub radius_sm: f32,
    pub radius_md: f32,
    pub radius_lg: f32,
    pub radius_xl: f32,
    pub shadow_raised: &'static [ShadowLayer],
    pub shadow_float: &'static [ShadowLayer],
    pub shadow_modal: &'static [ShadowLayer],
    pub shadow_ring: &'static [ShadowLayer],
    pub shadow_glow: &'static [ShadowLayer],
    pub default_transition_duration: f32,
    pub font_sans: &'static str,
    pub font_meta: &'static str,
    pub font_mono: &'static str,
    pub font_channel: &'static str,
    pub font_display: &'static str,
    pub font_section: &'static str,
    pub font_tile: &'static str,
    pub leading_body: f32,
    pub tracking_title: f32,
    pub tracking_section: f32,
    pub tracking_wordmark: f32,
    pub font_weight_emphasis: f32,
    pub ui_text_size_default: f32,
    pub t_live: Color,
    pub tile_tint: f32,
    pub t_font_tile: &'static str,
    pub t_font_section: &'static str,
    pub t_ls_body: f32,
    pub font_stack_ui: &'static str,
    pub font_stack_jetbrains: &'static str,
    pub color_av_fg: Color,
    pub color_av_1: Color,
    pub color_av_2: Color,
    pub color_av_3: Color,
    pub color_av_4: Color,
    pub color_av_5: Color,
    pub color_av_6: Color,
    pub color_av_7: Color,
    pub color_av_8: Color,
    pub color_name_1: Color,
    pub color_name_2: Color,
    pub color_name_3: Color,
    pub color_name_4: Color,
    pub color_name_5: Color,
    pub color_name_6: Color,
    pub color_name_7: Color,
    pub color_name_8: Color,
    pub t_chrome: Color,
    pub t_sidebar: Color,
    pub t_content: Color,
    pub t_raised: Color,
    pub t_high: Color,
    pub t_surface: Color,
    pub t_input: Color,
    pub t_border: Color,
    pub t_divider: Color,
    pub t_surface_hover: Color,
    pub t_surface_active: Color,
    pub t_row_hover: Color,
    pub t_accent: Color,
    pub t_accent_bright: Color,
    pub t_accent_hover: Color,
    pub t_accent_pressed: Color,
    pub t_accent_soft: Color,
    pub t_accent_mid: Color,
    pub t_on_accent: Color,
    pub t_success: Color,
    pub t_warning: Color,
    pub t_error: Color,
    pub t_on_error: Color,
    pub t_tile_tint: f32,
    pub t_text_primary: Color,
    pub t_text_bright: Color,
    pub t_text_secondary: Color,
    pub t_text_muted: Color,
    pub t_text_faint: Color,
    pub t_radius_sm: f32,
    pub t_radius_md: f32,
    pub t_radius_lg: f32,
    pub t_radius_xl: f32,
    pub t_shadow_raised: &'static [ShadowLayer],
    pub t_shadow_float: &'static [ShadowLayer],
    pub t_shadow_modal: &'static [ShadowLayer],
    pub t_shadow_ring: &'static [ShadowLayer],
    pub t_shadow_glow: &'static [ShadowLayer],
    pub t_scrollbar: Color,
    pub t_scrollbar_hover: Color,
    pub t_font_ui: &'static str,
    pub t_font_meta: &'static str,
    pub t_font_code: &'static str,
    pub t_font_channel: &'static str,
    pub t_font_display: &'static str,
    pub t_fs_title: f32,
    pub t_fs_body_n: f32,
    pub t_lh_body: f32,
    pub t_fs_body: f32,
    pub t_fs_sender: f32,
    pub t_fs_channel: f32,
    pub t_fs_member: f32,
    pub t_fs_section: f32,
    pub t_fs_meta: f32,
    pub t_fs_micro: f32,
    pub t_ls_title: f32,
    pub t_ls_section: f32,
    pub t_ls_wordmark: f32,
    pub t_fw_emphasis: f32,
    /// `--radius-avatar` (px).
    pub radius_avatar: f32,
    pub t_av_fg: Color,
    pub t_av_1: Color,
    pub t_av_2: Color,
    pub t_av_3: Color,
    pub t_av_4: Color,
    pub t_av_5: Color,
    pub t_av_6: Color,
    pub t_av_7: Color,
    pub t_av_8: Color,
    pub t_name_1: Color,
    pub t_name_2: Color,
    pub t_name_3: Color,
    pub t_name_4: Color,
    pub t_name_5: Color,
    pub t_name_6: Color,
    pub t_name_7: Color,
    pub t_name_8: Color,
}

/// Text size: the message body's size in px; every role of the type scale follows it.
pub const TEXT_SIZE_MIN_PX: f32 = 11.0;
pub const TEXT_SIZE_MAX_PX: f32 = 17.0;
pub const TEXT_SIZE_STEP_PX: f32 = 0.5;
pub const DEFAULT_TEXT_SIZE_PX: f32 = 14.5;

/// List density: a multiplier on list-row padding, gaps and avatars.
pub const ROW_SCALE_MIN: f32 = 0.85;
pub const ROW_SCALE_MAX: f32 = 1.3;
pub const ROW_SCALE_STEP: f32 = 0.05;
pub const DEFAULT_ROW_SCALE: f32 = 1.0;

/// The tokens that follow Settings → Appearance (`--ui-text-size-n`, `--ui-row-scale`), from [`scaled`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scaled {
    pub ui_text_scale: f32,
    pub text_title: f32,
    pub text_body: f32,
    pub text_sender: f32,
    pub text_channel: f32,
    pub text_member: f32,
    pub text_section: f32,
    pub text_meta: f32,
    pub text_reply: f32,
    pub text_reply_line_height: f32,
    pub text_micro: f32,
    pub list_row_avatar_scale: f32,
}

/// The runtime-dependent tokens of `p` at a text size (px, e.g. [`DEFAULT_TEXT_SIZE_PX`]) and a list density
/// (e.g. [`DEFAULT_ROW_SCALE`]), evaluated in f64 and stored as f32.
pub fn scaled(p: &Palette, text_size_n: f32, row_scale: f32) -> Scaled {
    let text_size_n = text_size_n as f64;
    let row_scale = row_scale as f64;
    let ui_text_scale = text_size_n / (p.t_fs_body_n as f64);
    let text_title = (p.t_fs_title as f64) * ui_text_scale;
    let text_body = (p.t_fs_body as f64) * ui_text_scale;
    let text_sender = (p.t_fs_sender as f64) * ui_text_scale;
    let text_channel = (p.t_fs_channel as f64) * ui_text_scale;
    let text_member = (p.t_fs_member as f64) * ui_text_scale;
    let text_section = (p.t_fs_section as f64) * ui_text_scale;
    let text_meta = (p.t_fs_meta as f64) * ui_text_scale;
    let text_reply = ((p.t_fs_body as f64) * 0.9_f64) * ui_text_scale;
    let text_reply_line_height = crate::css_round(
        crate::RoundingStrategy::Up,
        (((p.t_fs_body as f64) * 0.9_f64) * ui_text_scale) * 1.375_f64,
        1.0_f64,
    );
    let text_micro = (p.t_fs_micro as f64) * ui_text_scale;
    let list_row_avatar_scale = row_scale;
    Scaled {
        ui_text_scale: ui_text_scale as f32,
        text_title: text_title as f32,
        text_body: text_body as f32,
        text_sender: text_sender as f32,
        text_channel: text_channel as f32,
        text_member: text_member as f32,
        text_section: text_section as f32,
        text_meta: text_meta as f32,
        text_reply: text_reply as f32,
        text_reply_line_height: text_reply_line_height as f32,
        text_micro: text_micro as f32,
        list_row_avatar_scale: list_row_avatar_scale as f32,
    }
}

/// `.image-viewer` scope tokens.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageViewerScope {
    pub viewer_stage: Color,
    pub viewer_wash: f32,
    pub viewer_wash_filter: &'static [FilterFn],
}

/// `.picture-editor` scope tokens.
#[derive(Debug, Clone, PartialEq)]
pub struct PictureEditorScope {
    pub crop_veil: Color,
    pub crop_corner: Color,
    pub crop_edge: Color,
    pub crop_grid: Color,
}

/// `.dsel-menu[data-side="above"]` scope tokens.
#[derive(Debug, Clone, PartialEq)]
pub struct DselMenuAboveScope {
    pub dsel_dy: f32,
}

/// Settings → Appearance theme card preview tokens.
#[derive(Debug, Clone, PartialEq)]
pub struct ThemePreviewScope {
    pub color_bg_darkest: Color,
    pub color_bg_dark: Color,
    pub color_bg_mid: Color,
    pub color_bg_light: Color,
    pub color_accent: Color,
    pub color_border_divider: Color,
    pub color_text_secondary: Color,
    pub color_text_muted: Color,
}

/// Component-local scopes for one theme.
#[derive(Debug, Clone, PartialEq)]
pub struct Scopes {
    pub image_viewer: ImageViewerScope,
    pub picture_editor: PictureEditorScope,
    pub dsel_menu_above: DselMenuAboveScope,
    pub theme_preview: ThemePreviewScope,
}

impl Palette {
    /// Every token as (CSS name, value), in declaration order.
    pub fn tokens(&self) -> Vec<(&'static str, crate::TokenValue)> {
        use crate::TokenValue as V;
        vec![
            ("--color-bg-darkest", V::Color(self.color_bg_darkest)),
            ("--color-bg-dark", V::Color(self.color_bg_dark)),
            ("--color-bg-mid", V::Color(self.color_bg_mid)),
            ("--color-bg-light", V::Color(self.color_bg_light)),
            ("--color-bg-lighter", V::Color(self.color_bg_lighter)),
            ("--color-bg-surface", V::Color(self.color_bg_surface)),
            ("--color-bg-titlebar", V::Color(self.color_bg_titlebar)),
            ("--color-bg-primary", V::Color(self.color_bg_primary)),
            ("--color-bg-secondary", V::Color(self.color_bg_secondary)),
            ("--color-bg-tertiary", V::Color(self.color_bg_tertiary)),
            ("--color-bg-input", V::Color(self.color_bg_input)),
            ("--color-bg-dmbar", V::Color(self.color_bg_dmbar)),
            ("--color-border", V::Color(self.color_border)),
            ("--color-border-divider", V::Color(self.color_border_divider)),
            ("--color-accent", V::Color(self.color_accent)),
            ("--color-accent-bright", V::Color(self.color_accent_bright)),
            ("--color-accent-hover", V::Color(self.color_accent_hover)),
            ("--color-accent-pressed", V::Color(self.color_accent_pressed)),
            ("--color-accent-soft", V::Color(self.color_accent_soft)),
            ("--color-accent-mid", V::Color(self.color_accent_mid)),
            ("--color-on-accent", V::Color(self.color_on_accent)),
            ("--color-success", V::Color(self.color_success)),
            ("--color-warning", V::Color(self.color_warning)),
            ("--color-error", V::Color(self.color_error)),
            ("--color-danger", V::Color(self.color_danger)),
            ("--color-on-error", V::Color(self.color_on_error)),
            ("--color-live", V::Color(self.color_live)),
            ("--color-text-primary", V::Color(self.color_text_primary)),
            ("--color-text-bright", V::Color(self.color_text_bright)),
            ("--color-text-secondary", V::Color(self.color_text_secondary)),
            ("--color-text-muted", V::Color(self.color_text_muted)),
            ("--color-text-faint", V::Color(self.color_text_faint)),
            ("--color-surface-hover", V::Color(self.color_surface_hover)),
            ("--color-surface-active", V::Color(self.color_surface_active)),
            ("--color-row-hover", V::Color(self.color_row_hover)),
            ("--radius-sm", V::Number(self.radius_sm)),
            ("--radius-md", V::Number(self.radius_md)),
            ("--radius-lg", V::Number(self.radius_lg)),
            ("--radius-xl", V::Number(self.radius_xl)),
            ("--shadow-raised", V::Shadow(self.shadow_raised)),
            ("--shadow-float", V::Shadow(self.shadow_float)),
            ("--shadow-modal", V::Shadow(self.shadow_modal)),
            ("--shadow-ring", V::Shadow(self.shadow_ring)),
            ("--shadow-glow", V::Shadow(self.shadow_glow)),
            ("--default-transition-duration", V::Number(self.default_transition_duration)),
            ("--font-sans", V::Family(self.font_sans)),
            ("--font-meta", V::Family(self.font_meta)),
            ("--font-mono", V::Family(self.font_mono)),
            ("--font-channel", V::Family(self.font_channel)),
            ("--font-display", V::Family(self.font_display)),
            ("--font-section", V::Family(self.font_section)),
            ("--font-tile", V::Family(self.font_tile)),
            ("--leading-body", V::Number(self.leading_body)),
            ("--tracking-title", V::Number(self.tracking_title)),
            ("--tracking-section", V::Number(self.tracking_section)),
            ("--tracking-wordmark", V::Number(self.tracking_wordmark)),
            ("--font-weight-emphasis", V::Number(self.font_weight_emphasis)),
            ("--ui-text-size-default", V::Number(self.ui_text_size_default)),
            ("--t-live", V::Color(self.t_live)),
            ("--tile-tint", V::Number(self.tile_tint)),
            ("--t-font-tile", V::Family(self.t_font_tile)),
            ("--t-font-section", V::Family(self.t_font_section)),
            ("--t-ls-body", V::Number(self.t_ls_body)),
            ("--font-stack-ui", V::Family(self.font_stack_ui)),
            ("--font-stack-jetbrains", V::Family(self.font_stack_jetbrains)),
            ("--color-av-fg", V::Color(self.color_av_fg)),
            ("--color-av-1", V::Color(self.color_av_1)),
            ("--color-av-2", V::Color(self.color_av_2)),
            ("--color-av-3", V::Color(self.color_av_3)),
            ("--color-av-4", V::Color(self.color_av_4)),
            ("--color-av-5", V::Color(self.color_av_5)),
            ("--color-av-6", V::Color(self.color_av_6)),
            ("--color-av-7", V::Color(self.color_av_7)),
            ("--color-av-8", V::Color(self.color_av_8)),
            ("--color-name-1", V::Color(self.color_name_1)),
            ("--color-name-2", V::Color(self.color_name_2)),
            ("--color-name-3", V::Color(self.color_name_3)),
            ("--color-name-4", V::Color(self.color_name_4)),
            ("--color-name-5", V::Color(self.color_name_5)),
            ("--color-name-6", V::Color(self.color_name_6)),
            ("--color-name-7", V::Color(self.color_name_7)),
            ("--color-name-8", V::Color(self.color_name_8)),
            ("--t-chrome", V::Color(self.t_chrome)),
            ("--t-sidebar", V::Color(self.t_sidebar)),
            ("--t-content", V::Color(self.t_content)),
            ("--t-raised", V::Color(self.t_raised)),
            ("--t-high", V::Color(self.t_high)),
            ("--t-surface", V::Color(self.t_surface)),
            ("--t-input", V::Color(self.t_input)),
            ("--t-border", V::Color(self.t_border)),
            ("--t-divider", V::Color(self.t_divider)),
            ("--t-surface-hover", V::Color(self.t_surface_hover)),
            ("--t-surface-active", V::Color(self.t_surface_active)),
            ("--t-row-hover", V::Color(self.t_row_hover)),
            ("--t-accent", V::Color(self.t_accent)),
            ("--t-accent-bright", V::Color(self.t_accent_bright)),
            ("--t-accent-hover", V::Color(self.t_accent_hover)),
            ("--t-accent-pressed", V::Color(self.t_accent_pressed)),
            ("--t-accent-soft", V::Color(self.t_accent_soft)),
            ("--t-accent-mid", V::Color(self.t_accent_mid)),
            ("--t-on-accent", V::Color(self.t_on_accent)),
            ("--t-success", V::Color(self.t_success)),
            ("--t-warning", V::Color(self.t_warning)),
            ("--t-error", V::Color(self.t_error)),
            ("--t-on-error", V::Color(self.t_on_error)),
            ("--t-tile-tint", V::Number(self.t_tile_tint)),
            ("--t-text-primary", V::Color(self.t_text_primary)),
            ("--t-text-bright", V::Color(self.t_text_bright)),
            ("--t-text-secondary", V::Color(self.t_text_secondary)),
            ("--t-text-muted", V::Color(self.t_text_muted)),
            ("--t-text-faint", V::Color(self.t_text_faint)),
            ("--t-radius-sm", V::Number(self.t_radius_sm)),
            ("--t-radius-md", V::Number(self.t_radius_md)),
            ("--t-radius-lg", V::Number(self.t_radius_lg)),
            ("--t-radius-xl", V::Number(self.t_radius_xl)),
            ("--t-shadow-raised", V::Shadow(self.t_shadow_raised)),
            ("--t-shadow-float", V::Shadow(self.t_shadow_float)),
            ("--t-shadow-modal", V::Shadow(self.t_shadow_modal)),
            ("--t-shadow-ring", V::Shadow(self.t_shadow_ring)),
            ("--t-shadow-glow", V::Shadow(self.t_shadow_glow)),
            ("--t-scrollbar", V::Color(self.t_scrollbar)),
            ("--t-scrollbar-hover", V::Color(self.t_scrollbar_hover)),
            ("--t-font-ui", V::Family(self.t_font_ui)),
            ("--t-font-meta", V::Family(self.t_font_meta)),
            ("--t-font-code", V::Family(self.t_font_code)),
            ("--t-font-channel", V::Family(self.t_font_channel)),
            ("--t-font-display", V::Family(self.t_font_display)),
            ("--t-fs-title", V::Number(self.t_fs_title)),
            ("--t-fs-body-n", V::Number(self.t_fs_body_n)),
            ("--t-lh-body", V::Number(self.t_lh_body)),
            ("--t-fs-body", V::Number(self.t_fs_body)),
            ("--t-fs-sender", V::Number(self.t_fs_sender)),
            ("--t-fs-channel", V::Number(self.t_fs_channel)),
            ("--t-fs-member", V::Number(self.t_fs_member)),
            ("--t-fs-section", V::Number(self.t_fs_section)),
            ("--t-fs-meta", V::Number(self.t_fs_meta)),
            ("--t-fs-micro", V::Number(self.t_fs_micro)),
            ("--t-ls-title", V::Number(self.t_ls_title)),
            ("--t-ls-section", V::Number(self.t_ls_section)),
            ("--t-ls-wordmark", V::Number(self.t_ls_wordmark)),
            ("--t-fw-emphasis", V::Number(self.t_fw_emphasis)),
            ("--radius-avatar", V::Number(self.radius_avatar)),
            ("--t-av-fg", V::Color(self.t_av_fg)),
            ("--t-av-1", V::Color(self.t_av_1)),
            ("--t-av-2", V::Color(self.t_av_2)),
            ("--t-av-3", V::Color(self.t_av_3)),
            ("--t-av-4", V::Color(self.t_av_4)),
            ("--t-av-5", V::Color(self.t_av_5)),
            ("--t-av-6", V::Color(self.t_av_6)),
            ("--t-av-7", V::Color(self.t_av_7)),
            ("--t-av-8", V::Color(self.t_av_8)),
            ("--t-name-1", V::Color(self.t_name_1)),
            ("--t-name-2", V::Color(self.t_name_2)),
            ("--t-name-3", V::Color(self.t_name_3)),
            ("--t-name-4", V::Color(self.t_name_4)),
            ("--t-name-5", V::Color(self.t_name_5)),
            ("--t-name-6", V::Color(self.t_name_6)),
            ("--t-name-7", V::Color(self.t_name_7)),
            ("--t-name-8", V::Color(self.t_name_8)),
        ]
    }
}

/// Tailwind CSS 4.2.4's default layout and typography constants (rem = 16 px).
pub mod tailwind {
    use crate::Easing;
    pub const SPACING: f32 = 4.0;
    pub const BREAKPOINT_SM: f32 = 640.0;
    pub const BREAKPOINT_MD: f32 = 768.0;
    pub const BREAKPOINT_LG: f32 = 1024.0;
    pub const BREAKPOINT_XL: f32 = 1280.0;
    pub const BREAKPOINT_2XL: f32 = 1536.0;
    pub const CONTAINER_3XS: f32 = 256.0;
    pub const CONTAINER_2XS: f32 = 288.0;
    pub const CONTAINER_XS: f32 = 320.0;
    pub const CONTAINER_SM: f32 = 384.0;
    pub const CONTAINER_MD: f32 = 448.0;
    pub const CONTAINER_LG: f32 = 512.0;
    pub const CONTAINER_XL: f32 = 576.0;
    pub const CONTAINER_2XL: f32 = 672.0;
    pub const CONTAINER_3XL: f32 = 768.0;
    pub const CONTAINER_4XL: f32 = 896.0;
    pub const CONTAINER_5XL: f32 = 1024.0;
    pub const CONTAINER_6XL: f32 = 1152.0;
    pub const CONTAINER_7XL: f32 = 1280.0;
    pub const TEXT_XS: f32 = 12.0;
    pub const TEXT_XS_LINE_HEIGHT: f32 = 1.3333334;
    pub const TEXT_SM: f32 = 14.0;
    pub const TEXT_SM_LINE_HEIGHT: f32 = 1.4285715;
    pub const TEXT_BASE: f32 = 16.0;
    pub const TEXT_BASE_LINE_HEIGHT: f32 = 1.5;
    pub const TEXT_LG: f32 = 18.0;
    pub const TEXT_LG_LINE_HEIGHT: f32 = 1.5555556;
    pub const TEXT_XL: f32 = 20.0;
    pub const TEXT_XL_LINE_HEIGHT: f32 = 1.4;
    pub const TEXT_2XL: f32 = 24.0;
    pub const TEXT_2XL_LINE_HEIGHT: f32 = 1.3333334;
    pub const TEXT_3XL: f32 = 30.0;
    pub const TEXT_3XL_LINE_HEIGHT: f32 = 1.2;
    pub const TEXT_4XL: f32 = 36.0;
    pub const TEXT_4XL_LINE_HEIGHT: f32 = 1.1111112;
    pub const TEXT_5XL: f32 = 48.0;
    pub const TEXT_5XL_LINE_HEIGHT: f32 = 1.0;
    pub const TEXT_6XL: f32 = 60.0;
    pub const TEXT_6XL_LINE_HEIGHT: f32 = 1.0;
    pub const TEXT_7XL: f32 = 72.0;
    pub const TEXT_7XL_LINE_HEIGHT: f32 = 1.0;
    pub const TEXT_8XL: f32 = 96.0;
    pub const TEXT_8XL_LINE_HEIGHT: f32 = 1.0;
    pub const TEXT_9XL: f32 = 128.0;
    pub const TEXT_9XL_LINE_HEIGHT: f32 = 1.0;
    pub const FONT_WEIGHT_THIN: f32 = 100.0;
    pub const FONT_WEIGHT_EXTRALIGHT: f32 = 200.0;
    pub const FONT_WEIGHT_LIGHT: f32 = 300.0;
    pub const FONT_WEIGHT_NORMAL: f32 = 400.0;
    pub const FONT_WEIGHT_MEDIUM: f32 = 500.0;
    pub const FONT_WEIGHT_SEMIBOLD: f32 = 600.0;
    pub const FONT_WEIGHT_BOLD: f32 = 700.0;
    pub const FONT_WEIGHT_EXTRABOLD: f32 = 800.0;
    pub const FONT_WEIGHT_BLACK: f32 = 900.0;
    pub const TRACKING_TIGHTER: f32 = -0.05;
    pub const TRACKING_TIGHT: f32 = -0.025;
    pub const TRACKING_NORMAL: f32 = 0.0;
    pub const TRACKING_WIDE: f32 = 0.025;
    pub const TRACKING_WIDER: f32 = 0.05;
    pub const TRACKING_WIDEST: f32 = 0.1;
    pub const LEADING_TIGHT: f32 = 1.25;
    pub const LEADING_SNUG: f32 = 1.375;
    pub const LEADING_NORMAL: f32 = 1.5;
    pub const LEADING_RELAXED: f32 = 1.625;
    pub const LEADING_LOOSE: f32 = 2.0;
    pub const RADIUS_XS: f32 = 2.0;
    pub const RADIUS_2XL: f32 = 16.0;
    pub const RADIUS_3XL: f32 = 24.0;
    pub const RADIUS_4XL: f32 = 32.0;
    pub const EASE_IN: Easing = Easing::CubicBezier(0.4, 0.0, 1.0, 1.0);
    pub const EASE_OUT: Easing = Easing::CubicBezier(0.0, 0.0, 0.2, 1.0);
    pub const EASE_IN_OUT: Easing = Easing::CubicBezier(0.4, 0.0, 0.2, 1.0);
    pub const BLUR_XS: f32 = 4.0;
    pub const BLUR_SM: f32 = 8.0;
    pub const BLUR_MD: f32 = 12.0;
    pub const BLUR_LG: f32 = 16.0;
    pub const BLUR_XL: f32 = 24.0;
    pub const BLUR_2XL: f32 = 40.0;
    pub const BLUR_3XL: f32 = 64.0;
    pub const DEFAULT_TRANSITION_TIMING_FUNCTION: Easing = Easing::CubicBezier(0.4, 0.0, 0.2, 1.0);
}
