//! `content-download`: against the local stack (`tools/dev/README.md`), signed in as `perf2` in a
//! child app with its own temporary profile (`decibell --check content-download --login perf2`,
//! the shell's pattern): download Daily Gaming `#clips`' seeded `patch-notes.txt` through the
//! panel's path and compare it with the bytes the seed uploaded (the community's stored file, and
//! the seed's literal text); download `ultrawide.png` under the 100 KiB/s cap, pause it from its
//! row, resume it, let it finish and compare it the same way; check "Show in folder" names a file
//! that exists; then delete both files and remove both rows. Downloads go to a folder inside the
//! temporary profile (Settings' download folder), never the user's Downloads.

use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use decibell_attachments::manager::RevealTarget;
use decibell_harness::{SelfTest, TestCx};
use decibell_model::chat::Attachment;
use decibell_model::live::transfers::{DownloadState, DownloadView, TransfersTab};
use decibell_model::stores::navigation::ActiveView;
use decibell_model::{ChannelId, Model, ServerId, actions};
use gpui::App;

const ACCOUNT: &str = "perf2";
const CHECK: &str = "content-download";
/// What `tools/dev/seed.py` uploads as `patch-notes.txt`.
const PATCH_NOTES: &str =
    "Patch 0.9.4\n- voice: smoother jitter buffer\n- streams: 5 fps slides mode\n- chat: link previews for clips\n";

pub fn selftests() -> Vec<SelfTest> {
    vec![
        SelfTest {
            name: CHECK,
            about: "local stack: download #clips' patch-notes.txt and ultrawide.png through the panel (the 100 KiB/s cap measured; pause, resume), bytes as uploaded",
            run: |cx| Box::pin(parent(cx)),
        },
        SelfTest {
            name: PANEL_UI,
            about: "the Transfers panel on fixture rows (no network): each row's buttons, Clear, a click opening a finished file, the risky-file confirmation (Cancel, Open anyway), the row menu (Remove, Go to message), the Uploads tab's Pause / Resume / Cancel and a finished upload's Go to message",
            run: |cx| Box::pin(crate::selftests::fixture_parent(cx, PANEL_UI)),
        },
    ]
}

const PANEL_UI: &str = "transfers-panel-ui";

pub fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest { name: CHECK, about: "(in the app) the downloads of content-download", run: |cx| Box::pin(check(cx)) },
        SelfTest { name: PANEL_UI, about: "(in the app)", run: |cx| Box::pin(check_panel_ui(cx)) },
    ]
}

// ── The parent: one child app ─────────────────────────────────────────────────────────────

fn dev_dir() -> PathBuf {
    std::env::var_os("DECIBELL_DEV_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache/decibell-dev"))
}

/// (central, password) when the stack is up; an error for a non-loopback central.
fn stack() -> Result<Option<(String, String)>> {
    let path = dev_dir().join("run/accounts.json");
    let Ok(text) = std::fs::read_to_string(&path) else { return Ok(None) };
    let json: serde_json::Value = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let central = std::env::var("DECIBELL_CENTRAL").ok().or_else(|| json["central"].as_str().map(str::to_string)).context("no central address")?;
    let password = json["password"].as_str().context("accounts.json has no password")?.to_string();
    let host = central.rsplit_once(':').map_or(central.as_str(), |(h, _)| h);
    let loopback = host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    ensure!(loopback, "DECIBELL_CENTRAL={central} is not loopback: {CHECK} runs against the local stack only");
    let reachable = central
        .parse::<std::net::SocketAddr>()
        .ok()
        .is_some_and(|addr| std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok());
    Ok(reachable.then_some((central, password)))
}

async fn parent(cx: TestCx) -> Result<()> {
    let Some((central, password)) = stack()? else {
        cx.log("SKIP: the local stack is down (tools/dev/local-stack.sh up)");
        return Ok(());
    };
    let profile = std::env::temp_dir().join(format!("decibell-{CHECK}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&profile);
    std::fs::create_dir_all(&profile)?;
    let result = run_child(&cx, &central, &password, &profile).await;
    let _ = std::fs::remove_dir_all(&profile);
    result
}

async fn run_child(cx: &TestCx, central: &str, password: &str, profile: &Path) -> Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--check", CHECK, "--login", ACCOUNT])
        .env("DECIBELL_USER_DATA_DIR", profile)
        .env("DECIBELL_CENTRAL", central)
        .env("DECIBELL_DEV_PASSWORD", password)
        .env("DECIBELL_TEST_PROBES", "1")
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
    let status = status?;
    for line in out.iter().filter(|l| !l.starts_with("selftest:")) {
        cx.log(format_args!("│ {line}"));
    }
    if err.iter().any(|l| l.contains("--login refused")) && err.iter().any(|l| l.contains("dev-local")) {
        cx.log("SKIP: this binary has no --login (build with --features dev-local)");
        return Ok(());
    }
    if !status.success() {
        for line in err.iter().rev().take(12).rev() {
            cx.log(format_args!("│ stderr: {line}"));
        }
        bail!("{CHECK} failed in the app ({status}, after {:.1} s)", started.elapsed().as_secs_f64());
    }
    Ok(())
}

// ── The check, inside the signed-in app ─────────────────────────────────────────────────────

async fn wait_for(cx: &TestCx, limit: Duration, what: &str, ready: impl Fn(&mut App) -> bool) -> Result<Duration> {
    let started = Instant::now();
    loop {
        if cx.update(|_, cx| ready(cx))? {
            return Ok(started.elapsed());
        }
        ensure!(started.elapsed() < limit, "timed out after {} s waiting for {what}", limit.as_secs());
        cx.sleep(Duration::from_millis(50)).await;
    }
}

fn model(cx: &App) -> Model {
    Model::global(cx).clone()
}

const DAILY_GAMING: i32 = 1;

fn clips_attachment(name: &str, cx: &App) -> Option<(i64, Attachment)> {
    let model = model(cx);
    let server = ServerId::from_central(DAILY_GAMING);
    let slice = model.chat.channels.read(cx).get(server, "clips")?.clone();
    let slice = slice.read(cx);
    slice.rows().iter().find_map(|m| m.attachments.iter().find(|a| &*a.filename == name).map(|a| (m.id, a.clone())))
}

fn download_of(attachment_id: i64, cx: &App) -> Option<DownloadView> {
    model(cx).live.transfers.read(cx).downloads().iter().find(|d| d.attachment_id == attachment_id).cloned()
}

fn sha256(path: &Path) -> String {
    Command::new("sha256sum")
        .arg(path)
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.split_whitespace().next().map(str::to_string))
        .unwrap_or_else(|| "?".into())
}

/// The file the seed uploaded, as the community stored it.
fn stored(attachment: &Attachment) -> PathBuf {
    dev_dir().join(format!("run/communities/gaming/attachments/clips/{}_{}", attachment.id, attachment.filename))
}

async fn check(cx: TestCx) -> Result<()> {
    let server = ServerId::from_central(DAILY_GAMING);
    let took = wait_for(&cx, Duration::from_secs(30), "Daily Gaming connected and the downloads manager", move |cx| {
        let model = model(cx);
        model.connections.read(cx).is_connected(server) && model.live.transfers.read(cx).control().is_some()
    })
    .await?;
    cx.log(format_args!("signed in, Daily Gaming connected, downloads manager attached ({:.1} s)", took.as_secs_f64()));
    let profile = PathBuf::from(std::env::var_os("DECIBELL_USER_DATA_DIR").context("no profile")?);
    let folder = profile.join("test-downloads");
    std::fs::create_dir_all(&folder)?;
    cx.update(|_, cx| {
        actions::transfers::set_download_dir(folder.to_string_lossy().into_owned(), cx);
        // 100 KiB/s (the lowest cap): the picture takes seconds, long enough to pause.
        model(cx).settings.update(cx, |s, cx| s.change(|v| v.download_limit_bps = decibell_attachments::MIN_LIMIT_BPS, cx));
    })?;
    // #clips, as the channel list's click opens it.
    cx.update(|_, cx| {
        let model = model(cx);
        let channel: ChannelId = "clips".into();
        actions::servers::open_server(server, cx);
        model.nav.update(cx, |nav, cx| {
            nav.set_active_channel(Some(channel.clone()), cx);
            nav.set_active_view(ActiveView::Server, cx);
        });
        actions::chat::open_channel(server, channel, cx);
    })?;
    wait_for(&cx, Duration::from_secs(20), "#clips' seeded files", |cx| {
        clips_attachment("patch-notes.txt", cx).is_some() && clips_attachment("ultrawide.png", cx).is_some()
    })
    .await?;
    let (_, notes) = cx.update(|_, cx| clips_attachment("patch-notes.txt", cx))?.context("patch-notes.txt")?;
    let (_, picture) = cx.update(|_, cx| clips_attachment("ultrawide.png", cx))?.context("ultrawide.png")?;
    cx.log(format_args!("found patch-notes.txt (#{}, {} B) and ultrawide.png (#{}, {} B)", notes.id, notes.size_bytes, picture.id, picture.size_bytes));

    // The panel, by its shortcut.
    ensure!(cx.keystroke("ctrl-j")?, "Ctrl+J did nothing");
    wait_for(&cx, Duration::from_secs(5), "the panel", |cx| model(cx).live.transfers.read(cx).panel_open).await?;
    cx.update(|_, cx| model(cx).live.transfers.update(cx, |t, cx| t.set_tab(TransfersTab::Downloads, cx)))?;

    // 1. The document, through the download button's path.
    let started = cx.update(|_, cx| crate::downloads::start(server, &notes, false, cx))?;
    ensure!(started.await, "the document's download didn't start");
    let notes_id = notes.id;
    wait_for(&cx, Duration::from_secs(20), "patch-notes.txt done", move |cx| download_of(notes_id, cx).is_some_and(|d| d.state == DownloadState::Done))
        .await?;
    let d = cx.update(|_, cx| download_of(notes_id, cx))?.context("the row")?;
    let path = cx.update(|_, cx| super::manager(cx).context("manager")?.open_path(&d.id).map_err(anyhow::Error::from))??;
    let got = std::fs::read(&path)?;
    ensure!(got == PATCH_NOTES.as_bytes(), "patch-notes.txt differs from what the seed uploaded ({} B)", got.len());
    let reference = stored(&notes);
    if reference.exists() {
        ensure!(std::fs::read(&reference)? == got, "patch-notes.txt differs from the community's stored file");
    }
    cx.log(format_args!("patch-notes.txt: {} → {}, sha256 {} = stored {}", d.status_line(), path.display(), sha256(&path), sha256(&reference)));

    // 2. The picture: pause it from its row, resume it, let it finish.
    let started = cx.update(|_, cx| crate::downloads::start(server, &picture, false, cx))?;
    ensure!(started.await, "the picture's download didn't start");
    let picture_id = picture.id;
    wait_for(&cx, Duration::from_secs(10), "ultrawide.png under way", move |cx| {
        download_of(picture_id, cx).is_some_and(|d| d.state == DownloadState::Active && d.received_bytes > 0)
    })
    .await?;
    // The cap, seen: the bytes over 1.5 s of the download, against Settings' limit.
    let sample = |cx: &mut App| download_of(picture_id, cx).map(|d| (Instant::now(), d.received_bytes));
    let (t0, b0) = cx.update(|_, cx| sample(cx))?.context("the row")?;
    cx.sleep(Duration::from_millis(1500)).await;
    let (t1, b1) = cx.update(|_, cx| sample(cx))?.context("the row")?;
    let rate = (b1 - b0) as f64 / t1.duration_since(t0).as_secs_f64();
    let cap = decibell_attachments::MIN_LIMIT_BPS as f64;
    cx.log(format_args!("under the {:.0} KiB/s cap: {:.1} KiB/s over {:.2} s", cap / 1024., rate / 1024., t1.duration_since(t0).as_secs_f64()));
    ensure!(rate <= cap * 1.25 && rate >= cap * 0.5, "the capped download ran at {:.1} KiB/s against a {:.0} KiB/s cap", rate / 1024., cap / 1024.);
    let row = cx.update(|_, cx| download_of(picture_id, cx))?.context("the row")?;
    click_probe(&cx, &format!("transfer-{}-Pause", row.id)).await?;
    wait_for(&cx, Duration::from_secs(5), "paused", move |cx| download_of(picture_id, cx).is_some_and(|d| d.state == DownloadState::Paused)).await?;
    let paused_at = cx.update(|_, cx| download_of(picture_id, cx))?.context("the row")?.received_bytes;
    cx.sleep(Duration::from_millis(600)).await;
    let still = cx.update(|_, cx| download_of(picture_id, cx))?.context("the row")?;
    ensure!(still.state == DownloadState::Paused && still.received_bytes == paused_at, "a paused download moved ({paused_at} → {})", still.received_bytes);
    ensure!(paused_at < picture.size_bytes as u64, "it finished before it could be paused");
    cx.log(format_args!("paused at {paused_at} of {} B: {}", picture.size_bytes, still.status_line()));
    click_probe(&cx, &format!("transfer-{}-Resume", row.id)).await?;
    wait_for(&cx, Duration::from_secs(30), "ultrawide.png done", move |cx| download_of(picture_id, cx).is_some_and(|d| d.state == DownloadState::Done))
        .await?;
    let done = cx.update(|_, cx| download_of(picture_id, cx))?.context("the row")?;
    let picture_path = cx.update(|_, cx| super::manager(cx).context("manager")?.open_path(&done.id).map_err(anyhow::Error::from))??;
    let reference = stored(&picture);
    ensure!(reference.exists(), "the community's stored file isn't at {}", reference.display());
    ensure!(std::fs::read(&picture_path)? == std::fs::read(&reference)?, "ultrawide.png differs from the uploaded file");
    cx.log(format_args!("ultrawide.png resumed and finished: sha256 {} = stored {}", sha256(&picture_path), sha256(&reference)));

    // 3. "Show in folder" reveals a file that exists.
    let reveal = cx.update(|_, cx| super::manager(cx).and_then(|m| m.reveal_path(&done.id)))?;
    match reveal {
        Some(RevealTarget::Item(item)) => ensure!(item.exists(), "Show in folder names {}, which doesn't exist", item.display()),
        other => bail!("Show in folder would reveal {other:?}"),
    }
    cx.log(format_args!("Show in folder: {}", picture_path.display()));

    // 3b. The download button beside a message's media (the gallery's "Download all"), clicked:
    // every picture of the message, as the community stores them.
    cx.update(|_, cx| {
        model(cx).live.transfers.update(cx, |t, cx| t.close_panel(cx));
        model(cx).settings.update(cx, |s, cx| s.change(|v| v.download_limit_bps = 0, cx));
    })?;
    let gallery = cx.update(|_, cx| {
        let slice = model(cx).chat.channels.read(cx).get(server, "clips").cloned()?;
        let slice = slice.read(cx);
        slice.rows().iter().rev().find(|m| m.attachments.iter().filter(|a| a.kind == decibell_attachments::AttachmentKind::Image).count() >= 2).cloned()
    })?;
    let gallery = gallery.context("no gallery in #clips")?;
    let list = cx.update(|_, cx| decibell_chat::shown_list(cx))?.context("the list")?;
    let gid = gallery.id;
    cx.update(|_, cx| list.update(cx, |l, cx| l.jump_to_message(gid, cx)))?;
    wait_for(&cx, Duration::from_secs(10), "the gallery on screen", move |cx| decibell_chat::shown_list(cx).is_some_and(|l| l.read(cx).visible_ids().contains(&gid))).await?;
    cx.sleep(Duration::from_millis(600)).await;
    let body = cx.update(|_, cx| list.read(cx).body_point(gid, 0.5).or_else(|| list.read(cx).row_screen_y(gid).map(|y| gpui::point(list.read(cx).bounds().center().x, list.read(cx).bounds().top() + gpui::px(y + 30.)))))?.context("the gallery's row")?;
    cx.mouse_move(body)?;
    cx.sleep(Duration::from_millis(150)).await;
    let mut pictures: Vec<Attachment> = gallery.attachments.iter().filter(|a| a.kind == decibell_attachments::AttachmentKind::Image).cloned().collect();
    pictures.sort_by_key(|a| a.position);
    let first = pictures.first().map(|a| a.id).context("no picture")?;
    click_probe(&cx, &format!("download-{first}")).await?;
    let want: Vec<i64> = pictures.iter().map(|a| a.id).collect();
    let w = want.clone();
    wait_for(&cx, Duration::from_secs(30), "the gallery's downloads", move |cx| w.iter().all(|id| download_of(*id, cx).is_some_and(|d| d.state == DownloadState::Done))).await?;
    let mut gallery_rows = Vec::new();
    for a in &pictures {
        let row = cx.update(|_, cx| download_of(a.id, cx))?.context("a gallery row")?;
        let saved = cx.update(|_, cx| super::manager(cx).context("manager")?.open_path(&row.id).map_err(anyhow::Error::from))??;
        ensure!(std::fs::read(&saved)? == std::fs::read(stored(a))?, "{} differs from the stored file", a.filename);
        std::fs::remove_file(&saved)?;
        gallery_rows.push(row.id.clone());
    }
    cx.log(format_args!("the download button beside the gallery's pictures: {} files, each as stored", want.len()));
    cx.update(|_, cx| {
        if let Some(control) = model(cx).live.transfers.read(cx).control() {
            control.remove(&gallery_rows);
        }
    })?;

    // 4. Leave nothing: the files, the rows, the panel.
    std::fs::remove_file(&path)?;
    std::fs::remove_file(&picture_path)?;
    let ids = vec![d.id.clone(), done.id.clone()];
    cx.update(|_, cx| {
        if let Some(control) = model(cx).live.transfers.read(cx).control() {
            control.remove(&ids);
        }
        model(cx).live.transfers.update(cx, |t, cx| t.close_panel(cx));
    })?;
    wait_for(&cx, Duration::from_secs(5), "the rows gone", move |cx| download_of(notes_id, cx).is_none() && download_of(picture_id, cx).is_none()).await?;
    let _ = std::fs::remove_dir(&folder);
    cx.log("files deleted, rows removed");

    // At rest with the panel shut: what the window draws (the button runs no timer or
    // animation then; anything counted here is someone else's).
    let _ = cx.settle().await;
    let before = cx.frames()?;
    cx.sleep(Duration::from_secs(3)).await;
    let after = cx.frames()?;
    cx.log(format_args!(
        "at rest, panel shut, 3 s: {} frames drawn, {} presented",
        after.drawn - before.drawn,
        after.presented - before.presented
    ));
    Ok(())
}

async fn click_probe(cx: &TestCx, key: &str) -> Result<()> {
    let key_owned = key.to_string();
    wait_for(cx, Duration::from_secs(5), &format!("{key} on screen"), move |_| decibell_shell::probes::bounds(&key_owned).is_some()).await?;
    let bounds = decibell_shell::probes::bounds(key).context("probe vanished")?;
    cx.click(bounds.center())?;
    Ok(())
}

trait StatusLine {
    fn status_line(&self) -> String;
}

impl StatusLine for DownloadView {
    fn status_line(&self) -> String {
        super::format::download_status(self, 0)
    }
}

// ── `transfers-panel-ui`: the panel's buttons, menu and confirmation on fixture rows ────────

/// What the panel asked the download manager and the upload queue for; the rows it lists.
#[derive(Clone, Default)]
struct Calls(std::rc::Rc<std::cell::RefCell<Vec<String>>>, std::rc::Rc<std::cell::RefCell<Vec<DownloadView>>>);

impl Calls {
    fn push(&self, call: String) {
        self.0.borrow_mut().push(call);
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.borrow_mut())
    }
}

impl decibell_model::live::transfers::DownloadControl for Calls {
    /// The store lists from its manager again as it pleases: the fixture's rows.
    fn list(&self) -> Vec<DownloadView> {
        self.1.borrow().clone()
    }
    fn start(&self, _: decibell_model::live::transfers::StartArgs) -> futures::future::LocalBoxFuture<'static, Result<String, gpui::SharedString>> {
        Box::pin(async { Err("fixture".into()) })
    }
    fn pause(&self, id: &str) {
        self.push(format!("pause {id}"));
    }
    fn resume(&self, id: &str) {
        self.push(format!("resume {id}"));
    }
    fn cancel(&self, id: &str) {
        self.push(format!("cancel {id}"));
    }
    fn remove(&self, ids: &[String]) {
        self.push(format!("remove {}", ids.join(",")));
    }
    fn clear_finished(&self) {
        self.push("clear".into());
    }
    fn configure(&self, _: Option<PathBuf>, _: bool) {}
    fn ask_each_time(&self) -> bool {
        false
    }
}

impl decibell_model::live::transfers::UploadControl for Calls {
    fn set_paused(&self, pending_id: &str, paused: bool, _: &mut App) {
        self.push(format!("{} upload {pending_id}", if paused { "pause" } else { "resume" }));
    }
    fn cancel(&self, pending_id: &str, _: &mut App) {
        self.push(format!("cancel upload {pending_id}"));
    }
}

/// The panel opened again on Downloads, past its entrance.
async fn reopen(cx: &TestCx) -> Result<()> {
    use decibell_model::live::transfers::TransfersTab;
    cx.update(|_, cx| model(cx).live.transfers.update(cx, |t, cx| t.open_panel(Some(TransfersTab::Downloads), cx)))?;
    wait_for(cx, Duration::from_secs(3), "the panel again", |cx| model(cx).live.transfers.read(cx).panel_open).await?;
    cx.sleep(Duration::from_millis(350)).await;
    cx.settle().await?;
    Ok(())
}

async fn press(cx: &TestCx, key: &str, button: gpui::MouseButton) -> Result<()> {
    let key_owned = key.to_string();
    wait_for(cx, Duration::from_secs(5), &format!("{key} on screen"), move |_| decibell_shell::probes::bounds(&key_owned).is_some()).await?;
    // A row of the panel's list past its visible height: scrolled into view first, as a person
    // scrolls to it (a press outside the panel closes it).
    if key.starts_with("transfer-") {
        for _ in 0..20 {
            let (row, panel) = (decibell_shell::probes::bounds(key), decibell_shell::probes::bounds("transfers-panel"));
            let (Some(row), Some(panel)) = (row, panel) else { break };
            let (top, bottom) = (panel.top() + gpui::px(56.), panel.bottom() - gpui::px(44.));
            if row.top() >= top && row.bottom() <= bottom {
                break;
            }
            let dy = if row.bottom() > bottom { gpui::px(-60.) } else { gpui::px(60.) };
            let at = panel.center();
            cx.update(move |window, cx| {
                window.dispatch_event(
                    gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                        position: at,
                        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), dy)),
                        modifiers: gpui::Modifiers::default(),
                        touch_phase: gpui::TouchPhase::Moved,
                        source: Default::default(),
                    }),
                    cx,
                )
            })?;
            cx.sleep(Duration::from_millis(150)).await;
            cx.settle().await?;
        }
    }
    let at = decibell_shell::probes::bounds(key).context("probe vanished")?.center();
    cx.mouse_move(at)?;
    cx.sleep(Duration::from_millis(60)).await;
    if button == gpui::MouseButton::Left {
        cx.click(at)?;
    } else {
        cx.update(|window, cx| {
            let modifiers = gpui::Modifiers::default();
            window.dispatch_event(gpui::PlatformInput::MouseDown(gpui::MouseDownEvent { button, position: at, modifiers, click_count: 1, first_mouse: false }), cx);
            window.dispatch_event(gpui::PlatformInput::MouseUp(gpui::MouseUpEvent { button, position: at, modifiers, click_count: 1 }), cx);
        })?;
    }
    cx.sleep(Duration::from_millis(80)).await;
    Ok(())
}

/// The calls one press made: exactly `want`.
async fn expect(cx: &TestCx, calls: &Calls, key: &str, want: &[&str]) -> Result<()> {
    press(cx, key, gpui::MouseButton::Left).await?;
    let got = calls.take();
    if got != want {
        let state = cx.update(|window, cx| {
            let t = model(cx).live.transfers.read(cx);
            format!("panel open {}, tab {:?}, control {}, {key} at {:?}, the panel at {:?}, window {:?}", t.panel_open, t.tab, t.control().is_some(), decibell_shell::probes::bounds(key), decibell_shell::probes::bounds("transfers-panel"), window.viewport_size())
        })?;
        anyhow::bail!("{key}: {got:?}, not {want:?} ({state})");
    }
    Ok(())
}

pub(crate) async fn check_panel_ui(cx: TestCx) -> Result<()> {
    use decibell_model::live::transfers::{AttachmentKind, DownloadState, TransfersTab};
    let calls = Calls::default();
    let sink = super::DesktopSink::default();
    // The app attaches its own downloads manager as it starts: after that, never over this test's.
    let started = wait_for(&cx, Duration::from_secs(15), "the app's downloads manager", |cx| super::manager(cx).is_some()).await;
    if started.is_err() {
        cx.log("the app attached no downloads manager of its own (no profile directory?)");
    }
    cx.update(|window, cx| {
        let model = super::screens::seed(TransfersTab::Downloads, cx);
        cx.set_global(sink.clone());
        // The fixture's rows, and a finished program (a risky file) on top.
        let mut rows = super::screens::downloads();
        let mut risky = rows.iter().find(|d| d.id == "d5").cloned().context("the fixture's done row")?;
        risky.id = "d9".into();
        risky.filename = "tool-setup.exe".into();
        risky.kind = AttachmentKind::Document;
        risky.started_at += 60_000;
        rows.push(risky);
        *calls.1.borrow_mut() = rows;
        model.live.transfers.update(cx, |t, cx| {
            drop(t.attach_downloads(std::rc::Rc::new(calls.clone()), cx));
            t.set_upload_control(std::rc::Rc::new(calls.clone()));
            t.open_panel(Some(TransfersTab::Downloads), cx);
            anyhow::Ok(())
        })?;
        window.refresh();
        anyhow::Ok(())
    })??;
    let opened = |sink: &super::DesktopSink| std::mem::take(&mut *sink.0.borrow_mut());
    wait_for(&cx, Duration::from_secs(5), "the panel", |_| decibell_shell::probes::bounds("transfers-panel").is_some()).await?;
    // Past its entrance (`dropIn`), at rest, before anything is pressed.
    cx.sleep(Duration::from_millis(300)).await;
    cx.settle().await?;
    // This test's control is the one the panel reaches, and the rows are the fixture's.
    let (answers, rows) = cx.update(|_, cx| {
        let t = model(cx).live.transfers.read(cx);
        if let Some(control) = t.control() {
            control.pause("probe");
        }
        (calls.take(), t.downloads().len())
    })?;
    ensure!(answers == ["pause probe"] && rows == 8, "the panel's control isn't the test's ({answers:?}) or the rows aren't the fixture's ({rows})");

    // Each row's buttons: what the manager is asked for.
    expect(&cx, &calls, "transfer-d1-Pause", &["pause d1"]).await?;
    expect(&cx, &calls, "transfer-d1-Cancel", &["cancel d1"]).await?;
    expect(&cx, &calls, "transfer-d2-Resume", &["resume d2"]).await?;
    expect(&cx, &calls, "transfer-d3-Retry", &["resume d3"]).await?;
    expect(&cx, &calls, "transfer-d4-Retry", &["resume d4"]).await?;
    expect(&cx, &calls, "transfer-d4-Remove from list", &["remove d4"]).await?;
    // The file deleted since it finished: "Deleted", struck, and "Download again".
    let deleted = cx.update(|_, cx| model(cx).live.transfers.read(cx).downloads().iter().find(|d| d.id == "d7").cloned())?.context("the deleted row")?;
    ensure!(deleted.state == DownloadState::Done && deleted.missing, "the fixture's d7 isn't a deleted file");
    let status = super::format::download_status(&deleted, super::screens::NOW_MS);
    ensure!(status.contains("Deleted"), "the deleted file's row reads {status:?}");
    expect(&cx, &calls, "transfer-d7-Download again", &["resume d7"]).await?;
    expect(&cx, &calls, "transfer-d5-Show in folder", &[]).await?;
    ensure!(opened(&sink) == [("reveal", "d5".to_string())], "Show in folder didn't reveal d5");
    expect(&cx, &calls, "transfers-clear", &["clear"]).await?;
    cx.log(format_args!("rows: Pause, Cancel, Resume, Retry, Remove, \"Download again\" on the deleted file ({status:?}), Show in folder, Clear"));

    // A finished file opens with a click; a program asks first (Cancel: nothing; Open anyway: opened).
    press(&cx, "transfer-row-d5", gpui::MouseButton::Left).await?;
    ensure!(opened(&sink) == [("open", "d5".to_string())], "a click on a finished file didn't open it");
    press(&cx, "transfer-row-d9", gpui::MouseButton::Left).await?;
    ensure!(opened(&sink).is_empty(), "tool-setup.exe opened without asking");
    cx.sleep(Duration::from_millis(350)).await;
    press(&cx, "transfers-risky-cancel", gpui::MouseButton::Left).await?;
    ensure!(opened(&sink).is_empty(), "Cancel opened the program");
    // The confirmation is the title-bar button's, outside the panel: a press on it closes the
    // panel as any press outside does (`TransfersPanel`'s document listener), and it stays up.
    ensure!(!cx.update(|_, cx| model(cx).live.transfers.read(cx).panel_open)?, "a press on the confirmation left the panel open");
    reopen(&cx).await?;
    press(&cx, "transfer-row-d9", gpui::MouseButton::Left).await?;
    cx.sleep(Duration::from_millis(350)).await;
    press(&cx, "transfers-risky-confirm", gpui::MouseButton::Left).await?;
    ensure!(opened(&sink) == [("open", "d9".to_string())], "Open anyway didn't open tool-setup.exe");
    cx.log("a finished file opens on a click; tool-setup.exe asks \"Open this file?\": Cancel opens nothing, Open anyway opens it (a press on the confirmation closes the panel, as in Electron)");
    reopen(&cx).await?;

    // The row menu (a right press): Show in folder, Go to message, Remove from list.
    cx.sleep(Duration::from_millis(300)).await;
    press(&cx, "transfer-row-d6", gpui::MouseButton::Right).await?;
    for item in ["Open", "Show in folder", "Go to message", "Remove from list"] {
        let key = format!("menu-item:{item}");
        wait_for(&cx, Duration::from_secs(2), &format!("the menu's {item}"), move |_| decibell_shell::probes::bounds(&key).is_some()).await?;
    }
    expect(&cx, &calls, "menu-item:Remove from list", &["remove d6"]).await?;
    press(&cx, "transfer-row-d7", gpui::MouseButton::Right).await?;
    press(&cx, "menu-item:Go to message", gpui::MouseButton::Left).await?;
    let jumped = wait_for(&cx, Duration::from_secs(3), "the jump to the deleted file's message", |cx| {
        let m = model(cx);
        let asked = m.chat.channels.read(cx).jump_request().is_some_and(|j| j.message_id == 9_120 && &*j.channel == "general");
        asked || decibell_chat::shown_list(cx).is_some_and(|l| l.read(cx).highlighted() == Some(9_120))
    })
    .await;
    jumped?;
    cx.log("the row menu: Open, Show in folder, Go to message, Remove from list; Remove and Go to message do what they say");

    // Uploads: Pause / Resume / Cancel reach the queue; a finished upload goes to its message.
    cx.update(|_, cx| model(cx).live.transfers.update(cx, |t, cx| t.open_panel(Some(TransfersTab::Uploads), cx)))?;
    cx.sleep(Duration::from_millis(200)).await;
    expect(&cx, &calls, "transfer-u1-Pause", &["pause upload u1"]).await?;
    expect(&cx, &calls, "transfer-u2-Resume", &["resume upload u2"]).await?;
    expect(&cx, &calls, "transfer-u1-Cancel", &["cancel upload u1"]).await?;
    // The finished upload's message arrives in #general (as the upload's own message does) and
    // its row goes there.
    let general: ChannelId = "general".into();
    let (message_id, attachment_id) = (9_400_001i64, 9_400_101i64);
    cx.update(|_, cx| {
        use decibell_core::events::{AttachmentPayload, CoreEvent, MessageReceivedPayload};
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        let event = CoreEvent::MessageReceived(MessageReceivedPayload {
            context: "general".into(),
            server_id: ServerId::from_central(DAILY_GAMING).wire(),
            sender: "carol".into(),
            sender_uid: 3,
            recipient: String::new(),
            recipient_uid: 0,
            content: "the upload's message".into(),
            timestamp: now.to_string(),
            id: message_id,
            attachments: vec![AttachmentPayload {
                id: attachment_id,
                message_id,
                kind: "document".into(),
                filename: "patch-notes-v2.txt".into(),
                mime: "text/plain".into(),
                size_bytes: 2_048,
                url: String::new(),
                position: 0,
                created_at: now,
                purged_at: 0,
                width: 0,
                height: 0,
                thumbnail_size_bytes: 0,
                thumbnail_sizes_mask: 0,
                duration_ms: 0,
                placeholder: String::new(),
                encrypted: false,
            }],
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
            suppress_embeds: false,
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
    })?;
    cx.update(|_, cx| {
        let names = |_: ServerId, channel: &ChannelId| (gpui::SharedString::new_static("Daily Gaming"), channel.clone());
        let list: Vec<_> = super::screens::uploads()
            .into_iter()
            .map(|mut p| {
                if p.pending_id == "u3" {
                    p.attachment_id = Some(attachment_id);
                    p.channel = general.clone();
                }
                p
            })
            .collect();
        model(cx).live.transfers.update(cx, |t, cx| t.sync_uploads(&list, names, cx));
    })?;
    cx.sleep(Duration::from_millis(150)).await;
    press(&cx, "transfer-row-u3", gpui::MouseButton::Left).await?;
    wait_for(&cx, Duration::from_secs(3), "the finished upload's message", move |cx| {
        let asked = model(cx).chat.channels.read(cx).jump_request().is_some_and(|j| j.message_id == message_id);
        asked || decibell_chat::shown_list(cx).is_some_and(|l| l.read(cx).highlighted() == Some(message_id))
    })
    .await?;
    cx.log(format_args!("uploads: Pause, Resume and Cancel reach the queue; the finished one's row went to message {message_id}"));
    cx.update(|_, cx| model(cx).live.transfers.update(cx, |t, cx| t.close_panel(cx)))?;
    Ok(())
}
