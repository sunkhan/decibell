//! GPUI-native appearance themes that do not originate from Electron's `globals.css`.
//!
//! Kept beside `generated.rs` so the seven Electron-parity themes stay byte-for-byte
//! identical and `gpui-client/tools/gen-theme/check.sh` remains green.

use crate::{
    Color, DselMenuAboveScope, FilterFn, ImageViewerScope, LengthPct, Palette, PictureEditorScope,
    Scopes, ShadowLayer, ThemePreviewScope,
};

/// Syntax highlight palette for code blocks and the composer's code editor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyntaxColors {
    pub keyword: Color,
    pub title: Color,
    pub string: Color,
    pub number: Color,
    pub comment: Color,
    pub deletion: Color,
    pub operator: Color,
}

/// GPUI-only styling hooks for native themes. All seven legacy themes use [`ThemeChromeStyle::LEGACY`],
/// which leaves every existing paint path untouched.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeChromeStyle {
    /// Multiplier on each icon's authored `stroke-width` when no explicit `.stroke_width(...)`
    /// is given (e.g. `0.75` turns `24×24` `2.0` strokes into `1.5` and `12×12` titlebar `1.0`
    /// strokes into `0.75`). `None` keeps every SVG's authored stroke unchanged.
    pub icon_stroke_scale: Option<f32>,
    /// Use Zed-inspired flat tab server tiles (1 px border + 2 px bottom accent bar on active,
    /// no 30 fps breathing glow → 0 idle GPU redraws).
    pub zed_server_tiles: bool,
    pub server_tile_bg: Color,
    pub server_tile_active_bg: Color,
    pub server_tile_active_border: Color,
    /// Active channel rows show a crisp 2 px left accent rail and active surface tint.
    pub channel_active_rail: bool,
    /// Channel and voice headers use `color_bg_dark` (matching the sidebars) instead of `color_bg_mid`.
    pub header_uses_sidebar_bg: bool,
    /// Voice channel participant lists show a 1 px left tree indent guide.
    pub voice_tree_guide: bool,
    /// Text selection highlight `(background, optional foreground)`. `None` uses Chromium's
    /// default solid `#0538a4` + `#ffffff`.
    pub selection: Option<(Color, Option<Color>)>,
    /// Code block body background (`None` = `color_bg_darkest`).
    pub code_block_bg: Option<Color>,
    /// Code block header strip background (`None` = same as body).
    pub code_block_header_bg: Option<Color>,
    /// Custom syntax colors (`None` = legacy highlight.js mapping from accent/semantic tokens).
    pub syntax: Option<SyntaxColors>,
    /// Interactive control transition duration in ms (`None` = Tailwind's 150 ms).
    pub control_transition_ms: Option<u64>,
}

impl ThemeChromeStyle {
    pub const LEGACY: Self = Self {
        icon_stroke_scale: None,
        zed_server_tiles: false,
        server_tile_bg: Color::TRANSPARENT,
        server_tile_active_bg: Color::TRANSPARENT,
        server_tile_active_border: Color::TRANSPARENT,
        channel_active_rail: false,
        header_uses_sidebar_bg: false,
        voice_tree_guide: false,
        selection: None,
        code_block_bg: None,
        code_block_header_bg: None,
        syntax: None,
        control_transition_ms: None,
    };
}

const ZED_ONE_DARK_SYNTAX: SyntaxColors = SyntaxColors {
    keyword: Color::from_rgb(0xc678dd),
    title: Color::from_rgb(0x74ade8),
    string: Color::from_rgb(0x98c379),
    number: Color::from_rgb(0xe5c07b),
    comment: Color::from_rgb(0x58606f),
    deletion: Color::from_rgb(0xe06c75),
    operator: Color::from_rgb(0x8c93a2),
};

const PURE_BLACK_SHADOW_RAISED: &[ShadowLayer] = &[ShadowLayer {
    x: 0.0,
    y: 2.0,
    blur: 8.0,
    spread: 0.0,
    color: Color(0x0000_00e6),
    inset: false,
}];

const PURE_BLACK_SHADOW_FLOAT: &[ShadowLayer] = &[
    ShadowLayer {
        x: 0.0,
        y: 8.0,
        blur: 24.0,
        spread: 0.0,
        color: Color(0x0000_00f5),
        inset: false,
    },
    ShadowLayer {
        x: 0.0,
        y: 0.0,
        blur: 0.0,
        spread: 1.0,
        color: Color(0x1a1e_27ff),
        inset: false,
    },
    ShadowLayer {
        x: 0.0,
        y: 1.0,
        blur: 0.0,
        spread: 0.0,
        color: Color(0xffff_ff06),
        inset: true,
    },
];

const PURE_BLACK_SHADOW_MODAL: &[ShadowLayer] = &[
    ShadowLayer {
        x: 0.0,
        y: 16.0,
        blur: 48.0,
        spread: 0.0,
        color: Color(0x0000_00fa),
        inset: false,
    },
    ShadowLayer {
        x: 0.0,
        y: 0.0,
        blur: 0.0,
        spread: 1.0,
        color: Color(0x1a1e_27ff),
        inset: false,
    },
];

const PURE_BLACK_SHADOW_RING: &[ShadowLayer] = &[ShadowLayer {
    x: 0.0,
    y: 0.0,
    blur: 0.0,
    spread: 2.0,
    color: Color(0x74ad_e840),
    inset: false,
}];

const PURE_BLACK_SHADOW_GLOW: &[ShadowLayer] = &[ShadowLayer {
    x: 0.0,
    y: 0.0,
    blur: 0.0,
    spread: 2.0,
    color: Color(0x74ad_e830),
    inset: false,
}];

const OLED_SHADOW_RAISED: &[ShadowLayer] = &[ShadowLayer {
    x: 0.0,
    y: 2.0,
    blur: 8.0,
    spread: 0.0,
    color: Color(0x0000_00e0),
    inset: false,
}];

const OLED_SHADOW_FLOAT: &[ShadowLayer] = &[
    ShadowLayer {
        x: 0.0,
        y: 8.0,
        blur: 24.0,
        spread: 0.0,
        color: Color(0x0000_00eb),
        inset: false,
    },
    ShadowLayer {
        x: 0.0,
        y: 0.0,
        blur: 0.0,
        spread: 1.0,
        color: Color(0x2126_32ff),
        inset: false,
    },
    ShadowLayer {
        x: 0.0,
        y: 1.0,
        blur: 0.0,
        spread: 0.0,
        color: Color(0xffff_ff0a),
        inset: true,
    },
];

const OLED_SHADOW_MODAL: &[ShadowLayer] = &[
    ShadowLayer {
        x: 0.0,
        y: 16.0,
        blur: 48.0,
        spread: 0.0,
        color: Color(0x0000_00f2),
        inset: false,
    },
    ShadowLayer {
        x: 0.0,
        y: 0.0,
        blur: 0.0,
        spread: 1.0,
        color: Color(0x2126_32ff),
        inset: false,
    },
];

const OLED_SHADOW_RING: &[ShadowLayer] = &[ShadowLayer {
    x: 0.0,
    y: 0.0,
    blur: 0.0,
    spread: 2.0,
    color: Color(0x74ad_e84d),
    inset: false,
}];

const OLED_SHADOW_GLOW: &[ShadowLayer] = &[ShadowLayer {
    x: 0.0,
    y: 0.0,
    blur: 0.0,
    spread: 2.0,
    color: Color(0x74ad_e838),
    inset: false,
}];

const WASH_FILTER: &[FilterFn] = &[FilterFn::Blur(64.0), FilterFn::Saturate(1.25)];

/// `pure-black`: Zed-inspired true-black GPUI theme tuned so LCD panels match OLED depth.
pub static PURE_BLACK: Palette = Palette {
    color_bg_darkest: Color(0x0000_00ff),
    color_bg_dark: Color(0x0606_08ff),
    color_bg_mid: Color(0x0000_00ff),
    color_bg_light: Color(0x0a0b_0fff),
    color_bg_lighter: Color(0x1012_18ff),
    color_bg_surface: Color(0x151c_29ff),
    color_bg_titlebar: Color(0x0606_08ff),
    color_bg_primary: Color(0x0000_00ff),
    color_bg_secondary: Color(0x0606_08ff),
    color_bg_tertiary: Color(0x0606_08ff),
    color_bg_input: Color(0x0000_00ff),
    color_bg_dmbar: Color(0x0000_00ff),
    color_border: Color(0x1a1e_27ff),
    color_border_divider: Color(0x1114_1bff),
    color_accent: Color(0x74ad_e8ff),
    color_accent_bright: Color(0x93c2_f2ff),
    color_accent_hover: Color(0x639e_e0ff),
    color_accent_pressed: Color(0x528d_d1ff),
    color_accent_soft: Color(0x74ad_e814),
    color_accent_mid: Color(0x74ad_e828),
    color_on_accent: Color(0x0407_0dff),
    color_success: Color(0x98c3_79ff),
    color_warning: Color(0xe5c0_7bff),
    color_error: Color(0xe06c_75ff),
    color_danger: Color(0xe06c_75ff),
    color_on_error: Color(0x1406_08ff),
    color_live: Color(0xd136_2eff),
    color_text_primary: Color(0xcdd2_dcff),
    color_text_bright: Color(0xe6ea_f0ff),
    color_text_secondary: Color(0x8c93_a2ff),
    color_text_muted: Color(0x6e76_86ff),
    color_text_faint: Color(0x535a_68ff),
    color_surface_hover: Color(0x1114_1cff),
    color_surface_active: Color(0x151c_29ff),
    color_row_hover: Color(0x0809_0dff),
    radius_sm: 4.0,
    radius_md: 6.0,
    radius_lg: 8.0,
    radius_xl: 10.0,
    shadow_raised: PURE_BLACK_SHADOW_RAISED,
    shadow_float: PURE_BLACK_SHADOW_FLOAT,
    shadow_modal: PURE_BLACK_SHADOW_MODAL,
    shadow_ring: PURE_BLACK_SHADOW_RING,
    shadow_glow: PURE_BLACK_SHADOW_GLOW,
    default_transition_duration: 110.0,
    font_sans: "IBM Plex Sans",
    font_meta: "IBM Plex Sans",
    font_mono: "JetBrains Mono",
    font_channel: "IBM Plex Sans",
    font_display: "IBM Plex Sans",
    font_section: "IBM Plex Sans",
    font_tile: "IBM Plex Sans",
    leading_body: 1.42,
    tracking_title: -0.015,
    tracking_section: 0.06,
    tracking_wordmark: 0.16,
    font_weight_emphasis: 600.0,
    ui_text_size_default: 14.5,
    t_live: Color(0xd136_2eff),
    tile_tint: 0.06,
    t_font_tile: "IBM Plex Sans",
    t_font_section: "IBM Plex Sans",
    t_ls_body: 0.0,
    t_tile_stretch: 100.0,
    t_wordmark_stretch: 100.0,
    font_stack_ui: "IBM Plex Sans",
    font_stack_mona: "Mona Sans",
    font_stack_jetbrains: "JetBrains Mono",
    color_av_fg: Color(0xffff_ffff),
    color_av_1: Color(0x3454_7dff),
    color_av_2: Color(0x784f_2eff),
    color_av_3: Color(0x5b3f_75ff),
    color_av_4: Color(0x3659_3bff),
    color_av_5: Color(0x7a3b_48ff),
    color_av_6: Color(0x2e5c_64ff),
    color_av_7: Color(0x6d46_6bff),
    color_av_8: Color(0x5c54_2cff),
    color_name_1: Color(0x74ad_e8ff),
    color_name_2: Color(0xe5c0_7bff),
    color_name_3: Color(0xc678_ddff),
    color_name_4: Color(0x98c3_79ff),
    color_name_5: Color(0xe06c_75ff),
    color_name_6: Color(0x56b6_c2ff),
    color_name_7: Color(0xd19a_66ff),
    color_name_8: Color(0xa3be_ebff),
    t_chrome: Color(0x0000_00ff),
    t_sidebar: Color(0x0606_08ff),
    t_content: Color(0x0000_00ff),
    t_raised: Color(0x0a0b_0fff),
    t_high: Color(0x1012_18ff),
    t_surface: Color(0x151c_29ff),
    t_input: Color(0x0000_00ff),
    t_border: Color(0x1a1e_27ff),
    t_divider: Color(0x1114_1bff),
    t_surface_hover: Color(0x1114_1cff),
    t_surface_active: Color(0x151c_29ff),
    t_row_hover: Color(0x0809_0dff),
    t_accent: Color(0x74ad_e8ff),
    t_accent_bright: Color(0x93c2_f2ff),
    t_accent_hover: Color(0x639e_e0ff),
    t_accent_pressed: Color(0x528d_d1ff),
    t_accent_soft: Color(0x74ad_e814),
    t_accent_mid: Color(0x74ad_e828),
    t_on_accent: Color(0x0407_0dff),
    t_success: Color(0x98c3_79ff),
    t_warning: Color(0xe5c0_7bff),
    t_error: Color(0xe06c_75ff),
    t_on_error: Color(0x1406_08ff),
    t_tile_tint: 0.06,
    t_text_primary: Color(0xcdd2_dcff),
    t_text_bright: Color(0xe6ea_f0ff),
    t_text_secondary: Color(0x8c93_a2ff),
    t_text_muted: Color(0x6e76_86ff),
    t_text_faint: Color(0x535a_68ff),
    t_radius_sm: 4.0,
    t_radius_md: 6.0,
    t_radius_lg: 8.0,
    t_radius_xl: 10.0,
    t_shadow_raised: PURE_BLACK_SHADOW_RAISED,
    t_shadow_float: PURE_BLACK_SHADOW_FLOAT,
    t_shadow_modal: PURE_BLACK_SHADOW_MODAL,
    t_shadow_ring: PURE_BLACK_SHADOW_RING,
    t_shadow_glow: PURE_BLACK_SHADOW_GLOW,
    t_scrollbar: Color(0xffff_ff1a),
    t_scrollbar_hover: Color(0xffff_ff30),
    t_font_ui: "IBM Plex Sans",
    t_font_meta: "IBM Plex Sans",
    t_font_code: "JetBrains Mono",
    t_font_channel: "IBM Plex Sans",
    t_font_display: "IBM Plex Sans",
    t_fs_title: 16.0,
    t_fs_body_n: 14.5,
    t_lh_body: 1.42,
    t_fs_body: 14.5,
    t_fs_sender: 15.0,
    t_fs_channel: 14.5,
    t_fs_member: 14.5,
    t_fs_section: 11.0,
    t_fs_meta: 11.5,
    t_fs_micro: 11.0,
    t_ls_title: -0.015,
    t_ls_section: 0.06,
    t_ls_wordmark: 0.16,
    t_fw_emphasis: 600.0,
    radius_avatar: LengthPct::Px(6.0),
    t_av_fg: Color(0xffff_ffff),
    t_av_1: Color(0x3454_7dff),
    t_av_2: Color(0x784f_2eff),
    t_av_3: Color(0x5b3f_75ff),
    t_av_4: Color(0x3659_3bff),
    t_av_5: Color(0x7a3b_48ff),
    t_av_6: Color(0x2e5c_64ff),
    t_av_7: Color(0x6d46_6bff),
    t_av_8: Color(0x5c54_2cff),
    t_name_1: Color(0x74ad_e8ff),
    t_name_2: Color(0xe5c0_7bff),
    t_name_3: Color(0xc678_ddff),
    t_name_4: Color(0x98c3_79ff),
    t_name_5: Color(0xe06c_75ff),
    t_name_6: Color(0x56b6_c2ff),
    t_name_7: Color(0xd19a_66ff),
    t_name_8: Color(0xa3be_ebff),
};

/// `pure-black-oled`: Zed-inspired true-black GPUI theme tuned for OLED panels.
pub static PURE_BLACK_OLED: Palette = Palette {
    color_bg_dark: Color(0x090a_0dff),
    color_bg_light: Color(0x0f11_17ff),
    color_bg_lighter: Color(0x1619_22ff),
    color_bg_surface: Color(0x1b23_33ff),
    color_bg_titlebar: Color(0x090a_0dff),
    color_bg_secondary: Color(0x090a_0dff),
    color_bg_tertiary: Color(0x090a_0dff),
    color_border: Color(0x2126_32ff),
    color_border_divider: Color(0x1619_22ff),
    color_accent_soft: Color(0x74ad_e81a),
    color_accent_mid: Color(0x74ad_e833),
    color_surface_hover: Color(0x161a_24ff),
    color_surface_active: Color(0x1b23_33ff),
    color_row_hover: Color(0x0b0d_12ff),
    shadow_raised: OLED_SHADOW_RAISED,
    shadow_float: OLED_SHADOW_FLOAT,
    shadow_modal: OLED_SHADOW_MODAL,
    shadow_ring: OLED_SHADOW_RING,
    shadow_glow: OLED_SHADOW_GLOW,
    tile_tint: 0.09,
    t_sidebar: Color(0x090a_0dff),
    t_raised: Color(0x0f11_17ff),
    t_high: Color(0x1619_22ff),
    t_surface: Color(0x1b23_33ff),
    t_border: Color(0x2126_32ff),
    t_divider: Color(0x1619_22ff),
    t_surface_hover: Color(0x161a_24ff),
    t_surface_active: Color(0x1b23_33ff),
    t_row_hover: Color(0x0b0d_12ff),
    t_accent_soft: Color(0x74ad_e81a),
    t_accent_mid: Color(0x74ad_e833),
    t_tile_tint: 0.09,
    t_shadow_raised: OLED_SHADOW_RAISED,
    t_shadow_float: OLED_SHADOW_FLOAT,
    t_shadow_modal: OLED_SHADOW_MODAL,
    t_shadow_ring: OLED_SHADOW_RING,
    t_shadow_glow: OLED_SHADOW_GLOW,
    t_scrollbar: Color(0xffff_ff20),
    t_scrollbar_hover: Color(0xffff_ff3c),
    ..PURE_BLACK
};

/// T-6, owner 2026-12-05: Matinee's `bg-lighter` is its pane's colour.
pub const MATINEE_TRACK: Color = Color(0xd6d2_deff);

/// T-12, owner 2026-12-05: Nocturne's info toast colour (lilac, apart from warning's orange).
pub const NOCTURNE_INFO: Color = Color(0xbdbc_fdff);

pub static PURE_BLACK_SCOPES: Scopes = Scopes {
    image_viewer: ImageViewerScope {
        viewer_stage: Color(0x0000_00ff),
        viewer_wash: 0.4,
        viewer_wash_filter: WASH_FILTER,
    },
    picture_editor: PictureEditorScope {
        crop_veil: Color(0x0000_00c7),
        crop_corner: Color(0x0000_006b),
        crop_edge: Color(0xcdd2_dccc),
        crop_grid: Color(0xcdd2_dc4d),
    },
    dsel_menu_above: DselMenuAboveScope { dsel_dy: 4.0 },
    theme_preview: ThemePreviewScope {
        color_bg_darkest: Color(0x0000_00ff),
        color_bg_dark: Color(0x0606_08ff),
        color_bg_mid: Color(0x0000_00ff),
        color_bg_light: Color(0x0a0b_0fff),
        color_accent: Color(0x74ad_e8ff),
        color_border_divider: Color(0x1114_1bff),
        color_text_secondary: Color(0x8c93_a2ff),
        color_text_muted: Color(0x6e76_86ff),
    },
};

pub static PURE_BLACK_OLED_SCOPES: Scopes = Scopes {
    image_viewer: ImageViewerScope {
        viewer_stage: Color(0x0000_00ff),
        viewer_wash: 0.4,
        viewer_wash_filter: WASH_FILTER,
    },
    picture_editor: PictureEditorScope {
        crop_veil: Color(0x0000_00c7),
        crop_corner: Color(0x0000_006b),
        crop_edge: Color(0xcdd2_dccc),
        crop_grid: Color(0xcdd2_dc4d),
    },
    dsel_menu_above: DselMenuAboveScope { dsel_dy: 4.0 },
    theme_preview: ThemePreviewScope {
        color_bg_darkest: Color(0x0000_00ff),
        color_bg_dark: Color(0x090a_0dff),
        color_bg_mid: Color(0x0000_00ff),
        color_bg_light: Color(0x0f11_17ff),
        color_accent: Color(0x74ad_e8ff),
        color_border_divider: Color(0x1619_22ff),
        color_text_secondary: Color(0x8c93_a2ff),
        color_text_muted: Color(0x6e76_86ff),
    },
};

pub const PURE_BLACK_STYLE: ThemeChromeStyle = ThemeChromeStyle {
    icon_stroke_scale: Some(0.75),
    zed_server_tiles: true,
    server_tile_bg: Color::from_rgb(0x060608),
    server_tile_active_bg: Color::from_rgb(0x0b1019),
    server_tile_active_border: Color::from_rgb(0x284066),
    channel_active_rail: true,
    header_uses_sidebar_bg: true,
    voice_tree_guide: true,
    selection: Some((Color(0x74ad_e838), None)),
    code_block_bg: Some(Color::from_rgb(0x050507)),
    code_block_header_bg: Some(Color::from_rgb(0x0a0b0f)),
    syntax: Some(ZED_ONE_DARK_SYNTAX),
    control_transition_ms: Some(110),
};

pub const PURE_BLACK_OLED_STYLE: ThemeChromeStyle = ThemeChromeStyle {
    icon_stroke_scale: Some(0.75),
    zed_server_tiles: true,
    server_tile_bg: Color::from_rgb(0x0b0c10),
    server_tile_active_bg: Color::from_rgb(0x101622),
    server_tile_active_border: Color::from_rgb(0x314e7a),
    channel_active_rail: true,
    header_uses_sidebar_bg: true,
    voice_tree_guide: true,
    selection: Some((Color(0x74ad_e838), None)),
    code_block_bg: Some(Color::from_rgb(0x07080b)),
    code_block_header_bg: Some(Color::from_rgb(0x0f1117)),
    syntax: Some(ZED_ONE_DARK_SYNTAX),
    control_transition_ms: Some(110),
};
