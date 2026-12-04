//! Self-tests of staying signed in and of several devices (`docs/FEATURES.md` §1.3, §1.4),
//! against the local test stack. Each registers throwaway accounts with `decibell-headless`
//! (`register`; every process signs up from a loopback address of its own, so central's
//! per-address sign-up bucket doesn't run dry), runs this app in a child (`--check <name>`, its
//! own profile, no `--login`: the check signs in by the model's action, the form is
//! `auth-typed`'s) and drives the account's other devices with more headless clients. Nothing
//! touches the stack's seeded accounts.
//!
//! - `accounts-resume`: the app reaches central through a loopback TCP proxy of the test's; the
//!   test cuts every connection and refuses new ones, the peer DMs us meanwhile, the proxy comes
//!   back: the app signs in again by its resume token (its device's password sign-in time is
//!   unchanged; the proxy saw the reconnect) and the open conversation shows the DM that came while
//!   it was away.
//! - `accounts-signed-out-restart`: the app signs in (saved sign-in), quits; another device signs
//!   it out; the app started again on its profile lands on the sign-in page with Electron's notice
//!   and its saved sign-in is gone.
//! - `accounts-device-limit`: eight headless devices of the account online: the app's sign-in is
//!   refused with central's text under the form; one leaves and the app signs in; then, while the
//!   proxy holds the app off, a ninth device takes the slot: the app's reconnect is refused and the
//!   "Can't reconnect" toast says why.
//! - `accounts-copied-install`: a copy of the install (the same device id) signs in: central replaces
//!   the app's connection (`SESSION_CLOSED {REPLACED}`), the core takes a new id and signs in again
//!   as a device of its own; the app shows nothing (the renderer has no handler either).
//! - `accounts-own-profile-sync`: the app renames the account and sets a picture, the other device
//!   follows; the other device renames it and sets another, the app follows.
//! - `accounts-revoked-community`: central cut off from the app by the proxy, another device signs
//!   the app's device out: its community closes the session at central's next heartbeat answer and
//!   refuses the token after; central back, the resume is refused and the page says why.
//! - `accounts-community-cert`: an unlisted community of the test's own (below): its invite card's
//!   Join (in a DM from its owner) joins; restarted with a certificate central doesn't vouch for,
//!   the card's Join opens the prompt; Cancel stays out; Trust runs the join again, which joins.
//! - `accounts-second-device`: a headless second device of the account sets a status, a custom
//!   status and friends-only DMs, DMs a friend, asks for a friendship and joins a public
//!   community; the app follows each (own presence, settings, the DM list, the friend list, the
//!   server bar), then the device leaves the community again.
//! - `accounts-resume-communities` (audit 2, A-20): two communities of the test's own; one stops
//!   (its tile says it can't reach it), central's link is cut, another device renames the account,
//!   central comes back: the live community takes the new name in place on the same session (the
//!   resume's fresh token reached it as SESSION_TOKEN_UPDATE), and the stopped one, started again,
//!   signs in under the new name (its reconnect used the fresh token).
//! - `accounts-central-cert` (audit 2, A-5): signed in through the proxy, which then sends new
//!   connections to a TLS relay of the test's (`socat`, a certificate of its own, relaying to the
//!   stack's central): the reconnect meets another certificate, the re-trust prompt opens and the
//!   banner says why, and the core stops trying (the proxy sees no new connection); Cancel keeps
//!   the banner, its Review opens the prompt again; Trust reconnects and signs in.
//! - `accounts-resume-presence` (audit 2, A-8): the app watches a peer set to Do Not Disturb (its
//!   DM open); central cut off by the proxy, the status goes stale; back, the resume's sign-in
//!   re-sends the watch set and the peer shows Do Not Disturb again.
//! - `accounts-logout-offline` (audit 2, A-1, A-4): Log Out while the proxy has central cut off
//!   ("Reconnecting..." showing): the sign-in page says the device stays on the account's list, and
//!   another device sees it there; back online, the next sign-in shows no banner and a DM
//!   conversation's history loads.
//! - `accounts-community-stale-token` (audit 2, V-1): the test's own community drops while the
//!   proxy cuts central off, and its reconnect is refused for its token (the core's test-only seam
//!   `DECIBELL_TEST_STALE_TOKEN_FILE` presents a broken copy of the token once: the community's
//!   "Invalid token.", `auth`, what an expired token gets after a long sleep): no toast, the
//!   membership kept, the tile says it waits for a fresh sign-in; central back, the resume's token
//!   gets it in by itself; signed out and in again, the membership is still listed.
//! - `accounts-community-unreachable` (audit 2, A-13): the test's own community, down when the app
//!   signs in: its tile says it can't reach it and the core keeps trying; back up, a click on the
//!   tile gets in at once; restarted with a certificate central doesn't vouch for, the next sign-in
//!   opens the re-trust prompt by itself: Cancel leaves the tile saying so, its click asks again,
//!   Trust gets in.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher as _, Hasher as _};
use std::io::BufRead as _;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use decibell_harness::proxy::Proxy;
use decibell_harness::{SelfTest, TestCx};
use decibell_model::live::friends::FriendStatus;
use decibell_model::live::presence::OwnStatus;
use decibell_model::stores::toasts::Severity;
use decibell_model::{Uid, actions};
use gpui::{App, SharedString};

use crate::probes;
use crate::selftests::{Profile, Stack, click_probe, model, stack, wait_for};

const MARK: &str = "ACCOUNTS-MARK";
const CHILD_LIMIT: Duration = Duration::from_secs(240);

pub fn selftests() -> Vec<SelfTest> {
    vec![
        SelfTest {
            name: "accounts-resume",
            about: "central cut by a proxy and back: the app signs in again by its resume token (no password) and the open conversation catches up",
            run: |cx| Box::pin(resume(cx)),
        },
        SelfTest {
            name: "accounts-signed-out-restart",
            about: "a device signed out by another, started again: the sign-in page with the notice, its saved sign-in gone",
            run: |cx| Box::pin(signed_out_restart(cx)),
        },
        SelfTest {
            name: "accounts-device-limit",
            about: "eight devices online: the ninth sign-in refused under the form; as a reconnect, the \"Can't reconnect\" toast",
            run: |cx| Box::pin(device_limit(cx)),
        },
        SelfTest {
            name: "accounts-copied-install",
            about: "a copy of the install (its device id) signs in: the app is replaced, takes a new id and signs in again as a device of its own, nothing shown",
            run: |cx| Box::pin(copied_install(cx)),
        },
        SelfTest {
            name: "accounts-own-profile-sync",
            about: "our rename and picture from the app reach the account's other device, and the other device's reach the app",
            run: |cx| Box::pin(own_profile_sync(cx)),
        },
        SelfTest {
            name: "accounts-revoked-community",
            about: "a device signed out while central can't reach it: its community closes the session at central's next heartbeat answer and refuses it; back on central, the sign-in page says why",
            run: |cx| Box::pin(revoked_community(cx)),
        },
        SelfTest {
            name: "accounts-community-cert",
            about: "an unlisted community of the test's own: its invite card's Join (a DM from its owner) joins; restarted with a certificate central doesn't vouch for, the Join opens \"Certificate changed\"; Cancel stays out; Trust runs the join again, which joins",
            run: |cx| Box::pin(community_cert(cx)),
        },
        SelfTest {
            name: "accounts-second-device",
            about: "another device of the account changes status, custom status, friends-only, DMs, asks a friend, joins a community: the app follows each",
            run: |cx| Box::pin(second_device(cx)),
        },
        SelfTest {
            name: "accounts-resume-communities",
            about: "(audit 2, A-20) two communities of the test's own, one of them down, when central's link is cut; the account is renamed on another device meanwhile: after the resume the live one takes the new name in place (the fresh token reached it: same session), and the one that was down, back up, signs in with the fresh token (the new name)",
            run: |cx| Box::pin(resume_communities(cx)),
        },
        SelfTest {
            name: "accounts-central-cert",
            about: "(audit 2, A-5) central's certificate changes while signed in (the proxy moves the app to a TLS relay of the test's with another certificate): \"Certificate changed\" opens and the banner says why, no retries behind it; Cancel keeps the banner, its Review asks again; Trust reconnects",
            run: |cx| Box::pin(central_cert(cx)),
        },
        SelfTest {
            name: "accounts-resume-presence",
            about: "(audit 2, A-8) a watched peer's status (Do Not Disturb) goes stale while central is cut off and comes back with the resume, no click needed",
            run: |cx| Box::pin(resume_presence(cx)),
        },
        SelfTest {
            name: "accounts-logout-offline",
            about: "(audit 2, A-1, A-4) Log Out while central's link is cut (\"Reconnecting...\" showing): the sign-in page says this device stays on the account's list (another device sees it there); back online, the next sign-in shows no banner and a DM conversation's history loads",
            run: |cx| Box::pin(logout_offline(cx)),
        },
        SelfTest {
            name: "accounts-community-stale-token",
            about: "(audit 2, V-1) a community of the test's own drops while central's link is cut, and its reconnect is refused for its token (a test-only seam presents a broken copy once: what an expired token gets): no toast, nothing dropped, the tile waits for a fresh sign-in; central back, the resume's token gets it in; a new sign-in still lists the membership",
            run: |cx| Box::pin(community_stale_token(cx)),
        },
        SelfTest {
            name: "accounts-community-unreachable",
            about: "(audit 2, A-13) a community of the test's own, down when the account signs in: its tile says it can't reach it and keeps trying; back up, a click on the tile gets in at once; restarted with a certificate central doesn't vouch for, the next sign-in opens \"Certificate changed\": Cancel leaves the tile saying so, its click asks again, Trust gets in",
            run: |cx| Box::pin(community_unreachable(cx)),
        },
    ]
    .into_iter()
    .chain(bar::selftests())
    .collect()
}

pub fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "accounts-resume", about: "(in the app) resume after a cut", run: |cx| Box::pin(check_resume(cx)) },
        SelfTest {
            name: "accounts-signed-out-restart",
            about: "(in the app) a signed-out device, restarted",
            run: |cx| Box::pin(check_signed_out_restart(cx)),
        },
        SelfTest { name: "accounts-device-limit", about: "(in the app) the device limit", run: |cx| Box::pin(check_device_limit(cx)) },
        SelfTest { name: "accounts-second-device", about: "(in the app) another device's changes", run: |cx| Box::pin(check_second_device(cx)) },
        SelfTest { name: "accounts-copied-install", about: "(in the app) replaced by a copy", run: |cx| Box::pin(check_copied_install(cx)) },
        SelfTest { name: "accounts-own-profile-sync", about: "(in the app) own rename and picture", run: |cx| Box::pin(check_own_profile_sync(cx)) },
        SelfTest { name: "accounts-revoked-community", about: "(in the app) revoked at the community", run: |cx| Box::pin(check_revoked_community(cx)) },
        SelfTest { name: "accounts-community-cert", about: "(in the app) a community's certificate", run: |cx| Box::pin(check_community_cert(cx)) },
        SelfTest { name: "accounts-logout-offline", about: "(in the app) Log Out while central is cut off", run: |cx| Box::pin(check_logout_offline(cx)) },
        SelfTest { name: "accounts-resume-presence", about: "(in the app) statuses after a resume", run: |cx| Box::pin(check_resume_presence(cx)) },
        SelfTest { name: "accounts-central-cert", about: "(in the app) central's certificate changes while signed in", run: |cx| Box::pin(check_central_cert(cx)) },
        SelfTest {
            name: "accounts-resume-communities",
            about: "(in the app) a resume with one community down and a rename meanwhile",
            run: |cx| Box::pin(check_resume_communities(cx)),
        },
        SelfTest {
            name: "accounts-community-stale-token",
            about: "(in the app) a community reconnect refused for its token while central is cut off",
            run: |cx| Box::pin(check_community_stale_token(cx)),
        },
        SelfTest {
            name: "accounts-community-unreachable",
            about: "(in the app) a community down or re-keyed at sign-in",
            run: |cx| Box::pin(check_community_unreachable(cx)),
        },
    ]
    .into_iter()
    .chain(bar::checks())
    .collect()
}

// ── Shared pieces ────────────────────────────────────────────────────────────────────────────

fn random_hex(n: usize) -> String {
    let mut h = RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    h.write_u32(std::process::id());
    let a = h.finish();
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(a);
    format!("{a:016x}{:016x}", h2.finish())[..n].to_string()
}

fn env(key: &str) -> Result<String> {
    std::env::var(key).with_context(|| format!("{key} is not set"))
}

fn mark(what: impl std::fmt::Display) {
    println!("{MARK} {what}");
}

fn phase() -> u32 {
    std::env::var("DECIBELL_CHECK_PHASE").ok().and_then(|p| p.parse().ok()).unwrap_or(1)
}

/// `decibell-headless`, built next to this binary.
fn headless_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let candidate = exe.parent()?.join("decibell-headless");
    candidate.exists().then_some(candidate)
}

/// Lines of a child process, gathered by a thread per stream.
fn gather(child: &mut std::process::Child, label: &str) -> Arc<Mutex<Vec<String>>> {
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let streams: [(Option<Box<dyn std::io::Read + Send>>, &str); 2] = [
        (child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>), ""),
        (child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>), "stderr: "),
    ];
    for (stream, tag) in streams {
        let Some(stream) = stream else { continue };
        let (lines, tag) = (lines.clone(), tag.to_string());
        std::thread::Builder::new()
            .name(format!("accounts-{label}-pipe"))
            .spawn(move || {
                for line in std::io::BufReader::new(stream).lines().map_while(Result::ok) {
                    lines.lock().unwrap_or_else(|e| e.into_inner()).push(format!("{tag}{line}"));
                }
            })
            .ok();
    }
    lines
}

/// This app in a child process running `check`.
struct App1 {
    name: String,
    child: std::process::Child,
    lines: Arc<Mutex<Vec<String>>>,
    started: Instant,
}

impl App1 {
    fn spawn(check: &str, central: &str, stack: &Stack, profile: &Path, env: &[(&str, String)]) -> Result<App1> {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("--check")
            .arg(check)
            .env("DECIBELL_USER_DATA_DIR", profile)
            .env("DECIBELL_CENTRAL", central)
            .env("DECIBELL_DEV_PASSWORD", &stack.password)
            .env("DECIBELL_TEST_PROBES", "1")
            .env_remove("DECIBELL_PERF")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().context("starting the app")?;
        let lines = gather(&mut child, "app");
        Ok(App1 { name: check.to_string(), child, lines, started: Instant::now() })
    }

    /// The value after `MARK <key> ` once the child printed it.
    async fn wait_mark(&mut self, cx: &TestCx, key: &str, limit: Duration) -> Result<String> {
        let needle = format!("{MARK} {key}");
        let started = Instant::now();
        loop {
            let found = self.lines.lock().unwrap_or_else(|e| e.into_inner()).iter().find_map(|l| {
                l.strip_prefix(&needle).filter(|rest| rest.is_empty() || rest.starts_with(' ')).map(|rest| rest.trim().to_string())
            });
            if let Some(value) = found {
                return Ok(value);
            }
            if let Some(status) = self.child.try_wait()? {
                self.relay(cx, true);
                bail!("{} ended ({status}) before {key}", self.name);
            }
            if started.elapsed() > limit {
                self.relay(cx, true);
                bail!("{}: no {key} after {} s", self.name, limit.as_secs());
            }
            cx.sleep(Duration::from_millis(100)).await;
        }
    }

    fn relay(&self, cx: &TestCx, errors: bool) {
        let lines = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        for line in lines.iter().filter(|l| !l.starts_with("stderr: ") && !l.starts_with("selftest:") && !l.starts_with(MARK)) {
            cx.log(format_args!("│ {line}"));
        }
        if errors {
            let stderr: Vec<&String> = lines.iter().filter(|l| l.starts_with("stderr: ")).collect();
            for line in stderr.iter().rev().take(16).rev() {
                cx.log(format_args!("│ {line}"));
            }
        }
    }

    async fn finish(mut self, cx: &TestCx) -> Result<()> {
        loop {
            if let Some(status) = self.child.try_wait()? {
                self.relay(cx, !status.success());
                ensure!(status.success(), "{} failed in the app ({status}, after {:.1} s)", self.name, self.started.elapsed().as_secs_f64());
                return Ok(());
            }
            if self.started.elapsed() > CHILD_LIMIT {
                let _ = self.child.kill();
                self.relay(cx, true);
                bail!("{} still running after {} s: killed", self.name, CHILD_LIMIT.as_secs());
            }
            cx.sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for App1 {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A `decibell-headless` script: another device, or a helper. Its profile lives as long as it.
struct Headless {
    label: String,
    child: std::process::Child,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
    _profile: Profile,
}

impl Headless {
    fn start(label: &str, central: &str, steps: &[&str]) -> Result<Headless> {
        Self::start_prepared(label, central, steps, |_| Ok(()))
    }

    /// [`Headless::start`] with `prepare` run on the fresh profile first (a copied config).
    fn start_prepared(label: &str, central: &str, steps: &[&str], prepare: impl FnOnce(&Path) -> Result<()>) -> Result<Headless> {
        let exe = headless_exe().context("decibell-headless is not built next to this binary")?;
        let profile = Profile::new(&format!("accounts-{label}-{}", random_hex(6)))?;
        prepare(&profile.0)?;
        let mut child = Command::new(exe)
            .arg("--user-data-dir")
            .arg(&profile.0)
            .arg("--timeout")
            .arg("120")
            .args(steps)
            .env("DECIBELL_CENTRAL", central)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("starting decibell-headless")?;
        let stdout = child.stdout.take().expect("piped");
        let (tx, lines) = mpsc::channel();
        std::thread::Builder::new().name(format!("accounts-{label}")).spawn(move || {
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        })?;
        Ok(Headless { label: label.to_string(), child, lines, seen: Vec::new(), _profile: profile })
    }

    /// Until a line starting with `prefix` (FAILED fails); returns it.
    async fn line(&mut self, cx: &TestCx, prefix: &str, limit: Duration) -> Result<String> {
        let started = Instant::now();
        loop {
            while let Ok(line) = self.lines.try_recv() {
                self.seen.push(line.clone());
                if line.starts_with("FAILED") {
                    bail!("{}: {line}", self.label);
                }
                if line.starts_with(prefix) {
                    return Ok(line);
                }
            }
            ensure!(started.elapsed() < limit, "{} never printed {prefix:?} (it printed {:?})", self.label, self.seen);
            cx.sleep(Duration::from_millis(30)).await;
        }
    }

    async fn done(mut self, cx: &TestCx) -> Result<Vec<String>> {
        self.line(cx, "DONE", Duration::from_secs(150)).await?;
        let _ = self.child.wait();
        Ok(std::mem::take(&mut self.seen))
    }
}

impl Drop for Headless {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Sign `name` up (a headless client); central's sign-up bucket of a busy address is waited for.
async fn register(cx: &TestCx, central: &str, name: &str, password: &str) -> Result<()> {
    let started = Instant::now();
    loop {
        let client = Headless::start("register", central, &["register", name, password])?;
        match client.done(cx).await {
            Ok(_) => return Ok(()),
            Err(e) if e.to_string().contains("Too many sign-ups") && started.elapsed() < Duration::from_secs(300) => {
                cx.log("central's sign-up bucket is empty: waiting for a token");
                cx.sleep(Duration::from_secs(30)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

macro_rules! skip_unless_ready {
    ($cx:expr) => {
        match stack()? {
            None => {
                $cx.log("SKIP: the local stack is down (tools/dev/local-stack.sh up)");
                return Ok(());
            }
            Some(_) if headless_exe().is_none() => {
                $cx.log("SKIP: decibell-headless is not built next to this binary (cargo build --release -p decibell-model --features local-central --bin decibell-headless)");
                return Ok(());
            }
            Some(stack) => stack,
        }
    };
}

/// The core honours `DECIBELL_CENTRAL` in this build and it is loopback.
fn local_only() -> Result<()> {
    ensure!(
        decibell_model::core::DEVELOPMENT_BUILD,
        "this build ignores DECIBELL_CENTRAL (a release build without dev-local): refusing to talk to any server"
    );
    let central = env("DECIBELL_CENTRAL")?;
    let host = central.rsplit_once(':').map_or(central.as_str(), |(h, _)| h).trim_start_matches('[').trim_end_matches(']');
    let loopback = host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    ensure!(loopback, "DECIBELL_CENTRAL={central} is not loopback: refusing");
    Ok(())
}

/// Sign in by the model's action (the form itself is `auth-typed`'s) and wait for it.
async fn sign_in(cx: &TestCx, name: &str, password: &str) -> Result<()> {
    wait_for(cx, Duration::from_secs(20), "the core to boot", |cx| model(cx).auth.read(cx).booted).await?;
    let (n, p) = (name.to_string(), password.to_string());
    cx.update(move |_, cx| actions::auth::sign_in(n, p, cx))?;
    wait_for(cx, Duration::from_secs(30), "the sign-in", |cx| model(cx).auth.read(cx).is_authenticated).await?;
    Ok(())
}

async fn log_out(cx: &TestCx) -> Result<()> {
    cx.update(|_, cx| actions::auth::log_out(cx))?;
    wait_for(cx, Duration::from_secs(20), "the sign-out", |cx| !model(cx).auth.read(cx).is_authenticated).await?;
    Ok(())
}

/// This device's row of the account's list: (id, password sign-in time), loading the list.
async fn this_device(cx: &TestCx) -> Result<(i64, i64)> {
    // A fresh answer: forget what was loaded before.
    cx.update(|_, cx| {
        model(cx).live.devices.update(cx, |d, _| d.list = None);
        actions::devices::load(cx);
    })?;
    wait_for(cx, Duration::from_secs(15), "the device list", |cx| model(cx).live.devices.read(cx).list.is_some()).await?;
    cx.update(|_, cx| {
        let d = model(cx).live.devices.read(cx);
        d.list.as_ref().and_then(|l| l.iter().find(|d| d.current).map(|d| (d.id, d.signed_in_at)))
    })?
    .context("this device isn't in the account's list")
}

fn rows_of(cx: &App, peer: Uid) -> Vec<String> {
    model(cx).dm.list.read(cx).slice(peer).map_or(Vec::new(), |s| s.read(cx).rows().iter().filter(|m| m.id > 0).map(|m| m.content.to_string()).collect())
}

/// Throwaway names for a run: `<prefix><hex>`.
fn throwaway(prefix: &str) -> (String, String) {
    let tag = random_hex(8);
    (format!("{prefix}{tag}"), format!("pw-{}", random_hex(12)))
}

// ── accounts-resume (T2) ─────────────────────────────────────────────────────────────────────

async fn resume(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (a, password) = throwaway("ra");
    let b = format!("rb{}", &a[2..]);
    cx.log(format_args!("throwaway accounts {a} (the app) and {b} (the peer)"));
    register(&cx, &stack.central, &a, &password).await?;
    register(&cx, &stack.central, &b, &password).await?;
    let proxy = Proxy::start(&stack.central)?;
    cx.log(format_args!("the app reaches central through {}", proxy.addr));
    let profile = Profile::new("accounts-resume")?;
    let env = [("DECIBELL_TEST_ACCOUNT", a.clone()), ("DECIBELL_TEST_PEER", b.clone()), ("DECIBELL_TEST_PASSWORD", password.clone())];
    let mut app = App1::spawn("accounts-resume", &proxy.addr, &stack, &profile.0, &env)?;
    let uid = app.wait_mark(&cx, "uid", Duration::from_secs(60)).await?;
    let before = format!("before-{}", random_hex(6));
    let peer = Headless::start("peer", &stack.central, &["login-as", &b, &password, "wait", "logged-in", "dm-send", &format!("uid:{uid}"), &before, "idle", "1", "logout", "wait", "logged-out"])?;
    peer.done(&cx).await?;
    app.wait_mark(&cx, "open", Duration::from_secs(60)).await?;
    let accepted = proxy.accepted();
    proxy.cut();
    cx.log(format_args!("cut: {accepted} connection(s) through the proxy so far; new ones refused"));
    cx.sleep(Duration::from_secs(2)).await;
    let away = format!("away-{}", random_hex(6));
    let peer = Headless::start("peer", &stack.central, &["login-as", &b, &password, "wait", "logged-in", "dm-send", &format!("uid:{uid}"), &away, "idle", "1", "logout", "wait", "logged-out"])?;
    peer.done(&cx).await?;
    cx.log(format_args!("the peer sent {away:?} while the app was cut off; restoring the proxy"));
    proxy.restore();
    app.wait_mark(&cx, "caught-up", Duration::from_secs(120)).await?;
    ensure!(proxy.accepted() > accepted, "the app never connected again through the proxy");
    cx.log(format_args!("{} connection(s) through the proxy in all", proxy.accepted()));
    app.finish(&cx).await
}

async fn check_resume(cx: TestCx) -> Result<()> {
    local_only()?;
    let (a, b, password) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PEER")?, env("DECIBELL_TEST_PASSWORD")?);
    sign_in(&cx, &a, &password).await?;
    let (device, signed_in_at) = this_device(&cx).await?;
    let uid = cx.update(|_, cx| model(cx).auth.read(cx).uid)?;
    cx.log(format_args!("signed in as {a} (uid {uid}), device {device}, password sign-in at {signed_in_at}"));
    mark(format_args!("uid {uid}"));
    // The peer's first DM makes the conversation; open it (the DM view, as a click on its row).
    let b_name: SharedString = b.clone().into();
    wait_for(&cx, Duration::from_secs(60), "the peer's DM", move |cx| model(cx).dm.list.read(cx).conversations().any(|c| c.username == b_name))
        .await?;
    let peer = cx.update(|_, cx| model(cx).dm.list.read(cx).conversations().find(|c| *c.username == *b).map(|c| c.peer))?.context("gone")?;
    let name: SharedString = env("DECIBELL_TEST_PEER")?.into();
    cx.update(move |_, cx| {
        actions::dm::open_dm(peer, name, cx);
        actions::dm::open_history(peer, cx);
    })?;
    wait_for(&cx, Duration::from_secs(20), "the open conversation's history", move |cx| rows_of(cx, peer).iter().any(|t| t.starts_with("before-")))
        .await?;
    let epoch = cx.update(|_, cx| model(cx).dm.list.read(cx).resync_epoch())?;
    // A password sign-in would move the device's sign-in time: let a second pass first.
    cx.sleep(Duration::from_millis(1500)).await;
    mark("open");
    let t = wait_for(&cx, Duration::from_secs(120), "the DM sent while away, in the open conversation", move |cx| {
        rows_of(cx, peer).iter().any(|t| t.starts_with("away-"))
    })
    .await?;
    let resyncs = cx.update(|_, cx| model(cx).dm.list.read(cx).resync_epoch())? - epoch;
    ensure!(resyncs >= 1, "the DM arrived without a new sign-in (the cut didn't cut?)");
    let (device_after, signed_in_after) = this_device(&cx).await?;
    cx.log(format_args!(
        "signed in again ({resyncs} resync); the open conversation caught up {} ms after the cut began; device {device_after}, password sign-in at {signed_in_after}",
        t.as_millis()
    ));
    ensure!(device_after == device, "another device row: {device} → {device_after}");
    ensure!(signed_in_after == signed_in_at, "the device signed in by password again ({signed_in_at} → {signed_in_after}): not a resume");
    mark("caught-up");
    log_out(&cx).await
}

// ── accounts-signed-out-restart (T3) ─────────────────────────────────────────────────────────

async fn signed_out_restart(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (a, password) = throwaway("sa");
    cx.log(format_args!("throwaway account {a}"));
    register(&cx, &stack.central, &a, &password).await?;
    let profile = Profile::new("accounts-signed-out-restart")?;
    let env = |phase: u32| {
        [("DECIBELL_TEST_ACCOUNT", a.clone()), ("DECIBELL_TEST_PASSWORD", password.clone()), ("DECIBELL_CHECK_PHASE", phase.to_string())]
    };
    let mut first = App1::spawn("accounts-signed-out-restart", &stack.central, &stack, &profile.0, &env(1))?;
    let device = first.wait_mark(&cx, "device", Duration::from_secs(60)).await?;
    first.finish(&cx).await?;
    cx.log(format_args!("the app quit signed in (device {device}); another device signs it out"));
    let other = Headless::start(
        "other",
        &stack.central,
        &["login-as", &a, &password, "wait", "logged-in", "devices", "wait", "devices", "device-sign-out", &device, "idle", "2", "logout", "wait", "logged-out"],
    )?;
    other.done(&cx).await?;
    cx.log("signed out from the other device: starting the app again on its profile");
    App1::spawn("accounts-signed-out-restart", &stack.central, &stack, &profile.0, &env(2))?.finish(&cx).await
}

async fn check_signed_out_restart(cx: TestCx) -> Result<()> {
    local_only()?;
    let (a, password) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PASSWORD")?);
    if phase() == 1 {
        sign_in(&cx, &a, &password).await?;
        let saved = crate::selftests::saved_username().await?;
        ensure!(saved.as_deref() == Some(a.as_str()), "the sign-in wasn't saved ({saved:?})");
        let (device, _) = this_device(&cx).await?;
        cx.log(format_args!("signed in as {a}, saved; device {device}; quitting without signing out"));
        mark(format_args!("device {device}"));
        return Ok(());
    }
    // The saved sign-in is tried at start; central refuses it (`signed_out`).
    wait_for(&cx, Duration::from_secs(20), "the core to boot", |cx| model(cx).auth.read(cx).booted).await?;
    let notice = "You were signed out on this device. Sign in again to keep using it here.";
    wait_for(&cx, Duration::from_secs(30), "the sign-in page's notice", |cx| {
        let auth = model(cx).auth.read(cx);
        !auth.is_authenticated && !auth.is_logging_in && auth.login_notice.as_deref() == Some(notice)
    })
    .await?;
    wait_for(&cx, Duration::from_secs(5), "the notice drawn", |_| {
        probes::flag_set("page-sign-in") && probes::text_of("auth-notice").as_deref() == Some(notice)
    })
    .await?;
    let saved = crate::selftests::saved_username().await?;
    ensure!(saved.is_none(), "the refused saved sign-in was kept ({saved:?})");
    ensure!(!cx.update(|_, cx| model(cx).auth.read(cx).is_authenticated)?, "signed in");
    cx.log(format_args!("restarted: the sign-in page says {notice:?}; the saved sign-in is gone"));
    Ok(())
}

// ── accounts-device-limit (T4) ───────────────────────────────────────────────────────────────

/// Central's refusal over the device limit (`SessionManager::MAX_DEVICES`).
const DEVICE_LIMIT: &str = "This account is signed in on too many devices (8). Sign out on one of them first.";

async fn device_limit(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (a, password) = throwaway("da");
    cx.log(format_args!("throwaway account {a}"));
    register(&cx, &stack.central, &a, &password).await?;
    let stops = Profile::new("accounts-device-limit-stops")?;
    let device = |i: usize| -> Result<Headless> {
        let stop = stops.0.join(format!("stop-{i}"));
        let stop = stop.display().to_string();
        Headless::start(&format!("device-{i}"), &stack.central, &["login-as", &a, &password, "wait", "logged-in", "print", "up", "wait-file", &stop, "logout", "wait", "logged-out"])
    };
    let stop = |i: usize| std::fs::write(stops.0.join(format!("stop-{i}")), b"");
    let mut devices = Vec::new();
    for i in 0..8 {
        devices.push(device(i)?);
    }
    for d in &mut devices {
        d.line(&cx, "MARK up", Duration::from_secs(60)).await?;
    }
    cx.log("eight headless devices of the account are online");
    let proxy = Proxy::start(&stack.central)?;
    let profile = Profile::new("accounts-device-limit")?;
    let env = [("DECIBELL_TEST_ACCOUNT", a.clone()), ("DECIBELL_TEST_PASSWORD", password.clone())];
    let mut app = App1::spawn("accounts-device-limit", &proxy.addr, &stack, &profile.0, &env)?;
    app.wait_mark(&cx, "refused", Duration::from_secs(60)).await?;
    stop(0)?;
    devices.remove(0).done(&cx).await?;
    cx.log("one device signed out: seven online");
    std::fs::write(profile.0.join("go-sign-in"), b"")?;
    app.wait_mark(&cx, "signed-in", Duration::from_secs(60)).await?;
    proxy.cut();
    cx.log("the app is held off by the proxy; a ninth device takes the free slot");
    let mut ninth = device(8)?;
    ninth.line(&cx, "MARK up", Duration::from_secs(60)).await?;
    proxy.restore();
    app.wait_mark(&cx, "toast", Duration::from_secs(120)).await?;
    for i in 1..=8 {
        stop(i)?;
    }
    for d in devices {
        d.done(&cx).await?;
    }
    ninth.done(&cx).await?;
    cx.log("every headless device signed out");
    app.finish(&cx).await
}

async fn check_device_limit(cx: TestCx) -> Result<()> {
    local_only()?;
    let (a, password) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PASSWORD")?);
    wait_for(&cx, Duration::from_secs(20), "the core to boot", |cx| model(cx).auth.read(cx).booted).await?;
    let (n, p) = (a.clone(), password.clone());
    cx.update(move |_, cx| actions::auth::sign_in(n, p, cx))?;
    wait_for(&cx, Duration::from_secs(30), "central's refusal", |cx| model(cx).auth.read(cx).login_error.is_some()).await?;
    let error = cx.update(|_, cx| model(cx).auth.read(cx).login_error.clone())?.unwrap_or_default();
    ensure!(&*error == DEVICE_LIMIT, "the refusal reads {error:?}");
    wait_for(&cx, Duration::from_secs(5), "the refusal under the form", |_| probes::text_of("auth-error").as_deref() == Some(DEVICE_LIMIT))
        .await?;
    ensure!(!cx.update(|_, cx| model(cx).auth.read(cx).is_authenticated)?, "signed in as a ninth device");
    cx.log(format_args!("the ninth device's sign-in: {error:?} under the form"));
    mark("refused");
    let go = PathBuf::from(env("DECIBELL_USER_DATA_DIR")?).join("go-sign-in");
    let started = Instant::now();
    while !go.exists() {
        ensure!(started.elapsed() < Duration::from_secs(90), "no go from the test");
        cx.sleep(Duration::from_millis(100)).await;
    }
    sign_in(&cx, &a, &password).await?;
    cx.log("a slot freed: signed in");
    let epoch = cx.update(|_, cx| model(cx).dm.list.read(cx).resync_epoch())?;
    mark("signed-in");
    let reconnect = |cx: &mut App| {
        model(cx).toasts.read(cx).toasts().iter().any(|t| {
            t.severity == Severity::Warning && &*t.title == "Can't reconnect" && t.body.as_deref() == Some(DEVICE_LIMIT)
        })
    };
    wait_for(&cx, Duration::from_secs(120), "the \"Can't reconnect\" toast", reconnect).await?;
    cx.log(format_args!("the reconnect was refused: toast \"Can't reconnect\" — {DEVICE_LIMIT:?}"));
    mark("toast");
    // The headless devices go; the app's own reconnect loop gets back in (a sign-in again), then
    // forgets this device.
    wait_for(&cx, Duration::from_secs(150), "the app back in once a slot is free", move |cx| {
        model(cx).dm.list.read(cx).resync_epoch() > epoch
    })
    .await?;
    cx.log("the headless devices left: the app's reconnect got back in");
    log_out(&cx).await
}

// ── accounts-second-device (T5) ──────────────────────────────────────────────────────────────

const COMMUNITY: &str = "Design Lab";

async fn second_device(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (a, password) = throwaway("ma");
    let b = format!("mb{}", &a[2..]);
    cx.log(format_args!("throwaway accounts {a} (the app and its second device) and {b} (a friend to be)"));
    register(&cx, &stack.central, &a, &password).await?;
    register(&cx, &stack.central, &b, &password).await?;
    let profile = Profile::new("accounts-second-device")?;
    let env = [("DECIBELL_TEST_ACCOUNT", a.clone()), ("DECIBELL_TEST_PEER", b.clone()), ("DECIBELL_TEST_PASSWORD", password.clone())];
    let mut app = App1::spawn("accounts-second-device", &stack.central, &stack, &profile.0, &env)?;
    let peer_uid = {
        let peer = Headless::start("peer-uid", &stack.central, &["login-as", &b, &password, "wait", "logged-in", "dump", "auth", "logout", "wait", "logged-out"])?;
        let seen = peer.done(&cx).await?;
        let auth = seen.iter().find(|l| l.starts_with("DUMP auth ")).context("no auth dump")?;
        let at = auth.find("\"uid\":").context("no uid")? + 6;
        auth[at..].chars().take_while(|c| c.is_ascii_digit()).collect::<String>()
    };
    app.wait_mark(&cx, "ready", Duration::from_secs(60)).await?;
    let dm = format!("from-the-other-device-{}", random_hex(6));
    let to_peer = format!("uid:{peer_uid}");
    let leave = profile.0.join("leave").display().to_string();
    let steps: [&str; 49] = [
        "login-as", &a, &password, "wait", "logged-in",
        "status", "dnd", "print", "status",
        "status-message", "on another device", "0", "print", "message",
        "friends-only", "on", "print", "friends-only",
        "dm-send", &to_peer, &dm, "print", "dm",
        "friend-add", &b, "print", "friend",
        "join", COMMUNITY, "print", "joined",
        "wait-file", &leave,
        "leave", COMMUNITY, "idle", "2",
        "status", "online", "status-message", "", "0", "friends-only", "off", "idle", "1",
        "logout", "wait", "logged-out",
    ];
    let mut other = Headless::start("other", &stack.central, &steps)?;
    other.line(&cx, "MARK joined", Duration::from_secs(120)).await?;
    app.wait_mark(&cx, "followed", Duration::from_secs(120)).await?;
    std::fs::write(profile.0.join("leave"), b"")?;
    other.done(&cx).await?;
    app.finish(&cx).await
}

async fn check_second_device(cx: TestCx) -> Result<()> {
    local_only()?;
    let (a, b, password) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PEER")?, env("DECIBELL_TEST_PASSWORD")?);
    sign_in(&cx, &a, &password).await?;
    cx.log(format_args!("signed in as {a}; the other device acts"));
    mark("ready");
    let own = |cx: &mut App| {
        let m = model(cx);
        let o = m.live.presence.own.read(cx);
        (o.status, o.message.as_ref().map(|m| m.text.to_string()), m.settings.read(cx).get().friends_only_dms)
    };
    wait_for(&cx, Duration::from_secs(60), "Do Not Disturb set on the other device", move |cx| own(cx).0 == OwnStatus::Dnd).await?;
    cx.log("status: Do Not Disturb, as the other device set it");
    wait_for(&cx, Duration::from_secs(60), "the custom status set on the other device", move |cx| {
        own(cx).1.as_deref() == Some("on another device")
    })
    .await?;
    cx.log("custom status: \"on another device\"");
    wait_for(&cx, Duration::from_secs(60), "friends-only DMs set on the other device", move |cx| own(cx).2).await?;
    cx.log("friends-only DMs: on");
    let peer_name: SharedString = b.clone().into();
    let dm_shown = {
        let peer_name = peer_name.clone();
        move |cx: &mut App| {
            let m = model(cx);
            let list = m.dm.list.read(cx);
            list.conversations()
                .find(|c| c.username == peer_name)
                .and_then(|c| c.last_message.as_ref().map(|m| m.content.starts_with("from-the-other-device-")))
                .unwrap_or(false)
        }
    };
    wait_for(&cx, Duration::from_secs(60), "the other device's DM in our conversation list", dm_shown).await?;
    cx.log(format_args!("the DM the other device sent to {b} is the conversation's last message here"));
    let friend = {
        let peer_name = peer_name.clone();
        move |cx: &mut App| model(cx).live.friends.read(cx).list().iter().any(|f| f.username == peer_name && f.status == FriendStatus::PendingOutgoing)
    };
    wait_for(&cx, Duration::from_secs(60), "the friend request in our list", friend).await?;
    cx.log(format_args!("the friend request to {b}: pending, outgoing"));
    let joined = |cx: &mut App| {
        let m = model(cx);
        m.servers.read(cx).servers().iter().find(|s| &*s.name == COMMUNITY).is_some_and(|s| m.connections.read(cx).is_connected(s.id))
    };
    wait_for(&cx, Duration::from_secs(60), "the community the other device joined", joined).await?;
    let tile = cx.update(|_, cx| model(cx).servers.read(cx).servers().iter().find(|s| &*s.name == COMMUNITY).map(|s| s.id))?.context("gone")?;
    wait_for(&cx, Duration::from_secs(10), "its server bar tile", move |_| probes::bounds(&format!("server-tile:{}", tile.wire())).is_some())
        .await?;
    cx.log(format_args!("{COMMUNITY}: joined here too, connected, its tile drawn"));
    mark("followed");
    wait_for(&cx, Duration::from_secs(90), "the other device to leave the community", move |cx| !joined(cx)).await?;
    cx.log(format_args!("the other device left {COMMUNITY}: gone here too"));
    log_out(&cx).await
}

// ── accounts-copied-install (1.4) ────────────────────────────────────────────────────────────

/// The device id an app's profile holds (`config.json`'s `device_id`).
fn profile_device_id(profile: &Path) -> Result<Option<String>> {
    let text = match std::fs::read_to_string(profile.join("config.json")) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let Some(at) = text.find("\"device_id\"") else { return Ok(None) };
    let rest = &text[at + "\"device_id\"".len()..];
    let start = rest.find('"').context("device_id: no value")? + 1;
    let end = rest[start..].find('"').context("device_id: unterminated")?;
    Ok(Some(rest[start..start + end].to_string()))
}

async fn copied_install(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (a, password) = throwaway("ca");
    cx.log(format_args!("throwaway account {a}"));
    register(&cx, &stack.central, &a, &password).await?;
    let profile = Profile::new("accounts-copied-install")?;
    let stop = profile.0.join("stop-copy");
    let env = [("DECIBELL_TEST_ACCOUNT", a.clone()), ("DECIBELL_TEST_PASSWORD", password.clone())];
    let mut app = App1::spawn("accounts-copied-install", &stack.central, &stack, &profile.0, &env)?;
    let id = app.wait_mark(&cx, "device-id", Duration::from_secs(60)).await?;
    cx.log(format_args!("the app is signed in as device id {id}; a copy of its install (that id) signs in"));
    let stop_path = stop.display().to_string();
    let copied = id.clone();
    let mut copy = Headless::start_prepared(
        "copy",
        &stack.central,
        &["login-as", &a, &password, "wait", "logged-in", "print", "up", "wait-file", &stop_path, "logout", "wait", "logged-out"],
        move |dir| Ok(std::fs::write(dir.join("config.json"), format!("{{\"device_id\": \"{copied}\"}}"))?),
    )?;
    copy.line(&cx, "MARK up", Duration::from_secs(60)).await?;
    app.wait_mark(&cx, "renewed", Duration::from_secs(120)).await?;
    std::fs::write(&stop, b"")?;
    copy.done(&cx).await?;
    cx.log("the copy stayed signed in and signed out at the end");
    app.finish(&cx).await
}

async fn check_copied_install(cx: TestCx) -> Result<()> {
    local_only()?;
    let (a, password) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PASSWORD")?);
    let profile = PathBuf::from(env("DECIBELL_USER_DATA_DIR")?);
    sign_in(&cx, &a, &password).await?;
    let (device, _) = this_device(&cx).await?;
    let id = profile_device_id(&profile)?.context("no device id in config.json")?;
    let epoch = cx.update(|_, cx| model(cx).dm.list.read(cx).resync_epoch())?;
    cx.log(format_args!("signed in as {a}: device row {device}, device id {id}"));
    mark(format_args!("device-id {id}"));
    // Central replaces this connection (`SESSION_CLOSED {REPLACED}`): the core takes a new id and
    // signs in again as a device of its own. Nothing shows: the renderer has no handler for it.
    let started = Instant::now();
    loop {
        if profile_device_id(&profile)?.is_some_and(|now| now != id) {
            break;
        }
        ensure!(started.elapsed() < Duration::from_secs(60), "the device id was never renewed");
        cx.sleep(Duration::from_millis(100)).await;
    }
    let renewed = profile_device_id(&profile)?.unwrap_or_default();
    cx.log(format_args!("replaced by the copy: this install's id is now {renewed}"));
    wait_for(&cx, Duration::from_secs(60), "the sign-in again as a device of its own", move |cx| {
        model(cx).dm.list.read(cx).resync_epoch() > epoch
    })
    .await?;
    let (shown, notice) = cx.update(|_, cx| {
        let auth = model(cx).auth.read(cx);
        (auth.is_authenticated && !probes::flag_set("page-sign-in"), auth.login_notice.clone())
    })?;
    ensure!(shown && notice.is_none(), "the app left the main view (notice {notice:?})");
    let (device_after, _) = this_device(&cx).await?;
    let listed = cx.update(|_, cx| model(cx).live.devices.read(cx).list.as_ref().map_or(0, |l| l.len()))?;
    cx.log(format_args!("signed in again: device row {device_after} (was {device}); the account lists {listed} devices"));
    ensure!(device_after != device, "still the copied device's row");
    ensure!(listed == 2, "{listed} devices listed: the app and the copy expected");
    mark("renewed");
    log_out(&cx).await
}

// ── accounts-own-profile-sync (1.4) ──────────────────────────────────────────────────────────

const AVATAR_A: &[u8] = include_bytes!("../assets/selftest-avatar-a.jpg");
const AVATAR_B: &[u8] = include_bytes!("../assets/selftest-avatar-b.jpg");

async fn own_profile_sync(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (a, password) = throwaway("pa");
    let (n1, n2) = (format!("{a}x"), format!("{a}y"));
    cx.log(format_args!("throwaway account {a}: the app renames it to {n1}, its other device to {n2}"));
    register(&cx, &stack.central, &a, &password).await?;
    let profile = Profile::new("accounts-own-profile-sync")?;
    let avatar_b = profile.0.join("avatar-b.jpg");
    std::fs::write(&avatar_b, AVATAR_B)?;
    let env = [
        ("DECIBELL_TEST_ACCOUNT", a.clone()),
        ("DECIBELL_TEST_PASSWORD", password.clone()),
        ("DECIBELL_TEST_RENAME", n1.clone()),
        ("DECIBELL_TEST_RENAME_OTHER", n2.clone()),
    ];
    let mut app = App1::spawn("accounts-own-profile-sync", &stack.central, &stack, &profile.0, &env)?;
    let uid = app.wait_mark(&cx, "up", Duration::from_secs(60)).await?;
    let me = format!("#{uid}");
    let stop = profile.0.join("stop-other").display().to_string();
    let picture = avatar_b.display().to_string();
    let steps = [
        "login-as", &a, &password, "wait", "logged-in", "print", "up",
        "wait", "username", &n1, "print", "saw-rename",
        "wait", "avatar", &me, "any", "print", "saw-avatar",
        "rename", &n2, &password, "print", "renamed",
        "avatar", &picture, "print", "avatar-set",
        "wait-file", &stop, "logout", "wait", "logged-out",
    ];
    let mut other = Headless::start("other", &stack.central, &steps)?;
    other.line(&cx, "MARK up", Duration::from_secs(60)).await?;
    std::fs::write(profile.0.join("go"), b"")?;
    other.line(&cx, "MARK saw-rename", Duration::from_secs(60)).await?;
    cx.log(format_args!("the other device is signed in as {n1} now"));
    other.line(&cx, "MARK saw-avatar", Duration::from_secs(60)).await?;
    cx.log("the other device has our new picture");
    app.wait_mark(&cx, "followed", Duration::from_secs(90)).await?;
    std::fs::write(&stop, b"")?;
    other.done(&cx).await?;
    app.finish(&cx).await
}

async fn check_own_profile_sync(cx: TestCx) -> Result<()> {
    local_only()?;
    let (a, password) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PASSWORD")?);
    let (n1, n2) = (env("DECIBELL_TEST_RENAME")?, env("DECIBELL_TEST_RENAME_OTHER")?);
    sign_in(&cx, &a, &password).await?;
    let uid = cx.update(|_, cx| model(cx).auth.read(cx).uid)?;
    mark(format_args!("up {uid}"));
    let go = PathBuf::from(env("DECIBELL_USER_DATA_DIR")?).join("go");
    let started = Instant::now();
    while !go.exists() {
        ensure!(started.elapsed() < Duration::from_secs(90), "no go from the test");
        cx.sleep(Duration::from_millis(100)).await;
    }
    // Our rename (Settings → Account's action) and our picture: the other device follows.
    let (tx, rx) = futures::channel::oneshot::channel();
    let (name, pw) = (n1.clone(), password.clone());
    cx.update(move |_, cx| actions::auth::rename_account(name, pw, cx, move |r, _| drop(tx.send(r))))?;
    let renamed = rx.await.context("no answer")?.map_err(|e| anyhow::anyhow!("rename: {e}"))?;
    ensure!(*renamed == *n1, "renamed to {renamed}");
    cx.log(format_args!("renamed here to {n1}"));
    let upload = cx.update(|_, _| actions::presence::upload_avatar(AVATAR_A.to_vec()))?;
    upload.await.map_err(|e| anyhow::anyhow!("upload: {e}"))?;
    let version = |cx: &App| {
        let m = model(cx);
        let uid = m.auth.read(cx).uid;
        m.live.presence.avatars.read(cx).get(uid).map(|e| e.version.to_string()).unwrap_or_default()
    };
    let first = cx.update(move |_, cx| version(cx))?;
    cx.log(format_args!("our picture uploaded here (version {first:?})"));
    // The other device renames the account and sets another picture: this one follows.
    let want = n2.clone();
    wait_for(&cx, Duration::from_secs(90), "the other device's rename", move |cx| {
        let m = model(cx);
        let uid = m.auth.read(cx).uid;
        m.auth.read(cx).username.as_deref() == Some(want.as_str()) && m.name_of(uid, &SharedString::default(), cx).as_ref() == want.as_str()
    })
    .await?;
    cx.log(format_args!("the other device renamed the account: {n2} here (the account and the names store)"));
    wait_for(&cx, Duration::from_secs(90), "the other device's picture", move |cx| {
        let now = version(cx);
        !now.is_empty() && now != first
    })
    .await?;
    let last = cx.update(move |_, cx| version(cx))?;
    cx.log(format_args!("the other device's picture: version {last:?} here"));
    mark("followed");
    log_out(&cx).await
}

// ── accounts-revoked-community (1.5) ─────────────────────────────────────────────────────────

async fn revoked_community(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (a, password) = throwaway("va");
    cx.log(format_args!("throwaway account {a}"));
    register(&cx, &stack.central, &a, &password).await?;
    let proxy = Proxy::start(&stack.central)?;
    let profile = Profile::new("accounts-revoked-community")?;
    let env = [("DECIBELL_TEST_ACCOUNT", a.clone()), ("DECIBELL_TEST_PASSWORD", password.clone())];
    let mut app = App1::spawn("accounts-revoked-community", &proxy.addr, &stack, &profile.0, &env)?;
    let device = app.wait_mark(&cx, "device", Duration::from_secs(90)).await?;
    // The app no longer hears central (so no SESSION_CLOSED reaches it); its community link stays.
    proxy.cut();
    cx.log(format_args!("central cut off from the app; another device signs its device {device} out"));
    let other = Headless::start(
        "other",
        &stack.central,
        &["login-as", &a, &password, "wait", "logged-in", "devices", "wait", "devices", "device-sign-out", &device, "idle", "1", "logout", "wait", "logged-out"],
    )?;
    other.done(&cx).await?;
    std::fs::write(profile.0.join("signed-out"), b"")?;
    let result = async {
        app.wait_mark(&cx, "dropped", Duration::from_secs(150)).await?;
        proxy.restore();
        app.wait_mark(&cx, "notice", Duration::from_secs(90)).await
    }
    .await;
    proxy.restore();
    // Leave the community again (a typed password still signs in on another device).
    let cleanup = Headless::start(
        "cleanup",
        &stack.central,
        &["login-as", &a, &password, "wait", "logged-in", "leave", COMMUNITY, "idle", "1", "logout", "wait", "logged-out"],
    )?;
    cleanup.done(&cx).await?;
    result?;
    app.finish(&cx).await
}

async fn check_revoked_community(cx: TestCx) -> Result<()> {
    local_only()?;
    let (a, password) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PASSWORD")?);
    sign_in(&cx, &a, &password).await?;
    // Join Design Lab from the directory (Browse's Join).
    wait_for(&cx, Duration::from_secs(20), "central's directory", |cx| {
        model(cx).servers.read(cx).discoverable().iter().any(|s| &*s.name == COMMUNITY)
    })
    .await?;
    let target = cx
        .update(|_, cx| model(cx).servers.read(cx).discoverable().iter().find(|s| &*s.name == COMMUNITY).map(|s| (s.id, s.host.to_string(), s.port)))?
        .context("gone")?;
    let server = target.0;
    cx.update(move |_, cx| actions::servers::connect(target.0, target.1, target.2, cx, |_, _| {}))?;
    wait_for(&cx, Duration::from_secs(30), "Design Lab to connect", move |cx| model(cx).connections.read(cx).is_connected(server)).await?;
    let (device, _) = this_device(&cx).await?;
    cx.log(format_args!("signed in as {a} (device {device}), in {COMMUNITY}"));
    mark(format_args!("device {device}"));
    let signed_out = PathBuf::from(env("DECIBELL_USER_DATA_DIR")?).join("signed-out");
    let started = Instant::now();
    while !signed_out.exists() {
        ensure!(started.elapsed() < Duration::from_secs(90), "the test never signed the device out");
        cx.sleep(Duration::from_millis(100)).await;
    }
    // Central tells the community with its next heartbeat answer (every 30 s on the stack): the
    // community closes our session and refuses the token from then on.
    let since = Instant::now();
    wait_for(&cx, Duration::from_secs(120), "the community to drop the signed-out device", move |cx| {
        !model(cx).connections.read(cx).is_connected(server)
    })
    .await?;
    let dropped_after = since.elapsed();
    ensure!(cx.update(|_, cx| model(cx).auth.read(cx).is_authenticated)?, "signed out before the community dropped us (central reached us?)");
    // Its reconnect is refused: the link stays down.
    cx.sleep(Duration::from_secs(5)).await;
    ensure!(!cx.update(move |_, cx| model(cx).connections.read(cx).is_connected(server))?, "the community took the revoked token back");
    cx.log(format_args!(
        "with central out of reach, {COMMUNITY} closed the session {:.1} s after the sign-out and refused it since",
        dropped_after.as_secs_f64()
    ));
    mark("dropped");
    // Central back: the resume is refused, the sign-in page says why.
    let notice = "You were signed out on this device. Sign in again to keep using it here.";
    wait_for(&cx, Duration::from_secs(90), "the sign-in page's notice", |cx| {
        let auth = model(cx).auth.read(cx);
        !auth.is_authenticated && auth.login_notice.as_deref() == Some(notice)
    })
    .await?;
    cx.log(format_args!("central back: the sign-in page says {notice:?}"));
    mark("notice");
    Ok(())
}

// ── accounts-community-cert (1.9, 4.6) ───────────────────────────────────────────────────────
//
// A community of the test's own (the stack's `community_server` binary, on a loopback address and
// a data directory of its own, stopped and removed by the test whatever happens), unlisted: it
// never shows in Browse. Its owner (a throwaway, headless) joins it by its address, makes an invite
// (registered with central) and DMs the app's throwaway account the link. The app presses the
// card's Join (4.6) and joins, then leaves. The test restarts the community with a new certificate
// and a wrong community secret, so central keeps reporting the old fingerprint (the new heartbeats
// are refused) while the server presents the new one: what a client sees when a community's
// certificate doesn't match what central vouches for (1.9). The card's Join then meets the new
// certificate. The shared stack's servers are never touched; central keeps the community's row
// (`si-<hex>`, "test: certificate mismatch") and its invite until it expires an hour later.

fn dev_dir() -> PathBuf {
    std::env::var_os("DECIBELL_DEV_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache/decibell-dev"))
}

/// A string field of the stack's `accounts.json`.
fn stack_field(key: &str) -> Result<String> {
    let text = std::fs::read_to_string(dev_dir().join("run/accounts.json")).context("reading the stack's accounts.json")?;
    let needle = format!("\"{key}\"");
    let at = text.find(&needle).with_context(|| format!("accounts.json has no {key}"))?;
    let rest = &text[at + needle.len()..];
    let start = rest.find('"').context("no value")? + 1;
    let end = rest[start..].find('"').context("unterminated")?;
    Ok(rest[start..start + end].to_string())
}

/// sha256-hex of a PEM certificate's DER (what the client pins).
fn fingerprint(cert: &Path) -> Result<String> {
    let out = Command::new("openssl").args(["x509", "-noout", "-fingerprint", "-sha256", "-in"]).arg(cert).output()?;
    ensure!(out.status.success(), "openssl x509: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    let hex = text.split('=').nth(1).context("no fingerprint")?.trim().replace(':', "").to_lowercase();
    ensure!(hex.len() == 64, "a fingerprint of {} digits", hex.len());
    Ok(hex)
}

struct TestCommunity {
    dir: PathBuf,
    ip: String,
    name: String,
    owner: String,
    /// Its description at central (what the test is).
    desc: String,
    server: Option<std::process::Child>,
}

impl TestCommunity {
    /// None (with why) when this machine lacks what it needs.
    fn new(owner: &str) -> Result<std::result::Result<TestCommunity, String>> {
        let bin = dev_dir().join("bin");
        for (path, what) in [(bin.join("community_server"), "the stack's community_server"), (bin.join("bindshim.so"), "the stack's bind shim")] {
            if !path.exists() {
                return Ok(Err(format!("{what} is not built ({})", path.display())));
            }
        }
        for tool in ["openssl", "sqlite3"] {
            if Command::new(tool).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_err() {
                return Ok(Err(format!("{tool} is not installed")));
            }
        }
        // A free loopback address (the bind shim moves the server's wildcard binds there).
        let tag = random_hex(6);
        let mut ip = None;
        for i in 0..40u32 {
            let octet = 100 + (u32::from_str_radix(&tag[..4], 16).unwrap_or(0) + i * 7) % 150;
            let candidate = format!("127.0.0.{octet}");
            let taken = TcpStream::connect_timeout(&format!("{candidate}:8082").parse()?, Duration::from_millis(200)).is_ok();
            if !taken {
                ip = Some(candidate);
                break;
            }
        }
        let ip = ip.context("no free loopback address in 127.0.0.100–249")?;
        let dir = dev_dir().join("scratch").join(format!("selftest-community-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(Ok(TestCommunity {
            dir,
            ip,
            name: format!("si-{tag}"),
            owner: owner.to_string(),
            desc: "test: certificate mismatch (accounts-community-cert)".into(),
            server: None,
        }))
    }

    /// A fresh self-signed certificate; its fingerprint.
    fn new_cert(&self) -> Result<String> {
        let (crt, key) = (self.dir.join("server.crt"), self.dir.join("server.key"));
        let out = Command::new("openssl")
            .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=decibell-selftest"])
            .arg("-keyout")
            .arg(&key)
            .arg("-out")
            .arg(&crt)
            .output()?;
        ensure!(out.status.success(), "openssl req: {}", String::from_utf8_lossy(&out.stderr));
        fingerprint(&crt)
    }

    fn start(&mut self, secret: &str) -> Result<()> {
        let keys = dev_dir().join("run/keys");
        let log = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("server.log"))?;
        // The server logs through std::cout, block-buffered into a file: line-buffered by stdbuf (as
        // the stack runs it), or its registration line never reaches the log while it runs. stdbuf
        // execs the server (the pid stays its) and adds its library to the bind shim's LD_PRELOAD.
        let server = dev_dir().join("bin/community_server");
        let mut command = match ["/usr/bin/stdbuf", "/bin/stdbuf"].into_iter().map(Path::new).find(|p| p.exists()) {
            Some(stdbuf) => {
                let mut c = Command::new(stdbuf);
                c.args(["-oL", "-eL"]).arg(&server);
                c
            }
            None => Command::new(&server),
        };
        let child = command
            .current_dir(&self.dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("DECIBELL_JWT_PUBLIC_KEY_FILE", keys.join("central/jwt_ed25519.pem.pub"))
            .env("DECIBELL_COMMUNITY_SECRET", secret)
            .env("DECIBELL_CENTRAL_HOST", "127.0.0.1")
            .env("DECIBELL_CENTRAL_PORT", stack_field("central")?.rsplit_once(':').map(|(_, p)| p.to_string()).unwrap_or_default())
            .env("DECIBELL_CENTRAL_CERT_FINGERPRINT", stack_field("central_cert_sha256")?)
            .env("DECIBELL_PUBLIC_IP", &self.ip)
            .env("DECIBELL_SERVER_NAME", &self.name)
            .env("DECIBELL_SERVER_DESC", &self.desc)
            .env("DECIBELL_OWNER_USERNAME", &self.owner)
            .env("DECIBELL_DB_PATH", "./community.db")
            .env("DECIBELL_ATTACHMENTS_ROOT", "./attachments")
            .env("DECIBELL_HEARTBEAT_INTERVAL_SECONDS", "2")
            .env("LD_PRELOAD", dev_dir().join("bin/bindshim.so"))
            .env("DECIBELL_DEV_BIND_IP", &self.ip)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .context("starting community_server")?;
        self.server = Some(child);
        let addr: std::net::SocketAddr = format!("{}:8082", self.ip).parse()?;
        let started = Instant::now();
        while TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err() {
            if let Some(status) = self.server.as_mut().and_then(|c| c.try_wait().ok().flatten()) {
                bail!("community_server ended ({status}): {}", self.log_tail());
            }
            ensure!(started.elapsed() < Duration::from_secs(20), "community_server never listened on {addr}: {}", self.log_tail());
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.server.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn log_tail(&self) -> String {
        let text = std::fs::read_to_string(self.dir.join("server.log")).unwrap_or_default();
        text.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" | ")
    }

    fn registered(&self) -> bool {
        std::fs::read_to_string(self.dir.join("server.log")).is_ok_and(|t| t.contains("Cached central server_id"))
    }
}

impl Drop for TestCommunity {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn community_cert(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (owner, password) = throwaway("ko");
    let a = format!("ka{}", &owner[2..]);
    let mut community = match TestCommunity::new(&owner)? {
        Ok(c) => c,
        Err(why) => {
            cx.log(format_args!("SKIP: {why}"));
            return Ok(());
        }
    };
    let secret = std::fs::read_to_string(dev_dir().join("run/keys/community_secret"))?.trim().to_string();
    cx.log(format_args!(
        "throwaway accounts {owner} (the community's owner) and {a} (the app); the test's community {} on {}:8082 ({})",
        community.name,
        community.ip,
        community.dir.display()
    ));
    register(&cx, &stack.central, &owner, &password).await?;
    register(&cx, &stack.central, &a, &password).await?;
    let first = community.new_cert()?;
    community.start(&secret)?;
    let started = Instant::now();
    while !community.registered() {
        ensure!(started.elapsed() < Duration::from_secs(20), "the test's community never registered: {}", community.log_tail());
        cx.sleep(Duration::from_millis(100)).await;
    }
    let address = format!("{}:8082", community.ip);
    let result = async {
        // The owner joins by the address and makes an invite (an hour: it lapses at central by
        // itself), then DMs the app's account its link.
        let mut maker = Headless::start(
            "owner",
            &stack.central,
            &["login-as", &owner, &password, "wait", "logged-in", "connect", &address, "wait", "connected", &community.name,
              "invite-create", &community.name, "3600", "logout", "wait", "logged-out"],
        )?;
        let code = maker.line(&cx, "INVITE ", Duration::from_secs(60)).await?.trim_start_matches("INVITE ").trim().to_string();
        maker.done(&cx).await?;
        let link = format!("decibell://invite/{code}");
        let profile = Profile::new("accounts-community-cert")?;
        let env = [
            ("DECIBELL_TEST_ACCOUNT", a.clone()),
            ("DECIBELL_TEST_PASSWORD", password.clone()),
            ("DECIBELL_TEST_OWNER", owner.clone()),
            ("DECIBELL_TEST_COMMUNITY", community.name.clone()),
            ("DECIBELL_TEST_COMMUNITY_IP", community.ip.clone()),
            ("DECIBELL_TEST_INVITE", code.clone()),
            ("DECIBELL_TEST_CERT_OLD", first.clone()),
        ];
        let mut app = App1::spawn("accounts-community-cert", &stack.central, &stack, &profile.0, &env)?;
        // The DM goes to the app's account by its uid (a throwaway name isn't one the sender knows).
        let uid = app.wait_mark(&cx, "uid", Duration::from_secs(60)).await?;
        let to = format!("uid:{}", uid.trim());
        let sender = Headless::start(
            "owner-dm",
            &stack.central,
            &["login-as", &owner, &password, "wait", "logged-in", "dm-send", &to, &link, "idle", "1", "logout", "wait", "logged-out"],
        )?;
        sender.done(&cx).await?;
        cx.log(format_args!("certificate {}…; the owner's invite {code}, DMed to {a}", &first[..16]));
        app.wait_mark(&cx, "left", Duration::from_secs(120)).await?;
        // Restarted with a new certificate and a secret central refuses: central keeps vouching for
        // the old one.
        community.stop();
        let second = community.new_cert()?;
        community.start("not-the-community-secret")?;
        cx.log(format_args!("restarted with certificate {}… (central still reports {}…)", &second[..16], &first[..16]));
        std::fs::write(profile.0.join("cert-new"), &second)?;
        app.finish(&cx).await
    }
    .await;
    community.stop();
    result
}

async fn check_community_cert(cx: TestCx) -> Result<()> {
    local_only()?;
    let (a, password, owner) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PASSWORD")?, env("DECIBELL_TEST_OWNER")?);
    let (name, ip, code) = (env("DECIBELL_TEST_COMMUNITY")?, env("DECIBELL_TEST_COMMUNITY_IP")?, env("DECIBELL_TEST_INVITE")?);
    let old = env("DECIBELL_TEST_CERT_OLD")?;
    let profile = PathBuf::from(env("DECIBELL_USER_DATA_DIR")?);
    sign_in(&cx, &a, &password).await?;
    let me = cx.update(|_, cx| model(cx).auth.read(cx).uid)?;
    mark(format_args!("uid {me}"));
    // The owner's DM, open: its invite card resolves against central.
    let o = owner.clone();
    wait_for(&cx, Duration::from_secs(30), "the owner's DM", move |cx| {
        model(cx).dm.list.read(cx).conversations().any(|c| *c.username == *o)
    })
    .await?;
    let peer = cx
        .update(move |_, cx| model(cx).dm.list.read(cx).conversations().find(|c| *c.username == *owner).map(|c| (c.peer, c.username.clone())))?
        .context("gone")?;
    let p = peer.clone();
    cx.update(move |_, cx| actions::dm::open_dm(p.0, p.1, cx))?;
    let c = code.clone();
    wait_for(&cx, Duration::from_secs(20), "central's answer for the invite", move |cx| model(cx).invites.read(cx).get(&c).is_some_and(|e| !e.loading)).await?;
    let resolved = cx.update({
        let code = code.clone();
        move |_, cx| model(cx).invites.read(cx).get(&code).and_then(|e| e.resolved.as_ref().map(|r| r.server_name.to_string()))
    })?;
    ensure!(resolved.as_deref() == Some(name.as_str()), "the invite resolves to {resolved:?}, not {name}");
    let join = format!("invite-card-join:{code}");
    let joined = {
        let name = name.clone();
        move |cx: &App| {
            let m = model(cx);
            m.servers.read(cx).servers().iter().find(|s| *s.name == *name).is_some_and(|s| m.connections.read(cx).is_connected(s.id))
        }
    };
    let press = async |cx: &TestCx, key: &str| -> Result<()> {
        let k = key.to_string();
        wait_for(cx, Duration::from_secs(20), &format!("the probe {key}"), move |_| probes::bounds(&k).is_some()).await?;
        cx.settle().await?;
        draw(cx)?;
        click_probe(cx, key).await
    };
    // 4.6: a press on the card's Join joins (no prompt: the certificate is the one central vouches for).
    press(&cx, &join).await?;
    let after = joined.clone();
    let t = wait_for(&cx, Duration::from_secs(30), "the card's Join to join", move |cx| after(cx)).await?;
    ensure!(cx.update(|_, cx| model(cx).overlays.read(cx).cert_mismatch.is_none())?, "a certificate prompt for the certificate central vouches for");
    cx.log(format_args!("the invite card's Join: joined {name} {} ms after the press", t.as_millis()));
    // The join opens the community (`InviteEmbed`'s `setActiveServer`): back to the DM for its card.
    let p = peer.clone();
    cx.update(move |_, cx| actions::dm::open_dm(p.0, p.1, cx))?;
    let o = format!("invite-card-open:{code}");
    wait_for(&cx, Duration::from_secs(10), "the card's Open", move |_| probes::bounds(&o).is_some()).await?;
    let server = cx.update({
        let name = name.clone();
        move |_, cx| model(cx).servers.read(cx).servers().iter().find(|s| *s.name == *name).map(|s| s.id)
    })?
    .context("gone")?;
    cx.update(move |_, cx| actions::servers::leave(server, cx))?;
    let after = joined.clone();
    wait_for(&cx, Duration::from_secs(10), "leaving it", move |cx| !after(cx)).await?;
    let p = peer.clone();
    cx.update(move |_, cx| actions::dm::open_dm(p.0, p.1, cx))?;
    let j = join.clone();
    wait_for(&cx, Duration::from_secs(10), "the card's Join again", move |_| probes::bounds(&j).is_some()).await?;
    cx.log("left: the card shows Join again (Joined / Open while a member)");
    mark("left");
    // 1.9: restarted with a new certificate.
    let flag = profile.join("cert-new");
    let started = Instant::now();
    while !flag.exists() {
        ensure!(started.elapsed() < Duration::from_secs(60), "the test never restarted the community");
        cx.sleep(Duration::from_millis(100)).await;
    }
    let new = std::fs::read_to_string(&flag)?.trim().to_string();
    let prompt = |cx: &App| model(cx).overlays.read(cx).cert_mismatch.as_ref().map(|n| (format!("{}:{}", n.cert.host, n.cert.port), n.cert.fingerprint.to_string()));
    let endpoint = format!("{ip}:8082");
    for attempt in ["Cancel", "Trust"] {
        press(&cx, &join).await?;
        wait_for(&cx, Duration::from_secs(20), "the certificate prompt", move |cx| prompt(cx).is_some()).await?;
        let (at, presented) = cx.update(move |_, cx| prompt(cx))?.context("the prompt went")?;
        ensure!(at == endpoint, "the prompt names {at}, the community is {endpoint}");
        ensure!(presented == new, "the prompt shows {presented}, the server presents {new}");
        ensure!(presented != old, "the prompt shows the certificate central vouches for");
        press(&cx, if attempt == "Cancel" { "cert-cancel" } else { "cert-trust" }).await?;
        wait_for(&cx, Duration::from_secs(10), "the prompt to close", move |cx| prompt(cx).is_none()).await?;
        if attempt == "Cancel" {
            cx.sleep(Duration::from_secs(1)).await;
            let after = joined.clone();
            ensure!(!cx.update(move |_, cx| after(cx))?, "Cancel joined");
            cx.log(format_args!("the card's Join after the restart: \"Certificate changed\" with the new certificate {}…; Cancel: not joined", &new[..16]));
        }
    }
    // The card's Join runs again after Trust (`redeem_invite_retrying`).
    let after = joined.clone();
    wait_for(&cx, Duration::from_secs(30), "the join, run again after Trust", move |cx| after(cx)).await?;
    let pins = std::fs::read_to_string(profile.join("cert_pins.json")).unwrap_or_default();
    ensure!(pins.contains(&format!("\"{endpoint}\": \"{new}\"")), "cert_pins.json doesn't pin the new certificate: {pins}");
    cx.log(format_args!("Trust new certificate: the join ran again and joined; {endpoint} pinned to the new certificate"));
    cx.update(move |_, cx| actions::servers::leave(server, cx))?;
    cx.sleep(Duration::from_millis(500)).await;
    log_out(&cx).await
}

/// Draw what is pending (a modifiers event naming no key): a click reaches this frame.
fn draw(cx: &TestCx) -> Result<()> {
    cx.update(|window, cx| window.dispatch_event(gpui::PlatformInput::ModifiersChanged(gpui::ModifiersChangedEvent::default()), cx))
        .map(|_| ())
}

/// A test community started and registered with central (`desc` says which test it serves).
async fn registered_community(cx: &TestCx, owner: &str, desc: &str, secret: &str) -> Result<std::result::Result<TestCommunity, String>> {
    let mut community = match TestCommunity::new(owner)? {
        Ok(c) => c,
        Err(why) => return Ok(Err(why)),
    };
    community.desc = desc.to_string();
    community.new_cert()?;
    community.start(secret)?;
    let started = Instant::now();
    while !community.registered() {
        ensure!(started.elapsed() < Duration::from_secs(20), "the test's community never registered: {}", community.log_tail());
        cx.sleep(Duration::from_millis(100)).await;
    }
    Ok(Ok(community))
}

// ── accounts-community-unreachable (audit 2, A-13; 4.3, 1.9) ────────────────────────────────
//
// The test's own community again (above), its owner the app's throwaway account, which joins it by
// its address (a headless client) so central lists the membership. Stopped (a process of the
// test's), the app signs in: the auto-rejoin can't reach it, its tile says so and the core keeps
// trying on the reconnect's back-off. Started again while the next try is seconds away, a click on
// the tile gets in at once. Then the app logs out, the community is restarted with a new
// certificate and a secret central refuses (central keeps vouching for the old certificate), and
// the next sign-in's auto-rejoin meets it: "Certificate changed" opens; Cancel leaves the tile
// saying so; its click opens the prompt again; Trust gets in.

async fn community_unreachable(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (a, password) = throwaway("ur");
    let mut community = match TestCommunity::new(&a)? {
        Ok(c) => c,
        Err(why) => {
            cx.log(format_args!("SKIP: {why}"));
            return Ok(());
        }
    };
    community.desc = "test: unreachable at sign-in (accounts-community-unreachable)".into();
    let secret = std::fs::read_to_string(dev_dir().join("run/keys/community_secret"))?.trim().to_string();
    cx.log(format_args!("throwaway account {a}, owner of the test's community {} on {}:8082", community.name, community.ip));
    register(&cx, &stack.central, &a, &password).await?;
    let first = community.new_cert()?;
    community.start(&secret)?;
    let started = Instant::now();
    while !community.registered() {
        ensure!(started.elapsed() < Duration::from_secs(20), "the test's community never registered: {}", community.log_tail());
        cx.sleep(Duration::from_millis(100)).await;
    }
    let address = format!("{}:8082", community.ip);
    let result = async {
        // The account joins it (so central lists the membership), then the community goes down.
        let joiner = Headless::start(
            "joiner",
            &stack.central,
            &["login-as", &a, &password, "wait", "logged-in", "connect", &address, "wait", "connected", &community.name, "logout", "wait", "logged-out"],
        )?;
        joiner.done(&cx).await?;
        community.stop();
        cx.log(format_args!("{a} joined it; the community is stopped (certificate {}…)", &first[..16]));
        let profile = Profile::new("accounts-community-unreachable")?;
        let env = [
            ("DECIBELL_TEST_ACCOUNT", a.clone()),
            ("DECIBELL_TEST_PASSWORD", password.clone()),
            ("DECIBELL_TEST_COMMUNITY", community.name.clone()),
            ("DECIBELL_TEST_COMMUNITY_IP", community.ip.clone()),
        ];
        let mut app = App1::spawn("accounts-community-unreachable", &stack.central, &stack, &profile.0, &env)?;
        app.wait_mark(&cx, "unreachable", Duration::from_secs(120)).await?;
        community.start(&secret)?;
        cx.log("the community is listening again");
        std::fs::write(profile.0.join("back"), b"")?;
        app.wait_mark(&cx, "signed-out", Duration::from_secs(60)).await?;
        community.stop();
        let second = community.new_cert()?;
        community.start("not-the-community-secret")?;
        cx.log(format_args!("restarted with certificate {}… (central still vouches for {}…)", &second[..16], &first[..16]));
        std::fs::write(profile.0.join("cert-new"), &second)?;
        app.finish(&cx).await
    }
    .await;
    community.stop();
    result
}

async fn check_community_unreachable(cx: TestCx) -> Result<()> {
    local_only()?;
    let (a, password) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PASSWORD")?);
    let (name, ip) = (env("DECIBELL_TEST_COMMUNITY")?, env("DECIBELL_TEST_COMMUNITY_IP")?);
    let profile = PathBuf::from(env("DECIBELL_USER_DATA_DIR")?);
    sign_in(&cx, &a, &password).await?;
    let n = name.clone();
    wait_for(&cx, Duration::from_secs(20), "the membership's tile", move |cx| model(cx).servers.read(cx).servers().iter().any(|s| *s.name == *n)).await?;
    let server = cx
        .update({
            let name = name.clone();
            move |_, cx| model(cx).servers.read(cx).servers().iter().find(|s| *s.name == *name).map(|s| s.id)
        })?
        .context("gone")?;
    let id = server.get();
    let trouble = move |cx: &App| model(cx).connections.read(cx).trouble(server).cloned();
    let title = move || probes::text_of(&format!("server-tile-title:{id}")).map(|t| t.to_string());
    // The auto-rejoin can't reach it: the tile says so, and the core keeps trying.
    wait_for(&cx, Duration::from_secs(30), "the tile to say it can't reach the community", move |cx| {
        let c = model(cx).connections.read(cx);
        c.is_pending(server) && c.trouble(server).is_some()
    })
    .await?;
    let can_t = format!("Can't reach {name}. Retrying… Click to try now.");
    let want = can_t.clone();
    wait_for(&cx, Duration::from_secs(5), "the tile's words", move |_| title().as_deref() == Some(want.as_str())).await?;
    ensure!(probes::bounds(&format!("server-tile-retry:{id}")).is_some(), "the tile takes no click");
    let first = cx.update(move |_, cx| trouble(cx))?.context("the trouble went")?;
    cx.log(format_args!("signed in with the community down: the tile reads {can_t:?} ({})", first.message));
    // Its tries continue on their own: wait until the next one is a while off (the back-off grows).
    let far = wait_for(&cx, Duration::from_secs(90), "the next try to be 6 s off", move |cx| {
        trouble(cx).and_then(|t| t.next_try).is_some_and(|at| at.saturating_duration_since(Instant::now()) > Duration::from_secs(6))
    })
    .await?;
    let next = cx.update(move |_, cx| trouble(cx).and_then(|t| t.next_try))?.context("no next try")?;
    cx.log(format_args!("still trying: after {} s the next try is {} ms away", far.as_secs(), next.saturating_duration_since(Instant::now()).as_millis()));
    mark("unreachable");
    let back = profile.join("back");
    let started = Instant::now();
    while !back.exists() {
        ensure!(started.elapsed() < Duration::from_secs(30), "the test never started the community again");
        cx.sleep(Duration::from_millis(100)).await;
    }
    ensure!(Instant::now() + Duration::from_secs(2) < next, "the community came back too close to the core's own next try to tell a click from it");
    // A click on the tile tries now.
    draw(&cx)?;
    click_probe(&cx, &format!("server-tile-retry:{id}")).await?;
    let clicked = Instant::now();
    wait_for(&cx, Duration::from_secs(10), "the click to get in", move |cx| model(cx).connections.read(cx).is_connected(server)).await?;
    let joined_at = Instant::now();
    ensure!(joined_at < next, "connected only at the core's own next try, not on the click");
    ensure!(cx.update(move |_, cx| trouble(cx).is_none() && !model(cx).connections.read(cx).is_pending(server))?, "the tile still says it can't connect");
    let want = name.clone();
    wait_for(&cx, Duration::from_secs(5), "the tile's name back", move |_| title().as_deref() == Some(want.as_str())).await?;
    cx.log(format_args!(
        "back up: the tile's click got in {} ms later, {} ms before the core's own next try",
        joined_at.duration_since(clicked).as_millis(),
        next.saturating_duration_since(joined_at).as_millis()
    ));

    // A changed certificate at the next sign-in.
    log_out(&cx).await?;
    mark("signed-out");
    let flag = profile.join("cert-new");
    let started = Instant::now();
    while !flag.exists() {
        ensure!(started.elapsed() < Duration::from_secs(60), "the test never restarted the community");
        cx.sleep(Duration::from_millis(100)).await;
    }
    let new = std::fs::read_to_string(&flag)?.trim().to_string();
    sign_in(&cx, &a, &password).await?;
    let prompt = |cx: &App| model(cx).overlays.read(cx).cert_mismatch.as_ref().map(|n| (format!("{}:{}", n.cert.host, n.cert.port), n.cert.fingerprint.to_string()));
    let endpoint = format!("{ip}:8082");
    let changed = format!("{name}'s certificate changed. Click to review it.");
    for (round, answer) in ["cert-cancel", "cert-trust"].into_iter().enumerate() {
        wait_for(&cx, Duration::from_secs(30), "the certificate prompt", move |cx| prompt(cx).is_some()).await?;
        let (at, presented) = cx.update(move |_, cx| prompt(cx))?.context("the prompt went")?;
        ensure!(at == endpoint && presented == new, "the prompt names {at} / {presented}, the community is {endpoint} / {new}");
        let want = changed.clone();
        wait_for(&cx, Duration::from_secs(5), "the tile's words", move |_| title().as_deref() == Some(want.as_str())).await?;
        if round == 0 {
            cx.log(format_args!("signed in again: the auto-rejoin met the new certificate: the prompt opened by itself; the tile reads {changed:?}"));
        }
        cx.settle().await?;
        draw(&cx)?;
        click_probe(&cx, answer).await?;
        wait_for(&cx, Duration::from_secs(10), "the prompt to close", move |cx| prompt(cx).is_none()).await?;
        if answer == "cert-cancel" {
            cx.sleep(Duration::from_secs(2)).await;
            let (connected, still) = cx.update(move |_, cx| (model(cx).connections.read(cx).is_connected(server), trouble(cx).and_then(|t| t.cert)))?;
            ensure!(!connected && still.is_some(), "after Cancel: connected {connected}, the certificate trouble {still:?}");
            let want = changed.clone();
            wait_for(&cx, Duration::from_secs(5), "the tile's words", move |_| title().as_deref() == Some(want.as_str())).await?;
            cx.log("Cancel: not connected, the tile still says the certificate changed; its click asks again");
            draw(&cx)?;
            click_probe(&cx, &format!("server-tile-retry:{id}")).await?;
        }
    }
    wait_for(&cx, Duration::from_secs(30), "Trust to get in", move |cx| model(cx).connections.read(cx).is_connected(server)).await?;
    let pins = std::fs::read_to_string(profile.join("cert_pins.json")).unwrap_or_default();
    ensure!(pins.contains(&format!("\"{endpoint}\": \"{new}\"")), "cert_pins.json doesn't pin the new certificate: {pins}");
    cx.log(format_args!("Trust new certificate: connected; {endpoint} pinned to the new certificate"));
    log_out(&cx).await
}

// ── accounts-logout-offline (audit 2, A-1, A-4; 1.3, 1.8, 3.1) ────────────────────────────────

async fn logout_offline(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (a, password) = throwaway("lo");
    let b = format!("lp{}", &a[2..]);
    cx.log(format_args!("throwaway accounts {a} (the app) and {b} (the peer)"));
    register(&cx, &stack.central, &a, &password).await?;
    register(&cx, &stack.central, &b, &password).await?;
    let proxy = Proxy::start(&stack.central)?;
    let profile = Profile::new("accounts-logout-offline")?;
    let env = [("DECIBELL_TEST_ACCOUNT", a.clone()), ("DECIBELL_TEST_PEER", b.clone()), ("DECIBELL_TEST_PASSWORD", password.clone())];
    let mut app = App1::spawn("accounts-logout-offline", &proxy.addr, &stack, &profile.0, &env)?;
    let uid = app.wait_mark(&cx, "uid", Duration::from_secs(60)).await?;
    let before = format!("before-{}", random_hex(6));
    let peer = Headless::start("peer", &stack.central, &["login-as", &b, &password, "wait", "logged-in", "dm-send", &format!("uid:{uid}"), &before, "idle", "1", "logout", "wait", "logged-out"])?;
    peer.done(&cx).await?;
    let device = app.wait_mark(&cx, "ready", Duration::from_secs(60)).await?;
    proxy.cut();
    cx.log("central cut off from the app by the proxy");
    app.wait_mark(&cx, "logged-out", Duration::from_secs(90)).await?;
    proxy.restore();
    // Another device of the account: the app's device is still on the list.
    let other = Headless::start(
        "other",
        &stack.central,
        &["login-as", &a, &password, "wait", "logged-in", "devices", "wait", "devices", "dump", "devices", "logout", "wait", "logged-out"],
    )?;
    let seen = other.done(&cx).await?;
    let list = seen.iter().find(|l| l.starts_with("DUMP devices")).cloned().unwrap_or_default();
    ensure!(list.contains(&format!("\"id\":{}", device.trim())), "the app's device {device} isn't on the account's list after its offline Log Out: {list}");
    cx.log(format_args!("another device of {a} still lists the app's device {} (central never heard the Log Out)", device.trim()));
    std::fs::write(profile.0.join("go"), b"")?;
    app.finish(&cx).await
}

async fn check_logout_offline(cx: TestCx) -> Result<()> {
    local_only()?;
    let (a, b, password) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PEER")?, env("DECIBELL_TEST_PASSWORD")?);
    sign_in(&cx, &a, &password).await?;
    let (device, _) = this_device(&cx).await?;
    let uid = cx.update(|_, cx| model(cx).auth.read(cx).uid)?;
    mark(format_args!("uid {uid}"));
    let b_name: SharedString = b.clone().into();
    wait_for(&cx, Duration::from_secs(60), "the peer's DM", move |cx| model(cx).dm.list.read(cx).conversations().any(|c| c.username == b_name)).await?;
    let peer = cx.update({
        let b = b.clone();
        move |_, cx| model(cx).dm.list.read(cx).conversations().find(|c| *c.username == *b).map(|c| c.peer)
    })?
    .context("gone")?;
    mark(format_args!("ready {device}"));
    wait_for(&cx, Duration::from_secs(60), "the \"Reconnecting\" banner", |cx| {
        model(cx).connections.read(cx).central == decibell_model::stores::connections::CentralStatus::Reconnecting
    })
    .await?;
    wait_for(&cx, Duration::from_secs(5), "the banner drawn", |_| probes::flag_set("central-banner")).await?;
    cx.log("central's link is cut: \"Connection lost. Reconnecting...\" shows; Log Out now");
    log_out(&cx).await?;
    let notice = decibell_model::events::auth::DEVICE_KEPT;
    wait_for(&cx, Duration::from_secs(10), "the sign-in page's notice", move |cx| model(cx).auth.read(cx).login_notice.as_deref() == Some(notice)).await?;
    wait_for(&cx, Duration::from_secs(5), "the notice drawn", move |_| probes::flag_set("page-sign-in") && probes::text_of("auth-notice").as_deref() == Some(notice)).await?;
    let status = cx.update(|_, cx| model(cx).connections.read(cx).central)?;
    ensure!(status == decibell_model::stores::connections::CentralStatus::Connected, "signed out, the banner's state is still {status:?}");
    cx.log(format_args!("logged out offline: the sign-in page says {notice:?}"));
    mark("logged-out");
    let go = PathBuf::from(env("DECIBELL_USER_DATA_DIR")?).join("go");
    let started = Instant::now();
    while !go.exists() {
        ensure!(started.elapsed() < Duration::from_secs(90), "no go from the test");
        cx.sleep(Duration::from_millis(100)).await;
    }
    sign_in(&cx, &a, &password).await?;
    let status = cx.update(|_, cx| model(cx).connections.read(cx).central)?;
    ensure!(status == decibell_model::stores::connections::CentralStatus::Connected, "signed in again, central's state is {status:?}");
    draw(&cx)?;
    wait_for(&cx, Duration::from_secs(10), "the main view", |_| !probes::flag_set("page-sign-in") && probes::bounds("home").is_some()).await?;
    draw(&cx)?;
    cx.sleep(Duration::from_millis(300)).await;
    ensure!(!probes::flag_set("central-banner") && !probes::flag_set("central-cert-banner"), "the main view shows central's banner after the sign-in");
    ensure!(cx.update(|_, cx| model(cx).auth.read(cx).login_notice.is_none())?, "the notice outlived the sign-in");
    let name: SharedString = b.clone().into();
    cx.update(move |_, cx| {
        actions::dm::open_dm(peer, name, cx);
        actions::dm::open_history(peer, cx);
    })?;
    wait_for(&cx, Duration::from_secs(20), "the conversation's history", move |cx| rows_of(cx, peer).iter().any(|t| t.starts_with("before-")))
        .await?;
    cx.log("signed in again: no banner, the notice gone, and the conversation's history loaded");
    log_out(&cx).await
}

// ── accounts-resume-presence (audit 2, A-8; 2.6) ───────────────────────────────────────────────

async fn resume_presence(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (a, password) = throwaway("rp");
    let b = format!("rq{}", &a[2..]);
    cx.log(format_args!("throwaway accounts {a} (the app) and {b} (the watched peer)"));
    register(&cx, &stack.central, &a, &password).await?;
    register(&cx, &stack.central, &b, &password).await?;
    let proxy = Proxy::start(&stack.central)?;
    let profile = Profile::new("accounts-resume-presence")?;
    let env = [("DECIBELL_TEST_ACCOUNT", a.clone()), ("DECIBELL_TEST_PEER", b.clone()), ("DECIBELL_TEST_PASSWORD", password.clone())];
    let mut app = App1::spawn("accounts-resume-presence", &proxy.addr, &stack, &profile.0, &env)?;
    let uid = app.wait_mark(&cx, "uid", Duration::from_secs(60)).await?;
    let stop = profile.0.join("peer-stop").display().to_string();
    let mut peer = Headless::start(
        "peer",
        &stack.central,
        &["login-as", &b, &password, "wait", "logged-in", "status", "dnd", "dm-send", &format!("uid:{uid}"), "hello", "print", "up", "wait-file", &stop, "logout", "wait", "logged-out"],
    )?;
    peer.line(&cx, "MARK up", Duration::from_secs(60)).await?;
    let result = async {
        app.wait_mark(&cx, "watching", Duration::from_secs(60)).await?;
        proxy.cut();
        cx.log("central cut off from the app by the proxy");
        app.wait_mark(&cx, "stale", Duration::from_secs(60)).await?;
        proxy.restore();
        app.wait_mark(&cx, "back", Duration::from_secs(120)).await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    std::fs::write(&stop, b"")?;
    peer.done(&cx).await?;
    result?;
    app.finish(&cx).await
}

async fn check_resume_presence(cx: TestCx) -> Result<()> {
    use decibell_model::live::presence::DisplayStatus;
    local_only()?;
    let (a, b, password) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PEER")?, env("DECIBELL_TEST_PASSWORD")?);
    sign_in(&cx, &a, &password).await?;
    let me = cx.update(|_, cx| model(cx).auth.read(cx).uid)?;
    mark(format_args!("uid {me}"));
    let b_name: SharedString = b.clone().into();
    wait_for(&cx, Duration::from_secs(60), "the peer's DM", move |cx| model(cx).dm.list.read(cx).conversations().any(|c| c.username == b_name)).await?;
    let peer = cx.update({
        let b = b.clone();
        move |_, cx| model(cx).dm.list.read(cx).conversations().find(|c| *c.username == *b).map(|c| c.peer)
    })?
    .context("gone")?;
    // The open conversation draws the peer (its header, its row): they are watched.
    let name: SharedString = b.clone().into();
    cx.update(move |_, cx| actions::dm::open_dm(peer, name, cx))?;
    let shown = move |cx: &App| model(cx).live.presence.display(me, peer, false, cx);
    wait_for(&cx, Duration::from_secs(20), "the peer's Do Not Disturb", move |cx| shown(cx) == DisplayStatus::Dnd).await?;
    let watched = cx.update(|_, cx| model(cx).live.presence.interest.read(cx).watched())?;
    cx.log(format_args!("the conversation with {b} is open: their status shows Do Not Disturb ({watched} watched)"));
    let epoch = cx.update(|_, cx| model(cx).dm.list.read(cx).resync_epoch())?;
    mark("watching");
    wait_for(&cx, Duration::from_secs(60), "the \"Reconnecting\" banner", |cx| {
        model(cx).connections.read(cx).central == decibell_model::stores::connections::CentralStatus::Reconnecting
    })
    .await?;
    wait_for(&cx, Duration::from_secs(10), "the status to go stale", move |cx| shown(cx) != DisplayStatus::Dnd).await?;
    let stale = cx.update(move |_, cx| shown(cx))?;
    cx.log(format_args!("central cut off: the peer's status is stale ({stale:?})"));
    mark("stale");
    wait_for(&cx, Duration::from_secs(90), "the resume's sign-in", move |cx| model(cx).dm.list.read(cx).resync_epoch() > epoch).await?;
    let t = wait_for(&cx, Duration::from_secs(20), "the peer's Do Not Disturb again", move |cx| shown(cx) == DisplayStatus::Dnd).await?;
    cx.log(format_args!("central back: the peer shows Do Not Disturb again {} ms after the resume's sign-in, with nothing clicked", t.as_millis()));
    mark("back");
    log_out(&cx).await
}

// ── accounts-central-cert (audit 2, A-5; 1.9) ──────────────────────────────────────────────────

/// `socat` relaying TLS on a loopback port of its own (with `pem`'s certificate) to the stack's
/// central: central as it would look re-keyed. Killed when dropped (a process of the test's).
struct TlsRelay {
    addr: String,
    child: std::process::Child,
}

impl TlsRelay {
    fn start(pem: &Path, central: &str) -> Result<TlsRelay> {
        let port = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let child = Command::new("socat")
            .arg(format!("OPENSSL-LISTEN:{port},bind=127.0.0.1,reuseaddr,fork,cert={},verify=0", pem.display()))
            .arg(format!("OPENSSL:{central},verify=0"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("starting socat")?;
        let mut relay = TlsRelay { addr: format!("127.0.0.1:{port}"), child };
        let addr: std::net::SocketAddr = relay.addr.parse()?;
        let started = Instant::now();
        while TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err() {
            if let Some(status) = relay.child.try_wait()? {
                bail!("socat ended ({status})");
            }
            ensure!(started.elapsed() < Duration::from_secs(10), "socat never listened on {addr}");
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(relay)
    }
}

impl Drop for TlsRelay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn central_cert(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    for tool in ["socat", "openssl"] {
        if Command::new(tool).arg("-V").stdout(Stdio::null()).stderr(Stdio::null()).status().is_err()
            && Command::new(tool).arg("version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_err()
        {
            cx.log(format_args!("SKIP: {tool} is not installed"));
            return Ok(());
        }
    }
    let (a, password) = throwaway("cc");
    register(&cx, &stack.central, &a, &password).await?;
    let tls = Profile::new("accounts-central-cert-tls")?;
    let (crt, key) = (tls.0.join("relay.crt"), tls.0.join("relay.key"));
    let out = Command::new("openssl")
        .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=decibell-selftest"])
        .arg("-keyout")
        .arg(&key)
        .arg("-out")
        .arg(&crt)
        .output()?;
    ensure!(out.status.success(), "openssl req: {}", String::from_utf8_lossy(&out.stderr));
    let pem = tls.0.join("relay.pem");
    std::fs::write(&pem, [std::fs::read(&crt)?, std::fs::read(&key)?].concat())?;
    let new = fingerprint(&crt)?;
    let relay = TlsRelay::start(&pem, &stack.central)?;
    let proxy = Proxy::start(&stack.central)?;
    cx.log(format_args!("throwaway account {a}; the app reaches central through {}; the test's TLS relay {} presents {}…", proxy.addr, relay.addr, &new[..16]));
    let profile = Profile::new("accounts-central-cert")?;
    let env = [
        ("DECIBELL_TEST_ACCOUNT", a.clone()),
        ("DECIBELL_TEST_PASSWORD", password.clone()),
        ("DECIBELL_TEST_CERT_NEW", new.clone()),
        ("DECIBELL_TEST_PROXY", proxy.addr.clone()),
    ];
    let mut app = App1::spawn("accounts-central-cert", &proxy.addr, &stack, &profile.0, &env)?;
    app.wait_mark(&cx, "signed-in", Duration::from_secs(60)).await?;
    // Central "re-keyed": the app's next connections reach the relay.
    proxy.set_upstream(&relay.addr);
    proxy.cut();
    proxy.restore();
    cx.log("central's link cut; new connections now reach the relay's certificate");
    app.wait_mark(&cx, "prompted", Duration::from_secs(90)).await?;
    let seen = proxy.accepted();
    app.wait_mark(&cx, "cancelled", Duration::from_secs(60)).await?;
    ensure!(proxy.accepted() == seen, "the core kept reconnecting behind the banner ({} → {} connections)", seen, proxy.accepted());
    cx.log(format_args!("no connection attempt while the prompt and the banner waited ({seen} in all so far)"));
    let result = app.finish(&cx).await;
    drop(relay);
    result
}

async fn check_central_cert(cx: TestCx) -> Result<()> {
    use decibell_model::stores::connections::CentralStatus;
    local_only()?;
    let (a, password, new, at) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PASSWORD")?, env("DECIBELL_TEST_CERT_NEW")?, env("DECIBELL_TEST_PROXY")?);
    sign_in(&cx, &a, &password).await?;
    let epoch = cx.update(|_, cx| model(cx).dm.list.read(cx).resync_epoch())?;
    mark("signed-in");
    let prompt = |cx: &App| model(cx).overlays.read(cx).cert_mismatch.as_ref().map(|n| (format!("{}:{}", n.cert.host, n.cert.port), n.cert.fingerprint.to_string()));
    let t = wait_for(&cx, Duration::from_secs(60), "the certificate prompt", move |cx| prompt(cx).is_some()).await?;
    let (named, presented) = cx.update(move |_, cx| prompt(cx))?.context("the prompt went")?;
    ensure!(named == at && presented == new, "the prompt names {named} / {presented}; central is at {at} with {new}");
    let state = |cx: &App| {
        let c = model(cx).connections.read(cx);
        (c.central, c.central_trouble.as_ref().is_some_and(|t| t.cert.is_some()))
    };
    ensure!(cx.update(move |_, cx| state(cx))? == (CentralStatus::Reconnecting, true), "the banner's state: {:?}", cx.update(move |_, cx| state(cx))?);
    wait_for(&cx, Duration::from_secs(5), "the banner saying why", |_| probes::flag_set("central-cert-banner")).await?;
    cx.log(format_args!("{} ms after the cut: \"Certificate changed\" for {named}, the banner says the certificate changed", t.as_millis()));
    mark("prompted");
    cx.settle().await?;
    draw(&cx)?;
    click_probe(&cx, "cert-cancel").await?;
    wait_for(&cx, Duration::from_secs(10), "the prompt to close", move |cx| prompt(cx).is_none()).await?;
    cx.sleep(Duration::from_secs(5)).await;
    ensure!(cx.update(move |_, cx| state(cx))? == (CentralStatus::Reconnecting, true), "after Cancel: {:?}", cx.update(move |_, cx| state(cx))?);
    draw(&cx)?;
    ensure!(probes::flag_set("central-cert-banner"), "the banner went after Cancel");
    cx.log("Cancel: offline, the banner stays and says why (5 s with no reconnect)");
    mark("cancelled");
    click_probe(&cx, "central-cert-review").await?;
    wait_for(&cx, Duration::from_secs(10), "the prompt again", move |cx| prompt(cx).is_some()).await?;
    cx.settle().await?;
    draw(&cx)?;
    click_probe(&cx, "cert-trust").await?;
    let t = wait_for(&cx, Duration::from_secs(30), "Trust to reconnect and sign in", move |cx| {
        state(cx) == (CentralStatus::Connected, false) && model(cx).dm.list.read(cx).resync_epoch() > epoch
    })
    .await?;
    draw(&cx)?;
    cx.sleep(Duration::from_millis(300)).await;
    ensure!(!probes::flag_set("central-cert-banner") && !probes::flag_set("central-banner"), "a banner after the sign-in");
    let pins = std::fs::read_to_string(PathBuf::from(env("DECIBELL_USER_DATA_DIR")?).join("cert_pins.json")).unwrap_or_default();
    ensure!(pins.contains(&format!("\"{at}\": \"{new}\"")), "cert_pins.json doesn't pin the new certificate: {pins}");
    cx.log(format_args!("Review → Trust new certificate: signed in again {} ms later, no banner; {at} pinned to the new certificate", t.as_millis()));
    log_out(&cx).await
}

// ── accounts-resume-communities (audit 2, A-20; 1.3, 1.7, 4.3) ─────────────────────────────────

async fn resume_communities(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (a, password) = throwaway("rc");
    let renamed = format!("rd{}", &a[2..]);
    let secret = std::fs::read_to_string(dev_dir().join("run/keys/community_secret"))?.trim().to_string();
    register(&cx, &stack.central, &a, &password).await?;
    let mut live = match registered_community(&cx, &a, "test: stays up through a resume (accounts-resume-communities)", &secret).await? {
        Ok(c) => c,
        Err(why) => {
            cx.log(format_args!("SKIP: {why}"));
            return Ok(());
        }
    };
    let mut down = match registered_community(&cx, &a, "test: down through a resume (accounts-resume-communities)", &secret).await? {
        Ok(c) => c,
        Err(why) => {
            cx.log(format_args!("SKIP: {why}"));
            return Ok(());
        }
    };
    cx.log(format_args!(
        "throwaway account {a} (renamed to {renamed} later), owner of the test's communities {} on {} and {} on {}",
        live.name, live.ip, down.name, down.ip
    ));
    let result = async {
        let (live_addr, down_addr) = (format!("{}:8082", live.ip), format!("{}:8082", down.ip));
        let joiner = Headless::start(
            "joiner",
            &stack.central,
            &["login-as", &a, &password, "wait", "logged-in", "connect", &live_addr, "wait", "connected", &live.name, "connect", &down_addr,
              "wait", "connected", &down.name, "logout", "wait", "logged-out"],
        )?;
        joiner.done(&cx).await?;
        let proxy = Proxy::start(&stack.central)?;
        let profile = Profile::new("accounts-resume-communities")?;
        let env = [
            ("DECIBELL_TEST_ACCOUNT", a.clone()),
            ("DECIBELL_TEST_PASSWORD", password.clone()),
            ("DECIBELL_TEST_RENAMED", renamed.clone()),
            ("DECIBELL_TEST_COMMUNITY", live.name.clone()),
            ("DECIBELL_TEST_COMMUNITY_DOWN", down.name.clone()),
        ];
        let mut app = App1::spawn("accounts-resume-communities", &proxy.addr, &stack, &profile.0, &env)?;
        app.wait_mark(&cx, "connected", Duration::from_secs(60)).await?;
        down.stop();
        cx.log(format_args!("{} stopped", down.name));
        app.wait_mark(&cx, "down-seen", Duration::from_secs(60)).await?;
        proxy.cut();
        cx.log("central cut off from the app by the proxy");
        app.wait_mark(&cx, "cut-seen", Duration::from_secs(60)).await?;
        let renamer = Headless::start(
            "renamer",
            &stack.central,
            &["login-as", &a, &password, "wait", "logged-in", "rename", &renamed, &password, "logout", "wait", "logged-out"],
        )?;
        renamer.done(&cx).await?;
        cx.log(format_args!("another device renamed the account to {renamed} while the app was cut off"));
        proxy.restore();
        app.wait_mark(&cx, "resumed", Duration::from_secs(120)).await?;
        down.start(&secret)?;
        cx.log(format_args!("{} listening again", down.name));
        std::fs::write(profile.0.join("down-back"), b"")?;
        app.finish(&cx).await
    }
    .await;
    live.stop();
    down.stop();
    result
}

async fn check_resume_communities(cx: TestCx) -> Result<()> {
    local_only()?;
    let (a, password, renamed) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PASSWORD")?, env("DECIBELL_TEST_RENAMED")?);
    let (live_name, down_name) = (env("DECIBELL_TEST_COMMUNITY")?, env("DECIBELL_TEST_COMMUNITY_DOWN")?);
    let profile = PathBuf::from(env("DECIBELL_USER_DATA_DIR")?);
    sign_in(&cx, &a, &password).await?;
    let me = cx.update(|_, cx| model(cx).auth.read(cx).uid)?;
    let id_of = |name: String| move |cx: &App| model(cx).servers.read(cx).servers().iter().find(|s| *s.name == *name).map(|s| s.id);
    let (live_id, down_id) = (id_of(live_name.clone()), id_of(down_name.clone()));
    wait_for(&cx, Duration::from_secs(30), "both communities connected", move |cx| {
        let c = model(cx).connections.read(cx);
        live_id(cx).is_some_and(|s| c.is_connected(s)) && down_id(cx).is_some_and(|s| c.is_connected(s))
    })
    .await?;
    let (live, down) = cx.update({
        let (l, d) = (id_of(live_name.clone()), id_of(down_name.clone()));
        move |_, cx| (l(cx), d(cx))
    })?;
    let (live, down) = (live.context("gone")?, down.context("gone")?);
    // Our own row in a community's roster: the name that community holds for us.
    let our_name = move |server, cx: &App| {
        model(cx).community(server, cx).and_then(|c| c.roster.read(cx).members().get(&me).map(|m| m.username.to_string()))
    };
    let a1 = a.clone();
    wait_for(&cx, Duration::from_secs(20), "our rows in both rosters", move |cx| {
        our_name(live, cx).as_deref() == Some(a1.as_str()) && our_name(down, cx).as_deref() == Some(a1.as_str())
    })
    .await?;
    let live_epoch = cx.update(move |_, cx| model(cx).chat.channels.read(cx).resync_epoch(live))?;
    cx.log(format_args!("signed in as {a}: {live_name} and {down_name} connected, both name us {a}"));
    mark("connected");
    let id = down.get();
    wait_for(&cx, Duration::from_secs(30), "the stopped community's tile to say so", move |cx| {
        let c = model(cx).connections.read(cx);
        !c.is_connected(down) && c.is_pending(down) && c.trouble(down).is_some()
    })
    .await?;
    let can_t = format!("Can't reach {down_name}. Retrying… Click to try now.");
    let want = can_t.clone();
    wait_for(&cx, Duration::from_secs(5), "its tile's words", move |_| probes::text_of(&format!("server-tile-title:{id}")).as_deref() == Some(want.as_str())).await?;
    cx.log(format_args!("{down_name} dropped: its tile stays and reads {can_t:?}"));
    mark("down-seen");
    let dm_epoch = cx.update(|_, cx| model(cx).dm.list.read(cx).resync_epoch())?;
    wait_for(&cx, Duration::from_secs(60), "the \"Reconnecting\" banner", |cx| {
        model(cx).connections.read(cx).central == decibell_model::stores::connections::CentralStatus::Reconnecting
    })
    .await?;
    mark("cut-seen");
    wait_for(&cx, Duration::from_secs(120), "the resume's sign-in", move |cx| model(cx).dm.list.read(cx).resync_epoch() > dm_epoch).await?;
    let r = renamed.clone();
    wait_for(&cx, Duration::from_secs(10), "our new name from the resume", move |cx| model(cx).auth.read(cx).username.as_deref() == Some(r.as_str())).await?;
    // The live community: the fresh token (with the new name) went to its session in place.
    let r = renamed.clone();
    let t = wait_for(&cx, Duration::from_secs(20), "the live community to name us anew", move |cx| our_name(live, cx).as_deref() == Some(r.as_str())).await?;
    let (epoch_now, still) = cx.update(move |_, cx| (model(cx).chat.channels.read(cx).resync_epoch(live), model(cx).connections.read(cx).is_connected(live)))?;
    ensure!(epoch_now == live_epoch && still, "{live_name} was signed in again by the resume (sign-ins {live_epoch} → {epoch_now}, connected {still})");
    cx.log(format_args!(
        "resumed as {renamed}: {live_name} names us {renamed} {} ms later on the same session (its sign-ins {live_epoch} → {epoch_now})",
        t.as_millis()
    ));
    ensure!(
        !cx.update(move |_, cx| model(cx).connections.read(cx).is_connected(down))?,
        "{down_name} connected while it was down"
    );
    mark("resumed");
    let back = profile.join("down-back");
    let started = Instant::now();
    while !back.exists() {
        ensure!(started.elapsed() < Duration::from_secs(60), "the test never started {down_name} again");
        cx.sleep(Duration::from_millis(100)).await;
    }
    draw(&cx)?;
    click_probe(&cx, &format!("server-tile-retry:{id}")).await?;
    wait_for(&cx, Duration::from_secs(20), "the stopped community to get back in", move |cx| model(cx).connections.read(cx).is_connected(down)).await?;
    let r = renamed.clone();
    wait_for(&cx, Duration::from_secs(20), "it to name us anew", move |cx| our_name(down, cx).as_deref() == Some(r.as_str())).await?;
    cx.log(format_args!("{down_name} back: its reconnect signed in with the fresh token: it names us {renamed}"));
    log_out(&cx).await
}

mod bar;

// ── accounts-community-stale-token (audit 2, V-1; 4.3, 1.3) ───────────────────────────────────

async fn community_stale_token(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (a, password) = throwaway("st");
    let secret = std::fs::read_to_string(dev_dir().join("run/keys/community_secret"))?.trim().to_string();
    register(&cx, &stack.central, &a, &password).await?;
    let mut community = match registered_community(&cx, &a, "test: a reconnect refused for its token (accounts-community-stale-token)", &secret).await? {
        Ok(c) => c,
        Err(why) => {
            cx.log(format_args!("SKIP: {why}"));
            return Ok(());
        }
    };
    cx.log(format_args!("throwaway account {a}, owner of the test's community {} on {}:8082", community.name, community.ip));
    let result = async {
        let address = format!("{}:8082", community.ip);
        let joiner = Headless::start(
            "joiner",
            &stack.central,
            &["login-as", &a, &password, "wait", "logged-in", "connect", &address, "wait", "connected", &community.name, "logout", "wait", "logged-out"],
        )?;
        joiner.done(&cx).await?;
        let proxy = Proxy::start(&stack.central)?;
        let profile = Profile::new("accounts-community-stale-token")?;
        let seam = profile.0.join("stale-token");
        let env = [
            ("DECIBELL_TEST_ACCOUNT", a.clone()),
            ("DECIBELL_TEST_PASSWORD", password.clone()),
            ("DECIBELL_TEST_COMMUNITY", community.name.clone()),
            ("DECIBELL_TEST_STALE_TOKEN_FILE", seam.display().to_string()),
        ];
        let mut app = App1::spawn("accounts-community-stale-token", &proxy.addr, &stack, &profile.0, &env)?;
        app.wait_mark(&cx, "connected", Duration::from_secs(60)).await?;
        // The next reconnect presents a broken token, once.
        std::fs::write(&seam, b"")?;
        proxy.cut();
        cx.log("central cut off from the app; the community restarted (its link to the app drops)");
        app.wait_mark(&cx, "cut-seen", Duration::from_secs(60)).await?;
        community.stop();
        community.start(&secret)?;
        app.wait_mark(&cx, "refused", Duration::from_secs(60)).await?;
        ensure!(!seam.exists(), "the seam was never used: no reconnect presented a token");
        proxy.restore();
        cx.log("central back");
        app.finish(&cx).await
    }
    .await;
    community.stop();
    result
}

async fn check_community_stale_token(cx: TestCx) -> Result<()> {
    use decibell_model::stores::connections::CentralStatus;
    local_only()?;
    let (a, password, name) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PASSWORD")?, env("DECIBELL_TEST_COMMUNITY")?);
    let seam = PathBuf::from(env("DECIBELL_TEST_STALE_TOKEN_FILE")?);
    sign_in(&cx, &a, &password).await?;
    let n = name.clone();
    let server_of = move |cx: &App| model(cx).servers.read(cx).servers().iter().find(|s| *s.name == *n).map(|s| s.id);
    let first = server_of.clone();
    wait_for(&cx, Duration::from_secs(30), "the community connected", move |cx| {
        first(cx).is_some_and(|s| model(cx).connections.read(cx).is_connected(s))
    })
    .await?;
    let server = cx.update(move |_, cx| server_of(cx))?.context("gone")?;
    let connected = move |cx: &App| model(cx).connections.read(cx).is_connected(server);
    let id = server.get();
    // Every toast from here on.
    let shown: std::rc::Rc<std::cell::RefCell<Vec<String>>> = Default::default();
    let _toasts = cx.update({
        let shown = shown.clone();
        move |_, cx| {
            let toasts = model(cx).toasts.clone();
            let mut last = toasts.read(cx).toasts().iter().map(|t| t.id).max().unwrap_or(0);
            cx.observe(&toasts, move |toasts, cx| {
                for t in toasts.read(cx).toasts().iter().filter(|t| t.id > last) {
                    shown.borrow_mut().push(format!("{}: {}", t.title, t.body.as_deref().unwrap_or("")));
                }
                last = toasts.read(cx).toasts().iter().map(|t| t.id).max().unwrap_or(last).max(last);
            })
        }
    })?;
    cx.log(format_args!("signed in as {a}: {name} connected"));
    mark("connected");
    wait_for(&cx, Duration::from_secs(60), "the \"Reconnecting\" banner", |cx| model(cx).connections.read(cx).central == CentralStatus::Reconnecting).await?;
    mark("cut-seen");
    // The community drops and comes back; the reconnect's token is refused (`auth`).
    let waiting = move |cx: &App| {
        let c = model(cx).connections.read(cx);
        !c.is_connected(server) && c.is_pending(server) && c.trouble(server).is_some_and(|t| t.waiting_for_sign_in)
    };
    let t = wait_for(&cx, Duration::from_secs(60), "the refusal (the tile waiting for a fresh sign-in)", move |cx| waiting(cx)).await?;
    ensure!(!seam.exists(), "the refusal came, but the seam wasn't used");
    let words = format!("Can't get into {name} yet: waiting for a fresh sign-in. Retrying… Click to try now.");
    let want = words.clone();
    wait_for(&cx, Duration::from_secs(5), "the tile's words", move |_| probes::text_of(&format!("server-tile-title:{id}")).as_deref() == Some(want.as_str()))
        .await?;
    // It waits: no other try is made with the refused token while central is away.
    cx.sleep(Duration::from_secs(3)).await;
    let (still, membership) = cx.update(move |_, cx| (waiting(cx), model(cx).servers.read(cx).get(server).is_some()))?;
    ensure!(still && membership, "while central is away: waiting {still}, the membership's tile entry {membership}");
    ensure!(shown.borrow().is_empty(), "toasts: {:?}", shown.borrow());
    cx.log(format_args!(
        "the community's refusal ({} ms after the cut was seen): no toast, the tile reads {words:?}, nothing tried again",
        t.as_millis()
    ));
    mark("refused");
    let t = wait_for(&cx, Duration::from_secs(90), "the resume's token to get it in", move |cx| connected(cx)).await?;
    ensure!(shown.borrow().is_empty(), "toasts: {:?}", shown.borrow());
    let n = name.clone();
    wait_for(&cx, Duration::from_secs(5), "the tile's name back", move |_| probes::text_of(&format!("server-tile-title:{id}")).as_deref() == Some(n.as_str())).await?;
    cx.log(format_args!("central back: in again {} ms after the refusal, with nothing clicked, no toast", t.as_millis()));
    // Central still lists the membership.
    log_out(&cx).await?;
    sign_in(&cx, &a, &password).await?;
    wait_for(&cx, Duration::from_secs(30), "the membership at the next sign-in", move |cx| connected(cx)).await?;
    cx.log("signed out and in again: the membership is still listed and connects");
    log_out(&cx).await
}
