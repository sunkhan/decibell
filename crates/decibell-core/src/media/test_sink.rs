//! Unit tests that need a sound server: a PipeWire / PulseAudio **null sink**
//! the test makes (`pactl load-module module-null-sink`) and removes by its
//! module id, so nothing is ever heard and the desktop's own devices (its
//! default sink, source and their monitors) are never opened. The default
//! devices are read before and after and must not have moved. Without
//! `pactl` (CI, a sandbox) [`TestSink::load`] says so and the test skips.

use std::process::Command;
use std::time::{Duration, Instant};

fn pactl(args: &[&str]) -> Option<String> {
    let out = Command::new("pactl").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn defaults() -> Option<(String, String)> {
    Some((pactl(&["get-default-sink"])?.trim().to_string(), pactl(&["get-default-source"])?.trim().to_string()))
}

fn listed(kind: &str, name: &str) -> bool {
    pactl(&["list", "short", kind]).is_some_and(|l| l.lines().any(|line| line.split('\t').nth(1) == Some(name)))
}

pub(crate) struct TestSink {
    name: String,
    module: Option<String>,
    defaults: (String, String),
}

impl TestSink {
    /// `decibell-core-test-<pid>-<tag>`, listed (with its monitor) before
    /// this returns; None (printed) without a sound server.
    pub(crate) fn load(tag: &str) -> Option<TestSink> {
        Self::load_named(&format!("decibell-core-test-{}-{tag}", std::process::id()))
    }

    /// One named `name` (a test's sink again after it was unloaded).
    pub(crate) fn load_named(name: &str) -> Option<TestSink> {
        assert!(name.starts_with("decibell-core-test-"), "a test's sink is named decibell-core-test-*");
        let Some(before) = defaults() else {
            eprintln!("skipped: no pactl / sound server");
            return None;
        };
        let name = name.to_string();
        let module = pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={name}"),
            "rate=48000",
            "channels=2",
            &format!("sink_properties=device.description={name}"),
        ])?
        .trim()
        .to_string();
        let sink = TestSink { name, module: Some(module), defaults: before };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !(listed("sinks", &sink.name) && listed("sources", &format!("{}.monitor", sink.name))) {
            assert!(Instant::now() < deadline, "the null sink {} never appeared", sink.name);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(defaults().as_ref(), Some(&sink.defaults), "loading a null sink moved the default devices");
        Some(sink)
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Unload it now (a test of what happens when a sink goes away).
    pub(crate) fn unload(&mut self) {
        if let Some(module) = self.module.take() {
            let _ = pactl(&["unload-module", &module]);
            assert_eq!(defaults().as_ref(), Some(&self.defaults), "the default devices moved while {} existed", self.name);
        }
    }
}

impl Drop for TestSink {
    fn drop(&mut self) {
        if let Some(module) = self.module.take() {
            let _ = pactl(&["unload-module", &module]);
        }
    }
}

/// Every capture stream of this process and the source it records, by name
/// (read-only `pactl`): what the tests assert never names a desktop device.
/// A PipeWire-native stream (the loopback) is listed with its client only, not
/// its process: matched through the clients' list.
pub(crate) fn own_capture_sources() -> Vec<(String, String)> {
    // Numbers may be listed as strings.
    let num = |v: &serde_json::Value| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()));
    let json = |args: &[&str]| -> Vec<serde_json::Value> {
        pactl(args).and_then(|l| serde_json::from_str::<Vec<serde_json::Value>>(&l).ok()).unwrap_or_default()
    };
    let pid = std::process::id().to_string();
    // A stream's `client` is the client's `index` (pipewire-pulse's numbering;
    // its `client.id` property is the PipeWire object id, another number).
    let our_clients: Vec<u64> = json(&["-f", "json", "list", "clients"])
        .iter()
        .filter(|c| {
            let p = &c["properties"];
            p["pipewire.sec.pid"].as_str().or(p["application.process.id"].as_str()) == Some(pid.as_str())
        })
        .filter_map(|c| num(&c["index"]))
        .collect();
    let Some(sources) = pactl(&["list", "short", "sources"]) else { return Vec::new() };
    json(&["-f", "json", "list", "source-outputs"])
        .iter()
        .filter(|o| {
            let p = &o["properties"];
            p["application.process.id"].as_str() == Some(pid.as_str()) || num(&o["client"]).is_some_and(|c| our_clients.contains(&c))
        })
        .map(|o| {
            let index = num(&o["source"]).map(|i| i.to_string()).unwrap_or_default();
            let source = sources
                .lines()
                .find_map(|l| {
                    let mut cols = l.split('\t');
                    (cols.next() == Some(index.as_str())).then(|| cols.next().unwrap_or("").to_string())
                })
                .unwrap_or_else(|| format!("#{index}"));
            (o["properties"]["node.name"].as_str().unwrap_or("?").to_string(), source)
        })
        .collect()
}
