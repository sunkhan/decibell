//! The stage's layout maths (`features/voice/stage/stageLayout.ts`): every tile is 16:9; the grid
//! picks the column count that gives the biggest tile for the space; one tile is always reserved
//! for people; once tiles would shrink below a floor the excess streams collapse into "+N streams"
//! and excess people into "+N more", and a hidden speaker swaps into view after talking a moment
//! ([`Visible`]).
//!
//! Pure: no GPUI, no clock of its own (the caller passes `now`), so it is unit-tested here.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use decibell_model::Uid;

pub const TILE_ASPECT: f32 = 16. / 9.;
pub const TILE_GAP: f32 = 12.;
/// Smallest grid tile before people start collapsing into "+N more".
pub const MIN_TILE_W: f32 = 200.;
/// Biggest a grid tile grows (two tiles in a wide window).
pub const MAX_TILE_W: f32 = 560.;
/// Width of each smaller 16:9 tile in the bottom strip of a focused voice view (`160 × 90`).
pub const STRIP_TILE_W: f32 = 160.;
/// Gap between smaller tiles in the bottom strip.
pub const STRIP_GAP: f32 = 10.;
/// Horizontal padding on each side of the focused bottom strip.
pub const STRIP_PAD_X: f32 = 16.;

/// Whether `count` mini tiles in the focused bottom strip exceed `pane_w` (requiring horizontal
/// scrolling). Returns `false` when `pane_w <= 0.` (unmeasured) or `count == 0`.
pub fn focus_strip_overflows(count: usize, pane_w: f32) -> bool {
    if count == 0 || pane_w <= 0. {
        return false;
    }
    let content_w =
        count as f32 * STRIP_TILE_W + (count.saturating_sub(1)) as f32 * STRIP_GAP + 2. * STRIP_PAD_X;
    content_w > pane_w
}

/// What is currently focused in the voice view: either a live stream or a participant tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FocusTarget {
    Stream(Uid),
    Person(Uid),
}

impl FocusTarget {
    pub fn uid(self) -> Uid {
        match self {
            Self::Stream(uid) | Self::Person(uid) => uid,
        }
    }

    pub fn stream_uid(self) -> Option<Uid> {
        match self {
            Self::Stream(uid) => Some(uid),
            Self::Person(_) => None,
        }
    }

    pub fn person_uid(self) -> Option<Uid> {
        match self {
            Self::Person(uid) => Some(uid),
            Self::Stream(_) => None,
        }
    }
}

/// One smaller tile rendered in the bottom strip beneath a focused voice tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StripItem {
    Stream(Uid),
    Person(Uid),
}

/// Orders the smaller non-focused tiles shown beneath a focused voice tile:
/// 1. Watched streams (excluding the focused stream)
/// 2. Other (unwatched) live streams (excluding the focused stream)
/// 3. Currently speaking users (excluding the focused user) — only when `prioritize_speakers` is
///    true (the strip overflows and cannot show every tile at once); when all tiles already fit
///    on screen, users keep their stable roster order so tiles don't jump around while talking.
/// 4. Remaining users (excluding the focused user)
///
/// Within each tier, the caller's stream / roster order is preserved.
pub fn order_focus_strip(
    focused: FocusTarget,
    streams: &[Uid],
    watched: &HashSet<Uid>,
    participants: &[Uid],
    speaking: &HashSet<Uid>,
    prioritize_speakers: bool,
) -> Vec<StripItem> {
    let mut out = Vec::with_capacity(streams.len() + participants.len());
    for &uid in streams {
        if focused != FocusTarget::Stream(uid) && watched.contains(&uid) {
            out.push(StripItem::Stream(uid));
        }
    }
    for &uid in streams {
        if focused != FocusTarget::Stream(uid) && !watched.contains(&uid) {
            out.push(StripItem::Stream(uid));
        }
    }
    if prioritize_speakers {
        for &uid in participants {
            if focused != FocusTarget::Person(uid) && speaking.contains(&uid) {
                out.push(StripItem::Person(uid));
            }
        }
        for &uid in participants {
            if focused != FocusTarget::Person(uid) && !speaking.contains(&uid) {
                out.push(StripItem::Person(uid));
            }
        }
    } else {
        for &uid in participants {
            if focused != FocusTarget::Person(uid) {
                out.push(StripItem::Person(uid));
            }
        }
    }
    out
}

/// A hidden speaker must talk this long before swapping into view (a cough doesn't reshuffle).
pub const SPEAK_MIN: Duration = Duration::from_millis(600);
/// The grid swaps at most once per this window.
pub const SWAP_COOLDOWN: Duration = Duration::from_millis(3000);

/// A tile's height for its width (`aspect-video`), on whole pixels: Chromium lays the fraction out
/// but paints edges at the nearest pixel, so rounding here lands every row where it paints.
pub fn tile_height(width: f32) -> f32 {
    (width / TILE_ASPECT).round()
}

/// Minimum tile width at which 3 cards prefer a single horizontal row before wrapping to 2 rows.
const SINGLE_ROW_MIN_W: f32 = 300.;

/// Best-fit tile width for `n` tiles in a `width` × `height` box (`fitGrid`), Discord-style:
/// tiles line up left-to-right first (2 cards side-by-side whenever 2 fit at [`MIN_TILE_W`]; 3
/// cards in one row while each stays at least [`SINGLE_ROW_MIN_W`] wide) and wrap into multiple
/// balanced rows once there are too many cards. Ties at `max_w` favour fewer rows (horizontal).
pub fn fit_grid(n: usize, width: f32, height: f32, gap: f32, max_w: f32) -> Grid {
    if n == 0 || width <= 0. || height <= 0. {
        return Grid { cols: 1, tile_w: 0. };
    }
    let max_cols = (((width + gap) / (MIN_TILE_W + gap)).floor() as usize).max(1);
    let min_cols = if n >= 2 && max_cols >= 2 { 2 } else { 1 };
    if n <= 3 && n <= max_cols {
        let by_w = (width - gap * (n as f32 - 1.)) / n as f32;
        let by_h = height * TILE_ASPECT;
        let w = by_w.min(by_h).min(max_w).floor().max(0.);
        if n == 2 || w >= SINGLE_ROW_MIN_W {
            return Grid { cols: n, tile_w: w };
        }
    }
    let mut best_w = -1f32;
    let mut best_rows = usize::MAX;
    let mut best_cols = min_cols;
    for cols in min_cols..=n {
        let rows = n.div_ceil(cols);
        // Skip wider column counts that don't reduce the row count (e.g. 3 cols for 4 tiles is
        // 3+1 instead of balanced 2×2).
        if cols > min_cols && n.div_ceil(cols - 1) == rows {
            continue;
        }
        let by_w = (width - gap * (cols as f32 - 1.)) / cols as f32;
        let by_h = ((height - gap * (rows as f32 - 1.)) / rows as f32) * TILE_ASPECT;
        let w = by_w.min(by_h).min(max_w).floor().max(0.);
        if w > best_w || (w == best_w && rows < best_rows) {
            best_w = w;
            best_rows = rows;
            best_cols = cols;
        }
    }
    Grid { cols: best_cols, tile_w: best_w.max(0.) }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Grid {
    pub cols: usize,
    pub tile_w: f32,
}

/// How many tiles of at least `min_w` fit in the box (`gridCapacity`, ≥ 1).
pub fn grid_capacity(width: f32, height: f32, gap: f32, min_w: f32) -> usize {
    let min_h = min_w / TILE_ASPECT;
    let cols = (((width + gap) / (min_w + gap)).floor() as usize).max(1);
    let rows = (((height + gap) / (min_h + gap)).floor() as usize).max(1);
    cols * rows
}

/// Avatar size for a tile height (`avatarFor`): ~38 % of it, on an 8 px step, 32–96.
pub fn avatar_for(height: f32) -> f32 {
    ((height * 0.38 / 8.).round() * 8.).clamp(32., 96.)
}

/// The alone stage's tile (`AloneStage`): room for the copy and buttons under it.
pub fn alone_tile_w(width: f32, height: f32) -> f32 {
    160f32.max(480f32.min(width).min(((height - 140.) * TILE_ASPECT).floor()))
}

/// What the stage shows (`VoiceStage`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    /// Not measured yet: nothing.
    Unmeasured,
    /// Only us (or nobody listed yet) with no streams: our tile, large, and the invite / share prompt.
    Alone { tile_w: f32 },
    /// Streams first, then participants, all equal-sized 16:9 tiles in one best-fit grid.
    Grid,
}

/// The stage for `people` participants and `streams` live streams in a `width` × `height` content
/// box: the mode, how many stream tiles fit (`streams_more` > 0 → a "+N streams" tile carries that
/// count), how many person tiles fit (`people_more` → a "+N more" tile carries the rest, or
/// everyone when `slots == 0`), the shared tile width, and the row's column cap.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stage {
    pub mode: Mode,
    pub stream_slots: usize,
    pub streams_more: usize,
    pub slots: usize,
    pub people_more: bool,
    pub tile_w: f32,
    pub cols: usize,
}

pub fn stage(people: usize, streams: usize, width: f32, height: f32) -> Stage {
    let measured = width > 0. && height > 0.;
    let mut stage = Stage {
        mode: Mode::Unmeasured,
        stream_slots: streams,
        streams_more: 0,
        slots: people,
        people_more: false,
        tile_w: MIN_TILE_W,
        cols: 1,
    };
    if !measured {
        return stage;
    }
    if streams > 0 || people > 1 {
        let reserve = usize::from(people > 0);
        let cap = grid_capacity(width, height, TILE_GAP, MIN_TILE_W).max(reserve + usize::from(streams > 0));
        let room = cap - reserve;
        let (stream_slots, streams_more) = if streams <= room { (streams, 0) } else { (room - 1, streams - (room - 1)) };
        let people_room = cap - stream_slots - usize::from(streams_more > 0);
        let people_more = people > people_room;
        let slots = if people_more { people_room - 1 } else { people };
        let total = (stream_slots + usize::from(streams_more > 0) + slots + usize::from(people_more)).max(1);
        let fit = fit_grid(total, width, height, TILE_GAP, MAX_TILE_W);
        stage.stream_slots = stream_slots;
        stage.streams_more = streams_more;
        stage.slots = slots;
        stage.people_more = people_more;
        stage.tile_w = fit.tile_w;
        stage.cols = fit.cols;
        stage.mode = Mode::Grid;
    } else {
        stage.stream_slots = 0;
        stage.streams_more = 0;
        stage.people_more = false;
        stage.mode = Mode::Alone { tile_w: alone_tile_w(width, height) };
    }
    stage
}

/// Split live streams (`order`, the server's order) into those that get a tile (at most `tiles`)
/// and those that go into "+N streams": `keep` (watched owners) first, then the rest in `order`.
/// Returns `(visible, hidden)`, each in `order`.
pub fn split_streams(order: &[Uid], tiles: usize, keep: &HashSet<Uid>) -> (Vec<Uid>, Vec<Uid>) {
    let mut chosen: HashSet<Uid> = HashSet::with_capacity(tiles.min(order.len()));
    for &uid in order {
        if chosen.len() >= tiles {
            break;
        }
        if keep.contains(&uid) {
            chosen.insert(uid);
        }
    }
    for &uid in order {
        if chosen.len() >= tiles {
            break;
        }
        chosen.insert(uid);
    }
    let mut visible = Vec::with_capacity(chosen.len());
    let mut hidden = Vec::with_capacity(order.len().saturating_sub(chosen.len()));
    for &uid in order {
        if chosen.contains(&uid) {
            visible.push(uid);
        } else {
            hidden.push(uid);
        }
    }
    (visible, hidden)
}

/// Which participants get a tile when there are more people than slots
/// (`useVisibleParticipants`).
///
/// Pinned users (us, anyone streaming) always have one. The rest fill in roster order; when a
/// hidden user talks for [`SPEAK_MIN`] they take the slot of the visible, unpinned, silent user
/// who has been quiet longest, in place, at most once per [`SWAP_COOLDOWN`]. The speaking signal
/// is fed in by the owner ([`Visible::speaking`]); only a swap changes what is shown.
#[derive(Debug, Default)]
pub struct Visible {
    shown: Vec<Uid>,
    /// When each user last spoke (started or stopped). Never spoken = oldest.
    last_spoke: HashMap<Uid, Instant>,
    /// When each current speaker started.
    speak_start: HashMap<Uid, Instant>,
    /// Current speakers, in the order they started (the renderer's `Set` order).
    speakers: Vec<Uid>,
    last_swap: Option<Instant>,
}

/// What [`Visible::check`] decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// Nothing to do (no hidden speaker).
    Idle,
    /// A hidden speaker swapped in: redraw. Check again after the cooldown (another may queue).
    Swapped,
    /// Check again after this long (a hidden speaker hasn't talked long enough, or the cooldown).
    Wait(Duration),
}

impl Visible {
    pub fn shown(&self) -> &[Uid] {
        &self.shown
    }

    /// Reconcile the kept set with the roster (the `useMemo`): below the cap it is simply `all`;
    /// above it the kept users stay in place, pinned ones are added, the rest fill in roster
    /// order, and when there are too many the unpinned user quiet longest goes, one at a time.
    /// If pinned users alone outnumber `slots`, `first` (us) is kept ahead of the cut.
    pub fn reconcile(&mut self, all: &[Uid], slots: usize, pinned: &HashSet<Uid>, first: Option<Uid>) -> &[Uid] {
        if all.len() <= slots {
            self.shown = all.to_vec();
            return &self.shown;
        }
        let present: HashSet<Uid> = all.iter().copied().collect();
        let mut next: Vec<Uid> = self.shown.iter().copied().filter(|u| present.contains(u)).collect();
        for u in all {
            if pinned.contains(u) && !next.contains(u) {
                next.push(*u);
            }
        }
        for u in all {
            if next.len() >= slots {
                break;
            }
            if !next.contains(u) {
                next.push(*u);
            }
        }
        while next.len() > slots {
            let victim = self.quietest(&next, |u| pinned.contains(&u));
            let Some(victim) = victim else { break };
            next.remove(victim);
        }
        if next.len() > slots
            && slots > 0
            && let Some(uid) = first
            && let Some(pos) = next.iter().position(|u| *u == uid)
            && pos >= slots
        {
            next.swap(slots - 1, pos);
        }
        next.truncate(slots);
        self.shown = next;
        &self.shown
    }

    /// The index of the user in `list` quiet longest that `skip` doesn't exclude; on a tie (nobody
    /// has spoken yet) the latest in the list (`<=`).
    fn quietest(&self, list: &[Uid], skip: impl Fn(Uid) -> bool) -> Option<usize> {
        let mut victim = None;
        let mut oldest: Option<Option<Instant>> = None;
        for (i, u) in list.iter().enumerate() {
            if skip(*u) {
                continue;
            }
            let t = self.last_spoke.get(u).copied();
            // None (never spoke) sorts before every instant.
            if oldest.is_none_or(|o| t <= o) {
                oldest = Some(t);
                victim = Some(i);
            }
        }
        victim
    }

    /// A speaking flip (the store's `SpeakingChanged`).
    pub fn speaking(&mut self, uid: Uid, speaking: bool, now: Instant) {
        if speaking {
            if !self.speakers.contains(&uid) {
                self.speakers.push(uid);
                self.speak_start.insert(uid, now);
            }
        } else {
            self.speakers.retain(|u| *u != uid);
            self.speak_start.remove(&uid);
        }
        self.last_spoke.insert(uid, now);
    }

    pub fn is_speaking(&self, uid: Uid) -> bool {
        self.speakers.contains(&uid)
    }

    /// The renderer's `check()`: swap a hidden speaker in if one has talked long enough and the
    /// cooldown passed.
    ///
    /// No person tile, or only pinned people on them (us, streamers): nobody can be swapped out
    /// until the layout changes, so `Idle` (no timer while a hidden person talks); the owner checks
    /// again when the layout changes (`People::place`).
    pub fn check(&mut self, all: &[Uid], slots: usize, pinned: &HashSet<Uid>, now: Instant) -> Check {
        if slots == 0 || all.len() <= slots || self.shown.iter().all(|u| pinned.contains(u)) {
            return Check::Idle;
        }
        let shown: HashSet<Uid> = self.shown.iter().copied().collect();
        let mut candidate = None;
        let mut wait: Option<Duration> = None;
        for u in &self.speakers {
            if shown.contains(u) || !all.contains(u) {
                continue;
            }
            let started = self.speak_start.get(u).copied().unwrap_or(now);
            let talk_left = SPEAK_MIN.saturating_sub(now.saturating_duration_since(started));
            let cool_left = match self.last_swap {
                Some(at) => SWAP_COOLDOWN.saturating_sub(now.saturating_duration_since(at)),
                None => Duration::ZERO,
            };
            let remaining = talk_left.max(cool_left);
            if remaining.is_zero() {
                candidate = Some(*u);
                break;
            }
            wait = Some(wait.map_or(remaining, |w| w.min(remaining)));
        }
        let Some(candidate) = candidate else {
            return wait.map_or(Check::Idle, Check::Wait);
        };
        let speakers = self.speakers.clone();
        let Some(victim) = self.quietest(&self.shown.clone(), |u| pinned.contains(&u) || speakers.contains(&u)) else {
            // Every visible tile is pinned or talking: try again later.
            return Check::Wait(SWAP_COOLDOWN);
        };
        self.shown[victim] = candidate;
        self.last_swap = Some(now);
        Check::Swapped
    }

    /// The hidden users, in roster order (the "+N more" tile's list).
    pub fn hidden(&self, all: &[Uid]) -> Vec<Uid> {
        let shown: HashSet<Uid> = self.shown.iter().copied().collect();
        all.iter().copied().filter(|u| !shown.contains(u)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_grid_prefers_the_widest_tile() {
        // Two tiles line up left-to-right even on tall/large stages where 1×2 also hits MAX_TILE_W.
        let g = fit_grid(2, 1620., 810., TILE_GAP, MAX_TILE_W);
        assert_eq!(g, Grid { cols: 2, tile_w: 560. });
        let g = fit_grid(2, 660., 770., TILE_GAP, MAX_TILE_W);
        assert_eq!(g, Grid { cols: 2, tile_w: 324. });
        // Three tiles line up in one row when wide enough, wrapping to 2+1 when narrow.
        assert_eq!(fit_grid(3, 1000., 550., TILE_GAP, MAX_TILE_W).cols, 3);
        assert_eq!(fit_grid(3, 1620., 810., TILE_GAP, MAX_TILE_W).cols, 3);
        assert_eq!(fit_grid(3, 660., 770., TILE_GAP, MAX_TILE_W).cols, 2);
        // Four tiles in a wide box: balanced 2 × 2, not 3 + 1.
        let g = fit_grid(4, 1200., 700., TILE_GAP, MAX_TILE_W);
        assert_eq!(g.cols, 2);
        assert_eq!(g.tile_w, 560., "capped at MAX_TILE_W");
        // Five/six tiles on a 1440p stage: 3 × 2 horizontal rather than 2 × 3 vertical.
        assert_eq!(fit_grid(5, 2260., 1170., TILE_GAP, MAX_TILE_W).cols, 3);
        assert_eq!(fit_grid(6, 2260., 1170., TILE_GAP, MAX_TILE_W).cols, 3);
        let g = fit_grid(9, 1100., 600., TILE_GAP, MAX_TILE_W);
        assert_eq!(g.cols, 3);
        assert_eq!(g.tile_w, ((600. - 24.) / 3. * TILE_ASPECT).floor());
        assert_eq!(fit_grid(0, 100., 100., 12., 500.), Grid { cols: 1, tile_w: 0. });
    }

    #[test]
    fn capacities() {
        // 4 columns of 200 (+ gaps) in 1000; rows of 112.5 (+ gaps) in 600: 4.
        assert_eq!(grid_capacity(1000., 600., 12., 200.), 4 * 4);
        assert_eq!(grid_capacity(10., 10., 12., 200.), 1);
    }

    #[test]
    fn avatar_sizes() {
        assert_eq!(avatar_for(99.), 40.);
        assert_eq!(avatar_for(315.), 96.);
        assert_eq!(avatar_for(40.), 32.);
        assert_eq!(alone_tile_w(1000., 700.), 480.);
        assert_eq!(alone_tile_w(1000., 300.), 284.);
        assert_eq!(alone_tile_w(1000., 100.), 160.);
    }

    #[test]
    fn stage_modes() {
        assert_eq!(stage(1, 0, 0., 0.).mode, Mode::Unmeasured);
        assert!(matches!(stage(1, 0, 900., 500.).mode, Mode::Alone { .. }));
        // Alone while streaming enters the unified grid (own stream + own tile).
        let s = stage(1, 1, 900., 500.);
        assert_eq!((s.mode, s.stream_slots, s.slots, s.cols), (Mode::Grid, 1, 1, 2));
        let s = stage(4, 0, 900., 500.);
        assert_eq!((s.mode, s.stream_slots, s.slots), (Mode::Grid, 0, 4));
        // 25 people in a box that holds 4 × 3 at the floor: 11 tiles + "+14 more".
        let s = stage(25, 0, 900., 400.);
        assert_eq!(grid_capacity(900., 400., 12., 200.), 12);
        assert_eq!(s.slots, 11);
        // Streams share the unified grid with participants at the same tile size, streams first.
        let s = stage(4, 2, 900., 500.);
        let expected = fit_grid(6, 900., 500., TILE_GAP, MAX_TILE_W);
        assert_eq!((s.mode, s.stream_slots, s.slots, s.tile_w, s.cols), (Mode::Grid, 2, 4, expected.tile_w, expected.cols));
        // Tight 2×2 capacity with 2 streams and 3 people: 2 streams + 1 person + "+2 more".
        let s = stage(3, 2, 512., 336.);
        assert_eq!(grid_capacity(512., 336., 12., 200.), 4);
        assert_eq!((s.mode, s.stream_slots, s.slots), (Mode::Grid, 2, 1));
    }

    fn pins(list: &[Uid]) -> HashSet<Uid> {
        list.iter().copied().collect()
    }

    #[test]
    fn reconcile_keeps_pinned_and_drops_the_latest_joiner() {
        let mut v = Visible::default();
        let all: Vec<Uid> = (1..=6).collect();
        // Pinned users are added first, then the roster fills in (the renderer's order, kept as is).
        assert_eq!(v.reconcile(&all, 4, &pins(&[6]), None), &[6, 1, 2, 3]);
        // Shrink: the latest unpinned joiner (nobody has spoken) goes; the rest keep their places.
        assert_eq!(v.reconcile(&all, 3, &pins(&[6]), None), &[6, 1, 2]);
        // Below the cap: everyone, roster order.
        assert_eq!(v.reconcile(&all[..3], 4, &pins(&[6]), None), &[1, 2, 3]);
    }

    #[test]
    fn a_hidden_speaker_swaps_in_after_talking_and_the_cooldown() {
        let t0 = Instant::now();
        let mut v = Visible::default();
        let all: Vec<Uid> = (1..=6).collect();
        let pinned = pins(&[1]);
        v.reconcile(&all, 4, &pinned, None);
        assert_eq!(v.shown(), &[1, 2, 3, 4]);
        v.speaking(2, true, t0);
        v.speaking(2, false, t0 + Duration::from_millis(100));
        v.speaking(6, true, t0 + Duration::from_millis(200));
        assert_eq!(v.check(&all, 4, &pinned, t0 + Duration::from_millis(300)), Check::Wait(Duration::from_millis(500)));
        // 600 ms of talking: 6 takes the place of the quietest unpinned, silent visible user (3 or
        // 4 never spoke; the later one, 4).
        assert_eq!(v.check(&all, 4, &pinned, t0 + Duration::from_millis(800)), Check::Swapped);
        assert_eq!(v.shown(), &[1, 2, 3, 6]);
        assert_eq!(v.hidden(&all), vec![4, 5]);
        // Another hidden speaker waits out the cooldown.
        v.speaking(5, true, t0 + Duration::from_millis(900));
        assert_eq!(v.check(&all, 4, &pinned, t0 + Duration::from_millis(1600)), Check::Wait(Duration::from_millis(2200)));
        assert_eq!(v.check(&all, 4, &pinned, t0 + Duration::from_millis(3800)), Check::Swapped);
        assert_eq!(v.shown(), &[1, 2, 5, 6], "3 had never spoken: quieter than 2");
    }

    #[test]
    fn no_victim_when_everyone_visible_is_pinned_or_talking() {
        let t0 = Instant::now();
        let mut v = Visible::default();
        let all: Vec<Uid> = vec![1, 2, 3];
        v.reconcile(&all, 2, &pins(&[1]), None);
        v.speaking(2, true, t0);
        v.speaking(3, true, t0);
        assert_eq!(v.check(&all, 2, &pins(&[1]), t0 + Duration::from_secs(1)), Check::Wait(SWAP_COOLDOWN));
    }

    #[test]
    fn a_tile_is_always_kept_for_people() {
        assert_eq!(grid_capacity(512., 336., TILE_GAP, MIN_TILE_W), 4);
        let s = stage(3, 3, 512., 336.);
        assert_eq!((s.stream_slots, s.streams_more, s.slots, s.people_more), (3, 0, 0, true));
        let s = stage(4, 4, 512., 336.);
        assert_eq!((s.stream_slots, s.streams_more, s.slots, s.people_more), (2, 2, 0, true));
    }

    #[test]
    fn streams_past_the_grid_go_into_plus_n_streams() {
        let s = stage(9, 6, 512., 336.);
        assert_eq!((s.stream_slots, s.streams_more, s.slots, s.people_more), (2, 4, 0, true));
        let total = s.stream_slots + usize::from(s.streams_more > 0) + s.slots + usize::from(s.people_more);
        assert_eq!(total, 4);
        let expected = fit_grid(4, 512., 336., TILE_GAP, MAX_TILE_W);
        assert_eq!((s.tile_w, s.cols), (expected.tile_w, expected.cols));
    }

    #[test]
    fn the_smallest_stage_has_both_kinds() {
        assert_eq!(grid_capacity(150., 80., TILE_GAP, MIN_TILE_W), 1);
        let s = stage(2, 1, 150., 80.);
        assert_eq!((s.mode, s.stream_slots, s.streams_more, s.slots, s.people_more), (Mode::Grid, 1, 0, 0, true));
    }

    #[test]
    fn at_800_by_600() {
        let s = stage(3, 2, 494., 326.);
        assert_eq!((s.stream_slots, s.streams_more, s.slots, s.people_more, s.cols), (2, 0, 1, true, 2));
        let s = stage(3, 2, 254., 326.);
        assert_eq!((s.stream_slots, s.streams_more, s.slots, s.people_more, s.cols), (0, 2, 0, true, 1));
    }

    #[test]
    fn split_streams_keeps_watched_streams_first() {
        assert_eq!(split_streams(&[1, 2, 3, 4], 2, &pins(&[4])), (vec![1, 4], vec![2, 3]));
    }

    #[test]
    fn reconcile_keeps_us_when_pinned_people_overflow() {
        let mut v = Visible::default();
        let all: Vec<Uid> = vec![1, 2, 3, 4];
        assert_eq!(v.reconcile(&all, 1, &pins(&[2, 3, 4]), Some(3)), &[3]);
    }

    /// When the pinned people outnumber the person tiles, ours is kept; the other pinned people
    /// keep the places they had (the note's "Where and how" 4), they are not re-sorted into roster
    /// order (its rule 7 reads that way: a question for the owner, review minor 1).
    #[test]
    fn when_pinned_people_overflow_we_stay_and_the_others_keep_their_places() {
        let all: Vec<Uid> = vec![1, 2, 3, 4];
        // Fresh, two tiles, us (3) and streamers 2 and 4: us, then 2 (roster order, both readings).
        let mut v = Visible::default();
        assert_eq!(v.reconcile(&all, 2, &pins(&[2, 3, 4]), Some(3)), &[2, 3]);
        // One tile: ours.
        assert_eq!(v.reconcile(&all, 1, &pins(&[2, 3, 4]), Some(3)), &[3]);
        // Back to two: us, then the first pinned in roster order (nobody else was shown).
        assert_eq!(v.reconcile(&all, 2, &pins(&[2, 3, 4]), Some(3)), &[3, 2]);
        // 4 was shown before 2 started streaming: 4 keeps its tile, 2 waits in "+N more".
        let mut v = Visible::default();
        assert_eq!(v.reconcile(&all, 2, &pins(&[3, 4]), Some(3)), &[3, 4]);
        assert_eq!(v.reconcile(&all, 2, &pins(&[2, 3, 4]), Some(3)), &[3, 4]);
        // We had no tile (three others had): pinned now with them, we take the last kept place.
        let mut v = Visible::default();
        assert_eq!(v.reconcile(&all, 3, &pins(&[1, 2, 4]), Some(3)), &[1, 2, 4]);
        assert_eq!(v.reconcile(&all, 2, &pins(&[1, 2, 3, 4]), Some(3)), &[1, 3]);
        // No person tile: nobody, us included ("+P more" lists everyone).
        assert!(v.reconcile(&all, 0, &pins(&[1, 2, 3, 4]), Some(3)).is_empty());
    }

    /// Every person tile pinned: a hidden speaker can't be swapped in, so no re-check is asked
    /// for (no timer), however long they talk; once an unpinned person is shown, the check swaps.
    #[test]
    fn no_swap_timer_while_every_person_tile_is_pinned() {
        let t0 = Instant::now();
        let mut v = Visible::default();
        let all: Vec<Uid> = vec![1, 2, 3];
        assert_eq!(v.reconcile(&all, 2, &pins(&[1, 2]), Some(1)), &[1, 2]);
        v.speaking(3, true, t0);
        assert_eq!(v.check(&all, 2, &pins(&[1, 2]), t0 + Duration::from_millis(100)), Check::Idle, "still under 600 ms");
        assert_eq!(v.check(&all, 2, &pins(&[1, 2]), t0 + Duration::from_secs(5)), Check::Idle, "talking for 5 s");
        // 2 stops streaming: unpinned, silent, the quietest visible: 3 takes the place.
        assert_eq!(v.reconcile(&all, 2, &pins(&[1]), Some(1)), &[1, 2]);
        assert_eq!(v.check(&all, 2, &pins(&[1]), t0 + Duration::from_secs(5)), Check::Swapped);
        assert_eq!(v.shown(), &[1, 3]);
    }

    #[test]
    fn no_swap_without_a_person_tile() {
        let t0 = Instant::now();
        let mut v = Visible::default();
        let all: Vec<Uid> = vec![1, 2, 3];
        v.reconcile(&all, 0, &pins(&[1]), Some(1));
        v.speaking(2, true, t0);
        assert_eq!(v.check(&all, 0, &pins(&[1]), t0 + Duration::from_secs(1)), Check::Idle);
    }

    #[test]
    fn focus_strip_orders_watched_streams_then_streams_then_speakers_then_rest() {
        let streams = vec![10, 20, 30, 40];
        let watched = pins(&[20, 40]);
        let participants = vec![1, 2, 3, 4, 10, 20];
        let speaking = pins(&[3, 20]);

        // Overflowing strip (prioritize_speakers = true): watched stream 40 first, then unwatched
        // streams 10 & 30, then speaking users 3 & 20, then quiet users 1, 2, 4, 10.
        assert_eq!(
            order_focus_strip(FocusTarget::Stream(20), &streams, &watched, &participants, &speaking, true),
            vec![
                StripItem::Stream(40),
                StripItem::Stream(10),
                StripItem::Stream(30),
                StripItem::Person(3),
                StripItem::Person(20),
                StripItem::Person(1),
                StripItem::Person(2),
                StripItem::Person(4),
                StripItem::Person(10),
            ]
        );

        // When all mini tiles already fit on screen (prioritize_speakers = false), users stay in
        // stable roster order instead of jumping around while speaking.
        assert_eq!(
            order_focus_strip(FocusTarget::Stream(20), &streams, &watched, &participants, &speaking, false),
            vec![
                StripItem::Stream(40),
                StripItem::Stream(10),
                StripItem::Stream(30),
                StripItem::Person(1),
                StripItem::Person(2),
                StripItem::Person(3),
                StripItem::Person(4),
                StripItem::Person(10),
                StripItem::Person(20),
            ]
        );

        // Focusing person 3 (who is speaking) with overflow: all streams in watched-then-unwatched
        // order, speaking person 20 next, then quiet users 1, 2, 4, 10 (person 3 excluded).
        assert_eq!(
            order_focus_strip(FocusTarget::Person(3), &streams, &watched, &participants, &speaking, true),
            vec![
                StripItem::Stream(20),
                StripItem::Stream(40),
                StripItem::Stream(10),
                StripItem::Stream(30),
                StripItem::Person(20),
                StripItem::Person(1),
                StripItem::Person(2),
                StripItem::Person(4),
                StripItem::Person(10),
            ]
        );

        // Overflow detection matches exact strip geometry.
        assert!(!focus_strip_overflows(0, 800.));
        assert!(!focus_strip_overflows(4, 0.));
        // 4 tiles = 4*160 + 3*10 + 32 = 702 px.
        assert!(!focus_strip_overflows(4, 702.));
        assert!(focus_strip_overflows(4, 701.));
    }
}
