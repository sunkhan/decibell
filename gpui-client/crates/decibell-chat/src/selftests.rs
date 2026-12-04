//! The chat self-tests: the list driven in a real window (`decibell --selftest chat-history`…).
//! Each opens its own window on the fixture channel and closes it.

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use decibell_harness::{Frames, SelfTest, TestCx};
use decibell_model::regional::Regional;
use decibell_ui::scroll::{ScrollAnimator, ScrollKind};
use decibell_ui::{ActiveTheme as _, FontRole, TitleBar, focus_navigation, outer_window_size, window_frame};
use gpui::{
    AnyView, AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, IntoElement, KeyDownEvent, KeyUpEvent, Keystroke,
    Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, PlatformInput, Point, Render, ScrollDelta,
    ScrollEvent, StyleRefinement, TitlebarOptions, TouchPhase, Window, WindowBounds, WindowDecorations, WindowOptions, div, point,
    prelude::*, px, size,
};

use crate::fixture::Which;
use crate::list::MessageList;
use crate::row::RowPos;
use crate::screens::FixturePane;

pub fn selftests() -> Vec<SelfTest> {
    vec![
        SelfTest { name: "chat-history", about: "a page above, a live message and a page mid-wheel move the row being read 0 px; the bottom follows", run: |cx| Box::pin(history(cx)) },
        SelfTest { name: "chat-switch", about: "leaving a channel and coming back restores its exact position in the first frame", run: |cx| Box::pin(switch(cx)) },
        SelfTest { name: "chat-resize", about: "a width change keeps the row being read where it is", run: |cx| Box::pin(resize(cx)) },
        SelfTest { name: "chat-selection", about: "drag across rows, autoscroll, double / triple click, Shift+click, the copied text, the scroll keys", run: |cx| Box::pin(selection(cx)) },
        SelfTest { name: "chat-scroll-spec", about: "wheel notches and keys through the real element follow docs/wheel-scroll.md's model", run: |cx| Box::pin(scroll_spec(cx)) },
        SelfTest { name: "chat-rows", about: "every row's top and height on both fixture channels (written to $DECIBELL_CHAT_ROWS_DIR for the Electron comparison)", run: |cx| Box::pin(rows(cx)) },
        SelfTest { name: "chat-idle", about: "a channel open and at rest draws no frame for 10 s", run: |cx| Box::pin(idle(cx)) },
        SelfTest {
            name: "chat-geometry",
            about: "the list's geometry in all four themes: at each text size (11–17 px) and at scale factors 1, 1.25, 1.5 and 2 (X11 children with GPUI_X11_SCALE_FACTOR), a live message moves the row being read 0 px and a new last row ends flush with the viewport to the device pixel (B-9); every row's top and height on both fixture channels equal the stored expectation at the default text size, scales 1 and 2, in a 900 x 460 window (B-8, L-9; DECIBELL_BLESS_ROWS=1 writes it)",
            run: |cx| Box::pin(geometry(cx)),
        },
        SelfTest { name: "chat-geometry-child", about: "(chat-geometry's child, at the scale its environment sets)", run: |cx| Box::pin(geometry_child(cx)) },
        SelfTest {
            name: "regional",
            about: "dates, times and counts follow the system's regional settings: the app as children under LC_TIME=de_DE / C, LC_ALL=en_US and the owner's mix, a header time, a day divider and the member count read back",
            run: |cx| Box::pin(regional(cx)),
        },
        SelfTest {
            name: "regional-read",
            about: "(the regional test's child; --screen main-server) prints a header time, a day divider and the member list's count as drawn",
            run: |cx| Box::pin(regional_read(cx)),
        },
        SelfTest { name: "chat-hover", about: "an action's title shows after 500 ms and goes with the pointer; a right click on a message opens no menu; a live last row fades up in 300 ms, then nothing draws", run: |cx| Box::pin(hover(cx)) },
        crate::live::selftest(),
    ]
}

/// What a test window draws: the app's root without the shell and without the toast stack
/// (frame, title bar, cached content): the fixture's model has no core, and the toasts of its
/// failed requests would come and go over the list under test.
struct TestRoot {
    content: AnyView,
}

impl Render for TestRoot {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let content = focus_navigation(div())
            .size_full()
            .flex()
            .flex_col()
            .font_family(theme.font(FontRole::Sans))
            .text_size(px(theme.scaled.text_body))
            .text_color(theme.color_text_primary)
            .child(TitleBar::new("Decibell chat test"))
            .child(div().flex_1().min_h_0().child(self.content.clone().cached(StyleRefinement::default().size_full())));
        window_frame(content, window, cx)
    }
}

pub(crate) struct Harness {
    pub cx: TestCx,
    pub pane: Entity<FixturePane>,
}

impl Harness {
    /// A window like the main one (1280 × 800) on a fixture channel.
    pub fn open(cx: &TestCx, which: Which) -> Result<Harness> {
        Self::open_pages(cx.app(), which, 1)
    }

    pub fn open_pages(app: &gpui::AsyncApp, which: Which, pages: usize) -> Result<Harness> {
        Self::open_pages_sized(app, which, pages, (1280., 800.))
    }

    /// [`Self::open_pages`] in a window whose visible part is `visible` (logical px).
    pub fn open_pages_sized(app: &gpui::AsyncApp, which: Which, pages: usize, visible: (f32, f32)) -> Result<Harness> {
        let (handle, pane) = app.update(|cx| -> Result<(AnyWindowHandle, Entity<FixturePane>)> {
            let bounds = Bounds::centered(None, outer_window_size(size(px(visible.0), px(visible.1))), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                // The app's 800 x 600 minimum, or less for a smaller test window.
                window_min_size: Some(size(px(visible.0.min(800.)), px(visible.1.min(600.)))),
                titlebar: Some(TitlebarOptions { title: Some("Decibell chat test".into()), appears_transparent: true, traffic_light_position: None }),
                window_decorations: Some(WindowDecorations::Client),
                app_id: Some("decibell".into()),
                inactive_frame_interval: None,
                ..Default::default()
            };
            let mut pane = None;
            let window = cx.open_window(options, |_, cx| {
                let view = cx.new(|cx| FixturePane::with_pages(which, pages, cx));
                pane = Some(view.clone());
                cx.new(|_| TestRoot { content: view.into() })
            })?;
            Ok((window.into(), pane.context("no pane")?))
        })?;
        Ok(Harness { cx: TestCx::new(app.clone(), handle), pane })
    }

    pub fn close(&self) {
        let _ = self.cx.update(|window, _| window.remove_window());
    }

    pub fn list(&self) -> Result<Entity<MessageList>> {
        self.cx.update(|_, cx| self.pane.read(cx).list.clone())
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut MessageList, &mut Context<MessageList>) -> R) -> Result<R> {
        let list = self.list()?;
        self.cx.update(|_, cx| list.update(cx, f))
    }

    fn input(&self, event: PlatformInput) -> Result<()> {
        self.cx.update(|window, cx| {
            window.dispatch_event(event, cx);
        })
    }

    fn wheel(&self, lines: f32) -> Result<()> {
        let position = self.center()?;
        self.input(PlatformInput::Scroll(ScrollEvent {
            position,
            delta: ScrollDelta::Lines(point(0., lines)),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: Default::default(),
        }))
    }

    fn center(&self) -> Result<Point<Pixels>> {
        self.with(|list, _| list.bounds().center())
    }

    fn mouse_move(&self, position: Point<Pixels>, pressed: bool) -> Result<()> {
        self.input(PlatformInput::MouseMove(MouseMoveEvent { position, pressed_button: pressed.then_some(MouseButton::Left), modifiers: Modifiers::default() }))
    }

    fn mouse_down(&self, position: Point<Pixels>, click_count: usize, shift: bool) -> Result<()> {
        self.input(PlatformInput::MouseDown(MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers { shift, ..Modifiers::default() },
            click_count,
            first_mouse: false,
        }))
    }

    fn mouse_up(&self, position: Point<Pixels>) -> Result<()> {
        self.input(PlatformInput::MouseUp(MouseUpEvent { button: MouseButton::Left, position, modifiers: Modifiers::default(), click_count: 1 }))
    }

    fn key(&self, keystroke: &'static str) -> Result<()> {
        let keystroke = Keystroke::parse(keystroke)?;
        self.input(PlatformInput::KeyDown(KeyDownEvent { keystroke: keystroke.clone(), is_held: false, prefer_character_input: false, code: gpui::KeyCode::Unknown }))?;
        self.input(PlatformInput::KeyUp(KeyUpEvent { keystroke, code: gpui::KeyCode::Unknown }))
    }

    /// Waits until the list has measured every row and stopped drawing.
    pub async fn rest(&self) -> Result<Frames> {
        for _ in 0..200 {
            let frames = self.cx.settle().await?;
            if self.with(|list, _| list.rows_unmeasured() == 0 && !list.is_animating())? {
                return Ok(frames);
            }
        }
        anyhow::bail!("the list never came to rest")
    }

    /// Scrolls so that the viewport's bottom is `above` px over the content's end, at once.
    fn read_above_bottom(&self, above: f64) -> Result<()> {
        self.with(|list, cx| {
            let (_, max) = list.scroll_range();
            let position = list.scroll_position(cx);
            list.scroll_by_precise(max - above - position, cx);
        })
    }

    /// The first fully visible row and its screen y.
    fn reading(&self) -> Result<(i64, f32)> {
        self.with(|list, _| {
            let ids = list.visible_ids();
            ids.iter().filter_map(|id| Some((*id, list.row_screen_y(*id)?))).find(|(_, y)| *y >= 0.).context("no row on screen")
        })?
    }

    fn live(&self, id: i64, content: &str) -> Result<()> {
        self.cx.update(|_, cx| {
            let source = self.pane.read(cx).source.clone();
            source.live_message(id, content, cx);
        })
    }

    fn y_of(&self, id: i64) -> Result<f32> {
        self.with(|list, _| list.row_screen_y(id))?.with_context(|| format!("row {id} is not in the list"))
    }
}

async fn history(cx: TestCx) -> Result<()> {
    let h = Harness::open(&cx, Which::General)?;
    let result = history_in(&h).await;
    h.close();
    result
}

async fn history_in(h: &Harness) -> Result<()> {
    h.rest().await?;
    ensure!(h.with(|list, _| list.at_bottom())?, "a channel opens at its newest message");

    // Reading 800 px above the bottom: a live message moves nothing.
    h.read_above_bottom(800.)?;
    h.rest().await?;
    let (reading, before) = h.reading()?;
    h.live(20_000, "a live message, 800 px below what is being read")?;
    h.rest().await?;
    let after = h.y_of(reading)?;
    ensure!(after == before, "a live message moved the row being read by {} px", after - before);
    ensure!(!h.with(|list, _| list.at_bottom())?, "reading history is not at the bottom");

    // Further up, into the paging zone; the next page takes 150 ms to arrive.
    h.cx.update(|_, cx| h.pane.read(cx).source.latency.set(Duration::from_millis(150)))?;
    let pages = h.cx.update(|_, cx| h.pane.read(cx).source.pages.get())?;
    let rows = h.with(|list, _| list.row_count())?;
    let (min, _) = h.with(|list, _| list.scroll_range())?;
    h.with(|list, cx| {
        let position = list.scroll_position(cx);
        list.scroll_by_precise(min + 600. - position, cx);
    })?;
    h.cx.sleep(Duration::from_millis(60)).await;
    let (reading, before) = h.reading()?;
    ensure!(h.with(|list, _| list.row_count())? == rows, "the page must not have arrived yet");
    // Nearing the top asked for the page by itself.
    h.rest().await?;
    let (pages_after, rows_after) = (h.cx.update(|_, cx| h.pane.read(cx).source.pages.get())?, h.with(|list, _| list.row_count())?);
    ensure!(pages_after > pages && rows_after > rows, "nearing the top pages by itself ({rows} → {rows_after} rows)");
    let after = h.y_of(reading)?;
    ensure!(after == before, "an older page moved the row being read by {} px", after - before);
    h.cx.log(format_args!("older page ({} rows above): row {reading} stayed at y = {before} px", rows_after - rows));

    // A live message while reading history: nothing moves, and far enough up the pill shows.
    h.cx.update(|_, cx| h.pane.read(cx).source.latency.set(Duration::ZERO))?;
    h.read_above_bottom(1900.)?;
    h.rest().await?;
    let (reading, before) = h.reading()?;
    h.live(20_001, "a live message while reading history")?;
    h.rest().await?;
    let after = h.y_of(reading)?;
    ensure!(after == before, "a live message moved the row being read by {} px", after - before);
    ensure!(h.with(|list, _| list.shows_pill())?, "\"Jump to present\" shows while far above the bottom");
    h.cx.log(format_args!("live message while reading: row {reading} stayed at y = {before} px, the pill is up"));

    // Back to the present; a message arriving there stays flush with the bottom.
    h.with(|list, cx| list.jump_to_present(cx))?;
    h.rest().await?;
    ensure!(h.with(|list, _| list.at_bottom() && !list.shows_pill())?, "jump to present lands at the bottom");
    h.live(20_002, "a live message at the bottom\nwith a second line")?;
    h.rest().await?;
    let flush = h.with(|list, cx| {
        let (_, max) = list.scroll_range();
        let height = f32::from(list.bounds().size.height);
        let bottom = list.row_screen_y(20_002).zip(list.row_height(20_002)).map(|(y, row)| y + row);
        (list.scroll_position(cx) == max, bottom, height)
    })?;
    // The row's height is in 1/64 px; on screen its bottom edge is the viewport's.
    ensure!(flush.0 && flush.1.is_some_and(|bottom| (bottom - flush.2).abs() < 0.5), "a new message at the bottom stays flush: {flush:?}");

    // A page arriving during a wheel animation: the content moves continuously.
    h.cx.update(|_, cx| h.pane.read(cx).source.latency.set(Duration::from_millis(70)))?;
    let (min, _) = h.with(|list, _| list.scroll_range())?;
    h.with(|list, cx| {
        let position = list.scroll_position(cx);
        list.scroll_by_precise(min + 1000. - position, cx);
    })?;
    h.cx.sleep(Duration::from_millis(30)).await;
    let (pages, rows) = (h.cx.update(|_, cx| h.pane.read(cx).source.pages.get())?, h.with(|list, _| list.row_count())?);
    let (reading, start) = h.reading()?;
    let started = Instant::now();
    let mut samples = vec![start];
    let mut notches = 0;
    while started.elapsed() < Duration::from_millis(700) {
        // Four notches up, 60 ms apart (docs/wheel-scroll.md §5.5).
        if notches < 4 && started.elapsed() >= Duration::from_millis(60 * notches) {
            h.wheel(3.)?;
            notches += 1;
        }
        h.cx.sleep(Duration::from_millis(4)).await;
        if let Ok(y) = h.y_of(reading) {
            samples.push(y);
        }
    }
    h.rest().await?;
    let (pages_after, rows_after) = (h.cx.update(|_, cx| h.pane.read(cx).source.pages.get())?, h.with(|list, _| list.row_count())?);
    ensure!(pages_after > pages && rows_after != rows, "the wheel crossed the paging zone and a page arrived mid-animation");
    let end = h.y_of(reading)?;
    // A notch is three wheel lines: 120 px on Linux, 100 px on Windows, as Chromium scrolls there
    // (`kScrollbarPixelsPerLine = 100 / 3` in ui/events/blink/web_input_event_builders_win.cc;
    // docs/wheel-scroll.md §8).
    let travel = (4. * 3. * decibell_ui::scroll::PX_PER_GPUI_LINE).round() as f32;
    ensure!(end - start == travel, "four notches travel exactly {travel} px across the page's arrival, not {}", end - start);
    let steps: Vec<f32> = samples.windows(2).map(|pair| pair[1] - pair[0]).collect();
    let worst = steps.iter().copied().fold(0f32, f32::max);
    ensure!(steps.iter().all(|step| *step >= 0.), "the content never moved backwards while the page arrived");
    ensure!(worst <= 60., "no jump while the page arrived (largest step between samples: {worst} px)");
    h.cx.log(format_args!("page mid-wheel: {travel} px exactly, {} samples, largest step {worst} px, never backwards", samples.len()));
    Ok(())
}

async fn switch(cx: TestCx) -> Result<()> {
    let h = Harness::open(&cx, Which::General)?;
    let result = switch_in(&h).await;
    h.close();
    result
}

async fn switch_in(h: &Harness) -> Result<()> {
    h.rest().await?;
    h.read_above_bottom(1234.5)?;
    h.rest().await?;
    let a = h.cx.update(|_, cx| h.pane.read(cx).source.clone())?;
    let (reading, before) = h.reading()?;
    let saved = h.with(|list, cx| list.position(cx))?;
    let visible = h.with(|list, _| list.visible_ids())?;
    let range_before = h.with(|list, _| list.scroll_range())?;

    // A → B.
    h.cx.update(|_, cx| h.pane.update(cx, |pane, cx| pane.switch(Which::Features, cx)))?;
    h.rest().await?;
    ensure!(h.with(|list, _| list.at_bottom())?, "a channel never visited opens at the bottom");

    // B → A: the very first frame shows A where it was left.
    let frames = h.cx.frames()?;
    h.cx.update(|_, cx| h.pane.update(cx, |pane, cx| pane.remount(a.clone(), cx)))?;
    let mut first = None;
    for _ in 0..200 {
        h.cx.sleep(Duration::from_millis(2)).await;
        if h.cx.frames()?.since(frames).drawn >= 1 {
            first = Some((h.y_of(reading)?, h.with(|list, _| list.visible_ids())?, h.cx.frames()?.since(frames).drawn));
            break;
        }
    }
    let (y, ids, drawn) = first.context("no frame after the switch")?;
    if y != before {
        // Failed so far only on the Windows runner (2026-11-27: y = -391 against 30), where nobody
        // can look: say what the list does next, so the log tells a first frame drawn before the
        // position is restored (it settles on `before`) from a position restored wrongly (it
        // stays), and whether the rows' heights changed across the switch (the scroll range).
        let mut trail = Vec::new();
        for _ in 0..40 {
            h.cx.sleep(Duration::from_millis(10)).await;
            let sample = (h.cx.frames()?.since(frames).drawn, h.y_of(reading).ok(), h.with(|list, _| list.scroll_range())?);
            if trail.last() != Some(&sample) {
                trail.push(sample);
            }
        }
        anyhow::bail!(
            "frame {drawn} after the switch has row {reading} at y = {y}, it was left at {before}; scroll range before the switch {range_before:?}; then (frames drawn, y, scroll range): {trail:?}"
        );
    }
    ensure!(ids == visible, "the same rows are on screen in the first frame");
    h.rest().await?;
    let settled = h.y_of(reading)?;
    ensure!(settled == before, "the position shifted after the first frame ({before} → {settled})");
    let restored = h.with(|list, cx| list.position(cx))?;
    ensure!(restored == saved, "the saved position round-trips: {saved:?} → {restored:?}");
    h.cx.log(format_args!("A → B → A: row {reading} at y = {before} px in the first frame and after; position {saved:?}"));
    Ok(())
}

async fn resize(cx: TestCx) -> Result<()> {
    let h = Harness::open(&cx, Which::General)?;
    let result = resize_in(&h).await;
    h.close();
    result
}

async fn resize_in(h: &Harness) -> Result<()> {
    h.rest().await?;
    h.read_above_bottom(1500.)?;
    h.rest().await?;
    // The anchor is the row the viewport's top edge is in.
    let (anchor, before, width) = h.with(|list, _| {
        let id = list.visible_ids()[0];
        (id, list.row_screen_y(id), f32::from(list.bounds().size.width))
    })?;
    let heights = h.with(|list, _| list.visible_ids().iter().filter_map(|id| list.row_height(*id)).sum::<f32>())?;
    for side in [260., 520., 0.] {
        h.cx.update(|_, cx| h.pane.update(cx, |pane, cx| pane.set_side(side, cx)))?;
        let frames = h.cx.frames()?;
        // The first frame at the new width already has the anchor where it was.
        for _ in 0..200 {
            h.cx.sleep(Duration::from_millis(2)).await;
            if h.cx.frames()?.since(frames).drawn >= 1 {
                break;
            }
        }
        let now = h.with(|list, _| (list.row_screen_y(anchor), f32::from(list.bounds().size.width)))?;
        ensure!(now.0 == before, "the anchor row moved on a width change to {} px: {before:?} → {:?}", now.1, now.0);
        h.rest().await?;
        ensure!(h.with(|list, _| list.row_screen_y(anchor))? == before, "the anchor row moved after the late layouts at side {side}");
        h.cx.log(format_args!("width {} px: row {anchor} stays at y = {before:?}", now.1));
    }
    let again = h.with(|list, _| (f32::from(list.bounds().size.width), list.visible_ids().iter().filter_map(|id| list.row_height(*id)).sum::<f32>()))?;
    ensure!(again == (width, heights), "back at the first width the rows have their first heights again");
    // At the bottom a width change stays at the bottom.
    h.with(|list, cx| list.jump_to_present(cx))?;
    h.rest().await?;
    h.cx.update(|_, cx| h.pane.update(cx, |pane, cx| pane.set_side(300., cx)))?;
    h.rest().await?;
    ensure!(h.with(|list, cx| list.scroll_position(cx) == list.scroll_range().1)?, "a list at the bottom stays there when its width changes");
    Ok(())
}

/// What Chromium's selection copies for whole rows: every block of the row on its own line.
fn expected_copy(list: &MessageList, ids: &[i64], cx: &App) -> String {
    let format = decibell_model::Model::global(cx).settings.read(cx).time_format();
    let today = decibell_model::chat::time::local_day(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64));
    let mut out = crate::row::CopyText::default();
    for id in ids {
        let Some((message, facts)) = list.row(*id) else { continue };
        let name = decibell_common::display_name(Some(decibell_model::ServerId::from_central(1)), message.sender_uid, &message.sender, cx);
        let time = decibell_model::regional::Regional::get().message_stamp(message.timestamp.unwrap_or(0), today, format);
        let header = (!facts.grouped).then_some((name.as_ref(), time.as_str()));
        crate::row::whole_row_copy(header, &message, facts.edited, &mut out);
    }
    out.finish()
}

async fn selection(cx: TestCx) -> Result<()> {
    let h = Harness::open(&cx, Which::General)?;
    let result = selection_in(&h).await;
    h.close();
    result
}

async fn selection_in(h: &Harness) -> Result<()> {
    h.rest().await?;
    h.read_above_bottom(600.)?;
    h.rest().await?;
    let ids = h.with(|list, _| list.visible_ids())?;
    // Rows with text, fully on screen.
    let texts: Vec<i64> = h.with(|list, _| ids.iter().copied().filter(|id| list.body_point(*id, 0.5).is_some() && list.row_screen_y(*id).is_some_and(|y| y > 0.)).collect())?;
    ensure!(texts.len() >= 4, "the fixture shows several text rows");
    let (first, second, last) = (texts[0], texts[1], texts[texts.len() - 2]);

    // A drag from inside one body to inside another selects through the rows between.
    let from = h.with(|list, _| list.body_point(first, 0.25))?.context("no body")?;
    let to = h.with(|list, _| list.body_point(last, 0.75))?.context("no body")?;
    h.mouse_move(from, false)?;
    h.mouse_down(from, 1, false)?;
    h.mouse_move(point(from.x + px(30.), (from.y + to.y) / 2.), true)?;
    h.mouse_move(to, true)?;
    h.mouse_up(to)?;
    h.cx.settle().await?;
    let dragged = h.with(|list, cx| list.selected_text(cx))?.unwrap_or_default();
    let between: Vec<i64> = ids.iter().copied().skip_while(|id| *id != first).skip(1).take_while(|id| *id != last).collect();
    let middle = h.with(|list, cx| expected_copy(list, &between, cx))?;
    ensure!(!middle.is_empty() && dragged.contains(&middle), "a drag copies every row between its ends whole:\n{dragged:?}\nlacks\n{middle:?}");
    h.cx.log(format_args!("drag across {} rows copies {} chars; the rows between are whole", between.len() + 2, dragged.chars().count()));

    // Whole rows, selected by position: the text is exactly the rows as displayed.
    h.with(|list, cx| list.select((first, RowPos::START), (last, RowPos::END), cx))?;
    let whole: Vec<i64> = ids.iter().copied().skip_while(|id| *id != first).take_while(|id| *id != last).chain([last]).collect();
    let (copied, expected) = h.with(|list, cx| (list.selected_text(cx).unwrap_or_default(), expected_copy(list, &whole, cx)))?;
    ensure!(copied == expected, "whole rows copy as displayed:\n{copied:?}\nexpected\n{expected:?}");

    // Ctrl+C copies it (into a cell here: the test leaves the system clipboard alone).
    let copies = h.with(|list, _| list.capture_copies())?;
    h.with(|list, _| list.focus_handle().clone()).and_then(|focus| h.cx.update(|window, cx| focus.focus(window, cx)))?;
    h.key("ctrl-c")?;
    ensure!(copies.borrow().as_deref() == Some(expected.as_str()), "Ctrl+C copies the selection");

    // A click collapses; a double click takes a word, a triple click the paragraph.
    let at = h.with(|list, _| list.body_point(second, 0.5))?.context("no body")?;
    h.mouse_down(at, 1, false)?;
    h.mouse_up(at)?;
    ensure!(!h.with(|list, _| list.has_selection())?, "a click collapses the selection");
    h.mouse_down(at, 2, false)?;
    h.mouse_up(at)?;
    let word = h.with(|list, cx| list.selected_text(cx))?.unwrap_or_default();
    ensure!(!word.is_empty() && !word.contains(char::is_whitespace), "a double click selects one word: {word:?}");
    h.mouse_down(at, 3, false)?;
    h.mouse_up(at)?;
    let paragraph = h.with(|list, cx| list.selected_text(cx))?.unwrap_or_default();
    ensure!(paragraph.len() >= word.len() && paragraph.contains(&word), "a triple click selects the paragraph around the word");

    // Shift+click extends from the anchor.
    h.mouse_down(at, 1, false)?;
    h.mouse_up(at)?;
    h.mouse_down(to, 1, true)?;
    h.mouse_up(to)?;
    let extended = h.with(|list, cx| list.selected_text(cx))?.unwrap_or_default();
    ensure!(extended.contains('\n') && h.with(|list, _| list.has_selection())?, "Shift+click extends the selection across rows");

    // A drag held above the top edge scrolls, and the selection grows with it.
    let position = h.with(|list, cx| list.scroll_position(cx))?;
    let bounds = h.with(|list, _| list.bounds())?;
    h.mouse_down(at, 1, false)?;
    h.mouse_move(point(at.x, bounds.top() - px(40.)), true)?;
    h.cx.sleep(Duration::from_millis(400)).await;
    let (scrolled, grown) = h.with(|list, cx| (position - list.scroll_position(cx), list.selected_text(cx).unwrap_or_default().len()))?;
    h.cx.sleep(Duration::from_millis(200)).await;
    let further = h.with(|list, cx| position - list.scroll_position(cx))?;
    h.mouse_up(point(at.x, bounds.top() - px(40.)))?;
    ensure!(scrolled > 100. && further > scrolled, "a drag past the top edge keeps scrolling ({scrolled:.0} px, then {further:.0} px)");
    ensure!(grown > word.len(), "the selection grows while it autoscrolls");
    h.cx.log(format_args!("autoscroll 40 px past the edge: {scrolled:.0} px in 0.4 s, {further:.0} px in 0.6 s"));
    h.key("escape")?;
    h.rest().await?;

    // The scroll keys (docs/wheel-scroll.md §4).
    h.read_above_bottom(2000.)?;
    h.rest().await?;
    let height = f32::from(bounds.size.height) as f64;
    let before = h.with(|list, cx| list.scroll_position(cx))?;
    h.key("pagedown")?;
    h.rest().await?;
    let paged = h.with(|list, cx| list.scroll_position(cx))? - before;
    ensure!(paged == ScrollAnimator::page_step(height), "Page Down moves {} px, not {paged}", ScrollAnimator::page_step(height));
    h.key("down")?;
    h.rest().await?;
    ensure!(h.with(|list, cx| list.scroll_position(cx))? - before - paged == 40., "Arrow Down moves 40 px");
    h.key("up")?;
    h.key("space")?;
    h.rest().await?;
    ensure!(h.with(|list, cx| list.scroll_position(cx))? - before - paged == 40., "Arrow Up and Space are the composer's: the list does not scroll");
    h.key("end")?;
    h.rest().await?;
    ensure!(h.with(|list, _| list.at_bottom())?, "End goes to the bottom");
    h.key("home")?;
    h.cx.sleep(Duration::from_millis(250)).await;
    ensure!(!h.with(|list, _| list.at_bottom())?, "Home leaves the bottom");
    h.rest().await?;
    Ok(())
}

async fn scroll_spec(cx: TestCx) -> Result<()> {
    let h = Harness::open(&cx, Which::General)?;
    let result = scroll_spec_in(&h).await;
    h.close();
    result
}

/// Feeds `inputs` (ms after the first, px) through the real element and compares every drawn
/// frame with the reference model (`ScrollAnimator`, which the kit checks against the spec's
/// vectors) fed the same inputs at the times the element saw them.
async fn follow(h: &Harness, name: &str, inputs: &[(u64, f64)], kind: ScrollKind) -> Result<()> {
    h.rest().await?;
    // Far from both edges, so no page arrives: 1200 px above the bottom of a long window.
    h.read_above_bottom(1200.)?;
    h.rest().await?;
    // Keys go to the list while it holds the focus (a click on it gives it).
    h.with(|list, _| list.focus_handle().clone()).and_then(|focus| h.cx.update(|window, cx| focus.focus(window, cx)))?;
    let scale = h.cx.update(|window, _| window.scale_factor())? as f64;
    let (min, max) = h.with(|list, _| list.scroll_range())?;
    let start = h.with(|list, cx| list.scroll_position(cx))?;
    let mut reference = ScrollAnimator::new();
    reference.set_max_offset(max - min);
    reference.jump_to(start - min);
    let began = Instant::now();
    let mut next = 0;
    let (mut frames, mut worst) = (0u32, 0f64);
    let mut seen = None;
    while began.elapsed() < Duration::from_millis(inputs.last().map_or(0, |last| last.0) + 450) {
        if next < inputs.len() && began.elapsed() >= Duration::from_millis(inputs[next].0) {
            let delta = inputs[next].1;
            match kind {
                // One notch is 3 GPUI lines (120 px); + is towards the top.
                // Wheel lines for `delta` px: 40 px a line on Linux, 33.3 on Windows (Chromium's steps).
                ScrollKind::Wheel => h.wheel(-(delta / decibell_ui::scroll::PX_PER_GPUI_LINE) as f32)?,
                ScrollKind::Key => h.key(if delta > 100. { "pagedown" } else { "down" })?,
            }
            // The reference gets the input at the instant the element gave it to its animator.
            let at = h.with(|list, _| list.last_input())?.context("the element saw no input")?;
            reference.input(at, delta, kind);
            next += 1;
        }
        h.cx.sleep(Duration::from_millis(2)).await;
        let ((drawn, at), exact) = h.with(|list, _| (list.drawn(), list.drawn_exact()))?;
        if let Some(at) = at.filter(|at| seen != Some(*at)) {
            seen = Some(at);
            let model = min + reference.position(at);
            // The frame's position is the model's at the frame's time (the element saw each
            // input a few µs after the reference: hence a tolerance at all), drawn on a whole
            // device pixel.
            worst = worst.max((exact - model).abs());
            ensure!((drawn - (exact * scale).round() / scale).abs() < 1e-9, "{name}: a frame was not drawn on a device pixel");
            frames += 1;
        }
    }
    h.rest().await?;
    let total: f64 = inputs.iter().map(|input| input.1).sum();
    let travelled = h.with(|list, cx| list.scroll_position(cx))? - start;
    // A wheel event carries lines as `f32`: where a px amount is not a whole number of them in
    // that type (Windows' 33.3 px line: 120 px is 3.6 lines) the sum is off in the seventh digit.
    ensure!((travelled - total).abs() < 1e-3, "{name}: travelled {travelled} px, the inputs add up to {total}");
    ensure!(worst <= 0.001, "{name}: a frame was {worst} px off the model");
    ensure!(frames >= 10, "{name}: only {frames} frames were drawn");
    h.cx.log(format_args!("{name}: {frames} frames on the model's curve (worst {worst:.3} px), {travelled} px in all"));
    Ok(())
}

async fn scroll_spec_in(h: &Harness) -> Result<()> {
    follow(h, "W1 one notch down", &[(0, 120.)], ScrollKind::Wheel).await?;
    follow(h, "W2 one notch up", &[(0, -120.)], ScrollKind::Wheel).await?;
    follow(h, "W3 two notches 60 ms apart", &[(0, 120.), (60, 120.)], ScrollKind::Wheel).await?;
    follow(h, "W4 three notches 30 ms apart", &[(0, 120.), (30, 120.), (60, 120.)], ScrollKind::Wheel).await?;
    follow(h, "W6 reversal", &[(0, 120.), (60, -120.)], ScrollKind::Wheel).await?;
    follow(h, "K1 ArrowDown", &[(0, 40.)], ScrollKind::Key).await?;
    let page = h.with(|list, _| ScrollAnimator::page_step(f32::from(list.bounds().size.height) as f64))?;
    follow(h, "K2 PageDown", &[(0, page)], ScrollKind::Key).await?;
    // A precise delta (a touchpad) is applied as it is, in one frame.
    let before = h.with(|list, cx| list.scroll_position(cx))?;
    let position = h.center()?;
    h.input(PlatformInput::Scroll(ScrollEvent {
        position,
        delta: ScrollDelta::Pixels(point(px(0.), px(37.))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: Default::default(),
    }))?;
    ensure!(h.with(|list, cx| (list.scroll_position(cx), list.is_animating()))? == (before - 37., false), "a precise delta moves at once, unanimated");
    Ok(())
}

async fn hover(cx: TestCx) -> Result<()> {
    let h = Harness::open(&cx, Which::General)?;
    let result = hover_in(&h).await;
    h.close();
    result
}

async fn hover_in(h: &Harness) -> Result<()> {
    h.rest().await?;
    // A row on screen that can be replied to: hover it, then its Reply button.
    let id = h.with(|list, _| list.visible_ids().into_iter().rev().find(|id| *id > 0 && list.body_point(*id, 0.5).is_some()))?.context("a row with text on screen")?;
    h.mouse_move(h.with(|list, _| list.body_point(id, 0.5))?.context("its body")?, false)?;
    h.rest().await?;
    let reply = h.with(|list, cx| list.action_point(id, crate::row::RowAction::Reply, cx))?.context("the Reply action")?;
    h.mouse_move(reply, false)?;
    let started = Instant::now();
    h.cx.sleep(Duration::from_millis(350)).await;
    ensure!(h.with(|list, _| list.tooltip())?.is_none(), "the tooltip waits its delay");
    let mut shown = None;
    while started.elapsed() < Duration::from_secs(2) {
        if let Some(label) = h.with(|list, _| list.tooltip())? {
            shown = Some((label, started.elapsed()));
            break;
        }
        h.cx.sleep(Duration::from_millis(10)).await;
    }
    let (label, after) = shown.context("no tooltip on the Reply action")?;
    ensure!(label.as_ref() == "Reply" && after >= Duration::from_millis(480), "the Reply action's title, after 500 ms: {label:?} after {after:?}");
    h.cx.log(format_args!("\"{label}\" after {} ms", after.as_millis()));
    // The pointer back on the body: the tooltip goes.
    h.mouse_move(h.with(|list, _| list.body_point(id, 0.5))?.context("its body")?, false)?;
    h.rest().await?;
    ensure!(h.with(|list, _| list.tooltip())?.is_none(), "the tooltip goes with the pointer");

    // A right click on the text: no menu of the list's own (the renderer has none).
    let body = h.with(|list, _| list.body_point(id, 0.5))?.context("its body")?;
    h.input(PlatformInput::MouseDown(MouseDownEvent { button: MouseButton::Right, position: body, modifiers: Modifiers::default(), click_count: 1, first_mouse: false }))?;
    h.input(PlatformInput::MouseUp(MouseUpEvent { button: MouseButton::Right, position: body, modifiers: Modifiers::default(), click_count: 1 }))?;
    h.rest().await?;
    let menu = h.cx.update(|_, cx| decibell_model::Model::global(cx).overlays.read(cx).context_menu.is_some())?;
    ensure!(!menu, "a right click on a message's text opens no menu");

    // A message arriving at the bottom fades up, and then nothing draws.
    h.with(|list, cx| list.jump_to_present(cx))?;
    h.rest().await?;
    h.mouse_move(point(px(1.), px(1.)), false)?;
    h.rest().await?;
    let before = h.cx.frames()?;
    h.live(30_000, "a live message at the bottom fades up")?;
    h.cx.sleep(Duration::from_millis(60)).await;
    ensure!(h.with(|list, cx| list.fading(cx))? == Some(30_000), "the new last row fades up");
    h.cx.sleep(Duration::from_millis(400)).await;
    ensure!(h.with(|list, cx| list.fading(cx))?.is_none(), "the entrance ends");
    let during = h.cx.frames()?.since(before);
    h.rest().await?;
    let settled = h.cx.frames()?;
    h.cx.sleep(Duration::from_secs(1)).await;
    let after = h.cx.frames()?.since(settled);
    h.cx.log(format_args!("the entrance: {} frames drawn; then {} in 1 s", during.drawn, after.drawn));
    ensure!(during.drawn >= 3 && after.drawn == 0, "the entrance draws while it runs, then nothing ({} then {})", during.drawn, after.drawn);
    Ok(())
}

async fn idle(cx: TestCx) -> Result<()> {
    let h = Harness::open(&cx, Which::General)?;
    let result = idle_in(&h).await;
    h.close();
    result
}

async fn idle_in(h: &Harness) -> Result<()> {
    let center = h.center()?;
    // The pointer rests over a row (its hover state is settled too).
    h.mouse_move(center, false)?;
    h.rest().await?;
    // The fixture's model has no core: its requests for the rows' senders (roster lookups,
    // pictures) fail and are given up on within a few seconds, each end a notify. Past those.
    h.cx.sleep(Duration::from_secs(6)).await;
    // The desktop is shared: another window opening or the real pointer crossing ours redraws
    // the title bar. Up to three windows of 10 s; one of them must be silent (the kit's
    // `assert_idle` does the same).
    let mut during = Frames { drawn: u64::MAX, presented: u64::MAX };
    for attempt in 1..=3 {
        let before = h.rest().await?;
        h.cx.sleep(Duration::from_secs(10)).await;
        during = h.cx.frames()?.since(before);
        if during.drawn == 0 && during.presented == 0 {
            break;
        }
        h.cx.log(format_args!("attempt {attempt}: {} drawn, {} presented in 10 s", during.drawn, during.presented));
    }
    ensure!(during.drawn == 0 && during.presented == 0, "an open channel at rest drew {} and presented {} frames in 10 s", during.drawn, during.presented);
    // A pointer move inside the same row costs nothing; into another row, one frame.
    let frames = h.cx.frames()?;
    for step in 0..20 {
        h.mouse_move(point(center.x + px(step as f32 * 3.), center.y), false)?;
    }
    h.cx.sleep(Duration::from_millis(100)).await;
    let same_row = h.cx.frames()?.since(frames).drawn;
    let frames = h.cx.frames()?;
    let started = Instant::now();
    for step in 0..40 {
        h.mouse_move(point(center.x, center.y - px(150.) + px(step as f32 * 7.5)), false)?;
    }
    let per_move = started.elapsed().as_secs_f64() * 1e6 / 40.;
    h.cx.sleep(Duration::from_millis(150)).await;
    let across = h.cx.frames()?.since(frames).drawn;
    h.cx.log(format_args!("0 frames in 10 s; 20 moves inside one target: {same_row} frames; 40 moves across 300 px of rows: {across} frames, {per_move:.1} µs per move"));
    ensure!(same_row <= 2, "moving inside one row's text redraws nothing ({same_row} frames)");
    Ok(())
}

/// Dumps (id, top, height) of every row of both fixture channels as the list lays them out in a
/// 1280 px window: `tools/electron-captures/chat-rows.mjs` compares them with the Electron
/// client's `offsetTop`s for the same fixture.
///
/// The regional formats are pinned to en-US for the run (the Electron capture's run.sh pins
/// en-US too): the header times then read the same in both clients.
async fn rows(cx: TestCx) -> Result<()> {
    let before = Regional::pin(Some(Regional::en_us()));
    let result = rows_in(&cx).await;
    Regional::pin(before);
    result
}

async fn rows_in(cx: &TestCx) -> Result<()> {
    for (name, which) in [("chat-fixture", Which::General), ("chat-features", Which::Features)] {
        let h = Harness::open_pages(cx.app(), which, 3)?;
        let dump = async {
            h.rest().await?;
            let (width, height) = h.with(|list, _| (f32::from(list.bounds().size.width), f32::from(list.bounds().size.height)))?;
            let rows = h.with(|list, cx| list.row_tops(cx))?;
            anyhow::Ok((width, height, rows))
        }
        .await;
        h.close();
        let (width, height, rows) = dump?;
        let total: f64 = rows.iter().map(|row| row.2 as f64).sum();
        cx.log(format_args!("{name}: {} rows, {total} px, list {width} × {height}", rows.len()));
        ensure!(!rows.is_empty(), "{name} has rows");
        if let Some(dir) = std::env::var_os("DECIBELL_CHAT_ROWS_DIR") {
            let json = serde_json::json!({
                "list": { "width": width, "height": height },
                "rows": rows.iter().map(|(id, top, height)| serde_json::json!({ "id": id, "top": top, "height": height })).collect::<Vec<_>>(),
            });
            std::fs::write(std::path::Path::new(&dir).join(format!("{name}-rows.json")), serde_json::to_vec_pretty(&json)?)?;
        }
    }
    Ok(())
}

// ── Geometry across themes, text sizes and scales (audit 2, B-8 and B-9) ──────────────────────

/// Where the stored row geometry lives (read at run time from the source tree, written by a
/// blessing run).
fn geometry_file() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/row-geometry.json")
}

/// The size (logical px, the frame's visible part) of the windows whose rows are compared with the
/// stored ones. Small enough that the window gets it at scale 2 on a 1920 x 1080 screen (1880 x
/// 1000 device px with the frame's inset): a window the screen can't hold is shrunk by the window
/// manager to the output it lands on, and the rows' pictures follow the list's height
/// (`media::max_image_height`, 16·√h), so the stored rows held only on the monitor they were made
/// on (audit 2, L-9: asked 800 px tall at scale 2, the window was 540 on the 1080p output when the
/// rows were stored and 720 on the 1440p one later: every row with a picture 15 px taller).
const GEOMETRY_WINDOW: (f32, f32) = (900., 460.);

/// How one fixture's rows in one theme differ from the stored ones, classified: rows whose height
/// changed (by how much), rows that only moved with the heights above them, and anything else.
#[derive(Default)]
struct RowsDiff {
    /// (id, kind, height now − stored).
    heights: Vec<(i64, String, f64)>,
    /// Rows whose top differs by exactly the height changes above them.
    moved_with: usize,
    /// Anything else: (id, kind, top now − expected after the height changes above, other id).
    other: Vec<(i64, String, f64, i64)>,
    /// The height changes above the current row.
    above: f64,
}

impl RowsDiff {
    #[allow(clippy::too_many_arguments)]
    fn row(&mut self, id: i64, eid: i64, kind: &str, top: f64, etop: f64, height: f64, eheight: f64) {
        let dtop = top - etop;
        if id != eid || (dtop - self.above).abs() > 1e-3 {
            self.other.push((id, kind.to_string(), dtop - self.above, eid));
        } else if dtop != 0. {
            self.moved_with += 1;
        }
        let dheight = height - eheight;
        if dheight != 0. {
            self.heights.push((id, kind.to_string(), dheight));
            self.above += dheight;
        }
    }

    fn summary(&self, key: &str) -> Option<String> {
        if self.heights.is_empty() && self.other.is_empty() {
            return None;
        }
        let heights: Vec<String> = self.heights.iter().map(|(id, kind, d)| format!("row {id} ({kind}) {d:+} px")).collect();
        let other: Vec<String> = self.other.iter().map(|(id, kind, d, eid)| format!("row {id} ({kind}, stored {eid}) top {d:+} px")).collect();
        Some(format!(
            "{key}: heights changed: [{}]; {} rows below moved with them; other differences: [{}]",
            heights.join(", "),
            self.moved_with,
            other.join(", ")
        ))
    }
}

/// The scale factors the children run at: GPUI's X11 backend takes `GPUI_X11_SCALE_FACTOR`.
const GEOMETRY_SCALES: [&str; 4] = ["1", "1.25", "1.5", "2"];

async fn geometry(cx: TestCx) -> Result<()> {
    if !cfg!(target_os = "linux") {
        cx.log("SKIP: the scale factor is set through GPUI's X11 backend (Linux)");
        return Ok(());
    }
    if std::env::var_os("DISPLAY").is_none_or(|d| d.is_empty()) {
        cx.log("SKIP: no X display (an X server or XWayland sets the scale factor the children run at)");
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    for scale in GEOMETRY_SCALES {
        let profile = std::env::temp_dir().join(format!("decibell-geometry-{}-{scale}", std::process::id()));
        let _ = std::fs::remove_dir_all(&profile);
        std::fs::create_dir_all(&profile)?;
        let mut command = std::process::Command::new(&exe);
        command
            .args(["--selftest", "chat-geometry-child"])
            .env("WAYLAND_DISPLAY", "")
            .env("GPUI_X11_SCALE_FACTOR", scale)
            .env("DECIBELL_USER_DATA_DIR", &profile)
            .env_remove("DECIBELL_PERF");
        let started = Instant::now();
        let output = cx.app().background_executor().spawn(async move { command.output() }).await.context("starting the app")?;
        let _ = std::fs::remove_dir_all(&profile);
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines().filter(|l| !l.starts_with("selftest:")) {
            cx.log(format_args!("│ {line}"));
        }
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            for line in stderr.lines().rev().take(12).collect::<Vec<_>>().into_iter().rev() {
                cx.log(format_args!("│ stderr: {line}"));
            }
            anyhow::bail!("scale {scale}: the child failed ({}, after {:.1} s)", output.status, started.elapsed().as_secs_f64());
        }
        cx.log(format_args!("scale {scale}: passed in {:.1} s", started.elapsed().as_secs_f64()));
    }
    Ok(())
}

/// A row's kind, for the stored expectations and the report: what decides its height.
fn row_kind(message: &decibell_model::chat::Message, grouped: bool) -> String {
    let mut kind = vec![if grouped { "grouped" } else { "header" }];
    if message.reply.is_some() {
        kind.push("reply");
    }
    let content: &str = &message.content;
    if content.contains("```") {
        kind.push("code");
    }
    if content.contains("$$") || content.contains("\\(") {
        kind.push("math");
    }
    if content.contains('\n') {
        kind.push("multiline");
    }
    if !message.attachments.is_empty() {
        kind.push("attachments");
    }
    if content.is_empty() {
        kind.push("empty");
    }
    kind.join("+")
}

async fn geometry_child(cx: TestCx) -> Result<()> {
    let want: f32 = std::env::var("GPUI_X11_SCALE_FACTOR").ok().and_then(|s| s.parse().ok()).unwrap_or(1.);
    let bless = std::env::var_os("DECIBELL_BLESS_ROWS").is_some();
    let stored: serde_json::Value = match std::fs::read(geometry_file()) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(_) if bless => serde_json::json!({}),
        Err(e) => return Err(e).with_context(|| format!("reading {}", geometry_file().display())),
    };
    let original = cx.update(|_, cx| (cx.theme().id, cx.theme().text_size(), cx.theme().row_scale()))?;
    let result = geometry_in(&cx, want, bless, stored).await;
    cx.update(|_, cx| {
        decibell_ui::Theme::set(cx, original.0);
        decibell_ui::Theme::set_scale(cx, original.1, original.2);
    })?;
    let blessed = result?;
    if let Some(blessed) = blessed {
        let path = geometry_file();
        // Children of other scales add theirs: merge into what is there.
        let mut all: serde_json::Value = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| serde_json::json!({}));
        for (key, value) in blessed.as_object().into_iter().flatten() {
            all[key] = value.clone();
        }
        std::fs::create_dir_all(path.parent().context("a directory")?)?;
        std::fs::write(&path, serde_json::to_vec_pretty(&all)?)?;
        cx.log(format_args!("wrote {}", path.display()));
    }
    Ok(())
}

/// Runs both checks at the window's scale; returns what a blessing run measured.
async fn geometry_in(cx: &TestCx, want: f32, bless: bool, stored: serde_json::Value) -> Result<Option<serde_json::Value>> {
    use decibell_theme::ThemeId;
    use decibell_ui::Theme;
    let sizes: Vec<f32> = (0..=12).map(|i| 11. + 0.5 * i as f32).collect();
    let default_size = decibell_theme::DEFAULT_TEXT_SIZE_PX;
    let row_scale = cx.update(|_, cx| cx.theme().row_scale())?;
    let mut failures: Vec<String> = Vec::new();
    // What a failure of the stored rows comes to, per fixture and theme (printed whole).
    let mut summaries: Vec<String> = Vec::new();
    let mut blessed = serde_json::json!({});
    let mut checked_rows = 0usize;

    // B-8: every row's top and height, fresh lists (no live message), default text size.
    let integer = want.fract() == 0.;
    if integer {
        for (fixture, which) in [("chat-fixture", Which::General), ("chat-features", Which::Features)] {
            let h = Harness::open_pages_sized(cx.app(), which, 3, GEOMETRY_WINDOW)?;
            let run = async {
                let scale = h.cx.update(|window, _| window.scale_factor())?;
                ensure!(scale == want, "the window's scale factor is {scale}, GPUI_X11_SCALE_FACTOR asked for {want}");
                // The rows follow the list's size (their pictures its height): the list must be the
                // one the stored rows were made in, not one the window manager shrank.
                h.rest().await?;
                let (viewport, list) = h.cx.update(|window, _| window.viewport_size())
                    .and_then(|v| h.with(|list, _| (v, list.bounds().size)))?;
                let list = (f32::from(list.width), f32::from(list.height));
                cx.log(format_args!(
                    "{fixture} at scale {want}: window {} x {} (its visible part asked {} x {}), the list {} x {}",
                    f32::from(viewport.width),
                    f32::from(viewport.height),
                    GEOMETRY_WINDOW.0,
                    GEOMETRY_WINDOW.1,
                    list.0,
                    list.1
                ));
                let list_key = format!("{fixture}/scale-{want}/list");
                if bless {
                    blessed[&list_key] = serde_json::json!([list.0, list.1]);
                } else {
                    let stored_list = stored[&list_key].as_array().map(|a| (a[0].as_f64().unwrap_or(0.) as f32, a[1].as_f64().unwrap_or(0.) as f32));
                    ensure!(
                        stored_list == Some(list),
                        "{fixture} at scale {want}: the list is {} x {}, the stored rows were made in one of {:?}: the window isn't the size asked (a screen that can't hold it at this scale shrinks it; 1920 x 1080 holds it at scale 2)",
                        list.0,
                        list.1,
                        stored_list
                    );
                }
                for theme in ThemeId::ALL {
                    h.cx.update(|_, cx| {
                        Theme::set(cx, theme);
                        Theme::set_scale(cx, default_size, row_scale);
                    })?;
                    h.rest().await?;
                    let rows = h.with(|list, cx| {
                        let tops = list.row_tops(cx);
                        tops.into_iter()
                            .map(|(id, top, height)| {
                                let kind = list.row(id).map(|(m, f)| row_kind(&m, f.grouped)).unwrap_or_default();
                                (id, top, height, kind)
                            })
                            .collect::<Vec<_>>()
                    })?;
                    let key = format!("{fixture}/{}/scale-{want}", theme.as_str());
                    if bless {
                        blessed[&key] = serde_json::json!(rows.iter().map(|(id, top, height, kind)| serde_json::json!({ "id": id, "top": top, "height": height, "kind": kind })).collect::<Vec<_>>());
                        continue;
                    }
                    let Some(expected) = stored[&key].as_array() else {
                        failures.push(format!("{key}: no stored expectation (bless with DECIBELL_BLESS_ROWS=1)"));
                        continue;
                    };
                    if expected.len() != rows.len() {
                        failures.push(format!("{key}: {} rows, {} expected", rows.len(), expected.len()));
                    }
                    let mut diff = RowsDiff::default();
                    for ((id, top, height, kind), e) in rows.iter().zip(expected) {
                        let (eid, etop, eheight) = (e["id"].as_i64().unwrap_or(-1), e["top"].as_f64().unwrap_or(f64::NAN), e["height"].as_f64().unwrap_or(f64::NAN));
                        if *id != eid || *top != etop || *height as f64 != eheight {
                            failures.push(format!("{key}: row {id} ({kind}) top {top} height {height}, expected row {eid} top {etop} height {eheight}"));
                        }
                        diff.row(*id, eid, kind, *top as f64, etop, *height as f64, eheight);
                        checked_rows += 1;
                    }
                    if let Some(summary) = diff.summary(&key) {
                        summaries.push(summary);
                    }
                }
                anyhow::Ok(())
            }
            .await;
            h.close();
            run?;
        }
    }

    // B-9: the 0 px rule and the flush bottom, every theme and text size.
    let mut combos = 0usize;
    let h = Harness::open_pages(cx.app(), Which::General, 3)?;
    let run = async {
        let scale = h.cx.update(|window, _| window.scale_factor())?;
        ensure!(scale == want, "the window's scale factor is {scale}, GPUI_X11_SCALE_FACTOR asked for {want}");
        let mut next = 40_000i64;
        for theme in ThemeId::ALL {
            for size in &sizes {
                h.cx.update(|_, cx| {
                    Theme::set(cx, theme);
                    Theme::set_scale(cx, *size, row_scale);
                })?;
                h.rest().await?;
                let name = format!("{} {size} px at {want}", theme.as_str());
                // A live message 800 px below the row being read moves it 0 px.
                h.read_above_bottom(800.)?;
                h.rest().await?;
                let (reading, before) = h.reading()?;
                next += 1;
                h.live(next, "geometry: a live message below the row being read")?;
                h.rest().await?;
                let after = h.y_of(reading)?;
                if after != before {
                    failures.push(format!("{name}: a live message moved row {reading} by {} px", after - before));
                }
                // At the bottom, a new last row (two lines) ends on the viewport's last device pixel.
                h.with(|list, cx| list.jump_to_present(cx))?;
                h.rest().await?;
                next += 1;
                let id = next;
                h.live(id, "geometry: a live message at the bottom\nwith a second line")?;
                h.rest().await?;
                let (at_bottom, top, height, view) = h.with(|list, _| (list.at_bottom(), list.row_screen_y(id), list.row_height(id), f32::from(list.bounds().size.height)))?;
                match (top, height) {
                    (Some(top), Some(height)) => {
                        // Rows are 1/64 px tall, not whole device pixels: the snap puts the last
                        // row's bottom within half a device pixel of the viewport's (exactly half
                        // when it falls on the boundary), never the whole pixel of the 2026-12-02 flaw.
                        let gap = (top + height - view) * scale;
                        if !at_bottom || gap.abs() > 0.5 + 1e-3 {
                            failures.push(format!("{name}: the new last row ends {gap:+.3} device px from the viewport's bottom (at bottom: {at_bottom})"));
                        }
                    }
                    _ => failures.push(format!("{name}: the new last row isn't drawn")),
                }
                combos += 1;
            }
        }
        anyhow::Ok(())
    }
    .await;
    h.close();
    run?;
    cx.log(format_args!(
        "scale {want}: 0 px rule and flush bottom in {combos} theme × text-size cases{}",
        if integer { format!("; {checked_rows} row geometries against the stored ones") } else { String::new() }
    ));
    for summary in &summaries {
        cx.log(format_args!("  {summary}"));
    }
    for failure in failures.iter().take(40) {
        cx.log(format_args!("  {failure}"));
    }
    ensure!(failures.is_empty(), "{} geometry failures at scale {want}", failures.len());
    Ok(bless.then_some(blessed))
}

// ── Regional formats ─────────────────────────────────────────────────────────────────────────

/// One environment the `regional` test starts the app under, and what it must draw there.
struct RegionalCase {
    name: &'static str,
    env: &'static [(&'static str, &'static str)],
    /// The header time of a message at that local time (not today or yesterday).
    stamp: fn(&decibell_model::regional::LocalTime) -> String,
    day_first: bool,
    online: &'static str,
    /// A 12-hour clock ("2:32 PM"); else "14:32".
    hour12: bool,
}

/// Starts the app as a child (`--screen main-server --selftest regional-read`) under each case's
/// locale variables (LC_ALL, LC_TIME, LC_NUMERIC and LANG replaced, the rest of the environment
/// kept) and checks what the child drew: a header time and a day divider of the chat fixture, the
/// member list's count after the roster said 1,234 online. Expectations are written here by hand
/// from glibc's data for each locale.
async fn regional(cx: TestCx) -> Result<()> {
    use decibell_model::regional::LocalTime;
    if !cfg!(target_os = "linux") {
        // The cases below set `LC_*` for a child and expect glibc's formats. Windows takes the
        // formats from the user's regional settings, which a test must not change: what it
        // reads there is `regional-read`'s to print and the owner's to compare
        // (docs/windows-owner-checks.md).
        cx.log("SKIPPED: drives the C library's locale environment (Linux); run regional-read to see what this system gives");
        return Ok(());
    }
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    fn de(t: &LocalTime) -> String {
        format!("{:02}.{:02}.{}, at {:02}:{:02}", t.date.day, t.date.month, t.date.year, t.hour, t.minute)
    }
    fn neutral(t: &LocalTime) -> String {
        format!("{} {} {}, at {:02}:{:02}", t.date.day, MONTHS[t.date.month as usize - 1], t.date.year, t.hour, t.minute)
    }
    fn en_us(t: &LocalTime) -> String {
        let hour = if t.hour.is_multiple_of(12) { 12 } else { t.hour % 12 };
        format!("{:02}/{:02}/{}, at {hour}:{:02} {}", t.date.month, t.date.day, t.date.year, t.minute, if t.hour < 12 { "AM" } else { "PM" })
    }
    let cases = [
        RegionalCase { name: "LC_TIME=de_DE.UTF-8", env: &[("LANG", "en_US.UTF-8"), ("LC_TIME", "de_DE.UTF-8"), ("LC_NUMERIC", "de_DE.UTF-8")], stamp: de, day_first: true, online: "ONLINE — 1.234", hour12: false },
        RegionalCase { name: "LC_TIME=C", env: &[("LANG", "en_US.UTF-8"), ("LC_TIME", "C"), ("LC_NUMERIC", "C")], stamp: neutral, day_first: true, online: "ONLINE — 1234", hour12: false },
        RegionalCase { name: "LC_ALL=en_US.UTF-8", env: &[("LC_ALL", "en_US.UTF-8")], stamp: en_us, day_first: false, online: "ONLINE — 1,234", hour12: true },
        RegionalCase {
            name: "the owner's: LANG=en_US.UTF-8 LC_TIME=C LC_NUMERIC=de_DE.UTF-8",
            env: &[("LANG", "en_US.UTF-8"), ("LC_TIME", "C"), ("LC_NUMERIC", "de_DE.UTF-8")],
            stamp: neutral,
            day_first: true,
            online: "ONLINE — 1.234",
            hour12: false,
        },
    ];
    // The per-row cost in this (release) build: the header time of a message from last week, as a
    // list lays out a row (the zone conversion through chrono's `Local`, then the formatting).
    {
        use std::hint::black_box;
        let regional = Regional::get();
        let base = 1_794_072_600i64;
        let today = decibell_model::chat::time::local_day(base);
        let n = 1_000_000;
        let started = Instant::now();
        let mut bytes = 0usize;
        for i in 0..n {
            bytes += black_box(regional.message_stamp(black_box(base - 6 * 86_400 - i % 50_000), today, decibell_model::stores::settings::TimeFormat::Auto)).len();
        }
        let stamp = started.elapsed().as_nanos() as f64 / n as f64;
        let at = decibell_model::regional::local(base - 6 * 86_400).context("a local time")?;
        let day = decibell_model::regional::Date::from_day_number(today).context("today")?;
        let started = Instant::now();
        for _ in 0..n {
            bytes += black_box(regional.message_stamp_at(black_box(at), day, decibell_model::stores::settings::TimeFormat::Auto)).len();
        }
        let format = started.elapsed().as_nanos() as f64 / n as f64;
        let started = Instant::now();
        for i in 0..n {
            bytes += black_box(regional.group(black_box(1_000 + i as u64))).len();
        }
        let group = started.elapsed().as_nanos() as f64 / n as f64;
        cx.log(format_args!("cost per call: message_stamp {stamp:.0} ns (formatting alone {format:.0} ns, the rest is chrono's zone conversion); group {group:.0} ns [{bytes}]"));
        ensure!(stamp < 2_000., "message_stamp costs {stamp:.0} ns a call");
    }
    let exe = std::env::current_exe()?;
    for case in &cases {
        let mut command = std::process::Command::new(&exe);
        // `regional-read-crates` is the app's: the labels of the crates this one can't reach.
        command.args(["--screen", "main-server", "--selftest", "regional-read,regional-read-crates"]);
        for name in ["LC_ALL", "LC_TIME", "LC_NUMERIC", "LANG"] {
            command.env_remove(name);
        }
        command.envs(case.env.iter().copied()).env("DECIBELL_TEST_PROBES", "1").env_remove("DECIBELL_PERF");
        let output = cx.app().background_executor().spawn(async move { command.output() }).await.context("starting the app")?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("{}: the child failed ({}):\n{stdout}\n{stderr}", case.name, output.status);
        }
        let line = |key: &str| stdout.lines().find_map(|l| l.strip_prefix("regional-read: ")?.strip_prefix(key)?.strip_prefix(' ').map(str::to_string));
        let timed = |key: &str| -> Result<(LocalTime, String)> {
            let text = line(key).with_context(|| format!("{}: the child printed no {key}:\n{stdout}", case.name))?;
            let (secs, shown) = text.split_once(' ').context("a time and a text")?;
            let secs: i64 = secs.parse()?;
            Ok((decibell_model::regional::local(secs).context("a local time")?, shown.to_string()))
        };
        let (at, stamp) = timed("stamp")?;
        let expected = (case.stamp)(&at);
        ensure!(stamp == expected, "{}: the header time reads {stamp:?}, expected {expected:?}", case.name);
        let (day, divider) = timed("divider")?;
        let weekday = decibell_model::regional::weekday_name(day.date.weekday());
        let month = decibell_model::regional::month_name(day.date.month);
        let expected = if case.day_first {
            format!("{weekday}, {} {month} {}", day.date.day, day.date.year)
        } else {
            format!("{weekday}, {month} {}, {}", day.date.day, day.date.year)
        };
        ensure!(divider == expected, "{}: the day divider reads {divider:?}, expected {expected:?}", case.name);
        let online = line("members").with_context(|| format!("{}: the child printed no member count:\n{stdout}", case.name))?;
        ensure!(online == case.online, "{}: the member list's header reads {online:?}, expected {:?}", case.name, case.online);
        cx.log(format_args!("{}: {stamp:?} · {divider:?} · {online:?}", case.name));
        if let Some(late) = line("late") {
            cx.log(format_args!("    ({}: {late})", case.name));
        }

        // One label of each crate that draws a date, a time or a count, 40 days ago.
        let clock = |t: &LocalTime| {
            if case.hour12 {
                let hour = if t.hour.is_multiple_of(12) { 12 } else { t.hour % 12 };
                format!("{hour}:{:02} {}", t.minute, if t.hour < 12 { "AM" } else { "PM" })
            } else {
                format!("{:02}:{:02}", t.hour, t.minute)
            }
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64;
        let today = decibell_model::regional::local(now).context("today")?;
        let (at, audit) = timed("audit")?;
        let (day, year) = (at.date.day, at.date.year);
        let (long, short) = (decibell_model::regional::month_name(at.date.month), MONTHS[at.date.month as usize - 1]);
        let expected = match (case.day_first, year == today.date.year) {
            (true, true) => format!("{day} {long}"),
            (true, false) => format!("{day} {long} {year}"),
            (false, true) => format!("{long} {day}"),
            (false, false) => format!("{long} {day}, {year}"),
        };
        ensure!(audit == expected, "{}: the audit log's day heading reads {audit:?}, expected {expected:?}", case.name);
        let (_, ago) = timed("ago")?;
        let expected = if case.day_first { format!("{day} {short}") } else { format!("{short} {day}") };
        ensure!(ago == expected, "{}: the Transfers panel's time reads {ago:?}, expected {expected:?}", case.name);
        let (_, viewer) = timed("viewer")?;
        let expected = (case.stamp)(&at);
        ensure!(viewer == expected, "{}: the viewer's posted line reads {viewer:?}, expected {expected:?}", case.name);
        let (_, invite) = timed("invite")?;
        let expected = format!("{} members", case.online.trim_start_matches("ONLINE — "));
        ensure!(invite == expected, "{}: the invite card reads {invite:?}, expected {expected:?}", case.name);
        let (_, search) = timed("search")?;
        let medium = if case.day_first { format!("{day} {short} {year}") } else { format!("{short} {day}, {year}") };
        let expected = format!("{medium} at {}", clock(&at));
        ensure!(search == expected, "{}: the search result's time reads {search:?}, expected {expected:?}", case.name);
        cx.log(format_args!("{}: audit {audit:?} · transfers {ago:?} · viewer {viewer:?} · invite {invite:?} · search {search:?}", case.name));
    }
    Ok(())
}

/// The child of [`regional`]: what this process draws under its environment. The chat fixture's
/// newest header time and a day divider (built from the rows the list lays out), then, when the
/// window shows the shell's fixture (`--screen main-server`, probes on), the member list's Online
/// header after the roster says 1,234 online.
async fn regional_read(cx: TestCx) -> Result<()> {
    cx.log(format_args!("regional formats: {}", Regional::get().origin()));
    let h = Harness::open(&cx, Which::Features)?;
    let read = async {
        h.rest().await?;
        let ids = h.with(|list, _| list.row_ids())?;
        let (mut stamp, mut divider) = (None, None);
        for id in ids.iter().rev() {
            let Some((message, facts)) = h.with(|list, _| list.row(*id))? else { continue };
            let Some(secs) = message.timestamp else { continue };
            if (stamp.is_none() && !facts.grouped) || (divider.is_none() && facts.new_day) {
                let (day, time) = h.with(|list, cx| list.row_labels(*id, cx))?.context("the row's labels")?;
                if stamp.is_none() && !facts.grouped {
                    stamp = time.map(|time| (secs, time));
                }
                if divider.is_none() && facts.new_day {
                    divider = day.map(|day| (secs, day));
                }
            }
            if stamp.is_some() && divider.is_some() {
                break;
            }
        }
        anyhow::Ok((stamp.context("no row with a header time")?, divider.context("no row with a day divider")?))
    }
    .await;
    h.close();
    let ((stamp_at, stamp), (divider_at, divider)) = read?;
    println!("regional-read: stamp {stamp_at} {stamp}");
    println!("regional-read: divider {divider_at} {divider}");
    cx.log(format_args!("header time {stamp:?}, day divider {divider:?}"));

    if !decibell_shell::probes::enabled() || cx.update(|_, cx| cx.try_global::<decibell_model::Model>().is_none())? {
        cx.log("no member list here (the parent runs this with --screen main-server and DECIBELL_TEST_PROBES=1)");
        return Ok(());
    }
    let server = decibell_model::ServerId::from_central(decibell_shell::fixture::DAILY_GAMING);
    let started = Instant::now();
    while decibell_shell::probes::text_of("members-header:online").is_none() {
        ensure!(started.elapsed() < Duration::from_secs(10), "the member list's header never drew");
        cx.sleep(Duration::from_millis(50)).await;
    }
    // A delta from the community: 1,234 online of 13,579.
    let applied = cx.update(|_, cx| {
        let community = decibell_model::Model::global(cx).community(server, cx)?;
        community.roster.update(cx, |roster, cx| {
            let revision = roster.meta()?.revision;
            let member = roster.members().values().next()?.clone();
            let counts = decibell_model::stores::community::RosterCounts { online_count: 1234, total_members: 13_579 };
            Some(roster.upsert(member, revision + 1, counts, cx))
        })
    })?;
    // `upsert` also says true when it holds a delta back (a first page on its way): the count must
    // be the roster's now.
    let held = cx.update(|_, cx| {
        let community = decibell_model::Model::global(cx).community(server, cx)?;
        community.roster.read(cx).meta().map(|m| (m.online_count, m.refetching))
    })?;
    ensure!(applied == Some(true) && held == Some((1234, false)), "the roster took no delta (applied {applied:?}; online count, refetching {held:?})");
    // The header shows it once the window draws: at the compositor's next frame callback, which a
    // window it isn't showing (fully covered by another) doesn't get. After 1 s without it the
    // pending frame is drawn here (a modifiers event that names no key draws it first, CONVENTIONS
    // GPUI gotcha 14), and the log says so; the list re-renders then only if it was told of the
    // change (a cached view not notified replays its last paint).
    let started = Instant::now();
    let before = cx.frames()?;
    let mut drew_pending = false;
    let online = loop {
        if let Some(text) = decibell_shell::probes::text_of("members-header:online").filter(|t| t.contains("234")) {
            break text;
        }
        if !drew_pending && started.elapsed() >= Duration::from_secs(1) {
            drew_pending = true;
            let frames = cx.frames()?.since(before);
            let (visible, active) = cx.update(|window, _| (window.is_visible(), window.is_window_active()))?;
            // The parent relays it.
            println!(
                "regional-read: late the header not drawn 1 s after the delta ({} frames drawn meanwhile, the window visible {visible}, active {active}): the pending frame drawn here",
                frames.drawn
            );
            cx.update(|window, cx| window.dispatch_event(PlatformInput::ModifiersChanged(gpui::ModifiersChangedEvent::default()), cx))?;
            continue;
        }
        ensure!(
            started.elapsed() < Duration::from_secs(10),
            "the member list's header never showed the new count (it reads {:?})",
            decibell_shell::probes::text_of("members-header:online")
        );
        cx.sleep(Duration::from_millis(50)).await;
    };
    if !drew_pending && started.elapsed() >= Duration::from_millis(100) {
        println!("regional-read: late the header drawn {} ms after the delta", started.elapsed().as_millis());
    }
    println!("regional-read: members {online}");
    cx.log(format_args!("member list header {online:?}"));
    Ok(())
}
