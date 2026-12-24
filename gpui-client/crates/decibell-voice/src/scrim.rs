//! What is drawn over video: cool obsidian glass capsules (`hud_bg` + `hud_border`, matching
//! `MiniPlayer` and `StreamZoom`) paired with Decibell's restrained Pure Black / One Dark status
//! tones and clean UI sans typography (`IBM Plex Sans`).

use decibell_model::live::voice::{VideoCodec, streams::StreamInfo};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, Spinner};
use gpui::{App, Div, Hsla, IntoElement, SharedString, div, hsla, prelude::*, px, rgb};

/// `#000` at `alpha`: opaque backdrop or dim veil over video.
pub fn black(alpha: f32) -> Hsla {
    hsla(0., 0., 0., alpha)
}

/// `#fff` at `alpha` (`text-white/70`, `border-white/12` …).
pub fn white(alpha: f32) -> Hsla {
    hsla(0., 0., 1., alpha)
}

/// Cool obsidian glass fill shared across floating stream HUD capsules (`MiniPlayer`, `StreamZoom`,
/// focused stream HUD, and grid tile overlays).
pub fn hud_bg() -> Hsla {
    hsla(225. / 360., 0.28, 0.04, 0.84)
}

/// Crisp 1 px hairline border for floating over-video HUD capsules.
pub fn hud_border() -> Hsla {
    white(0.12)
}

/// Subtle vertical hairline separating segments inside a focused-stream HUD capsule.
pub fn hud_divider() -> Div {
    div().w(px(1.)).h(px(12.)).flex_none().bg(white(0.11))
}

/// Compact vertical hairline separating segments inside a grid-tile HUD chip.
pub fn hud_tile_divider() -> Div {
    div().w(px(1.)).h(px(10.)).flex_none().bg(white(0.10))
}

/// Codec accent colour harmonized with Decibell's Pure Black / One Dark palette.
pub fn codec_color(codec: VideoCodec) -> Hsla {
    match codec {
        VideoCodec::Av1 => rgb(0x98c379).into(),
        VideoCodec::H265 => rgb(0x74ade8).into(),
        VideoCodec::H264Hw => rgb(0x56b6c2).into(),
        _ => rgb(0x8c93a2).into(),
    }
}

/// The lock of an enforced codec (`color_warning` / `#e5c07b`).
pub fn lock_color() -> Hsla {
    rgb(0xe5c07b).into()
}

/// Calm sage green for call status & speaking rings over video (`color_success` / `#98c379`).
pub fn on_video_green() -> Hsla {
    rgb(0x98c379).into()
}

/// The stall indicator over a stream whose pictures stopped: `absolute inset-0 bg-black/40` with
/// an obsidian HUD capsule, a 16 px warning spinner, and "Reconnecting…".
/// Takes no pointer events: it has no handlers.
pub fn reconnecting(cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(black(0.4))
        .children(decibell_shell::probes::probe("stream-reconnecting"))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .rounded(px(7.))
                .border_1()
                .border_color(hud_border())
                .bg(hud_bg())
                .shadow(theme.shadow_float.clone())
                .px_3()
                .py_2()
                .child(Spinner::new().size(px(16.)).color(theme.color_warning))
                .child(Label::new("Reconnecting…").size(12.).weight(500.).color(theme.color_text_bright).nowrap()),
        )
}

/// Cover drawn over our own stream preview while Decibell is unfocused (decoding is stopped and
/// the surface is cleared so no footage is decoded or visible until Decibell is focused again).
/// Takes no pointer events so clicking the tile still focuses the stream.
pub fn preview_paused(compact: bool, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .absolute()
        .inset_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(if compact { 4. } else { 6. }))
        .px_3()
        .bg(theme.color_bg_darkest)
        .children(decibell_shell::probes::probe("stream-preview-paused"))
        .child(
            Icon::new(IconName::StageEyeOff)
                .size(px(if compact { 16. } else { 22. }))
                .color(white(0.45)),
        )
        .child(
            Label::new("Preview paused")
                .size(if compact { 11. } else { 13. })
                .weight(600.)
                .color(white(0.8))
                .nowrap(),
        )
        .child(
            Label::new("Your stream is still live!")
                .size(if compact { 10. } else { 11.5 })
                .color(white(0.42))
                .nowrap(),
        )
}

/// `shortCodec`: the codec as the quality pill names it.
pub fn short_codec(codec: VideoCodec) -> Option<&'static str> {
    match codec {
        VideoCodec::Av1 => Some("AV1"),
        VideoCodec::H265 => Some("HEVC"),
        VideoCodec::H264Hw | VideoCodec::H264Sw => Some("H.264"),
        VideoCodec::Unknown => None,
    }
}

/// `formatResolution`.
pub fn format_resolution(w: u32, h: u32) -> String {
    match (w, h) {
        (3840, 2160) => "4K".into(),
        (2560, 1440) => "1440p".into(),
        (1920, 1080) => "1080p".into(),
        (1280, 720) => "720p".into(),
        _ => format!("{w}×{h}"),
    }
}

/// Base obsidian HUD capsule over video (without height / padding).
pub fn scrim_base(cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .flex()
        .flex_none()
        .items_center()
        .rounded(theme.radius_md)
        .border_1()
        .border_color(hud_border())
        .bg(hud_bg())
        .shadow(theme.shadow_raised.clone())
}

/// Tile HUD chip (`h-6 gap-1.5 px-2 rounded-md`).
pub fn scrim(cx: &App) -> Div {
    scrim_base(cx).h_6().gap_1p5().px_2()
}

/// Focused-stream HUD capsule (`h-7 gap-2 px-2.5 rounded-[7px]` + float shadow).
pub fn scrim_lg(cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .flex()
        .flex_none()
        .items_center()
        .h(px(28.))
        .gap_2()
        .px_2p5()
        .rounded(px(7.))
        .border_1()
        .border_color(hud_border())
        .bg(hud_bg())
        .shadow(theme.shadow_float.clone())
}

/// Clean UI-sans text on a HUD capsule (`FontRole::Meta`, medium weight).
pub fn scrim_text(text: impl Into<SharedString>, color: Hsla, cx: &App) -> Label {
    Label::new(text).font(FontRole::Meta).size(cx.theme().scaled.text_meta).weight(500.).color(color).nowrap()
}

/// `LivePill` sizes: `sm` h-4 px-1, `md` h-5 px-1.5, `lg` h-8 px-2.5.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LiveSize {
    Sm,
    Md,
    Lg,
}

/// `LivePill`: `inline-flex items-center gap-1.5 rounded-sm bg-live font-meta text-micro font-bold
/// uppercase leading-none tracking-wider text-white` with a 6 px white dot.
pub fn live_pill(size: LiveSize, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let micro = theme.scaled.text_micro;
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1p5()
        .rounded(theme.radius_sm)
        .bg(theme.color_live)
        .map(|this| match size {
            LiveSize::Sm => this.h_4().px_1(),
            LiveSize::Md => this.h_5().px_1p5(),
            LiveSize::Lg => this.h_8().px_2p5(),
        })
        .child(div().size_1p5().flex_none().rounded_full().bg(white(1.)))
        .child(
            Label::new("LIVE")
                .font(FontRole::Meta)
                .size(micro)
                .weight(700.)
                .line_height(micro)
                .tracking(0.05)
                .color(white(1.)),
        )
}

/// Segmented quality & codec capsule for focused streams: `[ 1440p 60 │ [AV1 🔒] ]` (or
/// `[ 1440p 30 │ [HEVC 4:4:4 🔒] ]` for full-color streams) in clean UI sans (`IBM Plex Sans`).
pub fn quality_pill(stream: &StreamInfo, large: bool, chroma_444: bool, cx: &App) -> Option<impl IntoElement + use<>> {
    let codec = short_codec(stream.current_codec);
    let has_res = stream.width > 0 && stream.height > 0 && stream.fps > 0;
    if codec.is_none() && !has_res {
        return None;
    }
    let theme = cx.theme();
    let locked = (stream.enforced_codec != VideoCodec::Unknown)
        .then(|| SharedString::from(format!("Stream locked to {}", codec.unwrap_or_default())));
    let base = if large {
        div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(28.))
            .gap(px(8.))
            .pl(px(9.))
            .pr(px(if codec.is_some() { 5. } else { 9. }))
            .rounded(px(7.))
            .border_1()
            .border_color(hud_border())
            .bg(hud_bg())
            .shadow(theme.shadow_float.clone())
    } else {
        scrim(cx)
    };
    Some(
        base.id("quality-pill")
            .when_some(locked, |this, title| this.tooltip(decibell_ui::title_tooltip(title)))
            .when(has_res, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(4.))
                        .child(
                            Label::new(format_resolution(stream.width, stream.height))
                                .font(FontRole::Meta)
                                .size(if large { 11.5 } else { 11. })
                                .weight(500.)
                                .color(theme.color_text_primary)
                                .nowrap(),
                        )
                        .child(
                            Label::new(format!("{} fps", stream.fps))
                                .font(FontRole::Meta)
                                .size(if large { 11.5 } else { 11. })
                                .weight(500.)
                                .color(white(0.5))
                                .nowrap(),
                        ),
                )
            })
            .when(has_res && codec.is_some(), |this| {
                this.child(if large { hud_divider() } else { hud_tile_divider() })
            })
            .when_some(codec, |this, codec| {
                let col = codec_color(stream.current_codec);
                let is_locked = stream.enforced_codec != VideoCodec::Unknown;
                this.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(4.))
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(px(4.5))
                        .border_1()
                        .border_color(col.opacity(0.32))
                        .bg(col.opacity(0.13))
                        .child(
                            Label::new(if chroma_444 {
                                SharedString::from(format!("{codec} 4:4:4"))
                            } else {
                                SharedString::from(codec)
                            })
                                .font(FontRole::Meta)
                                .size(if large { 10.5 } else { 10. })
                                .weight(600.)
                                .line_height(if large { 12. } else { 11. })
                                .tracking(0.03)
                                .color(col)
                                .nowrap(),
                        )
                        .when(is_locked, |d| {
                            d.child(Icon::new(IconName::StageLock).size(px(9.5)).stroke_width(1.9).color(lock_color()))
                        }),
                )
            }),
    )
}
