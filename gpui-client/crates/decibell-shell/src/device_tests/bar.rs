//! Audit 2's shell self-tests (the conventions of `device_tests.rs`: throwaway accounts, the
//! test's own communities, this app in a child):
//!
//! - `shell-bar-overflow` (A-15, A-19): six communities of the test's own in an 800 × 600 window:
//!   Home and Browse stay inside the window, the tiles between them scroll (the wheel brings the
//!   last one in, a click opens it and it stays in view), a switch made elsewhere brings the
//!   active tile back into view; the keyboard: Tab and the arrows move along the bar (the ring
//!   only after keyboard input, none after a click), Enter opens; a new unread-DM tile is brought
//!   into view; the DM list's rows take Tab / ↑ / ↓ / Enter. No frame drawn at rest after a scroll.
//! - `accounts-rejoin-refused` (A-14): a throwaway account joins a community of the test's own by
//!   its owner's invite and signs out; banned there while away, the community's notice to central
//!   lost (the ban written into the stopped community's database the way the community writes it:
//!   the stack can't lose that notice by itself, the community sends it at once): the next
//!   sign-in's auto-rejoin is refused, the pending tile goes, "Membership revoked", and central
//!   drops the membership (the sign-in after lists none).
//! - `shell-members-pages` (A-17): Daily Gaming's roster in pages of 60 then 40 (a test seam: the
//!   product asks 500 then 200, and the stack's largest roster fits the first): scrolling asks for
//!   each next page as the list nears its loaded end, every member arrives once in roster order,
//!   and the rows of every page are drawn as the list passes them.

use gpui::{Bounds, Modifiers, Pixels, PlatformInput, ScrollDelta, ScrollEvent, TouchPhase, point, px, size};

use decibell_model::ServerId;

use super::*;
use crate::selftests::{Child, daily_gaming, open_general, run_child, settle_drawn, signed_in, wait_probe};

pub(super) fn selftests() -> Vec<SelfTest> {
    vec![
        SelfTest {
            name: "shell-bar-overflow",
            about: "(audit 2, A-15, A-19) six communities in an 800 × 600 window: Home and Browse inside it, the tiles scroll (wheel, a click on the last), the active tile kept in view, a new unread-DM tile brought into view; Tab / arrows / Enter on the bar and the DM list, the ring only after keys",
            run: |cx| Box::pin(bar_overflow(cx)),
        },
        SelfTest {
            name: "accounts-rejoin-refused",
            about: "(audit 2, A-14) banned while away from a community of the test's own, its notice to central lost: the sign-in's auto-rejoin is refused, the tile goes, \"Membership revoked\", central drops the membership",
            run: |cx| Box::pin(rejoin_refused(cx)),
        },
        SelfTest {
            name: "shell-members-pages",
            about: "(audit 2, A-17) Daily Gaming's roster in pages of 60 then 40 (a test seam): each next page asked as the list nears its end, every member once and in order, every page's rows drawn",
            run: |cx| Box::pin(members_pages(cx)),
        },
    ]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "shell-bar-overflow", about: "(in the app) the bar at 800 px", run: |cx| Box::pin(check_bar_overflow(cx)) },
        SelfTest { name: "accounts-rejoin-refused", about: "(in the app) a refused auto-rejoin", run: |cx| Box::pin(check_rejoin_refused(cx)) },
        SelfTest { name: "shell-members-pages", about: "(in the app) roster paging", run: |cx| Box::pin(check_members_pages(cx)) },
    ]
}

fn community_secret() -> Result<String> {
    Ok(std::fs::read_to_string(dev_dir().join("run/keys/community_secret"))?.trim().to_string())
}

/// Whether `inner` lies inside `outer` (to the pixel).
fn inside(inner: Bounds<Pixels>, outer: Bounds<Pixels>) -> bool {
    inner.left() >= outer.left() - px(0.5)
        && inner.right() <= outer.right() + px(0.5)
        && inner.top() >= outer.top() - px(0.5)
        && inner.bottom() <= outer.bottom() + px(0.5)
}

/// Whether `inner` lies inside `outer` along x (a tile in the strip).
fn inside_x(inner: Bounds<Pixels>, outer: Bounds<Pixels>) -> bool {
    inner.left() >= outer.left() - px(0.5) && inner.right() <= outer.right() + px(0.5)
}

fn wheel(cx: &TestCx, at: gpui::Point<Pixels>, lines: f32) -> Result<()> {
    cx.update(move |window, cx| {
        window.dispatch_event(
            PlatformInput::Scroll(ScrollEvent {
                position: at,
                delta: ScrollDelta::Lines(point(0., lines)),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
                source: Default::default(),
            }),
            cx,
        )
    })
    .map(|_| ())
}

// ── shell-bar-overflow (A-15, A-19) ──────────────────────────────────────────────────────────

const OVERFLOW_COMMUNITIES: usize = 6;

async fn bar_overflow(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (a, password) = throwaway("bo");
    let (b, c) = (format!("bp{}", &a[2..]), format!("bq{}", &a[2..]));
    let secret = community_secret()?;
    for name in [&a, &b, &c] {
        register(&cx, &stack.central, name, &password).await?;
    }
    let mut communities = Vec::new();
    for i in 0..OVERFLOW_COMMUNITIES {
        match registered_community(&cx, &a, &format!("test: server bar overflow {i} (shell-bar-overflow)"), &secret).await? {
            Ok(community) => communities.push(community),
            Err(why) => {
                cx.log(format_args!("SKIP: {why}"));
                return Ok(());
            }
        }
    }
    let names: Vec<String> = communities.iter().map(|c| c.name.clone()).collect();
    cx.log(format_args!("throwaway account {a} joins {OVERFLOW_COMMUNITIES} communities of the test's own: {}", names.join(", ")));
    let mut steps: Vec<String> = vec!["login-as".into(), a.clone(), password.clone(), "wait".into(), "logged-in".into()];
    for community in &communities {
        steps.extend(["connect".into(), format!("{}:8082", community.ip), "wait".into(), "connected".into(), community.name.clone()]);
    }
    steps.extend(["logout".into(), "wait".into(), "logged-out".into()]);
    let joiner = Headless::start("joiner", &stack.central, &steps.iter().map(String::as_str).collect::<Vec<_>>())?;
    joiner.done(&cx).await?;
    let profile = Profile::new("shell-bar-overflow")?;
    let env = [
        ("DECIBELL_TEST_ACCOUNT", a.clone()),
        ("DECIBELL_TEST_PASSWORD", password.clone()),
        ("DECIBELL_TEST_COMMUNITIES", names.join(",")),
    ];
    let mut app = App1::spawn("shell-bar-overflow", &stack.central, &stack, &profile.0, &env)?;
    // The app asks for the DMs when its strip is scrolled to the end (the unread tiles come in at
    // its start).
    let me = app.wait_mark(&cx, "dm-please", Duration::from_secs(180)).await?;
    for (sender, text) in [(&b, "a DM for the bar (b)"), (&c, "a DM for the bar (c)")] {
        let steps = ["login-as", sender.as_str(), password.as_str(), "wait", "logged-in", "dm-send", me.as_str(), text, "logout", "wait", "logged-out"];
        Headless::start("sender", &stack.central, &steps)?.done(&cx).await?;
    }
    let result = app.finish(&cx).await;
    drop(communities);
    result
}

/// The bar's tiles in drawn order: the memberships connected or connecting, as central lists them.
fn tile_order(cx: &App) -> Vec<ServerId> {
    let m = model(cx);
    let c = m.connections.read(cx);
    m.servers.read(cx).servers().iter().filter(|s| c.is_connected(s.id) || c.is_pending(s.id)).map(|s| s.id).collect()
}

fn tile(id: ServerId) -> Result<Bounds<Pixels>> {
    probes::bounds(&format!("server-tile:{}", id.get())).with_context(|| format!("tile {} not laid out", id.get()))
}

fn focus_text(key: &str) -> String {
    probes::text_of(key).map(|t| t.to_string()).unwrap_or_default()
}

/// A key pressed and released, then the frame it asks for.
async fn press(cx: &TestCx, key: &'static str) -> Result<()> {
    cx.press(key)?;
    settle_drawn(cx).await?;
    Ok(())
}

async fn check_bar_overflow(cx: TestCx) -> Result<()> {
    local_only()?;
    let (a, password) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PASSWORD")?);
    let names: Vec<String> = env("DECIBELL_TEST_COMMUNITIES")?.split(',').map(str::to_string).collect();
    sign_in(&cx, &a, &password).await?;
    let wanted = names.clone();
    wait_for(&cx, Duration::from_secs(60), "every community's tile to connect", move |cx| {
        let m = model(cx);
        let servers = m.servers.read(cx);
        wanted.iter().all(|n| servers.servers().iter().any(|s| *s.name == **n && m.connections.read(cx).is_connected(s.id)))
    })
    .await?;
    // The app's smallest window (the owner's 800 × 600 minimum), once signed in (the sign-in puts
    // the saved size back).
    let original = cx.update(|window, _| window.bounds().size)?;
    cx.update(|window, _| window.resize(decibell_ui::outer_window_size(size(px(800.), px(600.)))))?;
    let result = bar_overflow_in(&cx, &names).await;
    cx.update(|window, _| window.resize(original))?;
    result
}

async fn bar_overflow_in(cx: &TestCx, names: &[String]) -> Result<()> {
    let started = Instant::now();
    loop {
        // Inside the client-side frame's margin (the viewport includes it).
        let width = cx.update(|window, cx| f32::from(decibell_ui::visible_window_bounds(window, cx).size.width))?;
        if width <= 801. {
            break;
        }
        ensure!(started.elapsed() < Duration::from_secs(5), "the window stays {width} px wide, not 800");
        cx.sleep(Duration::from_millis(50)).await;
    }
    ensure!(!names.is_empty(), "no communities");
    let order = cx.update(|_, cx| tile_order(cx))?;
    ensure!(order.len() >= OVERFLOW_COMMUNITIES, "{} tiles, {OVERFLOW_COMMUNITIES} expected", order.len());
    let (first, last) = (order[0], *order.last().expect("tiles"));
    settle_drawn(cx).await?;
    let window = cx.update(|window, cx| decibell_ui::visible_window_bounds(window, cx))?;

    // 1. Home and Browse inside the window; the strip between them holds less than its tiles.
    let (home, browse, strip) = (wait_probe(cx, "home").await?, wait_probe(cx, "browse").await?, wait_probe(cx, "server-bar-strip").await?);
    ensure!(inside(home, window) && inside(browse, window), "Home {home:?} / Browse {browse:?} outside the window {window:?}");
    ensure!(strip.left() >= home.right() && strip.right() <= browse.left(), "the strip {strip:?} isn't between Home and Browse");
    ensure!(!inside_x(tile(last)?, strip), "the premise: {} tiles fit an 800 px window", order.len());
    cx.log(format_args!(
        "800 × 600: Browse at x {:.0}..{:.0} inside the window ({:.0} px); the strip {:.0}..{:.0} shows part of {} tiles",
        f32::from(browse.left()),
        f32::from(browse.right()),
        f32::from(window.size.width),
        f32::from(strip.left()),
        f32::from(strip.right()),
        order.len()
    ));

    // 2. The wheel over the strip brings the last tile in; a click opens it; it stays in view; no
    // frame drawn at rest after the scroll.
    let mut notches = 0;
    while !inside_x(tile(last)?, strip) {
        ensure!(notches < 20, "20 wheel notches never brought the last tile in ({:?} in {strip:?})", tile(last)?);
        wheel(cx, strip.center(), -3.)?;
        notches += 1;
        settle_drawn(cx).await?;
    }
    cx.log(format_args!("{notches} wheel notch(es) over the strip brought the last tile into it"));
    let before = settle_drawn(cx).await?;
    cx.sleep(Duration::from_secs(1)).await;
    let rest = cx.frames()?.since(before);
    ensure!(rest.drawn == 0, "{} frames drawn at rest after the scroll", rest.drawn);
    click_probe(cx, &format!("server-tile:{}", last.get())).await?;
    wait_for(cx, Duration::from_secs(10), "the last community to open", move |cx| model(cx).nav.read(cx).active_server == Some(last)).await?;
    settle_drawn(cx).await?;
    ensure!(inside_x(tile(last)?, strip), "the clicked tile left the view");
    let after_click = focus_text("server-bar-focus");
    ensure!(!after_click.ends_with(" ring"), "a click drew the focus ring ({after_click:?})");
    cx.log(format_args!("a click on it opened it; it stays in view, no focus ring ({after_click:?})"));

    // 3. A switch made elsewhere (not on the bar) brings the active tile into view.
    cx.update(move |_, cx| actions::servers::open_server(first, cx))?;
    wait_for(cx, Duration::from_secs(10), "the first community to open", move |cx| model(cx).nav.read(cx).active_server == Some(first)).await?;
    settle_drawn(cx).await?;
    ensure!(inside_x(tile(first)?, strip), "the first community opened elsewhere, its tile {:?} out of the strip {strip:?}", tile(first)?);
    cx.log("the first community opened from elsewhere: the strip scrolled back to its tile");

    // 4. The keyboard. A click on Home (no ring), then Tab: the first tile, with the ring.
    click_probe(cx, "home").await?;
    wait_for(cx, Duration::from_secs(5), "Home", |cx| model(cx).nav.read(cx).active_view == decibell_model::stores::navigation::ActiveView::Home).await?;
    settle_drawn(cx).await?;
    ensure!(focus_text("server-bar-focus") == "home", "after a click on Home the bar reads {:?}", focus_text("server-bar-focus"));
    cx.keystroke("tab")?;
    settle_drawn(cx).await?;
    let want = format!("tile:{} ring", first.get());
    ensure!(focus_text("server-bar-focus") == want, "Tab from Home: {:?}, not {want:?}", focus_text("server-bar-focus"));
    // → moves along; End takes Browse; ← from Browse the last tile, brought into view.
    press(cx, "right").await?;
    let want = format!("tile:{} ring", order[1].get());
    ensure!(focus_text("server-bar-focus") == want, "→: {:?}, not {want:?}", focus_text("server-bar-focus"));
    press(cx, "end").await?;
    ensure!(focus_text("server-bar-focus") == "browse ring", "End: {:?}", focus_text("server-bar-focus"));
    press(cx, "left").await?;
    let want = format!("tile:{} ring", last.get());
    ensure!(focus_text("server-bar-focus") == want, "← from Browse: {:?}, not {want:?}", focus_text("server-bar-focus"));
    ensure!(inside_x(tile(last)?, strip), "the focused last tile {:?} isn't in the strip {strip:?}", tile(last)?);
    // Enter opens it.
    press(cx, "enter").await?;
    wait_for(cx, Duration::from_secs(10), "Enter to open the focused tile", move |cx| model(cx).nav.read(cx).active_server == Some(last)).await?;
    cx.log("Tab from Home reached the first tile (ring); → the next; End Browse; ← the last tile, scrolled into view; Enter opened it");

    // 5. An unread-DM tile arriving while the strip is scrolled to its end is brought into view.
    let me = cx.update(|_, cx| model(cx).auth.read(cx).uid)?;
    mark(format_args!("dm-please uid:{me}"));
    wait_for(cx, Duration::from_secs(60), "two unread conversations", |cx| {
        model(cx).dm.list.read(cx).conversations().filter(|c| c.unread > 0).count() >= 2
    })
    .await?;
    settle_drawn(cx).await?;
    let peers: Vec<Uid> = cx.update(|_, cx| model(cx).dm.list.read(cx).conversations().filter(|c| c.unread > 0).map(|c| c.peer).collect())?;
    for peer in &peers {
        let bounds = wait_probe(cx, &format!("unread-dm:{peer}")).await?;
        ensure!(inside_x(bounds, strip), "the unread tile of {peer} {bounds:?} isn't in the strip {strip:?}");
    }
    cx.log("two DMs came in while the strip showed its end: their unread tiles were brought into view");

    // 6. The DM list: Home, a click on the first row (no ring), ↓ the second (ring), Enter opens it.
    click_probe(cx, "home").await?;
    settle_drawn(cx).await?;
    let rows: Vec<Uid> = cx.update(|_, cx| model(cx).dm.list.read(cx).sorted().to_vec())?;
    ensure!(rows.len() >= 2, "{} conversations", rows.len());
    click_probe(cx, &format!("dm-row:{}", rows[0])).await?;
    wait_for(cx, Duration::from_secs(10), "the first conversation", {
        let p = rows[0];
        move |cx| model(cx).dm.list.read(cx).active_peer == Some(p)
    })
    .await?;
    settle_drawn(cx).await?;
    ensure!(focus_text("dm-rows-focus") == rows[0].to_string(), "after a click the list reads {:?}", focus_text("dm-rows-focus"));
    press(cx, "down").await?;
    let want = format!("{} ring", rows[1]);
    ensure!(focus_text("dm-rows-focus") == want, "↓: {:?}, not {want:?}", focus_text("dm-rows-focus"));
    press(cx, "enter").await?;
    wait_for(cx, Duration::from_secs(10), "Enter to open the second conversation", {
        let p = rows[1];
        move |cx| model(cx).dm.list.read(cx).active_peer == Some(p)
    })
    .await?;
    press(cx, "up").await?;
    let want = format!("{} ring", rows[0]);
    ensure!(focus_text("dm-rows-focus") == want, "↑: {:?}, not {want:?}", focus_text("dm-rows-focus"));
    cx.log("the DM list: a click focused a row without the ring; ↓ the next (ring), Enter opened it, ↑ back");
    log_out(cx).await
}

// ── accounts-rejoin-refused (A-14) ───────────────────────────────────────────────────────────

async fn rejoin_refused(cx: TestCx) -> Result<()> {
    let stack = skip_unless_ready!(cx);
    let (owner, password) = throwaway("ro");
    let member = format!("rm{}", &owner[2..]);
    let secret = community_secret()?;
    for name in [&owner, &member] {
        register(&cx, &stack.central, name, &password).await?;
    }
    let mut community = match registered_community(&cx, &owner, "test: a refused auto-rejoin (accounts-rejoin-refused)", &secret).await? {
        Ok(c) => c,
        Err(why) => {
            cx.log(format_args!("SKIP: {why}"));
            return Ok(());
        }
    };
    let address = format!("{}:8082", community.ip);
    // The owner (a headless client) makes an invite; the member joins with it in the app.
    let mut inviter = Headless::start(
        "owner",
        &stack.central,
        &["login-as", &owner, &password, "wait", "logged-in", "connect", &address, "wait", "connected", &community.name, "invite-create", &community.name, "3600", "logout", "wait", "logged-out"],
    )?;
    let code = inviter.line(&cx, "INVITE ", Duration::from_secs(60)).await?.trim_start_matches("INVITE ").trim().to_string();
    inviter.done(&cx).await?;
    let profile = Profile::new("accounts-rejoin-refused")?;
    let (community_name, community_ip) = (community.name.clone(), community.ip.clone());
    let env = |phase: &str| {
        vec![
            ("DECIBELL_TEST_ACCOUNT", member.clone()),
            ("DECIBELL_TEST_PASSWORD", password.clone()),
            ("DECIBELL_TEST_COMMUNITY", community_name.clone()),
            ("DECIBELL_TEST_COMMUNITY_IP", community_ip.clone()),
            ("DECIBELL_TEST_INVITE", code.clone()),
            ("DECIBELL_CHECK_PHASE", phase.to_string()),
        ]
    };
    let mut joined = App1::spawn("accounts-rejoin-refused", &stack.central, &stack, &profile.0, &env("1"))?;
    let uid: Uid = joined.wait_mark(&cx, "joined", Duration::from_secs(120)).await?.parse().context("the member's uid")?;
    joined.finish(&cx).await?;
    community.stop();
    // Banned while away, the way the community writes a ban; its notice to central never went
    // (the community was down), so central still lists the membership.
    let sql = format!(
        "BEGIN; DELETE FROM channel_overwrites WHERE target_type=1 AND target_id='{uid}'; DELETE FROM member_roles WHERE uid={uid}; \
         DELETE FROM members WHERE uid={uid}; INSERT INTO bans(uid, username, banned_at, banned_by_uid, banned_by, reason, expires_at) \
         VALUES({uid}, '{member}', strftime('%s','now'), 0, '{owner}', 'accounts-rejoin-refused', 0); COMMIT;"
    );
    let out = Command::new("sqlite3").arg(community.dir.join("community.db")).arg(&sql).output()?;
    ensure!(out.status.success(), "sqlite3: {}", String::from_utf8_lossy(&out.stderr));
    community.start(&secret)?;
    cx.log(format_args!("{member} (uid {uid}) joined {} by invite and signed out; banned there while away; the community is back up", community.name));
    let result = App1::spawn("accounts-rejoin-refused", &stack.central, &stack, &profile.0, &env("2"))?.finish(&cx).await;
    community.stop();
    result
}

async fn check_rejoin_refused(cx: TestCx) -> Result<()> {
    local_only()?;
    let (account, password, name) = (env("DECIBELL_TEST_ACCOUNT")?, env("DECIBELL_TEST_PASSWORD")?, env("DECIBELL_TEST_COMMUNITY")?);
    sign_in(&cx, &account, &password).await?;
    if phase() == 1 {
        // Join by the owner's invite, then sign out (the account is away).
        let (host, code) = (env("DECIBELL_TEST_COMMUNITY_IP")?, env("DECIBELL_TEST_INVITE")?);
        let failed: std::rc::Rc<std::cell::RefCell<Option<String>>> = Default::default();
        let sink = failed.clone();
        cx.update(move |_, cx| {
            actions::servers::redeem_invite(host, 8082, code, cx, move |r, _| {
                if let Err(e) = r {
                    *sink.borrow_mut() = Some(e.to_string());
                }
            })
        })?;
        let n = name.clone();
        let f = failed.clone();
        wait_for(&cx, Duration::from_secs(30), "the join", move |cx| {
            f.borrow().is_some() || {
                let m = model(cx);
                m.servers.read(cx).servers().iter().any(|s| *s.name == *n && m.connections.read(cx).is_connected(s.id))
            }
        })
        .await?;
        if let Some(e) = failed.borrow().clone() {
            bail!("joining {name} by invite: {e}");
        }
        let me = cx.update(|_, cx| model(cx).auth.read(cx).uid)?;
        cx.log(format_args!("joined {name} by invite"));
        cx.sleep(Duration::from_secs(1)).await;
        log_out(&cx).await?;
        mark(format_args!("joined {me}"));
        return Ok(());
    }
    let n = name.clone();
    let listed = move |cx: &App| model(cx).servers.read(cx).servers().iter().find(|s| *s.name == *n).map(|s| s.id);
    let l = listed.clone();
    wait_for(&cx, Duration::from_secs(20), "the membership central still lists", move |cx| l(cx).is_some()).await?;
    let server = cx.update(move |_, cx| listed(cx))?.context("gone")?;
    let want = format!("You're no longer a member of {name}.");
    let w = want.clone();
    wait_for(&cx, Duration::from_secs(30), "\"Membership revoked\"", move |cx| {
        model(cx).toasts.read(cx).toasts().iter().any(|t| &*t.title == "Membership revoked" && t.body.as_deref() == Some(w.as_str()))
    })
    .await?;
    settle_drawn(&cx).await?;
    let state = cx.update(move |_, cx| {
        let c = model(cx).connections.read(cx);
        (c.is_connected(server), c.is_pending(server))
    })?;
    ensure!(state == (false, false), "after the refusal: (connected, pending) {state:?}");
    ensure!(!cx.update(|_, cx| tile_order(cx))?.contains(&server), "its tile is still in the bar");
    cx.log(format_args!("the auto-rejoin was refused: the tile went, \"Membership revoked\" / \"{want}\""));
    // Central dropped the membership: the next sign-in lists none (no tile, no toast).
    cx.sleep(Duration::from_secs(1)).await;
    log_out(&cx).await?;
    sign_in(&cx, &account, &password).await?;
    cx.sleep(Duration::from_secs(4)).await;
    let (still, toasts) = {
        let n = name.clone();
        cx.update(move |_, cx| {
            let m = model(cx);
            (m.servers.read(cx).servers().iter().any(|s| *s.name == *n), m.toasts.read(cx).toasts().iter().filter(|t| &*t.title == "Membership revoked").count())
        })?
    };
    ensure!(!still && toasts == 0, "signed in again: the membership listed {still}, \"Membership revoked\" shown {toasts} times");
    cx.log("signed in again: central lists no membership, nothing to refuse");
    log_out(&cx).await
}

// ── shell-members-pages (A-17) ───────────────────────────────────────────────────────────────

/// The pages this test asks for (the product's are 500 then 200).
const FIRST_PAGE: i32 = 60;
const NEXT_PAGE: i32 = 40;

async fn members_pages(cx: TestCx) -> Result<()> {
    let Some(stack) = stack()? else {
        cx.log("SKIP: the local stack is down (tools/dev/local-stack.sh up)");
        return Ok(());
    };
    let profile = Profile::new("shell-members-pages")?;
    match run_child(&cx, "shell-members-pages", true, &stack, &profile.0, &[]).await? {
        Child::Passed => Ok(()),
        Child::NoDevLogin => {
            cx.log("SKIP: this binary has no --login (build with --features dev-local)");
            Ok(())
        }
    }
}

/// The roster's page sizes through the model's test seam (a build without `fixtures` has none).
fn set_roster_pages(pages: Option<(i32, i32)>) -> Result<()> {
    #[cfg(feature = "fixtures")]
    {
        decibell_model::test_seams::set_roster_pages(pages);
        Ok(())
    }
    #[cfg(not(feature = "fixtures"))]
    {
        let _ = pages;
        anyhow::bail!("this build has no test seams (the fixtures feature)")
    }
}

/// (total, loaded in order, has more, loading a page).
fn roster_state(cx: &App) -> Option<(i64, Vec<Uid>, bool, bool)> {
    let community = model(cx).community(daily_gaming(), cx)?;
    let roster = community.roster.read(cx);
    let meta = roster.meta()?;
    let visible = roster.visible();
    let loaded: Vec<Uid> = visible.online.iter().chain(visible.offline.iter()).copied().collect();
    Some((meta.total_members, loaded, meta.has_more, meta.loading_more || meta.refetching))
}

async fn check_members_pages(cx: TestCx) -> Result<()> {
    set_roster_pages(Some((FIRST_PAGE, NEXT_PAGE)))?;
    signed_in(&cx).await?;
    open_general(&cx).await?;
    // The first page may have gone out before the seam: asked again with the test's sizes.
    cx.update(|_, cx| {
        if let Some(c) = model(cx).community(daily_gaming(), cx) {
            c.roster.update(cx, |r, cx| r.refetch(true, cx));
        }
    })?;
    wait_for(&cx, Duration::from_secs(15), "the first page of 60", |cx| roster_state(cx).is_some_and(|(_, loaded, more, busy)| !busy && more && !loaded.is_empty())).await?;
    let (total, first, _, _) = cx.update(|_, cx| roster_state(cx))?.context("no roster")?;
    ensure!(first.len() == FIRST_PAGE as usize, "the first page brought {} members, {FIRST_PAGE} asked", first.len());
    ensure!(total > (FIRST_PAGE + 2 * NEXT_PAGE) as i64, "Daily Gaming has {total} members: too few for three pages");
    cx.log(format_args!("first page: {} of {total} members, more to come", first.len()));
    let list = wait_probe(&cx, "member-list").await?;
    // Scroll; each time the loaded end comes near, the next page is asked for and lands at the end.
    let mut sizes = vec![first.len()];
    let mut seen = first.clone();
    let started = Instant::now();
    loop {
        let (_, loaded, more, busy) = cx.update(|_, cx| roster_state(cx))?.context("no roster")?;
        if loaded.len() > *sizes.last().expect("one") {
            ensure!(loaded.starts_with(&seen), "a page didn't extend the list at its end (order changed)");
            sizes.push(loaded.len());
            seen = loaded.clone();
        }
        if !more && !busy {
            break;
        }
        ensure!(started.elapsed() < Duration::from_secs(90), "paging stopped at {} of {total}", loaded.len());
        cx.update(|window, cx| {
            window.dispatch_event(
                PlatformInput::Scroll(ScrollEvent {
                    position: list.center(),
                    delta: ScrollDelta::Pixels(point(px(0.), px(-480.))),
                    modifiers: Modifiers::default(),
                    touch_phase: TouchPhase::Moved,
                    source: Default::default(),
                }),
                cx,
            )
        })?;
        cx.sleep(Duration::from_millis(120)).await;
    }
    let (total, loaded, _, _) = cx.update(|_, cx| roster_state(cx))?.context("no roster")?;
    let unique: std::collections::HashSet<Uid> = loaded.iter().copied().collect();
    ensure!(loaded.len() as i64 == total && unique.len() == loaded.len(), "paged in {} ({} distinct) of {total}", loaded.len(), unique.len());
    let steps: Vec<usize> = sizes.windows(2).map(|w| w[1] - w[0]).collect();
    ensure!(steps.len() >= 2, "only {} later page(s): {sizes:?}", steps.len());
    ensure!(steps[..steps.len() - 1].iter().all(|s| *s == NEXT_PAGE as usize), "later pages of {steps:?}, {NEXT_PAGE} asked");
    cx.log(format_args!("paged in as the list neared its end: {sizes:?} (pages of {FIRST_PAGE} then {NEXT_PAGE}); all {total} once, in order"));
    // Windowing across pages: the rows of each page are drawn as the list reaches them (only the
    // rows near the viewport are built): the last member at the end, then back up through the
    // second page to the first member.
    for (at, dy) in [(loaded[loaded.len() - 1], -600.), (loaded[FIRST_PAGE as usize + 1], 600.), (first[0], 600.)] {
        let key = format!("member:{at}");
        // A probe keeps its last bounds: only a row drawn from here on counts.
        probes::forget(&key);
        let started = Instant::now();
        while !probes::bounds(&key).is_some_and(|b| b.top() < list.bottom() && b.bottom() > list.top()) {
            ensure!(started.elapsed() < Duration::from_secs(20), "member {at}'s row never came into the list");
            cx.update(move |window, cx| {
                window.dispatch_event(
                    PlatformInput::Scroll(ScrollEvent {
                        position: list.center(),
                        delta: ScrollDelta::Pixels(point(px(0.), px(dy))),
                        modifiers: Modifiers::default(),
                        touch_phase: TouchPhase::Moved,
                        source: Default::default(),
                    }),
                    cx,
                )
            })?;
            cx.sleep(Duration::from_millis(60)).await;
        }
    }
    cx.log("the first member, one of the second page and the last member: each drawn as the list reached it");
    set_roster_pages(None)
}
