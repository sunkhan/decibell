//! The Windows calls of the platform services, against `windows` 0.62 (the bindings GPUI's own
//! Windows platform uses). Written to compile and checked against the bindings' source; nothing here
//! has run (`HANDOFF.md`, "Windows batch"; the owner's checks in `docs/windows-owner-checks.md`).

use std::cell::RefCell;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use futures::channel::mpsc::UnboundedSender;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_CLASS_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_NO_DATA, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT,
    RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromRect, MonitorFromWindow,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, FlushFileBuffers,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::Shell::{
    ITaskbarList3, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED, TaskbarList,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, FLASHW_TIMERNOFG, FLASHW_TRAY, FLASHWINFO, FlashWindowEx, GetCursorPos,
    GetMessageW, GetSystemMetrics, GetWindowPlacement, GetWindowRect, HICON, HWND_MESSAGE, IDI_APPLICATION, IMAGE_ICON,
    IsIconic, IsWindowVisible, IsZoomed, LR_DEFAULTCOLOR, LR_SHARED, LoadIconW, LoadImageW, MF_SEPARATOR, MF_STRING,
    MSG, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON, SW_HIDE,
    SW_RESTORE, SW_SHOW, SW_SHOWMAXIMIZED, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW,
    SetForegroundWindow, SetMenuDefaultItem, SetWindowPlacement, SetWindowPos, ShowWindowAsync, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WINDOWPLACEMENT,
    WM_APP, WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_WTSSESSION_CHANGE, WNDCLASSW,
    WS_OVERLAPPED, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};
use windows::core::{HSTRING, PCWSTR, w};

/// The window's HWND (GPUI's window implements `HasWindowHandle` with a `Win32` handle).
pub fn hwnd(window: &gpui::Window) -> Option<HWND> {
    // The trait's method by name: `Window::window_handle` is GPUI's own (an `AnyWindowHandle`).
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as *mut core::ffi::c_void)),
        _ => None,
    }
}

/// A second start lets the running instance take the foreground (Windows lets only a process that
/// may set the foreground window itself hand that right on: the one the user just started).
pub fn allow_foreground(pid: u32) {
    // SAFETY: a plain call with a process id; no pointers.
    if let Err(e) = unsafe { AllowSetForegroundWindow(pid) } {
        log::debug!("[instance] AllowSetForegroundWindow({pid}): {e}");
    }
}

/// `BrowserWindow.flashFrame(true)`: the taskbar button flashes until the window comes to the
/// foreground (`FLASHW_TRAY | FLASHW_TIMERNOFG`). GPUI's own `request_attention` flashes once.
pub fn flash(window: &gpui::Window) {
    let Some(hwnd) = hwnd(window) else { return };
    let info = FLASHWINFO {
        cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
        hwnd,
        dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
        uCount: 0,
        dwTimeout: 0,
    };
    // SAFETY: `info` is a fully initialised FLASHWINFO that outlives the call; `hwnd` is this
    // process's live window. The return value is the previous state, not an error.
    let _ = unsafe { FlashWindowEx(&info) };
}

/// The taskbar button's progress (`setProgressBar`): `ITaskbarList3` on a lazy, dedicated STA
/// background thread so out-of-process COM RPC to Explorer never pumps `WM_PAINT` back into
/// GPUI's UI thread while `App` is mutably borrowed.
#[derive(Default)]
pub struct TaskbarProgress {
    tx: Option<std::sync::mpsc::Sender<(isize, Option<(f64, bool)>)>>,
    failed: bool,
}

impl TaskbarProgress {
    /// `None` clears it; `Some((fraction, paused))` shows it.
    pub fn set(&mut self, window: &gpui::Window, value: Option<(f64, bool)>) {
        let Some(hwnd) = hwnd(window) else { return };
        let raw_hwnd = hwnd.0 as isize;
        if self.tx.is_none() && !self.failed {
            let (tx, rx) = std::sync::mpsc::channel::<(isize, Option<(f64, bool)>)>();
            match std::thread::Builder::new().name("decibell-taskbar".into()).spawn(move || {
                run_taskbar_worker(rx);
            }) {
                Ok(_) => self.tx = Some(tx),
                Err(e) => {
                    log::warn!("[progress] couldn't start taskbar worker thread: {e}");
                    self.failed = true;
                    return;
                }
            }
        }
        if let Some(tx) = &self.tx
            && tx.send((raw_hwnd, value)).is_err()
        {
            self.tx = None;
            self.failed = true;
        }
    }
}

fn run_taskbar_worker(rx: std::sync::mpsc::Receiver<(isize, Option<(f64, bool)>)>) {
    // SAFETY: initialise STA COM for this dedicated worker thread (required by `ITaskbarList3`).
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let mut list: Option<ITaskbarList3> = None;
    let mut init_failed = false;

    while let Ok(mut cmd) = rx.recv() {
        // Coalesce any queued updates so we only ever send the latest progress state to Explorer.
        while let Ok(newer) = rx.try_recv() {
            cmd = newer;
        }
        if list.is_none() && !init_failed {
            // SAFETY: COM is initialised on this thread; CLSID is the shell's TaskbarList.
            let created: windows::core::Result<ITaskbarList3> =
                unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER) };
            match created {
                // SAFETY: fresh interface pointer, initialised once before use as documented.
                Ok(created_list) => match unsafe { created_list.HrInit() } {
                    Ok(()) => list = Some(created_list),
                    Err(e) => {
                        log::warn!("[progress] ITaskbarList3::HrInit: {e}");
                        init_failed = true;
                    }
                },
                Err(e) => {
                    log::warn!("[progress] no ITaskbarList3: {e}");
                    init_failed = true;
                }
            }
        }
        let Some(ref taskbar) = list else { continue };
        let hwnd = HWND(cmd.0 as *mut core::ffi::c_void);
        let result = match cmd.1 {
            // SAFETY: live initialised interface and this process's top-level window handle.
            None => unsafe { taskbar.SetProgressState(hwnd, TBPF_NOPROGRESS) },
            Some((fraction, paused)) => {
                // SAFETY: as above.
                let state = unsafe { taskbar.SetProgressState(hwnd, if paused { TBPF_PAUSED } else { TBPF_NORMAL }) };
                let done = (fraction.clamp(0.0, 1.0) * 1000.0).round() as u64;
                // SAFETY: as above.
                state.and_then(|()| unsafe { taskbar.SetProgressValue(hwnd, done, 1000) })
            }
        };
        if let Err(e) = result {
            log::warn!("[progress] taskbar: {e}");
        }
    }

    // Release the COM pointer before tearing down this thread's COM apartment.
    drop(list);
    if com_ok {
        // SAFETY: paired with the successful `CoInitializeEx` above on this thread.
        unsafe { CoUninitialize() };
    }
}

/// How long the session has had no keyboard or mouse input (`GetLastInputInfo`, in the same
/// 32-bit millisecond clock as `GetTickCount`; the subtraction wraps as that clock does every
/// 49.7 days). `None` if Windows doesn't answer.
pub fn idle_for() -> Option<std::time::Duration> {
    let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: `info` is a valid LASTINPUTINFO with `cbSize` set, alive for the call.
    if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        return None;
    }
    // SAFETY: no arguments.
    let now = unsafe { GetTickCount() };
    Some(std::time::Duration::from_millis(u64::from(now.wrapping_sub(info.dwTime))))
}

// ── The instance pipe ──────────────────────────────────────────────────────────────────────────

/// A pipe handle. HANDLE is a raw pointer, so not `Send`; a pipe handle may be used from any
/// thread, and each of these is used by one thread at a time (the listener, or the second start).
struct OwnedPipe(HANDLE);

// SAFETY: kernel handles are process-wide; this one is only used by the thread that owns it.
unsafe impl Send for OwnedPipe {}

impl Drop for OwnedPipe {
    fn drop(&mut self) {
        // SAFETY: the handle is open and owned by this value; it is closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The first instance's end: one pipe instance (`FILE_FLAG_FIRST_PIPE_INSTANCE`: creating it fails
/// if another process already serves the name), reused for every second start.
pub struct Pipe {
    handle: OwnedPipe,
}

impl Pipe {
    pub fn create(name: &str) -> windows::core::Result<Pipe> {
        let name = HSTRING::from(name);
        // SAFETY: `name` is a NUL-terminated wide string alive for the call; no security
        // attributes (the default DACL: the creator and administrators may write).
        let handle = unsafe {
            CreateNamedPipeW(
                &name,
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                4096,
                64 * 1024,
                0,
                None,
            )
        };
        if handle.is_invalid() {
            return Err(windows::core::Error::from_thread());
        }
        Ok(Pipe { handle: OwnedPipe(handle) })
    }

    /// Blocks until a second start connects (the listener thread, so nothing wakes at rest).
    pub fn accept(&self) -> windows::core::Result<()> {
        loop {
            // SAFETY: a live pipe handle in blocking mode; no OVERLAPPED.
            match unsafe { ConnectNamedPipe(self.handle.0, None) } {
                Ok(()) => return Ok(()),
                // A client connected between creating (or disconnecting) and this call.
                Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => return Ok(()),
                // A client connected and already left: free the instance, wait for the next.
                Err(e) if e.code() == ERROR_NO_DATA.to_hresult() => self.disconnect(),
                Err(e) => return Err(e),
            }
        }
    }

    pub fn stream(&self) -> PipeStream<'_> {
        PipeStream(&self.handle.0)
    }

    /// Ends this connection (after the answer reached the client) so the next can come.
    pub fn disconnect(&self) {
        // SAFETY: a live pipe handle; flushing waits until the client has read what was written.
        unsafe {
            let _ = FlushFileBuffers(self.handle.0);
            let _ = DisconnectNamedPipe(self.handle.0);
        }
    }
}

/// The second start's end.
pub struct PipeClient {
    handle: OwnedPipe,
}

impl PipeClient {
    /// Opens the running instance's pipe; `Err` when nobody serves it yet (the caller retries).
    pub fn open(name: &str) -> anyhow::Result<PipeClient> {
        let name = HSTRING::from(name);
        for _ in 0..3 {
            // SAFETY: `name` is a NUL-terminated wide string alive for the call; no security
            // attributes or template.
            let opened = unsafe {
                CreateFileW(
                    &name,
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
            };
            match opened {
                Ok(handle) => return Ok(PipeClient { handle: OwnedPipe(handle) }),
                // Another second start is being served: wait for the pipe (up to 2 s), then retry.
                Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                    // SAFETY: as above; the return value only says whether it waited successfully.
                    let _ = unsafe { WaitNamedPipeW(&name, 2000) };
                }
                Err(e) => return Err(anyhow::anyhow!("opening {name}: {e}")),
            }
        }
        anyhow::bail!("the instance pipe stayed busy")
    }

    /// The running instance's process id (to let it take the foreground).
    pub fn server_process_id(&self) -> Option<u32> {
        let mut pid = 0u32;
        // SAFETY: a live client handle of a named pipe; `pid` is a valid u32 to write.
        unsafe { GetNamedPipeServerProcessId(self.handle.0, &mut pid) }.ok()?;
        (pid != 0).then_some(pid)
    }

    pub fn stream(&self) -> PipeStream<'_> {
        PipeStream(&self.handle.0)
    }
}

/// Blocking reads and writes on a pipe handle (`ReadFile` / `WriteFile`, no OVERLAPPED).
pub struct PipeStream<'a>(&'a HANDLE);

fn io_error(e: windows::core::Error) -> std::io::Error {
    if e.code() == ERROR_BROKEN_PIPE.to_hresult() {
        return std::io::Error::new(std::io::ErrorKind::UnexpectedEof, e);
    }
    std::io::Error::other(e)
}

impl Read for PipeStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut read = 0u32;
        // ReadFile takes at most u32::MAX bytes.
        let len = buf.len().min(u32::MAX as usize);
        // SAFETY: a live pipe handle opened for reading; `buf[..len]` and `read` are valid for
        // writes for the call's duration.
        match unsafe { ReadFile(*self.0, Some(&mut buf[..len]), Some(&mut read), None) } {
            Ok(()) => Ok(read as usize),
            Err(e) if e.code() == ERROR_BROKEN_PIPE.to_hresult() => Ok(0),
            Err(e) => Err(io_error(e)),
        }
    }
}

impl Write for PipeStream<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut written = 0u32;
        let len = buf.len().min(u32::MAX as usize);
        // SAFETY: a live pipe handle opened for writing; `buf[..len]` and `written` are valid for
        // the call's duration.
        unsafe { WriteFile(*self.0, Some(&buf[..len]), Some(&mut written), None) }.map_err(io_error)?;
        Ok(written as usize)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ── Screen lock ────────────────────────────────────────────────────────────────────────────────

thread_local! {
    /// Where the session window's procedure sends lock (`true`) / unlock (`false`); set by the
    /// watcher thread before its window exists, read only on that thread.
    static SESSION_EVENTS: RefCell<Option<UnboundedSender<bool>>> = const { RefCell::new(None) };
}

unsafe extern "system" fn session_window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_WTSSESSION_CHANGE {
        let locked = match wparam.0 as u32 {
            WTS_SESSION_LOCK => Some(true),
            WTS_SESSION_UNLOCK => Some(false),
            _ => None,
        };
        if let Some(locked) = locked {
            SESSION_EVENTS.with(|events| {
                if let Some(tx) = events.borrow().as_ref() {
                    tx.unbounded_send(locked).ok();
                }
            });
        }
        return LRESULT(0);
    }
    // SAFETY: the arguments are exactly those Windows passed to this window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Screen lock / unlock as `WM_WTSSESSION_CHANGE`, received by a message-only window on a thread of
/// its own (`decibell-session`) that sleeps in `GetMessageW` until the session changes.
pub fn watch_session_lock(tx: UnboundedSender<bool>) {
    let spawned = std::thread::Builder::new().name("decibell-session".into()).spawn(move || {
        SESSION_EVENTS.with(|events| *events.borrow_mut() = Some(tx));
        if let Err(e) = run_session_window() {
            log::warn!("[session] no screen-lock notifications: {e}");
        }
    });
    if let Err(e) = spawned {
        log::warn!("[session] couldn't start the session watcher: {e}");
    }
}

fn run_session_window() -> windows::core::Result<()> {
    // SAFETY: `None` asks for this executable's module; the handle is not freed by us.
    let module = unsafe { GetModuleHandleW(None)? };
    let instance: HINSTANCE = module.into();
    let class: PCWSTR = w!("DecibellSessionWatcher");
    let class_info = WNDCLASSW { lpfnWndProc: Some(session_window_proc), hInstance: instance, lpszClassName: class, ..Default::default() };
    // SAFETY: `class_info` is fully initialised and outlives the call; the class name is static.
    if unsafe { RegisterClassW(&class_info) } == 0 {
        return Err(windows::core::Error::from_thread());
    }
    // SAFETY: a message-only window (parent HWND_MESSAGE) of the class registered just above, on
    // this thread, with no creation parameter.
    let window = unsafe {
        CreateWindowExW(WINDOW_EX_STYLE(0), class, PCWSTR::null(), WINDOW_STYLE(0), 0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(instance), None)?
    };
    // SAFETY: `window` is the live window just created on this thread.
    unsafe { WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION)? };
    let mut message = MSG::default();
    // SAFETY: `message` is a valid MSG for every call; the loop ends on WM_QUIT (0) or an error
    // (-1). The window lives as long as the process.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        // SAFETY: `message` was just filled by GetMessageW.
        unsafe {
            let _ = TranslateMessage(&message);
            let _ = DispatchMessageW(&message);
        }
    }
    Ok(())
}

// ── Window visibility (minimize to / restore from tray) ────────────────────────────────────────

/// Hides the window from the screen, taskbar and Alt-Tab without destroying it.
pub fn hide_window(window: &gpui::Window) -> bool {
    let Some(hwnd) = hwnd(window) else { return false };
    // SAFETY: `hwnd` is this process's live top-level window; `ShowWindowAsync` avoids
    // synchronously re-entering `WndProc` while GPUI holds a mutable `App` borrow.
    let _ = unsafe { ShowWindowAsync(hwnd, SW_HIDE) };
    true
}

/// Shows the window if hidden and un-minimises it if iconic, preserving maximised state.
pub fn show_window(window: &gpui::Window) {
    let Some(hwnd) = hwnd(window) else { return };
    // SAFETY: `hwnd` is this process's live top-level window; `ShowWindowAsync` posts the
    // visibility change asynchronously so `WM_SHOWWINDOW` / `WM_PAINT` run after `App` unlocks.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_SHOW);
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
    }
}

// ── Window placement (exact multi-monitor / mixed-DPI / Aero-snap persistence) ─────────────────

/// True while the window is minimised to the taskbar or hidden (e.g. in the system tray).
/// Used so transient minimised/hidden events never overwrite the saved visible window bounds.
pub fn window_is_minimized_or_hidden(window: &gpui::Window) -> bool {
    let Some(hwnd) = hwnd(window) else { return false };
    // SAFETY: `hwnd` is this process's live top-level window.
    unsafe { IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() }
}

/// Captures the window's exact physical Win32 placement (`rcNormalPosition` + `GetWindowRect`)
/// and maximised state (`IsZoomed`). Returns `None` while minimised or hidden.
pub fn capture_window_placement(window: &gpui::Window) -> Option<(crate::window_state::WinPlacement, bool)> {
    let hwnd = hwnd(window)?;
    // SAFETY: `hwnd` is this process's live top-level window.
    unsafe {
        if IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        GetWindowPlacement(hwnd, &mut wp).ok()?;
        let mut wr = RECT::default();
        GetWindowRect(hwnd, &mut wr).ok()?;
        let maximized = IsZoomed(hwnd).as_bool();
        let mut nr = wp.rcNormalPosition;

        // If the window is maximised on a monitor other than where `rcNormalPosition` currently
        // sits (e.g. snapped onto a second monitor), rebase `normal_rect` onto the active monitor's
        // workspace so `SetWindowPlacement(SW_SHOWMAXIMIZED)` reopens maximised on this monitor
        // and un-maximising restores cleanly onto it.
        if maximized {
            let active_mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if !active_mon.is_invalid() {
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(active_mon, &mut info).as_bool() {
                    let dx = info.rcWork.left - info.rcMonitor.left;
                    let dy = info.rcWork.top - info.rcMonitor.top;
                    let screen_nr = RECT {
                        left: nr.left + dx,
                        top: nr.top + dy,
                        right: nr.right + dx,
                        bottom: nr.bottom + dy,
                    };
                    let normal_mon = MonitorFromRect(&screen_nr, MONITOR_DEFAULTTONULL);
                    if normal_mon != active_mon {
                        let work_w = (info.rcWork.right - info.rcWork.left).max(1);
                        let work_h = (info.rcWork.bottom - info.rcWork.top).max(1);
                        let w = (nr.right - nr.left).clamp(1, work_w);
                        let h = (nr.bottom - nr.top).clamp(1, work_h);
                        let left = info.rcMonitor.left + (work_w - w) / 2;
                        let top = info.rcMonitor.top + (work_h - h) / 2;
                        nr = RECT { left, top, right: left + w, bottom: top + h };
                    }
                }
            }
        }

        Some((
            crate::window_state::WinPlacement {
                normal_rect: [nr.left, nr.top, nr.right, nr.bottom],
                window_rect: [wr.left, wr.top, wr.right, wr.bottom],
            },
            maximized,
        ))
    }
}

/// True when the saved physical placement intersects a currently connected monitor.
pub fn placement_is_on_screen(wp: &crate::window_state::WinPlacement, maximized: bool) -> bool {
    let raw = if maximized { wp.normal_rect } else { wp.window_rect };
    if raw[2] <= raw[0] || raw[3] <= raw[1] {
        return false;
    }
    let rect = RECT { left: raw[0], top: raw[1], right: raw[2], bottom: raw[3] };
    // SAFETY: `rect` is a valid stack `RECT`.
    let mon = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) };
    !mon.is_invalid()
}

/// Applies the saved physical Win32 placement to `window`, restoring the exact monitor, position,
/// size, Aero-snap rect, and maximised state across mixed-DPI multi-monitor setups.
pub fn restore_window_placement(
    window: &gpui::Window,
    wp: &crate::window_state::WinPlacement,
    maximized: bool,
) -> bool {
    if !placement_is_on_screen(wp, maximized) {
        return false;
    }
    let Some(hwnd) = hwnd(window) else { return false };
    let nr = wp.normal_rect;
    let wr = wp.window_rect;
    let mut placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        showCmd: if maximized { SW_SHOWMAXIMIZED.0 as u32 } else { SW_SHOWNORMAL.0 as u32 },
        rcNormalPosition: RECT { left: nr[0], top: nr[1], right: nr[2], bottom: nr[3] },
        ..Default::default()
    };
    // SAFETY: `hwnd` is this process's live top-level window and `placement` is initialised.
    unsafe {
        if SetWindowPlacement(hwnd, &placement).is_err() {
            return false;
        }
        // Moving across monitors with different DPI on the first `SetWindowPlacement` can trigger
        // `WM_DPICHANGED`; applying the exact rect a second time once on the target monitor's DPI
        // locks in pixel-exact coordinates (and preserves Aero-snapped rects when not maximised).
        if maximized {
            placement.showCmd = SW_SHOWMAXIMIZED.0 as u32;
            let _ = SetWindowPlacement(hwnd, &placement);
        } else if wr[2] > wr[0] && wr[3] > wr[1] {
            let _ = SetWindowPos(
                hwnd,
                None,
                wr[0],
                wr[1],
                wr[2] - wr[0],
                wr[3] - wr[1],
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
    true
}

// ── System tray ────────────────────────────────────────────────────────────────────────────────

/// Events emitted by the Windows notification-area icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    Open,
    Quit,
}

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_TRAY_SYNC: u32 = WM_APP + 2;
const WM_TRAY_SHUTDOWN: u32 = WM_APP + 3;

const TRAY_ICON_ID: u32 = 1;
const MENU_CMD_OPEN: usize = 1;
const MENU_CMD_QUIT: usize = 2;

struct TrayThreadState {
    tx: UnboundedSender<TrayEvent>,
    wanted_visible: Arc<AtomicBool>,
    added: bool,
    icon: HICON,
    taskbar_created_msg: u32,
}

thread_local! {
    static TRAY_STATE: RefCell<Option<TrayThreadState>> = const { RefCell::new(None) };
}

fn tray_notify_data(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: icon,
        ..Default::default()
    };
    let tip: Vec<u16> = "Decibell".encode_utf16().collect();
    let len = tip.len().min(nid.szTip.len() - 1);
    nid.szTip[..len].copy_from_slice(&tip[..len]);
    nid.szTip[len] = 0;
    nid
}

fn load_tray_icon(instance: HINSTANCE) -> HICON {
    // Resource ID 1 is the app icon embedded by `decibell-app/build/winres.rs`.
    // `LR_SHARED` returns a shared system-managed handle (must not be passed to DestroyIcon).
    // SAFETY: integer resource id 1, valid module instance, standard system icon dimensions.
    let cx = unsafe { GetSystemMetrics(SM_CXSMICON) };
    let cy = unsafe { GetSystemMetrics(SM_CYSMICON) };
    if let Ok(handle) = unsafe {
        LoadImageW(Some(instance), PCWSTR(1 as *const u16), IMAGE_ICON, cx, cy, LR_DEFAULTCOLOR | LR_SHARED)
    } {
        return HICON(handle.0);
    }
    // SAFETY: standard fallback icon when running in a test binary without embedded resources.
    unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default()
}

fn sync_tray_icon(hwnd: HWND, state: &mut TrayThreadState) {
    let want = state.wanted_visible.load(Ordering::Acquire);
    if want && !state.added {
        let nid = tray_notify_data(hwnd, state.icon);
        // SAFETY: `nid` is fully initialised with `cbSize` set and `hwnd` is alive on this thread.
        if unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool() {
            state.added = true;
        }
    } else if !want && state.added {
        let nid = tray_notify_data(hwnd, state.icon);
        // SAFETY: as above.
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
        state.added = false;
    }
}

fn show_tray_context_menu(hwnd: HWND, tx: &UnboundedSender<TrayEvent>) {
    // SAFETY: Win32 popup menu lifecycle on the tray window's owning thread.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, MENU_CMD_OPEN, w!("Open Decibell"));
        let _ = SetMenuDefaultItem(menu, MENU_CMD_OPEN as u32, 0);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_CMD_QUIT, w!("Quit Decibell"));

        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            // KB135788: foreground the owner window before TrackPopupMenu and post WM_NULL after
            // so clicking anywhere outside the menu dismisses it immediately.
            let _ = SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                pt.x,
                pt.y,
                Some(0),
                hwnd,
                None,
            );
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            match cmd.0 as usize {
                MENU_CMD_OPEN => {
                    tx.unbounded_send(TrayEvent::Open).ok();
                }
                MENU_CMD_QUIT => {
                    tx.unbounded_send(TrayEvent::Quit).ok();
                }
                _ => {}
            }
        }
        let _ = DestroyMenu(menu);
    }
}

unsafe extern "system" fn tray_window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY_CALLBACK => {
            let event = (lparam.0 & 0xFFFF) as u32;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                    TRAY_STATE.with(|slot| {
                        if let Some(state) = slot.borrow().as_ref() {
                            state.tx.unbounded_send(TrayEvent::Open).ok();
                        }
                    });
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    let tx = TRAY_STATE.with(|slot| slot.borrow().as_ref().map(|s| s.tx.clone()));
                    if let Some(tx) = tx {
                        show_tray_context_menu(hwnd, &tx);
                    }
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_TRAY_SYNC => {
            TRAY_STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    sync_tray_icon(hwnd, state);
                }
            });
            return LRESULT(0);
        }
        WM_TRAY_SHUTDOWN => {
            TRAY_STATE.with(|slot| {
                if let Some(mut state) = slot.borrow_mut().take()
                    && state.added
                {
                    let nid = tray_notify_data(hwnd, state.icon);
                    // SAFETY: `hwnd` is still valid before DestroyWindow below.
                    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
                    state.added = false;
                }
            });
            // SAFETY: destroys this thread's own hidden tray window and exits its message loop.
            unsafe {
                let _ = DestroyWindow(hwnd);
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        _ => {
            let recreated = TRAY_STATE.with(|slot| {
                let mut borrow = slot.borrow_mut();
                if let Some(state) = borrow.as_mut()
                    && state.taskbar_created_msg != 0
                    && msg == state.taskbar_created_msg
                {
                    // Explorer restarted: mark as not added and re-register if wanted.
                    state.added = false;
                    sync_tray_icon(hwnd, state);
                    return true;
                }
                false
            });
            if recreated {
                return LRESULT(0);
            }
        }
    }
    // SAFETY: arguments are those Windows passed to this window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Handle to the background tray thread's hidden window.
#[derive(Clone)]
pub struct WinTray {
    hwnd: Arc<AtomicIsize>,
    wanted_visible: Arc<AtomicBool>,
}

impl WinTray {
    /// Starts the background tray message loop (hidden until [`Self::set_visible(true)`]).
    pub fn start(tx: UnboundedSender<TrayEvent>) -> Self {
        let hwnd = Arc::new(AtomicIsize::new(0));
        let wanted_visible = Arc::new(AtomicBool::new(false));
        let hwnd_slot = hwnd.clone();
        let wanted_slot = wanted_visible.clone();
        let spawned = std::thread::Builder::new().name("decibell-tray".into()).spawn(move || {
            if let Err(e) = run_tray_window(tx, hwnd_slot, wanted_slot) {
                log::warn!("[tray] Windows tray icon unavailable: {e}");
            }
        });
        if let Err(e) = spawned {
            log::warn!("[tray] couldn't start the tray thread: {e}");
        }
        Self { hwnd, wanted_visible }
    }

    pub fn set_visible(&self, visible: bool) {
        self.wanted_visible.store(visible, Ordering::Release);
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: `raw` is the live tray window handle; PostMessageW is thread-safe.
            let _ = unsafe { PostMessageW(Some(HWND(raw as *mut core::ffi::c_void)), WM_TRAY_SYNC, WPARAM(0), LPARAM(0)) };
        }
    }

    /// Synchronously deletes the tray icon and terminates the tray thread (prevents ghost icons).
    pub fn shutdown(&self) {
        self.wanted_visible.store(false, Ordering::Release);
        let raw = self.hwnd.swap(0, Ordering::AcqRel);
        if raw != 0 {
            // SAFETY: `SendMessageW` runs `NIM_DELETE` on the tray thread before returning.
            let _ = unsafe {
                SendMessageW(
                    HWND(raw as *mut core::ffi::c_void),
                    WM_TRAY_SHUTDOWN,
                    Some(WPARAM(0)),
                    Some(LPARAM(0)),
                )
            };
        }
    }
}

fn run_tray_window(
    tx: UnboundedSender<TrayEvent>,
    hwnd_slot: Arc<AtomicIsize>,
    wanted_visible: Arc<AtomicBool>,
) -> windows::core::Result<()> {
    // SAFETY: `None` asks for this executable's module; not freed by us.
    let module = unsafe { GetModuleHandleW(None)? };
    let instance: HINSTANCE = module.into();
    let class: PCWSTR = w!("DecibellTrayWindow");
    let class_info = WNDCLASSW {
        lpfnWndProc: Some(tray_window_proc),
        hInstance: instance,
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: `class_info` is fully initialised; tolerate already-registered class.
    if unsafe { RegisterClassW(&class_info) } == 0 {
        let err = windows::core::Error::from_thread();
        if err.code() != ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
            return Err(err);
        }
    }
    // Hidden top-level window (NOT HWND_MESSAGE) so we receive `TaskbarCreated` broadcasts if
    // explorer.exe restarts. Never shown via ShowWindow, so it has no taskbar button.
    // SAFETY: valid class registered above on this thread.
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("DecibellTray"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )?
    };
    // SAFETY: static wide string.
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    let icon = load_tray_icon(instance);
    TRAY_STATE.with(|slot| {
        let mut state = TrayThreadState {
            tx,
            wanted_visible,
            added: false,
            icon,
            taskbar_created_msg,
        };
        sync_tray_icon(window, &mut state);
        *slot.borrow_mut() = Some(state);
    });
    hwnd_slot.store(window.0 as isize, Ordering::Release);

    let mut message = MSG::default();
    // SAFETY: standard Win32 message loop until PostQuitMessage(0).
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&message);
            let _ = DispatchMessageW(&message);
        }
    }
    hwnd_slot.store(0, Ordering::Release);
    Ok(())
}

// ── Autostart registry (HKCU\...\Run) ──────────────────────────────────────────────────────────

/// Reads a `REG_SZ` string value under `HKCU\<subkey>\<name>`. Returns `Ok(None)` if missing.
pub fn get_hkcu_string(subkey: &str, name: &str) -> windows::core::Result<Option<String>> {
    let mut hkey = HKEY::default();
    // SAFETY: `subkey` is a valid HSTRING; `hkey` receives the opened handle.
    let open = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(subkey), None, KEY_QUERY_VALUE, &mut hkey) };
    if open == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    open.ok()?;
    let result = query_reg_sz(hkey, name);
    // SAFETY: closes the handle opened above.
    let _ = unsafe { RegCloseKey(hkey) };
    result
}

fn query_reg_sz(hkey: HKEY, name: &str) -> windows::core::Result<Option<String>> {
    let name_h = HSTRING::from(name);
    let mut kind = REG_VALUE_TYPE::default();
    let mut size = 0u32;
    // SAFETY: first call queries the required byte length.
    let first = unsafe { RegQueryValueExW(hkey, &name_h, None, Some(&mut kind), None, Some(&mut size)) };
    if first == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    first.ok()?;
    if kind != REG_SZ || size == 0 {
        return Ok(None);
    }
    let mut buf = vec![0u8; size as usize];
    // SAFETY: `buf` is sized to `size` bytes.
    unsafe { RegQueryValueExW(hkey, &name_h, None, Some(&mut kind), Some(buf.as_mut_ptr()), Some(&mut size)) }.ok()?;
    let units: Vec<u16> = buf[..size as usize]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    Ok(Some(String::from_utf16_lossy(&units)))
}

/// Deletes any registry value (regardless of type) under `HKCU\<subkey>\<name>`.
/// Succeeds as a no-op if the subkey or value does not exist.
pub fn delete_hkcu_value(subkey: &str, name: &str) -> windows::core::Result<()> {
    let mut hkey = HKEY::default();
    // SAFETY: opens the subkey for value deletion; missing key is already absent.
    let open = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(subkey), None, KEY_SET_VALUE, &mut hkey) };
    if open == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    open.ok()?;
    // SAFETY: deletes the value if present.
    let del = unsafe { RegDeleteValueW(hkey, &HSTRING::from(name)) };
    let _ = unsafe { RegCloseKey(hkey) };
    if del == ERROR_SUCCESS || del == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        del.ok()
    }
}

/// Sets (`Some(value)`) or deletes (`None`) a `REG_SZ` value under `HKCU\<subkey>\<name>`.
pub fn set_hkcu_string(subkey: &str, name: &str, value: Option<&str>) -> windows::core::Result<()> {
    match value {
        Some(val) => {
            if get_hkcu_string(subkey, name)?.as_deref() == Some(val) {
                return Ok(());
            }
            let mut hkey = HKEY::default();
            // SAFETY: creates or opens the subkey with write permission.
            unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    &HSTRING::from(subkey),
                    None,
                    None,
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    None,
                    &mut hkey,
                    None,
                )
            }
            .ok()?;
            let wide: Vec<u16> = val.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes: Vec<u8> = wide.into_iter().flat_map(u16::to_le_bytes).collect();
            // SAFETY: `bytes` is a NUL-terminated UTF-16LE buffer matching `REG_SZ`.
            let write = unsafe { RegSetValueExW(hkey, &HSTRING::from(name), None, REG_SZ, Some(&bytes)) };
            // SAFETY: closes the handle opened above.
            let _ = unsafe { RegCloseKey(hkey) };
            write.ok()
        }
        None => delete_hkcu_value(subkey, name),
    }
}

/// Sets a `REG_DWORD` value under `HKCU\<subkey>\<name>`.
pub fn set_hkcu_dword(subkey: &str, name: &str, value: u32) -> windows::core::Result<()> {
    let mut hkey = HKEY::default();
    // SAFETY: creates or opens the subkey with write permission.
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(subkey),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    }
    .ok()?;
    let bytes = value.to_le_bytes();
    // SAFETY: `bytes` is a 4-byte little-endian buffer matching `REG_DWORD`.
    let write = unsafe { RegSetValueExW(hkey, &HSTRING::from(name), None, REG_DWORD, Some(&bytes)) };
    // SAFETY: closes the handle opened above.
    let _ = unsafe { RegCloseKey(hkey) };
    write.ok()
}
