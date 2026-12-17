//! Native Win32 + Direct2D / DirectWrite UI for `decibell-setup.exe` and `Uninstall Decibell.exe`.
//!
//! Styled directly from `decibell_theme::PURE_BLACK` with bundled `Decibell Plex` (IBM Plex Sans)
//! and `Decibell Mono` (JetBrains Mono) loaded in memory via DirectWrite, zero external runtime
//! dependencies, Per-Monitor V2 DPI scaling, and native Windows 11 rounded corners.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use decibell_theme::{Color, PURE_BLACK};
use windows_numerics::Vector2;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_CAP_STYLE_ROUND, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_HWND_RENDER_TARGET_PROPERTIES,
    D2D1_LINE_JOIN_ROUND, D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Factory, ID2D1HwndRenderTarget,
    ID2D1SolidColorBrush, ID2D1StrokeStyle,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
    DWriteCreateFactory, IDWriteFactory, IDWriteFactory5, IDWriteFontCollection,
    IDWriteFontCollection1, IDWriteFontFileLoader, IDWriteFontSetBuilder1,
    IDWriteInMemoryFontFileLoader, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetClientRect, GetMessageW, HTCAPTION, HTCLIENT, IDC_ARROW, IDC_HAND, LoadCursorW, LoadIconW,
    MSG, PostMessageW, PostQuitMessage, RegisterClassW, SPI_GETWORKAREA, SW_MINIMIZE, SW_SHOW,
    SWP_NOACTIVATE, SWP_NOZORDER, SetCursor, SetWindowPos, ShowWindow, SystemParametersInfoW,
    TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCHITTEST, WM_PAINT,
    WM_SETCURSOR, WM_SIZE, WNDCLASSW, WS_CLIPCHILDREN, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU,
};
use windows::core::{HSTRING, Interface as _, PCWSTR, w};

use crate::ops::{self, InstallOptions, ProgressUpdate};
use crate::payload::Trailer;

// Bundled client fonts (loaded into DirectWrite from memory — zero OS installation).
const FONT_PLEX_REGULAR: &[u8] =
    include_bytes!("../../../assets/fonts/static/DecibellPlex-Regular.ttf");
const FONT_PLEX_MEDIUM: &[u8] =
    include_bytes!("../../../assets/fonts/static/DecibellPlex-Medium.ttf");
const FONT_PLEX_SEMIBOLD: &[u8] =
    include_bytes!("../../../assets/fonts/static/DecibellPlex-SemiBold.ttf");
const FONT_MONO_REGULAR: &[u8] =
    include_bytes!("../../../assets/fonts/static/DecibellMono-Regular.ttf");

const WM_APP_PROGRESS: u32 = WM_APP + 1;
const WM_APP_DONE: u32 = WM_APP + 2;

const TITLEBAR_H: f32 = 32.0;
const WIN_BTN_W: f32 = 40.0;
const INSTALLER_W: f32 = 460.0;
const UNINSTALLER_W: f32 = 450.0;

#[derive(Debug, Clone)]
pub enum UiLaunchMode {
    Install {
        self_exe: PathBuf,
        trailer: Trailer,
        initial_dir: PathBuf,
        preview_only: bool,
    },
    Uninstall {
        install_dir: PathBuf,
        version: String,
        preview_only: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Screen {
    InstallWelcome,
    InstallRunning,
    InstallProgress,
    InstallDone,
    UninstallConfirm,
    UninstallRunning,
    UninstallProgress,
    UninstallDone,
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionId {
    Minimize,
    Close,
    ToggleCustomize,
    BrowseDir,
    ToggleDesktopShortcut,
    ToggleStartMenuShortcut,
    ToggleStartOnBoot,
    StartInstall,
    CloseAndRetryInstall,
    ToggleLaunchOnFinish,
    FinishInstall,
    ToggleRemoveUserData,
    StartUninstall,
    CloseAndRetryUninstall,
    FinishUninstall,
}

#[derive(Debug, Clone, Copy)]
struct HitBox {
    id: ActionId,
    rect: D2D_RECT_F,
    disabled: bool,
}

#[derive(Default)]
struct WorkerShared {
    progress: f32,
    detail: String,
    result: Option<std::result::Result<(), String>>,
}

struct AppState {
    mode: UiLaunchMode,
    screen: Screen,
    version: String,
    payload_mb: u64,

    // Installer options (user-approved defaults)
    customize_open: bool,
    install_dir: PathBuf,
    desktop_shortcut: bool,
    start_menu_shortcut: bool,
    start_on_boot: bool,
    launch_on_finish: bool,

    // Uninstaller options (user-approved default: checked)
    remove_user_data: bool,

    // Progress state
    progress: f32,
    progress_detail: String,
    worker: Arc<Mutex<WorkerShared>>,

    // Interaction state
    hovered: Option<ActionId>,
    pressed: Option<ActionId>,
    tracking_mouse: bool,
    hit_boxes: Vec<HitBox>,

    // Rendering resources
    dpi: f32,
    d2d: ID2D1Factory,
    rt: Option<ID2D1HwndRenderTarget>,
    stroke_round: ID2D1StrokeStyle,
    fonts: FontBundle,
}

struct FontBundle {
    _loader: Option<IDWriteInMemoryFontFileLoader>,
    _collection: Option<IDWriteFontCollection1>,
    titlebar: IDWriteTextFormat,
    heading: IDWriteTextFormat,
    heading_sm: IDWriteTextFormat,
    body: IDWriteTextFormat,
    body_med: IDWriteTextFormat,
    sub: IDWriteTextFormat,
    section: IDWriteTextFormat,
    button_bold: IDWriteTextFormat,
    button_med: IDWriteTextFormat,
    button_sm: IDWriteTextFormat,
    mono: IDWriteTextFormat,
    mono_bold_right: IDWriteTextFormat,
}

impl FontBundle {
    fn new(dwrite: &IDWriteFactory) -> Result<Self> {
        let (loader, collection, sans_family, mono_family) = load_bundled_fonts(dwrite);
        let base_coll: Option<IDWriteFontCollection> =
            collection.as_ref().and_then(|c| c.cast().ok());

        let mk = |family: &str,
                  weight,
                  size: f32,
                  align,
                  valign,
                  wrap|
         -> Result<IDWriteTextFormat> {
            unsafe {
                let fmt = dwrite.CreateTextFormat(
                    &HSTRING::from(family),
                    base_coll.as_ref(),
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("en-US"),
                )?;
                fmt.SetTextAlignment(align)?;
                fmt.SetParagraphAlignment(valign)?;
                fmt.SetWordWrapping(wrap)?;
                if wrap == DWRITE_WORD_WRAPPING_NO_WRAP {
                    let trimming = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: 0,
                        delimiterCount: 0,
                    };
                    let _ = fmt.SetTrimming(&trimming, None);
                }
                Ok(fmt)
            }
        };

        Ok(Self {
            _loader: loader,
            _collection: collection,
            titlebar: mk(
                &sans_family,
                DWRITE_FONT_WEIGHT_MEDIUM,
                12.0,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                DWRITE_WORD_WRAPPING_NO_WRAP,
            )?,
            heading: mk(
                &sans_family,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                17.0,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                DWRITE_WORD_WRAPPING_NO_WRAP,
            )?,
            heading_sm: mk(
                &sans_family,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                16.0,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                DWRITE_WORD_WRAPPING_NO_WRAP,
            )?,
            body: mk(
                &sans_family,
                DWRITE_FONT_WEIGHT_REGULAR,
                13.0,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                DWRITE_WORD_WRAPPING_WRAP,
            )?,
            body_med: mk(
                &sans_family,
                DWRITE_FONT_WEIGHT_MEDIUM,
                13.0,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                DWRITE_WORD_WRAPPING_NO_WRAP,
            )?,
            sub: mk(
                &sans_family,
                DWRITE_FONT_WEIGHT_REGULAR,
                12.0,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                DWRITE_WORD_WRAPPING_WRAP,
            )?,
            section: mk(
                &sans_family,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                11.0,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                DWRITE_WORD_WRAPPING_NO_WRAP,
            )?,
            button_bold: mk(
                &sans_family,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                13.0,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                DWRITE_WORD_WRAPPING_NO_WRAP,
            )?,
            button_med: mk(
                &sans_family,
                DWRITE_FONT_WEIGHT_MEDIUM,
                13.0,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                DWRITE_WORD_WRAPPING_NO_WRAP,
            )?,
            button_sm: mk(
                &sans_family,
                DWRITE_FONT_WEIGHT_MEDIUM,
                12.0,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                DWRITE_WORD_WRAPPING_NO_WRAP,
            )?,
            mono: mk(
                &mono_family,
                DWRITE_FONT_WEIGHT_REGULAR,
                12.0,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                DWRITE_WORD_WRAPPING_NO_WRAP,
            )?,
            mono_bold_right: mk(
                &mono_family,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                12.0,
                DWRITE_TEXT_ALIGNMENT_TRAILING,
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                DWRITE_WORD_WRAPPING_NO_WRAP,
            )?,
        })
    }
}

fn load_bundled_fonts(
    dwrite: &IDWriteFactory,
) -> (
    Option<IDWriteInMemoryFontFileLoader>,
    Option<IDWriteFontCollection1>,
    String,
    String,
) {
    let loaded = (|| -> windows::core::Result<(IDWriteInMemoryFontFileLoader, IDWriteFontCollection1)> {
        unsafe {
            let f5: IDWriteFactory5 = dwrite.cast()?;
            let loader = f5.CreateInMemoryFontFileLoader()?;
            let file_loader: IDWriteFontFileLoader = loader.cast()?;
            f5.RegisterFontFileLoader(&file_loader)?;
            let builder: IDWriteFontSetBuilder1 = f5.CreateFontSetBuilder()?;
            for bytes in [
                FONT_PLEX_REGULAR,
                FONT_PLEX_MEDIUM,
                FONT_PLEX_SEMIBOLD,
                FONT_MONO_REGULAR,
            ] {
                let font_file = loader.CreateInMemoryFontFileReference(
                    dwrite,
                    bytes.as_ptr() as *const _,
                    bytes.len() as u32,
                    None,
                )?;
                builder.AddFontFile(&font_file)?;
            }
            let set = builder.CreateFontSet()?;
            let collection = f5.CreateFontCollectionFromFontSet(&set)?;
            Ok((loader, collection))
        }
    })();

    match loaded {
        Ok((loader, collection)) => (
            Some(loader),
            Some(collection),
            "Decibell Plex".into(),
            "Decibell Mono".into(),
        ),
        Err(_) => (None, None, "Segoe UI".into(), "Consolas".into()),
    }
}

thread_local! {
    static STATE: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

pub fn run(mode: UiLaunchMode) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
            .context("D2D1CreateFactory failed")?;
        let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
            .context("DWriteCreateFactory failed")?;
        let stroke_props = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            ..Default::default()
        };
        let stroke_round = d2d.CreateStrokeStyle(&stroke_props, None)?;
        let fonts = FontBundle::new(&dwrite).context("failed to initialize DirectWrite fonts")?;

        let (screen, version, payload_mb, install_dir, title) = match &mode {
            UiLaunchMode::Install {
                trailer,
                initial_dir,
                ..
            } => {
                let mb = (trailer.total_uncompressed_bytes.saturating_add(1024 * 1024 - 1))
                    / (1024 * 1024);
                (
                    Screen::InstallWelcome,
                    trailer.version.clone(),
                    mb.max(1),
                    initial_dir.clone(),
                    "Decibell Setup",
                )
            }
            UiLaunchMode::Uninstall {
                install_dir,
                version,
                ..
            } => (
                Screen::UninstallConfirm,
                version.clone(),
                0,
                install_dir.clone(),
                "Uninstall Decibell",
            ),
        };

        let state = AppState {
            mode,
            screen,
            version,
            payload_mb,
            customize_open: false,
            install_dir,
            desktop_shortcut: true,
            start_menu_shortcut: false,
            start_on_boot: true,
            launch_on_finish: true,
            remove_user_data: true,
            progress: 0.0,
            progress_detail: String::new(),
            worker: Arc::new(Mutex::new(WorkerShared::default())),
            hovered: None,
            pressed: None,
            tracking_mouse: false,
            hit_boxes: Vec::new(),
            dpi: 96.0,
            d2d,
            rt: None,
            stroke_round,
            fonts,
        };

        let (init_w, init_h) = state.desired_size_dip();
        STATE.with(|s| *s.borrow_mut() = Some(state));

        let module = GetModuleHandleW(None)?;
        let class_name = w!("DecibellSetupWindow");
        let icon = LoadIconW(Some(module.into()), PCWSTR(1 as *const u16)).ok();
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: module.into(),
            hIcon: icon.unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            &HSTRING::from(title),
            WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU | WS_CLIPCHILDREN,
            0,
            0,
            init_w as i32,
            init_h as i32,
            None,
            None,
            Some(module.into()),
            None,
        )
        .context("CreateWindowExW failed")?;

        // Native Windows 11 rounded corners + exact #1a1e27 border + dark titlebar hint.
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of_val(&corner) as u32,
        );
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as *const _,
            std::mem::size_of_val(&dark) as u32,
        );
        // COLORREF is 0x00BBGGRR for #1A1E27 -> 0x00271E1A
        let border_color = COLORREF(0x0027_1E1A);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &border_color as *const _ as *const _,
            std::mem::size_of_val(&border_color) as u32,
        );

        let dpi = GetDpiForWindow(hwnd).max(96) as f32;
        STATE.with(|s| {
            if let Some(st) = s.borrow_mut().as_mut() {
                st.dpi = dpi;
            }
        });
        resize_and_center(hwnd, true);

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = InvalidateRect(Some(hwnd), None, false);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        STATE.with(|s| *s.borrow_mut() = None);
    }
    Ok(())
}

impl AppState {
    fn is_installer(&self) -> bool {
        matches!(self.mode, UiLaunchMode::Install { .. })
    }

    fn window_title(&self) -> &'static str {
        if self.is_installer() {
            "Decibell Setup"
        } else {
            "Uninstall Decibell"
        }
    }

    fn is_busy(&self) -> bool {
        matches!(
            self.screen,
            Screen::InstallProgress | Screen::UninstallProgress
        )
    }

    fn desired_size_dip(&self) -> (f32, f32) {
        match &self.screen {
            Screen::InstallWelcome => (
                INSTALLER_W,
                if self.customize_open { 456.0 } else { 286.0 },
            ),
            Screen::InstallRunning => (INSTALLER_W, 218.0),
            Screen::InstallProgress => (INSTALLER_W, 198.0),
            Screen::InstallDone => (INSTALLER_W, 244.0),
            Screen::UninstallConfirm => (UNINSTALLER_W, 280.0),
            Screen::UninstallRunning => (UNINSTALLER_W, 218.0),
            Screen::UninstallProgress => (UNINSTALLER_W, 198.0),
            Screen::UninstallDone => (UNINSTALLER_W, 210.0),
            Screen::Error(_) => (INSTALLER_W, 224.0),
        }
    }

    fn ensure_rt(&mut self, hwnd: HWND) -> windows::core::Result<ID2D1HwndRenderTarget> {
        if let Some(rt) = &self.rt {
            return Ok(rt.clone());
        }
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let size = D2D_SIZE_U {
            width: (rc.right - rc.left).max(1) as u32,
            height: (rc.bottom - rc.top).max(1) as u32,
        };
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: self.dpi,
            dpiY: self.dpi,
            ..Default::default()
        };
        let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: size,
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        let rt = unsafe { self.d2d.CreateHwndRenderTarget(&props, &hwnd_props)? };
        unsafe {
            rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            rt.SetDpi(self.dpi, self.dpi);
        }
        self.rt = Some(rt.clone());
        Ok(rt)
    }

    fn paint(&mut self, hwnd: HWND) {
        let Ok(rt) = self.ensure_rt(hwnd) else {
            return;
        };
        self.hit_boxes.clear();
        let (w, h) = self.desired_size_dip();

        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&d2d_color(PURE_BLACK.color_bg_darkest)));

            self.draw_titlebar(&rt, w);
            match self.screen.clone() {
                Screen::InstallWelcome => self.draw_install_welcome(&rt, w, h),
                Screen::InstallRunning => self.draw_running_prompt(&rt, w, h, true),
                Screen::InstallProgress => self.draw_progress(&rt, w, true),
                Screen::InstallDone => self.draw_install_done(&rt, w, h),
                Screen::UninstallConfirm => self.draw_uninstall_confirm(&rt, w, h),
                Screen::UninstallRunning => self.draw_running_prompt(&rt, w, h, false),
                Screen::UninstallProgress => self.draw_progress(&rt, w, false),
                Screen::UninstallDone => self.draw_uninstall_done(&rt, w, h),
                Screen::Error(msg) => self.draw_error(&rt, w, h, &msg),
            }

            if rt.EndDraw(None, None).is_err() {
                self.rt = None;
            }
        }
    }

    fn draw_titlebar(&mut self, rt: &ID2D1HwndRenderTarget, w: f32) {
        fill_rect(rt, rect(0.0, 0.0, w, TITLEBAR_H), PURE_BLACK.color_bg_titlebar);
        fill_rect(rt, rect(0.0, TITLEBAR_H - 1.0, w, TITLEBAR_H), PURE_BLACK.color_border);

        draw_text(
            rt,
            self.window_title(),
            &self.fonts.titlebar,
            rect(80.0, 0.0, w - 80.0, TITLEBAR_H),
            PURE_BLACK.color_text_secondary,
        );

        let close_r = rect(w - WIN_BTN_W, 0.0, w, TITLEBAR_H - 1.0);
        let min_r = rect(w - WIN_BTN_W * 2.0, 0.0, w - WIN_BTN_W, TITLEBAR_H - 1.0);

        // 1px vertical divider left of window controls
        fill_rect(
            rt,
            rect(min_r.left - 1.0, 8.0, min_r.left, TITLEBAR_H - 8.0),
            PURE_BLACK.color_border,
        );

        // Minimize button
        let min_hot = self.hovered == Some(ActionId::Minimize);
        if min_hot {
            fill_rect(rt, min_r, PURE_BLACK.color_surface_active);
        }
        let min_fg = if min_hot {
            PURE_BLACK.color_text_primary
        } else {
            PURE_BLACK.color_text_secondary
        };
        let cx = (min_r.left + min_r.right) * 0.5;
        let cy = (min_r.top + min_r.bottom) * 0.5;
        draw_line(rt, cx - 5.0, cy, cx + 5.0, cy, 1.1, min_fg, &self.stroke_round);
        self.hit_boxes.push(HitBox {
            id: ActionId::Minimize,
            rect: min_r,
            disabled: false,
        });

        // Close button
        let busy = self.is_busy();
        let close_hot = !busy && self.hovered == Some(ActionId::Close);
        if close_hot {
            fill_rect(rt, close_r, PURE_BLACK.color_error);
        }
        let close_fg = if busy {
            PURE_BLACK.color_text_faint
        } else if close_hot {
            PURE_BLACK.color_on_error
        } else {
            PURE_BLACK.color_text_secondary
        };
        let cx = (close_r.left + close_r.right) * 0.5;
        let cy = (close_r.top + close_r.bottom) * 0.5;
        draw_line(
            rt,
            cx - 4.0,
            cy - 4.0,
            cx + 4.0,
            cy + 4.0,
            1.15,
            close_fg,
            &self.stroke_round,
        );
        draw_line(
            rt,
            cx + 4.0,
            cy - 4.0,
            cx - 4.0,
            cy + 4.0,
            1.15,
            close_fg,
            &self.stroke_round,
        );
        self.hit_boxes.push(HitBox {
            id: ActionId::Close,
            rect: close_r,
            disabled: busy,
        });
    }

    fn draw_install_welcome(&mut self, rt: &ID2D1HwndRenderTarget, w: f32, h: f32) {
        let pad = 20.0;
        let mut y = TITLEBAR_H + 20.0;

        // Hero: Decibell vector icon + title + version pill + subtitle
        draw_decibell_icon(rt, pad, y, 46.0);
        let tx = pad + 60.0;
        draw_text(
            rt,
            "Install Decibell",
            &self.fonts.heading,
            rect(tx, y + 1.0, tx + 145.0, y + 25.0),
            PURE_BLACK.color_text_bright,
        );
        // Version pill
        let pill_w = (self.version.len() as f32 * 7.4 + 14.0).clamp(44.0, 120.0);
        let pill_r = rect(tx + 126.0, y + 3.0, tx + 126.0 + pill_w, y + 22.0);
        fill_rounded(rt, pill_r, 4.0, PURE_BLACK.color_accent_soft);
        draw_text(
            rt,
            &self.version,
            &self.fonts.mono,
            rect(pill_r.left + 7.0, pill_r.top, pill_r.right - 4.0, pill_r.bottom),
            PURE_BLACK.color_accent_bright,
        );
        draw_text(
            rt,
            "Decentralized voice, video, and chat for Windows.",
            &self.fonts.body,
            rect(tx, y + 25.0, w - pad, y + 48.0),
            PURE_BLACK.color_text_secondary,
        );

        y += 64.0;

        // Options Card (collapsible Customize drawer)
        let card_h = if self.customize_open { 232.0 } else { 58.0 };
        let card_r = rect(pad, y, w - pad, y + card_h);
        fill_rounded(rt, card_r, 6.0, PURE_BLACK.color_bg_light);
        stroke_rounded(rt, card_r, 6.0, 1.0, PURE_BLACK.color_border_divider);

        let hdr_r = rect(card_r.left + 1.0, card_r.top + 1.0, card_r.right - 1.0, card_r.top + 57.0);
        if self.hovered == Some(ActionId::ToggleCustomize) {
            fill_rounded(rt, hdr_r, 5.0, PURE_BLACK.color_bg_lighter);
        }
        draw_text(
            rt,
            &format!("Install options  ·  ~{} MB", self.payload_mb),
            &self.fonts.body_med,
            rect(card_r.left + 14.0, card_r.top + 11.0, card_r.right - 105.0, card_r.top + 31.0),
            PURE_BLACK.color_text_primary,
        );

        let mut parts = Vec::new();
        if self.desktop_shortcut {
            parts.push("Desktop shortcut");
        }
        if self.start_menu_shortcut {
            parts.push("Start Menu");
        }
        parts.push(if self.start_on_boot {
            "Start on boot"
        } else {
            "Manual start"
        });
        let summary = parts.join(" · ");
        draw_text(
            rt,
            &summary,
            &self.fonts.sub,
            rect(card_r.left + 14.0, card_r.top + 31.0, card_r.right - 105.0, card_r.top + 50.0),
            PURE_BLACK.color_text_muted,
        );

        // "Customize" label + chevron
        draw_text(
            rt,
            "Customize",
            &self.fonts.button_sm,
            rect(card_r.right - 98.0, card_r.top + 14.0, card_r.right - 26.0, card_r.top + 42.0),
            PURE_BLACK.color_accent_bright,
        );
        let chx = card_r.right - 19.0;
        let chy = card_r.top + 28.0;
        if self.customize_open {
            draw_line(rt, chx - 3.5, chy + 1.5, chx, chy - 2.0, 1.4, PURE_BLACK.color_accent_bright, &self.stroke_round);
            draw_line(rt, chx, chy - 2.0, chx + 3.5, chy + 1.5, 1.4, PURE_BLACK.color_accent_bright, &self.stroke_round);
        } else {
            draw_line(rt, chx - 3.5, chy - 2.0, chx, chy + 1.5, 1.4, PURE_BLACK.color_accent_bright, &self.stroke_round);
            draw_line(rt, chx, chy + 1.5, chx + 3.5, chy - 2.0, 1.4, PURE_BLACK.color_accent_bright, &self.stroke_round);
        }
        self.hit_boxes.push(HitBox {
            id: ActionId::ToggleCustomize,
            rect: hdr_r,
            disabled: false,
        });

        if self.customize_open {
            let div_y = card_r.top + 58.0;
            fill_rect(
                rt,
                rect(card_r.left, div_y, card_r.right, div_y + 1.0),
                PURE_BLACK.color_border_divider,
            );
            let mut dy = div_y + 12.0;

            draw_text(
                rt,
                "INSTALL LOCATION",
                &self.fonts.section,
                rect(card_r.left + 14.0, dy, card_r.right - 14.0, dy + 16.0),
                PURE_BLACK.color_text_muted,
            );
            dy += 20.0;

            let browse_w = 76.0;
            let input_r = rect(card_r.left + 14.0, dy, card_r.right - 14.0 - browse_w - 8.0, dy + 30.0);
            fill_rounded(rt, input_r, 4.0, PURE_BLACK.color_bg_darkest);
            stroke_rounded(rt, input_r, 4.0, 1.0, PURE_BLACK.color_border);
            let dir_str = self.install_dir.to_string_lossy();
            draw_text(
                rt,
                &dir_str,
                &self.fonts.mono,
                rect(input_r.left + 9.0, input_r.top, input_r.right - 8.0, input_r.bottom),
                PURE_BLACK.color_text_primary,
            );

            let browse_r = rect(input_r.right + 8.0, dy, card_r.right - 14.0, dy + 30.0);
            self.draw_quiet_button(rt, browse_r, "Browse…", ActionId::BrowseDir);

            dy += 40.0;
            self.draw_checkbox_row(
                rt,
                rect(card_r.left + 6.0, dy, card_r.right - 6.0, dy + 30.0),
                "Create Desktop shortcut",
                None,
                self.desktop_shortcut,
                false,
                ActionId::ToggleDesktopShortcut,
            );
            dy += 30.0;
            self.draw_checkbox_row(
                rt,
                rect(card_r.left + 6.0, dy, card_r.right - 6.0, dy + 30.0),
                "Create Start Menu shortcut",
                None,
                self.start_menu_shortcut,
                false,
                ActionId::ToggleStartMenuShortcut,
            );
            dy += 30.0;
            self.draw_checkbox_row(
                rt,
                rect(card_r.left + 6.0, dy, card_r.right - 6.0, dy + 30.0),
                "Start Decibell when computer starts",
                None,
                self.start_on_boot,
                false,
                ActionId::ToggleStartOnBoot,
            );
        }

        // Footer bar
        let footer_y = h - 56.0;
        self.draw_footer_bar(rt, w, h, footer_y);
        draw_text(
            rt,
            "Per-user · No admin required",
            &self.fonts.sub,
            rect(pad, footer_y + 19.0, w - 190.0, footer_y + 39.0),
            PURE_BLACK.color_text_faint,
        );
        let install_r = rect(w - pad - 82.0, footer_y + 11.0, w - pad, footer_y + 45.0);
        let cancel_r = rect(install_r.left - 8.0 - 76.0, footer_y + 11.0, install_r.left - 8.0, footer_y + 45.0);
        self.draw_secondary_button(rt, cancel_r, "Cancel", ActionId::Close);
        self.draw_primary_button(rt, install_r, "Install", ActionId::StartInstall);
    }

    fn draw_progress(&mut self, rt: &ID2D1HwndRenderTarget, w: f32, is_install: bool) {
        let pad = 20.0;
        let y = TITLEBAR_H + 22.0;

        draw_decibell_icon(rt, pad, y, 42.0);
        let tx = pad + 56.0;
        let title = if is_install {
            "Installing Decibell…"
        } else {
            "Uninstalling Decibell…"
        };
        let subtitle = if is_install {
            format!("Setting up version {} in your user folder.", self.version)
        } else {
            "Removing installed files and system entries.".into()
        };
        let pct = (self.progress.clamp(0.0, 1.0) * 100.0).round() as u32;
        let accent = if is_install {
            PURE_BLACK.color_accent
        } else {
            PURE_BLACK.color_error
        };

        draw_text(
            rt,
            title,
            &self.fonts.heading_sm,
            rect(tx, y + 1.0, w - pad - 52.0, y + 23.0),
            PURE_BLACK.color_text_bright,
        );
        draw_text(
            rt,
            &format!("{pct}%"),
            &self.fonts.mono_bold_right,
            rect(w - pad - 52.0, y + 3.0, w - pad, y + 23.0),
            accent,
        );
        draw_text(
            rt,
            &subtitle,
            &self.fonts.sub,
            rect(tx, y + 24.0, w - pad, y + 44.0),
            PURE_BLACK.color_text_secondary,
        );

        let bar_y = y + 66.0;
        let track_r = rect(pad, bar_y, w - pad, bar_y + 4.0);
        fill_rounded(rt, track_r, 2.0, PURE_BLACK.color_bg_lighter);
        let fill_w = ((w - pad * 2.0) * self.progress.clamp(0.0, 1.0)).max(4.0);
        fill_rounded(rt, rect(pad, bar_y, pad + fill_w, bar_y + 4.0), 2.0, accent);

        draw_text(
            rt,
            &self.progress_detail,
            &self.fonts.mono,
            rect(pad, bar_y + 14.0, w - pad, bar_y + 34.0),
            PURE_BLACK.color_text_muted,
        );
    }

    fn draw_install_done(&mut self, rt: &ID2D1HwndRenderTarget, w: f32, h: f32) {
        let pad = 20.0;
        let y = TITLEBAR_H + 20.0;

        draw_decibell_icon(rt, pad, y, 46.0);
        let tx = pad + 60.0;
        draw_text(
            rt,
            "Decibell is ready",
            &self.fonts.heading,
            rect(tx, y + 2.0, w - pad, y + 26.0),
            PURE_BLACK.color_text_bright,
        );
        draw_text(
            rt,
            &format!("Version {} was installed successfully.", self.version),
            &self.fonts.body,
            rect(tx, y + 26.0, w - pad, y + 48.0),
            PURE_BLACK.color_text_secondary,
        );

        let card_y = y + 64.0;
        let card_r = rect(pad, card_y, w - pad, card_y + 42.0);
        fill_rounded(rt, card_r, 6.0, PURE_BLACK.color_bg_light);
        stroke_rounded(rt, card_r, 6.0, 1.0, PURE_BLACK.color_border_divider);
        self.draw_checkbox_row(
            rt,
            rect(card_r.left + 6.0, card_r.top + 6.0, card_r.right - 6.0, card_r.bottom - 6.0),
            "Launch Decibell",
            None,
            self.launch_on_finish,
            false,
            ActionId::ToggleLaunchOnFinish,
        );

        let footer_y = h - 56.0;
        self.draw_footer_bar(rt, w, h, footer_y);
        let label = if self.launch_on_finish {
            "Launch Decibell"
        } else {
            "Finish"
        };
        let btn_w = if self.launch_on_finish { 132.0 } else { 88.0 };
        let btn_r = rect(w - pad - btn_w, footer_y + 11.0, w - pad, footer_y + 45.0);
        self.draw_primary_button(rt, btn_r, label, ActionId::FinishInstall);
    }

    fn draw_running_prompt(
        &mut self,
        rt: &ID2D1HwndRenderTarget,
        w: f32,
        h: f32,
        is_install: bool,
    ) {
        let pad = 20.0;
        let y = TITLEBAR_H + 20.0;

        draw_decibell_icon(rt, pad, y, 44.0);
        let tx = pad + 58.0;
        draw_text(
            rt,
            "Decibell is currently running",
            &self.fonts.heading_sm,
            rect(tx, y + 1.0, w - pad, y + 24.0),
            PURE_BLACK.color_text_bright,
        );
        let body = if is_install {
            "Close Decibell (including in the system tray) so setup can update the installed files cleanly."
        } else {
            "Close Decibell (including in the system tray) so the uninstaller can remove all files cleanly."
        };
        draw_text(
            rt,
            body,
            &self.fonts.body,
            rect(tx, y + 26.0, w - pad, y + 84.0),
            PURE_BLACK.color_text_secondary,
        );

        let footer_y = h - 56.0;
        self.draw_footer_bar(rt, w, h, footer_y);
        let primary_r = rect(w - pad - 188.0, footer_y + 11.0, w - pad, footer_y + 45.0);
        let cancel_r = rect(primary_r.left - 8.0 - 76.0, footer_y + 11.0, primary_r.left - 8.0, footer_y + 45.0);
        self.draw_secondary_button(rt, cancel_r, "Cancel", ActionId::Close);
        self.draw_primary_button(
            rt,
            primary_r,
            "Close Decibell & Continue",
            if is_install {
                ActionId::CloseAndRetryInstall
            } else {
                ActionId::CloseAndRetryUninstall
            },
        );
    }

    fn draw_uninstall_confirm(&mut self, rt: &ID2D1HwndRenderTarget, w: f32, h: f32) {
        let pad = 20.0;
        let y = TITLEBAR_H + 20.0;

        draw_decibell_icon(rt, pad, y, 46.0);
        let tx = pad + 60.0;
        draw_text(
            rt,
            "Uninstall Decibell?",
            &self.fonts.heading,
            rect(tx, y + 2.0, w - pad, y + 26.0),
            PURE_BLACK.color_text_bright,
        );
        draw_text(
            rt,
            &format!(
                "Removes Decibell {}, shortcuts, and startup entries.",
                self.version
            ),
            &self.fonts.body,
            rect(tx, y + 26.0, w - pad, y + 54.0),
            PURE_BLACK.color_text_secondary,
        );

        let card_y = y + 66.0;
        let card_r = rect(pad, card_y, w - pad, card_y + 78.0);
        fill_rounded(rt, card_r, 6.0, PURE_BLACK.color_bg_light);
        stroke_rounded(rt, card_r, 6.0, 1.0, PURE_BLACK.color_border_divider);
        self.draw_checkbox_row(
            rt,
            rect(card_r.left + 6.0, card_r.top + 6.0, card_r.right - 6.0, card_r.bottom - 6.0),
            "Also remove my local settings & cache",
            Some(r"Deletes preferences, local keys, and cache in %APPDATA%\decibell and %LOCALAPPDATA%\Decibell."),
            self.remove_user_data,
            true,
            ActionId::ToggleRemoveUserData,
        );

        let footer_y = h - 56.0;
        self.draw_footer_bar(rt, w, h, footer_y);
        let uninst_r = rect(w - pad - 96.0, footer_y + 11.0, w - pad, footer_y + 45.0);
        let cancel_r = rect(uninst_r.left - 8.0 - 76.0, footer_y + 11.0, uninst_r.left - 8.0, footer_y + 45.0);
        self.draw_secondary_button(rt, cancel_r, "Cancel", ActionId::Close);
        self.draw_danger_button(rt, uninst_r, "Uninstall", ActionId::StartUninstall);
    }

    fn draw_uninstall_done(&mut self, rt: &ID2D1HwndRenderTarget, w: f32, h: f32) {
        let pad = 20.0;
        let y = TITLEBAR_H + 20.0;

        draw_decibell_icon(rt, pad, y, 44.0);
        let tx = pad + 58.0;
        draw_text(
            rt,
            "Decibell was uninstalled",
            &self.fonts.heading,
            rect(tx, y + 1.0, w - pad, y + 25.0),
            PURE_BLACK.color_text_bright,
        );
        let msg = if self.remove_user_data {
            "Application files, shortcuts, registry entries, and local settings & cache have been removed."
        } else {
            "Application files, shortcuts, and registry entries have been removed. Your local settings were kept."
        };
        draw_text(
            rt,
            msg,
            &self.fonts.body,
            rect(tx, y + 27.0, w - pad, y + 84.0),
            PURE_BLACK.color_text_secondary,
        );

        let footer_y = h - 56.0;
        self.draw_footer_bar(rt, w, h, footer_y);
        let close_r = rect(w - pad - 82.0, footer_y + 11.0, w - pad, footer_y + 45.0);
        self.draw_secondary_button(rt, close_r, "Close", ActionId::FinishUninstall);
    }

    fn draw_error(&mut self, rt: &ID2D1HwndRenderTarget, w: f32, h: f32, msg: &str) {
        let pad = 20.0;
        let y = TITLEBAR_H + 20.0;

        draw_decibell_icon(rt, pad, y, 44.0);
        let tx = pad + 58.0;
        let heading = if self.is_installer() {
            "Installation failed"
        } else {
            "Uninstall failed"
        };
        draw_text(
            rt,
            heading,
            &self.fonts.heading,
            rect(tx, y + 1.0, w - pad, y + 25.0),
            PURE_BLACK.color_error,
        );
        draw_text(
            rt,
            msg,
            &self.fonts.body,
            rect(tx, y + 27.0, w - pad, h - 66.0),
            PURE_BLACK.color_text_secondary,
        );

        let footer_y = h - 56.0;
        self.draw_footer_bar(rt, w, h, footer_y);
        let close_r = rect(w - pad - 82.0, footer_y + 11.0, w - pad, footer_y + 45.0);
        self.draw_secondary_button(rt, close_r, "Close", ActionId::Close);
    }

    fn draw_footer_bar(&self, rt: &ID2D1HwndRenderTarget, w: f32, h: f32, footer_y: f32) {
        fill_rect(rt, rect(0.0, footer_y, w, h), PURE_BLACK.color_bg_dark);
        fill_rect(rt, rect(0.0, footer_y, w, footer_y + 1.0), PURE_BLACK.color_border_divider);
    }

    fn draw_primary_button(
        &mut self,
        rt: &ID2D1HwndRenderTarget,
        r: D2D_RECT_F,
        label: &str,
        id: ActionId,
    ) {
        let bg = if self.pressed == Some(id) {
            PURE_BLACK.color_accent_pressed
        } else if self.hovered == Some(id) {
            PURE_BLACK.color_accent_hover
        } else {
            PURE_BLACK.color_accent
        };
        fill_rounded(rt, r, 4.0, bg);
        draw_text(rt, label, &self.fonts.button_bold, r, PURE_BLACK.color_on_accent);
        self.hit_boxes.push(HitBox {
            id,
            rect: r,
            disabled: false,
        });
    }

    fn draw_danger_button(
        &mut self,
        rt: &ID2D1HwndRenderTarget,
        r: D2D_RECT_F,
        label: &str,
        id: ActionId,
    ) {
        let bg = if self.hovered == Some(id) || self.pressed == Some(id) {
            Color(0xD45D_67FF)
        } else {
            PURE_BLACK.color_error
        };
        fill_rounded(rt, r, 6.0, bg);
        draw_text(rt, label, &self.fonts.button_bold, r, PURE_BLACK.color_on_error);
        self.hit_boxes.push(HitBox {
            id,
            rect: r,
            disabled: false,
        });
    }

    fn draw_secondary_button(
        &mut self,
        rt: &ID2D1HwndRenderTarget,
        r: D2D_RECT_F,
        label: &str,
        id: ActionId,
    ) {
        if self.hovered == Some(id) || self.pressed == Some(id) {
            fill_rounded(rt, r, 6.0, PURE_BLACK.color_surface_hover);
        }
        stroke_rounded(rt, r, 6.0, 1.0, PURE_BLACK.color_border);
        draw_text(rt, label, &self.fonts.button_med, r, PURE_BLACK.color_text_primary);
        self.hit_boxes.push(HitBox {
            id,
            rect: r,
            disabled: false,
        });
    }

    fn draw_quiet_button(
        &mut self,
        rt: &ID2D1HwndRenderTarget,
        r: D2D_RECT_F,
        label: &str,
        id: ActionId,
    ) {
        let hot = self.hovered == Some(id) || self.pressed == Some(id);
        if hot {
            fill_rounded(rt, r, 4.0, PURE_BLACK.color_surface_hover);
        }
        stroke_rounded(rt, r, 4.0, 1.0, PURE_BLACK.color_border);
        let fg = if hot {
            PURE_BLACK.color_text_primary
        } else {
            PURE_BLACK.color_text_secondary
        };
        draw_text(rt, label, &self.fonts.button_sm, r, fg);
        self.hit_boxes.push(HitBox {
            id,
            rect: r,
            disabled: false,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_checkbox_row(
        &mut self,
        rt: &ID2D1HwndRenderTarget,
        r: D2D_RECT_F,
        label: &str,
        sublabel: Option<&str>,
        checked: bool,
        danger: bool,
        id: ActionId,
    ) {
        if self.hovered == Some(id) {
            fill_rounded(rt, r, 4.0, PURE_BLACK.color_surface_hover);
        }
        let box_x = r.left + 8.0;
        let box_y = if sublabel.is_some() {
            r.top + 8.0
        } else {
            (r.top + r.bottom) * 0.5 - 8.0
        };
        let box_r = rect(box_x, box_y, box_x + 16.0, box_y + 16.0);
        if checked {
            let fill = if danger {
                PURE_BLACK.color_error
            } else {
                PURE_BLACK.color_accent
            };
            let check_fg = if danger {
                PURE_BLACK.color_on_error
            } else {
                PURE_BLACK.color_on_accent
            };
            fill_rounded(rt, box_r, 4.0, fill);
            draw_line(
                rt,
                box_x + 3.8,
                box_y + 8.2,
                box_x + 6.7,
                box_y + 11.2,
                1.8,
                check_fg,
                &self.stroke_round,
            );
            draw_line(
                rt,
                box_x + 6.7,
                box_y + 11.2,
                box_x + 12.2,
                box_y + 4.9,
                1.8,
                check_fg,
                &self.stroke_round,
            );
        } else {
            fill_rounded(rt, box_r, 4.0, PURE_BLACK.color_bg_lighter);
            stroke_rounded(rt, box_r, 4.0, 1.0, Color(0x6E76_8680));
        }

        let tx = box_x + 26.0;
        if let Some(sub) = sublabel {
            draw_text(
                rt,
                label,
                &self.fonts.body_med,
                rect(tx, r.top + 6.0, r.right - 8.0, r.top + 25.0),
                PURE_BLACK.color_text_primary,
            );
            draw_text(
                rt,
                sub,
                &self.fonts.sub,
                rect(tx, r.top + 26.0, r.right - 8.0, r.bottom - 4.0),
                PURE_BLACK.color_text_muted,
            );
        } else {
            let ty = (r.top + r.bottom) * 0.5 - 9.0;
            draw_text(
                rt,
                label,
                &self.fonts.body_med,
                rect(tx, ty, r.right - 8.0, ty + 20.0),
                PURE_BLACK.color_text_primary,
            );
        }

        self.hit_boxes.push(HitBox {
            id,
            rect: r,
            disabled: false,
        });
    }

    fn hit_test(&self, x_dip: f32, y_dip: f32) -> Option<ActionId> {
        self.hit_boxes.iter().rev().find_map(|b| {
            if !b.disabled
                && x_dip >= b.rect.left
                && x_dip <= b.rect.right
                && y_dip >= b.rect.top
                && y_dip <= b.rect.bottom
            {
                Some(b.id)
            } else {
                None
            }
        })
    }

    fn handle_action(&mut self, hwnd: HWND, id: ActionId) -> bool {
        match id {
            ActionId::Minimize => {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_MINIMIZE);
                }
                false
            }
            ActionId::Close => {
                if !self.is_busy() {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                false
            }
            ActionId::ToggleCustomize => {
                self.customize_open = !self.customize_open;
                true
            }
            ActionId::BrowseDir => {
                if let Some(chosen) = ops::browse_for_folder(hwnd, &self.install_dir) {
                    self.install_dir = chosen;
                }
                false
            }
            ActionId::ToggleDesktopShortcut => {
                self.desktop_shortcut = !self.desktop_shortcut;
                false
            }
            ActionId::ToggleStartMenuShortcut => {
                self.start_menu_shortcut = !self.start_menu_shortcut;
                false
            }
            ActionId::ToggleStartOnBoot => {
                self.start_on_boot = !self.start_on_boot;
                false
            }
            ActionId::ToggleLaunchOnFinish => {
                self.launch_on_finish = !self.launch_on_finish;
                false
            }
            ActionId::ToggleRemoveUserData => {
                self.remove_user_data = !self.remove_user_data;
                false
            }
            ActionId::StartInstall => self.begin_install(hwnd, false),
            ActionId::CloseAndRetryInstall => self.begin_install(hwnd, true),
            ActionId::FinishInstall => {
                if self.launch_on_finish
                    && !matches!(self.mode, UiLaunchMode::Install { preview_only: true, .. })
                {
                    let _ = ops::launch_decibell(&self.install_dir);
                }
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                false
            }
            ActionId::StartUninstall => self.begin_uninstall(hwnd, false),
            ActionId::CloseAndRetryUninstall => self.begin_uninstall(hwnd, true),
            ActionId::FinishUninstall => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                false
            }
        }
    }

    fn begin_install(&mut self, hwnd: HWND, kill_running: bool) -> bool {
        let UiLaunchMode::Install {
            self_exe,
            trailer,
            preview_only,
            ..
        } = self.mode.clone()
        else {
            return false;
        };

        if !preview_only {
            if kill_running {
                let _ = ops::close_running_decibell(&self.install_dir);
            }
            if ops::is_decibell_running(&self.install_dir) {
                self.screen = Screen::InstallRunning;
                return true;
            }
        }

        self.customize_open = false;
        self.screen = Screen::InstallProgress;
        self.progress = 0.04;
        self.progress_detail = "Preparing installation…".into();
        let worker = self.worker.clone();
        if let Ok(mut w) = worker.lock() {
            w.progress = 0.04;
            w.detail = self.progress_detail.clone();
            w.result = None;
        }

        let opts = InstallOptions {
            install_dir: self.install_dir.clone(),
            desktop_shortcut: self.desktop_shortcut,
            start_menu_shortcut: self.start_menu_shortcut,
            start_on_boot: self.start_on_boot,
            is_update: false,
            apply_startup_pref: true,
        };
        let hwnd_raw = hwnd.0 as isize;
        std::thread::spawn(move || {
            let res = if preview_only {
                simulate_progress(hwnd_raw, &worker, true)
            } else {
                ops::perform_install(&self_exe, &trailer, &opts, |upd| {
                    post_progress(hwnd_raw, &worker, upd);
                })
                .map_err(|e| format!("{e:#}"))
            };
            if let Ok(mut w) = worker.lock() {
                w.result = Some(res);
            }
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_raw as *mut _)),
                    WM_APP_DONE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
        true
    }

    fn begin_uninstall(&mut self, hwnd: HWND, kill_running: bool) -> bool {
        let UiLaunchMode::Uninstall {
            install_dir,
            preview_only,
            ..
        } = self.mode.clone()
        else {
            return false;
        };

        if !preview_only {
            if kill_running {
                let _ = ops::close_running_decibell(&install_dir);
            }
            if ops::is_decibell_running(&install_dir) {
                self.screen = Screen::UninstallRunning;
                return true;
            }
        }

        self.screen = Screen::UninstallProgress;
        self.progress = 0.08;
        self.progress_detail = "Preparing uninstall…".into();
        let worker = self.worker.clone();
        if let Ok(mut w) = worker.lock() {
            w.progress = 0.08;
            w.detail = self.progress_detail.clone();
            w.result = None;
        }
        let remove_user_data = self.remove_user_data;
        let hwnd_raw = hwnd.0 as isize;
        std::thread::spawn(move || {
            let res = if preview_only {
                simulate_progress(hwnd_raw, &worker, false)
            } else {
                ops::perform_uninstall(&install_dir, remove_user_data, |upd| {
                    post_progress(hwnd_raw, &worker, upd);
                })
                .map_err(|e| format!("{e:#}"))
            };
            if let Ok(mut w) = worker.lock() {
                w.result = Some(res);
            }
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_raw as *mut _)),
                    WM_APP_DONE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
        true
    }
}

fn post_progress(hwnd_raw: isize, worker: &Arc<Mutex<WorkerShared>>, upd: ProgressUpdate) {
    if let Ok(mut w) = worker.lock() {
        w.progress = upd.fraction;
        w.detail = upd.detail;
    }
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_raw as *mut _)),
            WM_APP_PROGRESS,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

fn simulate_progress(
    hwnd_raw: isize,
    worker: &Arc<Mutex<WorkerShared>>,
    is_install: bool,
) -> std::result::Result<(), String> {
    let steps: &[(f32, &str)] = if is_install {
        &[
            (0.18, "Extracting decibell.exe…"),
            (0.45, "Extracting avcodec-62.dll…"),
            (0.72, "Extracting SvtAv1Enc.dll & dav1d.dll…"),
            (0.88, "Registering decibell:// protocol…"),
            (0.96, "Creating shortcuts…"),
            (1.00, "Installation complete."),
        ]
    } else {
        &[
            (0.25, "Removing shortcuts…"),
            (0.55, "Cleaning up registry entries…"),
            (0.80, "Removing application files…"),
            (0.95, "Removing local settings & cache…"),
            (1.00, "Uninstall complete."),
        ]
    };
    for &(frac, msg) in steps {
        post_progress(
            hwnd_raw,
            worker,
            ProgressUpdate {
                fraction: frac,
                detail: msg.into(),
            },
        );
        std::thread::sleep(std::time::Duration::from_millis(260));
    }
    Ok(())
}

fn resize_and_center(hwnd: HWND, center: bool) {
    let (w_px, h_px) = STATE.with(|s| {
        let borrow = s.borrow();
        let Some(st) = borrow.as_ref() else {
            return (460, 286);
        };
        let (w_dip, h_dip) = st.desired_size_dip();
        let scale = st.dpi / 96.0;
        ((w_dip * scale).round() as i32, (h_dip * scale).round() as i32)
    });

    unsafe {
        if center {
            let mut wa = RECT::default();
            let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut wa as *mut _ as *mut _), Default::default());
            let x = wa.left + ((wa.right - wa.left) - w_px) / 2;
            let y = wa.top + ((wa.bottom - wa.top) - h_px) / 2;
            let _ = SetWindowPos(hwnd, None, x, y, w_px, h_px, SWP_NOZORDER | SWP_NOACTIVATE);
        } else {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                w_px,
                h_px,
                windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_SIZE => {
            let width = (lparam.0 & 0xFFFF) as u32;
            let height = ((lparam.0 >> 16) & 0xFFFF) as u32;
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut()
                    && let Some(rt) = &st.rt
                {
                    let _ = unsafe { rt.Resize(&D2D_SIZE_U { width, height }) };
                }
            });
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as f32;
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.dpi = new_dpi.max(96.0);
                    if let Some(rt) = &st.rt {
                        unsafe { rt.SetDpi(st.dpi, st.dpi) };
                    }
                }
            });
            resize_and_center(hwnd, false);
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return LRESULT(0);
        }
        WM_NCHITTEST => {
            let pt_screen = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            let mut pt = pt_screen;
            unsafe {
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            }
            let is_caption = STATE.with(|s| {
                let borrow = s.borrow();
                let Some(st) = borrow.as_ref() else {
                    return false;
                };
                let scale = st.dpi / 96.0;
                let x_dip = pt.x as f32 / scale;
                let y_dip = pt.y as f32 / scale;
                let (w, _) = st.desired_size_dip();
                y_dip >= 0.0 && y_dip < TITLEBAR_H && x_dip < (w - WIN_BTN_W * 2.0)
            });
            return LRESULT(if is_caption { HTCAPTION } else { HTCLIENT } as isize);
        }
        WM_SETCURSOR => {
            let hit = (lparam.0 & 0xFFFF) as u32;
            if hit == HTCLIENT {
                let is_hand = STATE.with(|s| s.borrow().as_ref().is_some_and(|st| st.hovered.is_some()));
                unsafe {
                    if let Ok(cur) = LoadCursorW(None, if is_hand { IDC_HAND } else { IDC_ARROW }) {
                        SetCursor(Some(cur));
                    }
                }
                return LRESULT(1);
            }
        }
        WM_MOUSEMOVE => {
            let x_px = (lparam.0 & 0xFFFF) as i16 as f32;
            let y_px = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let changed = STATE.with(|s| {
                let mut borrow = s.borrow_mut();
                let Some(st) = borrow.as_mut() else {
                    return false;
                };
                if !st.tracking_mouse {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = unsafe { TrackMouseEvent(&mut tme) };
                    st.tracking_mouse = true;
                }
                let scale = st.dpi / 96.0;
                let next = st.hit_test(x_px / scale, y_px / scale);
                let diff = st.hovered != next;
                st.hovered = next;
                diff
            });
            if changed {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            let changed = STATE.with(|s| {
                let mut borrow = s.borrow_mut();
                let Some(st) = borrow.as_mut() else {
                    return false;
                };
                st.tracking_mouse = false;
                let diff = st.hovered.is_some();
                st.hovered = None;
                diff
            });
            if changed {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let x_px = (lparam.0 & 0xFFFF) as i16 as f32;
            let y_px = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    let scale = st.dpi / 96.0;
                    st.pressed = st.hit_test(x_px / scale, y_px / scale);
                    if st.pressed.is_some() {
                        unsafe {
                            SetCapture(hwnd);
                        }
                    }
                }
            });
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let x_px = (lparam.0 & 0xFFFF) as i16 as f32;
            let y_px = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            unsafe {
                let _ = ReleaseCapture();
            }
            let need_resize = STATE.with(|s| {
                let mut borrow = s.borrow_mut();
                let Some(st) = borrow.as_mut() else {
                    return false;
                };
                let scale = st.dpi / 96.0;
                let over = st.hit_test(x_px / scale, y_px / scale);
                let pressed = st.pressed.take();
                st.hovered = over;
                if let Some(id) = pressed
                    && over == Some(id)
                {
                    return st.handle_action(hwnd, id);
                }
                false
            });
            if need_resize {
                resize_and_center(hwnd, false);
            }
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            let need_resize = STATE.with(|s| {
                let mut borrow = s.borrow_mut();
                let Some(st) = borrow.as_mut() else {
                    return false;
                };
                if vk == VK_ESCAPE.0 && !st.is_busy() {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    return false;
                }
                if vk == VK_RETURN.0 {
                    let primary = match st.screen {
                        Screen::InstallWelcome => Some(ActionId::StartInstall),
                        Screen::InstallRunning => Some(ActionId::CloseAndRetryInstall),
                        Screen::InstallDone => Some(ActionId::FinishInstall),
                        Screen::UninstallConfirm => Some(ActionId::StartUninstall),
                        Screen::UninstallRunning => Some(ActionId::CloseAndRetryUninstall),
                        Screen::UninstallDone => Some(ActionId::FinishUninstall),
                        Screen::Error(_) => Some(ActionId::Close),
                        _ => None,
                    };
                    if let Some(id) = primary {
                        return st.handle_action(hwnd, id);
                    }
                }
                false
            });
            if need_resize {
                resize_and_center(hwnd, false);
            }
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return LRESULT(0);
        }
        WM_APP_PROGRESS => {
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut()
                    && let Ok(w) = st.worker.lock()
                {
                    st.progress = w.progress;
                    st.progress_detail = w.detail.clone();
                }
            });
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return LRESULT(0);
        }
        WM_APP_DONE => {
            let need_resize = STATE.with(|s| {
                let mut borrow = s.borrow_mut();
                let Some(st) = borrow.as_mut() else {
                    return false;
                };
                let outcome = st.worker.lock().ok().and_then(|mut w| w.result.take());
                match outcome {
                    Some(Ok(())) => {
                        st.screen = if st.is_installer() {
                            Screen::InstallDone
                        } else {
                            Screen::UninstallDone
                        };
                    }
                    Some(Err(msg)) => {
                        st.screen = Screen::Error(msg);
                    }
                    None => {}
                }
                true
            });
            if need_resize {
                resize_and_center(hwnd, false);
            }
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                let _ = BeginPaint(hwnd, &mut ps);
            }
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.paint(hwnd);
                }
            });
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            unsafe {
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

// ── Direct2D drawing primitives ──────────────────────────────────────────────

fn d2d_color(c: Color) -> D2D1_COLOR_F {
    let v = c.0;
    D2D1_COLOR_F {
        r: ((v >> 24) & 0xFF) as f32 / 255.0,
        g: ((v >> 16) & 0xFF) as f32 / 255.0,
        b: ((v >> 8) & 0xFF) as f32 / 255.0,
        a: (v & 0xFF) as f32 / 255.0,
    }
}

fn brush(rt: &ID2D1HwndRenderTarget, c: Color) -> Option<ID2D1SolidColorBrush> {
    unsafe { rt.CreateSolidColorBrush(&d2d_color(c), None).ok() }
}

fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    }
}

fn fill_rect(rt: &ID2D1HwndRenderTarget, r: D2D_RECT_F, c: Color) {
    if let Some(b) = brush(rt, c) {
        unsafe { rt.FillRectangle(&r, &b) };
    }
}

fn fill_rounded(rt: &ID2D1HwndRenderTarget, r: D2D_RECT_F, radius: f32, c: Color) {
    if let Some(b) = brush(rt, c) {
        let rr = D2D1_ROUNDED_RECT {
            rect: r,
            radiusX: radius,
            radiusY: radius,
        };
        unsafe { rt.FillRoundedRectangle(&rr, &b) };
    }
}

fn stroke_rounded(rt: &ID2D1HwndRenderTarget, r: D2D_RECT_F, radius: f32, width: f32, c: Color) {
    if let Some(b) = brush(rt, c) {
        let inset = width * 0.5;
        let rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: r.left + inset,
                top: r.top + inset,
                right: r.right - inset,
                bottom: r.bottom - inset,
            },
            radiusX: radius,
            radiusY: radius,
        };
        unsafe { rt.DrawRoundedRectangle(&rr, &b, width, None) };
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_line(
    rt: &ID2D1HwndRenderTarget,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    width: f32,
    c: Color,
    style: &ID2D1StrokeStyle,
) {
    if let Some(b) = brush(rt, c) {
        unsafe {
            rt.DrawLine(
                Vector2 { X: x0, Y: y0 },
                Vector2 { X: x1, Y: y1 },
                &b,
                width,
                Some(style),
            );
        }
    }
}

fn draw_text(
    rt: &ID2D1HwndRenderTarget,
    text: &str,
    fmt: &IDWriteTextFormat,
    r: D2D_RECT_F,
    c: Color,
) {
    let Some(b) = brush(rt, c) else {
        return;
    };
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        rt.DrawText(
            &wide,
            fmt,
            &r,
            &b,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

/// Draws the Decibell squircle icon (19 graduated spectrum bars) as crisp DPI-independent vectors.
fn draw_decibell_icon(rt: &ID2D1HwndRenderTarget, x: f32, y: f32, size: f32) {
    let s = size / 100.0;
    let bg_r = rect(x + 2.0 * s, y + 2.0 * s, x + 98.0 * s, y + 98.0 * s);
    fill_rounded(rt, bg_r, 22.0 * s, Color(0x1115_1DFF));
    stroke_rounded(rt, bg_r, 22.0 * s, (2.0 * s).max(1.0), PURE_BLACK.color_border);

    const HEIGHTS: [f32; 19] = [
        10.0, 16.0, 25.0, 36.0, 49.0, 62.0, 74.0, 84.0, 92.0, 96.0, 92.0, 84.0, 74.0, 62.0, 49.0,
        36.0, 25.0, 16.0, 10.0,
    ];
    for (i, &h) in HEIGHTS.iter().enumerate() {
        let dist = ((i as f32) - 9.0).abs() / 9.0;
        let alpha = ((1.0 - dist * 0.72).clamp(0.0, 1.0) * 255.0).round() as u32;
        let rgb = if dist < 0.15 {
            0x59A6_FF00
        } else if dist < 0.45 {
            0x357D_E000
        } else {
            0x2359_AD00
        };
        let bx = x + (14.0 + i as f32 * 3.85) * s;
        let bh = (h / 100.0) * 66.0 * s;
        let by = y + 84.0 * s - bh;
        let bw = (2.3 * s).max(1.2);
        fill_rounded(rt, rect(bx, by, bx + bw, by + bh), bw * 0.5, Color(rgb | alpha));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_bundle_loads_bundled_fonts_and_resolves_families() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .expect("DWriteCreateFactory");
            let bundle = FontBundle::new(&dwrite).expect("FontBundle::new must not fail or panic");
            if let Some(coll) = bundle._collection.as_ref() {
                let mut idx = 0u32;
                let mut exists = windows::core::BOOL(0);
                coll.FindFamilyName(&HSTRING::from("Decibell Plex"), &mut idx, &mut exists)
                    .expect("FindFamilyName(Decibell Plex)");
                assert!(exists.as_bool(), "bundled font 'Decibell Plex' missing from collection");

                let mut exists_mono = windows::core::BOOL(0);
                coll.FindFamilyName(&HSTRING::from("Decibell Mono"), &mut idx, &mut exists_mono)
                    .expect("FindFamilyName(Decibell Mono)");
                assert!(exists_mono.as_bool(), "bundled font 'Decibell Mono' missing from collection");
            }
        }
    }
}
