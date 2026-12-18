//! One search result (`SearchResult` in `SearchResultsPanel.tsx`): a card with the quoted line of
//! a reply, the avatar, the sender's name and time, the body with the matched words marked
//! (`line-clamp-6`), and the attachments' tiles (pictures through the chat's pipeline:
//! [`tile_source`], in the boxes of [`tile_box`]) and file rows; "Jump" shows on hover.
//!
//! Heights are computed here, exactly, for every result (the panel's list is windowed: its rows'
//! offsets must be known up front); the body's layout is built again only for the rows on screen.
//! The body is one paragraph laid out by `decibell-text` from the message's rich-text document,
//! each text run split where the highlighter marks it (`<mark>`: `rounded-sm bg-accent-mid
//! text-text-bright`, drawn as a chip behind the run).
//!
//! Differences from the renderer's `MessageText` inside a result (not seen in search results of
//! the fixtures; listed in CONVENTIONS): fenced code blocks and display formulas are drawn as
//! monospace text in the paragraph (the renderer draws its `CodeBlock` / KaTeX boxes), inline
//! formulas as their TeX source in inline code.

use std::rc::Rc;
use std::sync::Arc;

use decibell_attachments::AttachmentKind;
use decibell_chat_content::attachments::{audio_card_height, endpoint_known, picture_source, poster_source};
use decibell_chat_content::pictures::{Fit, PicKey, Source, Spec};
use decibell_chat_content::sizing::{FALLBACK_H, FALLBACK_W};
use decibell_chat_content::style::ContentStyle;
use decibell_model::{Model, ServerId};
use decibell_model::chat::{Attachment, DecryptError, Message};
use decibell_richtext::{Document, EmojiAsset, MentionKind, ParseOptions, SpanKind};
use decibell_text::{Chip, Engine, FontSpec, Layout, LineHeight, OverflowWrap, ParagraphBuilder, TextStyle, WhiteSpace, Wrapping};
use decibell_ui::{ActiveTheme as _, FontRole, Theme};
use gpui::{
    App, Bounds, Element, ElementId, GlobalElementId, Hsla, InspectorElementId, LayoutId, Pixels, SharedString, Style, Window, point, px, size,
};

use crate::highlight::Highlighter;

/// The card's frame (`mb-1.5 rounded-lg border px-3 py-2.5`).
pub const CARD_GAP: f32 = 6.;
pub const CARD_BORDER: f32 = 1.;
pub const CARD_PAD_X: f32 = 12.;
pub const CARD_PAD_Y: f32 = 10.;
/// `UserAvatar size={32}` and `gap-2.5`.
pub const AVATAR: f32 = 32.;
pub const AVATAR_GAP: f32 = 10.;
/// The header's `pr-12`.
pub const HEADER_PAD_RIGHT: f32 = 48.;
/// `mt-0.5` over the body.
pub const BODY_TOP: f32 = 2.;
/// The quoted line: 12 px text (line height 18) and `mb-1`.
pub const REPLY_LINE: f32 = 18.;
pub const REPLY_GAP: f32 = 4.;
/// Media tiles: `mt-2`, then their row ([`tile_box`]); a file row: `mt-2`, `border py-1.5`
/// around a 13 px line.
pub const MEDIA_TOP: f32 = 8.;
pub const FILE_TOP: f32 = 8.;
/// The space between a result's tiles (`gap-1.5`).
pub const TILE_GAP: f32 = 6.;
/// The tallest a tile gets: a lone picture's box is at most the column's width and this tall.
pub const TILE_MAX_H: f32 = 200.;
/// The least a lone picture's box gets on either side: the renderer's `h-16 w-16` tile (a smaller
/// picture, or a very wide or tall one, is scaled to fill it and cropped).
pub const TILE_MIN: f32 = 64.;
/// A channel's heading over its results: `mt-3`, a 12 px line, `mb-1.5`.
pub const HEADING: f32 = 12. + 18. + 6.;
/// The heading's `mt-3` past the card above's `mb-1.5` (the two collapse).
pub const HEADING_AFTER_CARD: f32 = HEADING - CARD_GAP;
/// The sentinel under the last result (`h-10`) and the scroller's `pb-3`.
pub const SENTINEL: f32 = 40.;
pub const LIST_PAD_BOTTOM: f32 = 12.;
/// The list's `px-2`.
pub const LIST_PAD_X: f32 = 8.;
/// The line clamp of a result's body.
pub const BODY_LINES: u16 = 6;

/// `pre-wrap break-words [overflow-wrap:anywhere]`, at most six lines.
const BODY_WRAPPING: Wrapping = Wrapping {
    white_space: WhiteSpace::PreWrap,
    overflow_wrap: OverflowWrap::Anywhere,
    max_lines: BODY_LINES,
    ..Wrapping::NORMAL
};

/// The text styles and colours of a result, made once per theme / text size / scale.
pub struct ResultStyle {
    pub key: u64,
    pub scale: f32,
    pub family: gpui::SharedString,
    pub mono_family: gpui::SharedString,
    pub body: TextStyle,
    pub meta_size: f32,
    pub name: TextStyle,
    pub time: TextStyle,
    pub notice: TextStyle,
    /// A file row's name (`text-[13px] font-medium`) and size (`text-[12px]`).
    pub file_name: TextStyle,
    pub file_size: TextStyle,
    pub file_line: f32,
    /// The header's height and where its baseline sits (`flex items-baseline`).
    pub header_height: f32,
    pub name_top: f32,
    pub time_top: f32,
    pub primary: Hsla,
    pub bright: Hsla,
    pub muted: Hsla,
    pub link: Hsla,
    pub mark: Hsla,
    pub code_background: Hsla,
    pub radius_sm: f32,
}

impl ResultStyle {
    pub fn new(scale: f32, cx: &mut App) -> ResultStyle {
        let engine = Engine::global(cx);
        let theme = cx.theme();
        Self::build(&engine, theme, scale)
    }

    fn build(engine: &Engine, theme: &Theme, scale: f32) -> ResultStyle {
        // The body's `letter-spacing` (an em of the 16 px root) reaches every text.
        let tracking = theme.palette.t_ls_body * 16.;
        let face = |role: FontRole, weight: u16, italic: bool| engine.face(&FontSpec { family: theme.font(role), weight, italic });
        let text = |role: FontRole, size: f32, weight: u16, color: Hsla| {
            TextStyle::new(face(role, weight, false), size, color).leading(1.5).letter_spacing(tracking)
        };
        let scaled = &theme.scaled;
        let body = TextStyle::new(face(FontRole::Sans, 400, false), scaled.text_body, theme.color_text_primary)
            .leading(theme.palette.t_lh_body)
            .letter_spacing(tracking);
        let name = text(FontRole::Channel, 14., 600, theme.color_text_primary);
        let time = text(FontRole::Meta, 12., 400, theme.color_text_muted);
        let notice = TextStyle::new(face(FontRole::Sans, 400, true), scaled.text_body, theme.color_text_muted)
            .leading(theme.palette.t_lh_body)
            .letter_spacing(tracking);
        // `flex items-baseline`: the tallest ascent and descent above and below the shared
        // baseline set the line.
        let name_layout = engine.label_layout("Ag", &name, Wrapping::NOWRAP, f32::INFINITY, scale);
        let time_layout = engine.label_layout("Ag", &time, Wrapping::NOWRAP, f32::INFINITY, scale);
        let baseline = name_layout.first_baseline().max(time_layout.first_baseline());
        let below = (name_layout.height() - name_layout.first_baseline()).max(time_layout.height() - time_layout.first_baseline());
        let header_height = layout_unit(baseline + below);
        let key = {
            use std::hash::{Hash, Hasher};
            let mut hasher = decibell_text::KeyHasher::default();
            (theme.id.index(), scale.to_bits(), scaled.text_body.to_bits(), scaled.text_meta.to_bits()).hash(&mut hasher);
            hasher.finish()
        };
        ResultStyle {
            key,
            scale,
            family: theme.font(FontRole::Sans),
            mono_family: theme.font(FontRole::Mono),
            body,
            meta_size: scaled.text_meta,
            name,
            time,
            notice,
            file_name: text(FontRole::Sans, 13., 500, theme.color_text_primary),
            file_size: text(FontRole::Sans, 12., 400, theme.color_text_muted),
            file_line: 13. * 1.5,
            header_height,
            name_top: baseline - name_layout.first_baseline(),
            time_top: baseline - time_layout.first_baseline(),
            primary: theme.color_text_primary,
            bright: theme.color_text_bright,
            muted: theme.color_text_muted,
            link: theme.color_accent,
            mark: theme.color_accent_mid,
            code_background: theme.color_bg_darkest,
            radius_sm: theme.radius_sm.into(),
        }
    }

    /// A run of the body in the grammar's style bits (`<strong>` 700, `<em>` slanted, `<code>`
    /// mono at 0.85 em in a chip).
    fn run(&self, engine: &Engine, bits: decibell_richtext::Style, color: Hsla) -> TextStyle {
        let code = bits.is_code();
        let face = engine.face(&FontSpec {
            family: if code { self.mono_family.clone() } else { self.family.clone() },
            weight: if bits.is_bold() { 700 } else { 400 },
            italic: bits.is_italic(),
        });
        let mut style = TextStyle { face, size: if code { self.body.size * 0.85 } else { self.body.size }, color, ..self.body };
        style.underline = bits.is_underline();
        style.strikethrough = bits.is_strike();
        if code {
            style.chip = Some(Chip { background: self.code_background, radius: self.radius_sm, pad_x: 6., pad_y: 2. });
        }
        style
    }

    /// `<mark>`: the run in `text-text-bright` on `bg-accent-mid rounded-sm`.
    fn marked(&self, mut run: TextStyle) -> TextStyle {
        run.color = self.bright;
        run.chip = Some(Chip { background: self.mark, radius: self.radius_sm, pad_x: 0., pad_y: 0. });
        run
    }
}

/// Blink's `LayoutUnit`: 1/64 px, rounded up.
fn layout_unit(value: f32) -> f32 {
    (value * 64.).ceil() / 64.
}

/// A result's body, laid out for one width.
pub struct Body {
    pub layout: Rc<Layout>,
    /// The emoji drawn in the text's boxes: (box tag, asset).
    pub emoji: Vec<(u32, EmojiAsset)>,
}

/// Lays out `message`'s body at `width` with `highlight`'s marks.
pub fn body(
    message: &Message,
    highlight: Option<&Highlighter>,
    width: f32,
    style: &ResultStyle,
    engine: &Rc<Engine>,
    server: Option<ServerId>,
    cx: Option<&App>,
) -> Body {
    let source: &str = &message.content;
    let document: Document = decibell_richtext::parse(source, &ParseOptions::default());
    let emoji_size = document.jumbo_size().unwrap_or(decibell_richtext::INLINE_EMOJI_SIZE) as f32;
    let mut builder = ParagraphBuilder::new(engine, &style.body, BODY_WRAPPING, style.scale);
    let mut emoji = Vec::new();
    let mut texts = 0u32;
    let push = |builder: &mut ParagraphBuilder, text: &str, run: TextStyle, tag: u32| match highlight {
        Some(h) => {
            let mut last = 0;
            for mark in h.marks(text) {
                if mark.start > last {
                    builder.text(&text[last..mark.start], &run, tag);
                }
                builder.text(&text[mark.clone()], &style.marked(run), tag);
                last = mark.end;
            }
            if last < text.len() {
                builder.text(&text[last..], &run, tag);
            }
        }
        None => {
            builder.text(text, &run, tag);
        }
    };
    // Blocks (a code block, a display formula) are lines of their own: a line break between
    // two blocks unless the text before already ends in one.
    let mut index = 0u32;
    let mut ends_in_break = true;
    // (tag, span); `None`: a line break between blocks.
    let mut spans: Vec<(u32, Option<&decibell_richtext::Span>)> = Vec::with_capacity(document.spans().len());
    for block in document.blocks() {
        let (first, list): (u32, &[decibell_richtext::Span]) = match block {
            decibell_richtext::Block::Paragraph(list) => (index, list),
            decibell_richtext::Block::Code(span) | decibell_richtext::Block::Math(span) => (index, std::slice::from_ref(span)),
        };
        if texts > 0 && !ends_in_break {
            spans.push((u32::MAX - 9, None));
        }
        for (offset, span) in list.iter().enumerate() {
            spans.push((first + offset as u32, Some(span)));
            let text = document.text(source, span);
            if !text.is_empty() {
                ends_in_break = text.ends_with('\n');
            }
        }
        texts += 1;
        index += list.len() as u32;
    }
    for (tag, span) in spans {
        let Some(span) = span else {
            builder.text("\n", &style.body, tag);
            continue;
        };
        let text = document.text(source, span);
        match span.kind {
            SpanKind::Text => push(&mut builder, text, style.run(engine, span.style, style.primary), tag),
            SpanKind::Link { .. } => push(&mut builder, text, style.run(engine, span.style, style.link), tag),
            SpanKind::Mention(kind) => {
                let (label, tint): (String, Hsla) = match (kind, cx) {
                    (MentionKind::Everyone, _) => ("@everyone".to_string(), style.link),
                    (MentionKind::Here, _) => ("@here".to_string(), style.link),
                    (MentionKind::User(uid), Some(cx)) => {
                        let fallback: SharedString = format!("user-{uid}").into();
                        let name = decibell_common::display_name(server, uid, &fallback, cx);
                        (format!("@{name}"), style.link)
                    }
                    (MentionKind::Role(role_id), Some(cx)) => {
                        let role = server
                            .and_then(|s| cx.try_global::<Model>().and_then(|m| m.community(s, cx)))
                            .and_then(|c| c.roles.read(cx).get(role_id).cloned());
                        match role {
                            Some(r) => (
                                format!("@{}", r.name),
                                if r.color != 0 { gpui::rgb(r.color).into() } else { style.link },
                            ),
                            None => ("@deleted-role".to_string(), style.link),
                        }
                    }
                    _ => (text.to_string(), style.link),
                };
                let mut run = style.run(engine, span.style, tint);
                run.chip = Some(Chip {
                    background: Hsla { a: 0.16, ..tint },
                    radius: style.radius_sm.max(4.),
                    pad_x: 4.,
                    pad_y: 1.,
                });
                push(&mut builder, &label, run, tag);
            }
            SpanKind::Emoji { asset } => {
                let device_px = (emoji_size * style.scale).round() as u32;
                match asset.filter(|asset| engine.emoji.prepare(*asset, device_px).is_some()) {
                    Some(asset) => {
                        // Twemoji.tsx: an inline-block of the emoji size, `align-[-0.2em]`.
                        builder.inline_box(emoji_size, emoji_size, 0.2 * style.body.size, tag);
                        emoji.push((tag, asset));
                    }
                    None => {
                        let mut run = style.run(engine, span.style, style.primary);
                        run.size = emoji_size;
                        run.line_height = LineHeight::Factor(1.);
                        builder.text(text, &run, tag);
                    }
                }
            }
            SpanKind::Math => push(&mut builder, text, style.run(engine, span.style | decibell_richtext::Style::CODE, style.primary), tag),
            SpanKind::CodeBlock { .. } | SpanKind::DisplayMath => {
                let mut run = style.run(engine, decibell_richtext::Style::CODE, style.primary);
                run.chip = None;
                push(&mut builder, text, run, tag);
            }
        }
    }
    if message.edited_at > 0 {
        // `ml-1 text-meta text-text-muted`.
        let mut run = style.body;
        run.size = style.meta_size;
        run.color = style.muted;
        run.margin_start = 4.;
        run.selectable = false;
        builder.text("(edited)", &run, u32::MAX - 8);
    }
    let paragraph = Rc::new(builder.build());
    Body { layout: Rc::new(Layout::new(paragraph, width, engine)), emoji }
}

/// `text` as runs of `run`, the parts `highlight` marks as `<mark>`s (a file name:
/// `highlight(a.filename)`).
pub fn marked_runs(text: &str, highlight: Option<&Highlighter>, run: TextStyle, style: &ResultStyle) -> Vec<(String, TextStyle)> {
    let mut out = Vec::new();
    let mut last = 0;
    if let Some(h) = highlight {
        for mark in h.marks(text) {
            if mark.start > last {
                out.push((text[last..mark.start].to_string(), run));
            }
            out.push((text[mark.clone()].to_string(), style.marked(run)));
            last = mark.end;
        }
    }
    if last < text.len() {
        out.push((text[last..].to_string(), run));
    }
    out
}

/// What a result shows under its header.
pub fn has_text(message: &Message) -> bool {
    message.decrypt_error.is_some() || !message.content.is_empty()
}

/// Media tiles (`kind image | video`, not purged) and file rows (the rest).
pub fn split_attachments(message: &Message) -> (Vec<&Attachment>, Vec<&Attachment>) {
    message.attachments.iter().partition(|a| is_tile(a))
}

/// The tiles a result draws: its first four media (`media.slice(0, 4)`; the fourth under "+N"
/// when there are more).
pub const TILES: usize = 4;

/// A tile's box (width, height) when `shown` tiles share the row of a column `column` px wide.
/// Owner decision 2026-12-08 (*native only*: the renderer's tiles are 64 px squares): bigger
/// pictures, though not the chat's size. A lone picture keeps its shape, scaled down to fit the
/// column's width and [`TILE_MAX_H`] (never up), at least [`TILE_MIN`] a side (cropped to fill
/// then); one with no recorded size gets the chat's 260 × 180 fallback, fitted the same way. Two to
/// four share the row as equal squares. Whole pixels.
pub fn tile_box(a: &Attachment, shown: usize, column: f32) -> (f32, f32) {
    let column = column.max(TILE_MIN);
    if shown <= 1 {
        let (w, h) = if a.width == 0 || a.height == 0 { (FALLBACK_W, FALLBACK_H) } else { (a.width as f32, a.height as f32) };
        let fit = (column / w).min(TILE_MAX_H / h).min(1.);
        ((w * fit).round().clamp(TILE_MIN, column), (h * fit).round().clamp(TILE_MIN, TILE_MAX_H))
    } else {
        let side = ((column - (shown - 1) as f32 * TILE_GAP) / shown as f32).floor().clamp(1., TILE_MAX_H);
        (side, side)
    }
}

/// How many tiles a result with `media` pictures and videos draws.
pub fn tiles_shown(media: usize) -> usize {
    media.min(TILES)
}

/// The height of a result's tile row (its `mt-2` excluded): its tallest tile.
pub fn tile_row_height(media: &[&Attachment], column: f32) -> f32 {
    let shown = tiles_shown(media.len());
    media.iter().take(TILES).map(|a| tile_box(a, shown, column).1).fold(0., f32::max)
}

/// The picture a media tile shows (`thumbUrl`): a GIF's original (it plays), else the server
/// thumbnail picked for its `w` × `h` box at the device pixels, else an image's original. `None`:
/// a video without a poster (the tile shows the film icon and no play badge).
pub fn tile_source(server: ServerId, a: &Attachment, w: f32, h: f32, scale: f32) -> Option<Source> {
    match a.kind {
        AttachmentKind::Video => poster_source(server, a, w, h, scale),
        _ => Some(picture_source(server, a, w, h, scale)),
    }
}

/// The key a tile's picture is decoded for: its `w` × `h` box, covered (`object-cover`).
pub fn tile_key(source: Source, w: f32, h: f32, scale: f32) -> PicKey {
    PicKey::new(source, Spec { width: w, height: h, scale, fit: Fit::Cover, upscale: true })
}

/// The keys of `message`'s tiles that have a picture, in a column `column` px wide.
pub fn tile_keys(server: ServerId, message: &Message, column: f32, scale: f32) -> impl Iterator<Item = PicKey> + '_ {
    let shown = tiles_shown(message.attachments.iter().filter(|a| is_tile(a)).count());
    message.attachments.iter().filter(|a| is_tile(a)).take(TILES).filter_map(move |a| {
        let (w, h) = tile_box(a, shown, column);
        tile_source(server, a, w, h, scale).map(|source| tile_key(source, w, h, scale))
    })
}

/// Whether a tile can fetch anything yet: the community named its attachment endpoint
/// (`buildAttachmentUrl` gives null until then; the tiles show their dark ground meanwhile).
pub fn tiles_fetchable(server: ServerId, cx: &App) -> bool {
    endpoint_known(server, cx)
}

/// A media tile's attachment (`kind image | video`, not purged); the rest are file rows.
fn is_tile(a: &Attachment) -> bool {
    matches!(a.kind, AttachmentKind::Image | AttachmentKind::Video) && a.purged_at == 0
}

/// An attachment drawn as the chat's audio card in its result (play, the seek track, the time, the
/// volume) instead of a file row: audio still on the server. The owner's decision (2026-12-08); the
/// renderer's panel draws a file row.
pub fn is_audio_card(a: &Attachment) -> bool {
    a.kind == AttachmentKind::Audio && a.purged_at == 0
}

/// How the results' audio cards are sized: the chat's card ([`audio_card_height`]) as wide as the
/// result's column (at most the chat's 400 px), with the "Failed to load" line of the attachment
/// whose player failed.
pub struct AudioSizing<'a> {
    pub style: &'a ContentStyle,
    pub width: f32,
    pub failed: Option<&'a (i64, SharedString)>,
}

impl AudioSizing<'_> {
    /// The card's width in a column `column` px wide.
    pub fn width_in(column: f32) -> f32 {
        column.min(AUDIO_CARD_MAX)
    }

    pub fn height(&self, a: &Attachment) -> f32 {
        audio_card_height(a, self.width, self.style, self.failed)
    }
}

/// The chat's `max-w-[400px]` of an audio card.
const AUDIO_CARD_MAX: f32 = 400.;

/// A file row's height: `border` + `py-1.5` around the 13 px line.
pub fn file_row_height(style: &ResultStyle) -> f32 {
    2. * CARD_BORDER + 12. + style.file_line
}

/// The card's height for `message` (its `mb-1.5` included), `body` laid out at the column's width
/// (`column` px).
pub fn card_height(message: &Message, body: Option<&Body>, decrypt_line: f32, column_w: f32, style: &ResultStyle, audio: &AudioSizing) -> f32 {
    let mut column = style.header_height;
    if message.decrypt_error.is_some() {
        column += BODY_TOP + decrypt_line.max(12.);
    } else if let Some(body) = body {
        column += BODY_TOP + body.layout.height();
    }
    let (media, files) = split_attachments(message);
    if !media.is_empty() {
        column += MEDIA_TOP + tile_row_height(&media, column_w);
    }
    for a in files {
        column += FILE_TOP + if is_audio_card(a) { audio.height(a) } else { file_row_height(style) };
    }
    let reply = if message.reply.is_some() { REPLY_LINE + REPLY_GAP } else { 0. };
    2. * CARD_BORDER + 2. * CARD_PAD_Y + reply + column.max(AVATAR) + CARD_GAP
}

/// The width of a result's text column in a list `content` px wide.
pub fn column_width(content: f32) -> f32 {
    (content - 2. * CARD_BORDER - 2. * CARD_PAD_X - AVATAR - AVATAR_GAP).max(1.)
}

/// `decryptErrorText` for a result (the panel says it the same for every reason).
pub fn decrypt_text(_: &DecryptError) -> &'static str {
    "This message couldn't be decrypted."
}

/// `formatFileSize`.
pub fn format_file_size(bytes: i64) -> String {
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", b / 1024.)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", b / 1024. / 1024.)
    } else {
        format!("{:.1} GB", b / 1024. / 1024. / 1024.)
    }
}

/// Draws a [`Body`]: the paragraph and its emoji, at exactly the layout's size.
pub struct BodyText {
    body: Rc<Body>,
}

impl BodyText {
    pub fn new(body: Rc<Body>) -> Self {
        Self { body }
    }
}

impl Element for BodyText {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let mut style = Style::default();
        let scale = window.scale_factor();
        let snap = |value: f32| (value * scale).ceil() / scale;
        style.size.width = px(snap(self.body.layout.width())).into();
        style.size.height = px(snap(self.body.layout.height())).into();
        style.flex_shrink = 0.;
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, _: Bounds<Pixels>, _: &mut (), _: &mut Window, _: &mut App) {}

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout = &self.body.layout;
        layout.paint(bounds.origin, &decibell_text::PaintOptions::default(), window, cx);
        if self.body.emoji.is_empty() {
            return;
        }
        let engine = Engine::global(cx);
        for (tag, [x, y, width, height]) in layout.boxes() {
            let Some((_, asset)) = self.body.emoji.iter().find(|(known, _)| *known == tag) else { continue };
            let at = point(bounds.origin.x + px(x), bounds.origin.y + px(y));
            engine.emoji.paint(*asset, Bounds::new(at, size(px(width), px(height))), window, cx);
        }
    }
}

/// The results' rows as the windowed list draws them: a channel's heading, a result, the
/// sentinel ("Loading more…" / "That's everything.").
#[derive(Clone)]
pub enum Item {
    /// `first`: the list's first row. A later heading's `mt-3` collapses with the `mb-1.5` of the
    /// card above it (block margins): 6 px more, not 12.
    Heading { channel: gpui::SharedString, first: bool },
    Result(Arc<Message>),
    Sentinel,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(width: u32, height: u32) -> Attachment {
        Attachment {
            id: 1,
            message_id: 1,
            kind: AttachmentKind::Image,
            filename: "a.png".into(),
            mime: "image/png".into(),
            size_bytes: 1,
            url: SharedString::default(),
            position: 0,
            created_at: 0,
            purged_at: 0,
            width,
            height,
            thumbnail_size_bytes: 0,
            thumbnail_sizes_mask: 0,
            duration_ms: 0,
            placeholder: SharedString::default(),
            encrypted: false,
            key_b64: None,
            chunk_bytes: 0,
        }
    }

    /// The panel's column beside the chat (400 px panel) and floating (360 px), while the list
    /// scrolls (its 10 px bar taken: 315 and 275 px without).
    const WIDE: f32 = 305.;
    const FLOATING: f32 = 265.;

    #[test]
    fn a_lone_picture_keeps_its_shape_within_the_column_and_200_px() {
        // A 16:9 screenshot: as wide as the column.
        assert_eq!(tile_box(&picture(1920, 1080), 1, WIDE), (305., 172.));
        assert_eq!(tile_box(&picture(1920, 1080), 1, FLOATING), (265., 149.));
        // A portrait photo: 200 px tall.
        assert_eq!(tile_box(&picture(1536, 2048), 1, WIDE), (150., 200.));
        // Smaller than the cap: its own size, never scaled up.
        assert_eq!(tile_box(&picture(150, 100), 1, WIDE), (150., 100.));
        // Tiny or a sliver: the renderer's 64 px tile at least, cropped to fill.
        assert_eq!(tile_box(&picture(16, 16), 1, WIDE), (64., 64.));
        assert_eq!(tile_box(&picture(4000, 100), 1, WIDE), (305., 64.));
        assert_eq!(tile_box(&picture(50, 3000), 1, WIDE), (64., 200.));
        // No recorded size: the chat's 260 × 180 fallback, fitted.
        assert_eq!(tile_box(&picture(0, 0), 1, WIDE), (260., 180.));
        assert_eq!(tile_box(&picture(0, 0), 1, 200.), (200., 138.));
    }

    #[test]
    fn several_pictures_share_the_row_as_squares() {
        let p = picture(1920, 1080);
        assert_eq!(tile_box(&p, 2, WIDE), (149., 149.));
        assert_eq!(tile_box(&p, 3, WIDE), (97., 97.));
        assert_eq!(tile_box(&p, 4, WIDE), (71., 71.));
        assert_eq!(tile_box(&p, 4, FLOATING), (61., 61.));
        // The squares and their gaps fit the column, the floating one included.
        for column in [WIDE, FLOATING] {
            for shown in 2..=TILES {
                let side = tile_box(&p, shown, column).0;
                assert!(shown as f32 * side + (shown - 1) as f32 * TILE_GAP <= column, "{shown} tiles in {column}");
            }
        }
    }

    #[test]
    fn the_row_is_as_tall_as_its_tallest_tile() {
        let (wide, tall) = (picture(1920, 1080), picture(1536, 2048));
        assert_eq!(tile_row_height(&[&wide], WIDE), 172.);
        assert_eq!(tile_row_height(&[&tall], WIDE), 200.);
        assert_eq!(tile_row_height(&[&wide, &tall], WIDE), 149.);
        // Past four, the fourth carries "+N": four squares.
        let five = [&wide, &wide, &wide, &wide, &tall];
        assert_eq!(tiles_shown(five.len()), TILES);
        assert_eq!(tile_row_height(&five, WIDE), 71.);
    }
}
