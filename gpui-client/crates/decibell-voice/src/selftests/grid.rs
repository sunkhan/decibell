//! `voice-grid` (PARITY 7.3, audit 2 C-2's grid half): the unified voice grid as drawn, with two
//! headless streamers (perf4, perf5) in Lounge beside us: every tile read from the bounds the last
//! frame laid it out at (each probe forgotten, then the whole window drawn again, views cached or
//! not), at the window's size, at the app's 800 × 600 minimum ("+N more" there) and after perf5's
//! stream ended:
//!
//! - one grid: the live streams first in reading order, then the people, the "+N more" tile last;
//! - every tile the same size, 16:9 (height = width × 9 / 16, whole pixels);
//! - what is drawn is the layout's answer for the stage as drawn (tile width, how many streams and
//!   people get a tile, "+N more"), each row centred in the stage and inside it.
//!
//! (When streams fill the grid no person gets a tile: C-1, the owner's question; not reached here.)

use super::*;
use crate::layout;

pub(super) fn tests() -> Vec<SelfTest> {
    vec![SelfTest {
        name: "voice-grid",
        about: "(PARITY 7.3) perf4 and perf5 stream in Lounge: the drawn grid (bounds read from a fresh frame) has the streams first, then the people, \"+N more\" last, every tile the same 16:9 size and in centred rows, as the layout computes for the drawn stage; at the window's size, at 800 × 600, and after perf5's stream ends",
        run: |cx| Box::pin(parent(cx, "voice-grid")),
    }]
}

pub(super) fn checks() -> Vec<SelfTest> {
    vec![SelfTest { name: "voice-grid", about: "(in the app) the unified voice grid as drawn", run: |cx| Box::pin(check_grid(cx)) }]
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Stream,
    Person,
    More,
}

/// Every grid tile draws a 1 px border, and a probe records the box inside it (`probes::probe`
/// pins an absolute child to the padding box): a tile is its probe's bounds plus this all round.
const BORDER: f32 = 1.;

#[derive(Debug, Clone)]
struct Tile {
    kind: Kind,
    key: String,
    bounds: Bounds<Pixels>,
}

/// Every grid tile drawn now, in reading order (rows top to bottom, each left to right): the
/// probes of `streams`' and `people`'s tiles and "+N more" forgotten, the window drawn again whole
/// (`refresh`: cached views too), then read. With the stage's content box.
async fn drawn(cx: &TestCx, streams: &[Uid], people: &[Uid]) -> Result<(Vec<Tile>, Bounds<Pixels>)> {
    let mut keys: Vec<(Kind, String)> = streams.iter().map(|u| (Kind::Stream, format!("stream-tile:{u}"))).collect();
    keys.extend(people.iter().map(|u| (Kind::Person, format!("participant-tile:{u}"))));
    keys.push((Kind::More, "overflow-tile".into()));
    for (_, key) in &keys {
        probes::forget(key);
    }
    probes::forget("voice-stage");
    cx.update(|window, _| window.refresh())?;
    settle_drawn(cx).await?;
    let stage = probes::bounds("voice-stage").context("the stage wasn't drawn")?;
    let mut tiles: Vec<Tile> = keys
        .into_iter()
        .filter_map(|(kind, key)| {
            let inner = probes::bounds(&key)?;
            let bounds = Bounds::new(
                inner.origin - point(gpui::px(BORDER), gpui::px(BORDER)),
                gpui::size(inner.size.width + gpui::px(2. * BORDER), inner.size.height + gpui::px(2. * BORDER)),
            );
            Some(Tile { kind, key, bounds })
        })
        .collect();
    tiles.sort_by(|a, b| {
        let row = |t: &Tile| f32::from(t.bounds.top()).round() as i32;
        row(a).cmp(&row(b)).then(a.bounds.left().partial_cmp(&b.bounds.left()).unwrap_or(std::cmp::Ordering::Equal))
    });
    Ok((tiles, stage))
}

fn short(t: &Tile) -> String {
    format!("{} {}×{} at ({}, {})", t.key, f32::from(t.bounds.size.width), f32::from(t.bounds.size.height), f32::from(t.bounds.left()), f32::from(t.bounds.top()))
}

/// The drawn grid against the rules and the layout's answer for `people` people and `streams`
/// live streams in the drawn stage.
fn check(what: &str, tiles: &[Tile], stage: Bounds<Pixels>, people: usize, streams: usize) -> Result<String> {
    let listing = tiles.iter().map(short).collect::<Vec<_>>().join(", ");
    let fail = |why: String| anyhow::anyhow!("{what}: {why}; drawn: {listing}; stage {stage:?}");
    let want = layout::stage(people, streams, f32::from(stage.size.width), f32::from(stage.size.height));
    ensure!(want.mode == layout::Mode::Grid, "{what}: the layout isn't a grid here ({want:?})");
    let count = |k: Kind| tiles.iter().filter(|t| t.kind == k).count();
    let (s, p, m) = (count(Kind::Stream), count(Kind::Person), count(Kind::More));
    // "+N more" counts people only: drawn when people overflow what the streams leave of the
    // grid's capacity, and some of it is left (`layout::stage`).
    let cap = layout::grid_capacity(f32::from(stage.size.width), f32::from(stage.size.height), layout::TILE_GAP, layout::MIN_TILE_W);
    let people_cap = cap.saturating_sub(want.stream_slots);
    let more = people > people_cap && people_cap > 0;
    if (s, p, m) != (want.stream_slots, want.slots, usize::from(more)) {
        return Err(fail(format!(
            "{s} stream / {p} person / {m} \"+N more\" tiles, the layout has {} / {} / {}",
            want.stream_slots,
            want.slots,
            usize::from(more)
        )));
    }
    // Streams first, then people, "+N more" last.
    let order: Vec<Kind> = tiles.iter().map(|t| t.kind).collect();
    let mut sorted = order.clone();
    sorted.sort_by_key(|k| *k as u8);
    if order != sorted {
        return Err(fail(format!("the reading order is {order:?}, not streams, people, \"+N more\"")));
    }
    // One size, 16:9 on whole pixels (`layout::tile_height`), the layout's width.
    let size = tiles.first().context("no tile drawn")?.bounds.size;
    let (w, h) = (f32::from(size.width), f32::from(size.height));
    if let Some(odd) = tiles.iter().find(|t| (f32::from(t.bounds.size.width) - w).abs() > 0.5 || (f32::from(t.bounds.size.height) - h).abs() > 0.5) {
        return Err(fail(format!("{} isn't the size of the others", odd.key)));
    }
    if (h - layout::tile_height(w)).abs() > 0.5 {
        return Err(fail(format!("tiles are {w}×{h}, not 16:9 ({})", layout::tile_height(w))));
    }
    if (w - want.tile_w).abs() > 0.5 {
        return Err(fail(format!("tiles are {w} wide, the layout gives {}", want.tile_w)));
    }
    // Rows of at most `cols`, each centred in the stage and inside it.
    let mut rows: Vec<Vec<&Tile>> = Vec::new();
    for t in tiles {
        match rows.last_mut() {
            Some(row) if (row[0].bounds.top() - t.bounds.top()).abs() < gpui::px(1.) => row.push(t),
            _ => rows.push(vec![t]),
        }
    }
    let centre = f32::from(stage.center().x);
    for row in &rows {
        if row.len() > want.cols {
            return Err(fail(format!("a row of {} tiles, the layout has {} columns", row.len(), want.cols)));
        }
        if let Some(pair) = row.windows(2).find(|p| (f32::from(p[1].bounds.left() - p[0].bounds.right()) - layout::TILE_GAP).abs() > 0.5) {
            return Err(fail(format!("{} and {} are {} apart, not {}", pair[0].key, pair[1].key, f32::from(pair[1].bounds.left() - pair[0].bounds.right()), layout::TILE_GAP)));
        }
        let (l, r) = (f32::from(row[0].bounds.left()), f32::from(row[row.len() - 1].bounds.right()));
        if ((l + r) / 2. - centre).abs() > 1.5 {
            return Err(fail(format!("a row spans {l:.1}..{r:.1}, not centred on {centre:.1}")));
        }
        if l < f32::from(stage.left()) - 0.5 || r > f32::from(stage.right()) + 0.5 {
            return Err(fail(format!("a row spans {l:.1}..{r:.1}, outside the stage")));
        }
    }
    Ok(format!(
        "{what}: {s} stream(s), {p} person tile(s){}, {w}×{h} each in {} row(s) of up to {} (stage {:.0}×{:.0}): {listing}",
        if m > 0 { ", \"+N more\"" } else { "" },
        rows.len(),
        want.cols,
        f32::from(stage.size.width),
        f32::from(stage.size.height)
    ))
}

async fn check_grid(cx: TestCx) -> Result<()> {
    let Some(file) = stream_file() else {
        cx.log("SKIP: vendor/streams/*.dbv not found above the binary");
        return Ok(());
    };
    ready(&cx).await?;
    join(&cx, LOUNGE).await?;
    let me = me(&cx)?;
    let (a, b) = (account_uid("perf4")?, account_uid("perf5")?);
    let path = file.display().to_string();
    let pa = Peer::start_as("perf4", &steps(&[
        "voice-join", "Lounge", "wait", "mls", "ready", "stream-file", &path, "print", "streaming",
        "wait-file", "@cue:quit", "stream-stop", "voice-leave", "logout",
    ]))?;
    let pb = Peer::start_as("perf5", &steps(&[
        "voice-join", "Lounge", "wait", "mls", "ready", "stream-file", &path, "print", "streaming",
        "wait-file", "@cue:stop", "stream-stop", "print", "stopped", "wait-file", "@cue:quit", "voice-leave", "logout",
    ]))?;
    pa.wait_line(&cx, "MARK streaming", Duration::from_secs(60)).await?;
    pb.wait_line(&cx, "MARK streaming", Duration::from_secs(60)).await?;
    for key in [format!("stream-tile:{a}"), format!("stream-tile:{b}"), format!("participant-tile:{a}"), format!("participant-tile:{b}")] {
        wait_probe(&cx, &key).await?;
    }
    wait_for(&cx, Duration::from_secs(10), "perf4 and perf5 in Lounge", move |cx| in_channel(cx, LOUNGE, a) && in_channel(cx, LOUNGE, b)).await?;
    park_pointer(&cx)?;
    let (streams, people) = ([a, b], [me, a, b]);

    // At the window's size.
    let (original, scale) = cx.update(|window, _| (window.viewport_size(), window.scale_factor()))?;
    cx.log(format_args!("the desktop's scale factor here: {scale}"));
    let (tiles, stage) = drawn(&cx, &streams, &people).await?;
    cx.log(check(&format!("at {:.0}×{:.0}", f32::from(original.width), f32::from(original.height)), &tiles, stage, 3, 2)?);

    // At the app's minimum: fewer columns, people into "+N more".
    cx.update(|window, _| window.resize(gpui::size(gpui::px(800.), gpui::px(600.))))?;
    cx.sleep(Duration::from_millis(500)).await;
    let (tiles, stage) = drawn(&cx, &streams, &people).await?;
    let small = check("at 800×600", &tiles, stage, 3, 2)?;
    ensure!(tiles.iter().any(|t| t.kind == Kind::More), "at 800×600 no \"+N more\" tile: {small}");
    cx.log(small);

    // perf5's stream ends: the grid has one stream, then the people.
    cx.update(|window, _| window.resize(gpui::size(gpui::px(1280.), gpui::px(800.))))?;
    cx.sleep(Duration::from_millis(500)).await;
    pb.cue("stop")?;
    pb.wait_line(&cx, "MARK stopped", Duration::from_secs(20)).await?;
    wait_for(&cx, Duration::from_secs(10), "perf5's stream to leave the stage", move |cx| {
        model(cx).live.voice.streams.read(cx).of_user(b).is_none()
    })
    .await?;
    let (tiles, stage) = drawn(&cx, &streams, &people).await?;
    ensure!(!tiles.iter().any(|t| t.key == format!("stream-tile:{b}")), "perf5's ended stream still has a tile");
    cx.log(check("perf5's stream ended", &tiles, stage, 3, 1)?);
    pa.cue("quit")?;
    pb.cue("quit")?;
    leave(&cx).await?;
    Ok(())
}
