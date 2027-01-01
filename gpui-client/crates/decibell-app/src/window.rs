use anyhow::Result;
use decibell_harness::perf;
use decibell_ui::outer_window_size;
use gpui::{
    AnyView, App, AppContext as _, Pixels, Size, Window, TitlebarOptions, WindowDecorations, WindowHandle, WindowOptions,
    px, size,
};

use crate::root::Root;

/// The visible size a first start opens with (`window.ts`).
pub const DEFAULT_SIZE: Size<Pixels> = size(px(1280.), px(800.));
/// The smallest visible size (`window.ts`' `minWidth` / `minHeight`; owner decision in CLAUDE.md).
pub const MIN_SIZE: Size<Pixels> = size(px(800.), px(600.));

/// Opens the main window showing what `build` makes: 1280×800 centred, at least 800×600, our own
/// title bar (the renderer's `electron/main/window.ts`). `profile`: the app's, whose saved window
/// state (`decibell_platform::window_state`) it then opens with; screens have none.
pub fn open_main(
    build: impl FnOnce(&mut Window, &mut App) -> AnyView + 'static,
    profile: Option<&std::path::Path>,
    cx: &mut App,
) -> Result<WindowHandle<Root>> {
    cx.open_window(main_window_options(profile, cx), move |window, cx| {
        perf::watch_first_frame(window);
        let content = build(window, cx);
        cx.new(|cx| Root::new(content, window, cx))
    })
}

fn main_window_options(profile: Option<&std::path::Path>, cx: &App) -> WindowOptions {
    let (bounds, display_id) = decibell_platform::window_state::initial_bounds(
        profile,
        outer_window_size(DEFAULT_SIZE),
        outer_window_size(MIN_SIZE),
        cx,
    );
    WindowOptions {
        window_bounds: Some(bounds),
        // The screen the saved place is on (Windows converts the bounds with its DPI scale).
        display_id,
        // Wayland takes the minimum as the visible size (xdg window geometry); X11's
        // WM_NORMAL_HINTS apply to the whole X window, which holds the shadow margin
        // (`_GTK_FRAME_EXTENTS`): without it the visible minimum was 780 × 580. (GPUI's X11 hint
        // is unscaled: at a scale other than 1 the X11 minimum stays off; HANDOFF §5.)
        window_min_size: Some(if cx.compositor_name() == "X11" { outer_window_size(MIN_SIZE) } else { MIN_SIZE }),
        // The title is what the taskbar and window switcher show. `appears_transparent` gives
        // Windows and macOS our 32 px title bar instead of the system caption; on macOS the
        // traffic lights sit centered vertically inside the 32 px bar.
        titlebar: Some(TitlebarOptions {
            title: Some("Decibell".into()),
            appears_transparent: true,
            traffic_light_position: cfg!(target_os = "macos").then_some(gpui::point(px(12.), px(10.))),
        }),
        // Linux: no server-side frame; `decibell_ui::window_frame` draws ours.
        // macOS: keep native server decorations (traffic lights, rounded corners, shadow).
        window_decorations: (!cfg!(target_os = "macos")).then_some(WindowDecorations::Client),
        // macOS: our TitleBar owns dragging (`start_window_move`) and double-click
        // (`titlebar_double_click`) so titlebar action buttons never hit macOS 27's click delay.
        app_owns_titlebar_drag: cfg!(target_os = "macos"),
        // Wayland: the app id ties the window to its .desktop file (icon, pinning) and is
        // required for `Window::activate_window`. X11: WM_CLASS.
        app_id: Some("decibell".into()),
        // X11's taskbar and Alt-Tab icon (`_NET_WM_ICON`): GPUI's only icon option, X11-only.
        // Wayland and KDE / GNOME on X11 also take the icon from the installed desktop file.
        icon: x11_icon(),
        // GPUI caps an unfocused or low-power window's frames at 30 fps by default. People
        // watch streams in unfocused windows and on laptops in power-saver mode, so neither
        // caps frames. (Nothing is drawn at idle either way; the thermal cap stays.)
        inactive_frame_interval: None,
        low_power_frame_interval: None,
        ..Default::default()
    }
}

/// The app icon for X11's `_NET_WM_ICON` (64 × 64, the packages' hicolor PNG), decoded only when
/// the window will be an X11 one (no `WAYLAND_DISPLAY`: GPUI then uses X11). Linux only.
fn x11_icon() -> Option<std::sync::Arc<image::RgbaImage>> {
    if !cfg!(target_os = "linux") || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|d| !d.is_empty()) {
        return None;
    }
    static PNG: &[u8] = include_bytes!("../../../assets/linux/icons/hicolor/64x64/apps/decibell.png");
    match image::load_from_memory_with_format(PNG, image::ImageFormat::Png) {
        Ok(icon) => Some(std::sync::Arc::new(icon.into_rgba8())),
        Err(e) => {
            log::warn!("[window] the X11 icon: {e}");
            None
        }
    }
}
