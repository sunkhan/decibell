//! The updater: `update.ts`'s state machine without electron-updater. One check at a time on a
//! thread that exists only while it runs; each state goes to the caller as it is reached, in
//! `update.ts`' order: checking → not-available, or available → (self-update) downloading → downloaded,
//! or error.
//!
//! Modes (`detectMode` in `update.ts`):
//! - **disabled**: not a packaged ship build (Electron: `!app.isPackaged`).
//! - **self-update**: the Windows installer's install, a Linux AppImage (`APPIMAGE` set, as the
//!   AppImage runtime does) whose directory is writable, or a writable non-translocated macOS
//!   `.app` bundle (`Kind::MacApp`).
//! - **notify-only**: every other package (the tarball, the `.deb`, the AUR package: the package
//!   manager owns the files): "<v> is available." and "Open release page".
//!
//! Trust (gpui-client/PACKAGING.md, "Updates"): the feed comes over HTTPS from github.com; with a
//! public key baked in, its Ed25519 signature must verify; the download must match the feed's size
//! and SHA-512 before it is staged, and again before it is applied. Nothing is ever run that
//! didn't pass both.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::apply::{Failed, Staged, file_sha512};
use crate::feed::{self, Artifact};
use crate::http::{Client, Rule};
use crate::install::{self, Kind};
use crate::version::Version;

/// The hosts the updater may contact: GitHub and the two hosts its release downloads redirect to.
pub const HOSTS: [&str; 3] = ["github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com"];
/// `kickoffInitialCheck`: the first check, this long after the window's first frame.
pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(5);
/// After each check ends, arm the single one-shot timer for the next automatic check (decision
/// a24 (9), 2026-12-05).
pub const RECHECK_EVERY: Option<Duration> = Some(Duration::from_secs(30 * 60));
/// After a system wake when the re-check interval has already passed: wait this long so the
/// network can come back first.
pub const WAKE_CHECK_DELAY: Duration = Duration::from_secs(30);
/// Resumed attempts within one check before a cut download is reported.
const DOWNLOAD_ATTEMPTS: usize = 3;

/// How late, by the wall clock, the automatic-check timer may fire before the machine is taken to
/// have slept through its deadline. Awake, it fires within milliseconds; across a suspend it is late
/// by the time asleep (Linux's timer doesn't count that time), or right at the resume (Windows'
/// thread-pool timer, if it does), before the network is back.
pub const LATE_TIMER: Duration = Duration::from_secs(10);

/// A check that begins this long after a wake or sooner may have run before the network was back
/// (Wi-Fi often takes tens of seconds to return after a resume): if it fails, it gets one retry
/// after the wake delay. It covers the check the wake itself arms (30 s after it) and one whose
/// time fell due in the first minutes, with room for a busy UI thread; a failure later than this
/// is an ordinary one and waits the interval.
pub const WAKE_RETRY_WINDOW: Duration = Duration::from_secs(2 * 60);

/// How long until the next automatic check: `since` the last check ended by the wall clock
/// (`None`: none has ended; `Err` from `SystemTime`: the clock went back, treated as zero).
pub fn next_check_in(since: Option<Duration>, every: Duration, at_least: Duration) -> Duration {
    match since {
        None => at_least,
        Some(s) if s >= every => at_least,
        Some(s) => (every - s).max(at_least),
    }
}

/// What the automatic-check timer does when it fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerFired {
    /// Check now.
    Check,
    /// No check: arm the timer again, this long from now.
    Rearm(Duration),
}

/// When the automatic checks run (a24 (9)), apart from the app so that every rule has a test. The
/// app's updater keeps one, tells it what happened (its single timer was armed or fired, a check
/// started, ended or could not start, the machine woke) and arms the timer for what it answers.
/// Times are the wall clock's: the timer itself runs on a clock that may stop while the machine
/// sleeps.
///
/// After a wake the network may not be back yet. So a check that fails and that the wake
/// concerns (one it interrupted, or one that began within [`WAKE_RETRY_WINDOW`] after it) is tried
/// once more after the wake delay; the retry, or any later failure, waits the interval. Once per
/// wake: the first such check to end uses it, whether it failed or not.
#[derive(Debug)]
pub struct Schedule {
    every: Duration,
    wake_delay: Duration,
    /// A check is under way: from its start until its last state was handled.
    checking: bool,
    /// When the check under way began.
    check_start: Option<SystemTime>,
    /// The machine woke while that check was under way.
    woke_during_check: bool,
    last_check_end: Option<SystemTime>,
    /// When the armed timer is due.
    due: Option<SystemTime>,
    /// The latest wake (a wake notice, or a timer that fired long past its deadline).
    last_wake: Option<SystemTime>,
    /// That wake's one retry is spent (or a check it concerns has ended).
    wake_used: bool,
}

impl Schedule {
    pub fn new(every: Duration, wake_delay: Duration) -> Self {
        Self {
            every,
            wake_delay,
            checking: false,
            check_start: None,
            woke_during_check: false,
            last_check_end: None,
            due: None,
            last_wake: None,
            wake_used: false,
        }
    }

    /// Whether a check is under way, or one has ended since the start.
    pub fn has_checked(&self) -> bool {
        self.checking || self.last_check_end.is_some()
    }

    /// The timer was armed, `after` from `now` (replacing the one before).
    pub fn armed(&mut self, now: SystemTime, after: Duration) {
        self.due = now.checked_add(after);
    }

    fn wake_at(&mut self, now: SystemTime) {
        self.last_wake = Some(now);
        self.wake_used = false;
    }

    /// The timer fired at `now`. A timer far past its deadline means the machine slept through it
    /// (a wake, whether or not its notice has come): the check waits the wake delay, for the
    /// network to come back.
    pub fn timer_fired(&mut self, now: SystemTime) -> TimerFired {
        let due = self.due.take();
        if due.and_then(|due| now.duration_since(due).ok()).is_some_and(|late| late > LATE_TIMER) {
            self.wake_at(now);
            return TimerFired::Rearm(self.wake_delay);
        }
        TimerFired::Check
    }

    /// A check started at `now` (an automatic one or the person's): the pending timer is dropped.
    pub fn check_started(&mut self, now: SystemTime) {
        self.checking = true;
        self.check_start = Some(now);
        self.woke_during_check = false;
        self.due = None;
    }

    /// An automatic check could not start. `busy`: another check is under way and arms the timer
    /// when it ends (`None`); otherwise (its thread could not be started) the interval, so the
    /// checks go on.
    pub fn check_refused(&self, busy: bool) -> Option<Duration> {
        (!busy).then_some(self.every)
    }

    /// The check ended at `now`, `failed` or not: when the next automatic one is due. The interval,
    /// unless it failed and the latest wake concerns it (it woke during the check, or the check began
    /// at most [`WAKE_RETRY_WINDOW`] after it) and that wake's retry isn't spent: then the wake
    /// delay. A clock set back or forward between the wake and the check puts the check outside the
    /// window (no retry); nothing repeats without a new wake.
    pub fn check_ended(&mut self, now: SystemTime, failed: bool) -> Duration {
        self.checking = false;
        self.last_check_end = Some(now);
        let interrupted = std::mem::take(&mut self.woke_during_check);
        let start = self.check_start.take();
        let soon_after = match (self.last_wake, start) {
            (Some(wake), Some(start)) => start.duration_since(wake).is_ok_and(|after| after <= WAKE_RETRY_WINDOW),
            _ => false,
        };
        let concerned = self.last_wake.is_some() && !self.wake_used && (interrupted || soon_after);
        if concerned {
            self.wake_used = true;
        }
        if failed && concerned { self.wake_delay } else { self.every }
    }

    /// The machine woke at `now`: when the next automatic check is due by the wall clock (the
    /// wake delay once an interval has passed, or none has run; else what is left of the
    /// interval; sooner if the armed timer, a retry say, is due sooner, but never sooner than the
    /// wake delay), or `None` while a check is under way (remembered for its end).
    pub fn woke(&mut self, now: SystemTime) -> Option<Duration> {
        self.wake_at(now);
        if self.checking {
            self.woke_during_check = true;
            return None;
        }
        let since = self.last_check_end.map(|end| now.duration_since(end).unwrap_or_default());
        let by_interval = next_check_in(since, self.every, self.wake_delay);
        let armed = self.due.map(|due| due.duration_since(now).unwrap_or_default().max(self.wake_delay));
        Some(armed.map_or(by_interval, |armed| armed.min(by_interval)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Channel {
    #[default]
    Stable,
    Beta,
}

impl Channel {
    /// Prerelease builds (`-rc.*`, `-beta.*`) default to the Beta channel;
    /// stable builds default to Stable.
    pub fn default_for_version(v: &Version) -> Self {
        if v.is_prerelease() { Self::Beta } else { Self::Stable }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "stable" => Some(Self::Stable),
            "beta" => Some(Self::Beta),
            _ => None,
        }
    }

    pub fn as_setting(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            Self::Stable => env!("DECIBELL_UPDATE_CHANNEL"),
            Self::Beta => env!("DECIBELL_UPDATE_BETA_CHANNEL"),
        }
    }

    /// Reads the persisted `settings.update_channel` from `<profile>/config.json`, falling back
    /// to [`Self::default_for_version`] when missing or invalid.
    pub fn for_profile(profile: &Path, current: &Version) -> Self {
        #[derive(Deserialize)]
        struct PartialSettings {
            update_channel: Option<String>,
        }
        #[derive(Deserialize)]
        struct PartialConfig {
            settings: Option<PartialSettings>,
        }
        std::fs::read(profile.join("config.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<PartialConfig>(crate::install::strip_bom(&bytes)).ok())
            .and_then(|cfg| cfg.settings)
            .and_then(|s| s.update_channel)
            .and_then(|s| Self::parse(&s))
            .unwrap_or_else(|| Self::default_for_version(current))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    SelfUpdate,
    NotifyOnly,
    Disabled,
}

/// `UpdateStatus` of `update.ts`.
#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Idle,
    Checking,
    NotAvailable { checked_at: i64 },
    Available { version: String },
    Downloading { pct: f32, version: String },
    Downloaded { version: String },
    Error { message: String },
}

/// `detectMode()`.
pub fn mode() -> Mode {
    let install = install::current();
    mode_for(
        install::packaged(),
        install.kind,
        std::env::var_os("APPIMAGE").map(PathBuf::from).as_deref(),
        install.bundle.as_deref(),
    )
}

/// `detectMode` for an install: not packaged → disabled; the Windows installer's install, an
/// AppImage whose folder we may write, or a writable non-translocated macOS `.app` bundle →
/// self-update; every other package (tarball, `.deb`, AUR, a read-only AppImage or DMG-mounted /
/// App-Translocated `.app`, a stamp without its `APPIMAGE`) → notify-only.
fn mode_for(
    packaged: bool,
    kind: Option<Kind>,
    appimage: Option<&std::path::Path>,
    bundle: Option<&std::path::Path>,
) -> Mode {
    if !packaged {
        return Mode::Disabled;
    }
    match kind {
        Some(Kind::Nsis) if cfg!(windows) => Mode::SelfUpdate,
        Some(Kind::AppImage) if cfg!(target_os = "linux") && appimage.is_some_and(appimage_writable) => Mode::SelfUpdate,
        Some(Kind::MacApp) if cfg!(target_os = "macos") && bundle.is_some_and(bundle_writable) => Mode::SelfUpdate,
        _ => Mode::NotifyOnly,
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn appimage_writable(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let Some(dir) = path.parent() else { return false };
        let Ok(dir) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return false };
        // SAFETY: a NUL-terminated path; access has no other preconditions.
        path.is_absolute() && path.is_file() && unsafe { libc::access(dir.as_ptr(), libc::W_OK) } == 0
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// A macOS `.app` bundle can update itself only when it is not running under Gatekeeper App
/// Translocation (read-only randomized temp path) and both the bundle and its parent directory
/// (e.g. `/Applications` or `~/Applications`) are writable for atomic rename swap.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn bundle_writable(bundle: &std::path::Path) -> bool {
    if !bundle.is_absolute() || !bundle.is_dir() {
        return false;
    }
    if bundle.to_string_lossy().contains("/AppTranslocation/") {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let Some(parent) = bundle.parent() else { return false };
        let Ok(parent_c) = std::ffi::CString::new(parent.as_os_str().as_bytes()) else { return false };
        let Ok(bundle_c) = std::ffi::CString::new(bundle.as_os_str().as_bytes()) else { return false };
        // SAFETY: NUL-terminated paths; `access` has no other preconditions.
        unsafe {
            libc::access(parent_c.as_ptr(), libc::W_OK) == 0
                && libc::access(bundle_c.as_ptr(), libc::W_OK) == 0
        }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Where and how to check.
#[derive(Debug, Clone)]
pub struct Settings {
    pub feed: Url,
    pub signature: Url,
    pub repo: String,
    pub channel: Channel,
    pub key: Option<[u8; 32]>,
    pub rule: Rule,
    pub hosts: Vec<String>,
    /// `<profile>/update`: the download, its record, the failed version.
    pub dir: PathBuf,
    pub current: Version,
    pub mode: Mode,
}

fn feed_urls(repo: &str, channel: Channel) -> (Url, Url, Rule) {
    #[allow(unused_mut)]
    let mut origin = "https://github.com".to_string();
    #[allow(unused_mut)]
    let mut rule = Rule::hosts(&HOSTS);
    #[cfg(feature = "test-hooks")]
    if let Ok(test_origin) = std::env::var("DECIBELL_TEST_UPDATE_ORIGIN") {
        origin = test_origin.trim_end_matches('/').to_string();
        rule.loopback_http = true;
    }
    let tag = channel.tag();
    let base = format!("{origin}/{repo}/releases/download/{tag}/{}", feed::FEED_FILE);
    (
        Url::parse(&base).expect("a URL from constants"),
        Url::parse(&format!("{base}.sig")).expect("a URL from constants"),
        rule,
    )
}

impl Settings {
    /// The release build's: GitHub, the baked repository, default channel for this build, and key.
    pub fn for_profile(profile: &Path) -> Settings {
        let current = Version::parse(crate::VERSION).expect("build.rs checked the version");
        Self::for_profile_channel(profile, Channel::default_for_version(&current))
    }

    /// Same as [`Self::for_profile`], selecting an explicit [`Channel`] (Stable or Beta).
    pub fn for_profile_channel(profile: &Path, channel: Channel) -> Settings {
        let repo = env!("DECIBELL_UPDATE_REPO").to_string();
        let (feed, signature, rule) = feed_urls(&repo, channel);
        Settings {
            feed,
            signature,
            repo,
            channel,
            key: feed::baked_key(),
            hosts: HOSTS.iter().map(|h| h.to_string()).collect(),
            rule,
            dir: profile.join("update"),
            current: Version::parse(crate::VERSION).expect("build.rs checked the version"),
            mode: mode(),
        }
    }
}

type Report = Box<dyn Fn(Status) + Send + Sync>;

/// One updater per process.
#[derive(Clone)]
pub struct Updater {
    settings: Arc<Mutex<Settings>>,
    busy: Arc<AtomicBool>,
    release_page: Arc<Mutex<String>>,
    notes: Arc<Mutex<Option<String>>>,
}

impl Updater {
    pub fn new(settings: Settings) -> Updater {
        let page = format!("https://github.com/{}/releases", settings.repo);
        Updater {
            settings: Arc::new(Mutex::new(settings)),
            busy: Arc::new(AtomicBool::new(false)),
            release_page: Arc::new(Mutex::new(page)),
            notes: Arc::new(Mutex::new(None)),
        }
    }

    pub fn mode(&self) -> Mode {
        self.settings.lock().unwrap_or_else(|e| e.into_inner()).mode
    }

    pub fn channel(&self) -> Channel {
        self.settings.lock().unwrap_or_else(|e| e.into_inner()).channel
    }

    /// Switch between Stable and Beta channels at runtime. Updates the feed URLs
    /// for subsequent checks and clears any staged download from the previous channel.
    pub fn set_channel(&self, channel: Channel) -> bool {
        let mut s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        if s.channel == channel {
            return false;
        }
        let (feed, signature, rule) = feed_urls(&s.repo, channel);
        s.channel = channel;
        s.feed = feed;
        s.signature = signature;
        s.rule = rule;
        Staged::clear(&s.dir);
        if let Ok(mut n) = self.notes.lock() {
            *n = None;
        }
        true
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The page "Open release page" opens: the last feed's release, else the release list.
    pub fn release_page(&self) -> String {
        self.release_page.lock().map(|p| p.clone()).unwrap_or_default()
    }

    /// Optional release notes from the last parsed feed.
    pub fn notes(&self) -> Option<String> {
        self.notes.lock().ok().and_then(|n| n.clone())
    }

    /// Whether a check is running.
    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    /// Starts a check on its own thread unless one runs or updates are disabled (`false`). Every
    /// state reached goes to `report`, from that thread; the thread ends with the check.
    pub fn check(&self, report: Report) -> bool {
        let settings = self.settings();
        if settings.mode == Mode::Disabled || self.busy.swap(true, Ordering::AcqRel) {
            return false;
        }
        let (busy, page, notes) = (self.busy.clone(), self.release_page.clone(), self.notes.clone());
        let spawned = std::thread::Builder::new().name("decibell-update".into()).spawn(move || {
            report(Status::Checking);
            let last = match run(&settings, &page, &notes, &report) {
                Ok(status) => status,
                Err(message) => Status::Error { message },
            };
            busy.store(false, Ordering::Release);
            report(last);
        });
        if spawned.is_err() {
            self.busy.store(false, Ordering::Release);
            return false;
        }
        true
    }

    /// The check, on the caller's thread (tests).
    pub fn check_blocking(&self, report: &dyn Fn(Status)) -> Status {
        let settings = self.settings();
        report(Status::Checking);
        match run(&settings, &self.release_page, &self.notes, report) {
            Ok(status) => status,
            Err(message) => Status::Error { message },
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

#[derive(Serialize, Deserialize)]
struct FeedOverride {
    feed_url: String,
}

fn override_path(settings: &Settings) -> PathBuf {
    settings.dir.join(format!("feed-override-{}.json", settings.channel.as_setting()))
}

fn read_feed_override(settings: &Settings) -> Option<Url> {
    if settings.key.is_none() {
        return None;
    }
    let bytes = std::fs::read(override_path(settings)).ok()?;
    let rec: FeedOverride = serde_json::from_slice(&bytes).ok()?;
    let parsed = Url::parse(rec.feed_url.trim()).ok()?;
    let rule = settings.rule.any_https();
    rule.allows(&parsed).then_some(parsed)
}

fn write_feed_override(settings: &Settings, url: &Url) {
    let _ = std::fs::create_dir_all(&settings.dir);
    let rec = FeedOverride { feed_url: url.to_string() };
    let _ = crate::apply::write_atomic(&override_path(settings), &serde_json::to_vec(&rec).unwrap_or_default());
}

fn sig_url_for(feed_url: &Url) -> Option<Url> {
    Url::parse(&format!("{feed_url}.sig")).ok()
}

fn fetch_and_verify_feed(
    client: &Client,
    feed_url: &Url,
    sig_url: &Url,
    key: Option<&[u8; 32]>,
) -> Result<Option<Vec<u8>>, String> {
    let feed_bytes = match fetch(client, feed_url, feed::FEED_CAP) {
        Err(e) if e == NOT_FOUND => return Ok(None),
        other => other?,
    };
    let signature = match key {
        Some(_) => Some(fetch(client, sig_url, 1024).map_err(|e| format!("the update feed's signature: {e}"))?),
        None => None,
    };
    feed::verify(&feed_bytes, signature.as_deref(), key)?;
    Ok(Some(feed_bytes))
}

/// Fast feed-check timeouts before applying a staged update at startup / restart, so an offline
/// or unreachable feed falls back quickly to the already-staged download.
const REFRESH_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REFRESH_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Fetches and verifies the active channel feed (honoring any signed server-migration override
/// and one-hop `feed_url` handoff). Returns `Ok(None)` when the channel has no release yet (404).
fn fetch_latest_feed(
    settings: &Settings,
    ua: &str,
    timeouts: Option<(Duration, Duration)>,
) -> Result<Option<(feed::Feed, Version, Option<Artifact>)>, String> {
    let make_client = |rule: Rule| {
        let client = Client::new(rule, ua);
        match timeouts {
            Some((connect, io)) => client.with_timeouts(connect, io),
            None => client,
        }
    };
    let baked_client = make_client(settings.rule.clone());
    let verified = settings.key.is_some();

    // If a previous Ed25519-verified feed migrated this channel to a new origin,
    // check it first and gracefully fall back to the baked URL if unreachable.
    let (mut active_feed_url, feed_bytes) = if let Some(override_url) = read_feed_override(settings) {
        let migrated_client = make_client(settings.rule.any_https());
        let override_sig = sig_url_for(&override_url).ok_or("the migrated feed URL is malformed")?;
        match fetch_and_verify_feed(&migrated_client, &override_url, &override_sig, settings.key.as_ref()) {
            Ok(Some(bytes)) => (override_url, bytes),
            Ok(None) | Err(_) => {
                log::warn!("[update] migrated feed {override_url} unavailable; falling back to baked channel");
                match fetch_and_verify_feed(&baked_client, &settings.feed, &settings.signature, settings.key.as_ref())? {
                    Some(bytes) => (settings.feed.clone(), bytes),
                    None => {
                        log::info!("[update] no native release has been published yet ({})", settings.feed);
                        return Ok(None);
                    }
                }
            }
        }
    } else {
        match fetch_and_verify_feed(&baked_client, &settings.feed, &settings.signature, settings.key.as_ref())? {
            Some(bytes) => (settings.feed.clone(), bytes),
            None => {
                log::info!("[update] no native release has been published yet ({})", settings.feed);
                return Ok(None);
            }
        }
    };

    let (mut feed, mut version, mut artifact) = feed::parse(&feed_bytes, &settings.repo, &settings.hosts, verified)?;

    // Signed server-migration handoff: if an Ed25519-verified feed advertises a new
    // `feed_url`, persist it for future checks and follow it once immediately if it differs.
    if verified
        && let Some(next_url) = feed::verified_feed_url(&feed)
        && next_url != active_feed_url
    {
        write_feed_override(settings, &next_url);
        if let Some(next_sig) = sig_url_for(&next_url) {
            let migrated_client = make_client(settings.rule.any_https());
            if let Ok(Some(next_bytes)) = fetch_and_verify_feed(&migrated_client, &next_url, &next_sig, settings.key.as_ref())
                && let Ok(parsed) = feed::parse(&next_bytes, &settings.repo, &settings.hosts, true)
            {
                active_feed_url = next_url;
                let _ = &active_feed_url;
                feed = parsed.0;
                version = parsed.1;
                artifact = parsed.2;
            }
        }
    }

    Ok(Some((feed, version, artifact)))
}

/// Before applying `staged`, checks the channel feed for a strictly newer release and, if one is
/// available and verifies, downloads and stages it so the client jumps straight to the latest
/// version in that channel instead of stepping through an older staged release first.
///
/// Falls back to `staged` on any network, verification, or download error so offline restarts
/// still apply the already-verified download.
pub fn refresh_staged(settings: &Settings, staged: Staged) -> Staged {
    if settings.mode != Mode::SelfUpdate {
        return staged;
    }
    let Some(staged_ver) = Version::parse(&staged.version) else {
        return staged;
    };
    let ua = format!("Decibell/{} ({})", crate::VERSION, install::platform());
    let feed = match fetch_latest_feed(settings, &ua, Some((REFRESH_CONNECT_TIMEOUT, REFRESH_IO_TIMEOUT))) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => return staged,
        Err(e) => {
            log::info!("[update] pre-apply feed check skipped ({e}); applying staged {}", staged.version);
            return staged;
        }
    };
    let (_, version, artifact) = feed;
    let text = version.to_string();
    if version <= staged_ver || Failed::is(&settings.dir, &text) {
        return staged;
    }
    let Some(artifact) = artifact else {
        return staged;
    };
    log::info!(
        "[update] newer version {text} is available (superseding staged {}); downloading before apply",
        staged.version
    );
    let download_client = if settings.key.is_some() {
        Client::new(settings.rule.any_https(), ua)
    } else {
        Client::new(settings.rule.clone(), ua)
    };
    match download(&download_client, settings, &text, &artifact, &|_| {}) {
        Ok(newer) => newer,
        Err(e) => {
            log::warn!(
                "[update] couldn't fetch newer {text} before apply ({e}); applying staged {}",
                staged.version
            );
            staged
        }
    }
}

/// Returns the last state (reported by the caller); intermediate ones go to `report`.
fn run(
    settings: &Settings,
    page: &Mutex<String>,
    notes_slot: &Mutex<Option<String>>,
    report: &dyn Fn(Status),
) -> Result<Status, String> {
    let ua = format!("Decibell/{} ({})", crate::VERSION, install::platform());
    let verified = settings.key.is_some();
    let Some((feed, version, artifact)) = fetch_latest_feed(settings, &ua, None)? else {
        return Ok(Status::NotAvailable { checked_at: now_ms() });
    };

    if let Ok(mut p) = page.lock() {
        *p = feed::release_page(&feed, &settings.repo, verified);
    }
    if let Ok(mut n) = notes_slot.lock() {
        *n = feed.notes.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    }
    let text = version.to_string();
    if version <= settings.current || Failed::is(&settings.dir, &text) {
        return Ok(Status::NotAvailable { checked_at: now_ms() });
    }
    if settings.mode != Mode::SelfUpdate {
        report(Status::Available { version: text.clone() });
        return Ok(Status::Available { version: text });
    }
    let artifact = artifact.ok_or("this update has no package for this system")?;
    // Already staged and verified for this exact version and hash: return Downloaded directly
    // without emitting an intermediate Available state (keeps periodic re-checks flicker-free).
    if let Some(staged) = Staged::read(&settings.dir)
        && staged.version == text
        && staged.sha512 == artifact.sha512
        && staged.verify(&settings.dir)
    {
        return Ok(Status::Downloaded { version: text });
    }
    report(Status::Available { version: text.clone() });
    let download_client = if verified {
        Client::new(settings.rule.any_https(), ua)
    } else {
        Client::new(settings.rule.clone(), ua)
    };
    download(&download_client, settings, &text, &artifact, report)?;
    Ok(Status::Downloaded { version: text })
}

const NOT_FOUND: &str = "the update feed answered 404";

fn fetch(client: &Client, url: &Url, cap: usize) -> Result<Vec<u8>, String> {
    let (_, response) = client.get(url, &[]).map_err(|e| e.to_string())?;
    if response.status != 200 {
        return Err(format!("the update feed answered {}", response.status));
    }
    response.read_capped(cap).map_err(|e| e.to_string())
}

/// What the partial download is of (so a resumed download never mixes two releases).
#[derive(Serialize, Deserialize, PartialEq)]
struct Partial {
    url: String,
    size: u64,
    sha512: String,
}

/// The file name a download lands under: the URL's last segment, plain characters only.
fn file_name(artifact: &Artifact) -> Result<String, String> {
    let url = Url::parse(&artifact.url).map_err(|_| "the update's URL is malformed")?;
    let name = url.path_segments().and_then(|mut s| s.next_back()).unwrap_or_default().to_string();
    let plain = !name.is_empty()
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if plain { Ok(name) } else { Err("the update's file name is malformed".into()) }
}

/// Downloads (resuming a partial download of the same file), checks size and SHA-512, stages it.
fn download(client: &Client, settings: &Settings, version: &str, artifact: &Artifact, report: &dyn Fn(Status)) -> Result<Staged, String> {
    let dir = &settings.dir;
    std::fs::create_dir_all(dir).map_err(|e| format!("couldn't create {}: {e}", dir.display()))?;
    let name = file_name(artifact)?;
    let expected = feed::sha512(artifact)?;

    // Already here from an earlier check (electron-updater's cached download)?
    let previous_staged = Staged::read(dir);
    if let Some(staged) = &previous_staged
        && staged.version == version
        && staged.sha512 == artifact.sha512
        && staged.verify(dir)
    {
        return Ok(staged.clone());
    }
    // Keep any previously staged version intact until the newer download verifies, so a failed
    // or interrupted download never wipes an update that was already ready to install.

    let partial = dir.join(format!("{name}.partial"));
    let record = dir.join(format!("{name}.partial.json"));
    let this = Partial { url: artifact.url.clone(), size: artifact.size, sha512: artifact.sha512.clone() };
    let same = std::fs::read(&record).ok().and_then(|b| serde_json::from_slice::<Partial>(&b).ok()).is_some_and(|p| p == this);
    if !same {
        let _ = std::fs::remove_file(&partial);
        crate::apply::write_atomic(&record, &serde_json::to_vec(&this).unwrap_or_default()).map_err(|e| e.to_string())?;
    }

    let progress = Progress::new(version, artifact.size, report);
    let mut last_error = String::new();
    for attempt in 0..DOWNLOAD_ATTEMPTS {
        match fetch_into(client, artifact, &partial, &progress) {
            Ok(()) => {
                last_error.clear();
                break;
            }
            Err(e) => {
                log::warn!("[update] download attempt {} failed: {e}", attempt + 1);
                last_error = e;
            }
        }
    }
    if !last_error.is_empty() {
        return Err(format!("the download was interrupted ({last_error}); it resumes at the next check"));
    }
    let got = file_sha512(&partial).map_err(|e| e.to_string())?;
    if got != expected {
        let _ = std::fs::remove_file(&partial);
        let _ = std::fs::remove_file(&record);
        return Err("the download doesn't match its checksum".into());
    }
    let landed = dir.join(&name);
    std::fs::rename(&partial, &landed).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&record);
    let staged = Staged { version: version.to_string(), file: name.clone(), sha512: artifact.sha512.clone(), timeouts: 0 };
    staged.write(dir).map_err(|e| e.to_string())?;
    if let Some(prev) = previous_staged
        && prev.file != name
        && !prev.file.contains(['/', '\\'])
    {
        let _ = std::fs::remove_file(dir.join(&prev.file));
    }
    Ok(staged)
}

/// One request for what `partial` lacks, appended to it.
fn fetch_into(client: &Client, artifact: &Artifact, partial: &Path, progress: &Progress) -> Result<(), String> {
    let have = std::fs::metadata(partial).map(|m| m.len()).unwrap_or(0);
    if have == artifact.size {
        return Ok(());
    }
    if have > artifact.size {
        let _ = std::fs::remove_file(partial);
        return Err("the partial download is longer than the file".into());
    }
    let url = Url::parse(&artifact.url).map_err(|_| "the update's URL is malformed")?;
    let range = format!("bytes={have}-");
    let headers: Vec<(&str, &str)> = if have > 0 { vec![("Range", range.as_str())] } else { Vec::new() };
    let (_, mut response) = client.get(&url, &headers).map_err(|e| e.to_string())?;
    let mut file = match response.status {
        206 if have > 0 => {
            // `bytes <have>-<last>/<size>`: the rest of this very file.
            let fits = response
                .header("content-range")
                .and_then(|v| v.strip_prefix("bytes "))
                .and_then(|v| v.split_once('-'))
                .is_some_and(|(start, rest)| start.trim() == have.to_string() && rest.ends_with(&format!("/{}", artifact.size)));
            if !fits {
                let _ = std::fs::remove_file(partial);
                return Err("the server resumed at the wrong place".into());
            }
            OpenOptions::new().append(true).open(partial).map_err(|e| e.to_string())?
        }
        200 => File::create(partial).map_err(|e| e.to_string())?,
        416 => {
            let _ = std::fs::remove_file(partial);
            return Err("the server refused to resume".into());
        }
        status => return Err(format!("the download answered {status}")),
    };
    let mut written = if response.status == 206 { have } else { 0 };
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = response.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        written += n as u64;
        if written > artifact.size {
            return Err("the download is longer than the feed says".into());
        }
        file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        progress.at(written);
    }
    file.sync_all().map_err(|e| e.to_string())?;
    if written != artifact.size {
        return Err(format!("the connection ended at {written} of {} bytes", artifact.size));
    }
    Ok(())
}

/// `download-progress`, at most once per whole percent or every 250 ms.
struct Progress<'a> {
    version: String,
    size: u64,
    report: &'a dyn Fn(Status),
    last: Mutex<(i64, Instant)>,
}

impl<'a> Progress<'a> {
    fn new(version: &str, size: u64, report: &'a dyn Fn(Status)) -> Self {
        Progress { version: version.to_string(), size, report, last: Mutex::new((-1, Instant::now())) }
    }

    fn at(&self, bytes: u64) {
        let pct = bytes as f64 * 100.0 / self.size.max(1) as f64;
        let Ok(mut last) = self.last.lock() else { return };
        if pct.floor() as i64 > last.0 || last.1.elapsed() >= Duration::from_millis(250) {
            *last = (pct.floor() as i64, Instant::now());
            (self.report)(Status::Downloading { pct: pct as f32, version: self.version.clone() });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `detectMode` by install: deb, AUR and the tarball only say an update is available; an
    /// AppImage updates itself while its folder is ours to write, and only says so in a read-only
    /// folder (or without its `APPIMAGE`); nothing outside a package.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_mode_follows_the_install() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let writable = dir.path().join("rw/Decibell.AppImage");
        let read_only = dir.path().join("ro/Decibell.AppImage");
        for file in [&writable, &read_only] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"x").unwrap();
        }
        std::fs::set_permissions(read_only.parent().unwrap(), std::fs::Permissions::from_mode(0o555)).unwrap();
        // SAFETY: geteuid has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        assert_eq!(mode_for(false, Some(Kind::AppImage), Some(&writable), None), Mode::Disabled);
        for kind in [Kind::Deb, Kind::Aur, Kind::Tarball, Kind::Nsis, Kind::MacApp] {
            assert_eq!(mode_for(true, Some(kind), None, None), Mode::NotifyOnly, "{kind:?}");
        }
        assert_eq!(mode_for(true, None, None, None), Mode::NotifyOnly);
        assert_eq!(mode_for(true, Some(Kind::AppImage), Some(&writable), None), Mode::SelfUpdate);
        assert_eq!(mode_for(true, Some(Kind::AppImage), None, None), Mode::NotifyOnly, "no APPIMAGE");
        if !root {
            assert_eq!(mode_for(true, Some(Kind::AppImage), Some(&read_only), None), Mode::NotifyOnly, "a read-only folder");
        }
        std::fs::set_permissions(read_only.parent().unwrap(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mode_rules_on_macos() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let rw_app = dir.path().join("rw/Decibell.app");
        let ro_app = dir.path().join("ro/Decibell.app");
        let translocated_app = dir.path().join("AppTranslocation/XYZ/d/Decibell.app");
        for app in [&rw_app, &ro_app, &translocated_app] {
            std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        }
        std::fs::set_permissions(ro_app.parent().unwrap(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let root = unsafe { libc::geteuid() } == 0;

        assert_eq!(mode_for(false, Some(Kind::MacApp), None, Some(&rw_app)), Mode::Disabled);
        assert_eq!(mode_for(true, Some(Kind::MacApp), None, Some(&rw_app)), Mode::SelfUpdate);
        assert_eq!(mode_for(true, Some(Kind::MacApp), None, None), Mode::NotifyOnly, "no bundle");
        assert_eq!(
            mode_for(true, Some(Kind::MacApp), None, Some(&translocated_app)),
            Mode::NotifyOnly,
            "App Translocation must fall back to notify-only"
        );
        if !root {
            assert_eq!(
                mode_for(true, Some(Kind::MacApp), None, Some(&ro_app)),
                Mode::NotifyOnly,
                "read-only parent (e.g. mounted DMG)"
            );
        }
        std::fs::set_permissions(ro_app.parent().unwrap(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    use crate::feed::tests::{key, sign};
    use crate::http::tests::{loopback, serve};
    use base64::Engine as _;
    use sha2::Digest as _;
    use std::sync::atomic::AtomicUsize;

    const REPO: &str = "o/r";

    struct Release {
        payload: Vec<u8>,
        feed: Vec<u8>,
        sig: Vec<u8>,
    }

    fn release(origin: &str, version: &str, payload: Vec<u8>, sha_of: &[u8]) -> Release {
        let sha = base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(sha_of));
        let feed = format!(
            r#"{{"schema":1,"version":"{version}","release_page":"https://github.com/{REPO}/releases/tag/native-v{version}","files":{{"{}":{{"url":"{origin}/{REPO}/releases/download/native-v{version}/Decibell-{version}.bin","size":{},"sha512":"{sha}"}}}}}}"#,
            feed::artifact_key(),
            payload.len()
        )
        .into_bytes();
        let sig = sign(&key(), &feed);
        Release { payload, feed, sig }
    }

    /// A fixture GitHub: the feed and signature on the channel, the file on its release; the file
    /// answers ranges, and is cut after `cut_at` bytes on the first `cuts` requests.
    fn github(release: Arc<Mutex<Release>>, cut_at: usize, cuts: usize) -> (crate::http::tests::Fixture, Arc<AtomicUsize>) {
        let downloads = Arc::new(AtomicUsize::new(0));
        let counter = downloads.clone();
        let fixture = serve(move |head, _| {
            let release = release.lock().unwrap();
            let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
            let ok = |body: &[u8]| [format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes(), body.to_vec()].concat();
            if path.ends_with("/native-latest/decibell-native.json") {
                return ok(&release.feed);
            }
            if path.ends_with("/native-latest/decibell-native.json.sig") {
                return ok(&release.sig);
            }
            if path.contains("/releases/download/native-v") {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                let from = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Range: bytes="))
                    .and_then(|r| r.trim_end_matches('-').trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let total = release.payload.len();
                let body = &release.payload[from..];
                let status = if from > 0 {
                    format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{total}\r\n", total - 1)
                } else {
                    "HTTP/1.1 200 OK\r\n".to_string()
                };
                let mut reply = format!("{status}Content-Length: {}\r\n\r\n", body.len()).into_bytes();
                if n < cuts {
                    // The connection drops partway: a short body.
                    reply.extend_from_slice(&body[..cut_at.min(body.len())]);
                } else {
                    reply.extend_from_slice(body);
                }
                return reply;
            }
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()
        });
        (fixture, downloads)
    }

    fn settings(origin: &str, dir: &Path, mode: Mode, key_baked: bool) -> Settings {
        let base = format!("{origin}/{REPO}/releases/download/native-latest/{}", feed::FEED_FILE);
        Settings {
            feed: Url::parse(&base).unwrap(),
            signature: Url::parse(&format!("{base}.sig")).unwrap(),
            repo: REPO.into(),
            channel: Channel::Stable,
            key: key_baked.then(|| key().verifying_key().to_bytes()),
            rule: loopback(),
            hosts: vec!["github.com".into()],
            dir: dir.to_path_buf(),
            current: Version::parse("0.0.1").unwrap(),
            mode,
        }
    }

    fn statuses(updater: &Updater) -> (Vec<Status>, Status) {
        let seen = Mutex::new(Vec::new());
        let last = updater.check_blocking(&|s| seen.lock().unwrap().push(s));
        (seen.into_inner().unwrap(), last)
    }

    /// The same payload, its URLs on the fixture's origin (known once it listens).
    fn republish(rel: &Arc<Mutex<Release>>, origin: &str) {
        let payload = rel.lock().unwrap().payload.clone();
        *rel.lock().unwrap() = release(origin, "99.1.0", payload.clone(), &payload);
    }

    fn pending_release(origin_holder: &str) -> Arc<Mutex<Release>> {
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        Arc::new(Mutex::new(release(origin_holder, "99.1.0", payload.clone(), &payload)))
    }

    /// A fixture repository with Electron's releases interleaved with native ones: whichever
    /// release GitHub flags as latest, the native updater reads only its own channel, never
    /// `releases/latest`, never an `ev*` tag or Electron's `latest*.yml`.
    #[test]
    fn electron_releases_and_the_latest_flag_are_ignored() {
        for latest in ["ev0.9.9", "native-v99.1.0"] {
            let dir = tempfile::tempdir().unwrap();
            let rel = pending_release("");
            let latest_tag = latest.to_string();
            let inner = github(rel.clone(), 0, 0).0;
            // A front that answers what Electron's updater asks for and passes the rest on.
            let base = inner.base.clone();
            let fixture = serve(move |head, body| {
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                if path.ends_with("/releases/latest") {
                    return format!("HTTP/1.1 302 Found\r\nLocation: /{REPO}/releases/tag/{latest_tag}\r\nContent-Length: 0\r\n\r\n").into_bytes();
                }
                if path.contains("/releases/download/ev") || path.ends_with(".yml") {
                    let yml = b"version: 0.9.9\npath: Decibell-0.9.9.AppImage\n";
                    return [format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", yml.len()).into_bytes(), yml.to_vec()].concat();
                }
                use std::io::{Read as _, Write as _};
                let mut upstream = std::net::TcpStream::connect(base.trim_start_matches("http://")).unwrap();
                upstream.write_all(head.as_bytes()).unwrap();
                upstream.write_all(b"\r\n").unwrap();
                upstream.write_all(body).unwrap();
                let mut reply = Vec::new();
                upstream.read_to_end(&mut reply).unwrap();
                reply
            });
            republish(&rel, &fixture.base);
            let updater = Updater::new(settings(&fixture.base, dir.path(), Mode::SelfUpdate, true));
            let (_, last) = statuses(&updater);
            assert_eq!(last, Status::Downloaded { version: "99.1.0".into() }, "latest = {latest}");
            for request in fixture.requests.lock().unwrap().iter() {
                let path = request.split_whitespace().nth(1).unwrap_or("");
                assert!(!path.ends_with("/releases/latest") && !path.contains("/ev") && !path.ends_with(".yml"), "latest = {latest}: asked for {path}");
            }
        }
    }

    #[test]
    fn no_native_release_yet_is_no_update() {
        let dir = tempfile::tempdir().unwrap();
        // Only Electron's releases exist: the channel's feed is missing.
        let fixture = serve(|_, _| b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec());
        let updater = Updater::new(settings(&fixture.base, dir.path(), Mode::SelfUpdate, true));
        let (seen, last) = statuses(&updater);
        assert_eq!(seen, vec![Status::Checking]);
        assert!(matches!(last, Status::NotAvailable { .. }), "{last:?}");
    }

    #[test]
    fn no_update_when_the_feed_is_not_newer() {
        let dir = tempfile::tempdir().unwrap();
        let rel = Arc::new(Mutex::new(release("", "0.0.1", vec![], &[])));
        let (fixture, downloads) = github(rel.clone(), 0, 0);
        *rel.lock().unwrap() = release(&fixture.base, "0.0.1", b"x".to_vec(), b"x");
        let updater = Updater::new(settings(&fixture.base, dir.path(), Mode::SelfUpdate, true));
        let (seen, last) = statuses(&updater);
        assert_eq!(seen, vec![Status::Checking]);
        assert!(matches!(last, Status::NotAvailable { .. }), "{last:?}");
        assert_eq!(downloads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn available_downloaded_verified_staged() {
        let dir = tempfile::tempdir().unwrap();
        let rel = pending_release("");
        let (fixture, _) = github(rel.clone(), 0, 0);
        republish(&rel, &fixture.base);
        let updater = Updater::new(settings(&fixture.base, dir.path(), Mode::SelfUpdate, true));
        let (seen, last) = statuses(&updater);
        assert_eq!(seen[0], Status::Checking);
        assert_eq!(seen[1], Status::Available { version: "99.1.0".into() });
        assert!(seen[2..].iter().all(|s| matches!(s, Status::Downloading { .. })), "{seen:?}");
        assert!(matches!(seen.last(), Some(Status::Downloading { pct, .. }) if *pct >= 99.9));
        assert_eq!(last, Status::Downloaded { version: "99.1.0".into() });
        let staged = Staged::read(dir.path()).expect("staged");
        assert!(staged.verify(dir.path()));
        assert_eq!(std::fs::read(staged.path(dir.path())).unwrap(), rel.lock().unwrap().payload);
        assert_eq!(updater.release_page(), "https://github.com/o/r/releases/tag/native-v99.1.0");
        // A second check finds it staged and downloads nothing.
        let requests = fixture.requests.lock().unwrap().len();
        let (_, last) = statuses(&updater);
        assert_eq!(last, Status::Downloaded { version: "99.1.0".into() });
        assert!(fixture.requests.lock().unwrap()[requests..].iter().all(|r| !r.contains("native-v99.1.0/")));
    }

    #[test]
    fn a_tampered_download_is_refused_and_nothing_is_staged() {
        let dir = tempfile::tempdir().unwrap();
        let rel = Arc::new(Mutex::new(release("", "99.1.0", vec![], &[])));
        let (fixture, _) = github(rel.clone(), 0, 0);
        // The feed promises one file's hash; the server sends another of the same size.
        *rel.lock().unwrap() = release(&fixture.base, "99.1.0", b"evil bytes".to_vec(), b"good bytes");
        let updater = Updater::new(settings(&fixture.base, dir.path(), Mode::SelfUpdate, true));
        let (_, last) = statuses(&updater);
        assert_eq!(last, Status::Error { message: "the download doesn't match its checksum".into() });
        assert!(Staged::read(dir.path()).is_none());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "nothing left behind");
    }

    #[test]
    fn a_bad_signature_is_refused_before_anything_is_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        let rel = Arc::new(Mutex::new(release("", "99.1.0", vec![], &[])));
        let (fixture, downloads) = github(rel.clone(), 0, 0);
        {
            let mut r = rel.lock().unwrap();
            *r = release(&fixture.base, "99.1.0", b"x".to_vec(), b"x");
            r.sig = sign(&ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]), &r.feed);
        }
        let updater = Updater::new(settings(&fixture.base, dir.path(), Mode::SelfUpdate, true));
        let (seen, last) = statuses(&updater);
        assert_eq!(seen, vec![Status::Checking], "no 'available' for an unsigned feed");
        assert_eq!(last, Status::Error { message: "the update feed's signature doesn't match".into() });
        assert_eq!(downloads.load(Ordering::SeqCst), 0);
        // Without a baked key the same feed is accepted (HTTPS + SHA-512 only, as electron-updater).
        let updater = Updater::new(settings(&fixture.base, dir.path(), Mode::SelfUpdate, false));
        let (_, last) = statuses(&updater);
        assert_eq!(last, Status::Downloaded { version: "99.1.0".into() });
    }

    #[test]
    fn a_cut_download_resumes_where_it_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let rel = pending_release("");
        // Two cuts in a row: the third attempt of the same check completes it, with ranges.
        let (fixture, downloads) = github(rel.clone(), 100_000, 2);
        republish(&rel, &fixture.base);
        let updater = Updater::new(settings(&fixture.base, dir.path(), Mode::SelfUpdate, true));
        let (_, last) = statuses(&updater);
        assert_eq!(last, Status::Downloaded { version: "99.1.0".into() });
        assert_eq!(downloads.load(Ordering::SeqCst), 3);
        let requests = fixture.requests.lock().unwrap();
        let ranges: Vec<_> = requests.iter().filter_map(|r| r.lines().find(|l| l.starts_with("Range:"))).collect();
        assert_eq!(ranges, vec!["Range: bytes=100000-", "Range: bytes=200000-"]);
        assert!(Staged::read(dir.path()).unwrap().verify(dir.path()));
    }

    #[test]
    fn a_download_cut_on_every_attempt_resumes_at_the_next_check() {
        let dir = tempfile::tempdir().unwrap();
        let rel = pending_release("");
        let (fixture, _) = github(rel.clone(), 50_000, 3);
        republish(&rel, &fixture.base);
        let updater = Updater::new(settings(&fixture.base, dir.path(), Mode::SelfUpdate, true));
        let (_, last) = statuses(&updater);
        assert!(matches!(&last, Status::Error { message } if message.starts_with("the download was interrupted")), "{last:?}");
        let partial = std::fs::metadata(dir.path().join("Decibell-99.1.0.bin.partial")).unwrap().len();
        assert_eq!(partial, 150_000, "three cut attempts kept 3 × 50,000 bytes");
        let (_, last) = statuses(&updater);
        assert_eq!(last, Status::Downloaded { version: "99.1.0".into() });
        let last_range = fixture.requests.lock().unwrap().iter().rev().find_map(|r| r.lines().find(|l| l.starts_with("Range:")).map(str::to_string));
        assert_eq!(last_range.as_deref(), Some("Range: bytes=150000-"));
    }

    #[test]
    fn notify_only_reports_available_and_downloads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let rel = Arc::new(Mutex::new(release("", "99.1.0", vec![], &[])));
        let (fixture, downloads) = github(rel.clone(), 0, 0);
        *rel.lock().unwrap() = release(&fixture.base, "99.1.0", b"x".to_vec(), b"x");
        let updater = Updater::new(settings(&fixture.base, dir.path(), Mode::NotifyOnly, true));
        let (seen, last) = statuses(&updater);
        assert_eq!(seen, vec![Status::Checking, Status::Available { version: "99.1.0".into() }]);
        assert_eq!(last, Status::Available { version: "99.1.0".into() });
        assert_eq!(downloads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_version_that_failed_to_start_is_not_offered_again() {
        let dir = tempfile::tempdir().unwrap();
        let rel = Arc::new(Mutex::new(release("", "99.1.0", vec![], &[])));
        let (fixture, _) = github(rel.clone(), 0, 0);
        *rel.lock().unwrap() = release(&fixture.base, "99.1.0", b"x".to_vec(), b"x");
        Failed { version: "99.1.0".into(), reason: "r".into(), shown: true }.write(dir.path());
        let updater = Updater::new(settings(&fixture.base, dir.path(), Mode::SelfUpdate, true));
        let (_, last) = statuses(&updater);
        assert!(matches!(last, Status::NotAvailable { .. }), "{last:?}");
    }

    #[test]
    fn one_check_at_a_time_and_none_when_disabled() {
        let dir = tempfile::tempdir().unwrap();
        // A feed server that never answers keeps the first check busy.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let updater = Updater::new(settings(&origin, dir.path(), Mode::SelfUpdate, false));
        assert!(updater.check(Box::new(|_| {})));
        assert!(updater.busy());
        assert!(!updater.check(Box::new(|_| {})), "a second check while one runs is ignored");
        let disabled = Updater::new(settings(&origin, dir.path(), Mode::Disabled, false));
        assert!(!disabled.check(Box::new(|_| panic!("no state in a disabled build"))));
        drop(listener);
    }

    #[test]
    fn next_check_in_counts_from_the_last_check() {
        let thirty_mins = Duration::from_secs(30 * 60);
        let ten_mins = Duration::from_secs(10 * 60);
        let wake = WAKE_CHECK_DELAY;
        assert_eq!(RECHECK_EVERY, Some(thirty_mins));
        assert_eq!(wake, Duration::from_secs(30));
        assert_eq!(next_check_in(None, thirty_mins, wake), wake);
        assert_eq!(next_check_in(Some(Duration::ZERO), thirty_mins, wake), thirty_mins);
        assert_eq!(next_check_in(Some(ten_mins), thirty_mins, wake), Duration::from_secs(20 * 60));
        assert_eq!(next_check_in(Some(thirty_mins), thirty_mins, wake), wake);
        assert_eq!(next_check_in(Some(Duration::from_secs(60 * 60)), thirty_mins, wake), wake);
        assert_eq!(next_check_in(Some(thirty_mins - Duration::from_secs(10)), thirty_mins, wake), wake);
    }

    const HOUR: Duration = Duration::from_secs(60 * 60);

    fn schedule() -> Schedule {
        Schedule::new(6 * HOUR, WAKE_CHECK_DELAY)
    }

    fn at(hours: u64, seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + hours * 3600 + seconds)
    }

    /// As the app does: a check from `start` to `end`, then the timer armed for what it answers.
    fn check(s: &mut Schedule, start: SystemTime, end: SystemTime, failed: bool) -> Duration {
        s.check_started(start);
        let next = s.check_ended(end, failed);
        s.armed(end, next);
        next
    }

    /// As the app does: a wake, then the timer armed for what it answers.
    fn wake(s: &mut Schedule, now: SystemTime) -> Option<Duration> {
        let next = s.woke(now);
        if let Some(next) = next {
            s.armed(now, next);
        }
        next
    }

    /// F5: a wake that finds a check under way is remembered; if that check fails (it may have
    /// started before the network was back) the next one comes after the wake delay, not 6 h later.
    #[test]
    fn a_failed_check_the_machine_woke_during_is_tried_again_after_the_wake_delay() {
        let mut s = schedule();
        s.check_started(at(0, 0));
        assert_eq!(s.woke(at(0, 1)), None, "no timer while a check is under way");
        assert_eq!(s.check_ended(at(0, 5), true), WAKE_CHECK_DELAY);
        // Once: the retry that fails again waits the interval.
        s.check_started(at(0, 35));
        assert_eq!(s.check_ended(at(0, 40), true), 6 * HOUR);
        // A check the machine woke during that succeeds: the interval.
        s.check_started(at(0, 3590));
        assert_eq!(s.woke(at(1, 0)), None);
        assert_eq!(s.check_ended(at(1, 3), false), 6 * HOUR);
        // A failed check without a wake near it: the interval (no retry, no backoff).
        s.check_started(at(7, 0));
        assert_eq!(s.check_ended(at(7, 3), true), 6 * HOUR);
    }

    /// The owner's case (fixes review, B2): the wake comes while nothing runs and arms a check 30 s
    /// later; the network isn't back, the check fails: one retry after the wake delay; that fails
    /// too: the interval, and nothing more until the next wake.
    #[test]
    fn a_check_a_wake_armed_that_fails_is_retried_once_then_waits_the_interval() {
        let mut s = schedule();
        s.check_started(at(0, 0));
        s.check_ended(at(0, 1), false);
        assert_eq!(s.woke(at(9, 0)), Some(WAKE_CHECK_DELAY));
        s.check_started(at(9, 30));
        assert_eq!(s.check_ended(at(9, 31), true), WAKE_CHECK_DELAY, "the check the wake armed failed");
        s.check_started(at(9, 61));
        assert_eq!(s.check_ended(at(9, 62), true), 6 * HOUR, "the retry failed too");
        s.check_started(at(15, 62));
        assert_eq!(s.check_ended(at(15, 63), true), 6 * HOUR);
        // The retry that succeeds: the interval.
        assert_eq!(s.woke(at(30, 0)), Some(WAKE_CHECK_DELAY));
        s.check_started(at(30, 30));
        assert_eq!(s.check_ended(at(30, 31), true), WAKE_CHECK_DELAY);
        s.check_started(at(30, 61));
        assert_eq!(s.check_ended(at(30, 62), false), 6 * HOUR);
        // A timer that fired long past its deadline is a wake too (its notice may not come first).
        s.armed(at(30, 62), 6 * HOUR);
        assert_eq!(s.timer_fired(at(50, 0)), TimerFired::Rearm(WAKE_CHECK_DELAY));
        s.check_started(at(50, 30));
        assert_eq!(s.check_ended(at(50, 31), true), WAKE_CHECK_DELAY);
        s.check_started(at(50, 61));
        assert_eq!(s.check_ended(at(50, 62), true), 6 * HOUR);
    }

    /// Only a check near a wake gets the retry: one beginning later than the window after it, or
    /// with no wake at all, waits the interval; and the first check the wake concerns spends it,
    /// even when it succeeds (the person's Check now failing a minute later waits the interval).
    #[test]
    fn a_failure_with_no_wake_near_it_waits_the_interval() {
        let mut s = schedule();
        s.check_started(at(0, 0));
        assert_eq!(s.check_ended(at(0, 0), true), 6 * HOUR, "no wake yet");
        assert_eq!(s.woke(at(1, 0)), Some(5 * HOUR));
        s.check_started(at(1, 0) + WAKE_RETRY_WINDOW + Duration::from_secs(1));
        assert_eq!(s.check_ended(at(1, 200), true), 6 * HOUR, "begun after the window");
        assert_eq!(s.woke(at(10, 0)), Some(WAKE_CHECK_DELAY));
        s.check_started(at(10, 30));
        assert_eq!(s.check_ended(at(10, 31), false), 6 * HOUR);
        s.check_started(at(10, 90));
        assert_eq!(s.check_ended(at(10, 91), true), 6 * HOUR, "the wake was spent by the check that succeeded");
    }

    /// Each wake has its own one retry; a wake while a retry is pending keeps it (never later),
    /// and gives the retry's check its own one.
    #[test]
    fn two_wakes_each_get_their_one_retry() {
        let mut s = schedule();
        for w in [at(10, 0), at(20, 0)] {
            assert_eq!(wake(&mut s, w), Some(WAKE_CHECK_DELAY));
            let secs = |n| w + Duration::from_secs(n);
            assert_eq!(check(&mut s, secs(30), secs(31), true), WAKE_CHECK_DELAY);
            assert_eq!(check(&mut s, secs(61), secs(62), true), 6 * HOUR);
        }
        // A second wake 9 s after the first one's check failed: the pending retry stays (in at
        // least the wake delay), and is that wake's one retry-able check.
        assert_eq!(wake(&mut s, at(40, 0)), Some(WAKE_CHECK_DELAY));
        assert_eq!(check(&mut s, at(40, 30), at(40, 31), true), WAKE_CHECK_DELAY);
        assert_eq!(wake(&mut s, at(40, 40)), Some(WAKE_CHECK_DELAY), "the retry kept, not 6 h");
        assert_eq!(check(&mut s, at(40, 70), at(40, 71), true), WAKE_CHECK_DELAY);
        assert_eq!(check(&mut s, at(40, 101), at(40, 102), true), 6 * HOUR);
        // A wake with a 6-hour timer pending: what is left of it, by the wall clock.
        assert_eq!(wake(&mut s, at(41, 102)), Some(5 * HOUR));
    }

    /// A clock set back or forward between a wake and a check puts the check outside the window:
    /// no retry; and failures without a new wake never chain retries.
    #[test]
    fn a_clock_set_back_or_forward_makes_no_retry_storm() {
        let mut s = schedule();
        assert_eq!(s.woke(at(10, 0)), Some(WAKE_CHECK_DELAY));
        s.check_started(at(9, 0));
        assert_eq!(s.check_ended(at(9, 1), true), 6 * HOUR, "the clock went back an hour");
        assert_eq!(s.woke(at(20, 0)), Some(WAKE_CHECK_DELAY));
        s.check_started(at(44, 30));
        assert_eq!(s.check_ended(at(44, 31), true), 6 * HOUR, "the clock went a day forward");
        // Many failures in a row with no new wake: every one waits the interval.
        assert_eq!(s.woke(at(60, 0)), Some(WAKE_CHECK_DELAY));
        let mut next = Vec::new();
        for i in 0..10 {
            s.check_started(at(60, 30 + 2 * i));
            next.push(s.check_ended(at(60, 31 + 2 * i), true));
        }
        assert_eq!(next[0], WAKE_CHECK_DELAY);
        assert!(next[1..].iter().all(|n| *n == 6 * HOUR), "{next:?}");
    }

    /// Automatic checks keep running on schedule even when an update is already downloaded, so a
    /// newer release in the same channel supersedes the staged download cleanly.
    #[test]
    fn the_timer_checks_on_schedule_and_waits_wake_delay_when_late() {
        let mut s = schedule();
        s.armed(at(0, 0), 6 * HOUR);
        assert_eq!(s.timer_fired(at(6, 0)), TimerFired::Check);
        s.armed(at(6, 0), 6 * HOUR);
        assert_eq!(s.timer_fired(at(20, 0)), TimerFired::Rearm(WAKE_CHECK_DELAY));
        s.armed(at(20, 0), WAKE_CHECK_DELAY);
        assert_eq!(s.timer_fired(at(20, 30)), TimerFired::Check);
    }

    /// A wake counts from the last check's end by the wall clock (the timer underneath may not
    /// have counted the time asleep): an interval or more ago, or no check yet, the wake delay;
    /// less, what is left; a clock that went back, the whole interval.
    #[test]
    fn a_wake_arms_the_timer_from_the_last_checks_end_by_the_wall_clock() {
        let mut s = schedule();
        assert!(!s.has_checked());
        assert_eq!(s.woke(at(0, 0)), Some(WAKE_CHECK_DELAY), "no check has run");
        s.check_started(at(9, 3590));
        assert!(s.has_checked());
        assert_eq!(s.check_ended(at(10, 0), false), 6 * HOUR);
        assert_eq!(s.woke(at(17, 0)), Some(WAKE_CHECK_DELAY), "7 h asleep");
        assert_eq!(s.woke(at(16, 0)), Some(WAKE_CHECK_DELAY), "exactly the interval");
        assert_eq!(s.woke(at(11, 0)), Some(5 * HOUR));
        assert_eq!(s.woke(at(15, 3590)), Some(WAKE_CHECK_DELAY), "10 s left: never sooner than the delay");
        assert_eq!(s.woke(at(9, 0)), Some(6 * HOUR), "the clock went back");
    }

    /// The Windows case the wake notice may come after: a timer that fires far past its deadline
    /// (the machine slept through it) waits the wake delay instead of checking at once; one a few
    /// seconds late, or early by a clock that went back, checks.
    #[test]
    fn a_timer_that_fires_long_after_its_deadline_waits_the_wake_delay() {
        let mut s = schedule();
        s.armed(at(0, 0), 6 * HOUR);
        assert_eq!(s.timer_fired(at(6, 2)), TimerFired::Check);
        s.armed(at(0, 0), 6 * HOUR);
        assert_eq!(s.timer_fired(at(6, 0) + LATE_TIMER + Duration::from_secs(1)), TimerFired::Rearm(WAKE_CHECK_DELAY));
        s.armed(at(0, 0), 6 * HOUR);
        assert_eq!(s.timer_fired(at(14, 0)), TimerFired::Rearm(WAKE_CHECK_DELAY));
        // Its own timer then fires on time: the check.
        s.armed(at(14, 0), WAKE_CHECK_DELAY);
        assert_eq!(s.timer_fired(at(14, 30)), TimerFired::Check);
        s.armed(at(10, 0), 6 * HOUR);
        assert_eq!(s.timer_fired(at(15, 0)), TimerFired::Check, "the clock went back an hour");
        // A check drops the pending deadline: a timer that fires anyway is not taken as late.
        s.armed(at(0, 0), 6 * HOUR);
        s.check_started(at(0, 0));
        s.check_ended(at(0, 1), false);
        assert_eq!(s.timer_fired(at(30, 0)), TimerFired::Check);
    }

    /// An automatic check that could not start: behind one under way, that one arms the timer; when
    /// its thread failed to start, the interval, so the checks don't stop.
    #[test]
    fn a_timed_check_that_cannot_start_keeps_the_checks_going() {
        let s = schedule();
        assert_eq!(s.check_refused(true), None);
        assert_eq!(s.check_refused(false), Some(6 * HOUR));
    }

    #[test]
    fn channel_defaults_follow_prerelease_status() {
        assert_eq!(Channel::default_for_version(&Version::parse("0.9.0").unwrap()), Channel::Stable);
        assert_eq!(Channel::default_for_version(&Version::parse("0.9.0-rc.1").unwrap()), Channel::Beta);
        assert_eq!(Channel::parse("beta"), Some(Channel::Beta));
        assert_eq!(Channel::parse("stable"), Some(Channel::Stable));
        assert_eq!(Channel::parse("nightly"), None);
    }

    #[test]
    fn signed_feed_migrates_to_new_server_and_persists_override() {
        let dir = tempfile::tempdir().unwrap();
        let payload = b"new-server-binary-bytes".to_vec();
        let sha = base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(&payload));

        // New self-hosted update server (completely different path, no GitHub layout).
        let new_server = serve({
            let payload = payload.clone();
            let sha = sha.clone();
            move |head, _| {
                let path = head.split_whitespace().nth(1).unwrap_or("");
                let ok = |body: &[u8]| [format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes(), body.to_vec()].concat();
                if path == "/files/decibell-9.9.9.exe" {
                    return ok(&payload);
                }
                let origin = head.lines().find_map(|l| l.strip_prefix("Host: ")).unwrap_or("127.0.0.1").trim();
                let feed = format!(
                    r#"{{"schema":1,"version":"9.9.9","notes":"Self-hosted migration works!","files":{{"{}":{{"url":"http://{origin}/files/decibell-9.9.9.exe","size":{},"sha512":"{sha}"}}}}}}"#,
                    feed::artifact_key(),
                    payload.len()
                )
                .into_bytes();
                let sig = sign(&key(), &feed);
                if path == "/channel/decibell-native.json" {
                    return ok(&feed);
                }
                if path == "/channel/decibell-native.json.sig" {
                    return ok(&sig);
                }
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()
            }
        });
        let migrated_feed_url = format!("{}/channel/decibell-native.json", new_server.base);

        // Old GitHub pointer feed carrying signed `feed_url`.
        let pointer_feed = format!(
            r#"{{"schema":1,"version":"0.0.1","feed_url":"{migrated_feed_url}","files":{{}}}}"#
        )
        .into_bytes();
        let pointer_sig = sign(&key(), &pointer_feed);
        let old_hits = Arc::new(AtomicUsize::new(0));
        let old_hits_cb = old_hits.clone();
        let old_github = serve(move |head, _| {
            let path = head.split_whitespace().nth(1).unwrap_or("");
            let ok = |body: &[u8]| [format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes(), body.to_vec()].concat();
            if path.ends_with("/native-latest/decibell-native.json") {
                old_hits_cb.fetch_add(1, Ordering::SeqCst);
                return ok(&pointer_feed);
            }
            if path.ends_with("/native-latest/decibell-native.json.sig") {
                return ok(&pointer_sig);
            }
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()
        });

        let updater = Updater::new(settings(&old_github.base, dir.path(), Mode::SelfUpdate, true));
        let (_, last) = statuses(&updater);
        assert_eq!(last, Status::Downloaded { version: "9.9.9".into() });
        assert_eq!(updater.notes().as_deref(), Some("Self-hosted migration works!"));
        assert_eq!(old_hits.load(Ordering::SeqCst), 1);

        // Next check goes directly to the migrated server without hitting old GitHub again.
        let (_, second) = statuses(&updater);
        assert_eq!(second, Status::Downloaded { version: "9.9.9".into() });
        assert_eq!(old_hits.load(Ordering::SeqCst), 1, "persisted override bypassed old GitHub");
    }

    #[test]
    fn recheck_supersedes_staged_version_and_preserves_old_staged_on_download_failure() {
        let dir = tempfile::tempdir().unwrap();
        let v1_payload = b"decibell-99.1.0-installer".to_vec();
        let v3_payload = b"decibell-99.3.0-installer-latest".to_vec();
        let rel = Arc::new(Mutex::new(release("", "99.1.0", v1_payload.clone(), &v1_payload)));
        let (fixture, downloads) = github(rel.clone(), 0, 0);
        *rel.lock().unwrap() = release(&fixture.base, "99.1.0", v1_payload.clone(), &v1_payload);

        let updater = Updater::new(settings(&fixture.base, dir.path(), Mode::SelfUpdate, true));
        let (_, first) = statuses(&updater);
        assert_eq!(first, Status::Downloaded { version: "99.1.0".into() });
        assert_eq!(downloads.load(Ordering::SeqCst), 1);

        // Re-checking while feed is still 99.1.0 emits no Available flicker and downloads nothing.
        let (seen, second) = statuses(&updater);
        assert_eq!(seen, vec![Status::Checking]);
        assert_eq!(second, Status::Downloaded { version: "99.1.0".into() });
        assert_eq!(downloads.load(Ordering::SeqCst), 1);

        // If 99.3.0 has a bad checksum, the already-staged 99.1.0 stays intact on disk.
        *rel.lock().unwrap() = release(&fixture.base, "99.3.0", b"corrupt".to_vec(), &v3_payload);
        let (_, failed) = statuses(&updater);
        assert!(matches!(failed, Status::Error { .. }), "{failed:?}");
        let kept = Staged::read(dir.path()).expect("previous staged version preserved");
        assert_eq!(kept.version, "99.1.0");
        assert!(kept.verify(dir.path()));

        // Once 99.3.0 verifies cleanly, it atomically supersedes 99.1.0 (skipping 99.2.0) and
        // deletes the superseded installer file.
        *rel.lock().unwrap() = release(&fixture.base, "99.3.0", v3_payload.clone(), &v3_payload);
        let (_, upgraded) = statuses(&updater);
        assert_eq!(upgraded, Status::Downloaded { version: "99.3.0".into() });
        let staged = Staged::read(dir.path()).expect("newer staged version");
        assert_eq!(staged.version, "99.3.0");
        assert!(staged.verify(dir.path()));
        assert!(!dir.path().join("Decibell-99.1.0.bin").exists(), "old staged file removed");
    }

    #[test]
    fn refresh_staged_jumps_to_latest_and_falls_back_when_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let v1_payload = b"staged-99.1.0".to_vec();
        let v5_payload = b"latest-99.5.0".to_vec();
        let rel = Arc::new(Mutex::new(release("", "99.1.0", v1_payload.clone(), &v1_payload)));
        let (fixture, _) = github(rel.clone(), 0, 0);
        *rel.lock().unwrap() = release(&fixture.base, "99.1.0", v1_payload.clone(), &v1_payload);

        let cfg = settings(&fixture.base, dir.path(), Mode::SelfUpdate, true);
        let updater = Updater::new(cfg.clone());
        assert_eq!(statuses(&updater).1, Status::Downloaded { version: "99.1.0".into() });
        let staged_v1 = Staged::read(dir.path()).unwrap();

        // Feed still at 99.1.0: refresh_staged keeps 99.1.0 untouched.
        assert_eq!(refresh_staged(&cfg, staged_v1.clone()), staged_v1);

        // Feed jumps straight to 99.5.0: refresh_staged downloads 99.5.0 before apply.
        *rel.lock().unwrap() = release(&fixture.base, "99.5.0", v5_payload.clone(), &v5_payload);
        let refreshed = refresh_staged(&cfg, staged_v1.clone());
        assert_eq!(refreshed.version, "99.5.0");
        assert!(refreshed.verify(dir.path()));
        assert!(!dir.path().join("Decibell-99.1.0.bin").exists());

        // Offline / unreachable feed: falls back immediately to the already-staged 99.5.0.
        let offline = settings("http://127.0.0.1:9", dir.path(), Mode::SelfUpdate, true);
        assert_eq!(refresh_staged(&offline, refreshed.clone()), refreshed);
    }

    #[test]
    fn channel_for_profile_reads_config_json_and_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let stable = Version::parse("0.9.20").unwrap();
        let rc = Version::parse("0.9.20-rc.1").unwrap();
        assert_eq!(Channel::for_profile(dir.path(), &stable), Channel::Stable);
        assert_eq!(Channel::for_profile(dir.path(), &rc), Channel::Beta);

        std::fs::write(dir.path().join("config.json"), r#"{"settings":{"update_channel":"beta"}}"#).unwrap();
        assert_eq!(Channel::for_profile(dir.path(), &stable), Channel::Beta);

        std::fs::write(dir.path().join("config.json"), r#"{"settings":{"update_channel":"stable"}}"#).unwrap();
        assert_eq!(Channel::for_profile(dir.path(), &rc), Channel::Stable);
    }
}
