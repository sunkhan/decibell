//! Sound in self-tests without a sound: a PipeWire / PulseAudio **null sink** to play on and its
//! monitor source to record from, so a test of the interface sounds or the microphone test never
//! reaches the desktop's real output device or microphone (the owner may be sitting at it).
//!
//! [`NullSink::load`] makes one (`pactl load-module module-null-sink`) and unloads it when
//! dropped; the default devices are never touched (checked on load and again on drop). Hand its
//! name to the app's child in `DECIBELL_CUE_SINK` (`decibell-app/src/audio.rs`), **unload it only
//! after every process that played on it has gone** (a stream whose sink disappears is moved to
//! the default output by the sound server: the parent test owns the sink and outlives the child).
//! [`streams_of`] says where a process's streams really sit, for the checks to assert it.
//!
//! Linux with `pactl` only; elsewhere [`NullSink::load`] fails and the tests skip.

use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};

fn pactl(args: &[&str]) -> Result<String> {
    let out = Command::new("pactl").args(args).output().context("running pactl (is PipeWire / PulseAudio installed?)")?;
    ensure!(out.status.success(), "pactl {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The desktop's default sink and source (never changed by a test).
pub fn defaults() -> Result<(String, String)> {
    Ok((pactl(&["get-default-sink"])?.trim().to_string(), pactl(&["get-default-source"])?.trim().to_string()))
}

/// A null sink, unloaded when dropped.
pub struct NullSink {
    name: String,
    module: u32,
    defaults: (String, String),
}

impl NullSink {
    /// `decibell-selftest-<pid><tag>`; fails where there is no `pactl`.
    pub fn load(tag: &str) -> Result<NullSink> {
        ensure!(cfg!(target_os = "linux"), "null sinks are made with pactl (Linux only)");
        let defaults = defaults()?;
        let name = format!("decibell-selftest-{}{tag}", std::process::id());
        let module = pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={name}"),
            "rate=48000",
            "channels=2",
            &format!("sink_properties=device.description={name}"),
        ])?;
        let module: u32 = module.trim().parse().with_context(|| format!("pactl answered {module:?}, not a module id"))?;
        let sink = NullSink { name, module, defaults };
        // Loading a sink must not have moved the desktop's defaults (dropping `sink` unloads it).
        let now = self::defaults()?;
        ensure!(now == sink.defaults, "the default devices moved when the null sink loaded: {:?} → {now:?}", sink.defaults);
        Ok(sink)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The source that records what plays on the sink.
    pub fn monitor(&self) -> String {
        format!("{}.monitor", self.name)
    }

    pub fn module(&self) -> u32 {
        self.module
    }

    /// Unload now (dropping does the same) and say whether the module went.
    pub fn unload(self) -> Result<()> {
        let module = self.module;
        pactl(&["unload-module", &module.to_string()])?;
        let (name, defaults) = (self.name.clone(), self.defaults.clone());
        std::mem::forget(self);
        // By the exact name: another test sink of this process (`<name>-second`) shares the prefix.
        ensure!(!names("sinks")?.iter().any(|(_, listed)| *listed == name), "{name} is still listed after unloading module {module}");
        let now = self::defaults()?;
        ensure!(now == defaults, "the default devices moved while the null sink existed: {defaults:?} → {now:?}");
        Ok(())
    }
}

impl Drop for NullSink {
    fn drop(&mut self) {
        if let Err(e) = pactl(&["unload-module", &self.module.to_string()]) {
            eprintln!("decibell: could not unload null sink {} (module {}): {e:#}", self.name, self.module);
        }
    }
}

/// Where a process's audio streams sit: the sinks its playback streams play on and the sources
/// its capture streams record from, by name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Streams {
    pub sinks: Vec<String>,
    pub sources: Vec<String>,
    /// Streams the sound server has not linked to a device yet (just opened: they carry
    /// nothing until they are).
    pub unlinked: usize,
}

/// The device index of a stream that is not linked yet (`PA_INVALID_INDEX`).
const UNLINKED: &str = "4294967295";

fn names(kind: &str) -> Result<Vec<(String, String)>> {
    Ok(pactl(&["list", "short", kind])?
        .lines()
        .filter_map(|l| {
            let mut cols = l.split('\t');
            Some((cols.next()?.to_string(), cols.next()?.to_string()))
        })
        .collect())
}

/// The `"key":"value"` or `"key":number` after `key` in one JSON object's text.
fn field<'a>(object: &'a str, key: &str) -> Option<&'a str> {
    let at = object.find(&format!("\"{key}\":"))? + key.len() + 3;
    let rest = &object[at..];
    match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next(),
        None => rest.split([',', '}']).next(),
    }
}

/// Each client of the sound server and its process, by client index (`application.process.id`,
/// else `pipewire.sec.pid`: for a pulse client that is pipewire-pulse's own).
fn client_pids() -> Result<Vec<(String, u32)>> {
    let listing = pactl(&["-f", "json", "list", "clients"])?;
    Ok(listing
        .split("{\"index\":")
        .skip(1)
        .filter_map(|object| {
            let index = object.split([',', '}']).next()?.trim().trim_matches('"').to_string();
            let pid = field(object, "application.process.id").or_else(|| field(object, "pipewire.sec.pid"))?.parse().ok()?;
            Some((index, pid))
        })
        .collect())
}

/// The process a listed stream belongs to: its `application.process.id`, else its client's (the
/// stream's `client` is the client's `index`; its `client.id` property is PipeWire's object id,
/// another number). A pulse client's stream names its process; a PipeWire-native stream (the
/// echo canceller's loopback) names only its client, so a check by process id alone never saw
/// it (audit 2, C-15).
fn object_pid(object: &str, clients: &[(String, u32)]) -> Option<u32> {
    if let Some(pid) = field(object, "application.process.id").and_then(|p| p.parse().ok()) {
        return Some(pid);
    }
    let client = field(object, "client")?;
    clients.iter().find(|(index, _)| index == client).map(|(_, pid)| *pid)
}

fn targets(listing: &str, device_key: &str, pid: u32, names: &[(String, String)], clients: &[(String, u32)]) -> Vec<String> {
    listing
        .split("{\"index\":")
        .skip(1)
        .filter(|object| object_pid(object, clients) == Some(pid))
        .map(|object| {
            let index = field(object, device_key).unwrap_or("?");
            names.iter().find(|(i, _)| i == index).map_or_else(|| format!("#{index}"), |(_, name)| name.clone())
        })
        .collect()
}

fn split_unlinked(all: Vec<String>) -> (Vec<String>, usize) {
    let unlinked = format!("#{UNLINKED}");
    let (pending, linked): (Vec<String>, Vec<String>) = all.into_iter().partition(|name| *name == unlinked);
    (linked, pending.len())
}

/// The streams of process `pid` as the sound server has them now: its pulse clients' (the
/// session's output and microphone, sounds, attachment playback), by the process id they name.
/// The echo canceller's PipeWire-native loopback names only its client and isn't among them: the
/// voice tests' parents watch every stream, those included, with [`StreamGuard`].
pub fn streams_of(pid: u32) -> Result<Streams> {
    let sinks = pactl(&["-f", "json", "list", "sink-inputs"])?;
    let sources = pactl(&["-f", "json", "list", "source-outputs"])?;
    let (sinks, pending_out) = split_unlinked(targets(&sinks, "sink", pid, &names("sinks")?, &[]));
    let (sources, pending_in) = split_unlinked(targets(&sources, "source", pid, &names("sources")?, &[]));
    Ok(Streams { sinks, sources, unlinked: pending_out + pending_in })
}

/// Each linked stream of process `pid` (its pulse clients', as [`streams_of`] lists them): the
/// device it is on and the sample specification it was opened with, as the sound server reports
/// it (`float32le 2ch 48000Hz`): what rate a stream really opened at, read without a sound.
pub fn stream_specs_of(pid: u32) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for (listing, device_key, kinds) in [("sink-inputs", "sink", "sinks"), ("source-outputs", "source", "sources")] {
        let listing = pactl(&["-f", "json", "list", listing])?;
        let devices = names(kinds)?;
        for object in listing.split("{\"index\":").skip(1).filter(|object| object_pid(object, &[]) == Some(pid)) {
            let index = field(object, device_key).unwrap_or("?");
            if index == UNLINKED {
                continue;
            }
            let device = devices.iter().find(|(i, _)| i == index).map_or_else(|| format!("#{index}"), |(_, name)| name.clone());
            out.push((device, field(object, "sample_specification").unwrap_or("?").to_string()));
        }
    }
    Ok(out)
}

/// Fails unless every linked stream of this process plays on the sink named `sink` / records
/// from its monitor: the assertion that a test's sound stayed off the real devices.
pub fn ensure_only_on(sink: &str) -> Result<Streams> {
    let streams = streams_of(std::process::id())?;
    if let Some(other) = streams.sinks.iter().find(|s| *s != sink) {
        bail!("a playback stream of this process is on {other}, not on the test sink {sink}");
    }
    let monitor = format!("{sink}.monitor");
    if let Some(other) = streams.sources.iter().find(|s| **s != monitor) {
        bail!("a capture stream of this process records {other}, not the test sink's monitor");
    }
    Ok(streams)
}

/// The process `root` and everything it started, by pid (`/proc`; only `root` off Linux).
pub fn process_tree(root: u32) -> Vec<u32> {
    let mut parents: Vec<(u32, u32)> = Vec::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for entry in dir.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
            // `pid (comm) state ppid …`: the comm may hold spaces and parentheses.
            let Some(after) = stat.rfind(')').map(|i| &stat[i + 1..]) else { continue };
            if let Some(ppid) = after.split_whitespace().nth(1).and_then(|p| p.parse::<u32>().ok()) {
                parents.push((pid, ppid));
            }
        }
    }
    let mut tree = vec![root];
    let mut i = 0;
    while i < tree.len() {
        let parent = tree[i];
        tree.extend(parents.iter().filter(|(pid, ppid)| *ppid == parent && !tree.contains(pid)).map(|(pid, _)| *pid).collect::<Vec<_>>());
        i += 1;
    }
    tree
}

/// One audio stream of a process as the sound server lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessStream {
    pub pid: u32,
    /// `node.name` (else `media.name`): which of the process's streams it is.
    pub node: String,
    /// The sink it plays on / the source it records from, by name (`#<index>` when unlisted).
    pub device: String,
    pub capture: bool,
}

fn streams_in(
    listing: &str,
    device_key: &str,
    capture: bool,
    pids: &[u32],
    names: &[(String, String)],
    clients: &[(String, u32)],
) -> Vec<ProcessStream> {
    listing
        .split("{\"index\":")
        .skip(1)
        .filter_map(|object| {
            let pid = object_pid(object, clients)?;
            if !pids.contains(&pid) {
                return None;
            }
            let index = field(object, device_key).unwrap_or("?");
            if index == UNLINKED {
                return None;
            }
            // A device not listed a moment later is gone (the tap's sink removed as the stream
            // ends, between the two listings): it records nothing. Every device that exists, the
            // desktop's included, is listed and named.
            let device = names.iter().find(|(i, _)| i == index)?.1.clone();
            let node = field(object, "node.name").or_else(|| field(object, "media.name")).unwrap_or("?").to_string();
            Some(ProcessStream { pid, node, device, capture })
        })
        .collect()
}

/// Every linked stream of the processes `pids`, playback and capture (read-only `pactl`).
pub fn streams_of_tree(pids: &[u32]) -> Result<Vec<ProcessStream>> {
    let sinks = pactl(&["-f", "json", "list", "sink-inputs"])?;
    let sources = pactl(&["-f", "json", "list", "source-outputs"])?;
    let clients = client_pids()?;
    let mut all = streams_in(&sinks, "sink", false, pids, &names("sinks")?, &clients);
    all.extend(streams_in(&sources, "source", true, pids, &names("sources")?, &clients));
    Ok(all)
}

/// While a self-test's app runs: a thread that looks every 200 ms at where the audio streams of
/// the app **and every process it started** (its headless peers) sit, and keeps each one on a
/// device `allowed` refuses (a sink, or a source such as a monitor). Read-only (`pactl`); the
/// test fails on what it kept. The streams a test makes open and close in less than the
/// interval only by accident: what it guards against are the streams a session holds (the
/// microphone, the output, the echo canceller's system-wide reference; audit 2, C-15).
pub struct StreamGuard {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<GuardReport>>,
}

/// What a [`StreamGuard`] saw.
#[derive(Debug, Default)]
pub struct GuardReport {
    /// Looks taken.
    pub looks: u32,
    /// Streams of the tree seen at least once (each once).
    pub streams: Vec<ProcessStream>,
    /// The ones on a device the test doesn't own (each once).
    pub violations: Vec<ProcessStream>,
    /// A look that failed (`pactl` missing): the guard saw nothing.
    pub error: Option<String>,
}

/// What a guard's extra look returns: each stream (or link) it found, and whether the test owns
/// it.
pub type Looked = Result<Vec<(ProcessStream, bool)>>;

impl StreamGuard {
    pub fn start(root: u32, allowed: impl Fn(&ProcessStream) -> bool + Send + 'static) -> StreamGuard {
        Self::start_with(root, allowed, || Ok(Vec::new()))
    }

    /// [`Self::start`], with `extra` run at every look as well: the voice tests' parents list the
    /// links into the stream-audio tap's capture sink there (an app's sound being captured is a
    /// link, not a stream of the app: in "All apps" the tap links every app on the desktop).
    pub fn start_with(
        root: u32,
        allowed: impl Fn(&ProcessStream) -> bool + Send + 'static,
        extra: impl Fn() -> Looked + Send + 'static,
    ) -> StreamGuard {
        use std::sync::atomic::Ordering;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = stop.clone();
        let thread = std::thread::Builder::new()
            .name("audio-guard".into())
            .spawn(move || {
                let mut report = GuardReport::default();
                loop {
                    let done = stop_thread.load(Ordering::Acquire);
                    let looked = streams_of_tree(&process_tree(root))
                        .map(|streams| streams.into_iter().map(|s| { let ok = allowed(&s); (s, ok) }).collect::<Vec<_>>())
                        .and_then(|mut all| {
                            all.extend(extra()?);
                            Ok(all)
                        });
                    match looked {
                        Ok(streams) => {
                            report.looks += 1;
                            for (s, ok) in streams {
                                if !ok && !report.violations.contains(&s) {
                                    report.violations.push(s.clone());
                                }
                                if !report.streams.contains(&s) {
                                    report.streams.push(s);
                                }
                            }
                        }
                        Err(e) => {
                            report.error = Some(format!("{e:#}"));
                            break;
                        }
                    }
                    if done {
                        break;
                    }
                    std::thread::park_timeout(std::time::Duration::from_millis(200));
                }
                report
            })
            .ok();
        StreamGuard { stop, thread }
    }

    /// Stop looking (one last look first) and say what was seen.
    pub fn finish(mut self) -> GuardReport {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        match self.thread.take() {
            Some(t) => {
                t.thread().unpark();
                t.join().unwrap_or_default()
            }
            None => GuardReport { error: Some("the guard's thread didn't start".into()), ..GuardReport::default() },
        }
    }
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

/// Whether `device` (a sink, or a monitor source) is a null sink this process or a process it
/// started made: `decibell-selftest-<pid>…` ([`NullSink::load`]'s names) with `<pid>` one of
/// them now. A check's child makes some of its own (`-plug`, `-mic`), named by its own pid.
pub fn made_by_this_test(device: &str) -> bool {
    let Some(rest) = device.strip_prefix("decibell-selftest-") else { return false };
    let digits = rest.find(|c: char| !c.is_ascii_digit()).map_or(rest, |end| &rest[..end]);
    let Ok(pid) = digits.parse::<u32>() else { return false };
    pid == std::process::id() || process_tree(std::process::id()).contains(&pid)
}

/// The stream-audio tap's capture sink (the core's, `capture_audio_pipewire`): a stream of a
/// test's app may record it; what is linked into it is the voice tests' parents' to check.
pub fn is_stream_audio_tap(device: &str) -> bool {
    device.starts_with("decibell_capture")
}

/// Whether the sound server answers here (Linux with `pactl`): where it doesn't, no test plays
/// anything on it and nothing can be guarded.
pub fn guard_available() -> bool {
    cfg!(target_os = "linux") && pactl(&["info"]).is_ok()
}

impl StreamGuard {
    /// The guard the self-test runner keeps around every test (`run_selftests`): every audio
    /// stream of this process and of every process it starts (a check's app, its headless peers,
    /// a test's own players and recorders) sits on a null sink of the test's processes, or
    /// records the stream-audio tap, for the whole test: never on the desktop's devices.
    pub fn for_selftest() -> StreamGuard {
        StreamGuard::start(std::process::id(), |s| made_by_this_test(&s.device) || is_stream_audio_tap(&s.device))
    }
}

impl GuardReport {
    /// The guard's verdict: a line for the log, or the error naming each stream it saw on a
    /// device the test doesn't own.
    pub fn verdict(&self) -> Result<String> {
        if let Some(e) = &self.error {
            bail!("the audio guard couldn't look at the streams: {e}");
        }
        if !self.violations.is_empty() {
            let named: Vec<String> = self
                .violations
                .iter()
                .map(|v| format!("pid {} ({}) {} {}", v.pid, v.node, if v.capture { "recorded" } else { "played on" }, v.device))
                .collect();
            bail!("{} audio stream(s) sat on a device that isn't this test's: {}", self.violations.len(), named.join("; "));
        }
        let captures = self.streams.iter().filter(|s| s.capture).count();
        Ok(format!(
            "audio guard: {} looks; {captures} capture and {} playback stream(s), all on this test's sinks",
            self.looks,
            self.streams.len() - captures
        ))
    }
}

/// The names of this process's threads (`/proc/self/task/*/comm`; empty off Linux).
pub fn thread_names() -> Vec<String> {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else { return Vec::new() };
    tasks
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
        .map(|name| name.trim().to_string())
        .collect()
}

/// A thread whose name starts with `prefix` exists (Linux keeps 15 bytes of a thread's name:
/// `decibell-audio-devices` reads `decibell-audio-`).
pub fn has_thread(prefix: &str) -> bool {
    let prefix = &prefix[..prefix.len().min(15)];
    thread_names().iter().any(|name| name.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_owns_the_sinks_its_processes_made_and_no_other() {
        let me = std::process::id();
        assert!(made_by_this_test(&format!("decibell-selftest-{me}")));
        assert!(made_by_this_test(&format!("decibell-selftest-{me}.monitor")));
        assert!(made_by_this_test(&format!("decibell-selftest-{me}-plug.monitor")));
        // A child's own sink.
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        let childs = made_by_this_test(&format!("decibell-selftest-{}-mic", child.id()));
        let _ = child.kill();
        let _ = child.wait();
        if cfg!(target_os = "linux") {
            assert!(childs, "a sink of a process the test started is the test's");
        }
        // The desktop's, another process's (init is nobody's child), a name without a pid.
        assert!(!made_by_this_test("alsa_output.pci-0000_00_1f.3.analog-stereo"));
        assert!(!made_by_this_test("alsa_output.pci-0000_00_1f.3.analog-stereo.monitor"));
        assert!(!made_by_this_test("decibell-selftest-1"));
        assert!(!made_by_this_test("decibell-selftest-"));
        assert!(!made_by_this_test(&format!("my-decibell-selftest-{me}")));
        assert!(is_stream_audio_tap("decibell_capture") && !is_stream_audio_tap("alsa_output.usb"));
    }

    #[test]
    fn a_stream_on_the_desktops_device_fails_the_guard() {
        let stream = |device: &str, capture| ProcessStream { pid: 7, node: "decibell".into(), device: device.into(), capture };
        let ours = stream(&format!("decibell-selftest-{}", std::process::id()), false);
        let clean = GuardReport { looks: 3, streams: vec![ours.clone()], ..GuardReport::default() };
        assert!(clean.verdict().is_ok_and(|line| line.contains("0 capture and 1 playback")));
        let desktop = stream("alsa_input.usb-mic", true);
        let caught = GuardReport { looks: 3, streams: vec![ours, desktop.clone()], violations: vec![desktop], error: None };
        let error = format!("{:#}", caught.verdict().unwrap_err());
        assert!(error.contains("recorded alsa_input.usb-mic"), "{error}");
        let blind = GuardReport { error: Some("no pactl".into()), ..GuardReport::default() };
        assert!(blind.verdict().is_err(), "a guard that saw nothing is not a pass");
    }

    #[test]
    fn a_process_streams_are_found_by_pid_and_named() {
        let listing = r#"[{"index":3787,"driver":"PipeWire","client":"112","sink":54,"corked":true,"properties":{"application.name":"Firefox","application.process.id":"2051","node.name":"Firefox"}},{"index":3790,"client":"115","sink":812,"properties":{"application.process.id":"777"}},{"index":3791,"client":"115","sink":54,"properties":{"application.process.id":"777"}}]"#;
        let names = vec![("54".to_string(), "speakers".to_string()), ("812".to_string(), "null".to_string())];
        assert_eq!(targets(listing, "sink", 777, &names, &[]), vec!["null".to_string(), "speakers".to_string()]);
        assert_eq!(targets(listing, "sink", 2051, &names, &[]), vec!["speakers".to_string()]);
        assert!(targets(listing, "sink", 1, &names, &[]).is_empty());
        assert!(targets("[]", "sink", 777, &names, &[]).is_empty());
        // A stream opened a moment ago has no device yet.
        let opening = r#"[{"index":9,"sink":4294967295,"properties":{"application.process.id":"777"}}]"#;
        assert_eq!(split_unlinked(targets(opening, "sink", 777, &names, &[])), (Vec::new(), 1));
        assert_eq!(split_unlinked(targets(listing, "sink", 777, &names, &[])).1, 0);
    }

    #[test]
    fn a_process_tree_streams_are_named_and_unlinked_ones_skipped() {
        // As pipewire-pulse lists them: the echo canceller's PipeWire-native loopback on a sink's
        // monitor names only its client (`client.id`, no process id), a pulse client's capture
        // its process.
        let listing = r#"[{"index":1,"source":60,"client":11226,"properties":{"node.name":"decibell-aec-loopback","media.name":"decibell-aec-loopback","client.id":"232"}},{"index":2,"source":61,"properties":{"application.process.id":"778","media.name":"mic"}},{"index":3,"source":4294967295,"properties":{"application.process.id":"777"}},{"index":4,"source":60,"properties":{"application.process.id":"9"}}]"#;
        let names = vec![("60".to_string(), "speakers.monitor".to_string()), ("61".to_string(), "decibell-selftest-1.monitor".to_string())];
        let clients = vec![("11226".to_string(), 777u32), ("232".to_string(), 9u32)];
        let stream = |pid, node: &str, device: &str| ProcessStream { pid, node: node.into(), device: device.into(), capture: true };
        assert_eq!(
            streams_in(listing, "source", true, &[777, 778], &names, &clients),
            vec![stream(777, "decibell-aec-loopback", "speakers.monitor"), stream(778, "mic", "decibell-selftest-1.monitor")]
        );
        // Without the clients' list the native stream is nobody's: what the old check by process id saw.
        assert_eq!(streams_in(listing, "source", true, &[777, 778], &names, &[]), vec![stream(778, "mic", "decibell-selftest-1.monitor")]);
        assert_eq!(targets(listing, "source", 777, &names, &clients), vec!["speakers.monitor".to_string(), "#4294967295".to_string()]);
        assert!(streams_in(listing, "source", true, &[5], &names, &clients).is_empty());
        // A source gone between the two listings (no name for its index) records nothing.
        let gone = r#"[{"index":7,"source":99,"properties":{"application.process.id":"778","media.name":"mic"}}]"#;
        assert!(streams_in(gone, "source", true, &[778], &names, &clients).is_empty());
        // This process heads its own tree; a child it starts is in it.
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        let tree = process_tree(std::process::id());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(tree[0], std::process::id());
        if cfg!(target_os = "linux") {
            assert!(tree.contains(&child.id()), "the child {} is in {tree:?}", child.id());
        }
    }
}
