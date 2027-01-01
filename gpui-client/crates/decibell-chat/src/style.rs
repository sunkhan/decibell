//! Everything a row takes from the theme, resolved once per (theme, text size, window scale):
//! text styles, colours and the chrome's numbers. Rows are laid out and painted from this and
//! never read the theme themselves, so a scroll frame touches no theme lookups.
//!
//! The numbers are `MessageBubble.tsx`'s Tailwind classes, each named where it is used. Message
//! chrome does not follow the list density (`--ui-row-scale`): only text sizes move, with the
//! user's text size (`theme.scaled`).

use std::hash::{Hash, Hasher};
use std::rc::Rc;

use decibell_text::{CodeStyle, Engine, Face, FontSpec, KeyHasher, LineHeight, MathColors, RichStyle, SpoilerColors, TextStyle};
use decibell_ui::{ActiveTheme as _, FontRole, Theme, hsla};
use gpui::{App, Hsla, Pixels, px};

/// `<body>`'s `letter-spacing: var(--t-ls-body)` is an em value computed against the browser's
/// 16 px and inherited as px by all text (as `decibell_ui::Label` does).
const BODY_FONT_SIZE: f32 = 16.;

/// `style={{ paddingLeft: 12 }}` (ChatPanel passes 12: the avatar lines up with the composer card).
pub const ROW_PAD_LEFT: f32 = 12.;
/// `pr-2`.
pub const ROW_PAD_RIGHT: f32 = 8.;
/// Transparent vertical gap above a new message group (outside the hover highlight).
pub const GROUP_MARGIN_TOP: f32 = 8.;
/// Top padding inside a group-opening message's hover highlight.
pub const ROW_PAD_TOP: f32 = 5.;
/// Bottom padding of a group-opening message, matching `GROUPED_PAD_Y` so the vertical gap from
/// the first message in a group to the next continuation row equals the gap between continuation rows.
pub const ROW_PAD_BOTTOM: f32 = GROUPED_PAD_Y;
/// Vertical padding of a grouped continuation row.
pub const GROUPED_PAD_Y: f32 = 2.;
/// Message avatar size and the grouped row's time gutter width (fits flush within a single-line
/// sender header + message body so it never pushes down the first continuation message).
pub const AVATAR: f32 = 40.;
/// Horizontal gap between the avatar and the message content column.
pub const GUTTER: f32 = 14.;
/// `gap-2` between the name and the time.
pub const HEADER_GAP: f32 = 8.;
/// Vertical gap between the sender header and the message body (keeps the username crisp near
/// the top of the 40 px avatar and the first body line cleanly framed above its bottom edge).
pub const BODY_MARGIN_TOP: f32 = 4.;
/// Vertical gap between the sender header and the inline edit card while editing.
pub const EDITOR_MARGIN_TOP: f32 = 4.;
/// Slight scale-up for chat message typography relative to the UI base scale (~15.5 px body /
/// ~16 px sender at default text size, still scaling proportionally with Settings -> Appearance).
pub const CHAT_TEXT_SCALE: f32 = 1.07;

/// Chat message body font size in px, shared by the message canvas, the composer, and the inline
/// message editor so typing and sent messages render identically.
pub fn chat_body_size(theme: &Theme) -> f32 {
    theme.scaled.text_body * CHAT_TEXT_SCALE
}
/// DayDivider: `pt-5 pb-1 pl-3 pr-2 gap-3`.
pub const DIVIDER_PAD_TOP: f32 = 20.;
pub const DIVIDER_PAD_BOTTOM: f32 = 4.;
pub const DIVIDER_GAP: f32 = 12.;
/// ReplyHeader: `MINI_AVATAR_PX`, `mb-1`, `gap-1.5`, the name's `max-w-56`.
pub const REPLY_AVATAR: f32 = 16.;
pub const REPLY_MARGIN_BOTTOM: f32 = 4.;
pub const REPLY_GAP: f32 = 6.;
pub const REPLY_NAME_MAX: f32 = 224.;
/// The floating hover action dock: straddles the top-right edge of the hovered message (`-16 px`
/// above `bubble_y`, clamped inside the viewport), housing `30 × 28 px` icon buttons in `3 px`
/// bar padding with a vertical hairline before Delete.
pub const ACTION_W: f32 = 30.;
pub const ACTION_H: f32 = 28.;
pub const ACTION_GAP: f32 = 2.;
pub const ACTION_BAR_PAD: f32 = 3.;
pub const ACTION_DIVIDER_W: f32 = 1.;
pub const ACTION_DIVIDER_GAP: f32 = 4.;
pub const ACTION_DIVIDER_H: f32 = 16.;
pub const ACTION_RIGHT: f32 = 14.;
pub const ACTION_OVERHANG: f32 = 16.;
pub const ACTION_BAR_H: f32 = ACTION_H + 2. * ACTION_BAR_PAD;
pub const ACTION_ICON: f32 = 15.;
/// Inline reply preview attachment glyph (`14 × 14 px`).
pub const ACTION_GLYPH: f32 = 14.;
/// The rail of a reply to me: `before:inset-y-1 before:left-0 before:w-0.5`.
pub const RAIL_INSET_Y: f32 = 4.;
pub const RAIL_WIDTH: f32 = 2.;

/// Message reaction pills below a message bubble, plus the quick-react emojis in the hover dock.
pub const REACTION_MARGIN_TOP: f32 = 6.;
pub const REACTION_PILL_H: f32 = 26.;
pub const REACTION_PAD_X: f32 = 7.;
pub const REACTION_INNER_GAP: f32 = 5.;
pub const REACTION_EMOJI_PX: f32 = 16.;
pub const REACTION_GAP_X: f32 = 5.;
pub const REACTION_GAP_Y: f32 = 4.;
pub const REACTION_MIN_W: f32 = 44.;
pub const REACTION_ADD_W: f32 = 30.;
pub const QUICK_REACT_EMOJI_PX: f32 = 17.;

/// CodeBlock.tsx: `my-1`, the 1 px border, the header (`px-3 py-1` around the `h-6` copy
/// button, `border-b`), the `<pre>` (`px-3 py-2.5`, 12.5 px / 1.5), `max-h-60` while collapsed,
/// the expand bar (`border-t`, `px-3 py-1.5`), `min-w-48`.
pub const CODE_MARGIN_Y: f32 = 4.;
pub const CODE_BORDER: f32 = 1.;
pub const CODE_HEADER: f32 = 4. + 24. + 4. + 1.;
pub const CODE_PAD_X: f32 = 12.;
pub const CODE_PAD_Y: f32 = 10.;
pub const CODE_FONT: f32 = 12.5;
pub const CODE_LINE: f32 = 18.75;
pub const CODE_COLLAPSED_MAX: f32 = 240.;
pub const CODE_COLLAPSE_LINES: usize = 14;
pub const CODE_MIN_WIDTH: f32 = 192.;
pub const CODE_FOOT_PAD_Y: f32 = 6.;
/// A classic scrollbar's thickness inside a code block (`scrollbar-width: thin`, as the kit's
/// `ScrollArea` measured it).
pub const BAR: f32 = 10.;
/// MathTex.tsx's display formula: `my-1 py-1`.
pub const MATH_MARGIN_Y: f32 = 4.;
/// A notice card row (`DmChatPanel`'s refusal rows: `pl-4 pr-2 py-1.5` around an `ErrorCard`).
pub const CARD_ROW_PAD_LEFT: f32 = 16.;
pub const CARD_ROW_PAD_RIGHT: f32 = 8.;
pub const CARD_ROW_PAD_Y: f32 = 6.;
/// `ErrorCard`: `max-w-[520px] border px-4 py-3.5 gap-3`, the icon's `mt-px h-8 w-8` circle.
pub const CARD_MAX_WIDTH: f32 = 520.;
pub const CARD_BORDER: f32 = 1.;
pub const CARD_PAD_X: f32 = 16.;
pub const CARD_PAD_Y: f32 = 14.;
pub const CARD_GAP: f32 = 12.;
pub const CARD_ICON: f32 = 32.;
pub const CARD_ICON_MARGIN_TOP: f32 = 1.;
pub const MATH_PAD_Y: f32 = 4.;

/// See the module doc.
pub struct ChatStyle {
    /// Names the layout-relevant part (fonts, sizes, colours baked into paragraphs, scale).
    pub key: u64,
    pub scale: f32,
    pub rich: RichStyle,
    /// The same with every colour at half alpha: a pending bubble (`opacity-50` on the content).
    pub rich_pending: RichStyle,
    pub code: CodeStyle,
    pub math: MathColors,
    /// `font-channel text-sender` at regular weight (400; coloured per sender at paint).
    pub name: TextStyle,
    /// Regular-weight header text beside the sender name (e.g. "started a thread: ").
    pub thread_verb: TextStyle,
    /// Semibold thread title inside a thread preview box.
    pub thread_title: TextStyle,
    /// Medium message count label beside the thread title ("1 Message").
    pub thread_count: TextStyle,
    /// `font-meta text-meta font-normal` (the header time, the day label at weight 500).
    pub time: TextStyle,
    /// The grouped row's hover time: the same with `leading-none`.
    pub hover_time: TextStyle,
    pub day: TextStyle,
    /// `text-reply` at its paired line height: the quoted line's snippet and name.
    pub reply: TextStyle,
    pub reply_name: TextStyle,
    /// The decrypt-error line: `text-body italic leading-body`.
    pub notice: TextStyle,
    /// `ErrorCard`'s paragraph (`text-[13px] leading-[1.55] text-text-secondary`) and its lead
    /// (`font-medium text-warning`).
    pub card_text: TextStyle,
    pub card_lead: TextStyle,
    pub warning: Hsla,
    /// The avatar's letter: weight 600, `max(10, floor(size × 0.42))` px.
    pub avatar_letter: TextStyle,
    pub reply_avatar_letter: TextStyle,
    /// The code block header's label: `font-channel text-[10.5px] font-semibold tracking-[0.07em]`.
    pub code_label: TextStyle,
    /// The expand bar: `font-mono text-[10.5px] tracking-wide`.
    pub code_foot: TextStyle,
    /// The placeholder caption inside a media box.
    pub caption: TextStyle,
    /// Reaction count inside a pill (`12.5 px` medium, `line_height: 1.0`).
    pub reaction_count: TextStyle,
    pub reply_line: f32,

    pub text_primary: Hsla,
    pub text_bright: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub accent: Hsla,
    pub accent_bright: Hsla,
    pub accent_soft: Hsla,
    pub error: Hsla,
    pub success: Hsla,
    pub row_hover: Hsla,
    /// The pane under the rows (`bg-bg-mid`, both chat panes).
    pub bg_mid: Hsla,
    pub border: Hsla,
    pub border_divider: Hsla,
    pub bg_secondary: Hsla,
    pub bg_darkest: Hsla,
    pub code_bg: Hsla,
    pub code_header_bg: Option<Hsla>,
    pub bg_light: Hsla,
    pub bg_lighter: Hsla,
    pub surface_hover: Hsla,
    pub surface_active: Hsla,
    pub shadow_float: Vec<gpui::BoxShadow>,
    pub spine: Hsla,
    pub av_fg: Hsla,
    pub scrollbar: Hsla,
    pub selection: Hsla,
    pub selection_text: Option<Hsla>,
    pub radius_sm: Pixels,
    pub radius_md: Pixels,
    pub radius_lg: Pixels,
    /// `rounded-avatar` as a share of the box (0 in themes with a fixed radius).
    pub avatar_radius: Pixels,
    pub reply_avatar_radius: Pixels,
}

fn half(color: Hsla) -> Hsla {
    Hsla { a: color.a * 0.5, ..color }
}

impl ChatStyle {
    pub fn new(scale: f32, cx: &mut App) -> Rc<ChatStyle> {
        let engine = Engine::global(cx);
        let theme = cx.theme();
        Rc::new(Self::build(&engine, theme, scale))
    }

    fn build(engine: &Engine, theme: &Theme, scale: f32) -> ChatStyle {
        let tracking = theme.palette.t_ls_body * BODY_FONT_SIZE;
        let face = |role: FontRole, weight: f32, italic: bool| -> Face {
            engine.face(&FontSpec { family: theme.font(role), weight: weight.round() as u16, italic })
        };
        // What a `Label` is: the size, 1.5 line height (Tailwind's preflight), the body tracking.
        let text = |role: FontRole, size: f32, weight: f32| -> TextStyle {
            let mut style = TextStyle::new(face(role, weight, false), size, theme.color_text_primary);
            style.line_height = LineHeight::Factor(1.5);
            style.letter_spacing = tracking;
            style
        };
        let scaled = &theme.scaled;
        let body_size = chat_body_size(theme);
        let sender_size = scaled.text_sender * CHAT_TEXT_SCALE;
        let meta_size = scaled.text_meta * CHAT_TEXT_SCALE;
        let reply_size = scaled.text_reply * CHAT_TEXT_SCALE;
        let reply_lh = (scaled.text_reply_line_height * CHAT_TEXT_SCALE).ceil();
        let code_bg = hsla(theme.style.code_block_bg);
        let code_header_bg = Some(hsla(theme.style.code_block_header_bg));
        let spoiler = if theme.color_bg_mid.l < 0.5 {
            let hidden = Hsla { l: (theme.color_bg_lighter.l + 0.06).min(0.26), a: 1.0, ..theme.color_bg_lighter };
            let hidden_hover = Hsla { l: (hidden.l + 0.05).min(0.32), a: 1.0, ..hidden };
            let revealed = Hsla { a: 0.10, ..theme.color_text_primary };
            SpoilerColors { hidden, hidden_hover, revealed, radius: f32::from(theme.radius_sm).max(4.) }
        } else {
            let hidden = Hsla { l: (theme.color_bg_mid.l - 0.18).max(0.70), a: 1.0, ..theme.color_bg_mid };
            let hidden_hover = Hsla { l: (hidden.l - 0.05).max(0.62), a: 1.0, ..hidden };
            let revealed = Hsla { a: 0.08, ..theme.color_text_primary };
            SpoilerColors { hidden, hidden_hover, revealed, radius: f32::from(theme.radius_sm).max(4.) }
        };
        let rich = RichStyle {
            family: theme.font(FontRole::Sans),
            mono_family: theme.font(FontRole::Mono),
            size: body_size,
            leading: theme.palette.t_lh_body,
            letter_spacing: tracking,
            color: theme.color_text_primary,
            link: theme.color_accent,
            muted: theme.color_text_muted,
            meta_size,
            error: theme.color_error,
            code_background: code_bg,
            code_radius: theme.radius_sm.into(),
            spoiler,
        };
        let rich_pending = RichStyle {
            color: half(rich.color),
            link: half(rich.link),
            muted: half(rich.muted),
            error: half(rich.error),
            code_background: half(rich.code_background),
            spoiler: SpoilerColors {
                hidden: half(rich.spoiler.hidden),
                hidden_hover: half(rich.spoiler.hidden_hover),
                revealed: half(rich.spoiler.revealed),
                radius: rich.spoiler.radius,
            },
            ..rich.clone()
        };
        let mono = |italic| face(FontRole::Mono, 400., italic);
        let syn = theme.style.syntax;
        let code = CodeStyle {
            text: TextStyle::new(mono(false), CODE_FONT, theme.color_text_primary).leading(1.5),
            italic: mono(true),
            keyword: hsla(syn.keyword),
            title: hsla(syn.title),
            string: hsla(syn.string),
            number: hsla(syn.number),
            comment: hsla(syn.comment),
            deletion: hsla(syn.deletion),
            operator: hsla(syn.operator),
        };
        let mut name = text(FontRole::Channel, sender_size, 400.);
        name.line_height = LineHeight::Factor(1.0);
        let mut thread_verb = text(FontRole::Sans, sender_size, 400.);
        thread_verb.line_height = LineHeight::Factor(1.0);
        let mut thread_title = text(FontRole::Channel, sender_size.min(14.5), 600.);
        thread_title.line_height = LineHeight::Factor(1.15);
        let mut thread_count = text(FontRole::Sans, reply_size, 500.);
        thread_count.line_height = LineHeight::Factor(1.15);
        let mut time = text(FontRole::Meta, meta_size, 400.);
        time.line_height = LineHeight::Factor(1.0);
        let mut hover_time = time;
        hover_time.line_height = LineHeight::Factor(1.);
        let mut reply = text(FontRole::Sans, reply_size, 400.);
        reply.line_height = LineHeight::Px(reply_lh);
        let mut reply_name = text(FontRole::Channel, reply_size, 400.);
        reply_name.line_height = reply.line_height;
        let mut notice = TextStyle::new(face(FontRole::Sans, 400., true), body_size, theme.color_text_muted)
            .leading(theme.palette.t_lh_body)
            .letter_spacing(tracking);
        notice.selectable = true;
        let mut card_text = text(FontRole::Sans, 13., 400.);
        card_text.line_height = LineHeight::Factor(1.55);
        card_text.color = theme.color_text_secondary;
        let mut card_lead = text(FontRole::Sans, 13., 500.);
        card_lead.line_height = LineHeight::Factor(1.55);
        card_lead.color = theme.color_warning;
        let letter = |size: f32| {
            let font = (size * 0.42).floor().max(10.);
            text(FontRole::Sans, font, 600.)
        };
        let mut code_label = text(FontRole::Channel, 10.5, 600.);
        code_label.letter_spacing = 0.07 * 10.5;
        // `tracking-wide`: 0.025em. The bar inherits the body's `leading-body`.
        let mut code_foot = TextStyle::new(mono(false), 10.5, theme.color_text_muted).leading(theme.palette.t_lh_body);
        code_foot.letter_spacing = 0.025 * 10.5;
        let mut reaction_count = text(FontRole::Sans, 12.5, 600.);
        reaction_count.line_height = LineHeight::Factor(1.0);
        reaction_count.letter_spacing = 0.;

        let mut hasher = KeyHasher::default();
        (theme.id.index(), scale.to_bits(), scaled.text_body.to_bits(), scaled.text_meta.to_bits()).hash(&mut hasher);
        (scaled.text_sender.to_bits(), scaled.text_reply.to_bits()).hash(&mut hasher);

        let (selection, selection_text) = theme.selection_colors();
        let muted = theme.color_text_muted;
        ChatStyle {
            key: hasher.finish(),
            scale,
            rich,
            rich_pending,
            code,
            math: MathColors { text: theme.color_text_primary, error: theme.color_error },
            name,
            thread_verb,
            thread_title,
            thread_count,
            time,
            hover_time,
            day: text(FontRole::Meta, scaled.text_meta, 500.),
            reply,
            reply_name,
            notice,
            card_text,
            card_lead,
            warning: theme.color_warning,
            avatar_letter: letter(AVATAR),
            reply_avatar_letter: letter(REPLY_AVATAR),
            code_label,
            code_foot,
            caption: text(FontRole::Meta, scaled.text_meta, 400.),
            reaction_count,
            reply_line: reply_lh.max(REPLY_AVATAR),
            text_primary: theme.color_text_primary,
            text_bright: theme.color_text_bright,
            text_secondary: theme.color_text_secondary,
            text_muted: muted,
            accent: theme.color_accent,
            accent_bright: theme.color_accent_bright,
            accent_soft: theme.color_accent_soft,
            error: theme.color_error,
            success: theme.color_success,
            row_hover: theme.color_row_hover,
            bg_mid: theme.color_bg_mid,
            border: theme.color_border,
            border_divider: theme.color_border_divider,
            bg_secondary: theme.color_bg_secondary,
            bg_darkest: theme.color_bg_darkest,
            code_bg,
            code_header_bg,
            bg_light: theme.color_bg_light,
            bg_lighter: theme.color_bg_lighter,
            surface_hover: theme.color_surface_hover,
            surface_active: theme.color_surface_active,
            shadow_float: theme.shadow_float.clone(),
            // `border-text-muted/35`.
            spine: Hsla { a: muted.a * 0.35, ..muted },
            av_fg: theme.color_av_fg,
            scrollbar: theme.t_scrollbar,
            selection,
            selection_text,
            radius_sm: theme.radius_sm,
            radius_md: theme.radius_md,
            radius_lg: theme.radius_lg,
            avatar_radius: theme.avatar_radius(px(AVATAR)),
            reply_avatar_radius: theme.avatar_radius(px(REPLY_AVATAR)),
        }
    }
}

/// Snaps a length to Blink's layout unit (1/64 px), so sums of row heights stay exact in an f64.
pub fn layout_unit(value: f32) -> f32 {
    (value * 64.).floor() / 64.
}

#[cfg(all(test, target_os = "windows"))]
mod font_tests {
    use std::borrow::Cow;
    use decibell_ui::fonts::FACES;
    use gpui::{Font, FontFeatures, FontStyle, FontWeight};

    #[test]
    fn directwrite_resolves_all_bundled_weights_including_450() {
        let platform = gpui_platform::current_platform(false);
        let text_system = gpui::TextSystem::new(platform.text_system());
        text_system
            .add_fonts(FACES.iter().map(|face| Cow::Borrowed(face.bytes)).collect())
            .unwrap();

        let mut ids = Vec::new();
        for face in FACES.iter() {
            let id = text_system.resolve_font(&Font {
                family: face.family.into(),
                features: FontFeatures::default(),
                fallbacks: None,
                weight: FontWeight(face.weight as f32),
                style: FontStyle::Normal,
            });
            assert!(
                !ids.contains(&id),
                "{} {} shares a face in DirectWrite",
                face.family,
                face.weight
            );
            ids.push(id);
            let advance = f32::from(
                text_system
                    .advance(id, gpui::px(face.units_per_em as f32), 'm')
                    .unwrap()
                    .width,
            );
            assert!(
                (advance - face.advance_m as f32).abs() < 0.5,
                "{} {} resolved to another face in DirectWrite: 'm' advances {advance}, expected {}",
                face.family,
                face.weight,
                face.advance_m
            );
        }
    }
}
