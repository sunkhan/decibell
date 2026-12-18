//! The microphone test of Settings → Audio outside a voice session: the
//! chosen input device through the voice path's own capture and processing
//! (`capture_chain.rs`: resampling, AEC / AGC, noise suppression), metered as
//! the voice pipeline meters it (`voice_input_level`: RMS dB of every third
//! 20 ms frame, about 16 a second, -96 for silence). Nothing is encoded, sent
//! or played: there is no output stream.
//!
//! One thread (`decibell-mic-test`) exists while a test runs. It owns the
//! capture stream and sleeps until the capture callback has queued samples
//! (the device's own clock; no timer). `stop` ends and joins it, which closes
//! the device. A voice session or call holds the microphone itself: a test is
//! refused while one runs and stopped when one starts.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use ringbuf::{traits::{Consumer, Observer, Producer, Split}, HeapProd, HeapRb};
use rubato::{Resampler, SincFixedOut};

use super::aec_loopback::AecLoopback;
use super::audio_device::{make_sinc_resampler, normalize_device_name};
use super::capture_chain::{rms_db, CaptureChain, ClipDetector, TxGate};
use super::codec::{FRAME_SIZE, SAMPLE_RATE};
use super::default_device_watch::{followed_default_role, DefaultDeviceWatch, DefaultRole};
use super::secondary_input::{mix_frames_i16, SecondaryInput};
use super::voice_gate::Gate as VoiceGate;

/// Where the level goes: dB, from the test's thread.
pub type LevelSink = Arc<dyn Fn(f32) + Send + Sync>;

/// The voice processing to meter (and optionally loop back) through (the user's Audio settings).
#[derive(Debug, Clone)]
pub struct Processing {
    pub echo_cancellation: bool,
    /// 0 = off … 4, as `set_noise_suppression_level`.
    pub noise_suppression_level: u8,
    pub auto_gain: bool,
    /// Software pre-DSP microphone gain (0.0..=2.0, default 1.0).
    pub input_gain: f32,
    /// Master output volume (0.0..=2.0, default 1.0) applied to loopback playback.
    pub output_volume: f32,
    /// Play the processed (and gated) mic audio back to `output_device` ("Hear myself").
    pub loopback: bool,
    /// Output device for loopback when `loopback` is true (`None` = OS default).
    pub output_device: Option<String>,
    /// Optional VAD threshold (dBFS) to apply to loopback playback (`None` = always open).
    pub threshold_db: Option<f32>,
    /// Auto sensitivity (neural VAD + adaptive floor) for loopback gating.
    pub auto_sensitivity: bool,
    /// Music / Studio Mode: bypass AEC, NS, AGC, HPF, and auto sensitivity.
    pub studio_mode: bool,
    /// Secondary input device mixing during mic test / loopback.
    pub secondary_enabled: bool,
    pub secondary_device: Option<String>,
    pub secondary_volume: f32,
    pub secondary_processing: bool,
}

impl Default for Processing {
    fn default() -> Self {
        Self {
            echo_cancellation: false,
            noise_suppression_level: 0,
            auto_gain: false,
            input_gain: 1.0,
            output_volume: 1.0,
            loopback: false,
            output_device: None,
            threshold_db: None,
            auto_sensitivity: false,
            studio_mode: false,
            secondary_enabled: false,
            secondary_device: None,
            secondary_volume: 1.0,
            secondary_processing: false,
        }
    }
}

struct Running {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
/// Voice engines alive (a channel session or a call): they hold the mic.
static VOICE_SESSIONS: AtomicUsize = AtomicUsize::new(0);
/// Whether the mic test's transmit gate is currently open (transmitting speech).
static GATE_OPEN: AtomicBool = AtomicBool::new(false);
/// Whether raw/pre-limiter mic input recently clipped at 0 dBFS.
static MIC_CLIPPING: AtomicBool = AtomicBool::new(false);

/// Whether the running mic test's transmit gate (manual or auto sensitivity) is open.
pub fn gate_open() -> bool {
    GATE_OPEN.load(Ordering::Acquire)
}

/// Whether the running mic test's microphone input is currently clipping at 0 dBFS.
pub fn clipping() -> bool {
    MIC_CLIPPING.load(Ordering::Acquire)
}

/// A voice session or call is starting: it takes the microphone, so a
/// running test ends (its meter is the session's from here).
pub(crate) fn voice_session_started() {
    VOICE_SESSIONS.fetch_add(1, Ordering::AcqRel);
    stop();
}

pub(crate) fn voice_session_ended() {
    // Never below zero (an engine's `stop` runs once, but be safe).
    let mut n = VOICE_SESSIONS.load(Ordering::Acquire);
    while n > 0 {
        match VOICE_SESSIONS.compare_exchange_weak(n, n - 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(now) => n = now,
        }
    }
}

pub fn is_running() -> bool {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// Start metering `device` (None: the OS default input, as a voice session
/// opens it). Returns once the test's thread is started; the device opens on
/// that thread, and a device that can't be opened is logged and reports
/// nothing. Refused while a voice session or call holds the microphone.
/// A test already running is replaced.
pub fn start(device: Option<String>, processing: Processing, level: LevelSink) -> Result<(), String> {
    let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    if VOICE_SESSIONS.load(Ordering::Acquire) > 0 {
        return Err("The microphone is in use by a voice session".into());
    }
    if let Some(old) = running.take() {
        end(old);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let thread = std::thread::Builder::new()
        .name("decibell-mic-test".into())
        .spawn(move || run(device, processing, level, stop_thread))
        .map_err(|e| format!("Couldn't start the microphone test: {}", e))?;
    *running = Some(Running { stop, thread });
    Ok(())
}

/// Stop the test and close the device. Idempotent; returns once the thread
/// has ended.
pub fn stop() {
    let old = RUNNING.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(old) = old {
        end(old);
    }
    GATE_OPEN.store(false, Ordering::Release);
    MIC_CLIPPING.store(false, Ordering::Release);
}

fn end(r: Running) {
    r.stop.store(true, Ordering::Release);
    r.thread.thread().unpark();
    let _ = r.thread.join();
}

/// How the capture stream is opened: mono i16 at the returned rate into
/// `prod`, the thread woken after each callback. The stream is closed by
/// dropping what is returned.
type Opener = fn(Option<&str>, Arc<Mutex<HeapProd<i16>>>, std::thread::Thread) -> Option<(Box<dyn std::any::Any>, u32)>;

fn open_device(device: Option<&str>, prod: Arc<Mutex<HeapProd<i16>>>, wake: std::thread::Thread) -> Option<(Box<dyn std::any::Any>, u32)> {
    let host = cpal::default_host();
    super::audio_device::build_input_stream(&host, device, prod, Some(wake))
        .map(|(stream, rate)| (Box::new(stream) as Box<dyn std::any::Any>, rate))
}

#[cfg(not(test))]
fn opener() -> Opener {
    open_device
}

#[cfg(test)]
fn opener() -> Opener {
    tests::TEST_OPENER.lock().unwrap().unwrap_or(open_device)
}

pub(crate) struct LoopbackOut {
    _stream: cpal::Stream,
    prod: HeapProd<i16>,
    resampler: Option<SincFixedOut<f64>>,
    accum: Vec<f64>,
    scratch: Vec<f64>,
    resamp_out: Vec<Vec<f64>>,
    gain: f32,
}

impl LoopbackOut {
    pub(crate) fn open(device: Option<&str>, gain: f32) -> Option<Self> {
        let (prod, cons) = HeapRb::<i16>::new(FRAME_SIZE * 12).split();
        let cons = Arc::new(Mutex::new(cons));
        let host = cpal::default_host();
        let (stream, rate) = super::audio_device::build_loopback_output_stream(&host, device, cons)?;
        let resampler = (rate != SAMPLE_RATE).then(|| make_sinc_resampler(SAMPLE_RATE, rate, 480, 1));
        let resamp_out = resampler.as_ref().map(|r| r.output_buffer_allocate(true)).unwrap_or_default();
        Some(Self {
            _stream: stream,
            prod,
            resampler,
            accum: Vec::with_capacity(FRAME_SIZE * 2),
            scratch: Vec::with_capacity(1024),
            resamp_out,
            gain: gain.clamp(0.0, 2.0),
        })
    }

    pub(crate) fn set_gain(&mut self, gain: f32) {
        self.gain = gain.clamp(0.0, 2.0);
    }

    pub(crate) fn push_frame(&mut self, frame: &[i16; FRAME_SIZE]) {
        // Keep loopback latency bounded (~120 ms max) if playback stalls briefly.
        if self.prod.vacant_len() < FRAME_SIZE * 2 {
            return;
        }
        let g = self.gain;
        if let Some(ref mut resampler) = self.resampler {
            for &s in frame {
                self.accum.push((s as f64 * g as f64) / 32768.0);
            }
            let mut needed = resampler.input_frames_next();
            while self.accum.len() >= needed {
                self.scratch.clear();
                self.scratch.extend(self.accum.drain(..needed));
                if let Ok((_, frames)) = resampler.process_into_buffer(&[&self.scratch], &mut self.resamp_out, None) {
                    for &s in &self.resamp_out[0][..frames] {
                        let _ = self.prod.try_push((s * 32768.0).clamp(-32768.0, 32767.0) as i16);
                    }
                }
                needed = resampler.input_frames_next();
            }
        } else {
            for &s in frame {
                let scaled = (s as f32 * g).clamp(-32768.0, 32767.0) as i16;
                let _ = self.prod.try_push(scaled);
            }
        }
    }
}

const DIRTY_IN_CONSOLE: u8 = 1 << 0;
const DIRTY_IN_COMMS: u8 = 1 << 1;
const DIRTY_OUT_CONSOLE: u8 = 1 << 2;
const DIRTY_OUT_COMMS: u8 = 1 << 3;

#[inline]
fn dirty_bit(input: bool, role: DefaultRole) -> u8 {
    match (input, role) {
        (true, DefaultRole::Console) => DIRTY_IN_CONSOLE,
        (true, DefaultRole::Communications) => DIRTY_IN_COMMS,
        (false, DefaultRole::Console) => DIRTY_OUT_CONSOLE,
        (false, DefaultRole::Communications) => DIRTY_OUT_COMMS,
    }
}

#[inline]
fn role_dirty(flags: u8, input: bool, wanted: Option<DefaultRole>) -> bool {
    wanted.is_some_and(|role| (flags & dirty_bit(input, role)) != 0)
}

fn run(device: Option<String>, mut processing: Processing, level: LevelSink, stop: Arc<AtomicBool>) {
    let device = normalize_device_name(device);
    processing.output_device = normalize_device_name(processing.output_device);
    processing.secondary_device = normalize_device_name(processing.secondary_device);

    // As the voice pipeline: ~1 s of capture ring at 48 kHz.
    let (prod, mut cons) = HeapRb::<i16>::new(FRAME_SIZE * 48).split();
    let prod = Arc::new(Mutex::new(prod));
    let (mut stream, rate) = match opener()(device.as_deref(), Arc::clone(&prod), std::thread::current()) {
        Some((s, r)) => (Some(s), r),
        None => {
            log::warn!("[mic-test] couldn't open the input device ({:?})", device);
            return;
        }
    };
    let mut loopback = processing
        .loopback
        .then(|| LoopbackOut::open(processing.output_device.as_deref(), processing.output_volume))
        .flatten();
    let mut chain = CaptureChain::new(rate);
    chain.set_input_gain(processing.input_gain);
    let want_aec_loopback = !processing.studio_mode && processing.echo_cancellation && !processing.loopback;
    let mut aec_loopback = if !processing.studio_mode && processing.echo_cancellation {
        chain.set_aec(true);
        // Never capture system loopback while "Hear myself" (`loopback`) plays
        // our own processed voice to the same output device — system loopback
        // would feed our delayed voice right back into AEC3 as "echo" and cancel
        // it by 10–24 dB across the vocal band.
        if loopback.is_some() {
            None
        } else {
            AecLoopback::start(processing.output_device.as_deref())
        }
    } else {
        None
    };
    let mut aec_render_rate = SAMPLE_RATE;
    if !processing.studio_mode && processing.noise_suppression_level > 0 {
        chain.set_ns_level(processing.noise_suppression_level);
    }
    if !processing.studio_mode && processing.auto_gain {
        chain.set_agc(true);
    }
    let mut gate = TxGate::new();
    let mut clip_detector = ClipDetector::new();
    let mut secondary = SecondaryInput::new(
        processing.secondary_volume,
        processing.secondary_processing,
        processing.studio_mode,
        processing.noise_suppression_level,
        processing.auto_gain,
    );
    if processing.secondary_enabled {
        let host = cpal::default_host();
        secondary.configure(
            &host,
            true,
            processing.secondary_device.clone(),
            device.as_deref(),
            false,
            Some(std::thread::current()),
        );
    }

    // Follow OS default device changes (Windows / macOS) for whichever streams
    // in this mic test are set to "Default" or "Default (Communications)".
    // None on Linux, and skipped when every active stream is pinned explicitly.
    let primary_role = followed_default_role(device.as_deref());
    let secondary_role = processing
        .secondary_enabled
        .then(|| followed_default_role(processing.secondary_device.as_deref()))
        .flatten();
    let loopback_role = processing
        .loopback
        .then(|| followed_default_role(processing.output_device.as_deref()))
        .flatten();
    let aec_role = want_aec_loopback
        .then(|| followed_default_role(processing.output_device.as_deref()))
        .flatten();
    let dirty_defaults = Arc::new(AtomicU8::new(0));
    let _default_watch = if primary_role.is_some()
        || secondary_role.is_some()
        || loopback_role.is_some()
        || aec_role.is_some()
    {
        let dirty = Arc::clone(&dirty_defaults);
        let me = std::thread::current();
        DefaultDeviceWatch::start_with(move |input, role| {
            dirty.fetch_or(dirty_bit(input, role), Ordering::Release);
            me.unpark();
            true
        })
    } else {
        None
    };

    let silence = [0i16; FRAME_SIZE];
    GATE_OPEN.store(false, Ordering::Release);
    MIC_CLIPPING.store(false, Ordering::Release);
    // The voice pipeline's cadence: every third frame's level.
    let mut frames = 0u32;
    while !stop.load(Ordering::Acquire) {
        let dirty = dirty_defaults.swap(0, Ordering::AcqRel);
        if dirty != 0 {
            if role_dirty(dirty, true, primary_role) {
                log::info!("[mic-test] OS default input changed — reopening mic test input ({:?})", device);
                stream = None;
                while cons.try_pop().is_some() {}
                chain.clear_capture();
                if let Some((new_stream, new_rate)) =
                    opener()(device.as_deref(), Arc::clone(&prod), std::thread::current())
                {
                    stream = Some(new_stream);
                    chain.set_input_rate(new_rate);
                    chain.reset_processor();
                }
                if processing.secondary_enabled {
                    let host = cpal::default_host();
                    secondary.reopen(&host, device.as_deref(), Some(std::thread::current()));
                }
            } else if role_dirty(dirty, true, secondary_role) {
                log::info!("[mic-test] OS default input changed — reopening secondary input");
                let host = cpal::default_host();
                secondary.reopen(&host, device.as_deref(), Some(std::thread::current()));
            }
            if role_dirty(dirty, false, loopback_role) {
                log::info!("[mic-test] OS default output changed — reopening loopback output");
                drop(loopback.take());
                loopback = LoopbackOut::open(processing.output_device.as_deref(), processing.output_volume);
            }
            if role_dirty(dirty, false, aec_role) && loopback.is_none() {
                log::info!("[mic-test] OS default output changed — reopening AEC loopback");
                drop(aec_loopback.take());
                aec_loopback = AecLoopback::start(processing.output_device.as_deref());
                aec_render_rate = SAMPLE_RATE;
                chain.set_render_rate(aec_render_rate);
                chain.reset_processor();
            }
        }
        if let Some(ref mut lb) = aec_loopback {
            if lb.is_failed() {
                aec_loopback = None;
            } else if lb.is_ready() {
                let lb_rate = lb.sample_rate();
                if lb_rate != aec_render_rate {
                    aec_render_rate = lb_rate;
                    chain.set_render_rate(lb_rate);
                }
                chain.feed_render(lb.consumer_mut());
            }
        }
        chain.pull(&mut cons);
        while let Some(mut frame) = chain.next_frame() {
            let is_clipping = clip_detector.step(&frame, chain.input_gain());
            MIC_CLIPPING.store(is_clipping, Ordering::Release);
            if processing.studio_mode {
                let g = chain.input_gain();
                if (g - 1.0).abs() >= 1e-4 {
                    for s in frame.iter_mut() {
                        let scaled = (*s as f32 / 32768.0) * g;
                        *s = (super::capture_chain::soft_input_limit(scaled) * 32767.0)
                            .clamp(-32768.0, 32767.0) as i16;
                    }
                }
            } else {
                chain.process(&mut frame);
            }
            let db = rms_db(&frame);
            let vad = if processing.studio_mode { None } else { chain.last_vad_prob() };
            let threshold = processing.threshold_db.unwrap_or(-96.0);
            let tx = gate.step_with_vad(
                &mut frame,
                db,
                threshold,
                !processing.studio_mode && processing.auto_sensitivity,
                vad,
                false,
                VoiceGate::Vad,
            );
            let primary_carries = tx.transmit_voice || tx.tail_index.is_some();
            let sec = secondary.step_mono_for_mix(false, VoiceGate::Vad);
            let (sec_active, sec_carries) = match &sec {
                Some((sec_frame, sec_tx)) => {
                    mix_frames_i16(&mut frame, primary_carries, sec_frame, sec_tx.carries_audio());
                    (sec_tx.is_active(), sec_tx.carries_audio())
                }
                None => (false, false),
            };
            let combined_open = tx.transmit_voice || sec_active;
            let combined_carries = primary_carries || sec_carries;
            let meter_db = if sec_carries { rms_db(&frame) } else { db };
            GATE_OPEN.store(combined_open, Ordering::Release);
            if let Some(ref mut out) = loopback {
                if !sec_carries {
                    if let Some(ref pre) = tx.pre_roll {
                        out.push_frame(pre);
                    }
                }
                if combined_carries {
                    out.push_frame(&frame);
                } else {
                    out.push_frame(&silence);
                }
            }
            frames += 1;
            if frames >= 3 {
                frames = 0;
                level(meter_db);
            }
        }
        // Until the capture callback queues more, or `stop`.
        std::thread::park();
    }
    GATE_OPEN.store(false, Ordering::Release);
    MIC_CLIPPING.store(false, Ordering::Release);
    drop(_default_watch);
    drop(loopback);
    drop(stream);
    // The meter rests (the renderer's test set -96 as it ended).
    level(-96.0);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ringbuf::traits::Producer;
    use std::time::{Duration, Instant};

    pub(super) static TEST_OPENER: Mutex<Option<Opener>> = Mutex::new(None);
    /// The test (a process-wide static) one test at a time; also held by a
    /// test that runs a voice engine (a voice session takes the microphone).
    pub(crate) static ONE: Mutex<()> = Mutex::new(());

    struct Fake(Arc<AtomicBool>, Option<JoinHandle<()>>);
    impl Drop for Fake {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
            let _ = self.1.take().unwrap().join();
            OPEN.fetch_sub(1, Ordering::AcqRel);
        }
    }
    static OPEN: AtomicUsize = AtomicUsize::new(0);

    /// What the fake microphone "hears", per sample index.
    static SIGNAL: Mutex<fn(usize, u32) -> i16> = Mutex::new(|_, _| 0);
    static RATE: Mutex<u32> = Mutex::new(48_000);

    /// A microphone for the tests: 10 ms callbacks (pushed far faster than
    /// real time), each followed by the wake the real callback gives.
    fn fake_open(_d: Option<&str>, prod: Arc<Mutex<HeapProd<i16>>>, wake: std::thread::Thread) -> Option<(Box<dyn std::any::Any>, u32)> {
        let rate = *RATE.lock().unwrap();
        let signal = *SIGNAL.lock().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        OPEN.fetch_add(1, Ordering::AcqRel);
        let t = std::thread::spawn(move || {
            let mut i = 0usize;
            while !stop_t.load(Ordering::Acquire) {
                {
                    let mut p = prod.lock().unwrap();
                    for _ in 0..rate / 100 {
                        let _ = p.try_push(signal(i, rate));
                        i += 1;
                    }
                }
                wake.unpark();
                std::thread::sleep(Duration::from_micros(300));
            }
        });
        Some((Box::new(Fake(stop, Some(t))), rate))
    }

    fn levels_after(start: impl FnOnce(LevelSink) -> Result<(), String>, n: usize) -> Vec<f32> {
        let got: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_got = Arc::clone(&got);
        start(Arc::new(move |db| sink_got.lock().unwrap().push(db))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while got.lock().unwrap().len() < n {
            assert!(Instant::now() < deadline, "no levels reported");
            std::thread::sleep(Duration::from_millis(2));
        }
        stop();
        let v = got.lock().unwrap().clone();
        v
    }

    fn sine(i: usize, rate: u32) -> i16 {
        // 440 Hz at -20 dBFS peak.
        ((2.0 * std::f64::consts::PI * 440.0 * i as f64 / rate as f64).sin() * 3276.8) as i16
    }

    fn noise(i: usize, _rate: u32) -> i16 {
        // White noise, about -26 dBFS RMS.
        let x = (i as u64).wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (((x >> 33) as i32 % 6000) - 3000) as i16
    }

    /// A -20 dBFS tone meters at its RMS (-23 dB), at the device's rate and
    /// through the capture resampler; silence is -96; the last report after a
    /// stop is -96; stop is idempotent, closes the device and leaves no
    /// thread; nothing is reported after it.
    #[test]
    fn the_meter_reads_what_the_capture_path_delivers() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        *TEST_OPENER.lock().unwrap() = Some(fake_open);
        for rate in [48_000u32, 44_100] {
            *RATE.lock().unwrap() = rate;
            *SIGNAL.lock().unwrap() = sine;
            let levels = levels_after(|sink| start(None, Processing::default(), sink), 12);
            // The first reports at 44.1 kHz include the resampler's ramp-in.
            for &db in &levels[2..levels.len() - 1] {
                assert!((db - -23.01).abs() < 0.15, "{rate} Hz: {db} dB");
            }
            assert_eq!(*levels.last().unwrap(), -96.0, "the meter rests after the stop");
            assert_eq!(OPEN.load(Ordering::Acquire), 0, "the device is closed");
            assert!(!is_running());
        }
        *RATE.lock().unwrap() = 48_000;
        *SIGNAL.lock().unwrap() = |_, _| 0;
        let levels = levels_after(|sink| start(None, Processing::default(), sink), 5);
        assert!(levels.iter().all(|&db| db == -96.0));

        // Nothing after the stop; a second stop is a no-op.
        let got: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
        let g = Arc::clone(&got);
        start(None, Processing::default(), Arc::new(move |db| g.lock().unwrap().push(db))).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        stop();
        let n = got.lock().unwrap().len();
        stop();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(got.lock().unwrap().len(), n);
        *TEST_OPENER.lock().unwrap() = None;
    }

    /// The meter shows the processed signal, as the voice session's does:
    /// with noise suppression on, steady noise reads far lower than raw.
    #[test]
    fn the_meter_is_after_the_voice_processing() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        *TEST_OPENER.lock().unwrap() = Some(fake_open);
        *RATE.lock().unwrap() = 48_000;
        *SIGNAL.lock().unwrap() = noise;
        let raw = levels_after(|sink| start(None, Processing::default(), sink), 40);
        let ns = Processing { noise_suppression_level: 2, ..Default::default() };
        let cleaned = levels_after(|sink| start(None, ns, sink), 40);
        let (raw, cleaned) = (raw[30], cleaned[30]);
        println!("steady noise: raw {raw:.1} dB, after noise suppression {cleaned:.1} dB");
        assert!(raw > -30.0 && cleaned < raw - 10.0, "raw {raw}, suppressed {cleaned}");
        *TEST_OPENER.lock().unwrap() = None;
    }

    /// A voice session holds the microphone: a test is refused while one
    /// runs, and a running test ends when one starts.
    #[test]
    fn voice_takes_the_microphone() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        *TEST_OPENER.lock().unwrap() = Some(fake_open);
        *SIGNAL.lock().unwrap() = sine;
        start(None, Processing::default(), Arc::new(|_| {})).unwrap();
        assert!(is_running());
        voice_session_started();
        assert!(!is_running(), "the test ended when voice started");
        assert_eq!(OPEN.load(Ordering::Acquire), 0);
        let refused = start(None, Processing::default(), Arc::new(|_| {}));
        assert!(refused.is_err() && !is_running());
        voice_session_ended();
        start(None, Processing::default(), Arc::new(|_| {})).unwrap();
        stop();
        *TEST_OPENER.lock().unwrap() = None;
    }
}
