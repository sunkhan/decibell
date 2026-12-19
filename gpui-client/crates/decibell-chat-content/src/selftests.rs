//! The content self-tests, against the local test stack (`tools/dev/README.md`) as `perf2`.
//!
//! Each `content-*` self-test starts the app again in a child — `decibell --check content-… --login
//! perf2` with its own temporary profile, the stack's `DECIBELL_CENTRAL` and `DECIBELL_TEST_PROBES=1`
//! — and passes when the check inside it does (the shell's pattern). They need a `dev-local` binary,
//! refuse a non-loopback `DECIBELL_CENTRAL` and skip, saying so, when the stack is down. Nothing they
//! do stays on the stack: the GIF upload is deleted again, the link and invite messages are routed
//! into the client only, nothing is joined.

use std::io::{BufRead as _, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use decibell_harness::{Frames, SelfTest, TestCx};
use decibell_model::stores::navigation::ActiveView;
use decibell_model::{ChannelId, Model, ServerId, actions};
use gpui::{App, Entity, Modifiers, point, px};

use crate::pictures::{Look, Pictures};

const ACCOUNT: &str = "perf2";

pub fn selftests() -> Vec<SelfTest> {
    vec![
        SelfTest {
            name: "content-images-live",
            about: "#general (local stack): placeholders first, every visible picture loads, no row moves, frames only for the swaps",
            run: |cx| Box::pin(parent(cx, "content-images-live")),
        },
        SelfTest {
            name: "content-scroll-images",
            about: "#general scrolled into history at 3000 px/s with its pictures: frame intervals and missed frames",
            run: |cx| Box::pin(parent(cx, "content-scroll-images")),
        },
        SelfTest {
            name: "content-cache-bound",
            about: "500 picture rows of #general: decoded pictures stay in budget, memory returns after leaving",
            run: |cx| Box::pin(parent(cx, "content-cache-bound")),
        },
        SelfTest {
            name: "content-gif",
            about: "an uploaded GIF animates only while visible and the window shows it, and a > 4 MiB GIF scrolled away and back replays without refetching (then deleted)",
            run: |cx| Box::pin(parent(cx, "content-gif")),
        },
        SelfTest {
            name: "content-viewer",
            about: "the viewer over #clips' gallery: open, zoom, pan, next / previous, copy, Esc",
            run: |cx| Box::pin(parent(cx, "content-viewer")),
        },
        SelfTest {
            name: "content-viewer-tools",
            about: "the viewer over #clips' gallery: exactly the clicked message's pictures, idle after the fly-in and the fly-out, End / Home, + / − / 0, the wheel zooming toward the pointer, R and the rotate button (a tool's press never closes the viewer), the minimap's press and drag, Ctrl+S and the save button (the file as stored), Open in browser on a link picture (recorded, not opened)",
            run: |cx| Box::pin(parent(cx, "content-viewer-tools")),
        },
        SelfTest {
            name: "content-viewer-too-large",
            about: "a picture over the decode caps in the viewer (two pictures of a few dozen bytes claiming 9000 × 9000 with real thumbnails, one declaring that size, one declaring 1400 × 1400; uploaded to #off-topic, deleted again): \"Too large to show at full size\" and Save original, no Retry or spinner, the thumbnail on the stage, the declared one's original never fetched for viewing, zoom / pan / rotate fetch and decode nothing, Copy image refused with its toast, Save original and Ctrl+S write the original byte for byte (owner decision a14)",
            run: |cx| Box::pin(parent(cx, "content-viewer-too-large")),
        },
        SelfTest {
            name: "content-embed",
            about: "a link to a loopback page unfurls into a card; the Privacy toggle hides it and brings it back; the same link from a sender without EMBED_LINKS has no card",
            run: |cx| Box::pin(parent(cx, "content-embed")),
        },
        SelfTest {
            name: "content-invite",
            about: "invite cards: Design Lab's resolves from central with Join (not joined), and still shows with link previews off and from a sender without EMBED_LINKS; Daily Gaming's shows Joined with Open; an unknown code shows Invalid invite with Join disabled",
            run: |cx| Box::pin(parent(cx, "content-invite")),
        },
        SelfTest {
            name: "content-scroll-fixture",
            about: "240 picture rows (memory fetcher, 20 ms answers, real decodes off the UI thread) scrolled at 3000 px/s: frame intervals and missed frames",
            run: |cx| Box::pin(fixture_parent(cx, "content-scroll-fixture")),
        },
        SelfTest {
            name: "content-retention",
            about: "the community's retention sweep reaching an open list (CHANNEL_PRUNED as the server sends it): pruned rows above the one being read leave without a jump, a purged picture becomes its tombstone \"name (deleted by retention policy)\" (audit 2, B-5)",
            run: |cx| Box::pin(fixture_parent(cx, "content-retention")),
        },
        SelfTest {
            name: "content-lone-link",
            about: "a message that is only a media link (the fixture's lone GIF link) draws the picture and no URL text; a picture link with words and a plain link keep their text (audit 2, B-14)",
            run: |cx| Box::pin(fixture_parent(cx, "content-lone-link")),
        },
        SelfTest {
            name: "content-pending-faded",
            about: "a pending bubble is drawn faded: its name, time and text handed to the painter at half the alpha of the same row once settled (the renderer's opacity-50 on the content column; audit 2, B-12)",
            run: |cx| Box::pin(fixture_parent(cx, "content-pending-faded")),
        },
        SelfTest {
            name: "content-rows",
            about: "every row's top and height on the content fixture channels (written to $DECIBELL_CHAT_ROWS_DIR for the Electron comparison)",
            run: |cx| Box::pin(fixture_parent(cx, "content-rows")),
        },
        SelfTest {
            name: "media-live",
            about: "#off-topic (local stack): a clip uploaded as perf2 plays from the attachment service's range reader (picture, sound into the null sink, a seek), then the message is deleted",
            run: |cx| Box::pin(parent(cx, "media-live")),
        },
        crate::media_live_selftests::SEALED,
        crate::media_live_selftests::MEMORY,
        SelfTest {
            name: "media-idle",
            about: "video and audio cards on screen, nothing playing: 0 frames in 5 s, no player, decoder or sink thread",
            run: |cx| Box::pin(fixture_parent(cx, "media-idle")),
        },
        SelfTest {
            name: "media-video-play",
            about: "a click on a video card (fixture, null audio sink): first picture, pictures at the file's rate with no list frames, pause = nothing runs, resume, seek, the end; which decoder; memory before / during / after",
            run: |cx| Box::pin(fixture_parent(cx, "media-video-play")),
        },
        SelfTest {
            name: "media-audio-play",
            about: "an audio attachment (fixture, null sink): plays, the mirrored time advances, pause, seek, the end; the device stream closes when silent",
            run: |cx| Box::pin(fixture_parent(cx, "media-audio-play")),
        },
        SelfTest {
            name: "media-resume-volume",
            about: "the video's volume bar and mute button save the volume (config.json) and the next video starts with it; a video left part-way reads \"Paused at 0:02\" and a click plays it on from there (fixture, null audio sink)",
            run: |cx| Box::pin(fixture_parent(cx, "media-resume-volume")),
        },
        SelfTest {
            name: "media-persist",
            about: "a playing video's row scrolled away: the file plays on, no picture is presented; scrolled back: pictures again; another channel: stopped (the renderer's clearChannel); a second video replaces the first, audio plays beside video",
            run: |cx| Box::pin(fixture_parent(cx, "media-persist")),
        },
        SelfTest {
            name: "media-poster",
            about: "a played video's card shows the frame it stopped on (the slot kept, no read-back): there after it stops, 0 frames at rest with it on screen, the next play resumes, gone with the channel and its textures with it",
            run: |cx| Box::pin(fixture_parent(cx, "media-poster")),
        },
        SelfTest {
            name: "media-keys",
            about: "the audio card's focus and Space, its Failed to load line and the retry; the video's keys (Space, the arrows, F, Escape), F's controls against the platform's pointer (on the video: up; elsewhere or none: down), the fullscreen download button, the controls' 300 ms fade and 0 list frames after it (fixture, null audio sink)",
            run: |cx| Box::pin(fixture_parent(cx, "media-keys")),
        },
    ]
}

pub fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "content-images-live", about: "(in the app)", run: |cx| Box::pin(check_images_live(cx)) },
        SelfTest { name: "content-scroll-images", about: "(in the app)", run: |cx| Box::pin(check_scroll(cx)) },
        SelfTest { name: "content-cache-bound", about: "(in the app)", run: |cx| Box::pin(check_cache_bound(cx)) },
        SelfTest { name: "content-gif", about: "(in the app)", run: |cx| Box::pin(check_gif(cx)) },
        SelfTest { name: "content-viewer", about: "(in the app)", run: |cx| Box::pin(check_viewer(cx)) },
        SelfTest { name: "content-viewer-tools", about: "(in the app)", run: |cx| Box::pin(crate::viewer_selftests::check_viewer_tools(cx)) },
        SelfTest { name: "content-viewer-too-large", about: "(in the app)", run: |cx| Box::pin(crate::viewer_selftests::check_viewer_too_large(cx)) },
        SelfTest { name: "content-embed", about: "(in the app)", run: |cx| Box::pin(check_embed(cx)) },
        SelfTest { name: "content-invite", about: "(in the app)", run: |cx| Box::pin(check_invite(cx)) },
        SelfTest { name: "content-rows", about: "(in the app)", run: |cx| Box::pin(check_rows(cx)) },
        SelfTest { name: "content-lone-link", about: "(in the app)", run: |cx| Box::pin(check_lone_link(cx)) },
        SelfTest { name: "content-retention", about: "(in the app)", run: |cx| Box::pin(check_retention(cx)) },
        SelfTest { name: "content-pending-faded", about: "(in the app)", run: |cx| Box::pin(check_pending_faded(cx)) },
        SelfTest { name: "content-scroll-fixture", about: "(in the app)", run: |cx| Box::pin(check_scroll_fixture(cx)) },
        SelfTest { name: "media-live", about: "(in the app)", run: |cx| Box::pin(check_media_live(cx)) },
        SelfTest { name: "media-sealed", about: "(in the app)", run: |cx| Box::pin(crate::media_live_selftests::check_sealed(cx)) },
        SelfTest { name: "media-memory", about: "(in the app)", run: |cx| Box::pin(crate::media_live_selftests::check_memory(cx)) },
        crate::media_perf::CHECK,
        SelfTest { name: "media-idle", about: "(in the app)", run: |cx| Box::pin(check_media_idle(cx)) },
        SelfTest { name: "media-video-play", about: "(in the app)", run: |cx| Box::pin(check_media_video(cx)) },
        SelfTest { name: "media-audio-play", about: "(in the app)", run: |cx| Box::pin(check_media_audio(cx)) },
        SelfTest { name: "media-persist", about: "(in the app)", run: |cx| Box::pin(check_media_persist(cx)) },
        SelfTest { name: "media-resume-volume", about: "(in the app)", run: |cx| Box::pin(check_media_resume(cx)) },
        SelfTest { name: "media-poster", about: "(in the app)", run: |cx| Box::pin(check_media_poster(cx)) },
        SelfTest { name: "media-keys", about: "(in the app)", run: |cx| Box::pin(check_media_keys(cx)) },
    ]
}

// ── The parents ─────────────────────────────────────────────────────────────────────────────

struct Stack {
    central: String,
    password: String,
    accounts: serde_json::Value,
}

fn stack() -> Result<Option<Stack>> {
    let dev = std::env::var_os("DECIBELL_DEV_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache/decibell-dev"));
    let path = dev.join("run/accounts.json");
    let Ok(text) = std::fs::read_to_string(&path) else { return Ok(None) };
    let accounts: serde_json::Value = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let central = std::env::var("DECIBELL_CENTRAL").ok().or_else(|| accounts["central"].as_str().map(str::to_string)).context("no central address")?;
    let password = accounts["password"].as_str().context("accounts.json has no password")?.to_string();
    let host = central.rsplit_once(':').map_or(central.as_str(), |(h, _)| h);
    let loopback = host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    ensure!(loopback, "DECIBELL_CENTRAL={central} is not loopback: the content tests run against the local stack only");
    let reachable = central.parse::<std::net::SocketAddr>().ok().is_some_and(|addr| std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok());
    Ok(reachable.then_some(Stack { central, password, accounts }))
}

/// A private session bus with nothing on it, for as long as it is held (as `chat-live`'s).
struct EmptyBus {
    pid: u32,
    address: String,
}

impl EmptyBus {
    /// The environment that points a child at this bus. Nothing off Linux, where the client
    /// has no session bus to be kept away from.
    fn environment(&self) -> Vec<(&'static str, String)> {
        if self.address.is_empty() {
            Vec::new()
        } else {
            vec![("DBUS_SESSION_BUS_ADDRESS", self.address.clone())]
        }
    }

    fn start(dir: &Path) -> Result<EmptyBus> {
        if !cfg!(target_os = "linux") {
            return Ok(EmptyBus { pid: 0, address: String::new() });
        }
        let socket = dir.join("bus");
        let config = dir.join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig><type>session</type><listen>unix:path={}</listen>
<policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/></policy></busconfig>"#,
                socket.display()
            ),
        )?;
        let out = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--fork", "--print-pid=1", "--print-address=1"])
            .output()
            .context("starting dbus-daemon")?;
        ensure!(out.status.success(), "dbus-daemon: {}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8_lossy(&out.stdout);
        let mut lines = text.lines();
        let address = lines.next().context("dbus-daemon printed no address")?.to_string();
        let pid = lines.next().and_then(|l| l.trim().parse().ok()).context("dbus-daemon printed no pid")?;
        Ok(EmptyBus { pid, address })
    }
}

impl Drop for EmptyBus {
    fn drop(&mut self) {
        if self.pid != 0 {
            let _ = Command::new("kill").arg(self.pid.to_string()).status();
        }
    }
}

struct Profile(PathBuf);

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn parent(cx: TestCx, check: &'static str) -> Result<()> {
    parent_as(cx, check, ACCOUNT).await
}

/// [`parent`] signed in as another account of the stack.
pub(crate) async fn parent_as(cx: TestCx, check: &'static str, account: &'static str) -> Result<()> {
    let Some(stack) = stack()? else {
        cx.log("SKIP: the local stack is down (tools/dev/local-stack.sh up)");
        return Ok(());
    };
    let profile = Profile(std::env::temp_dir().join(format!("decibell-{check}-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&profile.0);
    std::fs::create_dir_all(profile.0.join("profile"))?;
    std::fs::create_dir_all(profile.0.join("bus"))?;
    // The child's at-rest key must not reach the desktop's keyring (a throwaway profile would
    // leave an item there): it gets a session bus of its own with nothing on it.
    let bus = EmptyBus::start(&profile.0.join("bus"))?;
    let gaming_invite = stack.accounts["communities"].as_array().and_then(|c| c.iter().find(|c| c["name"] == "Daily Gaming")).and_then(|c| c["invite"].as_str()).unwrap_or_default().to_string();
    let design_invite = stack.accounts["communities"].as_array().and_then(|c| c.iter().find(|c| c["name"] == "Design Lab")).and_then(|c| c["invite"].as_str()).unwrap_or_default().to_string();
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--check", check, "--login", account])
        .env("DECIBELL_USER_DATA_DIR", profile.0.join("profile"))
        .envs(bus.environment())
        .env("DECIBELL_TEST_DESKTOP_BUS", std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default())
        .env("DECIBELL_CENTRAL", &stack.central)
        .env("DECIBELL_DEV_PASSWORD", &stack.password)
        .env("DECIBELL_TEST_PROBES", "1")
        .env("DECIBELL_TEST_INVITE", design_invite)
        .env("DECIBELL_TEST_GAMING_INVITE", gaming_invite)
        // Nothing a self-test plays is audible.
        .env("DECIBELL_MEDIA_OUTPUT", "null")
        .env_remove("DECIBELL_PERF")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = command.spawn().context("starting the app")?;
    let (stdout, stderr) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    let (status, out, err) = cx
        .app()
        .background_executor()
        .spawn(async move {
            let err = std::thread::Builder::new()
                .name("decibell-test-stderr".into())
                .spawn(move || std::io::BufReader::new(stderr).lines().map_while(Result::ok).collect::<Vec<_>>())
                .ok();
            let out: Vec<String> = std::io::BufReader::new(stdout).lines().map_while(Result::ok).collect();
            let status = child.wait();
            (status, out, err.and_then(|h| h.join().ok()).unwrap_or_default())
        })
        .await;
    for line in out.iter().filter(|l| !l.starts_with("selftest:")) {
        cx.log(format_args!("│ {line}"));
    }
    if err.iter().any(|l| l.contains("--login refused")) && err.iter().any(|l| l.contains("dev-local")) {
        cx.log("SKIP: this binary has no --login (build with --features dev-local)");
        return Ok(());
    }
    let status = status?;
    if !status.success() {
        for line in err.iter().rev().take(16).rev() {
            cx.log(format_args!("│ stderr: {line}"));
        }
        bail!("{check} failed in the app ({status}, after {:.1} s)", started.elapsed().as_secs_f64());
    }
    Ok(())
}

/// The fixture checks need no stack: a child only so the fixture they install (a memory fetcher,
/// the shell's fixture state) stays out of this process.
pub(crate) async fn fixture_parent(cx: TestCx, check: &'static str) -> Result<()> {
    // An empty profile (no saved sign-in: the app stays signed out), its own empty session bus,
    // and a central nothing listens on.
    let profile = Profile(std::env::temp_dir().join(format!("decibell-{check}-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&profile.0);
    std::fs::create_dir_all(profile.0.join("profile"))?;
    std::fs::create_dir_all(profile.0.join("bus"))?;
    let bus = EmptyBus::start(&profile.0.join("bus"))?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--check", check])
        .env("DECIBELL_USER_DATA_DIR", profile.0.join("profile"))
        .envs(bus.environment())
        .env("DECIBELL_CENTRAL", "127.0.0.1:9")
        // Nothing a self-test plays is audible: the players render into a sink that discards.
        .env("DECIBELL_MEDIA_OUTPUT", "null")
        .env_remove("DECIBELL_PERF")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if check == "media-keys" || check == "transfers-panel-ui" || check == "media-resume-volume" || check == "content-retention" || check == "content-pending-faded" {
        // It presses the audio card and the fullscreen download button where they were drawn.
        command.env("DECIBELL_TEST_PROBES", "1");
    }
    let output = cx.app().background_executor().spawn(async move { command.output() }).await?;
    drop(bus);
    for line in String::from_utf8_lossy(&output.stdout).lines().filter(|l| !l.starts_with("selftest:")) {
        cx.log(format_args!("│ {line}"));
    }
    if !output.status.success() {
        for line in String::from_utf8_lossy(&output.stderr).lines().rev().take(16).collect::<Vec<_>>().into_iter().rev() {
            cx.log(format_args!("│ stderr: {line}"));
        }
        bail!("{check} failed in the app ({})", output.status);
    }
    Ok(())
}

/// A window on a fixture channel of the content crate (its own, closed by the caller).
fn fixture_window(cx: &TestCx, channel: &'static str) -> Result<(TestCx, Entity<crate::screens::ContentPane>)> {
    fixture_window_with(cx, channel, false)
}

/// [`fixture_window`], with the shell's fullscreen video overlay over it when `fullscreen_layer`.
fn fixture_window_with(cx: &TestCx, channel: &'static str, fullscreen_layer: bool) -> Result<(TestCx, Entity<crate::screens::ContentPane>)> {
    use gpui::{AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowDecorations, WindowOptions, size};
    let (handle, pane) = cx.app().update(|cx| -> Result<(gpui::AnyWindowHandle, Entity<crate::screens::ContentPane>)> {
        let bounds = Bounds::centered(None, decibell_ui::outer_window_size(size(px(1280.), px(800.))), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions { title: Some("Decibell content test".into()), appears_transparent: true, traffic_light_position: None }),
            window_decorations: Some(WindowDecorations::Client),
            app_id: Some("decibell".into()),
            ..Default::default()
        };
        let mut pane = None;
        let window = cx.open_window(options, |window, cx| {
            let view = cx.new(|cx| crate::screens::ContentPane::new(channel, window, cx));
            pane = Some(view.clone());
            let over = fullscreen_layer.then(|| cx.new(crate::playback::FullscreenLayer::new).into());
            cx.new(|_| Framed(view.into(), over))
        })?;
        // The app's main window shows the same fixture channel (the shell's fixture state): only
        // this window's cards say where they are (`VideoHosts::only`), else whichever of the
        // two drew last would ("no video card at rest in the fixture channel").
        let hosts = cx.default_global::<crate::player::VideoHosts>();
        hosts.only.set(Some(gpui::AnyWindowHandle::from(window).window_id()));
        hosts.bounds.borrow_mut().clear();
        Ok((window.into(), pane.context("no pane")?))
    })?;
    Ok((TestCx::new(cx.app().clone(), handle), pane))
}

/// The pane in the app's window frame and title bar (as the screens and the app draw it).
struct Framed(gpui::AnyView, Option<gpui::AnyView>);

impl gpui::Render for Framed {
    fn render(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use decibell_ui::ActiveTheme as _;
        use gpui::{ParentElement as _, Styled as _};
        let theme = cx.theme();
        let content = gpui::div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .font_family(theme.font(decibell_ui::FontRole::Sans))
            .text_size(px(theme.scaled.text_body))
            .text_color(theme.color_text_primary)
            .child(decibell_ui::TitleBar::new("Decibell content test"))
            .child(gpui::div().flex_1().min_h_0().child(self.0.clone().cached(gpui::StyleRefinement::default().size_full())))
            .children(self.1.clone());
        decibell_ui::window_frame(content, window, cx)
    }
}

async fn check_scroll_fixture(cx: TestCx) -> Result<()> {
    let (w, pane) = fixture_window(&cx, crate::fixture::GALLERY)?;
    let result = async {
        let list = w.update(|_, cx| pane.read(cx).list.clone())?;
        // Every file made before the run (the memory fetcher encodes on the UI thread), then
        // answers after 20 ms and decodes off the UI thread, as on the network.
        w.update(|_, cx| {
            let fetcher = crate::fixture::fetcher(cx);
            let ids: Vec<i64> = fetcher.attachments.borrow().keys().copied().collect();
            for id in ids {
                for thumb in [0u32, 320, 640, 1280] {
                    let _ = fetcher.answer(&crate::pictures::Source::Attachment { server: ServerId::from_central(decibell_shell::fixture::DAILY_GAMING).wire().into(), id, thumb });
                }
            }
            fetcher.latency.set(Duration::from_millis(20));
            if let Some(p) = Pictures::global(cx) {
                p.update(cx, |p, _| p.set_sync(false));
            }
        })?;
        rest(&w, &list).await?;
        wait_for(&w, Duration::from_secs(10), "the visible pictures", |cx| {
            let (wanted, ready, failed) = visible_pictures(cx);
            wanted > 0 && wanted == ready + failed
        })
        .await?;
        let rows = w.update(|_, cx| list.read(cx).row_count())?;
        let (screen_bytes, screen_count) = w.update(|_, cx| Pictures::global(cx).map(|p| p.read(cx).visible_bytes()))?.unwrap_or_default();
        let scale = w.update(|window, _| window.scale_factor())?;
        cx.log(format_args!("the newest screen: {screen_count} pictures in, {} KB decoded (scale {scale})", screen_bytes / 1024));
        let before = w.update(|_, cx| Pictures::global(cx).map(|p| p.read(cx).stats))?.unwrap_or_default();
        w.update(|_, cx| Pictures::global(cx).map(|p| p.read(cx).take_decode_peak()))?;
        w.update(|_, cx| list.update(cx, |l, cx| l.begin_bench(3000., cx)))?;
        w.sleep(Duration::from_secs(12)).await;
        let recording = w.update(|_, cx| list.update(cx, |l, _| l.end_bench()))?.context("no recording")?;
        let peak = w.update(|_, cx| Pictures::global(cx).map(|p| p.read(cx).take_decode_peak()))?.unwrap_or(0);
        let summary = decibell_chat::bench::summarize(&recording, 3000., 12., None);
        let after = w.update(|_, cx| Pictures::global(cx).map(|p| (p.read(cx).stats, p.read(cx).bytes())))?;
        cx.log(format_args!(
            "{rows} picture rows, 3000 px/s for 12 s: {} frames, interval p50 {:.2} / p99 {:.2} ms, {} missed vsyncs, {} late, rows laid out {}",
            summary["frames"],
            summary["interval_ms"]["p50"].as_f64().unwrap_or(0.),
            summary["interval_ms"]["p99"].as_f64().unwrap_or(0.),
            summary["missed_vsyncs"],
            summary["late_frames"],
            summary["rows_laid_out"]
        ));
        if let Some((stats, (decoded, encoded))) = after {
            cx.log(format_args!(
                "pictures during the run: {} decoded (mean {} µs off the UI thread), {} first paints (mean {} µs on it), {} cancelled, {} evicted; decoded {} KB, encoded {} KB at the end",
                stats.decoded - before.decoded,
                (stats.decode_us - before.decode_us) / (stats.decoded - before.decoded).max(1),
                stats.uploads - before.uploads,
                (stats.upload_us - before.upload_us) / (stats.uploads - before.uploads).max(1),
                stats.cancelled - before.cancelled,
                stats.evicted - before.evicted,
                decoded / 1024,
                encoded / 1024
            ));
        }
        // Audit 2, B-15: a cancelled decode used to hand its slot on while it ran to its end.
        cx.log(format_args!("still decodes executing at once during the scroll: at most {peak} (cap {})", crate::pictures::DECODES));
        ensure!(peak <= crate::pictures::DECODES, "{peak} decodes executed at once (cap {})", crate::pictures::DECODES);
        println!("selftest: scroll-summary {summary}");
        anyhow::Ok(())
    }
    .await;
    let _ = w.update(|window, _| window.remove_window());
    result
}

/// Dumps (id, top, height) of every row of the two content fixture channels as a 1280 px window
/// lays them out, for `tools/electron-captures/chat-rows.mjs … content-attachments-tall
/// content-embeds-tall`.
async fn check_rows(cx: TestCx) -> Result<()> {
    for (name, channel) in [("content-attachments-tall", crate::fixture::ATTACHMENTS), ("content-embeds-tall", crate::fixture::EMBEDS)] {
        let (w, pane) = fixture_window(&cx, channel)?;
        let dump = async {
            let list = w.update(|_, cx| pane.read(cx).list.clone())?;
            rest(&w, &list).await?;
            let (width, height) = w.update(|_, cx| (f32::from(list.read(cx).bounds().size.width), f32::from(list.read(cx).bounds().size.height)))?;
            let rows = w.update(|_, cx| list.update(cx, |l, cx| l.row_tops(cx)))?;
            anyhow::Ok((width, height, rows))
        }
        .await;
        let _ = w.update(|window, _| window.remove_window());
        let (width, height, rows) = dump?;
        let total: f64 = rows.iter().map(|row| row.2 as f64).sum();
        cx.log(format_args!("{name}: {} rows, {total} px, list {width} × {height}", rows.len()));
        ensure!(!rows.is_empty(), "{name} has rows");
        if let Some(dir) = std::env::var_os("DECIBELL_CHAT_ROWS_DIR") {
            let json = serde_json::json!({
                "list": { "width": width, "height": height },
                "rows": rows.iter().map(|(id, top, height)| serde_json::json!({ "id": id, "top": top, "height": height })).collect::<Vec<_>>(),
            });
            std::fs::write(Path::new(&dir).join(format!("{name}-rows.json")), serde_json::to_vec_pretty(&json)?)?;
        }
    }
    Ok(())
}

/// B-14: `MessageBubble`'s `textHidden`: a message that is only a media link whose preview is a
/// picture shows the picture and hides its URL.
async fn check_lone_link(cx: TestCx) -> Result<()> {
    let (w, pane) = fixture_window(&cx, crate::fixture::EMBEDS)?;
    let result = async {
        let list = w.update(|_, cx| pane.read(cx).list.clone())?;
        rest(&w, &list).await?;
        // The fixture's #off-topic, ids in order: 4 is dave's lone GIF link, 5 a picture link with
        // words, 9 a link with nothing to show.
        let body = |id: i64| {
            let list = list.clone();
            w.update(move |_, cx| list.update(cx, |l, cx| l.row_body_text(id, cx)))
        };
        let started = Instant::now();
        let lone = loop {
            let text = body(4)?.context("no row 4")?;
            if text.is_none() || started.elapsed() > Duration::from_secs(5) {
                break text;
            }
            w.sleep(Duration::from_millis(50)).await;
        };
        ensure!(lone.is_none(), "the lone GIF link still draws its URL: {lone:?}");
        let height = w.update(|_, cx| list.read(cx).row_height(4))?.context("row 4 not laid out")?;
        ensure!(height > 150., "the lone GIF link's row is {height} px: no picture in it");
        let with_words = body(5)?.context("no row 5")?;
        ensure!(with_words.as_deref().is_some_and(|t| t.contains("Look at this")), "a picture link with words lost its text: {with_words:?}");
        let plain = body(9)?.context("no row 9")?;
        ensure!(plain.as_deref().is_some_and(|t| t.contains("https://nothing.example.com/")), "a plain link lost its URL: {plain:?}");
        cx.log(format_args!("the lone GIF link: no text, its row {height} px with the picture; the picture link with words and the plain link keep their text"));
        anyhow::Ok(())
    }
    .await;
    let _ = w.update(|window, _| window.remove_window());
    result
}

/// B-5: what the client does when the community's retention sweep runs. The sweep itself can't be
/// had on the local stack: its shortest retention is a day (`retention_days_* > 0`, a cutoff of
/// `now - days × 86400`), it runs every ten minutes (`DECIBELL_RETENTION_INTERVAL_SECONDS`, which
/// the stack doesn't set), and the stack is never seeded with old rows. So the fixture channel
/// gets the packet the sweep broadcasts (`broadcast_pruned`: deleted message ids and attachment
/// tombstones), through the model's event queue as the core delivers it.
async fn check_retention(cx: TestCx) -> Result<()> {
    use decibell_core::events::{AttachmentTombstonePayload, ChannelPrunedPayload, CoreEvent};
    let (w, pane) = fixture_window(&cx, crate::fixture::ATTACHMENTS)?;
    let result = async {
        let list = w.update(|_, cx| pane.read(cx).list.clone())?;
        rest(&w, &list).await?;
        // Read from the middle: row 5 at the viewport's top, rows 1 to 3 wholly above it.
        w.update(|_, cx| {
            list.update(cx, |l, cx| {
                let tops = l.row_tops(cx);
                let top5 = tops.iter().find(|(id, ..)| *id == 5).map_or(900., |(_, top, _)| *top);
                let (min, _) = l.scroll_range();
                let position = l.scroll_position(cx);
                l.scroll_by_precise(min + top5 - position, cx);
            })
        })?;
        measured(&w, &list).await?;
        let (reading, before) = w
            .update(|_, cx| {
                let l = list.read(cx);
                l.visible_ids().into_iter().filter(|id| *id > 3).find_map(|id| Some((id, l.row_screen_y(id).filter(|y| *y >= 0.)?)))
            })?
            .context("no row in view past the third")?;
        let ids_before = w.update(|_, cx| list.read(cx).row_ids())?;
        ensure!(ids_before.contains(&1) && ids_before.contains(&2) && ids_before.contains(&3), "the fixture's oldest rows aren't loaded: {ids_before:?}");
        let height_before = w.update(|_, cx| list.update(cx, |l, cx| { let _ = l.row_body_text(3, cx); l.row_height(3) }))?;
        // The sweep: messages 1 and 2 gone (text retention), message 3's first picture (a.jpg, id 30) purged.
        let model = w.update(|_, cx| model(cx))?;
        model.sink().queue().push(decibell_model::pump::Incoming::Core(CoreEvent::ChannelPruned(ChannelPrunedPayload {
            server_id: crate::fixture::server().wire(),
            channel_id: crate::fixture::ATTACHMENTS.into(),
            deleted_message_ids: vec![1, 2],
            purged_attachments: vec![AttachmentTombstonePayload { attachment_id: 30, purged_at: 1_790_000_000 }],
        })));
        wait_for(&w, Duration::from_secs(5), "the pruned rows to leave", |cx| !list.read(cx).row_ids().contains(&1)).await?;
        measured(&w, &list).await?;
        let ids_after = w.update(|_, cx| list.read(cx).row_ids())?;
        ensure!(!ids_after.contains(&2) && ids_after.contains(&3), "rows after the sweep: {ids_after:?}");
        let after = w.update(|_, cx| list.read(cx).row_screen_y(reading))?.context("the row being read went")?;
        ensure!(after == before, "the sweep moved the row being read ({reading}) by {} px", after - before);
        // The purged picture: its tombstone, drawn (scroll it into view first if it isn't).
        w.update(|_, cx| list.update(cx, |l, cx| l.jump_to_message(3, cx)))?;
        measured(&w, &list).await?;
        wait_for(&w, Duration::from_secs(5), "the tombstone", |_| decibell_harness::probes::text_of("tombstone:30").is_some()).await?;
        let tombstone = decibell_harness::probes::text_of("tombstone:30").unwrap_or_default();
        ensure!(tombstone == "a.jpg (deleted by retention policy)", "the tombstone says {tombstone:?}");
        let purged = w.update(|_, cx| list.read(cx).row(3).map(|(m, _)| m.attachments.iter().find(|a| a.id == 30).map(|a| a.purged_at)))?;
        ensure!(purged == Some(Some(1_790_000_000)), "message 3's attachment 30 isn't marked purged: {purged:?}");
        let height_after = w.update(|_, cx| list.read(cx).row_height(3))?;
        cx.log(format_args!(
            "rows 1 and 2 pruned while row {reading} was read at y = {before} px: it stayed (0 px); a.jpg drawn as {tombstone:?}, row 3 {height_before:?} → {height_after:?} px"
        ));
        anyhow::Ok(())
    }
    .await;
    let _ = w.update(|window, _| window.remove_window());
    result
}

/// The list measured and not scrolling (frames may go on: a GIF on screen plays).
async fn measured(w: &TestCx, list: &Entity<decibell_chat::MessageList>) -> Result<()> {
    let started = Instant::now();
    loop {
        let l = list.clone();
        if w.update(move |_, cx| l.read(cx).rows_unmeasured() == 0 && !l.read(cx).is_animating())? {
            w.sleep(Duration::from_millis(150)).await;
            return Ok(());
        }
        ensure!(started.elapsed() < Duration::from_secs(10), "the list never got measured");
        w.sleep(Duration::from_millis(30)).await;
    }
}

/// B-12: a pending bubble (our send before its echo) is drawn faded: `faded()` halves the alpha
/// of its name and time and `rich_pending` its text (the renderer's `opacity-50` on the content
/// column). Read as the colours the row hands GPUI's painter (a probe in `paint_bubble`): the
/// patched GPUI reads a frame back from the GPU only for scenes with video in them.
async fn check_pending_faded(cx: TestCx) -> Result<()> {
    let (w, pane) = fixture_window(&cx, crate::fixture::EMBEDS)?;
    let result = async {
        let list = w.update(|_, cx| pane.read(cx).list.clone())?;
        rest(&w, &list).await?;
        let (server, channel) = (crate::fixture::server(), ChannelId::from(crate::fixture::EMBEDS.to_string()));
        let slice = w.update(|_, cx| model(cx).chat.channels.read(cx).get(server, &channel).cloned())?.context("no slice for the fixture channel")?;
        let (me, uid) = w.update(|_, cx| {
            let auth = model(cx).auth.read(cx);
            match auth.username.clone().filter(|n| !n.is_empty()) {
                Some(name) => (name, auth.uid),
                // The fixture signs nobody in: any sender draws the same.
                None => ("perf2".into(), 7),
            }
        })?;
        let text = "A pending message: every word of it drawn at half strength";
        // Ten minutes after the last row, from another sender: a header of its own (name and time).
        let last = w.update(|_, cx| list.read(cx).row_ids().into_iter().filter(|id| *id > 0).max())?.context("no rows")?;
        let at = w.update(|_, cx| list.read(cx).row(last).and_then(|(m, _)| m.timestamp))?.context("the last row has no time")? + 600;
        let bubble = decibell_model::chat::Message::optimistic(me, uid, text.into(), at, "st-pending".into(), 0, 0);
        let settled = decibell_model::chat::Message { pending: false, ..bubble.clone() };
        let read = |what: &str| -> Result<[f32; 3]> {
            let shown = decibell_harness::probes::text_of("row-paint:st-pending").with_context(|| format!("the {what} row wasn't painted"))?;
            let v: Vec<f32> = shown.split(' ').filter_map(|x| x.parse().ok()).collect();
            ensure!(v.len() == 3, "{shown:?}");
            Ok([v[0], v[1], v[2]])
        };
        decibell_harness::probes::forget_text("row-paint:st-pending");
        w.update(|_, cx| slice.update(cx, |s, cx| s.push_bubble(std::sync::Arc::new(bubble), cx)))?;
        wait_for(&w, Duration::from_secs(5), "the pending row painted", |_| decibell_harness::probes::text_of("row-paint:st-pending").is_some()).await?;
        let pending = read("pending")?;
        // Settled in place (as its echo does): same text, same row.
        decibell_harness::probes::forget_text("row-paint:st-pending");
        w.update(|_, cx| {
            slice.update(cx, |s, cx| {
                s.remove_by_nonce("st-pending", cx);
                s.push_bubble(std::sync::Arc::new(settled), cx);
            })
        })?;
        wait_for(&w, Duration::from_secs(5), "the settled row painted", |_| decibell_harness::probes::text_of("row-paint:st-pending").is_some()).await?;
        let full = read("settled")?;
        cx.log(format_args!("alpha handed to the painter (name, time, text): pending {pending:?}, settled {full:?}"));
        for (i, part) in ["name", "time", "text"].iter().enumerate() {
            ensure!(full[i] > 0., "the settled row paints no {part}");
            ensure!((pending[i] - full[i] * 0.5).abs() < 1e-4, "the pending {part} is painted at alpha {}, not half of {}", pending[i], full[i]);
        }
        anyhow::Ok(())
    }
    .await;
    let _ = w.update(|window, _| window.remove_window());
    result
}

// ── Helpers inside the app ──────────────────────────────────────────────────────────────────

pub(crate) fn model(cx: &App) -> Model {
    Model::global(cx).clone()
}

pub(crate) fn daily_gaming() -> ServerId {
    ServerId::from_central(1)
}

pub(crate) async fn wait_for(cx: &TestCx, limit: Duration, what: &str, ready: impl Fn(&mut App) -> bool) -> Result<Duration> {
    let started = Instant::now();
    loop {
        if cx.update(|_, cx| ready(cx))? {
            return Ok(started.elapsed());
        }
        ensure!(started.elapsed() < limit, "timed out after {} s waiting for {what}", limit.as_secs());
        cx.sleep(Duration::from_millis(25)).await;
    }
}

/// The list the chat pane shows.
fn shown(cx: &App) -> Option<Entity<decibell_chat::MessageList>> {
    decibell_chat::shown_list(cx)
}

/// Signed in, Daily Gaming connected, `name` open as the channel list opens it; the list.
pub(crate) async fn open_channel(cx: &TestCx, name: &str) -> Result<(ChannelId, Entity<decibell_chat::MessageList>)> {
    open_channel_with(cx, name, true).await
}

/// [`open_channel`]; `rows`: wait for the newest page's rows (false for a channel that may be
/// empty, like the stack's `#vault`: its pane shows the welcome banner and no row ever comes).
pub(crate) async fn open_channel_with(cx: &TestCx, name: &str, rows: bool) -> Result<(ChannelId, Entity<decibell_chat::MessageList>)> {
    let t = wait_for(cx, Duration::from_secs(30), "the sign-in", |cx| model(cx).auth.read(cx).is_authenticated).await?;
    cx.log(format_args!("signed in after {} ms", t.as_millis()));
    wait_for(cx, Duration::from_secs(30), "Daily Gaming to connect", |cx| model(cx).connections.read(cx).is_connected(daily_gaming())).await?;
    // The attachment endpoint arrives with the community's answer.
    wait_for(cx, Duration::from_secs(15), "Daily Gaming's attachment endpoint", |_| {
        decibell_model::chat::composer::CoreAttachmentService::attachments().is_some_and(|svc| svc.target(&daily_gaming().wire()).is_some())
    })
    .await?;
    wait_for(cx, Duration::from_secs(15), "Daily Gaming's channels", |cx| {
        model(cx).community(daily_gaming(), cx).is_some_and(|c| c.channels.read(cx).list().iter().any(|c| &*c.name == name))
    })
    .await?;
    let channel = cx.update(|_, cx| -> Result<ChannelId> {
        let model = model(cx);
        let community = model.community(daily_gaming(), cx).context("not connected")?;
        let channel = community.channels.read(cx).list().iter().find(|c| &*c.name == name).map(|c| c.id.clone()).with_context(|| format!("no #{name}"))?;
        actions::servers::open_server(daily_gaming(), cx);
        model.nav.update(cx, |nav, cx| {
            nav.set_active_channel(Some(channel.clone()), cx);
            nav.set_active_view(ActiveView::Server, cx);
        });
        Ok(channel)
    })??;
    wait_for(cx, Duration::from_secs(10), "the chat pane", |cx| shown(cx).is_some()).await?;
    let list = cx.update(|_, cx| shown(cx))?.context("no list")?;
    let l = list.clone();
    if rows {
        wait_for(cx, Duration::from_secs(20), "the newest page", move |cx| l.read(cx).row_count() > 0 && l.read(cx).rows_unmeasured() == 0).await?;
    } else {
        cx.sleep(Duration::from_millis(1500)).await;
        wait_for(cx, Duration::from_secs(20), "the list to be measured", move |cx| l.read(cx).rows_unmeasured() == 0).await?;
    }
    Ok((channel, list))
}

/// The pictures the list wants on screen now, and how many are in.
fn visible_pictures(cx: &App) -> (usize, usize, usize) {
    let Some(pictures) = Pictures::global(cx) else { return (0, 0, 0) };
    let p = pictures.read(cx);
    let keys = p.visible_keys();
    let ready = keys.iter().filter(|k| matches!(p.look(k), Look::Ready(_))).count();
    let failed = keys.iter().filter(|k| matches!(p.look(k), Look::Failed(_) | Look::TooLarge)).count();
    (keys.len(), ready, failed)
}

/// How often each model store notified over `window` (a diagnosis for a window that keeps
/// drawing).
async fn store_notifications(cx: &TestCx, window: Duration) -> Result<(String, usize)> {
    use std::cell::RefCell;
    use std::rc::Rc;
    let counts: Rc<RefCell<std::collections::BTreeMap<&'static str, usize>>> = Rc::default();
    let frames = cx.frames()?;
    let subscriptions = cx.update(|_, cx| {
        let m = model(cx);
        let mut subs = Vec::new();
        macro_rules! watch {
            ($($name:literal => $entity:expr),* $(,)?) => {
                $(
                    let c = counts.clone();
                    subs.push(cx.observe(&$entity, move |_, _| *c.borrow_mut().entry($name).or_default() += 1));
                )*
            };
        }
        watch!(
            "auth" => m.auth, "users" => m.users, "nav" => m.nav, "overlays" => m.overlays, "settings" => m.settings,
            "layout" => m.layout, "servers" => m.servers, "connections" => m.connections, "communities" => m.communities,
            "toasts" => m.toasts, "invites" => m.invites, "update" => m.update, "answers" => m.answers,
            "chat.channels" => m.chat.channels, "chat.history" => m.chat.history, "chat.pacing" => m.chat.pacing,
            "chat.drafts" => m.chat.drafts, "chat.composer" => m.chat.composer, "chat.link_previews" => m.chat.link_previews,
            "chat.audio" => m.chat.audio, "chat.video" => m.chat.video, "chat.viewer" => m.chat.viewer,
            "live.transfers" => m.live.transfers, "live.presence.statuses" => m.live.presence.statuses,
            "live.presence.own" => m.live.presence.own, "live.presence.interest" => m.live.presence.interest,
            "live.presence.auto_away" => m.live.presence.auto_away, "live.presence.avatars" => m.live.presence.avatars,
            "live.voice.session" => m.live.voice.session, "live.voice.speaking" => m.live.voice.speaking,
            "live.voice.input_level" => m.live.voice.input_level, "live.cues" => m.live.cues, "live.notices" => m.live.notices,
        );
        subs
    })?;
    cx.sleep(window).await;
    drop(subscriptions);
    let drawn = cx.frames()?.since(frames).drawn;
    let mut text = format!("{drawn} frames;");
    for (name, n) in counts.borrow().iter() {
        text.push_str(&format!(" {name} {n}"));
    }
    if let Some(p) = cx.update(|_, cx| Pictures::global(cx).map(|p| p.read(cx).stats))? {
        text.push_str(&format!("; pictures fetched {} decoded {} frames {}", p.fetched, p.decoded, p.frames));
    }
    let total = counts.borrow().values().sum();
    Ok((text, total))
}

/// (id, screen y) of the rows on screen.
fn tops(list: &Entity<decibell_chat::MessageList>, cx: &App) -> Vec<(i64, f32)> {
    let l = list.read(cx);
    l.visible_ids().into_iter().filter_map(|id| Some((id, l.row_screen_y(id)?))).collect()
}

/// Private memory of this process (`Private_Clean + Private_Dirty`), MB.
pub(crate) fn private_mb() -> f64 {
    let mut text = String::new();
    let _ = std::fs::File::open("/proc/self/smaps_rollup").and_then(|mut f| f.read_to_string(&mut text));
    let kb = |name: &str| text.lines().find(|l| l.starts_with(name)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.);
    (kb("Private_Clean:") + kb("Private_Dirty:")) / 1024.
}

fn scroll_by(list: &Entity<decibell_chat::MessageList>, delta: f64, cx: &mut App) {
    list.update(cx, |l, cx| l.scroll_by_precise(delta, cx));
}

pub(crate) async fn rest(cx: &TestCx, list: &Entity<decibell_chat::MessageList>) -> Result<()> {
    for _ in 0..200 {
        cx.settle().await?;
        let l = list.clone();
        if cx.update(|_, cx| l.read(cx).rows_unmeasured() == 0 && !l.read(cx).is_animating())? {
            return Ok(());
        }
    }
    bail!("the list never came to rest")
}

// ── The checks ──────────────────────────────────────────────────────────────────────────────

async fn check_images_live(cx: TestCx) -> Result<()> {
    let (_, list) = open_channel(&cx, "general").await?;
    // The first frame with the rows: placeholders where pictures will be.
    let l = list.clone();
    wait_for(&cx, Duration::from_secs(5), "the slots to see the rows", |cx| visible_pictures(cx).0 > 0 || l.read(cx).visible_ids().is_empty()).await?;
    let first = cx.update(|_, cx| (tops(&list, cx), visible_pictures(cx)))?;
    cx.log(format_args!("first look: {} rows on screen, {} pictures wanted on screen, {} already in", first.0.len(), first.1.0, first.1.1));
    let before = cx.frames()?;
    let started = Instant::now();
    let loaded = wait_for(&cx, Duration::from_secs(20), "every visible picture", |cx| {
        let (wanted, ready, failed) = visible_pictures(cx);
        wanted > 0 && ready + failed == wanted
    })
    .await?;
    let after_load = cx.frames()?.since(before);
    let (last, (wanted, ready, failed)) = cx.update(|_, cx| (tops(&list, cx), visible_pictures(cx)))?;
    cx.log(format_args!("{ready} of {wanted} pictures in after {} ms ({failed} failed), {} frames drawn meanwhile", loaded.as_millis(), after_load.drawn));
    let (screen_bytes, _) = cx.update(|_, cx| Pictures::global(cx).map(|p| p.read(cx).visible_bytes()))?.unwrap_or_default();
    cx.log(format_args!("the screen's pictures hold {} KB decoded", screen_bytes / 1024));
    ensure!(failed == 0, "{failed} pictures failed");
    // No row moved between the first look and the loaded state.
    for (id, y) in &first.0 {
        if let Some((_, y2)) = last.iter().find(|(i, _)| i == id) {
            ensure!((y - y2).abs() < 0.01, "row {id} moved from {y} to {y2} while pictures arrived");
        }
    }
    cx.log(format_args!("{} row tops unchanged", first.0.len()));
    let settled = cx.settle().await;
    if settled.is_err() {
        // Still drawing: which stores notify meanwhile, and what is only presented.
        let (before, active) = (cx.frames()?, cx.update(|window, _| window.is_window_active())?);
        let (counts, _) = store_notifications(&cx, Duration::from_secs(3)).await?;
        let presented = cx.frames()?.since(before).presented;
        cx.log(format_args!("still drawing; store notifications in 3 s: {counts}; {presented} presented (window active: {active})"));
    }
    let settled = settled?;
    let quiet = cx.frames()?;
    let (counts, outside) = store_notifications(&cx, Duration::from_secs(2)).await?;
    let idle = cx.frames()?.since(quiet);
    cx.log(format_args!("settled after {} more frames; then {} drawn in 2 s (store notifications: {counts})", settled.drawn, idle.drawn));
    // At rest nothing of ours draws; what the stack sends meanwhile (other test clients' presence)
    // may redraw a dot or a name, a few frames each.
    ensure!(idle.drawn as usize <= 4 * outside, "{} frames at rest with {outside} store notifications", idle.drawn);
    let stats = cx.update(|_, cx| Pictures::global(cx).map(|p| (p.read(cx).stats, p.read(cx).bytes())))?;
    if let Some((stats, (decoded, encoded))) = stats {
        cx.log(format_args!(
            "pipeline: {} fetched ({} KB), {} decoded (mean {} µs, max {} µs, off the UI thread), {} first paints with upload (mean {} µs, max {} µs, UI thread), decoded {} KB, encoded {} KB, {} ms total",
            stats.fetched,
            stats.fetched_bytes / 1024,
            stats.decoded,
            stats.decode_us / stats.decoded.max(1),
            stats.decode_max_us,
            stats.uploads,
            stats.upload_us / stats.uploads.max(1),
            stats.upload_max_us,
            decoded / 1024,
            encoded / 1024,
            started.elapsed().as_millis()
        ));
    }
    Ok(())
}

async fn check_scroll(cx: TestCx) -> Result<()> {
    let (_, list) = open_channel(&cx, "general").await?;
    rest(&cx, &list).await?;
    wait_for(&cx, Duration::from_secs(20), "the visible pictures", |cx| {
        let (w, r, f) = visible_pictures(cx);
        w == r + f
    })
    .await?;
    cx.update(|_, cx| Pictures::global(cx).map(|p| p.read(cx).take_decode_peak()))?;
    let summary = decibell_chat::bench::run_live(cx.app().clone(), 8., 3000., None).await.context("no chat pane")?;
    let peak = cx.update(|_, cx| Pictures::global(cx).map(|p| p.read(cx).take_decode_peak()))?.unwrap_or(0);
    cx.log(format_args!(
        "3000 px/s for 8 s: {} frames, interval p50 {:.2} / p99 {:.2} ms, {} missed vsyncs, {} late, rows laid out {}",
        summary["frames"], summary["interval_ms"]["p50"].as_f64().unwrap_or(0.), summary["interval_ms"]["p99"].as_f64().unwrap_or(0.), summary["missed_vsyncs"], summary["late_frames"], summary["rows_laid_out"]
    ));
    let stats = cx.update(|_, cx| Pictures::global(cx).map(|p| (p.read(cx).stats, p.read(cx).bytes())))?;
    if let Some((stats, (decoded, encoded))) = stats {
        cx.log(format_args!("pictures fetched {}, decoded {} (mean {} µs), cancelled {}, evicted {}; decoded {} KB, encoded {} KB", stats.fetched, stats.decoded, stats.decode_us / stats.decoded.max(1), stats.cancelled, stats.evicted, decoded / 1024, encoded / 1024));
    }
    cx.log(format_args!("still decodes executing at once during the scroll: at most {peak} (cap {})", crate::pictures::DECODES));
    ensure!(peak <= crate::pictures::DECODES, "{peak} decodes executed at once (cap {})", crate::pictures::DECODES);
    println!("selftest: scroll-summary {summary}");
    Ok(())
}

async fn check_cache_bound(cx: TestCx) -> Result<()> {
    let baseline = private_mb();
    cx.log(format_args!("signed in, nothing open: {baseline:.1} MB private"));
    let (_, list) = open_channel(&cx, "general").await?;
    let mut seen = std::collections::HashSet::new();
    let mut max_unpinned_ok = true;
    let mut max_decoded = 0usize;
    let started = Instant::now();
    while seen.len() < 500 && started.elapsed() < Duration::from_secs(180) {
        cx.update(|_, cx| scroll_by(&list, -1600., cx))?;
        cx.sleep(Duration::from_millis(120)).await;
        let (ids, decoded, over) = cx.update(|_, cx| {
            let l = list.read(cx);
            let ids: Vec<i64> = l.visible_ids().into_iter().filter(|id| l.row(*id).is_some_and(|(m, _)| !m.attachments.is_empty())).collect();
            let p = Pictures::global(cx).map(|p| (p.read(cx).bytes().0, p.read(cx).unpinned_bytes()));
            (ids, p.map_or(0, |p| p.0), p.is_some_and(|p| p.1 > crate::pictures::DECODED_BUDGET))
        })?;
        seen.extend(ids);
        max_decoded = max_decoded.max(decoded);
        if over {
            max_unpinned_ok = false;
        }
    }
    cx.log(format_args!("{} picture rows scrolled through in {:.0} s; decoded bytes peaked at {} KB", seen.len(), started.elapsed().as_secs_f64(), max_decoded / 1024));
    ensure!(max_unpinned_ok, "pictures no list wants went past the decoded budget");
    let scrolled = private_mb();
    // Leave: Home. The test lets go of the list first (audit 2, B-17: holding it kept every row
    // wanted, so the idle tier was never reached), and checks that it really went.
    let gone = list.downgrade();
    drop(list);
    cx.update(|_, cx| actions::servers::go_home(cx))?;
    cx.settle().await?;
    cx.sleep(Duration::from_secs(1)).await;
    ensure!(cx.update(|_, _| gone.upgrade().is_none())?, "the list is still alive after Home");
    let budget = cx.update(|_, cx| Pictures::global(cx).map(|p| p.read(cx).decoded_budget()))?.unwrap_or_default();
    ensure!(budget == crate::pictures::DECODED_BUDGET_IDLE, "some view still wants pictures after Home (budget {} KB)", budget / 1024);
    let (decoded, encoded, large_anims, unpinned, (ready, count)) = cx.update(|_, cx| {
        Pictures::global(cx).map_or((0, 0, 0, 0, (0, 0)), |p| {
            let p = p.read(cx);
            (p.bytes().0, p.bytes().1, p.large_anim_bytes(), p.unpinned_bytes(), p.ready_bytes())
        })
    })?;
    let left = private_mb();
    cx.log(format_args!(
        "private memory: {baseline:.1} MB before, {scrolled:.1} MB scrolled, {left:.1} MB after leaving; caches after leaving: {count} pictures decoded, {} KB ({} KB no list wants, idle budget {} KB; running total {} KB), encoded {} KB (budget {} KB), large animations {} KB (budget {} KB)",
        ready / 1024,
        unpinned / 1024,
        crate::pictures::DECODED_BUDGET_IDLE / 1024,
        decoded / 1024,
        encoded / 1024,
        crate::pictures::ENCODED_BUDGET / 1024,
        large_anims / 1024,
        crate::pictures::LARGE_ANIM_BUDGET / 1024
    ));
    // The budgets the code declares: 4 MiB of decoded pictures once no list wants any, the
    // encoded cache's 8 MiB, and 32 MiB for large animations.
    ensure!(unpinned <= crate::pictures::DECODED_BUDGET_IDLE, "decoded pictures no list wants after leaving: {} KB, over the idle budget", unpinned / 1024);
    ensure!(decoded <= crate::pictures::DECODED_BUDGET_IDLE, "decoded pictures after leaving: {} KB in all, over the idle budget (some still wanted)", decoded / 1024);
    ensure!(decoded.abs_diff(ready) < 4096, "the running total of decoded bytes drifted from the entries");
    ensure!(encoded <= crate::pictures::ENCODED_BUDGET, "the encoded cache kept {} KB, over its budget", encoded / 1024);
    ensure!(large_anims <= crate::pictures::LARGE_ANIM_BUDGET, "the large-animations cache kept {} KB, over its budget", large_anims / 1024);
    Ok(())
}

/// A small looping GIF (12 frames).
fn gif_bytes() -> Vec<u8> {
    use image::codecs::gif::{GifEncoder, Repeat};
    use image::{Delay, Frame, Rgba, RgbaImage};
    let mut out = Vec::new();
    {
        let mut enc = GifEncoder::new_with_speed(&mut out, 30);
        let _ = enc.set_repeat(Repeat::Infinite);
        for i in 0..12u32 {
            let frame = RgbaImage::from_fn(240, 135, |x, y| Rgba([((x + i * 20) % 255) as u8, (y * 2) as u8, 160, 255]));
            let _ = enc.encode_frame(Frame::from_parts(frame, 0, 0, Delay::from_numer_denom_ms(80, 1)));
        }
    }
    out
}

async fn check_gif(cx: TestCx) -> Result<()> {
    let (channel, list) = open_channel(&cx, "off-topic").await?;
    // First check a large (> 4 MiB) GIF before the window minimize test (owner decision a15).
    check_large_gif(&cx, &channel, &list).await?;
    // Upload a GIF and send it (deleted again at the end).
    let nonce_before = cx.update(|_, cx| list.read(cx).visible_ids().last().copied().unwrap_or(0))?;
    cx.update(|_, cx| {
        let source = decibell_attachments::upload::UploadSource::Memory { name: "selftest-loop.gif".into(), mime: "image/gif".into(), data: bytes::Bytes::from(gif_bytes()) };
        actions::chat::attach_file(daily_gaming(), channel.clone(), source, cx);
    })?;
    let ch = channel.clone();
    wait_for(&cx, Duration::from_secs(15), "the GIF to be probed", move |cx| model(cx).chat.composer.read(cx).for_channel(daily_gaming(), &ch).count() > 0).await?;
    cx.update(|_, cx| actions::chat::send_message(daily_gaming(), channel.clone(), "", 0, cx))?;
    let l = list.clone();
    let posted = wait_for(&cx, Duration::from_secs(30), "the GIF's echo", move |cx| {
        let l = l.read(cx);
        l.visible_ids().into_iter().any(|id| id > nonce_before && l.row(id).is_some_and(|(m, _)| m.attachments.iter().any(|a| &*a.filename == "selftest-loop.gif")))
    })
    .await?;
    let id = cx.update(|_, cx| {
        let l = list.read(cx);
        l.visible_ids().into_iter().find(|id| l.row(*id).is_some_and(|(m, _)| m.attachments.iter().any(|a| &*a.filename == "selftest-loop.gif")))
    })?.context("the GIF's message")?;
    cx.log(format_args!("posted message {id} after {} ms", posted.as_millis()));
    let result = gif_checks(&cx, &list).await;
    // Delete it whatever happened.
    cx.update(|_, cx| actions::chat::delete_message(daily_gaming(), channel.clone(), id, cx))?;
    let l = list.clone();
    wait_for(&cx, Duration::from_secs(15), "the GIF's message to go", move |cx| l.read(cx).row(id).is_none()).await?;
    cx.log(format_args!("deleted message {id}"));
    result
}

/// Owner decision a15: a > 4 MiB GIF stays in the large-animation store, so scrolling it away
/// and back replays without refetching and advances its frames.
async fn check_large_gif(cx: &TestCx, channel: &ChannelId, list: &Entity<decibell_chat::MessageList>) -> Result<()> {
    use crate::pictures::{FetchLog, MAX_ENCODED_ITEM_BYTES, Source};
    let mut large = gif_bytes();
    let target_len = MAX_ENCODED_ITEM_BYTES + 64 * 1024;
    if large.len() < target_len {
        large.resize(target_len, 0);
    }
    let large_len = large.len();
    let nonce_before = cx.update(|_, cx| list.read(cx).visible_ids().last().copied().unwrap_or(0))?;
    cx.update(|_, cx| {
        cx.set_global(FetchLog::default());
        let source = decibell_attachments::upload::UploadSource::Memory {
            name: "selftest-large.gif".into(),
            mime: "image/gif".into(),
            data: bytes::Bytes::from(large),
        };
        actions::chat::attach_file(daily_gaming(), channel.clone(), source, cx);
    })?;
    let ch = channel.clone();
    wait_for(cx, Duration::from_secs(15), "the large GIF to be probed", move |cx| {
        model(cx).chat.composer.read(cx).for_channel(daily_gaming(), &ch).count() > 0
    })
    .await?;
    cx.update(|_, cx| actions::chat::send_message(daily_gaming(), channel.clone(), "", 0, cx))?;
    let l = list.clone();
    let posted = wait_for(cx, Duration::from_secs(30), "the large GIF's echo", move |cx| {
        let l = l.read(cx);
        l.visible_ids().into_iter().any(|id| id > nonce_before && l.row(id).is_some_and(|(m, _)| m.attachments.iter().any(|a| &*a.filename == "selftest-large.gif")))
    })
    .await?;
    let (msg_id, att_id) = cx
        .update(|_, cx| {
            let l = list.read(cx);
            l.visible_ids().into_iter().find_map(|id| {
                let (m, _) = l.row(id)?;
                let a = m.attachments.iter().find(|a| &*a.filename == "selftest-large.gif")?;
                Some((id, a.id))
            })
        })?
        .context("the large GIF's message")?;
    cx.log(format_args!("posted large GIF message {msg_id} (attachment {att_id}, {} KB) after {} ms", large_len / 1024, posted.as_millis()));
    let result = async {
        wait_for(cx, Duration::from_secs(20), "the large GIF to play", |cx| Pictures::global(cx).is_some_and(|p| p.read(cx).playing() == 1)).await?;
        let kept = cx.update(|_, cx| Pictures::global(cx).map_or(0, |p| p.read(cx).large_anim_bytes()))?;
        ensure!(kept >= large_len, "the large GIF was not kept in large_anims ({kept} bytes, file {large_len})");
        // Scroll away: it stops, keeping its encoded bytes in `large_anims`.
        cx.update(|_, cx| scroll_by(list, -4000., cx))?;
        rest(cx, list).await?;
        let playing = cx.update(|_, cx| Pictures::global(cx).map_or(0, |p| p.read(cx).playing()))?;
        ensure!(playing == 0, "the large GIF kept playing off screen ({playing})");
        // Clear the fetch log and jump back: must reopen from `large_anims` with 0 fetches and advance.
        cx.update(|_, cx| {
            if let Some(log) = cx.try_global::<FetchLog>() {
                log.sources.borrow_mut().clear();
            }
        })?;
        let frames_before = cx.update(|_, cx| Pictures::global(cx).map_or(0, |p| p.read(cx).stats.frames))?;
        cx.update(|_, cx| list.update(cx, |l, cx| l.jump_to_present(cx)))?;
        wait_for(cx, Duration::from_secs(10), "the large GIF to play again", |cx| Pictures::global(cx).is_some_and(|p| p.read(cx).playing() == 1)).await?;
        wait_for(cx, Duration::from_secs(5), "the large GIF to advance", move |cx| {
            Pictures::global(cx).is_some_and(|p| p.read(cx).stats.frames > frames_before + 3)
        })
        .await?;
        let refetches = cx.update(|_, cx| {
            cx.try_global::<FetchLog>()
                .map_or(0, |log| log.sources.borrow().iter().filter(|s| matches!(s, Source::Attachment { id, .. } if *id == att_id)).count())
        })?;
        let frames_after = cx.update(|_, cx| Pictures::global(cx).map_or(0, |p| p.read(cx).stats.frames))?;
        cx.log(format_args!(
            "large GIF ({} KB) scrolled away and back: {refetches} fetches, {} frames advanced, large_anims {} KB",
            large_len / 1024,
            frames_after - frames_before,
            kept / 1024
        ));
        ensure!(refetches == 0, "scrolling back to the large GIF fetched it {refetches} times");
        anyhow::Ok(())
    }
    .await;
    cx.update(|_, cx| actions::chat::delete_message(daily_gaming(), channel.clone(), msg_id, cx))?;
    let l = list.clone();
    wait_for(cx, Duration::from_secs(15), "the large GIF's message to go", move |cx| l.read(cx).row(msg_id).is_none()).await?;
    rest(cx, list).await?;
    cx.log(format_args!("deleted large GIF message {msg_id}"));
    result
}

async fn gif_checks(cx: &TestCx, list: &Entity<decibell_chat::MessageList>) -> Result<()> {
    wait_for(cx, Duration::from_secs(20), "the GIF to play", |cx| Pictures::global(cx).is_some_and(|p| p.read(cx).playing() == 1)).await?;
    let f0 = cx.frames()?;
    let s0 = cx.update(|_, cx| Pictures::global(cx).map_or(0, |p| p.read(cx).stats.frames))?;
    cx.sleep(Duration::from_secs(2)).await;
    let (drawn, shown) = (cx.frames()?.since(f0).drawn, cx.update(|_, cx| Pictures::global(cx).map_or(0, |p| p.read(cx).stats.frames))? - s0);
    cx.log(format_args!("visible: {shown} GIF frames shown, {drawn} window frames drawn in 2 s"));
    ensure!(shown >= 15, "the GIF barely moved ({shown} frames in 2 s at 80 ms a frame)");
    // Scrolled away: it stops.
    cx.update(|_, cx| scroll_by(list, -4000., cx))?;
    rest(cx, list).await?;
    let playing = cx.update(|_, cx| Pictures::global(cx).map_or(0, |p| p.read(cx).playing()))?;
    let f1 = cx.frames()?;
    cx.sleep(Duration::from_secs(1)).await;
    let drawn = cx.frames()?.since(f1).drawn;
    cx.log(format_args!("scrolled away: {playing} playing, {drawn} frames in 1 s"));
    ensure!(playing == 0 && drawn == 0, "the GIF kept drawing off screen");
    // Back: it plays again.
    cx.update(|_, cx| list.update(cx, |l, cx| l.jump_to_present(cx)))?;
    wait_for(cx, Duration::from_secs(10), "the GIF to play again", |cx| Pictures::global(cx).is_some_and(|p| p.read(cx).playing() == 1)).await?;
    // Minimised: it stops; brought back (KWin, through the desktop's bus), it plays.
    let pid = std::process::id().to_string();
    let winctl = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tools/perf/winctl.sh");
    let desktop_bus = std::env::var("DECIBELL_TEST_DESKTOP_BUS").unwrap_or_default();
    cx.update(|window, _| window.minimize_window())?;
    cx.sleep(Duration::from_millis(800)).await;
    let f2 = cx.frames()?;
    let s2 = cx.update(|_, cx| Pictures::global(cx).map_or(0, |p| p.read(cx).stats.frames))?;
    cx.sleep(Duration::from_secs(1)).await;
    let (drawn, shown) = (cx.frames()?.since(f2).drawn, cx.update(|_, cx| Pictures::global(cx).map_or(0, |p| p.read(cx).stats.frames))? - s2);
    let playing = cx.update(|_, cx| Pictures::global(cx).map_or(0, |p| p.read(cx).playing()))?;
    cx.log(format_args!("minimised: {shown} GIF frames, {drawn} window frames, {playing} timers in 1 s"));
    let restored = !desktop_bus.is_empty()
        && Command::new(&winctl).args(["activate", &pid]).env("DBUS_SESSION_BUS_ADDRESS", &desktop_bus).status().is_ok_and(|s| s.success());
    ensure!(shown <= 1 && drawn <= 1, "the GIF kept going while minimised");
    if restored {
        wait_for(cx, Duration::from_secs(10), "the GIF to play after restoring", |cx| Pictures::global(cx).is_some_and(|p| p.read(cx).playing() == 1)).await?;
        cx.log("restored: playing again");
    } else {
        cx.log("winctl.sh couldn't bring the window back here: the restore part skipped");
    }
    Ok(())
}

async fn check_viewer(cx: TestCx) -> Result<()> {
    let (_, list) = open_channel(&cx, "clips").await?;
    rest(&cx, &list).await?;
    // The gallery: the newest loaded message with two pictures or more, brought on screen.
    let gallery = cx.update(|_, cx| {
        list.update(cx, |l, cx| {
            let ids: Vec<i64> = l.row_tops(cx).into_iter().map(|(id, _, _)| id).collect();
            ids.into_iter().filter_map(|id| l.row(id)).map(|(m, _)| m).rfind(|m| m.attachments.iter().filter(|a| a.kind == decibell_attachments::AttachmentKind::Image).count() >= 2)
        })
    })?.context("no gallery loaded in #clips")?;
    let gid = gallery.id;
    if !cx.update(|_, cx| list.read(cx).visible_ids().contains(&gid))? {
        cx.update(|_, cx| list.update(cx, |l, cx| l.jump_to_message(gid, cx)))?;
        rest(&cx, &list).await?;
    }
    let first = gallery.attachments.iter().filter(|a| a.kind == decibell_attachments::AttachmentKind::Image).min_by_key(|a| a.position).map(|a| a.id).context("no picture")?;
    wait_for(&cx, Duration::from_secs(10), "the gallery's tile", move |_| crate::probes::tile(first).is_some()).await?;
    let tile = crate::probes::tile(first).context("tile")?;
    cx.click(tile.center())?;
    wait_for(&cx, Duration::from_secs(5), "the viewer to open", |cx| model(cx).chat.viewer.read(cx).is_open()).await?;
    cx.settle().await?;
    let viewer_count = cx.update(|_, cx| model(cx).chat.viewer.read(cx).items.len())?;
    cx.log(format_args!("opened on a gallery of {viewer_count}"));
    ensure!(viewer_count >= 2, "the gallery holds the message's pictures");
    // Zoom to actual size, pan, step, copy, Esc.
    cx.keystroke("1")?;
    cx.settle().await?;
    let scale = cx.update(|_, cx| crate::viewer::current_scale(cx))?;
    cx.log(format_args!("zoom: {scale:?}"));
    ensure!(scale.is_some_and(|s| (s - 1.).abs() < 0.01), "1 zooms to actual size");
    let centre = cx.update(|window, _| {
        let s = window.viewport_size();
        point(s.width / 2., s.height / 2.)
    })?;
    let pan_before = cx.update(|_, cx| crate::viewer::current_pan(cx))?;
    cx.mouse_down(centre, 1, Modifiers::default())?;
    for step in 1..=6 {
        cx.mouse_drag(point(centre.x + px(30. * step as f32), centre.y))?;
    }
    cx.mouse_up(point(centre.x + px(180.), centre.y))?;
    cx.settle().await?;
    let pan_after = cx.update(|_, cx| crate::viewer::current_pan(cx))?;
    cx.log(format_args!("pan: {pan_before:?} → {pan_after:?}"));
    ensure!(pan_after != pan_before, "dragging pans a zoomed picture");
    cx.keystroke("right")?;
    cx.settle().await?;
    ensure!(cx.update(|_, cx| model(cx).chat.viewer.read(cx).index)? == 1, "→ steps to the next picture");
    cx.keystroke("left")?;
    cx.settle().await?;
    ensure!(cx.update(|_, cx| model(cx).chat.viewer.read(cx).index)? == 0, "← steps back");
    // Copy into the test's sink (the user's clipboard stays as it is).
    cx.update(|_, cx| cx.set_global(crate::actions::ClipboardSink { captured: Default::default(), capture: true }))?;
    cx.keystroke("ctrl-c")?;
    wait_for(&cx, Duration::from_secs(15), "the copy", |cx| cx.try_global::<crate::actions::ClipboardSink>().is_some_and(|s| !s.captured.borrow().is_empty())).await?;
    let format = cx.update(|_, cx| {
        cx.try_global::<crate::actions::ClipboardSink>().and_then(|s| s.captured.borrow().first().and_then(|item| item.entries().first().map(|e| format!("{e:?}").chars().take(40).collect::<String>())))
    })?;
    cx.log(format_args!("copied: {}", format.unwrap_or_default()));
    cx.keystroke("escape")?;
    wait_for(&cx, Duration::from_secs(3), "the viewer to close", |cx| !model(cx).chat.viewer.read(cx).is_open()).await?;
    cx.settle().await?;
    cx.log("closed with Esc");
    Ok(())
}

/// A message routed into the client only (never sent): what a live message looks like.
fn inject(channel: &ChannelId, id: i64, content: &str, cx: &mut App) {
    inject_with(channel, id, content, false, cx)
}

/// [`inject`], `suppress_embeds` as the community stamps it on a sender without EMBED_LINKS.
fn inject_with(channel: &ChannelId, id: i64, content: &str, suppress_embeds: bool, cx: &mut App) {
    use decibell_core::events::{CoreEvent, MessageReceivedPayload};
    let event = CoreEvent::MessageReceived(MessageReceivedPayload {
        context: channel.to_string(),
        server_id: daily_gaming().wire(),
        sender: "carol".into(),
        sender_uid: 3,
        recipient: String::new(),
        recipient_uid: 0,
        content: content.into(),
        timestamp: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()).to_string(),
        id,
        attachments: Vec::new(),
        nonce: String::new(),
        edited_at: 0,
        reply_to: 0,
        reply_to_sender: String::new(),
        reply_to_sender_uid: 0,
        reply_to_content: String::new(),
        reply_to_attachment_kinds: Vec::new(),
        encrypted: false,
        decrypt_error: String::new(),
        encrypted_attachments: Vec::new(),
        suppress_embeds,
        thread_id: String::new(),
        thread_name: String::new(),
        thread_message_count: 0,
        thread_archived: false,
        thread_last_activity_at: 0,
        thread_locked: false,
        mentions_everyone: false,
        mentioned_uids: Vec::new(),
        mentioned_role_ids: Vec::new(),
        reactions: Vec::new(),
    });
    decibell_model::events::route(&model(cx), event, cx);
}

#[cfg(feature = "loopback")]
/// A one-page HTTP server on 127.0.0.1 (a thread that serves until the test ends).
fn page_server() -> Result<(u16, std::sync::Arc<std::sync::atomic::AtomicBool>)> {
    use std::io::Write as _;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_thread = stop.clone();
    listener.set_nonblocking(false)?;
    std::thread::Builder::new().name("decibell-test-page".into()).spawn(move || {
        for stream in listener.incoming() {
            if stop_thread.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let Ok(mut stream) = stream else { continue };
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request);
            let body = "<!doctype html><html><head><title>Fallback</title>\
                <meta property=\"og:site_name\" content=\"Loopback Fixture\">\
                <meta property=\"og:title\" content=\"A page served by the self-test\">\
                <meta property=\"og:description\" content=\"Nothing here leaves this machine.\">\
                <meta name=\"theme-color\" content=\"#3ba55d\"></head><body>hi</body></html>";
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    })?;
    Ok((port, stop))
}

async fn check_embed(cx: TestCx) -> Result<()> {
    #[cfg(not(feature = "loopback"))]
    {
        cx.log("SKIP: this build has no loopback unfurler (build with --features dev-local)");
        Ok(())
    }
    #[cfg(feature = "loopback")]
    embed_with_loopback(cx).await
}

#[cfg(feature = "loopback")]
async fn embed_with_loopback(cx: TestCx) -> Result<()> {
    let (channel, list) = open_channel(&cx, "off-topic").await?;
    let (port, stop) = page_server()?;
    // The unfurler that may reach 127.0.0.1 (this build's `loopback` feature), on the core's runtime.
    cx.update(|_, cx| {
        {
            let previews = std::sync::Arc::new(decibell_unfurl::LinkPreviews::loopback("selftest"));
            let unfurler: decibell_model::chat::link_previews::Unfurler = std::rc::Rc::new(move |url: gpui::SharedString, cx: &mut App| {
                let previews = previews.clone();
                let (tx, rx) = futures::channel::oneshot::channel();
                decibell_model::core::spawn_detached(async move {
                    let _ = tx.send(previews.fetch(&url).await);
                });
                cx.spawn(async move |_| rx.await.ok().flatten())
            });
            model(cx).chat.link_previews.update(cx, |m, _| m.set_unfurler(unfurler));
        }
    })?;
    let id = 9_000_000_001;
    let url = format!("http://127.0.0.1:{port}/page");
    let content = format!("Look: {url}");
    let ch = channel.clone();
    cx.update(|_, cx| inject(&ch, id, &content, cx))?;
    let l = list.clone();
    wait_for(&cx, Duration::from_secs(5), "the message", move |cx| l.read(cx).row_height(id).is_some()).await?;
    let u = url.clone();
    let unfurled = wait_for(&cx, Duration::from_secs(15), "the unfurl", move |cx| {
        matches!(model(cx).chat.link_previews.read(cx).get(&u), Some(decibell_model::chat::link_previews::PreviewEntry::Done(Some(_))))
    })
    .await?;
    rest(&cx, &list).await?;
    let with_card = cx.update(|_, cx| list.read(cx).row_height(id))?.unwrap_or(0.);
    // The Privacy toggle off: the card goes (the row is then the message alone).
    let was = cx.update(|_, cx| model(cx).settings.read(cx).get().link_previews_enabled)?;
    cx.update(|_, cx| model(cx).settings.update(cx, |s, cx| s.change(|v| v.link_previews_enabled = false, cx)))?;
    let l = list.clone();
    let gone = wait_for(&cx, Duration::from_secs(5), "the card to go", move |cx| l.read(cx).row_height(id).is_some_and(|h| h < with_card - 40.)).await;
    let bare = cx.update(|_, cx| list.read(cx).row_height(id))?.unwrap_or(0.);
    cx.update(|_, cx| model(cx).settings.update(cx, |s, cx| s.change(|v| v.link_previews_enabled = was, cx)))?;
    let l = list.clone();
    let back = wait_for(&cx, Duration::from_secs(5), "the card to come back", move |cx| l.read(cx).row_height(id).is_some_and(|h| (h - with_card).abs() < 0.5)).await;
    // A sender without EMBED_LINKS (`suppress_embeds`): the same link, previews on, and no card;
    // the same link again without the flag has it (both rows grouped under the first).
    let ch = channel.clone();
    let c = content.clone();
    cx.update(|_, cx| {
        inject_with(&ch, id + 1, &c, true, cx);
        inject_with(&ch, id + 2, &c, false, cx);
    })?;
    let l = list.clone();
    wait_for(&cx, Duration::from_secs(5), "the two messages", move |cx| l.read(cx).row_height(id + 1).is_some() && l.read(cx).row_height(id + 2).is_some()).await?;
    rest(&cx, &list).await?;
    cx.sleep(Duration::from_millis(300)).await;
    let suppressed = cx.update(|_, cx| list.read(cx).row_height(id + 1))?.unwrap_or(0.);
    let unsuppressed = cx.update(|_, cx| list.read(cx).row_height(id + 2))?.unwrap_or(0.);
    let card_back = cx.update(|_, cx| list.read(cx).row_height(id))?.unwrap_or(0.);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = std::net::TcpStream::connect(("127.0.0.1", port));
    cx.log(format_args!("unfurled after {} ms; the row is {with_card} px with the card, {bare} px without", unfurled.as_millis()));
    cx.log(format_args!("the same link from a sender without EMBED_LINKS: {suppressed} px; again with the flag off: {unsuppressed} px (the card: {} px)", with_card - bare));
    ensure!(
        (unsuppressed - suppressed - (with_card - bare)).abs() < 0.5 && (card_back - with_card).abs() < 0.5,
        "suppress_embeds: {suppressed} px against {unsuppressed} px unsuppressed (the card is {} px), the first row {card_back} px (with its card {with_card})",
        with_card - bare
    );
    gone?;
    back?;
    cx.log("toggle off: the card went; the toggle is back as it was");
    Ok(())
}

async fn check_invite(cx: TestCx) -> Result<()> {
    let code = std::env::var("DECIBELL_TEST_INVITE").ok().filter(|c| !c.is_empty()).context("no Design Lab invite in accounts.json")?;
    let (channel, list) = open_channel(&cx, "off-topic").await?;
    let id = 9_000_000_002;
    let content = format!("decibell://invite/{code}");
    let ch = channel.clone();
    cx.update(|_, cx| inject(&ch, id, &content, cx))?;
    let c = code.clone();
    wait_for(&cx, Duration::from_secs(15), "central's answer", move |cx| model(cx).invites.read(cx).get(&c).is_some_and(|e| !e.loading)).await?;
    let entry = cx.update(|_, cx| model(cx).invites.read(cx).get(&code).cloned())?.context("entry")?;
    let name = entry.resolved.as_ref().map(|r| r.server_name.to_string()).unwrap_or_default();
    cx.log(format_args!("resolved: {name:?} ({} members), invalid {}", entry.resolved.as_ref().map_or(0, |r| r.member_count), entry.invalid));
    ensure!(name == "Design Lab", "the invite resolves to Design Lab");
    let l = list.clone();
    wait_for(&cx, Duration::from_secs(5), "the card", move |cx| l.read(cx).row_height(id).is_some_and(|h| h > 200.)).await?;
    let h = cx.update(|_, cx| list.read(cx).row_height(id))?.unwrap_or(0.);
    cx.log(format_args!("the row with its card: {h} px (not joined)"));
    let joined = cx.update(|_, cx| model(cx).connections.read(cx).is_connected(ServerId::from_central(3)))?;
    ensure!(!joined, "nothing joined Design Lab");
    // Not a member: Join, enabled (not pressed: the account is a shared one).
    let probe = async |cx: &TestCx, key: String| -> Result<()> {
        let k = key.clone();
        wait_for(cx, Duration::from_secs(15), &format!("the probe {key}"), move |_| decibell_harness::probes::bounds(&k).is_some()).await?;
        Ok(())
    };
    probe(&cx, format!("invite-card-join:{code}")).await?;
    // Link previews off (Privacy): invite cards still show; they resolve against our central.
    let was = cx.update(|_, cx| model(cx).settings.read(cx).get().link_previews_enabled)?;
    cx.update(|_, cx| model(cx).settings.update(cx, |s, cx| s.change(|v| v.link_previews_enabled = false, cx)))?;
    let ch = channel.clone();
    let c = content.clone();
    cx.update(|_, cx| inject(&ch, id + 3, &c, cx))?;
    let l = list.clone();
    let off = wait_for(&cx, Duration::from_secs(5), "the card with link previews off", move |cx| l.read(cx).row_height(id + 3).is_some_and(|h| h > 200.)).await;
    let first = cx.update(|_, cx| list.read(cx).row_height(id))?.unwrap_or(0.);
    cx.update(|_, cx| model(cx).settings.update(cx, |s, cx| s.change(|v| v.link_previews_enabled = was, cx)))?;
    off?;
    ensure!(first > 200., "the first invite's card went with link previews off ({first} px)");
    cx.log("link previews off: invite cards still show");
    // Nor does EMBED_LINKS gate them (`LinkEmbeds.tsx`): a sender without it still shows the card.
    let ch = channel.clone();
    let c = content.clone();
    cx.update(|_, cx| inject_with(&ch, id + 4, &c, true, cx))?;
    let l = list.clone();
    wait_for(&cx, Duration::from_secs(5), "the card from a sender without EMBED_LINKS", move |cx| l.read(cx).row_height(id + 4).is_some_and(|h| h > 200.)).await?;
    cx.log("a sender without EMBED_LINKS (suppress_embeds): the invite card still shows");
    // A community we're in: "Joined" and Open.
    let gaming = std::env::var("DECIBELL_TEST_GAMING_INVITE").ok().filter(|c| !c.is_empty()).context("no Daily Gaming invite in accounts.json")?;
    let ch = channel.clone();
    let open_content = format!("decibell://invite/{gaming}");
    cx.update(|_, cx| inject(&ch, id + 1, &open_content, cx))?;
    probe(&cx, format!("invite-card-open:{gaming}")).await?;
    cx.log("a community we're in: Joined, with Open");
    // An unknown code: "Invalid invite", Join disabled.
    let bad = "ZZZZ9999ZZ";
    let ch = channel.clone();
    cx.update(|_, cx| inject(&ch, id + 2, &format!("decibell://invite/{bad}"), cx))?;
    wait_for(&cx, Duration::from_secs(15), "central's answer for the bad code", move |cx| model(cx).invites.read(cx).get(bad).is_some_and(|e| !e.loading && e.invalid)).await?;
    probe(&cx, format!("invite-card-join:{bad}:disabled")).await?;
    cx.log("an unknown code: Invalid invite, Join disabled");
    Ok(())
}

#[allow(dead_code)]
fn frames_since(f: Frames) -> u64 {
    f.drawn
}

// ── Media playback (fixture channel, memory sources, the null audio sink) ────────────────────

/// The clip the fixture's video attachments play: `DECIBELL_MEDIA_CLIP` (a file, for
/// measurements with a real 1080p clip), else the media crate's 60 s test file.
fn media_clip() -> std::sync::Arc<Vec<u8>> {
    let bytes = std::env::var_os("DECIBELL_MEDIA_CLIP")
        .and_then(|path| std::fs::read(path).ok())
        .unwrap_or_else(|| include_bytes!("../../decibell-media/tests/assets/sync60.mp4").to_vec());
    std::sync::Arc::new(bytes)
}

fn media_setup(w: &TestCx) -> Result<Entity<crate::playback::Playback>> {
    ensure!(
        std::env::var("DECIBELL_MEDIA_OUTPUT").is_ok_and(|v| v == "null"),
        "media self-tests run with DECIBELL_MEDIA_OUTPUT=null (nothing audible)"
    );
    w.update(|_, cx| {
        let playback = crate::playback::Playback::global(cx).context("no playback")?;
        let clip = media_clip();
        playback.update(cx, |p, _| {
            p.set_source_provider(Rc::new(move |_, _, _| Some(Box::new(std::io::Cursor::new(clip.to_vec())) as Box<dyn decibell_media::Source>)))
        });
        Ok(playback)
    })?
}

/// Names of this process's threads that belong to playback.
pub(crate) fn media_threads() -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
        for task in tasks.flatten() {
            if let Ok(name) = std::fs::read_to_string(task.path().join("comm")) {
                let name = name.trim().to_string();
                if name.starts_with("decibell-media") || name.starts_with("decibell-video") || name.starts_with("decibell-msink") {
                    names.push(name);
                }
            }
        }
    }
    names.sort();
    names
}

/// The first video surface the list drew (attachment id, the centre of its box).
fn video_host(cx: &App) -> Option<(i64, gpui::Point<gpui::Pixels>, f32)> {
    let hosts = cx.try_global::<crate::player::VideoHosts>()?;
    let hosts = hosts.bounds.borrow();
    let (id, bounds) = hosts.iter().filter(|(_, b)| b.size.height > px(60.)).min_by_key(|(id, _)| **id)?;
    Some((*id, bounds.center(), f32::from(bounds.top())))
}

/// Scrolls the fixture channel until a video card's surface is drawn well inside the window
/// and nothing on screen animates; its attachment id and the centre of its box.
async fn find_video(w: &TestCx, list: &Entity<decibell_chat::MessageList>) -> Result<(i64, gpui::Point<gpui::Pixels>)> {
    for step in 0..60 {
        // Only what the next frame draws counts.
        w.update(|_, cx| {
            if let Some(hosts) = cx.try_global::<crate::player::VideoHosts>() {
                hosts.bounds.borrow_mut().clear();
            }
            let delta = if step == 0 { 1. } else { -240. };
            scroll_by(list, delta, cx);
        })?;
        w.sleep(Duration::from_millis(500)).await;
        let Some((id, at, top)) = w.update(|_, cx| video_host(cx))? else { continue };
        if top <= 90. || f32::from(at.y) >= 560. {
            continue;
        }
        // Nothing else on screen may be drawing (the channel has animated pictures too).
        let before = w.frames()?;
        w.sleep(Duration::from_millis(2500)).await;
        if w.frames()?.since(before).drawn == 0 {
            return Ok((id, at));
        }
    }
    bail!("no video card at rest in the fixture channel")
}

fn active_video(cx: &App) -> Option<i64> {
    model(cx).chat.video.read(cx).active.as_ref().map(|a| a.attachment_id)
}

/// Frames in a window of `seconds` in which nothing should draw. Another window taking or
/// giving the focus redraws ours once (GPUI; the desktop is shared with other tests): a
/// disturbed window is measured again, up to three times, and the quietest one counts.
async fn frames_at_rest(w: &TestCx, seconds: u64) -> Result<Frames> {
    let mut best: Option<Frames> = None;
    for _ in 0..3 {
        let before = w.frames()?;
        w.sleep(Duration::from_secs(seconds)).await;
        let frames = w.frames()?.since(before);
        if best.is_none_or(|b| frames.drawn + frames.presented < b.drawn + b.presented) {
            best = Some(frames);
        }
        if frames.drawn == 0 && frames.presented == 0 {
            break;
        }
    }
    best.context("no measurement")
}

async fn check_media_idle(cx: TestCx) -> Result<()> {
    let (w, pane) = fixture_window(&cx, crate::fixture::ATTACHMENTS)?;
    let result = async {
        media_setup(&w)?;
        let list = w.update(|_, cx| pane.read(cx).list.clone())?;
        find_video(&w, &list).await?;
        w.mouse_move(point(px(4.), px(4.)))?;
        w.sleep(Duration::from_millis(1500)).await;
        w.settle().await?;
        let frames = frames_at_rest(&w, 5).await?;
        let threads = media_threads();
        let decoders = w.update(|_, cx| decibell_video::VideoHub::global(cx).decoder_threads())?;
        cx.log(format_args!(
            "video and audio cards at rest for 5 s: {} frames drawn, {} presented; playback threads {threads:?}; decoder threads {decoders}",
            frames.drawn, frames.presented
        ));
        ensure!(frames.drawn == 0 && frames.presented == 0, "{} frames drawn, {} presented with nothing playing", frames.drawn, frames.presented);
        ensure!(threads.is_empty() && decoders == 0, "threads with nothing playing: {threads:?}");
        anyhow::Ok(())
    }
    .await;
    let _ = w.update(|window, _| window.remove_window());
    result
}

async fn check_media_video(cx: TestCx) -> Result<()> {
    let (w, pane) = fixture_window(&cx, crate::fixture::ATTACHMENTS)?;
    let result = async {
        let playback = media_setup(&w)?;
        let list = w.update(|_, cx| pane.read(cx).list.clone())?;
        let (id, at) = find_video(&w, &list).await?;
        w.settle().await?;
        let memory_before = private_mb();
        let hub = w.update(|_, cx| decibell_video::VideoHub::global(cx))?;
        let stream = hub.stream(&format!("media:{}:{id}", daily_gaming().wire()));
        let clicked = Instant::now();
        w.click(at)?;
        wait_for(&w, Duration::from_secs(2), "the card to become the playing one", move |cx| active_video(cx) == Some(id)).await?;
        let s = stream.clone();
        wait_for(&w, Duration::from_secs(10), "the first picture", move |_| s.stats().presented > 0).await?;
        let first = clicked.elapsed();
        let stats = stream.stats();
        cx.log(format_args!(
            "click to first picture on screen: {} ms; {}x{} {} decoded with {}",
            first.as_millis(),
            stats.width,
            stats.height,
            stats.codec.map_or("?", |c| c.label()),
            stats.backend.map_or("no decoder", |b| b.label())
        ));
        // The pointer leaves the video: the controls go (3 s after the last move while it is on
        // it), and from then on a picture is a present, not a frame of the list.
        w.mouse_move(point(px(4.), px(4.)))?;
        w.sleep(Duration::from_millis(600)).await;
        let (frames_before, stats_before, at_before, threads_before) = (w.frames()?, stream.stats(), Instant::now(), thread_table());
        w.sleep(Duration::from_secs(4)).await;
        let (frames, stats, seconds) = (w.frames()?.since(frames_before), stream.stats(), at_before.elapsed().as_secs_f64());
        cx.log(format_args!("threads while playing: {}", thread_delta(&threads_before, seconds)));
        let presented = stats.presented - stats_before.presented;
        let published = stats.published - stats_before.published;
        cx.log(format_args!(
            "playing, controls hidden, {seconds:.2} s: {published} pictures published ({:.2} per s), {presented} presented, {} overtaken, {} dropped; the window drew {} frames and presented {}; playback threads {:?}",
            published as f64 / seconds,
            stats.replaced - stats_before.replaced,
            stats.dropped - stats_before.dropped,
            frames.drawn,
            frames.presented,
            media_threads()
        ));
        ensure!(published > 0 && stats.dropped == stats_before.dropped, "pictures were shed");
        ensure!(frames.drawn <= 2, "the list drew {} frames while a video played with its controls hidden", frames.drawn);
        let memory_playing = private_mb();
        // Pause: a click on the picture (220 ms later, unless a second click follows).
        w.click(at)?;
        w.sleep(Duration::from_millis(900)).await;
        w.mouse_move(point(px(4.), px(4.)))?;
        w.settle().await?;
        let stats_before = stream.stats();
        let cpu_before = thread_cpu_ms();
        let frames = frames_at_rest(&w, 3).await?;
        let stats = stream.stats();
        let cpu = thread_cpu_ms() - cpu_before;
        cx.log(format_args!(
            "paused 3 s: {} pictures published, {} frames drawn, {} presented; playback threads {:?} used {cpu} ms of CPU",
            stats.published - stats_before.published,
            frames.drawn,
            frames.presented,
            media_threads()
        ));
        ensure!(stats.published == stats_before.published, "pictures while paused");
        ensure!(frames.drawn == 0 && frames.presented == 0, "{} frames drawn, {} presented while paused", frames.drawn, frames.presented);
        ensure!(!media_threads().iter().any(|t| t.starts_with("decibell-msink")), "the audio sink is still open 3 s after a pause");
        ensure!(cpu <= 2, "the paused player's threads used {cpu} ms of CPU in 3 s");
        // Resume, seek, the end.
        w.click(at)?;
        let (s, n) = (stream.clone(), stats.published);
        wait_for(&w, Duration::from_secs(5), "pictures after the resume", move |_| s.stats().published > n + 5).await?;
        let duration = w.update(|_, cx| playback.read(cx).video_times().1)?;
        let target = (duration - 2_000_000).max(0);
        let sought = Instant::now();
        let n = stream.stats().published;
        w.update(|_, cx| playback.update(cx, |p, cx| p.seek_video_to(target, cx)))?;
        let s = stream.clone();
        wait_for(&w, Duration::from_secs(10), "the picture of the seek", move |_| s.stats().published > n).await?;
        let position = w.update(|_, cx| playback.read(cx).video_times().0)?;
        cx.log(format_args!(
            "seek to {:.2} s of {:.2} s: picture after {} ms, position {:.2} s",
            target as f64 / 1e6,
            duration as f64 / 1e6,
            sought.elapsed().as_millis(),
            position as f64 / 1e6
        ));
        ensure!((position - target).abs() < 500_000, "the position after the seek is {position}");
        let p = playback.clone();
        wait_for(&w, Duration::from_secs(15), "the end", move |cx| p.read(cx).video_phase() == Some(decibell_media::Phase::Ended)).await?;
        // Gone: another channel's worth of nothing.
        w.update(|_, cx| model(cx).chat.video.update(cx, |v, cx| v.set_active(None, cx)))?;
        wait_for(&w, Duration::from_secs(10), "the player's threads to end", |_| media_threads().is_empty()).await?;
        w.sleep(Duration::from_millis(800)).await;
        let memory_after = private_mb();
        cx.log(format_args!(
            "private memory: {memory_before:.1} MB before, {memory_playing:.1} MB playing, {memory_after:.1} MB after ({:+.1} MB)",
            memory_after - memory_before
        ));
        anyhow::Ok(())
    }
    .await;
    let _ = w.update(|window, _| window.remove_window());
    result
}

/// Per thread name: CPU milliseconds and voluntary context switches (wakeups) so far.
fn thread_table() -> std::collections::BTreeMap<String, (u64, u64)> {
    let mut table = std::collections::BTreeMap::new();
    if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
        for task in tasks.flatten() {
            let name = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default().trim().to_string();
            let stat = std::fs::read_to_string(task.path().join("stat")).unwrap_or_default();
            let fields: Vec<&str> = stat.rsplit(") ").next().unwrap_or("").split_whitespace().collect();
            let cpu = (fields.get(11).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0) + fields.get(12).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)) * 10;
            let status = std::fs::read_to_string(task.path().join("status")).unwrap_or_default();
            let wakes = status.lines().find(|l| l.starts_with("voluntary_ctxt_switches")).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            let entry = table.entry(name).or_insert((0, 0));
            entry.0 += cpu;
            entry.1 += wakes;
        }
    }
    table
}

/// What each thread name did between two tables, busiest first: "name cpu ms / wakeups".
fn thread_delta(before: &std::collections::BTreeMap<String, (u64, u64)>, seconds: f64) -> String {
    let now = thread_table();
    let mut rows: Vec<(String, u64, u64)> = now
        .iter()
        .map(|(name, (cpu, wakes))| {
            let was = before.get(name).copied().unwrap_or((0, 0));
            (name.clone(), cpu.saturating_sub(was.0), wakes.saturating_sub(was.1))
        })
        .filter(|(_, cpu, wakes)| *cpu > 0 || *wakes as f64 / seconds >= 1.)
        .collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)));
    let total: u64 = rows.iter().map(|r| r.1).sum();
    let list: Vec<String> = rows.iter().take(10).map(|(name, cpu, wakes)| format!("{name} {:.1} % / {:.0} wakes per s", *cpu as f64 / seconds / 10., *wakes as f64 / seconds)).collect();
    format!("{:.1} % of a core in all; {}", total as f64 / seconds / 10., list.join("; "))
}

/// CPU time (user + system) of this process's playback threads, in milliseconds.
fn thread_cpu_ms() -> u64 {
    let mut ticks = 0u64;
    if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
        for task in tasks.flatten() {
            let name = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
            if !(name.starts_with("decibell-media") || name.starts_with("decibell-video") || name.starts_with("decibell-msink")) {
                continue;
            }
            if let Ok(stat) = std::fs::read_to_string(task.path().join("stat"))
                && let Some(rest) = stat.rsplit(") ").next()
            {
                let fields: Vec<&str> = rest.split_whitespace().collect();
                ticks += fields.get(11).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0) + fields.get(12).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            }
        }
    }
    ticks * 10
}

fn fixture_media(id: i64) -> decibell_model::chat::viewers::ActiveMedia {
    decibell_model::chat::viewers::ActiveMedia {
        attachment_id: id,
        server: daily_gaming(),
        channel: ChannelId::from("media-test"),
        filename: "clip".into(),
        width: 0,
        height: 0,
    }
}

/// `media-resume-volume`: the video's volume bar and mute button set the saved volume (written
/// to `config.json`, which the next start reads) and the next video starts with it; a video left
/// part-way reads "Paused at 0:02" and a click plays it on from there (`PersistentVideoLayer`'s
/// `lastTime`).
async fn check_media_resume(cx: TestCx) -> Result<()> {
    use decibell_shell::probes;
    let (w, pane) = fixture_window(&cx, crate::fixture::ATTACHMENTS)?;
    let result = async {
        let playback = media_setup(&w)?;
        let list = w.update(|_, cx| pane.read(cx).list.clone())?;
        let (id, at) = find_video(&w, &list).await?;
        w.settle().await?;
        w.click(at)?;
        let p = playback.clone();
        wait_for(&w, Duration::from_secs(10), "playing", move |cx| p.read(cx).video_times().0 > 300_000).await?;
        w.mouse_move(point(at.x + px(2.), at.y))?;
        let p = playback.clone();
        wait_for(&w, Duration::from_secs(2), "the controls", move |cx| p.read(cx).controls() == (true, 1.)).await?;
        // The volume bar at a quarter, then the mute button.
        let bar = probes::bounds("media-volume-bar").context("the volume bar")?;
        let quarter = point(bar.left() + bar.size.width * 0.25, bar.center().y);
        w.mouse_move(quarter)?;
        w.sleep(Duration::from_millis(60)).await;
        w.click(quarter)?;
        wait_for(&w, Duration::from_secs(2), "the volume at a quarter", |cx| model(cx).settings.read(cx).get().media_video_volume.is_some_and(|v| (v - 0.25).abs() < 0.03)).await?;
        let mute = probes::bounds("media-mute").context("the mute button")?;
        w.click(mute.center())?;
        wait_for(&w, Duration::from_secs(2), "muted", |cx| model(cx).settings.read(cx).get().media_video_muted).await?;
        let volume = w.update(|_, cx| model(cx).settings.read(cx).get().media_video_volume)?.unwrap_or_default();
        // Saved where the next start reads it.
        let file = PathBuf::from(std::env::var_os("DECIBELL_USER_DATA_DIR").context("no profile")?).join("config.json");
        let started = Instant::now();
        loop {
            let saved: serde_json::Value = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
            let saved = &saved["settings"];
            if saved["media_video_muted"] == true && saved["media_video_volume"].as_f64().is_some_and(|v| (v - volume).abs() < 1e-6) {
                break;
            }
            ensure!(started.elapsed() < Duration::from_secs(5), "config.json doesn't hold the volume and mute: {saved}");
            w.sleep(Duration::from_millis(100)).await;
        }
        cx.log(format_args!("the volume bar at a quarter: {volume:.2}; the mute button: muted; config.json holds both"));
        // Left part-way: another video replaces it.
        let p = playback.clone();
        wait_for(&w, Duration::from_secs(10), "2.2 s in", move |cx| p.read(cx).video_times().0 > 2_200_000).await?;
        let left_at = w.update(|_, cx| playback.read(cx).video_times().0)?;
        w.update(|_, cx| model(cx).chat.video.update(cx, |v, cx| v.set_active(Some(fixture_media(990_002)), cx)))?;
        let p = playback.clone();
        wait_for(&w, Duration::from_secs(10), "the other video", move |cx| p.read(cx).active_ids().0 == Some(990_002) && p.read(cx).video_times().0 > 0).await?;
        // The next video starts with the saved volume, muted.
        let applied = w.update(|_, cx| playback.read(cx).volumes())?;
        ensure!(applied.1 && (applied.0 - volume).abs() < 1e-6, "the next video's volume: {applied:?}");
        let channel = ChannelId::from(crate::fixture::ATTACHMENTS);
        let label = w.update(|_, cx| crate::playback::paused_label(&channel, id, cx))?;
        cx.log(format_args!("left at {:.2} s for another video: the card reads {label:?}", left_at as f64 / 1e6));
        ensure!(label.as_deref() == Some("Paused at 0:02"), "the card left at {left_at} µs reads {label:?}");
        // A click on its card: on from there.
        w.update(|_, cx| list.update(cx, |_, cx| cx.notify()))?;
        w.settle().await?;
        let (_, at) = find_video(&w, &list).await?;
        w.click(at)?;
        let p = playback.clone();
        wait_for(&w, Duration::from_secs(10), "the first video again", move |cx| p.read(cx).active_ids().0 == Some(id) && p.read(cx).video_times().0 > 0).await?;
        let first = w.update(|_, cx| playback.read(cx).video_times().0)?;
        cx.log(format_args!("played again: from {:.2} s", first as f64 / 1e6));
        ensure!(first >= left_at - 300_000, "played again from {first} µs, not from where it was left ({left_at} µs)");
        anyhow::Ok(())
    }
    .await;
    w.update(|_, cx| {
        let m = model(cx);
        m.chat.video.update(cx, |v, cx| v.set_active(None, cx));
        m.settings.update(cx, |s, cx| s.change(|v| {
            v.media_video_volume = None;
            v.media_video_muted = false;
        }, cx));
    })?;
    let _ = wait_for(&w, Duration::from_secs(10), "the players' threads to end", |_| media_threads().is_empty()).await;
    let _ = w.update(|window, _| window.remove_window());
    result
}

async fn check_media_audio(cx: TestCx) -> Result<()> {
    let (w, pane) = fixture_window(&cx, crate::fixture::ATTACHMENTS)?;
    let result = async {
        media_setup(&w)?;
        let list = w.update(|_, cx| pane.read(cx).list.clone())?;
        rest(&w, &list).await?;
        let audio = w.update(|_, cx| model(cx).chat.audio.clone())?;
        w.update(|_, cx| audio.update(cx, |a, cx| a.set_active(Some(fixture_media(990_001)), cx)))?;
        let a = audio.clone();
        let t = wait_for(&w, Duration::from_secs(10), "the sound to start", move |cx| a.read(cx).playing && a.read(cx).time_secs > 0.3).await?;
        let (time, duration) = w.update(|_, cx| (audio.read(cx).time_secs, audio.read(cx).duration_secs))?;
        cx.log(format_args!("audio: playing {} ms after it became the active one, at {time:.2} s of {duration:.2} s; threads {:?}", t.as_millis(), media_threads()));
        ensure!(duration > 59. && duration < 61., "duration {duration}");
        ensure!(media_threads().iter().any(|t| t.starts_with("decibell-msink")), "no sink stream while playing");
        ensure!(!media_threads().iter().any(|t| t.starts_with("decibell-video")), "a video decoder for an audio attachment");
        // The card's button: the mirrored state flips, the player follows.
        w.update(|_, cx| audio.update(cx, |a, cx| a.set_playback(Some(false), None, None, cx)))?;
        w.sleep(Duration::from_millis(900)).await;
        let paused_at = w.update(|_, cx| audio.read(cx).time_secs)?;
        w.settle().await?;
        let frames = frames_at_rest(&w, 2).await?;
        let now = w.update(|_, cx| audio.read(cx).time_secs)?;
        cx.log(format_args!("audio paused at {paused_at:.2} s: {} frames in 2 s, threads {:?}", frames.drawn, media_threads()));
        ensure!((now - paused_at).abs() < 0.01, "the time moved while paused");
        ensure!(frames.drawn == 0, "{} frames while paused", frames.drawn);
        ensure!(!media_threads().iter().any(|t| t.starts_with("decibell-msink")), "the sink is open while paused");
        w.update(|_, cx| {
            if let Some(p) = crate::playback::Playback::global(cx) {
                p.update(cx, |p, cx| p.seek_audio(58. / 60., cx));
            }
            audio.update(cx, |a, cx| a.set_playback(Some(true), None, None, cx));
        })?;
        let a = audio.clone();
        wait_for(&w, Duration::from_secs(5), "the seek", move |cx| a.read(cx).time_secs > 57.9).await?;
        let a = audio.clone();
        wait_for(&w, Duration::from_secs(10), "the end", move |cx| !a.read(cx).playing).await?;
        let end = w.update(|_, cx| audio.read(cx).time_secs)?;
        cx.log(format_args!("audio: sought to 58 s, ended at {end:.2} s"));
        w.update(|_, cx| audio.update(cx, |a, cx| a.set_active(None, cx)))?;
        wait_for(&w, Duration::from_secs(10), "the player's thread to end", |_| media_threads().is_empty()).await?;
        anyhow::Ok(())
    }
    .await;
    let _ = w.update(|window, _| window.remove_window());
    result
}

async fn check_media_persist(cx: TestCx) -> Result<()> {
    let (w, pane) = fixture_window(&cx, crate::fixture::ATTACHMENTS)?;
    let result = async {
        let playback = media_setup(&w)?;
        let list = w.update(|_, cx| pane.read(cx).list.clone())?;
        let (id, at) = find_video(&w, &list).await?;
        w.settle().await?;
        let hub = w.update(|_, cx| decibell_video::VideoHub::global(cx))?;
        let stream = hub.stream(&format!("media:{}:{id}", daily_gaming().wire()));
        w.click(at)?;
        let s = stream.clone();
        wait_for(&w, Duration::from_secs(10), "the first picture", move |_| s.stats().presented > 0).await?;
        // Scroll its row away.
        let (low, high) = w.update(|_, cx| list.read(cx).scroll_range())?;
        let here = w.update(|_, cx| list.update(cx, |l, cx| l.scroll_position(cx)))?;
        let away = if here - low > high - here { low - here } else { high - here };
        ensure!(away.abs() > 600., "the fixture channel is too short to scroll the video away ({low}..{high}, at {here})");
        w.update(|_, cx| scroll_by(&list, away, cx))?;
        rest(&w, &list).await?;
        w.sleep(Duration::from_millis(400)).await;
        let (before, position_before) = (stream.stats(), w.update(|_, cx| playback.read(cx).video_times().0)?);
        w.sleep(Duration::from_secs(2)).await;
        let (after, position_after) = (stream.stats(), w.update(|_, cx| playback.read(cx).video_times().0)?);
        cx.log(format_args!(
            "row scrolled away for 2 s: the position went {:.2} → {:.2} s, {} pictures published, threads {:?}",
            position_before as f64 / 1e6,
            position_after as f64 / 1e6,
            after.published - before.published,
            media_threads()
        ));
        ensure!(position_after - position_before > 1_500_000, "playback did not go on while the row was away");
        ensure!(after.published == before.published, "pictures were published for a video nothing shows");
        ensure!(w.update(|_, cx| active_video(cx))? == Some(id), "still the active video");
        // Back: pictures again.
        w.update(|_, cx| scroll_by(&list, -away, cx))?;
        let (s, n) = (stream.clone(), after.published);
        wait_for(&w, Duration::from_secs(5), "pictures after scrolling back", move |_| s.stats().published > n + 5).await?;
        cx.log("scrolled back: pictures again");
        // A second video replaces the first; an audio attachment plays beside it.
        w.update(|_, cx| {
            let m = model(cx);
            m.chat.video.update(cx, |v, cx| v.set_active(Some(fixture_media(990_002)), cx));
            m.chat.audio.update(cx, |a, cx| a.set_active(Some(fixture_media(990_003)), cx));
        })?;
        let a = w.update(|_, cx| model(cx).chat.audio.clone())?;
        wait_for(&w, Duration::from_secs(10), "the audio beside the video", move |cx| a.read(cx).time_secs > 0.3).await?;
        let p = playback.clone();
        wait_for(&w, Duration::from_secs(10), "the second video", move |cx| p.read(cx).video_times().0 > 300_000).await?;
        let threads = media_threads();
        let controls = threads.iter().filter(|t| t.as_str() == "decibell-media").count();
        cx.log(format_args!("a second video and an audio attachment: threads {threads:?}"));
        ensure!(controls == 2, "{controls} players for one video and one audio");
        ensure!(w.update(|_, cx| playback.read(cx).active_ids())? == (Some(990_002), Some(990_003)), "the active attachments");
        // Leaving the channel stops both (`clearChannel`).
        w.update(|_, cx| model(cx).nav.update(cx, |nav, cx| nav.set_active_channel(Some(ChannelId::from("elsewhere")), cx)))?;
        w.sleep(Duration::from_millis(200)).await;
        ensure!(w.update(|_, cx| playback.read(cx).active_ids())? == (None, None), "playback survived the channel change");
        wait_for(&w, Duration::from_secs(10), "the players' threads to end", |_| media_threads().is_empty()).await?;
        cx.log("another channel: both stopped, no thread left");
        anyhow::Ok(())
    }
    .await;
    let _ = w.update(|window, _| window.remove_window());
    result
}

async fn check_media_poster(cx: TestCx) -> Result<()> {
    let (w, pane) = fixture_window(&cx, crate::fixture::ATTACHMENTS)?;
    let result = async {
        let playback = media_setup(&w)?;
        let list = w.update(|_, cx| pane.read(cx).list.clone())?;
        let (id, at) = find_video(&w, &list).await?;
        w.settle().await?;
        let hub = w.update(|_, cx| decibell_video::VideoHub::global(cx))?;
        ensure!(hub.live_textures() == 0, "{} plane textures before anything played", hub.live_textures());
        w.click(at)?;
        let p = playback.clone();
        wait_for(&w, Duration::from_secs(10), "a second and a half of the video", move |cx| p.read(cx).video_times().0 > 1_500_000).await?;
        let media = w.update(|_, cx| model(cx).chat.video.read(cx).active.clone())?.context("no active video")?;
        ensure!(w.update(|_, cx| crate::playback::poster(&media.channel, id, cx).is_none())?, "a poster while the video plays");
        // It stops (another attachment would do the same): the card is at rest again.
        w.update(|_, cx| model(cx).chat.video.update(cx, |v, cx| v.set_active(None, cx)))?;
        wait_for(&w, Duration::from_secs(10), "the player's threads to end", |_| media_threads().is_empty()).await?;
        w.mouse_move(point(px(4.), px(4.)))?;
        w.sleep(Duration::from_millis(600)).await;
        w.settle().await?;
        let (channel, still) = (media.channel.clone(), w.update(|_, cx| crate::playback::poster(&media.channel, id, cx))?);
        let still = still.context("the played video's card has no poster")?;
        let paused = w.update(|_, cx| crate::playback::paused_label(&channel, id, cx))?;
        let frames = frames_at_rest(&w, 3).await?;
        cx.log(format_args!(
            "stopped after 1.5 s: the card's poster is the last picture ({}x{}), kept in its slot ({} plane textures alive, no decoder thread: {}); {:?}; 3 s at rest with it on screen: {} frames drawn, {} presented",
            still.size().0,
            still.size().1,
            hub.live_textures(),
            hub.decoder_threads(),
            paused,
            frames.drawn,
            frames.presented
        ));
        ensure!(hub.live_textures() > 0 && hub.live_textures() <= 2 * 5, "{} plane textures kept for one poster", hub.live_textures());
        ensure!(hub.decoder_threads() == 0, "a decoder thread for a card at rest");
        ensure!(frames.drawn == 0 && frames.presented == 0, "{} frames drawn, {} presented with a poster at rest", frames.drawn, frames.presented);
        ensure!(paused.is_some_and(|label| label.starts_with("Paused at")), "no \"Paused at\" beside the poster");
        drop(still);
        // The next play resumes where it was, and the poster gives way to the picture.
        w.click(at)?;
        let p = playback.clone();
        wait_for(&w, Duration::from_secs(10), "the resumed video", move |cx| p.read(cx).video_phase() == Some(decibell_media::Phase::Playing) && p.read(cx).video_times().0 > 1_400_000).await?;
        // Leaving the channel: stopped, and nothing of the channel is kept.
        w.update(|_, cx| model(cx).nav.update(cx, |nav, cx| nav.set_active_channel(Some(ChannelId::from("elsewhere")), cx)))?;
        wait_for(&w, Duration::from_secs(10), "the player's threads to end", |_| media_threads().is_empty()).await?;
        let (h, c) = (hub.clone(), channel.clone());
        wait_for(&w, Duration::from_secs(10), "the poster and its textures to go", move |cx| crate::playback::poster(&c, id, cx).is_none() && h.live_textures() == 0).await?;
        cx.log("played again: resumed past 1.4 s; another channel: no poster, 0 plane textures alive");
        anyhow::Ok(())
    }
    .await;
    let _ = w.update(|window, _| window.remove_window());
    result
}

/// A source nothing can be read from (a file the service refuses).
struct Refused;

impl std::io::Read for Refused {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("refused by the self-test"))
    }
}

impl std::io::Seek for Refused {
    fn seek(&mut self, _: std::io::SeekFrom) -> std::io::Result<u64> {
        Err(std::io::Error::other("refused by the self-test"))
    }
}

async fn check_media_keys(cx: TestCx) -> Result<()> {
    use decibell_media::Phase;
    use decibell_shell::probes;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    /// The fixture's voice note (`attachment_payloads`: row 10, second file).
    const NOTE: i64 = 101;
    ensure!(probes::enabled(), "media-keys runs with DECIBELL_TEST_PROBES=1");
    let (w, pane) = fixture_window_with(&cx, crate::fixture::ATTACHMENTS, true)?;
    let result = async {
        let playback = media_setup(&w)?;
        // The same clip, through a provider that can be told to refuse, counting what it opens.
        let (refuse, opened) = (std::sync::Arc::new(AtomicBool::new(false)), std::sync::Arc::new(AtomicUsize::new(0)));
        let clip = media_clip();
        let (r, o) = (refuse.clone(), opened.clone());
        w.update(|_, cx| {
            playback.update(cx, |p, _| {
                p.set_source_provider(Rc::new(move |_, _, _| {
                    o.fetch_add(1, Ordering::SeqCst);
                    Some(if r.load(Ordering::SeqCst) {
                        Box::new(Refused) as Box<dyn decibell_media::Source>
                    } else {
                        Box::new(std::io::Cursor::new(clip.to_vec()))
                    })
                }))
            })
        })?;
        let list = w.update(|_, cx| pane.read(cx).list.clone())?;
        rest(&w, &list).await?;
        let audio = w.update(|_, cx| model(cx).chat.audio.clone())?;
        let card_key = format!("audio-card-{NOTE}");
        let play_key = format!("audio-play-{NOTE}");
        let key = card_key.clone();
        wait_for(&w, Duration::from_secs(5), "the voice note's card", move |_| probes::bounds(&key).is_some()).await?;
        let card = probes::bounds(&card_key).context("the audio card")?;
        ensure!(card.top() > px(60.) && card.bottom() < px(720.), "the voice note's card is not on screen ({card:?})");

        // ── The audio card: a press focuses it, Space plays and pauses ──
        // On its name: no button there.
        w.click(point(card.left() + px(150.), card.top() + px(24.)))?;
        w.settle().await?;
        let focused = w.update(|window, cx| {
            let (handle, card) = playback.read(cx).audio_focus();
            (handle.is_focused(window), card)
        })?;
        ensure!(focused == (true, Some(NOTE)), "a press on the audio card did not focus it: {focused:?}");
        ensure!(w.update(|_, cx| audio.read(cx).active.is_none())?, "a press on the card's name started it");
        w.keystroke("k")?;
        w.sleep(Duration::from_millis(100)).await;
        ensure!(w.update(|_, cx| audio.read(cx).active.is_none())?, "a key other than Space started the audio");
        w.keystroke("space")?;
        let a = audio.clone();
        let t = wait_for(&w, Duration::from_secs(10), "Space to start the audio", move |cx| {
            let a = a.read(cx);
            a.active.as_ref().is_some_and(|m| m.attachment_id == NOTE) && a.playing && a.time_secs > 0.3
        })
        .await?;
        cx.log(format_args!("audio card focused by a press; Space: playing, 0.3 s in after {} ms", t.as_millis()));
        w.keystroke("space")?;
        let a = audio.clone();
        wait_for(&w, Duration::from_secs(3), "Space to pause the audio", move |cx| !a.read(cx).playing).await?;
        w.sleep(Duration::from_millis(400)).await;
        let paused_at = w.update(|_, cx| audio.read(cx).time_secs)?;
        w.sleep(Duration::from_millis(500)).await;
        let later = w.update(|_, cx| audio.read(cx).time_secs)?;
        ensure!((later - paused_at).abs() < 0.01, "the audio went on after Space paused it ({paused_at} → {later})");
        w.keystroke("space")?;
        let a = audio.clone();
        wait_for(&w, Duration::from_secs(3), "Space to resume the audio", move |cx| a.read(cx).playing && a.read(cx).time_secs > paused_at + 0.2).await?;
        cx.log(format_args!("Space: paused at {paused_at:.2} s (still there 0.5 s later); Space: playing again"));

        // ── A source that fails: the line under the card, and the retry ──
        w.update(|_, cx| audio.update(cx, |a, cx| a.set_active(None, cx)))?;
        rest(&w, &list).await?;
        let height_before = probes::bounds(&card_key).context("the audio card")?.size.height;
        refuse.store(true, Ordering::SeqCst);
        let opened_before = opened.load(Ordering::SeqCst);
        let button = probes::bounds(&play_key).context("the audio card's play button")?;
        w.click(button.center())?;
        let p = playback.clone();
        wait_for(&w, Duration::from_secs(10), "the failure", move |cx| p.read(cx).audio_error(NOTE).is_some()).await?;
        rest(&w, &list).await?;
        let reason = w.update(|_, cx| playback.read(cx).audio_error(NOTE))?.unwrap_or_default();
        let height_failed = probes::bounds(&card_key).context("the audio card")?.size.height;
        cx.log(format_args!(
            "a source that refuses: \"Failed to load: {reason}\"; the card is {} px tall ({} px before)",
            f32::from(height_failed),
            f32::from(height_before)
        ));
        ensure!(height_failed > height_before + px(20.), "the card did not grow for its error line");
        ensure!(opened.load(Ordering::SeqCst) == opened_before + 1, "the source was opened {} times", opened.load(Ordering::SeqCst) - opened_before);
        ensure!(!w.update(|_, cx| audio.read(cx).playing)?, "a failed attachment counts as playing");
        // Space on the card tries again (and is refused again).
        w.keystroke("space")?;
        let (o, n) = (opened.clone(), opened_before + 2);
        wait_for(&w, Duration::from_secs(5), "Space to open the player again", move |_| o.load(Ordering::SeqCst) == n).await?;
        let p = playback.clone();
        wait_for(&w, Duration::from_secs(10), "the second failure", move |cx| p.read(cx).audio_error(NOTE).is_some()).await?;
        // A click on the button tries again; this time the file is there.
        refuse.store(false, Ordering::SeqCst);
        rest(&w, &list).await?;
        let button = probes::bounds(&play_key).context("the audio card's play button")?;
        w.click(button.center())?;
        let a = audio.clone();
        wait_for(&w, Duration::from_secs(10), "the retry to play", move |cx| a.read(cx).playing && a.read(cx).time_secs > 0.3).await?;
        // It plays: its card redraws four times a second (the running time), so the window is
        // not waited to rest here; the row's new height is in by the next frames.
        w.sleep(Duration::from_millis(600)).await;
        let height_after = probes::bounds(&card_key).context("the audio card")?.size.height;
        ensure!(w.update(|_, cx| playback.read(cx).audio_error(NOTE))?.is_none(), "the error stayed after a retry that plays");
        ensure!(height_after == height_before, "the card kept its error line's height ({height_after:?})");
        ensure!(opened.load(Ordering::SeqCst) == opened_before + 3, "the retries opened {} sources", opened.load(Ordering::SeqCst) - opened_before);
        cx.log(format_args!(
            "Space: opened again (refused again); a click on the button: opened again, plays, the line is gone (the card is {} px again)",
            f32::from(height_after)
        ));
        w.update(|_, cx| audio.update(cx, |a, cx| a.set_active(None, cx)))?;

        // ── The video's keys ──
        let (id, at) = find_video(&w, &list).await?;
        w.settle().await?;
        let hub = w.update(|_, cx| decibell_video::VideoHub::global(cx))?;
        let stream = hub.stream(&format!("media:{}:{id}", daily_gaming().wire()));
        w.click(at)?;
        let s = stream.clone();
        wait_for(&w, Duration::from_secs(10), "the first picture", move |_| s.stats().presented > 0).await?;
        let phase = |want: Phase| {
            let p = playback.clone();
            move |cx: &mut App| p.read(cx).video_phase() == Some(want.clone())
        };
        wait_for(&w, Duration::from_secs(5), "the video to play", phase(Phase::Playing)).await?;
        // A press on the player gives it the keys (and, 220 ms later, pauses it).
        w.click(at)?;
        wait_for(&w, Duration::from_secs(3), "the click to pause", phase(Phase::Paused)).await?;
        w.keystroke("space")?;
        wait_for(&w, Duration::from_secs(3), "Space to play the video", phase(Phase::Playing)).await?;
        w.keystroke("space")?;
        wait_for(&w, Duration::from_secs(3), "Space to pause the video", phase(Phase::Paused)).await?;
        let before = w.update(|_, cx| playback.read(cx).video_times().0)?;
        let near = |target: i64| {
            let p = playback.clone();
            move |cx: &mut App| (p.read(cx).video_times().0 - target).abs() < 300_000
        };
        w.keystroke("right")?;
        wait_for(&w, Duration::from_secs(5), "Right to seek 5 s on", near(before + 5_000_000)).await?;
        w.keystroke("right")?;
        wait_for(&w, Duration::from_secs(5), "Right again", near(before + 10_000_000)).await?;
        let ahead = w.update(|_, cx| playback.read(cx).video_times().0)?;
        w.keystroke("left")?;
        wait_for(&w, Duration::from_secs(5), "Left to seek 5 s back", near(before + 5_000_000)).await?;
        let back = w.update(|_, cx| playback.read(cx).video_times().0)?;
        cx.log(format_args!(
            "video keys: Space plays and pauses; paused at {:.2} s, Right Right: {:.2} s, Left: {:.2} s",
            before as f64 / 1e6,
            ahead as f64 / 1e6,
            back as f64 / 1e6
        ));
        w.keystroke("space")?;
        wait_for(&w, Duration::from_secs(3), "Space to play the video again", phase(Phase::Playing)).await?;

        // ── The controls' fade: the pointer rests on the playing video ──
        // The idle timer counts from the pointer's last move (`resetIdleTimer`): so does this.
        let rested = Instant::now();
        w.mouse_move(point(at.x + px(3.), at.y))?;
        let p = playback.clone();
        wait_for(&w, Duration::from_secs(2), "the controls", move |cx| p.read(cx).controls() == (true, 1.)).await?;
        let p = playback.clone();
        wait_for(&w, Duration::from_secs(5), "the resting pointer to hide the controls", move |cx| !p.read(cx).controls().0).await?;
        let hidden_after = rested.elapsed();
        let (fading, frames_before) = (Instant::now(), w.frames()?);
        let mut between: Vec<f32> = Vec::new();
        let faded = loop {
            let drawn = w.update(|_, cx| playback.read(cx).controls().1)?;
            if drawn <= 0. {
                break fading.elapsed();
            }
            if drawn < 1. && between.last() != Some(&drawn) {
                between.push(drawn);
            }
            ensure!(fading.elapsed() < Duration::from_secs(2), "the controls were still drawn ({drawn}) 2 s after they were to go");
            w.sleep(Duration::from_millis(8)).await;
        };
        let fade_frames = w.frames()?.since(frames_before).drawn;
        cx.log(format_args!(
            "pointer resting on the playing video: controls to go {} ms after its last move; faded out in {} ms over {fade_frames} frames ({} values between 1 and 0 seen, first {:.2}, last {:.2})",
            hidden_after.as_millis(),
            faded.as_millis(),
            between.len(),
            between.first().copied().unwrap_or(1.),
            between.last().copied().unwrap_or(0.)
        ));
        ensure!(hidden_after >= Duration::from_millis(2990) && hidden_after < Duration::from_millis(3400), "the controls went {} ms after the pointer's last move", hidden_after.as_millis());
        ensure!(between.len() >= 3, "the controls did not fade ({between:?})");
        ensure!(between.windows(2).all(|pair| pair[1] < pair[0]), "the fade is not monotonic: {between:?}");
        ensure!(faded >= Duration::from_millis(200) && faded < Duration::from_millis(600), "the fade took {} ms", faded.as_millis());
        w.sleep(Duration::from_millis(100)).await;
        // Faded out: a picture is a present again, never a frame of the list.
        let (frames_before, stats_before) = (w.frames()?, stream.stats());
        w.sleep(Duration::from_secs(2)).await;
        let (frames, stats) = (w.frames()?.since(frames_before), stream.stats());
        cx.log(format_args!(
            "2 s after the fade, playing, the pointer still on the video: {} frames drawn, {} pictures published",
            frames.drawn,
            stats.published - stats_before.published
        ));
        ensure!(w.update(|_, cx| playback.read(cx).controls())? == (false, 0.), "the controls came back by themselves");
        ensure!(stats.published > stats_before.published, "the video stopped");
        ensure!(frames.drawn == 0, "{} frames drawn in 2 s after the controls faded out", frames.drawn);
        // The pointer moves: they fade back in.
        let frames_before = w.frames()?;
        w.mouse_move(point(at.x - px(3.), at.y))?;
        let p = playback.clone();
        let back = wait_for(&w, Duration::from_secs(2), "the controls to come back", move |cx| p.read(cx).controls() == (true, 1.)).await?;
        cx.log(format_args!("the pointer moved: the controls faded in in {} ms over {} frames", back.as_millis(), w.frames()?.since(frames_before).drawn));
        ensure!(back >= Duration::from_millis(200) && back < Duration::from_millis(600), "the controls came back in {} ms", back.as_millis());

        // ── Fullscreen: F, the download button, Escape ──
        w.keystroke("f")?;
        ensure!(w.update(|_, cx| playback.read(cx).fullscreen)?, "F did not go fullscreen");
        // The pointer rests (it moved under 3 s ago): the controls stay up in fullscreen, as the
        // renderer's wrapper keeps its hover (it is the same element in both states), with no move of
        // this test's pointer. Which pointer: at the switch GPUI takes the pointer's position from the
        // platform (`Window::bounds_changed`), replacing this test's synthetic one: on the desktop the
        // real pointer's (wherever its owner left it), on the private display none (no pointer
        // device: 0, 0). The controls follow it, as they should (audit 2, L-11: they stayed down in
        // two full runs and every private-display run, the platform's pointer not on the video). So:
        // with the platform's pointer on the video they must come up; without it they must be down
        // (and the move below brings them up).
        let mut lowest = 1f32;
        for _ in 0..12 {
            lowest = lowest.min(w.update(|_, cx| playback.read(cx).controls().1)?);
            w.sleep(Duration::from_millis(40)).await;
        }
        let (hover, pointer) = w.update(|window, cx| (playback.read(cx).pointer_state().0, window.mouse_position()))?;
        if hover {
            let p = playback.clone();
            wait_for(&w, Duration::from_secs(1), "the controls up in fullscreen, the pointer still", move |cx| p.read(cx).controls() == (true, 1.)).await?;
            cx.log(format_args!("F with the platform's pointer resting on the video ({pointer:?}): the controls up without a move (drawn at {lowest:.2} or more over the first 0.5 s)"));
        } else {
            let p = playback.clone();
            wait_for(&w, Duration::from_secs(1), "the controls down in fullscreen, the platform's pointer not on the video", move |cx| p.read(cx).controls() == (false, 0.)).await?;
            cx.log(format_args!(
                "F with the platform's pointer not on the video ({pointer:?}: no pointer on this display, or the desktop's elsewhere): the controls down, as for a pointer that isn't there; the rule \"F with the pointer resting keeps them up\" needs a real pointer (HANDOFF §6 c2)"
            ));
        }
        w.sleep(Duration::from_millis(300)).await;
        w.mouse_move(point(at.x + px(9.), at.y + px(4.)))?;
        wait_for(&w, Duration::from_secs(5), "the fullscreen download button", |_| probes::bounds("media-download").is_some()).await?;
        w.sleep(Duration::from_millis(900)).await;
        let (button, viewport, is_fullscreen) = w.update(|window, _| (probes::bounds("media-download"), window.viewport_size(), window.is_fullscreen()))?;
        let button = button.context("the download button")?;
        cx.log(format_args!(
            "F: fullscreen (the window says {is_fullscreen}, {}x{}); the download button is {}x{}, {} px from the right, {} px from the top",
            f32::from(viewport.width),
            f32::from(viewport.height),
            f32::from(button.size.width),
            f32::from(button.size.height),
            f32::from(viewport.width - button.right()),
            f32::from(button.top())
        ));
        ensure!(button.size.width == px(40.) && button.size.height == px(40.), "the download button is {:?}", button.size);
        // A click on it is the button's, not the picture's (which would pause 220 ms later).
        w.click(button.center())?;
        w.sleep(Duration::from_millis(500)).await;
        ensure!(
            w.update(|_, cx| playback.read(cx).fullscreen && playback.read(cx).video_phase() == Some(Phase::Playing))?,
            "the download button's click reached the picture"
        );
        w.keystroke("escape")?;
        ensure!(!w.update(|_, cx| playback.read(cx).fullscreen)?, "Escape did not leave fullscreen");
        w.sleep(Duration::from_millis(900)).await;
        ensure!(w.update(|_, cx| active_video(cx))? == Some(id), "the video stopped with fullscreen");
        cx.log("the download button takes its click (still fullscreen, still playing); Escape: back in the card");
        w.update(|_, cx| model(cx).chat.video.update(cx, |v, cx| v.set_active(None, cx)))?;
        wait_for(&w, Duration::from_secs(10), "the players' threads to end", |_| media_threads().is_empty()).await?;
        anyhow::Ok(())
    }
    .await;
    let _ = w.update(|window, _| {
        if window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        window.remove_window()
    });
    result
}

/// The real path: a clip uploaded to the local stack, played through the attachment service's
/// reader (range requests on demand), then deleted.
async fn check_media_live(cx: TestCx) -> Result<()> {
    ensure!(std::env::var("DECIBELL_MEDIA_OUTPUT").is_ok_and(|v| v == "null"), "media self-tests run with DECIBELL_MEDIA_OUTPUT=null");
    let (channel, list) = open_channel(&cx, "off-topic").await?;
    let name = format!("selftest-clip-{}.mp4", std::process::id());
    let clip = include_bytes!("../../decibell-media/tests/assets/sync60.mp4");
    let newest_before = cx.update(|_, cx| list.read(cx).visible_ids().last().copied().unwrap_or(0))?;
    cx.update(|_, cx| {
        let source = decibell_attachments::upload::UploadSource::Memory { name: name.clone(), mime: "video/mp4".into(), data: bytes::Bytes::from_static(clip) };
        actions::chat::attach_file(daily_gaming(), channel.clone(), source, cx);
    })?;
    let ch = channel.clone();
    wait_for(&cx, Duration::from_secs(15), "the clip to be attached", move |cx| model(cx).chat.composer.read(cx).for_channel(daily_gaming(), &ch).count() > 0).await?;
    cx.update(|_, cx| actions::chat::send_message(daily_gaming(), channel.clone(), "", 0, cx))?;
    let (l, n) = (list.clone(), name.clone());
    wait_for(&cx, Duration::from_secs(30), "the clip's echo", move |cx| {
        let l = l.read(cx);
        l.visible_ids().into_iter().any(|id| id > newest_before && l.row(id).is_some_and(|(m, _)| m.attachments.iter().any(|a| *a.filename == *n)))
    })
    .await?;
    let (message, attachment) = cx
        .update(|_, cx| {
            let l = list.read(cx);
            l.visible_ids().into_iter().find_map(|id| {
                let (m, _) = l.row(id)?;
                let a = m.attachments.iter().find(|a| *a.filename == *name)?;
                Some((id, a.id))
            })
        })?
        .context("the clip's message")?;
    cx.log(format_args!("posted message {message} with attachment {attachment} ({} KB)", clip.len() / 1024));
    let result = async {
        // Its card is the newest row: wait until its surface is drawn, then click it.
        cx.update(|_, cx| {
            if let Some(hosts) = cx.try_global::<crate::player::VideoHosts>() {
                hosts.bounds.borrow_mut().clear();
            }
            cx.notify(list.entity_id());
        })?;
        wait_for(&cx, Duration::from_secs(10), "the clip's card", move |cx| {
            cx.try_global::<crate::player::VideoHosts>().is_some_and(|hosts| hosts.bounds.borrow().contains_key(&attachment))
        })
        .await?;
        let at = cx.update(|_, cx| cx.try_global::<crate::player::VideoHosts>().and_then(|hosts| hosts.bounds.borrow().get(&attachment).map(|b| b.center())))?.context("no box")?;
        let playback = cx.update(|_, cx| crate::playback::Playback::global(cx))?.context("no playback")?;
        let hub = cx.update(|_, cx| decibell_video::VideoHub::global(cx))?;
        let stream = hub.stream(&format!("media:{}:{attachment}", daily_gaming().wire()));
        let clicked = Instant::now();
        cx.click(at)?;
        let s = stream.clone();
        wait_for(&cx, Duration::from_secs(15), "the first picture from the server", move |_| s.stats().presented > 0).await?;
        let first = clicked.elapsed();
        let p = playback.clone();
        wait_for(&cx, Duration::from_secs(10), "a second and a half of it", move |cx| p.read(cx).video_times().0 >= 1_500_000).await?;
        let stats = stream.stats();
        let (_, duration) = cx.update(|_, cx| playback.read(cx).video_times())?;
        cx.log(format_args!(
            "from the attachment service: first picture {} ms after the click, {} pictures in the first 1.5 s, decoded with {}, duration {:.2} s, threads {:?}",
            first.as_millis(),
            stats.published,
            stats.backend.map_or("no decoder", |b| b.label()),
            duration as f64 / 1e6,
            media_threads()
        ));
        ensure!((59_000_000..=61_000_000).contains(&duration), "duration {duration}");
        // A seek far ahead is a range request where the reader lands.
        let (n, sought) = (stream.stats().published, Instant::now());
        cx.update(|_, cx| playback.update(cx, |p, cx| p.seek_video_to(45_000_000, cx)))?;
        let s = stream.clone();
        wait_for(&cx, Duration::from_secs(15), "the picture of the seek", move |_| s.stats().published > n).await?;
        let p = playback.clone();
        wait_for(&cx, Duration::from_secs(10), "playback after the seek", move |cx| p.read(cx).video_times().0 >= 45_500_000).await?;
        cx.log(format_args!("seek to 45 s: picture after {} ms, playing on", sought.elapsed().as_millis()));
        // The same file as sound alone (what an audio attachment's player does with the reader).
        let audio = cx.update(|_, cx| model(cx).chat.audio.clone())?;
        cx.update(|_, cx| {
            let mut media = fixture_media(attachment);
            media.channel = channel.clone();
            audio.update(cx, |a, cx| a.set_active(Some(media), cx));
        })?;
        let a = audio.clone();
        wait_for(&cx, Duration::from_secs(15), "the sound from the server", move |cx| a.read(cx).playing && a.read(cx).time_secs > 0.5).await?;
        cx.log("the same attachment as sound alone: playing");
        cx.update(|_, cx| {
            let m = model(cx);
            m.chat.video.update(cx, |v, cx| v.set_active(None, cx));
            m.chat.audio.update(cx, |a, cx| a.set_active(None, cx));
        })?;
        wait_for(&cx, Duration::from_secs(10), "the players' threads to end", |_| media_threads().is_empty()).await?;
        anyhow::Ok(())
    }
    .await;
    // Delete it whatever happened.
    cx.update(|_, cx| actions::chat::delete_message(daily_gaming(), channel.clone(), message, cx))?;
    let l = list.clone();
    wait_for(&cx, Duration::from_secs(15), "the clip's message to go", move |cx| l.read(cx).row(message).is_none()).await?;
    cx.log(format_args!("deleted message {message}"));
    result
}
