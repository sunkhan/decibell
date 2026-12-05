//! What a toast covers (audit 2: D-21, owner a1): toasts sit above every layer, centred in the
//! active middle column 14 px below its header (or 46 px below the visible window's top when
//! there is no middle view). This measures, for the main views and every dialog and settings tab
//! the app has a screen of, at the 1280 × 800 default and the 800 × 600 minimum, which of the
//! kit's controls a one-line toast ("Encryption unlocked") and a two-line one ("New sign-in to
//! your account" with its device line) lie over: the toast's drawn bounds against each control's
//! (the census of `decibell_harness::probes`), counting only controls inside the dialog or
//! settings window the screen shows (what is behind a modal is covered by it already; main views
//! count every control in the window). A measurement, not a check: it prints a Markdown table (and
//! writes it to `DECIBELL_TOAST_COVERAGE` when set).
//!
//! Built with `--features capture`; no GPU needed (layout only).

#![cfg(any(target_os = "linux", target_os = "freebsd"))]

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use decibell_app::{registry, root::Root};
use decibell_harness::probes;
use decibell_ui::{Assets, Toast, Toasts};
use gpui::{AnyWindowHandle, AppContext as _, Bounds, HeadlessAppContext, Pixels, px, size};

const SCREENS: &[&str] = &[
    "main-server",
    "main-home",
    "dm-plain",
    "voice-stage-4",
    "settings-account",
    "settings-devices",
    "settings-appearance",
    "settings-privacy",
    "settings-privacy-locked",
    "settings-audio",
    "settings-keybinds",
    "settings-network",
    "settings-codecs",
    "settings-about",
    "passphrase-setup",
    "passphrase-unlock",
    "rename-modal",
    "password-modal",
    "server-settings-overview",
    "transfer-ownership",
    "server-settings-members",
    "server-settings-roles",
    "server-settings-roles-permissions",
    "server-settings-roles-members",
    "server-settings-bans",
    "server-settings-audit-log",
    "server-settings-storage",
    "channel-settings-overview",
    "channel-settings-overview-voice",
    "channel-settings-overview-category",
    "channel-settings-permissions",
    "channel-settings-retention",
    "color-picker",
    "picture-editor-avatar",
    "picture-editor-server",
    "nickname-modal",
    "ban-modal",
    "custom-status",
    "profile-modal",
    "go-live",
    "go-live-advanced",
    "join-dialog-resolved",
    "kit-dialogs",
];

const SIZES: &[(f32, f32)] = &[(1280., 800.), (800., 600.)];

fn intersects(a: Bounds<Pixels>, b: Bounds<Pixels>) -> bool {
    a.left() < b.right() && b.left() < a.right() && a.top() < b.bottom() && b.top() < a.bottom()
}

fn contains(outer: Bounds<Pixels>, inner: Bounds<Pixels>) -> bool {
    outer.left() <= inner.left() && inner.right() <= outer.right() && outer.top() <= inner.top() && inner.bottom() <= outer.bottom()
}

struct Measured {
    toast: Bounds<Pixels>,
    container: &'static str,
    covered: Vec<String>,
}

fn open(name: &str, (w, h): (f32, f32)) -> (HeadlessAppContext, AnyWindowHandle) {
    decibell_model::regional::Regional::pin(Some(decibell_model::regional::Regional::en_us()));
    let text = Arc::new(gpui_wgpu::CosmicTextSystem::new_without_system_fonts("Decibell Inter"));
    let mut cx = HeadlessAppContext::with_platform(text, Arc::new(Assets), || Ok(None));
    let screen = registry::screen(name).expect("a registered screen");
    cx.update(|cx| {
        cx.set_global(decibell_ui::AssumeClientDecorations);
        decibell_ui::init(cx, decibell_theme::ThemeId::PureBlack)?;
        cx.set_reduce_motion(true);
        if cx.try_global::<decibell_model::Model>().is_none() {
            decibell_model::Model::init(cx, None);
        }
        registry::init_features(cx);
        anyhow::Ok(())
    })
    .expect("init");
    let build = screen.build;
    let outer = decibell_ui::outer_window_size(size(px(w), px(h)));
    let window = cx
        .open_window(outer, move |window, cx| {
            let content = build(window, cx);
            cx.new(|cx| Root::new(content, window, cx))
        })
        .expect("a window")
        .into();
    cx.simulate_window_scale_factor_change(window, 1.);
    for _ in 0..3 {
        cx.update_window(window, |_, window, _| window.refresh()).unwrap();
        cx.run_until_parked();
    }
    (cx, window)
}

fn measure(cx: &mut HeadlessAppContext, window: AnyWindowHandle, toast: Toast) -> Measured {
    cx.update_window(window, |_, _, cx| Toasts::dismiss_all(cx)).unwrap();
    let id = cx.update_window(window, |_, _, cx| Toasts::push(cx, toast.duration(Duration::from_secs(600)))).unwrap();
    cx.update_window(window, |_, window, _| window.refresh()).unwrap();
    cx.run_until_parked();
    cx.advance_clock(Duration::from_millis(400));
    probes::clear_census();
    probes::forget_all();
    cx.update_window(window, |_, window, _| window.refresh()).unwrap();
    cx.run_until_parked();
    let toast = probes::bounds(&format!("toast:{}", id.get())).expect("the toast was drawn");
    // The kit's controls (the census) and what the features probe for their self-tests (links,
    // rows, tabs, tiles), less the toast's own.
    let own = format!("({}-", id.get());
    let mut census: Vec<(String, Bounds<Pixels>)> =
        probes::census().into_iter().filter(|(what, _)| !what.contains(&own)).map(|(w, b)| (w.to_string(), b)).collect();
    census.extend(
        probes::all_bounds()
            .into_iter()
            .filter(|(key, _)| !key.starts_with("toast"))
            .map(|(key, b)| (format!("[{key}]"), b)),
    );
    let dialog = census.iter().filter(|(what, _)| what == "dialog").map(|(_, b)| *b).next_back();
    let frame = census.iter().filter(|(what, _)| what == "settings window").map(|(_, b)| *b).next_back();
    let (container, area) = match (dialog, frame) {
        (Some(d), _) => ("dialog", Some(d)),
        (None, Some(f)) => ("settings window", Some(f)),
        (None, None) => ("window", None),
    };
    let mut covered = Vec::new();
    for (what, bounds) in &census {
        if what == "dialog" || what == "settings window" || bounds.size.width <= px(0.) || bounds.size.height <= px(0.) {
            continue;
        }
        if let Some(area) = area
            && !contains(area, *bounds)
        {
            continue;
        }
        if intersects(*bounds, toast) {
            let whole = contains(toast, *bounds);
            let entry = format!("{what}{}", if whole { "" } else { " (part)" });
            if !covered.contains(&entry) {
                covered.push(entry);
            }
        }
    }
    cx.update_window(window, |_, _, cx| Toasts::dismiss_all(cx)).unwrap();
    Measured { toast, container, covered }
}

#[test]
fn what_toasts_cover_in_dialogs_and_settings() {
    probes::enable_for_selftest();
    probes::start_census();
    let mut table = String::from(
        "| Screen | Window | Toast (top–bottom, left–right, px from the window's top-left) | Inside | Controls it lies over |\n|---|---|---|---|---|\n",
    );
    let mut covering = 0;
    let mut rows = 0;
    for name in SCREENS {
        for &(w, h) in SIZES {
            let (mut cx, window) = open(name, (w, h));
            let origin = cx.update_window(window, |_, window, cx| decibell_ui::visible_window_bounds(window, cx).origin).unwrap();
            for (label, toast) in [
                ("one line", Toast::success("Encryption unlocked")),
                ("two lines", Toast::warning("New sign-in to your account").body("Linux · Decibell 0.9.4 · 127.0.0.1")),
            ] {
                let m = measure(&mut cx, window, toast);
                let rel = |v: Pixels, o: Pixels| f32::from(v - o).round();
                rows += 1;
                if !m.covered.is_empty() {
                    covering += 1;
                }
                writeln!(
                    table,
                    "| `{name}` | {w:.0}×{h:.0} | {label}: {}–{}, {}–{} | {} | {} |",
                    rel(m.toast.top(), origin.y),
                    rel(m.toast.bottom(), origin.y),
                    rel(m.toast.left(), origin.x),
                    rel(m.toast.right(), origin.x),
                    m.container,
                    if m.covered.is_empty() { "nothing".to_string() } else { m.covered.join(", ") }
                )
                .unwrap();
            }
        }
    }
    writeln!(table, "\n{covering} of {rows} toast placements lie over at least one control.").unwrap();
    println!("{table}");
    if let Ok(path) = std::env::var("DECIBELL_TOAST_COVERAGE") {
        std::fs::write(&path, &table).expect("writing the table");
    }
}
