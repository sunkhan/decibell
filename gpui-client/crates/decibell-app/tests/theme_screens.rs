//! The capture set's screens (`docs/captures.md`) in each of the four themes, read from what GPUI's
//! real renderer draws (headless), as `decibell-capture --app` draws them (audit 2, D-17 c; the
//! findings are `docs/audit2-themes.md`).
//!
//! - Every screen draws in every theme, and the theme reaches it: no two themes give the same
//!   picture, and where no dialog dims the window its title bar is the theme's own
//!   `--color-bg-titlebar`.
//! - No surface colour of another theme: a theme is one complete `Palette` (there is no missing
//!   token for the theme code to fall back from: `decibell-theme`'s
//!   `every_theme_resolves_every_field`), so what this can catch is a colour written into a view by
//!   hand. Where no dialog dims the window (a scrim's blends can land on another theme's exact
//!   colour), no more than a few pixels may have the exact colour of a `--color-bg-*` that belongs
//!   only to another theme family (Pure Black and its OLED variant are one family; black and white,
//!   which video and letter avatars draw in every theme, are left out).
//! - What the set showed wrong and was fixed (T-1 to T-4, T-6, T-9): the DM row's unread count at
//!   the avatar's top-right, the user panel's stream count on one line, the spatial stage's
//!   nickname, the DM header's encryption chip, Matinee's slider, threshold and audio-player tracks
//!   in its own track colour, and the user panel's two-row voice layout (name/status above the four
//!   buttons in a session, one row outside).
//! - What the owner's decisions of 2026-12-05 put on screen: the new sign-in banner in the model's
//!   words (a1), toasts that are the client's own (four, no action: "New sign-in" is no longer
//!   one), "+N streams" beside the people's tile (a2), and Go Live's 120 fps note (a12).
//!
//! Built with `--features capture` (GPUI's `test-support`); needs a GPU or a software Vulkan / GL
//! driver: without one the test says so and passes. `DECIBELL_THEME_SCREENS_PNG_DIR` keeps the
//! pictures.

#![cfg(any(target_os = "linux", target_os = "freebsd"))]

use std::collections::HashSet;
use std::sync::Arc;

use decibell_app::{registry, root::Root};
use decibell_harness::probes;
use decibell_theme::{ThemeId, TokenValue};
use decibell_ui::{Assets, Theme};
use gpui::{AnyWindowHandle, AppContext as _, Bounds, HeadlessAppContext, Pixels, px, size};

/// The set: (screen, whether a dialog dims the whole window, title bar included).
const SCREENS: &[(&str, bool)] = &[
    ("auth", false),
    ("auth-register", false),
    ("main-home", false),
    ("dm-plain", false),
    ("main-server", false),
    ("voice-stage-4", false),
    ("voice-focus", false),
    ("call-stage", false),
    ("settings-appearance", true),
    ("settings-account", true),
    ("server-settings-overview", true),
    ("server-settings-roles", true),
    ("search-results", false),
    ("profile-popup", false),
    ("image-viewer", true),
    ("voice-stage-streams", false),
    ("voice-stage-live", false),
    ("settings-audio", true),
    ("settings-audio-processing", true),
    ("settings-audio-end", true),
    ("voice-spatial", false),
    ("toasts-main", false),
    ("toasts-dialog", true),
    // Added 2026-12-06 for the owner's decisions of 2026-12-05: a1's banner, a2's "+N streams", a12's note.
    ("main-sign-in-banner", false),
    ("voice-stage-more-streams", false),
    ("go-live-4k120", true),
    // The chat pane alone (no shell, so no title bar to read): for its voice note's player (T-6).
    ("content-attachments", true),
];

/// More pixels than this of another theme's exact surface colour is a colour written by hand.
const FOREIGN_LIMIT: usize = 200;

struct Screen {
    cx: HeadlessAppContext,
    window: AnyWindowHandle,
}

impl Screen {
    /// `name` built as the capture tool builds it with `--app` (every feature's panes in the shell).
    fn open(name: &str) -> Option<Screen> {
        probes::enable_for_selftest();
        probes::forget_all();
        decibell_model::regional::Regional::pin(Some(decibell_model::regional::Regional::en_us()));
        let text = Arc::new(gpui_wgpu::CosmicTextSystem::new_without_system_fonts("Decibell Inter"));
        let mut cx = HeadlessAppContext::with_platform(text, Arc::new(Assets), gpui_platform::current_headless_renderer);
        cx.update(|cx| {
            cx.set_global(decibell_ui::AssumeClientDecorations);
            decibell_ui::init(cx, ThemeId::default())?;
            if cx.try_global::<decibell_model::Model>().is_none() {
                decibell_model::Model::init(cx, None);
            }
            registry::init_features(cx);
            anyhow::Ok(())
        })
        .expect("the app's init");
        let build = registry::screen(name).unwrap_or_else(|e| panic!("{e:#}")).build;
        let outer = decibell_ui::outer_window_size(size(px(1280.), px(800.)));
        let window = match cx.open_window(outer, move |window, cx| {
            let content = build(window, cx);
            cx.new(|cx| Root::new(content, window, cx))
        }) {
            Ok(window) => window.into(),
            Err(error) => {
                eprintln!("skipped: no headless renderer here ({error:#})");
                return None;
            }
        };
        cx.simulate_window_scale_factor_change(window, 1.);
        Some(Screen { cx, window })
    }

    /// The window in `theme` (the settings name it too, as `decibell-capture` does); `None` when
    /// the renderer can't draw here.
    fn shot(&mut self, theme: ThemeId) -> Option<image::RgbaImage> {
        self.cx
            .update_window(self.window, |_, _, cx| {
                let model = decibell_model::Model::global(cx).clone();
                let mut values = model.settings.read(cx).get().clone();
                values.theme = theme.as_str().into();
                model.settings.update(cx, |s, cx| s.apply_loaded(values, cx));
                Theme::set(cx, theme)
            })
            .expect("the theme");
        self.cx.run_until_parked();
        match self.cx.capture_screenshot(self.window) {
            Ok(image) => Some(image),
            Err(error) => {
                eprintln!("skipped: the headless renderer cannot draw here ({error:#})");
                None
            }
        }
    }
}

fn rgb(c: decibell_theme::Color) -> [u8; 3] {
    [c.r(), c.g(), c.b()]
}

/// The opaque `--color-bg-*` colours of a theme.
fn surfaces(theme: ThemeId) -> HashSet<[u8; 3]> {
    theme
        .palette()
        .tokens()
        .into_iter()
        .filter(|(name, _)| name.starts_with("--color-bg-"))
        .filter_map(|(_, value)| match value {
            TokenValue::Color(c) if c.a() == 255 => Some(rgb(c)),
            _ => None,
        })
        .collect()
}

fn family(theme: ThemeId) -> u8 {
    match theme {
        ThemeId::PureBlack | ThemeId::PureBlackOled => 0,
        ThemeId::Nocturne => 1,
        ThemeId::Matinee => 2,
    }
}

/// Surface colours of other theme families that `theme` itself never uses.
fn foreign(theme: ThemeId) -> HashSet<[u8; 3]> {
    let own: HashSet<[u8; 3]> = ThemeId::ALL.into_iter().filter(|t| family(*t) == family(theme)).flat_map(surfaces).collect();
    ThemeId::ALL
        .into_iter()
        .filter(|t| family(*t) != family(theme))
        .flat_map(surfaces)
        .filter(|c| !own.contains(c) && *c != [0, 0, 0] && *c != [255, 255, 255])
        .collect()
}

fn probe(key: &str) -> Bounds<Pixels> {
    probes::bounds(key).unwrap_or_else(|| panic!("{key} was not drawn"))
}

fn near(a: Pixels, b: Pixels) -> bool {
    (f32::from(a) - f32::from(b)).abs() <= 0.5
}

/// What T-1 to T-4 and T-9 fixed, read from the screen's probes after it drew.
fn check_fixes(name: &str, theme: ThemeId) {
    match name {
        // T-1: the count sits on the avatar's top-right corner (`-top-1 -right-1`), not on its dot.
        "main-home" | "dm-plain" | "call-stage" => {
            let badges: Vec<(String, Bounds<Pixels>)> = probes::all_bounds()
                .into_iter()
                .filter(|(key, _)| key.starts_with("dm-row-unread:"))
                .map(|(key, bounds)| (key.to_string(), bounds))
                .collect();
            assert!(!badges.is_empty(), "{name} {theme}: no unread DM row was drawn (the fixture has perf2's)");
            for (key, badge) in badges {
                let avatar = probe(&key.replace("dm-row-unread:", "dm-row-avatar:"));
                // The 18 px badge 4 px out past the corner: its centre 5 px in from the avatar's
                // top and right edges (the probe fills the badge inside its 2 px border).
                let centre = badge.center();
                assert!(
                    near(centre.y, avatar.top() + px(5.)) && near(centre.x, avatar.right() - px(5.)),
                    "{name} {theme}: {key} at {badge:?}, not on the top-right corner of the avatar at {avatar:?}"
                );
            }
        }
        _ => {}
    }
    match name {
        // T-2: "2 streams" on one line beside the Spatial Audio button.
        "voice-focus" | "voice-stage-streams" | "voice-stage-live" => {
            let chip = probe("user-panel-streams");
            assert!(f32::from(chip.size.height) < 24., "{name} {theme}: the stream count is {chip:?}: on more than one line");
        }
        // T-3: bob's node says his nickname in Daily Gaming, as his tile does.
        "voice-spatial" => {
            let node = probes::text_of(&format!("spatial-node-name:{}", decibell_home::fixture::BOB));
            assert_eq!(node.as_deref(), Some("Bobby"), "{name} {theme}: bob's node on the spatial stage");
        }
        // T-4: the screen's answer for bob (no keys) reaches the header.
        "dm-plain" => {
            assert_eq!(probes::text_of("dm-encryption-badge").as_deref(), Some("Unencrypted"), "{name} {theme}: the encryption chip");
        }
        _ => {}
    }
    match name {
        // a1: a new sign-in is the banner across the top, in the model's own words, never a toast.
        "main-sign-in-banner" => {
            assert_eq!(
                probes::text_of("sign-in-banner").as_deref(),
                Some("New sign-in to your account: Windows 11 Pro · 203.0.113.4. If this wasn't you, sign that device out and change your password."),
                "{name} {theme}: the sign-in banner"
            );
        }
        // The toast samples are the client's own toasts: four cards, none with an action (no toast
        // of the client has one; "New sign-in" with its "Review devices" is a banner since a1).
        "toasts-main" | "toasts-dialog" => {
            let all = probes::all_bounds();
            let cards = all.iter().filter(|(key, _)| key.starts_with("toast:")).count();
            assert_eq!(cards, 4, "{name} {theme}: {cards} toast cards drawn");
            let actions: Vec<_> = all.iter().filter(|(key, _)| key.starts_with("toast-action:")).map(|(key, _)| key.clone()).collect();
            assert!(actions.is_empty(), "{name} {theme}: a toast with an action: {actions:?}");
        }
        // a2: the streams that don't fit go into "+N streams", and one tile stays for people.
        "voice-stage-more-streams" => {
            let tiles = probes::all_bounds().iter().filter(|(key, _)| key.starts_with("stream-tile:")).count();
            assert_eq!(tiles, 14, "{name} {theme}: {tiles} stream tiles (17 streams, 16 tiles at 1280 × 800)");
            probe("streams-overflow-tile");
            probe("overflow-tile");
        }
        // a12: Source at 120 fps has its note under the frame rate.
        "go-live-4k120" => {
            let note = probes::text_of("go-live-fps-note");
            assert!(note.as_deref().is_some_and(|t| t.starts_with("On a 4K screen")), "{name} {theme}: the 120 fps note is {note:?}");
        }
        _ => {}
    }
    match name {
        // T-9 (a22): in a voice channel or DM call the name and status take their own line above
        // the four buttons (leaving the name >= 120 px wide); outside a session (`main-home`,
        // `dm-plain`, and `profile-popup`, which uses `shell::Scene::Home`), everything stays on
        // one row. (`image-viewer` renders `ContentPane` without the shell's user panel.)
        "main-server"
        | "main-sign-in-banner"
        | "toasts-main"
        | "search-results"
        | "voice-stage-4"
        | "voice-stage-live"
        | "voice-stage-streams"
        | "voice-stage-more-streams"
        | "voice-focus"
        | "voice-spatial"
        | "call-stage" => {
            let name_col = probe("user-panel-name");
            let mute = probe("user-panel-mute");
            assert!(
                mute.top() >= name_col.bottom(),
                "{name} {theme}: mute button at {mute:?} is not below the name column at {name_col:?}"
            );
            assert!(
                f32::from(name_col.size.width) >= 120.,
                "{name} {theme}: the name column is {name_col:?} (narrower than 120 px)"
            );
        }
        "main-home" | "dm-plain" | "profile-popup" => {
            let name_col = probe("user-panel-name");
            let mute = probe("user-panel-mute");
            let y = mute.center().y;
            assert!(
                y >= name_col.top() && y <= name_col.bottom(),
                "{name} {theme}: mute button at {mute:?} is not on the same row as the name column at {name_col:?}"
            );
        }
        _ => {}
    }
}

/// T-6 (a22): Matinee draws its slider, threshold and audio-player tracks in `ThemeId::track()`
/// (#d6d2de), a colour nothing else in Matinee has; before, they were its `--color-bg-lighter`, the
/// pane's colour, and didn't show. (In the other themes the track is their `--color-bg-lighter`, as
/// before: `decibell-theme`'s `the_track_shows_on_matinee_and_is_unchanged_elsewhere`.)
fn check_tracks(name: &str, theme: ThemeId, image: &image::RgbaImage) {
    if theme != ThemeId::Matinee {
        return;
    }
    let what = match name {
        "settings-appearance" => "the Text size and List density sliders",
        "settings-audio-processing" => "the Voice Activity Threshold bar",
        "content-attachments" => "the voice note's seek and volume bars",
        _ => return,
    };
    let track = rgb(theme.track());
    assert_ne!(track, rgb(theme.palette().color_bg_lighter));
    let count = image.pixels().filter(|p| [p.0[0], p.0[1], p.0[2]] == track).count();
    assert!(count >= 200, "{name} {theme}: {count} px of the track colour {}: {what} aren't drawn in it", theme.track());
}

#[test]
fn every_screen_of_the_set_draws_in_each_theme_in_its_own_colours() {
    let keep = std::env::var("DECIBELL_THEME_SCREENS_PNG_DIR").ok();
    let mut report = Vec::new();
    for &(name, dimmed) in SCREENS {
        let Some(mut screen) = Screen::open(name) else { return };
        let mut drawn: Vec<(ThemeId, image::RgbaImage)> = Vec::new();
        for theme in ThemeId::ALL {
            let Some(image) = screen.shot(theme) else { return };
            if let Some(dir) = &keep {
                image.save(format!("{dir}/{name}-{theme}.png")).expect("saving the capture");
            }
            check_fixes(name, theme);
            check_tracks(name, theme, &image);
            // The title bar's middle, clear of its text: the theme's own colour.
            if !dimmed {
                let want = rgb(theme.palette().color_bg_titlebar);
                let p = image.get_pixel(300, 26).0;
                assert_eq!([p[0], p[1], p[2]], want, "{name} {theme}: the title bar isn't the theme's --color-bg-titlebar");
                let foreign = foreign(theme);
                let count = image.pixels().filter(|p| foreign.contains(&[p.0[0], p.0[1], p.0[2]])).count();
                report.push(format!("{name} {theme}: {count} px of another theme's surfaces"));
                assert!(count <= FOREIGN_LIMIT, "{name} {theme}: {count} px of another theme's exact surface colours");
            }
            drawn.push((theme, image));
        }
        for (i, (a, first)) in drawn.iter().enumerate() {
            for (b, second) in &drawn[i + 1..] {
                assert!(first.as_raw() != second.as_raw(), "{name}: {a} and {b} draw the same picture (the theme didn't reach it)");
            }
        }
    }
    println!("{}", report.join("\n"));
}
