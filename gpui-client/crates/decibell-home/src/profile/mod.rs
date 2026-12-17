//! A person's profile: the anchored popout ([`ProfilePopup`], `UserProfilePopup.tsx`) and the
//! profile screen ([`ProfileModal`], `UserProfileModal.tsx`, Profile and Privacy tabs), with the
//! role chips both draw (`RoleChips.tsx`).

mod modal;
mod popup;

pub use modal::{ProfileModal, ProfileTab, open_profile};
pub use popup::ProfilePopup;

use decibell_common::role_color;
use decibell_model::stores::community::Role;
use decibell_ui::{ActiveTheme as _, Label};
use gpui::{App, Hsla, IntoElement, SharedString, div, prelude::*, px};

/// One chip: quiet flat pill on `bg_lighter` with a crisp 6 px role colour dot (no harsh border).
fn chip(color: Hsla, label: SharedString, cx: &App) -> impl IntoElement + use<> {
    let t = cx.theme();
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1p5()
        .rounded(t.radius_md)
        .bg(t.color_bg_lighter)
        .px_2()
        .py(px(3.))
        .child(div().size(px(6.)).rounded_full().bg(color))
        .child(Label::new(label).size(11.5).weight(500.).color(t.color_text_primary))
}

/// `RoleChips`: Owner first, then the member's assigned roles in order. Returns `None` when the
/// member holds no roles (no generic "Member" fallback chip).
pub fn role_chips(roles: &[Role], role_ids: &[i64], is_owner: bool, cx: &App) -> Option<impl IntoElement + use<>> {
    let t = cx.theme();
    let (warning, muted) = (t.color_warning, t.color_text_muted);
    let held: Vec<&Role> = role_ids.iter().filter_map(|id| roles.iter().find(|r| r.id == *id)).collect();
    let mut chips = Vec::new();
    if is_owner {
        chips.push(chip(warning, "Owner".into(), cx).into_any_element());
    }
    for role in &held {
        chips.push(chip(role_color(role.color).unwrap_or(muted), role.name.clone(), cx).into_any_element());
    }
    if chips.is_empty() {
        return None;
    }
    Some(div().flex().flex_wrap().gap_1p5().children(chips))
}
