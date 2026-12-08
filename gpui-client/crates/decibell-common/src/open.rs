//! Opening the user menu and the profile popup (`uiStore.openContextMenu` /
//! `openProfilePopup`). They only set the request in the model (`Overlays`); the view that draws
//! the menu or the popup observes `model.overlays` and is a later feature's.
//!
//! Positions are window coordinates, as the renderer's: a right click opens the menu at the
//! pointer; a row click opens the profile 8 px right of the row's right edge, level with its top.

use decibell_model::stores::overlays::{Anchor, PopupSide};
use decibell_model::{Model, ServerId, Uid};
use gpui::{App, Bounds, Pixels, Point};

/// Gap between a sidebar/panel edge and a profile popup opened into the adjacent canvas.
const PANEL_GAP: f32 = 12.;

/// The user context menu for `uid` at `at` (a right click), in the community it was opened in.
pub fn open_user_menu(uid: Uid, at: Point<Pixels>, server: Option<ServerId>, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    let anchor = Anchor { x: f32::from(at.x), y: f32::from(at.y) };
    model.overlays.update(cx, |o, cx| o.open_context_menu(uid, anchor, server, cx));
}

/// The profile popup for `uid` beside a clicked row or tile: opens to the right of `row` when
/// there is room, and flips cleanly to its left instead of overlapping it near the right edge.
pub fn open_profile_beside(uid: Uid, row: Bounds<Pixels>, server: Option<ServerId>, cx: &mut App) {
    let at = Point { x: row.right() + gpui::px(8.), y: row.top() };
    let flip_x = Some(f32::from(row.left() - gpui::px(8.)));
    open_profile_placed(uid, at, PopupSide::Right, flip_x, server, cx);
}

/// The profile popup for `uid` opened from a side list into the adjacent canvas area (`PopupSide::Right`
/// for a left sidebar such as the channel list; `PopupSide::Left` for a right sidebar such as the
/// member list or friends rail), aligned vertically with `row`.
pub fn open_profile_beside_panel(
    uid: Uid,
    panel: Bounds<Pixels>,
    row: Bounds<Pixels>,
    side: PopupSide,
    server: Option<ServerId>,
    cx: &mut App,
) {
    let has_panel = panel.size.width > gpui::px(0.);
    let (x, flip_x) = match side {
        PopupSide::Right => {
            let edge = if has_panel { panel.right() } else { row.right() };
            (edge + gpui::px(PANEL_GAP), None)
        }
        PopupSide::Left => {
            let edge = if has_panel { panel.left() } else { row.left() };
            let flip = if has_panel { panel.right() } else { row.right() } + gpui::px(PANEL_GAP);
            (edge - gpui::px(PANEL_GAP), Some(f32::from(flip)))
        }
    };
    open_profile_placed(uid, Point { x, y: row.top() }, side, flip_x, server, cx);
}

/// The profile popup for `uid` at a point (left edge at `at.x`, top at `at.y`).
pub fn open_profile_at(uid: Uid, at: Point<Pixels>, server: Option<ServerId>, cx: &mut App) {
    open_profile_placed(uid, at, PopupSide::Right, None, server, cx);
}

fn open_profile_placed(
    uid: Uid,
    at: Point<Pixels>,
    side: PopupSide,
    flip_x: Option<f32>,
    server: Option<ServerId>,
    cx: &mut App,
) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    let anchor = Anchor { x: f32::from(at.x), y: f32::from(at.y) };
    model.overlays.update(cx, |o, cx| o.open_profile_popup_placed(uid, anchor, side, flip_x, server, cx));
}

/// Where an element was laid out in the last frame, for handlers that anchor a popup to it (a
/// row's click opening the profile beside the row). Put [`BoundsCell::probe`] inside the element.
#[derive(Clone, Default)]
pub struct BoundsCell(std::rc::Rc<std::cell::Cell<Bounds<Pixels>>>);

impl BoundsCell {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self) -> Bounds<Pixels> {
        self.0.get()
    }

    /// An invisible child filling its (positioned) parent that records the parent's bounds when
    /// laid out. The parent must be `relative()`.
    pub fn probe(&self) -> impl gpui::IntoElement + use<> {
        use gpui::Styled as _;
        let cell = self.0.clone();
        gpui::canvas(move |bounds, _, _| cell.set(bounds), |_, _, _, _| {})
            .absolute()
            .top_0()
            .left_0()
            .size_full()
    }
}
