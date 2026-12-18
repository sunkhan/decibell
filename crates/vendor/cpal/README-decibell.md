# Vendored cpal 0.15.3

- **Version**: `cpal 0.15.3`
- **Source**: crates.io (`https://crates.io/crates/cpal/0.15.3`, git rev `ac6cbb2ba55e61665a35ab88ae136a83380d1354` from `https://github.com/rustaudio/cpal`), licensed under Apache-2.0 (see `LICENSE`).
- **Changes**:
  1. One added constructor in `src/host/alsa/mod.rs`:
     ```rust
     impl Device {
         /// Decibell: a device for an ALSA PCM name the name hints do not list (a plugin with
         /// arguments, such as `pulse:DEVICE='<sink>'`). Opened lazily, as the default device is.
         pub fn from_pcm_name(name: impl Into<String>) -> Self {
             Device { name: name.into(), handles: Arc::new(Mutex::new(Default::default())) }
         }
     }
     ```
  2. Two added constructors in `src/host/wasapi/device.rs`:
     `Device::default_communications_input()` and `Device::default_communications_output()`, calling `GetDefaultAudioEndpoint(..., eCommunications)` directly (upstream `cpal` 0.15.3 only exposes `eConsole`).
  Nothing else in the crate is changed (only packaging/container files `Dockerfile`, `Cross.toml`, `Cargo.lock`, `.github` were omitted).
- **Why**:
  - On Linux, Decibell identifies PulseAudio / PipeWire devices by node name and routes to them via ALSA's `pulse` plugin with an explicit argument (`pulse:DEVICE='<node>'`) instead of mutating `PULSE_SINK` / `PULSE_SOURCE` in the process environment at run time (which is unsound in a multi-threaded process). Upstream `cpal` 0.15.3 keeps `alsa::Device`'s fields private and only constructs devices from ALSA name hints or `"default"`, so it cannot open a parameterized PCM name without this constructor (`cpal::platform::AlsaDevice::from_pcm_name`).
  - On Windows, Decibell offers both `"Default"` (`eConsole`, following Windows 11 Quick Settings / Sound settings) and `"Default (Communications)"` (`eCommunications`). Exposing `eCommunications` directly on `WasapiDevice` lets both `decibell-core` and `decibell-media` open the exact `IMMDevice` endpoint without enumerating all devices or matching by friendly name.
