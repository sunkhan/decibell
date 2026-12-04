//! The Pure Black pair's own chrome, read from what GPUI's real renderer draws (headless) on the
//! `main-server` screen (audit 2: D-17 b): where the shell's probes put each part, the pixels
//! there must be the theme's colours.
//!
//! - Server tiles are flat: a 1 px border (the active tile's own colour, the divider on the
//!   others), the 2 px accent bar inside the active one's bottom edge, and no glow (the server
//!   bar's background right outside the tile).
//! - The active channel has the 2 px accent rail at its left edge on the active row's colour.
//! - Voice members hang off a 1 px guide line (the divider colour) left of the list.
//! - Pure Black (OLED): the window's surfaces are black (0, 0, 0).
//! - Hover colours switch at once: the frame that shows the hover is the only one; nothing asks
//!   for an animation frame after it.
//!
//! Built with `--features capture` (GPUI's `test-support`); needs a GPU or a software Vulkan / GL
//! driver: without one the test says so and passes.

#![cfg(any(target_os = "linux", target_os = "freebsd"))]

use std::sync::Arc;

use decibell_app::{registry, root::Root};
use decibell_harness::probes;
use decibell_theme::ThemeId;
use decibell_ui::{ActiveTheme as _, Assets, Theme};
use gpui::{AnyWindowHandle, AppContext as _, Bounds, HeadlessAppContext, Hsla, Pixels, Rgba, px, size};

fn rgb(color: Hsla) -> [u8; 3] {
    let c: Rgba = color.into();
    [(c.r * 255.).round() as u8, (c.g * 255.).round() as u8, (c.b * 255.).round() as u8]
}

fn rgb_of(color: decibell_theme::Color) -> [u8; 3] {
    [color.r(), color.g(), color.b()]
}

fn near(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(x, y)| (*x as i16 - y as i16).abs() <= 3)
}

struct Screen {
    cx: HeadlessAppContext,
    window: AnyWindowHandle,
}

impl Screen {
    fn open(theme: ThemeId) -> Option<Screen> {
        probes::enable_for_selftest();
        decibell_model::regional::Regional::pin(Some(decibell_model::regional::Regional::en_us()));
        let text = Arc::new(gpui_wgpu::CosmicTextSystem::new_without_system_fonts("Decibell Inter"));
        let mut cx = HeadlessAppContext::with_platform(text, Arc::new(Assets), gpui_platform::current_headless_renderer);
        cx.update(|cx| {
            cx.set_global(decibell_ui::AssumeClientDecorations);
            decibell_ui::init(cx, theme)?;
            if cx.try_global::<decibell_model::Model>().is_none() {
                decibell_model::Model::init(cx, None);
            }
            registry::init_features(cx);
            anyhow::Ok(())
        })
        .expect("the app's init");
        let screen = registry::screen("main-server").expect("the main-server screen");
        let build = screen.build;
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
        // At 1×: one device pixel per logical px, so a 1 px line is one row of pixels.
        cx.simulate_window_scale_factor_change(window, 1.);
        cx.update_window(window, |_, _, cx| Theme::set(cx, theme)).expect("the theme");
        cx.run_until_parked();
        Some(Screen { cx, window })
    }

    /// The window's pixels at its current frame; `None` when the renderer can't draw here.
    fn shot(&mut self) -> Option<image::RgbaImage> {
        match self.cx.capture_screenshot(self.window) {
            Ok(image) => Some(image),
            Err(error) => {
                eprintln!("skipped: the headless renderer cannot draw here ({error:#})");
                None
            }
        }
    }

    fn theme<R>(&mut self, read: impl FnOnce(&decibell_ui::Theme) -> R) -> R {
        self.cx.update(|cx| read(cx.theme()))
    }
}

fn probe(key: &str) -> Bounds<Pixels> {
    probes::bounds(key).unwrap_or_else(|| panic!("{key} was not drawn"))
}

fn at(image: &image::RgbaImage, x: f32, y: f32) -> [u8; 3] {
    let p = image.get_pixel(x.floor() as u32, y.floor() as u32).0;
    [p[0], p[1], p[2]]
}

/// The colours down a vertical line at `x`, from `top` to `bottom` (device px at scale 1), as runs
/// of (colour, length).
fn runs(image: &image::RgbaImage, x: f32, top: f32, bottom: f32) -> Vec<([u8; 3], u32)> {
    let mut out: Vec<([u8; 3], u32)> = Vec::new();
    for y in top.floor() as u32..bottom.ceil() as u32 {
        let c = at(image, x, y as f32);
        match out.last_mut() {
            Some((last, n)) if *last == c => *n += 1,
            _ => out.push((c, 1)),
        }
    }
    out
}

#[test]
fn the_pure_black_pair_draws_its_own_chrome() {
    for theme in [ThemeId::PureBlack, ThemeId::PureBlackOled] {
        let Some(mut screen) = Screen::open(theme) else { return };
        let Some(image) = screen.shot() else { return };
        if let Ok(dir) = std::env::var("DECIBELL_CHROME_PNG_DIR") {
            image.save(format!("{dir}/main-server-{theme}.png")).expect("saving the capture");
        }
        let (style, accent, divider, darkest, surface_active, bar_bg) = screen.theme(|t| {
            (t.style, rgb(t.color_accent), rgb(t.color_border_divider), rgb(t.color_bg_darkest), rgb(t.color_surface_active), rgb(t.color_bg_darkest))
        });
        assert!(style.zed_server_tiles && style.channel_active_rail && style.voice_tree_guide, "{theme}: not the Pure Black chrome");
        let active_border = rgb_of(style.server_tile_active_border);

        // ── The active server tile: flat, a 1 px border of its own, the 2 px accent bar, no glow.
        let daily = decibell_model::ServerId::from_central(1).get();
        let tile = probe(&format!("server-tile:{daily}"));
        let (cx, top, bottom) = (f32::from(tile.center().x), f32::from(tile.top()), f32::from(tile.bottom()));
        let line = runs(&image, cx, top - 6., bottom + 6.);
        println!("{theme}: active tile {tile:?}, down its middle: {line:?}");
        // Outside, above and below: the bar's own background (no glow).
        assert!(near(line[0].0, bar_bg), "{theme}: above the active tile {:?}, not the bar's {bar_bg:?} (a glow?)", line[0].0);
        assert!(near(line.last().unwrap().0, bar_bg), "{theme}: below the active tile {:?}, not the bar's {bar_bg:?}", line.last().unwrap().0);
        let border_rows: Vec<_> = line.iter().filter(|(c, _)| near(*c, active_border)).collect();
        assert!(!border_rows.is_empty() && border_rows.iter().all(|(_, n)| *n == 1), "{theme}: the active tile's border isn't 1 px of {active_border:?}: {line:?}");
        let bar: Vec<_> = line.iter().filter(|(c, _)| near(*c, accent)).collect();
        assert_eq!(bar.len(), 1, "{theme}: one accent bar in the active tile: {line:?}");
        assert_eq!(bar[0].1, 2, "{theme}: the accent bar is {} px, not 2", bar[0].1);
        // Beside it, left and right of the tile: no glow either.
        for x in [f32::from(tile.left()) - 4., f32::from(tile.right()) + 3.] {
            let c = at(&image, x, f32::from(tile.center().y));
            assert!(near(c, bar_bg) || near(c, divider), "{theme}: beside the active tile {c:?} (a glow?)");
        }
        // An inactive letter tile: the divider's 1 px border, no bar.
        let rust = decibell_model::ServerId::from_central(2).get();
        let other = probe(&format!("server-tile:{rust}"));
        let line = runs(&image, f32::from(other.center().x), f32::from(other.top()) - 4., f32::from(other.bottom()) + 4.);
        assert!(line.iter().any(|(c, n)| near(*c, divider) && *n == 1), "{theme}: an inactive tile's border isn't 1 px of the divider: {line:?}");
        assert!(!line.iter().any(|(c, _)| near(*c, accent)), "{theme}: an inactive tile has an accent bar: {line:?}");

        // ── The active channel: a 2 px accent rail at its left edge, on the active row's colour.
        let row = probe("channel:general");
        let y = f32::from(row.center().y);
        let across: Vec<[u8; 3]> = (0..6).map(|dx| at(&image, f32::from(row.left()) + dx as f32, y)).collect();
        println!("{theme}: #general {row:?}, across its left edge: {across:?}");
        assert!(near(across[0], accent) && near(across[1], accent), "{theme}: no 2 px accent rail: {across:?}");
        assert!(!near(across[2], accent), "{theme}: the rail is wider than 2 px: {across:?}");
        assert!(near(across[4], surface_active), "{theme}: the active row isn't the active surface: {across:?} (want {surface_active:?})");

        // ── Voice members: the 1 px guide line left of Lounge's list (three people in it; Squad is
        // further down, under the user panel at this height).
        let lounge = probe("voice:lounge");
        let y = f32::from(lounge.bottom()) + 10.;
        let across: Vec<[u8; 3]> = (0..24).map(|dx| at(&image, f32::from(lounge.left()) + dx as f32, y)).collect();
        println!("{theme}: under Lounge {lounge:?}, across: {across:?}");
        let guide: Vec<usize> = across.iter().enumerate().filter(|(_, c)| near(**c, divider)).map(|(i, _)| i).collect();
        assert_eq!(guide.len(), 1, "{theme}: one 1 px guide line of the divider ({divider:?}) under Lounge: {across:?}");
        assert!((10..=16).contains(&guide[0]), "{theme}: the guide line is at +{} px from the row's edge (ml-3)", guide[0]);
        // Down the list: the line runs the length of its three members.
        let x = f32::from(lounge.left()) + guide[0] as f32;
        let down = runs(&image, x, f32::from(lounge.bottom()) + 2., f32::from(lounge.bottom()) + 90.);
        assert!(down.iter().any(|(c, n)| near(*c, divider) && *n >= 80), "{theme}: the guide line doesn't run down the list: {down:?}");

        // ── OLED's blacks.
        if theme == ThemeId::PureBlackOled {
            let (primary, secondary) = screen.theme(|t| (rgb(t.color_bg_primary), rgb(t.color_bg_secondary)));
            assert_eq!(darkest, [0, 0, 0], "OLED: the darkest surface");
            assert_eq!(primary, [0, 0, 0], "OLED: the primary surface");
            // The server bar right of the tiles and the chat's background, as drawn.
            let bar = at(&image, f32::from(tile.right()) + 300., f32::from(tile.center().y));
            assert_eq!(bar, [0, 0, 0], "OLED: the server bar is drawn {bar:?}");
            println!("OLED: secondary surface {secondary:?}");
        }

        // ── Hover: the colour switches in the frame the pointer moves, and nothing asks for another.
        let target = probe("channel:off-topic");
        let hover = screen.theme(|t| rgb(t.color_surface_hover));
        // First the screen comes to rest: what its first frames asked for (a picture's decode,
        // the first frame of something that settles) runs out.
        let mut pending = Vec::new();
        for _ in 0..20 {
            let asked = screen.cx.update_window(screen.window, |_, window, cx| window.simulate_next_frame(cx)).unwrap();
            screen.cx.run_until_parked();
            pending.push(asked);
            if asked == 0 {
                break;
            }
        }
        assert_eq!(pending.last(), Some(&0), "{theme}: the screen never came to rest (next-frame requests per frame: {pending:?})");
        let before = screen.cx.update_window(screen.window, |_, window, _| window.frames_drawn()).unwrap();
        screen
            .cx
            .update_window(screen.window, |_, window, cx| window.simulate_mouse_move(target.center(), cx))
            .unwrap();
        screen.cx.run_until_parked();
        let (drawn, asked) = screen
            .cx
            .update_window(screen.window, |_, window, cx| (window.frames_drawn() - before, window.simulate_next_frame(cx)))
            .unwrap();
        screen.cx.run_until_parked();
        let after = screen.cx.update_window(screen.window, |_, window, _| window.frames_drawn() - before).unwrap();
        let image = screen.shot().expect("drawn before");
        let c = at(&image, f32::from(target.left()) + 4., f32::from(target.center().y));
        println!("{theme}: hover drew {drawn} frame(s), then {asked} next-frame request(s), {after} in all; the row {c:?} (hover {hover:?})");
        assert!(near(c, hover), "{theme}: the hovered row is {c:?}, not the hover colour {hover:?}");
        assert_eq!(drawn, 1, "{theme}: the hover drew {drawn} frames");
        assert_eq!(asked, 0, "{theme}: after the hover's frame something asked for {asked} more (an animation)");
        assert_eq!(after, 1, "{theme}: frames after the hover's");
    }
}
