//! `avatar-file-chooser`: Settings → Account's "Add a picture" / "Change picture" end to end
//! through the file chooser, as the desktop's dialog answers it.
//!
//! The app runs on a **private** session bus where a fake `org.freedesktop.portal.FileChooser`
//! (`fake_file_chooser_portal.py`) answers `OpenFile` from a list: a cancel, then two generated
//! pictures. The test checks what the app asked for (the title, the "Images" filter with its MIME
//! types and globs as the current one, "All files"; patch 0041) and what it did with each answer:
//! nothing for the cancel; the picture editor on the file, Save, a new avatar version. The
//! picture is removed at the end. A throwaway account; nothing reaches the desktop's portal.

use super::*;

const PORTAL_SCRIPT: &str = include_str!("fake_file_chooser_portal.py");

/// A private session bus (no service files: nothing can be activated), killed by its pid.
struct PrivateBus {
    pid: u32,
    address: String,
}

impl PrivateBus {
    fn start(dir: &Path) -> Result<PrivateBus> {
        let config = dir.join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig><type>session</type><listen>unix:path={}</listen>
<policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/></policy></busconfig>"#,
                dir.join("bus").display()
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
        Ok(PrivateBus { pid, address })
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        // Our own daemon, by its pid.
        let _ = Command::new("kill").arg(self.pid.to_string()).status();
    }
}

fn picture(path: &Path, (w, h): (u32, u32), tint: u8) -> Result<()> {
    let mut image = image::RgbImage::new(w, h);
    for (x, y, p) in image.enumerate_pixels_mut() {
        *p = image::Rgb([(x * 255 / w) as u8, (y * 255 / h) as u8, tint]);
    }
    image.save(path).with_context(|| format!("writing {}", path.display()))
}

pub(super) async fn parent(cx: TestCx) -> Result<()> {
    let Some(stack) = stack()? else {
        cx.log("SKIP: the local stack is down (tools/dev/local-stack.sh up)");
        return Ok(());
    };
    let python = Command::new("python3").args(["-I", "-c", "import dbus, dbus.service, gi.repository.GLib"]).status();
    if !python.is_ok_and(|s| s.success()) || Command::new("dbus-daemon").arg("--version").output().is_err() {
        cx.log("SKIP: the fake portal needs python3 with dbus-python and PyGObject, and dbus-daemon");
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let dir = TempDir::new("avatar-file-chooser")?;
    let bus = PrivateBus::start(&dir.0)?;
    let (first, second) = (dir.0.join("chosen-landscape.png"), dir.0.join("chosen-square.png"));
    picture(&first, (320, 240), 160)?;
    picture(&second, (200, 200), 40)?;
    let answers = dir.0.join("answers");
    std::fs::write(&answers, format!("cancel\n{}\n{}\n", first.display(), second.display()))?;
    let script = dir.0.join("fake_file_chooser_portal.py");
    std::fs::write(&script, PORTAL_SCRIPT)?;
    let log = dir.0.join("portal.log");
    let mut portal = Command::new("python3")
        .arg("-I")
        .arg(&script)
        .args(["--bus", &bus.address, "--answers"])
        .arg(&answers)
        .stdout(std::fs::File::create(&log)?)
        .stderr(std::fs::File::create(dir.0.join("portal.stderr"))?)
        .spawn()
        .context("starting the fake portal")?;
    let started = Instant::now();
    while !std::fs::read_to_string(&log).unwrap_or_default().contains("PORTAL ready") {
        if started.elapsed() > Duration::from_secs(10) {
            let _ = portal.kill();
            bail!("the fake portal never got ready: {}", std::fs::read_to_string(dir.0.join("portal.stderr")).unwrap_or_default());
        }
        cx.sleep(Duration::from_millis(50)).await;
    }

    let profile = TempDir::new("avatar-file-chooser-app")?;
    let account = format!("f{}", random_hex(10));
    let password = format!("pw-{}", random_hex(12));
    cx.log(format_args!("throwaway account {account}; a private bus with the fake FileChooser portal"));
    let mut command = Command::new(&exe);
    command
        .arg("--check")
        .arg("avatar-file-chooser")
        .env("DECIBELL_USER_DATA_DIR", &profile.0)
        .env("DECIBELL_CENTRAL", &stack.central)
        .env("DECIBELL_DEV_PASSWORD", &stack.password)
        .env("DECIBELL_TEST_PROBES", "1")
        .env("DECIBELL_TEST_ACCOUNT", &account)
        .env("DECIBELL_TEST_PASSWORD", &password)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env_remove("DECIBELL_PERF");
    let mut app = Child::spawn("avatar-file-chooser", command)?;
    let started = Instant::now();
    let status = loop {
        if let Some(status) = app.ended()? {
            break status;
        }
        if started.elapsed() > Duration::from_secs(150) {
            app.relay(&cx, true);
            let _ = portal.kill();
            bail!("still running after 150 s");
        }
        cx.sleep(Duration::from_millis(100)).await;
    };
    let _ = portal.kill();
    let _ = portal.wait();
    app.relay(&cx, !status.success());
    let calls: Vec<String> = std::fs::read_to_string(&log)?.lines().filter(|l| l.starts_with("PORTAL open-file")).map(str::to_string).collect();
    for call in &calls {
        cx.log(format_args!("the portal was asked: {}", call.trim_start_matches("PORTAL open-file ")));
    }
    ensure!(status.success(), "the check failed in the app ({status})");
    ensure!(calls.len() == 3, "{} OpenFile calls, expected 3 (cancel, add, change)", calls.len());
    for call in &calls {
        ensure!(call.contains("title=Open File") && call.contains("multiple=False") && call.contains("directory=False"), "a single file asked for: {call}");
        ensure!(call.contains("current=Images"), "the current filter isn't Images: {call}");
        for want in ["Images=[mime image/png", "mime image/jpeg", "mime image/webp", "glob *.png", "glob *.jpg", "All files=[glob *]"] {
            ensure!(call.contains(want), "the filters lack {want:?}: {call}");
        }
    }
    Ok(())
}

pub(super) async fn check(cx: TestCx) -> Result<()> {
    use decibell_model::stores::overlays::modal;
    ensure!(
        cfg!(any(debug_assertions, feature = "dev-local")),
        "this build ignores DECIBELL_CENTRAL (a release build without dev-local): refusing to talk to any server"
    );
    let central = env("DECIBELL_CENTRAL")?;
    ensure!(loopback(&central), "DECIBELL_CENTRAL={central} is not loopback: refusing");
    let (name, password) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PASSWORD")?);
    let model = cx.update(|_, cx| Model::global(cx).clone())?;
    wait_for(&cx, Duration::from_secs(20), "the core to boot", |cx| Model::global(cx).auth.read(cx).booted).await?;
    {
        let (n, e, p) = (name.clone(), format!("{name}@example.test"), password.clone());
        cx.update(move |_, cx| actions::auth::register(n, e, p, cx))?;
    }
    wait_for(&cx, Duration::from_secs(20), "the registration's answer", |cx| Model::global(cx).auth.read(cx).register_result.is_some()).await?;
    let result = cx.update(|_, cx| Model::global(cx).auth.read(cx).register_result.clone())?.context("no answer")?;
    ensure!(result.success, "registering {name} was refused: {}", result.message);
    {
        let (n, p) = (name.clone(), password.clone());
        cx.update(move |_, cx| actions::auth::sign_in(n, p, cx))?;
    }
    wait_for(&cx, Duration::from_secs(30), "the sign-in", |cx| Model::global(cx).auth.read(cx).is_authenticated).await?;
    cx.log(format_args!("registered and signed in as {name}"));
    let result = async {
        cx.update(|_, cx| {
            model.nav.update(cx, |nav, cx| nav.set_settings_tab("account", cx));
            model.overlays.update(cx, |o, cx| o.open_modal(modal::SETTINGS, cx));
        })?;
        wait_for(&cx, Duration::from_secs(10), "Settings → Account", |_| probes::bounds("account-change-picture").is_some()).await?;
        cx.settle().await.ok();

        // 1. "Add a picture", and the dialog is dismissed: nothing opens, nothing changes.
        click_picture_button(&cx).await?;
        cx.sleep(Duration::from_millis(1500)).await;
        ensure!(shown_editor().is_none(), "the editor opened on a cancelled dialog");
        ensure!(cx.update(|_, cx| own_version(cx))?.is_empty(), "a picture without a choice");
        cx.log("Add a picture, the dialog cancelled: nothing opened");

        // 2. "Add a picture", a 320 × 240 PNG chosen: the editor on it, Save.
        let v1 = choose_and_save(&cx, (320., 240.)).await?;
        cx.log(format_args!("Add a picture, the PNG chosen: the editor showed it 320 × 240, Save made version {v1}"));
        // 3. "Change picture", a 200 × 200 PNG: a new version.
        let v2 = choose_and_save(&cx, (200., 200.)).await?;
        ensure!(v2 != v1, "the second picture has the first one's version");
        cx.log(format_args!("Change picture, the second PNG chosen: version {v2}"));

        // Leave the account without a picture.
        cx.settle().await.ok();
        let remove = probes::bounds("account-remove-picture").context("no Remove button with a picture set")?;
        cx.click(remove.center())?;
        wait_for(&cx, Duration::from_secs(15), "the picture removed", |cx| own_version(cx).is_empty()).await?;
        cx.update(|_, cx| model.overlays.update(cx, |o, cx| o.close_modal(cx)))?;
        anyhow::Ok(())
    }
    .await;
    let _ = cx.update(|_, cx| actions::auth::log_out(cx));
    let _ = wait_for(&cx, Duration::from_secs(15), "the sign-out", |cx| !Model::global(cx).auth.read(cx).is_authenticated).await;
    result
}

async fn click_picture_button(cx: &TestCx) -> Result<()> {
    cx.settle().await.ok();
    let button = probes::bounds("account-change-picture").context("the picture button")?;
    cx.click(button.center())
}

/// The picture button, the portal's next file, the editor on it (its size as shown), Save, and our
/// avatar's new version.
async fn choose_and_save(cx: &TestCx, nat: (f32, f32)) -> Result<SharedString> {
    let before = cx.update(|_, cx| own_version(cx))?;
    click_picture_button(cx).await?;
    wait_for(cx, Duration::from_secs(15), "the editor on the chosen file", |cx| {
        shown_editor().is_some_and(|e| e.read(cx).picture().is_some() || e.read(cx).error().is_some())
    })
    .await?;
    let editor = shown_editor().context("the editor")?;
    if let Some(error) = cx.update(|_, cx| editor.read(cx).error().cloned())? {
        bail!("the editor refused the chosen file: {error}");
    }
    let shown = cx.update(|_, cx| editor.read(cx).picture().map(|p| (p.nat.w, p.nat.h)))?.context("no picture")?;
    ensure!(shown == nat, "the editor shows {} × {}, the chosen file is {} × {}", shown.0, shown.1, nat.0, nat.1);
    cx.settle().await.ok();
    let save = probes::bounds("picture-save").context("the editor's Save")?;
    cx.click(save.center())?;
    wait_for(cx, Duration::from_secs(20), "the save (the editor closes)", |_| shown_editor().is_none()).await?;
    wait_for(cx, Duration::from_secs(10), "our avatar's new version", move |cx| {
        let now = own_version(cx);
        !now.is_empty() && now != before
    })
    .await?;
    cx.update(|_, cx| own_version(cx))
}
