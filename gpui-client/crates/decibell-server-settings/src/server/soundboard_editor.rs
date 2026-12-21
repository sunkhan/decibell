//! Interactive audio cropper and preview modal for uploading community soundboard clips.
//!
//! - Decodes any FFmpeg-supported audio file (WAV, MP3, OGG, Opus, FLAC, M4A, AAC, WebM)
//!   off the UI thread into 48 kHz PCM + 500 pre-computed waveform peak buckets.
//! - Draws an interactive waveform canvas with draggable Start / End handles and a
//!   draggable selection window, plus zoom (1×–8×) for precision trimming in longer tracks.
//! - Lets the user audition ("Preview") the exact cropped slice at the chosen default
//!   volume with an animated playhead that ticks strictly while playing (zero idle frames).
//! - Encodes the cropped range to RFC 7845 Ogg/Opus off the UI thread and uploads via
//!   `POST /soundboard`.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use decibell_core::events::SoundboardConfigPayload;
use decibell_media::DecodedStereoAudio;
use decibell_model::live::transfers::format_size;
use decibell_model::{ServerId, actions};
use decibell_text::input::{InputEvent, InputState};
use decibell_ui::{
    ActiveTheme as _, Button, ButtonSize, ButtonVariant, FontRole, Icon, IconName, Label, Modal,
    Slider, Spinner, title_tooltip,
};
use gpui::{
    AnyElement, AnyView, Bounds, ClickEvent, Context, DispatchPhase, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathPromptOptions, Pixels, Render, SharedString,
    Subscription, Task, Window, anchored, canvas, div, point, prelude::*, px, size,
};

use crate::{EMOJI_PICKER_SIZE, EmojiPickerRequest, build_emoji_picker};
use crate::ui::InputBox;

const MAX_SOURCE_SECS: f32 = 600.0; // 10 minutes raw source ceiling
const PEAK_BUCKETS: usize = 500;
const MIN_CLIP_MS: u32 = 100;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragKind {
    Start,
    End,
    Window { anchor_frac: u32, orig_start: u32, orig_end: u32 },
}

fn format_time_ms(ms: u32) -> String {
    let total_cs = ms / 10;
    let cs = total_cs % 100;
    let total_s = total_cs / 100;
    let s = total_s % 60;
    let m = total_s / 60;
    if m > 0 {
        format!("{m}:{s:02}.{cs:02}")
    } else {
        format!("{s}.{cs:02}s")
    }
}

fn clamp_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_string()
}

pub struct SoundboardEditorModal {
    server: ServerId,
    config: SoundboardConfigPayload,
    source_name: SharedString,
    audio: Option<DecodedStereoAudio>,
    loading: bool,
    uploading: bool,
    error: Option<SharedString>,
    /// Selection range in milliseconds (`[start_ms, end_ms]`).
    start_ms: u32,
    end_ms: u32,
    /// Waveform zoom factor (`1.0..=8.0`) and visible window start (`0.0..=1.0`).
    zoom: f32,
    view_start: f32,
    /// Active drag handle on the waveform canvas.
    drag: Option<DragKind>,
    /// Preview state: playhead fraction within `[0.0, 1.0]` of the selection.
    previewing: bool,
    playhead_frac: f32,
    preview_task: Option<Task<()>>,
    /// Metadata inputs.
    name: gpui::Entity<InputState>,
    emoji: SharedString,
    emoji_picker: Option<AnyView>,
    emoji_anchor: Rc<Cell<Bounds<Pixels>>>,
    volume_percent: i32,
    on_close: Rc<dyn Fn(&mut Window, &mut gpui::App)>,
    _subs: Vec<Subscription>,
}

impl SoundboardEditorModal {
    pub fn new(
        server: ServerId,
        config: SoundboardConfigPayload,
        path: PathBuf,
        on_close: impl Fn(&mut Window, &mut gpui::App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("sound")
            .trim();
        let initial_name = clamp_utf8_bytes(if stem.is_empty() { "sound" } else { stem }, 32);
        let source_name: SharedString = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("audio")
            .to_string()
            .into();

        let name = cx.new(|cx| {
            let mut s = InputState::single_line(window, cx).placeholder("Sound name");
            s.set_value(&initial_name, cx);
            s.focus(window, cx);
            s
        });
        let subs = vec![
            cx.subscribe(&name, |_, _, e: &InputEvent, cx| {
                if *e == InputEvent::Change {
                    cx.notify();
                }
            }),
            cx.on_release(|_, _| {
                actions::soundboard::stop_preview();
            }),
        ];

        let mut modal = Self {
            server,
            config,
            source_name,
            audio: None,
            loading: true,
            uploading: false,
            error: None,
            start_ms: 0,
            end_ms: 0,
            zoom: 1.0,
            view_start: 0.0,
            drag: None,
            previewing: false,
            playhead_frac: 0.0,
            preview_task: None,
            name,
            emoji: SharedString::default(),
            emoji_picker: None,
            emoji_anchor: Rc::new(Cell::new(Bounds::default())),
            volume_percent: 100,
            on_close: Rc::new(on_close),
            _subs: subs,
        };
        modal.load_file(path, cx);
        modal
    }

    fn load_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.stop_preview(cx);
        self.loading = true;
        self.error = None;
        self.audio = None;
        self.zoom = 1.0;
        self.view_start = 0.0;
        self.source_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("audio")
            .to_string()
            .into();
        cx.notify();

        let weak = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    decibell_media::decode_audio_file_stereo(&path, 48_000, MAX_SOURCE_SECS, PEAK_BUCKETS)
                        .map_err(|e| e.to_string())
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.loading = false;
                match res {
                    Ok(decoded) => {
                        let dur = decoded.duration_ms.max(MIN_CLIP_MS);
                        let max_ms = this.config.max_duration_ms.max(MIN_CLIP_MS as i32) as u32;
                        this.start_ms = 0;
                        this.end_ms = dur.min(max_ms);
                        this.audio = Some(decoded);
                    }
                    Err(e) => {
                        this.error = Some(SharedString::from(format!("Couldn't decode audio file: {e}")));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn pick_another_file(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose audio file for soundboard".into()),
            filters: vec![gpui::PathFilter {
                name: "Audio files".into(),
                mime_types: vec![
                    "audio/wav".into(),
                    "audio/mpeg".into(),
                    "audio/ogg".into(),
                    "audio/opus".into(),
                    "audio/flac".into(),
                    "audio/mp4".into(),
                    "audio/aac".into(),
                    "audio/webm".into(),
                ],
                patterns: vec![
                    "*.wav".into(),
                    "*.mp3".into(),
                    "*.ogg".into(),
                    "*.opus".into(),
                    "*.flac".into(),
                    "*.m4a".into(),
                    "*.aac".into(),
                    "*.webm".into(),
                ],
            }],
        });
        let weak = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            if let Ok(Ok(Some(paths))) = picked.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = weak.update(cx, |this, cx| this.load_file(path, cx));
            }
        })
        .detach();
    }

    fn selected_ms(&self) -> u32 {
        self.end_ms.saturating_sub(self.start_ms)
    }

    fn estimated_ogg_bytes(&self) -> i64 {
        let stereo = self.audio.as_ref().is_some_and(|a| a.stereo);
        let kbps = if stereo { 96.0 } else { 64.0 };
        let secs = self.selected_ms() as f64 / 1000.0;
        ((secs * kbps * 1000.0 / 8.0) + 512.0).round() as i64
    }

    fn slice_pcm(&self) -> Option<(Vec<f32>, Vec<f32>, bool)> {
        let audio = self.audio.as_ref()?;
        let rate = audio.rate as u64;
        let total = audio.pcm_l.len();
        let s = ((self.start_ms as u64 * rate) / 1000) as usize;
        let e = ((self.end_ms as u64 * rate) / 1000) as usize;
        let start = s.min(total);
        let end = e.clamp(start, total);
        if end <= start {
            return None;
        }
        let l = audio.pcm_l[start..end].to_vec();
        let r = if audio.stereo {
            audio.pcm_r[start..end].to_vec()
        } else {
            Vec::new()
        };
        Some((l, r, audio.stereo))
    }

    fn toggle_preview(&mut self, cx: &mut Context<Self>) {
        if self.previewing {
            self.stop_preview(cx);
            return;
        }
        let Some((l, r, stereo)) = self.slice_pcm() else { return };
        let gain = (self.volume_percent.clamp(10, 200) as f32) / 100.0;
        actions::soundboard::preview_pcm(l, r, stereo, gain, cx);
        self.previewing = true;
        self.playhead_frac = 0.0;
        cx.notify();

        let weak = cx.weak_entity();
        self.preview_task = Some(cx.spawn(async move |_, cx| {
            // Brief startup grace before checking progress so the preview thread can open.
            cx.background_executor().timer(Duration::from_millis(45)).await;
            let mut empty_ticks = 0u8;
            loop {
                let progress = actions::soundboard::preview_progress();
                let keep_going = weak
                    .update(cx, |this, cx| {
                        if !this.previewing {
                            return false;
                        }
                        match progress {
                            Some((pos, total)) if total > 0 => {
                                empty_ticks = 0;
                                this.playhead_frac = (pos as f32 / total as f32).clamp(0.0, 1.0);
                                cx.notify();
                                true
                            }
                            _ => {
                                empty_ticks += 1;
                                if empty_ticks >= 4 {
                                    this.previewing = false;
                                    this.playhead_frac = 0.0;
                                    cx.notify();
                                    false
                                } else {
                                    true
                                }
                            }
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(33)).await;
            }
        }));
    }

    fn stop_preview(&mut self, cx: &mut Context<Self>) {
        if self.previewing {
            self.previewing = false;
            self.playhead_frac = 0.0;
            self.preview_task = None;
            actions::soundboard::stop_preview();
            cx.notify();
        }
    }

    fn set_zoom(&mut self, next_zoom: f32, cx: &mut Context<Self>) {
        let z = next_zoom.clamp(1.0, 8.0);
        let dur = self.audio.as_ref().map(|a| a.duration_ms.max(1)).unwrap_or(1) as f32;
        let center = ((self.start_ms + self.end_ms) as f32 * 0.5) / dur;
        let vis = 1.0 / z;
        self.zoom = z;
        self.view_start = (center - vis * 0.5).clamp(0.0, (1.0 - vis).max(0.0));
        cx.notify();
    }

    fn toggle_emoji_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.emoji_picker.is_some() {
            self.emoji_picker = None;
            cx.notify();
            return;
        }
        let pick_weak = cx.weak_entity();
        let close_weak = cx.weak_entity();
        let request = EmojiPickerRequest {
            anchor: self.emoji_anchor.clone(),
            on_pick: Rc::new(move |emoji, window, cx| {
                let _ = pick_weak.update(cx, |this, cx| {
                    this.emoji = clamp_utf8_bytes(emoji.trim(), 16).into();
                    this.emoji_picker = None;
                    this.name.update(cx, |s, cx| s.focus(window, cx));
                    cx.notify();
                });
            }),
            on_close: Rc::new(move |_, cx| {
                let _ = close_weak.update(cx, |this, cx| {
                    this.emoji_picker = None;
                    cx.notify();
                });
            }),
        };
        self.emoji_picker = build_emoji_picker(request, window, cx);
        cx.notify();
    }

    fn render_emoji_picker(&self, window: &mut Window, cx: &gpui::App) -> Option<AnyElement> {
        let view = self.emoji_picker.clone()?;
        let anchor = self.emoji_anchor.get();
        let area = decibell_ui::popover::visible_window_bounds(window, cx);
        let (width, height, gap) = (px(EMOJI_PICKER_SIZE.0), px(EMOJI_PICKER_SIZE.1), px(8.));
        let top = if area.bottom() - anchor.bottom() >= height + gap * 2. {
            anchor.bottom() + gap
        } else if anchor.top() - area.top() >= height + gap * 2. {
            anchor.top() - gap - height
        } else {
            (area.bottom() - height - gap).max(area.top() + gap)
        };
        let left = (anchor.right() - width)
            .max(area.left() + gap)
            .min(area.right() - width - gap);
        Some(decibell_ui::layer(2, anchored().position(point(left, top)).child(view)).into_any_element())
    }

    fn upload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.uploading || self.loading {
            return;
        }
        let clean_name = clamp_utf8_bytes(self.name.read(cx).value().trim(), 32);
        if clean_name.is_empty() {
            self.error = Some("Enter a name for this sound.".into());
            cx.notify();
            return;
        }
        let clean_emoji = clamp_utf8_bytes(self.emoji.trim(), 16);
        let sel_ms = self.selected_ms();
        if sel_ms < MIN_CLIP_MS {
            self.error = Some("Clip must be at least 0.1 seconds long.".into());
            cx.notify();
            return;
        }
        if sel_ms as i32 > self.config.max_duration_ms {
            self.error = Some(SharedString::from(format!(
                "Clip is longer than the server limit ({:.1}s).",
                self.config.max_duration_ms as f32 / 1000.0
            )));
            cx.notify();
            return;
        }
        let Some((l, r, stereo)) = self.slice_pcm() else {
            self.error = Some("No audio selected.".into());
            cx.notify();
            return;
        };

        self.stop_preview(cx);
        self.uploading = true;
        self.error = None;
        cx.notify();

        let server = self.server;
        let max_file_bytes = self.config.max_file_bytes as usize;
        let volume_percent = self.volume_percent.clamp(10, 200);
        let on_close = self.on_close.clone();
        let weak = cx.weak_entity();
        let window_handle = window.window_handle();

        cx.spawn(async move |_, cx| {
            let encoded = cx
                .background_executor()
                .spawn(async move {
                    let bitrate = if stereo { 96_000 } else { 64_000 };
                    let mut bytes = decibell_core::api::soundboard::encode_ogg_opus(
                        &l,
                        if stereo { Some(&r) } else { None },
                        bitrate,
                    )?;
                    // If over server size limit, retry once at a compact 48 kbps mono pass.
                    if bytes.len() > max_file_bytes {
                        let mono: Vec<f32> = if stereo {
                            l.iter().zip(r.iter()).map(|(a, b)| (a + b) * 0.5).collect()
                        } else {
                            l
                        };
                        bytes = decibell_core::api::soundboard::encode_ogg_opus(&mono, None, 48_000)?;
                    }
                    if bytes.len() > max_file_bytes {
                        return Err(format!(
                            "Encoded clip ({}) exceeds the server's {} limit. Trim the clip shorter.",
                            format_size(bytes.len() as u64),
                            format_size(max_file_bytes as u64),
                        ));
                    }
                    Ok(bytes)
                })
                .await;

            let _ = weak.update(cx, |this, cx| match encoded {
                Err(e) => {
                    this.uploading = false;
                    this.error = Some(e.into());
                    cx.notify();
                }
                Ok(ogg_bytes) => {
                    let weak2 = cx.weak_entity();
                    actions::soundboard::upload_soundboard(
                        server,
                        clean_name,
                        clean_emoji,
                        volume_percent,
                        ogg_bytes,
                        move |res, cx| match res {
                            Ok(_) => {
                                let _ = window_handle.update(cx, |_, window, cx| {
                                    on_close(window, cx);
                                });
                            }
                            Err(e) => {
                                let _ = weak2.update(cx, |this, cx| {
                                    this.uploading = false;
                                    this.error = Some(e.into());
                                    cx.notify();
                                });
                            }
                        },
                        cx,
                    );
                }
            });
        })
        .detach();
    }
}

impl Render for SoundboardEditorModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let sb_blue = theme.color_soundboard;
        let bg_wave = theme.color_bg_dark;
        let border = theme.color_border;
        let text_primary = theme.color_text_primary;
        let text_secondary = theme.color_text_secondary;
        let text_muted = theme.color_text_muted;
        let error_color = theme.color_error;
        let radius_md = theme.radius_md;
        let radius_sm = theme.radius_sm;

        let dur_ms = self.audio.as_ref().map(|a| a.duration_ms.max(1)).unwrap_or(1);
        let sel_ms = self.selected_ms();
        let over_length = sel_ms as i32 > self.config.max_duration_ms;
        let too_short = sel_ms < MIN_CLIP_MS;
        let est_bytes = self.estimated_ogg_bytes();
        let over_size = est_bytes > self.config.max_file_bytes;
        let can_upload = !self.loading
            && !self.uploading
            && self.audio.is_some()
            && !over_length
            && !too_short
            && !self.name.read(cx).value().trim().is_empty();

        let waveform_block = if self.loading {
            div()
                .h(px(124.))
                .rounded(radius_md)
                .border_1()
                .border_color(border)
                .bg(bg_wave)
                .flex()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Spinner::new().size(px(16.)))
                .child(Label::new("Decoding audio…").size(13.).color(text_secondary))
                .into_any_element()
        } else if let Some(ref audio) = self.audio {
            let peaks = audio.peaks.clone();
            let start_frac = (self.start_ms as f32 / dur_ms as f32).clamp(0.0, 1.0);
            let end_frac = (self.end_ms as f32 / dur_ms as f32).clamp(start_frac, 1.0);
            let zoom = self.zoom;
            let view_start = self.view_start;
            let view_span = 1.0 / zoom;
            let view_end = (view_start + view_span).min(1.0);
            let previewing = self.previewing;
            let playhead_abs = start_frac + self.playhead_frac * (end_frac - start_frac);
            let sel_color = if over_length || too_short { error_color } else { sb_blue };
            let dim_bar = text_muted.opacity(0.38);
            let shade = gpui::black().opacity(0.45);
            let playhead_color = theme.color_text_bright;
            let entity = cx.entity().downgrade();

            let x_to_frac = move |x: Pixels, bounds: Bounds<Pixels>| -> f32 {
                let w = f32::from(bounds.size.width).max(1.0);
                let rel = (f32::from(x - bounds.left()) / w).clamp(0.0, 1.0);
                (view_start + rel * view_span).clamp(0.0, 1.0)
            };

            let wave_canvas = canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let w = f32::from(bounds.size.width).max(1.0);
                    let h = f32::from(bounds.size.height).max(1.0);
                    let mid_y = f32::from(bounds.top()) + h * 0.5;

                    let to_x = |frac: f32| -> Pixels {
                        let rel = (frac - view_start) / view_span;
                        bounds.left() + px(rel * w)
                    };

                    // Draw waveform bars inside visible window.
                    let n_bars = ((w / 3.0).floor() as usize).clamp(32, 260);
                    let bar_w = (w / n_bars as f32) * 0.65;
                    let step = w / n_bars as f32;
                    for i in 0..n_bars {
                        let frac = view_start + ((i as f32 + 0.5) / n_bars as f32) * view_span;
                        let b_idx = ((frac * peaks.len() as f32) as usize).min(peaks.len().saturating_sub(1));
                        let amp = peaks.get(b_idx).copied().unwrap_or(0.0);
                        let bar_h = (amp * (h - 18.0)).max(3.0);
                        let in_sel = frac >= start_frac && frac <= end_frac;
                        let bx = bounds.left() + px(i as f32 * step);
                        let by = px(mid_y - bar_h * 0.5);
                        window.paint_quad(gpui::fill(
                            Bounds::new(point(bx, by), size(px(bar_w.max(1.5)), px(bar_h))),
                            if in_sel { sel_color } else { dim_bar },
                        ));
                    }

                    // Dim regions outside [start_frac, end_frac].
                    let sx = to_x(start_frac).clamp(bounds.left(), bounds.right());
                    let ex = to_x(end_frac).clamp(bounds.left(), bounds.right());
                    if sx > bounds.left() {
                        window.paint_quad(gpui::fill(
                            Bounds::new(bounds.origin, size(sx - bounds.left(), bounds.size.height)),
                            shade,
                        ));
                    }
                    if ex < bounds.right() {
                        window.paint_quad(gpui::fill(
                            Bounds::new(point(ex, bounds.top()), size(bounds.right() - ex, bounds.size.height)),
                            shade,
                        ));
                    }
                    // Selection top/bottom highlight strip + left/right drag handles.
                    if ex > sx {
                        window.paint_quad(gpui::fill(
                            Bounds::new(point(sx, bounds.top()), size(ex - sx, px(2.))),
                            sel_color,
                        ));
                        window.paint_quad(gpui::fill(
                            Bounds::new(point(sx, bounds.bottom() - px(2.)), size(ex - sx, px(2.))),
                            sel_color,
                        ));
                    }
                    // Start handle
                    if start_frac >= view_start - 0.02 && start_frac <= view_end + 0.02 {
                        window.paint_quad(gpui::fill(
                            Bounds::new(point(sx - px(2.), bounds.top()), size(px(4.), bounds.size.height)),
                            sel_color,
                        ));
                    }
                    // End handle
                    if end_frac >= view_start - 0.02 && end_frac <= view_end + 0.02 {
                        window.paint_quad(gpui::fill(
                            Bounds::new(point(ex - px(2.), bounds.top()), size(px(4.), bounds.size.height)),
                            sel_color,
                        ));
                    }
                    // Playhead
                    if previewing && playhead_abs >= view_start && playhead_abs <= view_end {
                        let px_pos = to_x(playhead_abs);
                        window.paint_quad(gpui::fill(
                            Bounds::new(point(px_pos - px(1.), bounds.top()), size(px(2.), bounds.size.height)),
                            playhead_color,
                        ));
                    }

                    // Pointer interaction: start handle, end handle, or drag selection window.
                    let ent_down = entity.clone();
                    window.on_mouse_event(move |e: &MouseDownEvent, phase, _, cx| {
                        if phase == DispatchPhase::Bubble
                            && e.button == MouseButton::Left
                            && bounds.contains(&e.position)
                        {
                            cx.stop_propagation();
                            let click_x = f32::from(e.position.x);
                            let sx_f = f32::from(sx);
                            let ex_f = f32::from(ex);
                            let frac = x_to_frac(e.position.x, bounds);
                            let _ = ent_down.update(cx, |this, cx| {
                                this.stop_preview(cx);
                                const GRAB_PX: f32 = 12.0;
                                if (click_x - sx_f).abs() <= GRAB_PX {
                                    this.drag = Some(DragKind::Start);
                                } else if (click_x - ex_f).abs() <= GRAB_PX {
                                    this.drag = Some(DragKind::End);
                                } else if click_x > sx_f && click_x < ex_f {
                                    this.drag = Some(DragKind::Window {
                                        anchor_frac: (frac * 100_000.0) as u32,
                                        orig_start: this.start_ms,
                                        orig_end: this.end_ms,
                                    });
                                } else {
                                    // Snap nearest handle to click position.
                                    let target_ms = (frac * dur_ms as f32).round() as u32;
                                    if (click_x - sx_f).abs() <= (click_x - ex_f).abs() {
                                        this.start_ms = target_ms.min(this.end_ms.saturating_sub(MIN_CLIP_MS));
                                        this.drag = Some(DragKind::Start);
                                    } else {
                                        this.end_ms = target_ms.max(this.start_ms + MIN_CLIP_MS).min(dur_ms);
                                        this.drag = Some(DragKind::End);
                                    }
                                }
                                cx.notify();
                            });
                        }
                    });

                    let ent_move = entity.clone();
                    window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                        if phase == DispatchPhase::Bubble && e.dragging() {
                            let frac = x_to_frac(e.position.x, bounds);
                            let _ = ent_move.update(cx, |this, cx| {
                                let Some(drag) = this.drag else { return };
                                let ms = (frac * dur_ms as f32).round() as u32;
                                match drag {
                                    DragKind::Start => {
                                        this.start_ms = ms.min(this.end_ms.saturating_sub(MIN_CLIP_MS));
                                    }
                                    DragKind::End => {
                                        this.end_ms = ms.max(this.start_ms + MIN_CLIP_MS).min(dur_ms);
                                    }
                                    DragKind::Window { anchor_frac, orig_start, orig_end } => {
                                        let len = orig_end.saturating_sub(orig_start);
                                        let delta_frac = frac - (anchor_frac as f32 / 100_000.0);
                                        let delta_ms = (delta_frac * dur_ms as f32).round() as i64;
                                        let new_start = (orig_start as i64 + delta_ms)
                                            .clamp(0, dur_ms.saturating_sub(len) as i64) as u32;
                                        this.start_ms = new_start;
                                        this.end_ms = new_start + len;
                                    }
                                }
                                cx.notify();
                            });
                        }
                    });

                    let ent_up = entity.clone();
                    window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                        if phase == DispatchPhase::Bubble {
                            let _ = ent_up.update(cx, |this, cx| {
                                if this.drag.take().is_some() {
                                    cx.notify();
                                }
                            });
                        }
                    });
                },
            )
            .size_full();

            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .id("sb-waveform-box")
                        .relative()
                        .h(px(124.))
                        .w_full()
                        .overflow_hidden()
                        .rounded(radius_md)
                        .border_1()
                        .border_color(if over_length || too_short { error_color } else { border })
                        .bg(bg_wave)
                        .cursor_ew_resize()
                        .child(wave_canvas),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Button::new(
                                        "sb-editor-preview",
                                        if self.previewing { "Stop" } else { "Preview" },
                                    )
                                    .variant(if self.previewing {
                                        ButtonVariant::Primary
                                    } else {
                                        ButtonVariant::Secondary
                                    })
                                    .size(ButtonSize::Sm)
                                    .icon(if self.previewing {
                                        IconName::ContentPause
                                    } else {
                                        IconName::ContentPlay
                                    })
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.toggle_preview(cx);
                                    })),
                                )
                                .child(
                                    Label::new(SharedString::from(format!(
                                        "{} – {}",
                                        format_time_ms(self.start_ms),
                                        format_time_ms(self.end_ms)
                                    )))
                                    .font(FontRole::Mono)
                                    .size(11.5)
                                    .color(text_secondary),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .id("sb-zoom-out")
                                        .flex()
                                        .size(px(24.))
                                        .items_center()
                                        .justify_center()
                                        .rounded(radius_sm)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.color_surface_hover))
                                        .tooltip(title_tooltip("Zoom out"))
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                            this.set_zoom(this.zoom * 0.5, cx);
                                        }))
                                        .child(Icon::new(IconName::PictureZoomOut).size(px(14.)).color(text_secondary)),
                                )
                                .child(
                                    Label::new(SharedString::from(format!("{}×", self.zoom.round() as u32)))
                                        .font(FontRole::Meta)
                                        .size(11.)
                                        .color(text_muted),
                                )
                                .child(
                                    div()
                                        .id("sb-zoom-in")
                                        .flex()
                                        .size(px(24.))
                                        .items_center()
                                        .justify_center()
                                        .rounded(radius_sm)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.color_surface_hover))
                                        .tooltip(title_tooltip("Zoom in"))
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                            this.set_zoom(this.zoom * 2.0, cx);
                                        }))
                                        .child(Icon::new(IconName::PictureZoomIn).size(px(14.)).color(text_secondary)),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .child(
                            Label::new(SharedString::from(format!(
                                "Clip length: {} / {:.1}s max",
                                format_time_ms(sel_ms),
                                self.config.max_duration_ms as f32 / 1000.0
                            )))
                            .size(11.5)
                            .color(if over_length || too_short { error_color } else { text_muted }),
                        )
                        .child(
                            Label::new(SharedString::from(format!(
                                "Est. size: ~{} / {} max",
                                format_size(est_bytes.max(0) as u64),
                                format_size(self.config.max_file_bytes.max(0) as u64)
                            )))
                            .size(11.5)
                            .color(if over_size { error_color } else { text_muted }),
                        ),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };

        let emoji_picker_layer = self.render_emoji_picker(window, cx);
        let has_emoji = !self.emoji.is_empty();
        let chosen_emoji = self.emoji.clone();
        let emoji_anchor = self.emoji_anchor.clone();
        let hover_bg = theme.color_surface_hover;
        let bg_light = theme.color_bg_light;

        let on_close_cancel = self.on_close.clone();
        let on_close_modal = self.on_close.clone();
        let body = div()
            .occlude()
            .w(px(560.))
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(border)
            .bg(theme.color_bg_secondary)
            .shadow_lg()
            .flex()
            .flex_col()
            .gap_4()
            .p_5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(Label::new("Upload Sound").font(FontRole::Display).size(16.).weight(600.).color(theme.color_text_bright))
                            .child(Label::new(self.source_name.clone()).size(12.).color(text_muted)),
                    )
                    .child(
                        Button::new("sb-editor-repick", "Change file")
                            .variant(ButtonVariant::Ghost)
                            .size(ButtonSize::Sm)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.pick_another_file(cx);
                            })),
                    ),
            )
            .child(waveform_block)
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(Label::new("SOUND NAME").size(11.).weight(600.).tracking(0.06).color(text_muted))
                            .child(
                                InputBox::new("sb-editor-name", &self.name)
                                    .text(13., 400)
                                    .pad(10., 7.)
                                    .bg(bg_light),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(Label::new("EMOJI").size(11.).weight(600.).tracking(0.06).color(text_muted))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .id("sb-editor-emoji-btn")
                                            .relative()
                                            .flex()
                                            .h(px(34.))
                                            .min_w(px(44.))
                                            .px_2p5()
                                            .items_center()
                                            .justify_center()
                                            .gap_1p5()
                                            .rounded(radius_sm)
                                            .border_1()
                                            .border_color(if self.emoji_picker.is_some() { sb_blue } else { border })
                                            .bg(bg_light)
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(hover_bg))
                                            .tooltip(title_tooltip(if has_emoji { "Change emoji" } else { "Pick an emoji (optional)" }))
                                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                                this.toggle_emoji_picker(window, cx);
                                            }))
                                            .child(
                                                canvas(move |b, _, _| emoji_anchor.set(b), |_, _, _, _| {})
                                                    .absolute()
                                                    .size_full(),
                                            )
                                            .child(if has_emoji {
                                                Label::new(chosen_emoji.clone()).size(18.).line_height(18.).into_any_element()
                                            } else {
                                                Icon::new(IconName::ShellSmile).size(px(17.)).color(text_muted).into_any_element()
                                            }),
                                    )
                                    .when(has_emoji, |el| {
                                        el.child(
                                            div()
                                                .id("sb-editor-emoji-clear")
                                                .flex()
                                                .size(px(34.))
                                                .items_center()
                                                .justify_center()
                                                .rounded(radius_sm)
                                                .border_1()
                                                .border_color(border)
                                                .bg(bg_light)
                                                .cursor_pointer()
                                                .hover(move |s| s.bg(hover_bg))
                                                .tooltip(title_tooltip("Remove emoji"))
                                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                                    this.emoji = SharedString::default();
                                                    cx.notify();
                                                }))
                                                .child(Icon::new(IconName::Close).size(px(13.)).color(text_muted)),
                                        )
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(Label::new("DEFAULT VOLUME").size(11.).weight(600.).tracking(0.06).color(text_muted))
                            .child(
                                Label::new(SharedString::from(format!("{}%", self.volume_percent)))
                                    .font(FontRole::Meta)
                                    .size(11.5)
                                    .color(text_primary),
                            ),
                    )
                    .child(
                        Slider::new("sb-editor-volume", self.volume_percent as f32, 10.0, 200.0)
                            .ticks([100.0])
                            .on_change(cx.listener(|this, v: &f32, _, cx| {
                                let pct = if (*v - 100.0).abs() <= 4.0 { 100 } else { v.round() as i32 };
                                this.volume_percent = pct.clamp(10, 200);
                                if this.previewing {
                                    actions::soundboard::set_preview_gain(this.volume_percent as f32 / 100.0);
                                }
                                cx.notify();
                            })),
                    ),
            )
            .when_some(self.error.clone(), |this, err| {
                this.child(
                    div()
                        .rounded(radius_sm)
                        .bg(error_color.opacity(0.12))
                        .px_3()
                        .py_2()
                        .child(Label::new(err).size(12.).color(error_color)),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .pt_1()
                    .child(
                        Button::new("sb-editor-cancel", "Cancel")
                            .variant(ButtonVariant::Ghost)
                            .on_click(move |_, window, cx| {
                                actions::soundboard::stop_preview();
                                on_close_cancel(window, cx);
                            }),
                    )
                    .child(
                        Button::new(
                            "sb-editor-upload",
                            if self.uploading { "Uploading…" } else { "Upload" },
                        )
                        .variant(ButtonVariant::Primary)
                        .disabled(!can_upload)
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.upload(window, cx);
                        })),
                    ),
            );

        let picker_open = self.emoji_picker.is_some();
        let enter_weak = cx.weak_entity();
        let close_weak = cx.weak_entity();
        let modal = Modal::new("sb-upload-editor-modal", true)
            .when(!picker_open && can_upload, |m| {
                m.on_enter(move |window, cx| {
                    let _ = enter_weak.update(cx, |this, cx| this.upload(window, cx));
                })
            })
            .on_close(move |_, window, cx| {
                let closed_picker = close_weak
                    .update(cx, |this, cx| {
                        if this.emoji_picker.is_some() {
                            this.emoji_picker = None;
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !closed_picker {
                    actions::soundboard::stop_preview();
                    on_close_modal(window, cx);
                }
            })
            .child(body);

        div().child(modal).children(emoji_picker_layer)
    }
}
