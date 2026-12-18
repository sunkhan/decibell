//! Follows the OS default audio devices for any stream whose selection is
//! "Default" (or on Windows, "Default (Communications)").
//!
//! On Windows (WASAPI) and macOS (CoreAudio) a stream is opened on the
//! endpoint that was the default *at that moment* and stays on it: switch
//! the default (plug in a headset, change it in Sound settings) and
//! Decibell kept talking to the old one. PipeWire / PulseAudio move
//! unpinned streams to the new default by themselves, so Linux needs none
//! of this and gets no watcher.
//!
//! A thread sleeps until the OS says a default device changed
//! (`device_watch::OsNotifications`: `IMMNotificationClient` on Windows,
//! CoreAudio property listeners on macOS), then reads the current defaults
//! per direction and role (`Console` = Windows `eConsole` / macOS default,
//! `Communications` = Windows `eCommunications`). When a tracked role becomes
//! a different device than before (a notification comes per role, and for
//! changes that leave our device where it was), it signals the consumer.
//! Only if the notifications can't be registered does it ask once a second
//! instead. Consumers re-open only what follows that role (an explicitly
//! chosen device, or a stream following the other role, stays put), through
//! the same hot-swap as picking a device in Settings. No signal for anything
//! else, so device-list churn (wireless headsets, virtual sinks coming and
//! going) never swaps a stream mid-call.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use super::audio_device::DEFAULT_COMMUNICATIONS_DEVICE;
use super::pipeline::ControlMessage;

#[cfg_attr(target_os = "linux", allow(dead_code))]
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Which OS default endpoint role a saved device selection follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultRole {
    /// System default device (`eConsole` on Windows; the OS default on macOS).
    Console,
    /// Windows "Default Communications Device" (`eCommunications`).
    Communications,
}

/// Which OS default role `device_name` follows, or `None` when it names an
/// explicit physical device.
///
/// - `None` or `Some("")` -> `Some(DefaultRole::Console)`
/// - `Some(DEFAULT_COMMUNICATIONS_DEVICE)` -> `Some(DefaultRole::Communications)`
///   on Windows, `Some(DefaultRole::Console)` elsewhere.
/// - Any other name -> `None`.
#[inline]
pub fn followed_default_role(device_name: Option<&str>) -> Option<DefaultRole> {
    match device_name.filter(|s| !s.is_empty()) {
        None => Some(DefaultRole::Console),
        Some(name) if name == DEFAULT_COMMUNICATIONS_DEVICE => {
            #[cfg(target_os = "windows")]
            {
                Some(DefaultRole::Communications)
            }
            #[cfg(not(target_os = "windows"))]
            {
                Some(DefaultRole::Console)
            }
        }
        Some(_) => None,
    }
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
const SLOTS: [(bool, DefaultRole); 4] = [
    (true, DefaultRole::Console),
    (true, DefaultRole::Communications),
    (false, DefaultRole::Console),
    (false, DefaultRole::Communications),
];

pub struct DefaultDeviceWatch {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DefaultDeviceWatch {
    /// Start following the defaults for one pipeline. None on Linux.
    pub fn start(control_tx: Sender<ControlMessage>) -> Option<Self> {
        Self::start_with(move |input, role| {
            let msg = if input {
                ControlMessage::DefaultInputChanged(role)
            } else {
                ControlMessage::DefaultOutputChanged(role)
            };
            control_tx.send(msg).is_ok()
        })
    }

    /// Start following OS default changes, invoking `on_change(input, role)`
    /// whenever a default endpoint becomes a different device (or returns after
    /// being absent). Returning `false` stops the watcher thread. None on Linux.
    pub fn start_with<C>(on_change: C) -> Option<Self>
    where
        C: Fn(bool, DefaultRole) -> bool + Send + 'static,
    {
        #[cfg(target_os = "linux")]
        {
            let _ = on_change;
            None
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::spawn(make_notified_probe, on_change)
        }
    }

    /// `make_probe` runs on the watcher thread (COM objects aren't `Send`)
    /// and returns the probe: `probe(input, role)` → an identity for the current
    /// default capture (`true`) / render (`false`) device for `role`; and how
    /// the thread waits between looks: None = until it is unparked (by the OS
    /// notification the probe's maker registered), else that long.
    /// `on_change(input, role)` returns false once nobody is listening, which
    /// ends the thread.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    fn spawn<M, P, C>(make_probe: M, on_change: C) -> Option<Self>
    where
        M: FnOnce() -> (P, Option<Duration>) + Send + 'static,
        P: FnMut(bool, DefaultRole) -> Option<String>,
        C: Fn(bool, DefaultRole) -> bool + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("decibell-default-device".into())
            .spawn(move || {
                let (mut probe, interval) = make_probe();
                let mut last: [Option<String>; 4] =
                    std::array::from_fn(|i| probe(SLOTS[i].0, SLOTS[i].1));
                while !stop_thread.load(Ordering::Acquire) {
                    match interval {
                        Some(interval) => std::thread::park_timeout(interval),
                        None => std::thread::park(),
                    }
                    if stop_thread.load(Ordering::Acquire) {
                        break;
                    }
                    for (i, &(input, role)) in SLOTS.iter().enumerate() {
                        let now = probe(input, role);
                        match now {
                            None => {
                                // No default at all (the last device just went away):
                                // clear the remembered ID so if the same endpoint comes
                                // back (same ID), we signal a change and reopen the
                                // invalidated stream. Nothing to move to yet while None.
                                last[i] = None;
                            }
                            Some(id) if last[i].as_deref() != Some(id.as_str()) => {
                                log::info!(
                                    "[audio] default {} ({:?}) device changed: {:?} -> {:?}",
                                    if input { "input" } else { "output" },
                                    role,
                                    last[i],
                                    id
                                );
                                last[i] = Some(id);
                                if !on_change(input, role) {
                                    return;
                                }
                            }
                            Some(_) => {}
                        }
                    }
                }
            })
            .map_err(|e| log::warn!("[audio] default-device watcher not started: {}", e))
            .ok()?;
        Some(Self { stop, thread: Some(thread) })
    }
}

impl Drop for DefaultDeviceWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

/// The probe, woken by the OS's default-device notifications (registered
/// here, on the watcher thread, and for as long as the probe lives); the
/// once-a-second look only if they can't be registered.
#[cfg(not(target_os = "linux"))]
fn make_notified_probe() -> (impl FnMut(bool, DefaultRole) -> Option<String>, Option<Duration>) {
    use super::device_watch::{Change, OsNotifications};
    let watcher = std::thread::current();
    let notifications = OsNotifications::start(move |change| {
        if change != Change::Devices {
            watcher.unpark();
        }
    });
    let interval = if notifications.is_some() { None } else { Some(POLL_INTERVAL) };
    let mut probe = make_probe();
    (
        move |input, role| {
            let _registered = &notifications;
            probe(input, role)
        },
        interval,
    )
}

/// Windows: exact endpoint ID of the default console (`eConsole`) or
/// communications (`eCommunications`) device per direction. Tracking each role
/// independently ensures switching `eConsole` in Windows 11 Quick Settings
/// only moves streams following "Default" and never causes a pop on streams
/// pinned to "Default (Communications)" (and vice versa).
#[cfg(target_os = "windows")]
fn make_probe() -> impl FnMut(bool, DefaultRole) -> Option<String> {
    use windows::Win32::Media::Audio::{
        eCapture, eCommunications, eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let enumerator: Option<IMMDeviceEnumerator> =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok();
    move |input, role| {
        let enumerator = enumerator.as_ref()?;
        let flow = if input { eCapture } else { eRender };
        let erole = match role {
            DefaultRole::Console => eConsole,
            DefaultRole::Communications => eCommunications,
        };
        unsafe {
            let device = enumerator.GetDefaultAudioEndpoint(flow, erole).ok()?;
            let raw = device.GetId().ok()?;
            let id = raw.to_string().ok();
            CoTaskMemFree(Some(raw.0 as *const _));
            id
        }
    }
}

/// macOS (and anything else CPAL-backed): the default device's name (`Console`
/// role only; `Communications` is Windows-only).
#[cfg(all(not(target_os = "windows"), not(target_os = "linux")))]
fn make_probe() -> impl FnMut(bool, DefaultRole) -> Option<String> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    move |input, role| {
        if role != DefaultRole::Console {
            return None;
        }
        let device = if input { host.default_input_device() } else { host.default_output_device() };
        device.and_then(|d| d.name().ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn followed_role_distinguishes_default_comms_and_explicit() {
        assert_eq!(followed_default_role(None), Some(DefaultRole::Console));
        assert_eq!(followed_default_role(Some("")), Some(DefaultRole::Console));
        assert_eq!(followed_default_role(Some("Headphones")), None);
        #[cfg(target_os = "windows")]
        assert_eq!(
            followed_default_role(Some(DEFAULT_COMMUNICATIONS_DEVICE)),
            Some(DefaultRole::Communications),
        );
        #[cfg(not(target_os = "windows"))]
        assert_eq!(
            followed_default_role(Some(DEFAULT_COMMUNICATIONS_DEVICE)),
            Some(DefaultRole::Console),
        );
    }

    /// Drives the watcher with scripted defaults and records what it sends,
    /// including role isolation and unplug-then-replug recovery.
    #[test]
    fn signals_only_real_changes_per_direction_and_role() {
        let script_in_console = vec![
            Some("mic-a"),
            Some("mic-a"),
            Some("mic-b"),
            None,          // unplugged -> no signal, clears last
            Some("mic-b"), // replugged same ID -> signals to revive stream!
            Some("mic-c"),
        ];
        let script_out_console = vec![
            Some("spk-a"),
            Some("spk-b"),
            Some("spk-b"),
            Some("spk-b"),
            Some("spk-b"),
            Some("spk-b"),
        ];
        let script_out_comms = vec![
            Some("chat-a"),
            Some("chat-a"), // console changed spk-a -> spk-b; comms stayed put
            Some("chat-b"), // comms changed independently
            Some("chat-b"),
            Some("chat-b"),
            Some("chat-b"),
        ];
        let fired = Arc::new(Mutex::new(Vec::new()));
        let fired_cb = Arc::clone(&fired);
        let watch = DefaultDeviceWatch::spawn(
            move || {
                let (mut ic, mut oc, mut om) = (
                    script_in_console.into_iter(),
                    script_out_console.into_iter(),
                    script_out_comms.into_iter(),
                );
                (
                    move |input: bool, role: DefaultRole| {
                        let next = match (input, role) {
                            (true, DefaultRole::Console) => ic.next(),
                            (true, DefaultRole::Communications) => None,
                            (false, DefaultRole::Console) => oc.next(),
                            (false, DefaultRole::Communications) => om.next(),
                        };
                        next.flatten().map(str::to_string)
                    },
                    Some(Duration::from_millis(5)),
                )
            },
            move |input, role| {
                fired_cb.lock().unwrap().push((input, role));
                true
            },
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        drop(watch);
        // Tick 1 (baseline): mic-a / spk-a / chat-a.
        // Tick 2: out Console spk-a -> spk-b.
        // Tick 3: in Console mic-a -> mic-b; out Comms chat-a -> chat-b.
        // Tick 4: in Console -> None (cleared, no signal).
        // Tick 5: in Console None -> mic-b (replugged -> signal!).
        // Tick 6: in Console mic-b -> mic-c.
        assert_eq!(
            *fired.lock().unwrap(),
            vec![
                (false, DefaultRole::Console),
                (true, DefaultRole::Console),
                (false, DefaultRole::Communications),
                (true, DefaultRole::Console),
                (true, DefaultRole::Console),
            ]
        );
    }

    /// With notifications the thread only looks when woken: a change it
    /// isn't told about is not seen (nothing polls), the wake shows it.
    #[test]
    fn looks_only_when_woken() {
        let current = Arc::new(Mutex::new("spk-a"));
        let probe_current = Arc::clone(&current);
        let looks = Arc::new(Mutex::new(0));
        let probe_looks = Arc::clone(&looks);
        let fired = Arc::new(Mutex::new(Vec::new()));
        let fired_cb = Arc::clone(&fired);
        let watch = DefaultDeviceWatch::spawn(
            move || {
                (
                    move |_input: bool, role: DefaultRole| {
                        *probe_looks.lock().unwrap() += 1;
                        (role == DefaultRole::Console)
                            .then(|| probe_current.lock().unwrap().to_string())
                    },
                    None,
                )
            },
            move |input, role| {
                fired_cb.lock().unwrap().push((input, role));
                true
            },
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(*looks.lock().unwrap(), 4, "the baseline look (4 slots), then asleep");
        *current.lock().unwrap() = "spk-b";
        std::thread::sleep(Duration::from_millis(60));
        assert!(fired.lock().unwrap().is_empty());
        watch.thread.as_ref().unwrap().thread().unpark(); // the OS notification
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(
            *fired.lock().unwrap(),
            vec![(true, DefaultRole::Console), (false, DefaultRole::Console)]
        );
        drop(watch);
    }

    #[test]
    fn stops_when_nobody_listens() {
        let calls = Arc::new(Mutex::new(0));
        let calls_cb = Arc::clone(&calls);
        let mut n = 0;
        let watch = DefaultDeviceWatch::spawn(
            move || {
                (
                    move |_input: bool, role: DefaultRole| {
                        if role != DefaultRole::Console {
                            return None;
                        }
                        n += 1;
                        Some(n.to_string())
                    },
                    Some(Duration::from_millis(5)),
                )
            },
            move |_, _| {
                *calls_cb.lock().unwrap() += 1;
                false
            },
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(*calls.lock().unwrap(), 1, "the first refused send ends the thread");
        drop(watch);
    }
}
