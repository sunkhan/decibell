//! Live checks of what a message and the pickers do after the send, in `#off-topic` as `perf2`:
//!
//! - `search-has`: a video, an audio file, a document and a link posted, then `has:video`,
//!   `has:audio`, `has:document`, `has:file` and `has:link` (in `#off-topic`) each find exactly the
//!   posts of that kind among ours, and every result they give holds that kind (the community's
//!   rules: `has:file` is any attachment, `has:link` an `http(s)://` in the text). Then deleted.
//! - `emoji-frequent`: picks put "Frequently used" first, newest pick first and no repeats
//!   (`[id, ...prev.filter(x => x !== id)]`), and the second run on the same profile reads them
//!   back from `ui.json`.
//! - `chat-code-block`: a 20-line code block collapses; its copy button copies exactly the code
//!   (into the list's copy sink: the desktop's clipboard is left alone) and shows the tick until
//!   it times out; the Expand bar opens it (the row grows) and Collapse puts it back.

use decibell_attachments::AttachmentKind;
use decibell_model::chat::search::{HasKind, SearchFilter, SearchQuery, SearchStatus};

use super::*;

/// Runs `query` through the store and waits for its answer: (total, the first page).
async fn search(cx: &TestCx, query: SearchQuery) -> Result<(i64, Vec<std::sync::Arc<Message>>)> {
    let seq = cx.update(|_, cx| model(cx).chat.search.read(cx).seq)?;
    cx.update(|_, cx| model(cx).chat.search.update(cx, |s, cx| s.run(daily_gaming(), &query, cx)))?;
    wait_for(cx, Duration::from_secs(20), "the search's answer", move |cx| {
        let s = model(cx).chat.search.read(cx);
        s.seq > seq && matches!(s.status, SearchStatus::Done | SearchStatus::Error)
    })
    .await?;
    cx.update(|_, cx| {
        let s = model(cx).chat.search.read(cx);
        ensure!(s.status == SearchStatus::Done, "the search failed: {:?}", s.error);
        Ok((s.total, s.results.clone()))
    })?
}

pub(super) async fn check_search_has(cx: TestCx) -> Result<()> {
    let composer = open(&cx, OFF_TOPIC).await?;
    let dir = TempDir::new("search-has")?;
    let tag = tag();
    let video = dir.0.join(format!("{tag}-clip.mp4"));
    let audio = dir.0.join(format!("{tag}-tone.mp3"));
    let document = dir.0.join(format!("{tag}-notes.txt"));
    std::fs::write(&video, include_bytes!("../../../decibell-attachments/tests/assets/rot90.mp4"))?;
    std::fs::write(&audio, include_bytes!("../../../decibell-media/tests/assets/cbr.mp3"))?;
    std::fs::write(&document, "a document for has:document\n")?;
    let mut ids = Vec::new();
    let result = async {
        let mut posted = Vec::new();
        for (what, file) in [("video", Some(&video)), ("audio", Some(&audio)), ("document", Some(&document)), ("link", None)] {
            let text = match file {
                Some(_) => format!("has {what} {tag}"),
                None => format!("has link https://example.invalid/{tag}"),
            };
            if let Some(file) = file {
                cx.update(|_, cx| composer.update(cx, |c, cx| c.attach(vec![UploadSource::Path(file.clone())], cx)))?;
                wait_for(&cx, Duration::from_secs(20), "the chip", |cx| model(cx).chat.composer.read(cx).for_channel(daily_gaming(), OFF_TOPIC).count() == 1).await?;
                send_with_attachments(&cx, &composer, &text).await?;
            } else {
                cx.update(|_, cx| actions::chat::send_message(daily_gaming(), OFF_TOPIC.into(), &text, 0, cx))?;
            }
            let id = echoed(&cx, OFF_TOPIC, &text).await?;
            ids.push(id);
            if file.is_some() {
                wait_for(&cx, Duration::from_secs(30), "the file on the stored row", move |cx| row(OFF_TOPIC, id, cx).is_some_and(|m| m.attachments.len() == 1)).await?;
            }
            posted.push((what, id));
        }
        let id_of = |what: &str| posted.iter().find(|(w, _)| *w == what).map(|(_, id)| *id).unwrap_or_default();
        cx.log(format_args!("posted {posted:?}"));
        let in_off_topic = SearchFilter::In { channel: ChannelId::from(OFF_TOPIC) };
        let cases: [(HasKind, &[&str]); 5] = [
            (HasKind::Video, &["video"]),
            (HasKind::Audio, &["audio"]),
            (HasKind::Document, &["document"]),
            (HasKind::File, &["video", "audio", "document"]),
            (HasKind::Link, &["link"]),
        ];
        for (kind, wanted) in cases {
            // The community's search bucket refills one a second.
            cx.sleep(Duration::from_millis(1250)).await;
            let (total, results) = search(&cx, SearchQuery { text: "".into(), filters: vec![SearchFilter::Has(kind), in_off_topic.clone()] }).await?;
            let ours: Vec<&str> = posted.iter().filter(|(_, id)| results.iter().any(|m| m.id == *id)).map(|(what, _)| *what).collect();
            cx.log(format_args!("has:{kind:?} in #off-topic: {total} results, ours among them: {ours:?}"));
            ensure!(ours == wanted, "has:{kind:?} found our {ours:?}, not {wanted:?}");
            for m in &results {
                let holds = match kind {
                    HasKind::Video => m.attachments.iter().any(|a| a.kind == AttachmentKind::Video),
                    HasKind::Audio => m.attachments.iter().any(|a| a.kind == AttachmentKind::Audio),
                    HasKind::Document => m.attachments.iter().any(|a| a.kind == AttachmentKind::Document),
                    HasKind::Image => m.attachments.iter().any(|a| a.kind == AttachmentKind::Image),
                    HasKind::File => !m.attachments.is_empty(),
                    HasKind::Link => m.content.contains("http://") || m.content.contains("https://"),
                };
                ensure!(holds && &*m.channel == OFF_TOPIC, "has:{kind:?} gave message {} ({:?}, {} files)", m.id, m.content, m.attachments.len());
            }
        }
        ensure!(id_of("link") > 0, "the link post");
        anyhow::Ok(())
    }
    .await;
    if !ids.is_empty() {
        delete(&cx, OFF_TOPIC, &ids).await?;
    }
    result
}

/// Picks emoji `id` (`@emoji-mart/data`'s) from what searching its name finds in the picker
/// (opening it when it isn't).
async fn pick_by_search(cx: &TestCx, composer: &Entity<Composer>, id: &str) -> Result<&'static str> {
    let word = id;
    let want = emoji_data_native(id)?;
    if cx.update(|_, cx| composer.read(cx).picker().is_none())? {
        let button = cx.update(|_, cx| composer.read(cx).emoji_button_bounds())?;
        cx.click(button.center())?;
        wait_for(cx, Duration::from_secs(5), "the picker", |cx| composer.read(cx).picker().is_some()).await?;
    }
    let picker = cx.update(|_, cx| composer.read(cx).picker().cloned())?.context("picker")?;
    let search = cx.update(|_, cx| picker.read(cx).search_input().clone())?;
    cx.update(|window, cx| {
        search.update(cx, |s, cx| {
            s.set_value("", cx);
            s.focus(window, cx);
        })
    })?;
    cx.type_text(word)?;
    let at = cx.update(|_, cx| picker.read(cx).results().iter().position(|index| crate::emoji_data::get(*index).native == want))?;
    let at = at.with_context(|| format!("searching {word:?} doesn't find {want}"))?;
    let picked = cx.update(|window, cx| picker.update(cx, |p, cx| p.pick_shown(at, window, cx)))?.context("a result")?;
    ensure!(picked == want, "picked {picked}, not {want}");
    Ok(picked)
}

pub(super) async fn check_emoji_frequent(cx: TestCx) -> Result<()> {
    let phase = std::env::var("DECIBELL_CHECK_PHASE").unwrap_or_else(|_| "1".into());
    let composer = open(&cx, OFF_TOPIC).await?;
    let open_picker = async |cx: &TestCx| -> Result<Entity<crate::picker::Picker>> {
        if cx.update(|_, cx| composer.read(cx).picker().is_none())? {
            let button = cx.update(|_, cx| composer.read(cx).emoji_button_bounds())?;
            cx.click(button.center())?;
            wait_for(cx, Duration::from_secs(5), "the picker", |cx| composer.read(cx).picker().is_some()).await?;
        }
        cx.update(|_, cx| composer.read(cx).picker().cloned())?.context("picker")
    };
    if phase == "1" {
        let picker = open_picker(&cx).await?;
        let (sections, frequent) = cx.update(|_, cx| (picker.read(cx).sections(), picker.read(cx).frequent()))?;
        ensure!(frequent.is_empty() && sections.first() != Some(&"frequent"), "a fresh profile shows Frequently used: {frequent:?} ({sections:?})");
        let rocket = pick_by_search(&cx, &composer, "rocket").await?;
        let tada = pick_by_search(&cx, &composer, "tada").await?;
        let again = pick_by_search(&cx, &composer, "rocket").await?;
        ensure!(again == rocket, "\"rocket\" found {again} the second time, {rocket} the first");
        let picker = open_picker(&cx).await?;
        let search = cx.update(|_, cx| picker.read(cx).search_input().clone())?;
        cx.update(|_, cx| search.update(cx, |s, cx| s.set_value("", cx)))?;
        cx.sleep(Duration::from_millis(100)).await;
        let (sections, frequent) = cx.update(|_, cx| (picker.read(cx).sections(), picker.read(cx).frequent()))?;
        cx.log(format_args!("picked {rocket}, {tada}, {rocket}: Frequently used {frequent:?}, sections {:?}", &sections[..sections.len().min(3)]));
        ensure!(frequent == vec![rocket, tada], "Frequently used is {frequent:?}, not [{rocket}, {tada}] (newest first, no repeats)");
        ensure!(sections.first() == Some(&"frequent"), "Frequently used isn't the first section: {sections:?}");
        cx.keystroke("escape")?;
        // The box held the picks: empty it (nothing is sent).
        set_value(&cx, &composer, "")?;
        // Written to ui.json (debounced) before the app quits.
        let ids = cx.update(|_, cx| model(cx).layout.read(cx).prefs().emoji_recent.clone())?;
        let file = std::path::PathBuf::from(std::env::var("DECIBELL_USER_DATA_DIR").context("no DECIBELL_USER_DATA_DIR")?).join("ui.json");
        let started = Instant::now();
        loop {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            if ids.len() == 2 && ids.iter().all(|id| text.contains(&format!("\"{id}\""))) {
                break;
            }
            ensure!(started.elapsed() < Duration::from_secs(5), "ui.json doesn't hold {ids:?}: {text:.300}");
            cx.sleep(Duration::from_millis(100)).await;
        }
        cx.log(format_args!("ui.json holds {ids:?}"));
    } else {
        let picker = open_picker(&cx).await?;
        let (sections, frequent) = cx.update(|_, cx| (picker.read(cx).sections(), picker.read(cx).frequent()))?;
        cx.log(format_args!("after a restart: Frequently used {frequent:?}, first section {:?}", sections.first()));
        ensure!(frequent.len() == 2 && sections.first() == Some(&"frequent"), "the picks didn't outlive the restart: {frequent:?} ({sections:?})");
        let rocket = emoji_data_native("rocket")?;
        let tada = emoji_data_native("tada")?;
        ensure!(frequent == vec![rocket, tada], "after a restart: {frequent:?}, not [{rocket}, {tada}]");
        cx.keystroke("escape")?;
    }
    Ok(())
}

fn emoji_data_native(id: &str) -> Result<&'static str> {
    crate::emoji_data::index_of(id).map(|i| crate::emoji_data::get(i).native).with_context(|| format!("no emoji {id:?}"))
}

pub(super) async fn check_code_block(cx: TestCx) -> Result<()> {
    let composer = open(&cx, OFF_TOPIC).await?;
    let tag = tag();
    let code: String = (1..=20).map(|i| format!("let line_{i} = {i};")).collect::<Vec<_>>().join("\n");
    let text = format!("code {tag}\n```rust\n{code}\n```");
    cx.update(|_, cx| actions::chat::send_message(daily_gaming(), OFF_TOPIC.into(), &text, 0, cx))?;
    let id = echoed(&cx, OFF_TOPIC, &text).await?;
    let result = async {
        let list = list_of(&cx, &composer)?;
        let sink = cx.update(|_, cx| list.update(cx, |l, _| l.capture_copies()))?;
        wait_for(&cx, Duration::from_secs(5), "the code block laid out", move |cx| list.read(cx).code_points(id, 0).is_some()).await?;
        let list = list_of(&cx, &composer)?;
        let (copy, toggle, expanded) = cx.update(|_, cx| list.read(cx).code_points(id, 0))?.context("the code block")?;
        let toggle = toggle.context("a 20-line block has no Expand bar")?;
        ensure!(!expanded, "the block starts expanded");
        // Over the row (its buttons show on hover), then the copy button.
        cx.mouse_move(copy)?;
        cx.sleep(Duration::from_millis(100)).await;
        cx.click(copy)?;
        let copied = sink.borrow().clone();
        ensure!(copied.as_deref() == Some(code.as_str()), "the copy button copied {copied:?}");
        ensure!(cx.update(|_, cx| list.read(cx).code_copied())?, "no tick after the copy");
        let t = wait_for(&cx, Duration::from_secs(5), "the tick to go", |cx| !list.read(cx).code_copied()).await?;
        cx.log(format_args!("copy: the 20 lines exactly; the tick went after {} ms", t.as_millis()));

        // Expand, then Collapse.
        let collapsed = cx.update(|_, cx| list.read(cx).row_height(id))?.context("the row's height")?;
        cx.click(toggle)?;
        wait_for(&cx, Duration::from_secs(3), "the block to expand", |cx| list.read(cx).code_points(id, 0).is_some_and(|(_, _, e)| e)).await?;
        wait_for(&cx, Duration::from_secs(3), "the row to grow", |cx| list.read(cx).row_height(id).is_some_and(|h| h > collapsed + 50.)).await?;
        let open = cx.update(|_, cx| list.read(cx).row_height(id))?.unwrap_or_default();
        let (_, toggle, _) = cx.update(|_, cx| list.read(cx).code_points(id, 0))?.context("the code block")?;
        cx.click(toggle.context("no Collapse bar")?)?;
        wait_for(&cx, Duration::from_secs(3), "the block to collapse", |cx| list.read(cx).code_points(id, 0).is_some_and(|(_, _, e)| !e)).await?;
        wait_for(&cx, Duration::from_secs(3), "the row back to its height", move |cx| list.read(cx).row_height(id).is_some_and(|h| (h - collapsed).abs() < 0.5)).await?;
        cx.log(format_args!("Expand: {collapsed:.0} → {open:.0} px; Collapse: back to {collapsed:.0} px"));
        park(&cx)?;
        anyhow::Ok(())
    }
    .await;
    delete(&cx, OFF_TOPIC, &[id]).await?;
    result
}

/// The pointer away from the list's rows.
fn park(cx: &TestCx) -> Result<()> {
    let at = cx.update(|window, _| gpui::point(window.viewport_size().width - gpui::px(20.), gpui::px(60.)))?;
    cx.mouse_move(at)
}

fn toast_titles(cx: &App) -> Vec<String> {
    model(cx).toasts.read(cx).toasts().iter().map(|t| t.title.to_string()).collect()
}

/// `chat-pane-live`: what the channel pane does when history doesn't come, on the stack:
/// - the newest page of a channel not loaded yet gets no answer (this test's requests fail as
///   unsent): "Couldn't load messages." and Retry; a jump meanwhile toasts "Couldn't load that
///   message"; the requests let through again, Retry loads the list;
/// - a jump to a message that isn't there toasts "Couldn't find that message";
/// - #general scrolled back, another channel, #general again: the row read is where it was.
pub(super) async fn check_pane_live(cx: TestCx) -> Result<()> {
    open(&cx, "general").await?;
    let history = cx.update(|_, cx| model(cx).chat.history.clone())?;
    let real = cx.update(|_, cx| history.read(cx).sender())?;
    let failing: decibell_model::chat::history::HistorySender = std::rc::Rc::new(|_, _, cx, sent| sent(false, cx));
    cx.update(|_, cx| history.update(cx, |h, _| h.set_sender(failing)))?;
    let failed = async {
        cx.update(|_, cx| model(cx).nav.update(cx, |nav, cx| nav.set_active_channel(Some(OFF_TOPIC.into()), cx)))?;
        // While the attempts run: "Loading history…" stays blank for its 300 ms, then shows
        // (`animate-[fadeUp_0.3s_ease_0.3s_both]`).
        let loading = |cx: &App| decibell_chat::shown_pane(cx).map(|p| (p.read(cx).body(cx), p.read(cx).loading_text_shown()));
        cx.sleep(Duration::from_millis(150)).await;
        let early = cx.update(|_, cx| loading(cx))?;
        cx.sleep(Duration::from_millis(450)).await;
        let late = cx.update(|_, cx| loading(cx))?;
        let body = Some(decibell_chat::PaneBody::Loading);
        ensure!(early == Some((body, false)) && late == Some((body, true)), "\"Loading history…\" at 150 ms: {early:?}, at 600 ms: {late:?} (blank, then shown)");
        cx.log("\"Loading history…\": blank at 150 ms, shown at 600 ms");
        let t = wait_for(&cx, Duration::from_secs(10), "#off-topic's Retry", |cx| {
            decibell_chat::shown_pane(cx).is_some_and(|p| p.read(cx).body(cx) == Some(decibell_chat::PaneBody::Failed))
        })
        .await?;
        cx.log(format_args!("the newest page got no answer: \"Couldn't load messages.\" and Retry after {} ms", t.as_millis()));
        cx.update(|_, cx| actions::chat::jump_to_message(daily_gaming(), OFF_TOPIC.into(), 1, cx).map(|_| ()))?;
        wait_for(&cx, Duration::from_secs(5), "\"Couldn't load that message\"", |cx| toast_titles(cx).iter().any(|t| t == "Couldn't load that message")).await?;
        cx.log("a jump with no answer: the toast \"Couldn't load that message\"");
        anyhow::Ok(())
    }
    .await;
    cx.update(|_, cx| history.update(cx, |h, _| h.set_sender(real)))?;
    failed?;
    // Drawn again first: a probe keeps the bounds it saw last (the pane's width changed since
    // the first failure was drawn, as the member list came in).
    cx.update(|_, cx| {
        if let Some(pane) = decibell_chat::shown_pane(cx) {
            pane.update(cx, |_, cx| cx.notify());
        }
    })?;
    cx.sleep(Duration::from_millis(200)).await;
    let retry = {
        let started = Instant::now();
        loop {
            if let Some(b) = decibell_shell::probes::bounds("retry-history") {
                break b;
            }
            ensure!(started.elapsed() < Duration::from_secs(5), "no Retry button drawn");
            cx.sleep(Duration::from_millis(30)).await;
        }
    };
    cx.mouse_move(retry.center())?;
    cx.sleep(Duration::from_millis(150)).await;
    cx.click(retry.center())?;
    let loaded = wait_for(&cx, Duration::from_secs(15), "Retry to load the list", |cx| {
        decibell_chat::shown_pane(cx).is_some_and(|p| p.read(cx).body(cx) == Some(decibell_chat::PaneBody::List))
            && model(cx).chat.channels.read(cx).get(daily_gaming(), OFF_TOPIC).is_some_and(|s| s.read(cx).fetched)
    })
    .await;
    if let Err(e) = loaded {
        let state = cx.update(|_, cx| {
            let body = decibell_chat::shown_pane(cx).map(|p| p.read(cx).body(cx));
            let slice = model(cx).chat.channels.read(cx).get(daily_gaming(), OFF_TOPIC).map(|s| {
                let s = s.read(cx);
                (s.fetched, s.loading, s.rows().len())
            });
            let channel = model(cx).nav.read(cx).active_channel_key().map(|(_, c)| c.to_string());
            format!("body {body:?}, slice (fetched, loading, rows) {slice:?}, channel {channel:?}, toasts {:?}, Retry at {retry:?}", toast_titles(cx))
        })?;
        bail!("{e}: {state}");
    }
    cx.log("Retry: the list");

    // A message that isn't there.
    let newest = cx.update(|_, cx| model(cx).chat.channels.read(cx).get(daily_gaming(), OFF_TOPIC).map_or(0, |s| s.read(cx).newest_stored_id()))?;
    cx.update(|_, cx| actions::chat::jump_to_message(daily_gaming(), OFF_TOPIC.into(), newest + 50_000_000, cx).map(|_| ()))?;
    wait_for(&cx, Duration::from_secs(12), "\"Couldn't find that message\"", |cx| toast_titles(cx).iter().any(|t| t == "Couldn't find that message")).await?;
    cx.log("a jump to a message that isn't there: the toast \"Couldn't find that message\"");

    // Away and back: the row being read in #general is where it was.
    cx.update(|_, cx| model(cx).nav.update(cx, |nav, cx| nav.set_active_channel(Some("general".into()), cx)))?;
    let general_list = async |cx: &TestCx| -> Result<Entity<MessageList>> {
        wait_for(cx, Duration::from_secs(10), "#general's list", |cx| {
            decibell_chat::shown_pane(cx).is_some_and(|p| p.read(cx).body(cx) == Some(decibell_chat::PaneBody::List))
                && decibell_chat::shown_list(cx).is_some_and(|l| l.read(cx).row_count() > 0)
                && model(cx).nav.read(cx).active_channel_key().is_some_and(|(_, c)| &**c == "general")
        })
        .await?;
        cx.update(|_, cx| decibell_chat::shown_list(cx))?.context("no list")
    };
    let list = general_list(&cx).await?;
    cx.sleep(Duration::from_millis(300)).await;
    let at = cx.update(|_, cx| list.read(cx).bounds().center())?;
    let before = cx.update(|_, cx| list.update(cx, |l, cx| l.scroll_position(cx)))?;
    for _ in 0..3 {
        cx.update(|window, cx| {
            window.dispatch_event(
                gpui::PlatformInput::Scroll(gpui::ScrollEvent {
                    position: at,
                    delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(700.))),
                    modifiers: gpui::Modifiers::default(),
                    touch_phase: gpui::TouchPhase::Moved,
                    source: Default::default(),
                }),
                cx,
            )
        })?;
        cx.sleep(Duration::from_millis(200)).await;
    }
    // At rest, scrolled back (pages above may have come in meanwhile: the position is read after).
    let mut last = f64::NAN;
    let started = Instant::now();
    loop {
        cx.sleep(Duration::from_millis(250)).await;
        let now = cx.update(|_, cx| list.update(cx, |l, cx| l.scroll_position(cx)))?;
        let animating = cx.update(|_, cx| list.read(cx).is_animating())?;
        if now == last && !animating {
            break;
        }
        last = now;
        ensure!(started.elapsed() < Duration::from_secs(10), "#general never came to rest after the scroll");
    }
    let range = cx.update(|_, cx| list.read(cx).scroll_range())?;
    cx.log(format_args!("#general scrolled from {before:.0} to {last:.0} (range {:.0}..{:.0})", range.0, range.1));
    ensure!(range.1 - last > 1500., "the scroll didn't move #general into its history");
    let (anchor, y) = cx.update(|_, cx| {
        let l = list.read(cx);
        let ids = l.visible_ids();
        let id = ids.get(ids.len() / 2).copied().unwrap_or_default();
        (id, l.row_screen_y(id))
    })?;
    let y = y.context("the row read isn't drawn")?;
    ensure!(anchor > 0, "no row on screen");
    let left = list.downgrade();
    drop(list);
    cx.update(|_, cx| model(cx).nav.update(cx, |nav, cx| nav.set_active_channel(Some(OFF_TOPIC.into()), cx)))?;
    wait_for(&cx, Duration::from_secs(10), "#off-topic", |cx| model(cx).nav.read(cx).active_channel_key().is_some_and(|(_, c)| &**c == OFF_TOPIC) && decibell_chat::shown_list(cx).is_some_and(|l| l.read(cx).row_count() > 0)).await?;
    cx.sleep(Duration::from_millis(300)).await;
    // What #general's slice keeps for the return (its list saves it as it goes).
    let (released, saved) = cx.update(|_, cx| {
        let saved = model(cx).chat.channels.read(cx).get(daily_gaming(), "general").and_then(|s| s.read(cx).scroll());
        (left.upgrade().is_none(), saved)
    })?;
    cx.log(format_args!("on #off-topic: #general's list released {released}, its slice saved {saved:?}"));
    cx.update(|_, cx| model(cx).nav.update(cx, |nav, cx| nav.set_active_channel(Some("general".into()), cx)))?;
    let list = general_list(&cx).await?;
    let first = cx.update(|_, cx| list.read(cx).row_screen_y(anchor))?;
    cx.sleep(Duration::from_millis(500)).await;
    let later = cx.update(|_, cx| list.read(cx).row_screen_y(anchor))?;
    cx.log(format_args!("#general, row {anchor} at {y:.1} px; after #off-topic and back: {first:?} at once, {later:?} 500 ms later"));
    ensure!(first.is_some_and(|f| (f - y).abs() < 0.5) && later.is_some_and(|l| (l - y).abs() < 0.5), "the row read moved: {y} → {first:?} / {later:?}");
    Ok(())
}

/// Shuts down this app's own established TCP connections to `host:port` (found through
/// `/proc/self/fd` and `/proc/self/net/tcp`): to the core, its community connection ended
/// unexpectedly, so it reports the loss and reconnects. The descriptors stay open (the core owns
/// them); nothing outside this process is touched. How many were shut.
#[cfg(target_os = "linux")]
fn sever(host: &str, port: u16) -> usize {
    use std::os::fd::{FromRawFd as _, IntoRawFd as _};
    let Ok(ip) = host.parse::<std::net::Ipv4Addr>() else { return 0 };
    let remote = format!("{:08X}:{:04X}", u32::from_le_bytes(ip.octets()), port);
    let table = std::fs::read_to_string("/proc/self/net/tcp").unwrap_or_default();
    // sl, local, remote, state (01 = established), …, inode (the tenth field).
    let inodes: std::collections::HashSet<String> = table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            (f.get(2) == Some(&remote.as_str()) && f.get(3) == Some(&"01")).then(|| f.get(9).map(|i| format!("socket:[{i}]"))).flatten()
        })
        .collect();
    if inodes.is_empty() {
        return 0;
    }
    let mut shut = 0;
    for entry in std::fs::read_dir("/proc/self/fd").into_iter().flatten().flatten() {
        let Ok(link) = std::fs::read_link(entry.path()) else { continue };
        if !inodes.contains(link.to_string_lossy().as_ref()) {
            continue;
        }
        let Some(fd) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        // SAFETY: `fd` is an open TCP socket of this process (just listed); the stream only
        // borrows it for the shutdown and gives it back unclosed.
        let stream = unsafe { std::net::TcpStream::from_raw_fd(fd) };
        let _ = stream.shutdown(std::net::Shutdown::Both);
        let _ = stream.into_raw_fd();
        shut += 1;
    }
    shut
}

#[cfg(not(target_os = "linux"))]
fn sever(_: &str, _: u16) -> usize {
    0
}

/// `composer-echo-reconnect`: the echo watchdog of a send waits for its community to come back
/// before it asks (`checkEcho`: while not connected, wait for the next re-sync).
pub(super) async fn check_echo_reconnect(cx: TestCx) -> Result<()> {
    use decibell_model::chat::history::{ECHO_PAGE_LIMIT, HistorySender, WaitKey};
    if !cfg!(target_os = "linux") {
        cx.log("SKIP: the community connection is dropped through /proc (Linux)");
        return Ok(());
    }
    let composer = open(&cx, OFF_TOPIC).await?;
    let (host, port) = cx
        .update(|_, cx| model(cx).servers.read(cx).get(daily_gaming()).map(|s| (s.host.to_string(), s.port as u16)))?
        .context("Daily Gaming's endpoint")?;
    // The watchdog's asks (pages of ECHO_PAGE_LIMIT after the bubble) for #off-topic: when, and
    // whether the community was connected then. They go out as before, except that one made
    // while the community is being held down goes out over a connection shut just before it:
    // a reconnect authenticates, is asked and answers within a few ms on the local stack (an
    // answer came 1 ms after its ask), so between two passes of the loop below a connection
    // that came back for a moment could answer it, and the bubble went on that real answer
    // while "down" (the flaky failure of 2026-12-02). Shut first, the ask is never answered.
    let down = std::rc::Rc::new(std::cell::Cell::new(false));
    let history = cx.update(|_, cx| model(cx).chat.history.clone())?;
    let real = cx.update(|_, cx| history.read(cx).sender())?;
    let asks: std::rc::Rc<std::cell::RefCell<Vec<(Instant, bool)>>> = std::rc::Rc::default();
    // What happened when, for the failure's message: the community's connected flag as it
    // changed, each ask (connected, re-sync epoch, whether it left), the bubble going.
    let timeline: std::rc::Rc<std::cell::RefCell<Vec<(Instant, String)>>> = std::rc::Rc::default();
    let recording: HistorySender = {
        let (asks, real, timeline, down, host) = (asks.clone(), real.clone(), timeline.clone(), down.clone(), host.clone());
        std::rc::Rc::new(move |key: WaitKey, request, cx: &mut App, sent: decibell_model::chat::history::SentCallback| {
            if request.limit == ECHO_PAGE_LIMIT && matches!(&key, WaitKey::Channel(s, c) if *s == daily_gaming() && &**c == OFF_TOPIC) {
                let connected = model(cx).connections.read(cx).is_connected(daily_gaming());
                let epoch = model(cx).chat.channels.read(cx).resync_epoch(daily_gaming());
                let shut = if down.get() { sever(&host, port) } else { 0 };
                asks.borrow_mut().push((Instant::now(), connected));
                timeline.borrow_mut().push((Instant::now(), format!("ask (connected {connected}, epoch {epoch}, {shut} socket(s) shut first)")));
                let timeline = timeline.clone();
                let sent: decibell_model::chat::history::SentCallback = Box::new(move |ok, cx| {
                    timeline.borrow_mut().push((Instant::now(), format!("the ask {}", if ok { "left" } else { "was not sent" })));
                    sent(ok, cx)
                });
                return real(key, request, cx, sent);
            }
            real(key, request, cx, sent)
        })
    };
    cx.update(|_, cx| history.update(cx, |h, _| h.set_sender(recording)))?;
    let _connections = cx.update(|_, cx| {
        let timeline = timeline.clone();
        let mut was = model(cx).connections.read(cx).is_connected(daily_gaming());
        cx.observe(&model(cx).connections, move |c, cx| {
            let now = c.read(cx).is_connected(daily_gaming());
            if now != was {
                was = now;
                let epoch = model(cx).chat.channels.read(cx).resync_epoch(daily_gaming());
                timeline.borrow_mut().push((Instant::now(), format!("{} (epoch {epoch})", if now { "connected" } else { "disconnected" })));
            }
        })
    })?;
    let text = format!("never sent {}", tag());
    let result = async {
        let nonce = super::unsent_bubble(&cx, &text)?;
        let started = Instant::now();
        let pending = |cx: &App| model(cx).chat.channels.read(cx).get(daily_gaming(), OFF_TOPIC).is_some_and(|s| s.read(cx).bubble(&nonce).is_some_and(|m| m.pending));
        let _gone = cx.update(|_, cx| {
            let (timeline, nonce) = (timeline.clone(), nonce.clone());
            let slice = model(cx).chat.channels.read(cx).get(daily_gaming(), OFF_TOPIC).cloned().context("no #off-topic slice")?;
            let mut there = true;
            anyhow::Ok(cx.observe(&slice, move |s, cx| {
                if there && s.read(cx).bubble(&nonce).is_none() {
                    there = false;
                    timeline.borrow_mut().push((Instant::now(), "the bubble went".into()));
                }
            }))
        })??;
        let told = |at: Instant| -> String {
            timeline.borrow().iter().map(|(t, what)| format!("{:.3} s {what}", t.saturating_duration_since(at).as_secs_f64())).collect::<Vec<_>>().join("; ")
        };
        // Down from 29 s to 31 s: every connection the core makes meanwhile is shut at once.
        while started.elapsed() < Duration::from_secs(29) {
            cx.sleep(Duration::from_millis(200)).await;
        }
        let (mut shut, mut down_at) = (0, None);
        down.set(true);
        while started.elapsed() < Duration::from_secs(31) {
            shut += sever(&host, port);
            if down_at.is_none() && !cx.update(|_, cx| model(cx).connections.read(cx).is_connected(daily_gaming()))? {
                down_at = Some(started.elapsed());
            }
            cx.sleep(Duration::from_millis(5)).await;
        }
        down.set(false);
        let down_at = down_at.context("the community never showed as disconnected")?;
        cx.log(format_args!("dropped at {:.2} s ({shut} socket(s) shut by 31 s)", down_at.as_secs_f64()));
        ensure!(cx.update(|_, cx| pending(cx))?, "the bubble went while the community was down: {}", told(started));
        // An ask may go out over a connection that came back for a moment between two
        // shut-downs; the drop then leaves it unanswered and the watchdog waits again (the bubble
        // stayed, above). It never asks over no connection.
        let early: Vec<_> = asks.borrow().iter().map(|(at, connected)| (at.duration_since(started), *connected)).collect();
        ensure!(early.iter().all(|(_, connected)| *connected), "the watchdog asked while the community was down: {early:?}; {}", told(started));
        cx.log(format_args!("asks while it flapped (each over a connection that came back for a moment): {}", early.len()));
        let back = wait_for(&cx, Duration::from_secs(30), "the community to come back", |cx| model(cx).connections.read(cx).is_connected(daily_gaming())).await?;
        let back_at = Duration::from_secs(31) + back;
        let n = nonce.clone();
        wait_for(&cx, Duration::from_secs(30), "the watchdog to withdraw the bubble", move |cx| {
            model(cx).chat.channels.read(cx).get(daily_gaming(), OFF_TOPIC).is_some_and(|s| s.read(cx).bubble(&n).is_none())
        })
        .await?;
        let withdrawn_at = started.elapsed();
        let first_ask = asks.borrow().first().map(|(at, connected)| (at.duration_since(started), *connected)).context("withdrawn without asking the server")?;
        cx.log(format_args!(
            "back at about {:.1} s; the first ask at {:.2} s (connected {}), withdrawn at {:.1} s",
            back_at.as_secs_f64(),
            first_ask.0.as_secs_f64(),
            first_ask.1,
            withdrawn_at.as_secs_f64()
        ));
        let last_ask = asks.borrow().last().map(|(at, connected)| (at.duration_since(started), *connected)).context("no ask")?;
        ensure!(asks.borrow().iter().all(|(_, connected)| *connected), "an ask went out with the community down");
        ensure!(last_ask.0 >= Duration::from_secs(31), "the ask that withdrew it went out at {:?}, while the community flapped: {}", last_ask.0, told(started));
        let toast = cx.update(|_, cx| {
            model(cx).toasts.read(cx).toasts().iter().any(|t| &*t.title == "Message not sent" && t.body.as_deref() == Some("The server didn't confirm it. Your text is back in the message box."))
        })?;
        ensure!(toast, "no \"Message not sent\" toast saying the server didn't confirm it");
        wait_for(&cx, Duration::from_secs(5), "the text back in the box", |cx| composer_of(OFF_TOPIC, cx).is_some_and(|c| !c.read(cx).input().read(cx).value().is_empty())).await?;
        let composer = cx.update(|_, cx| composer_of(OFF_TOPIC, cx))?.context("no composer")?;
        ensure!(value(&cx, &composer)? == text, "the box holds {:?}", value(&cx, &composer)?);
        cx.log("the toast shown, the text back in the box");
        cx.log(format_args!("timeline: {}", told(started)));
        set_value(&cx, &composer, "")?;
        anyhow::Ok(())
    }
    .await;
    cx.update(|_, cx| history.update(cx, |h, _| h.set_sender(real)))?;
    let _ = composer;
    result
}

/// `composer-upload-refused`: a file over the community's attachment limit (a sparse file: no
/// disk used) sent with a small one, uploads capped at 100 KiB/s. The server refuses the big one
/// at its upload's start (413): while the small one still uploads, the bubble's in-flight row for
/// it reads the renderer's "init failed: HTTP 413 Payload Too Large"; then the message posts with
/// the small file alone (as `ChatPanel` sends what is ready), and is deleted.
pub(super) async fn check_upload_refused(cx: TestCx) -> Result<()> {
    use decibell_model::chat::composer::PendingStatus;
    let composer = open(&cx, OFF_TOPIC).await?;
    let dir = TempDir::new("upload-refused")?;
    let tag = tag();
    let big = dir.0.join(format!("{tag}-too-big.bin"));
    let small = dir.0.join(format!("{tag}-small.bin"));
    // 300 MiB: over the stack's 100 MiB limit (and the default).
    std::fs::File::create(&big)?.set_len(300 * 1024 * 1024)?;
    // Several seconds at the cap: the window in which the refused row shows beside it.
    std::fs::write(&small, (0..600 * 1024u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect::<Vec<u8>>())?;
    let was = cx.update(|_, cx| model(cx).settings.read(cx).get().upload_limit_bps)?;
    cx.update(|_, cx| model(cx).settings.update(cx, |s, cx| s.change(|v| v.upload_limit_bps = decibell_attachments::MIN_LIMIT_BPS, cx)))?;
    let text = format!("refused beside {tag}");
    let mut id = 0;
    let result = async {
        cx.update(|_, cx| composer.update(cx, |c, cx| c.attach(vec![UploadSource::Path(small.clone()), UploadSource::Path(big.clone())], cx)))?;
        wait_for(&cx, Duration::from_secs(20), "the two chips", |cx| model(cx).chat.composer.read(cx).for_channel(daily_gaming(), OFF_TOPIC).count() == 2).await?;
        let big_id = cx
            .update(|_, cx| model(cx).chat.composer.read(cx).for_channel(daily_gaming(), OFF_TOPIC).find(|p| p.total_bytes > 200 * 1024 * 1024).map(|p| p.id.clone()))?
            .context("the big chip")?;
        send_with_attachments(&cx, &composer, &text).await?;
        // While the small file uploads: the bubble's row for the big one, refused.
        let b = big_id.clone();
        wait_for(&cx, Duration::from_secs(20), "the refused row in the bubble", move |cx| {
            let m = model(cx);
            let failed = m.chat.composer.read(cx).get(&b).is_some_and(|p| p.status == PendingStatus::Failed);
            let in_bubble = m.chat.channels.read(cx).get(daily_gaming(), OFF_TOPIC).is_some_and(|s| s.read(cx).rows().iter().any(|r| r.pending && r.pending_attachments.contains(&b)));
            failed && in_bubble
        })
        .await?;
        let (error, others) = cx.update(|_, cx| {
            let c = model(cx).chat.composer.read(cx);
            (c.get(&big_id).and_then(|p| p.error.as_ref().map(|e| e.to_string())), c.for_channel(daily_gaming(), OFF_TOPIC).filter(|p| p.id != big_id && !p.status.is_terminal()).count())
        })?;
        cx.log(format_args!("the bubble's row for the 300 MiB file: {error:?} (the small one still uploading: {})", others == 1));
        ensure!(error.as_deref() == Some("init failed: HTTP 413 Payload Too Large"), "the refused row reads {error:?}");
        // The message posts with what was ready: the small file.
        id = echoed(&cx, OFF_TOPIC, &text).await?;
        let posted = id;
        wait_for(&cx, Duration::from_secs(30), "the posted file", move |cx| row(OFF_TOPIC, posted, cx).is_some_and(|m| m.attachments.len() == 1)).await?;
        let name = cx.update(|_, cx| row(OFF_TOPIC, posted, cx).and_then(|m| m.attachments.first().map(|a| a.filename.to_string())))?;
        ensure!(name.as_deref().is_some_and(|n| n.ends_with("-small.bin")), "the message carries {name:?}");
        cx.log("then the message posted with the small file alone");
        anyhow::Ok(())
    }
    .await;
    cx.update(|_, cx| model(cx).settings.update(cx, |s, cx| s.change(|v| v.upload_limit_bps = was, cx)))?;
    if id > 0 {
        delete(&cx, OFF_TOPIC, &[id]).await?;
    }
    result
}

