//! The picture pipeline: every picture a message shows (attachment thumbnails and originals,
//! video posters, link-preview images, GIF links) goes through [`Pictures`].
//!
//! - **Keys.** A picture is decoded for one box: [`PicKey`] = where the bytes come from
//!   ([`Source`]) + the box in device pixels + how it fills it. The same attachment drawn in two
//!   boxes (a resize, the viewer) is two decodes of one fetch.
//! - **Who wants what.** The message lists tell the slots which rows are within `NEAR_PX` of the
//!   viewport (`RowSlot::near`); the slots turn those rows into keys and hand them over as an
//!   owner's [`Pictures::set_wants`]. Wanted keys are fetched (visible first, at most
//!   [`Fetcher::lane`]'s count at a time per host), decoded off the UI thread at the box's size,
//!   and kept; a key nobody wants any more is cancelled if it is still fetching or waiting, or
//!   becomes evictable once decoded.
//! - **Memory.** Three byte-bounded LRUs, all in memory only (owner decision: nothing across
//!   restarts, forgotten at sign-out): encoded files ([`ENCODED_BUDGET`], up to
//!   [`MAX_ENCODED_ITEM_BYTES`]: a resize or a later return re-decodes without the network),
//!   large animations ([`LARGE_ANIM_BUDGET`]: encoded files over [`MAX_ENCODED_ITEM_BYTES`] of
//!   pictures that decoded as an animation, oldest dropped first, so scrolling back plays them
//!   without refetching — owner decision a15), and decoded pictures ([`DECODED_BUDGET`] for
//!   pictures no list wants; wanted ones are always kept). An evicted picture leaves the GPU
//!   atlas too (`drop_image`): GPUI never evicts by itself.
//! - **Frames.** Nothing here draws or polls. When a picture arrives the owners that want it
//!   are notified (`cx.notify(list)`): one frame for the swap. Animations advance on one timer
//!   each, only while some list shows them and the window is visible ([`anim`]).
//! - **Too large.** A picture over the decode caps (`decibell_attachments::picture_limits`) is
//!   refused from its header with no pixel buffer ([`decode::DecodeError::TooLarge`]): its source
//!   is then [`Look::TooLarge`] for every box, never fetched or decoded again and never retried
//!   (the views say it is too large instead of offering a retry: owner decision a14). The
//!   sources remembered are bounded ([`TOO_LARGE_KEPT`]) and forgotten at sign-out.
//! - **Placeholders.** ThumbHashes decode on the UI thread (about 20 µs for the ≤ 32 px bitmap,
//!   memoised for 400 hashes as the renderer does): the blur must be in the first frame a row
//!   shows. The bitmap is drawn scaled up by the GPU's bilinear filter, as Chromium scales the
//!   renderer's `background-image` data URL.

pub mod anim;
pub mod decode;
pub mod fetch;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use decibell_attachments::CancellationToken;
use gpui::{App, AppContext as _, Context, Entity, EntityId, Global, RenderImage, SharedString, Subscription, Task, Window};

pub use decode::{DecodeError, Fit, Placement, Spec};
pub use fetch::{Fetcher, Source};

use anim::{FrameSource, Loops};

/// Encoded files kept for re-decoding. Decoded pictures are kept separately, so the encoded
/// copy only saves a refetch when a picture is drawn at a new size, an animation restarts on
/// scroll-back, or a decode was evicted: 8 MiB holds ~100+ thumbnails, while individual files
/// larger than [`MAX_ENCODED_ITEM_BYTES`] decode directly without displacing the cache.
pub const ENCODED_BUDGET: usize = 8 * 1024 * 1024;
/// Largest single encoded item retained in [`Encoded`] (4 MiB).
pub const MAX_ENCODED_ITEM_BYTES: usize = 4 * 1024 * 1024;
/// Encoded files of large animations (GIF / animated WebP over [`MAX_ENCODED_ITEM_BYTES`]) kept
/// in memory so scrolling back plays them without refetching (owner decision a15): 32 MiB in
/// total, oldest dropped first; a single file over this budget is not kept.
pub const LARGE_ANIM_BUDGET: usize = 32 << 20;
/// Unpinned decoded budget while at least one owner actively wants media (12 MiB).
pub const DECODED_BUDGET_ACTIVE: usize = 12 * 1024 * 1024;
/// Unpinned decoded budget when no owner wants any media, e.g. after leaving a channel (4 MiB).
pub const DECODED_BUDGET_IDLE: usize = 4 * 1024 * 1024;
/// Decoded pictures no list wants any more (active-tier alias preserved for callers).
pub const DECODED_BUDGET: usize = DECODED_BUDGET_ACTIVE;
/// Decodes running at once (GPUI's background executor runs other work too; capped at 2 to
/// halve transient full-resolution RGBA decode spikes while scrolling attachment channels). A
/// decode holds its slot until it really ends: a cancelled one that had begun runs to its end
/// (the decoders can't be stopped part-way) and only then frees it; one that hadn't begun is
/// stopped before it does and frees it at once (audit 2, B-15).
pub const DECODES: usize = 2;

/// A decode's state, shared with its background task: the task moves it from `QUEUED` to
/// `RUNNING` as it begins, a cancel from `QUEUED` to `CANCELLED` (then the task never decodes).
const QUEUED: u8 = 0;
const RUNNING: u8 = 1;
const CANCELLED: u8 = 2;

/// Still decodes executing now on any thread, and the most there were at once since the last
/// [`Pictures::take_decode_peak`] (what the tests and the scroll self-tests count).
#[derive(Clone, Default)]
struct ExecutingCount {
    now: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

/// Counts a decode while it lives (a panicking decode included).
struct Executing(ExecutingCount);

impl Executing {
    fn begin(count: ExecutingCount) -> Executing {
        let now = count.now.fetch_add(1, Ordering::Relaxed) + 1;
        count.peak.fetch_max(now, Ordering::Relaxed);
        Executing(count)
    }
}

impl Drop for Executing {
    fn drop(&mut self) {
        self.0.now.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One decode in flight: its task (which hands the result back) and its state.
struct Decoding {
    _task: Task<()>,
    state: Arc<AtomicU8>,
}
/// An animation keeps every frame when they all fit in this; else it decodes as it plays.
pub const ANIM_KEEP_BUDGET: usize = 8 << 20;
/// ThumbHash bitmaps kept (`thumbhash.ts` `DECODED_MAX`).
const PLACEHOLDERS: usize = 400;
/// Sources remembered as over the caps (forgotten all at once past this: one is then fetched and
/// refused again once, if it shows again).
pub const TOO_LARGE_KEPT: usize = 1024;

/// A picture decoded for a box.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PicKey {
    pub source: Source,
    pub w: u32,
    pub h: u32,
    pub fit: Fit,
    pub upscale: bool,
    scale_bits: u32,
}

impl PicKey {
    pub fn new(source: Source, spec: Spec) -> PicKey {
        let (w, h) = spec.device();
        PicKey { source, w, h, fit: spec.fit, upscale: spec.upscale, scale_bits: spec.scale.to_bits() }
    }

    pub fn spec(&self) -> Spec {
        let scale = f32::from_bits(self.scale_bits);
        Spec { width: self.w as f32 / scale, height: self.h as f32 / scale, scale, fit: self.fit, upscale: self.upscale }
    }
}

/// A decoded picture, ready to paint.
#[derive(Clone)]
pub struct Picture {
    pub image: Arc<RenderImage>,
    pub placement: Placement,
    pub natural: (u32, u32),
}

impl Picture {
    /// Paints the picture in its box (`origin` = the box's top-left), rounded by `radius`.
    pub fn paint(&self, origin: gpui::Point<gpui::Pixels>, corners: gpui::Corners<gpui::Pixels>, window: &mut Window) {
        let bounds = self.placement.bounds(origin);
        let _ = window.paint_image(bounds, self.placement.image_bounds(origin), corners, self.image.clone(), 0, false);
    }
}

/// What a key is now.
#[derive(Clone)]
pub enum Look {
    /// Not here (yet): draw the placeholder.
    Waiting,
    Ready(Picture),
    /// The fetch or decode failed.
    Failed(SharedString),
    /// Over the decode caps (see the module doc): nothing to retry, nothing fetched again.
    TooLarge,
}

enum State {
    Waiting,
    Ready(Picture),
    Failed(SharedString),
}

struct Entry {
    state: State,
    /// Decoded bytes (CPU copy; animation frames included).
    bytes: usize,
    /// LRU clock: when a list last wanted it.
    used: u64,
    /// Views to notify when it arrives (beyond the owners that want it).
    waiters: Vec<EntityId>,
    started: Instant,
}

/// A fetch or decode ended for `source` (the embeds re-measure a link picture whose box waits
/// for its size, and drop one that failed).
pub struct Settled {
    pub source: Source,
    pub ok: bool,
}

impl gpui::EventEmitter<Settled> for Pictures {}

/// Who wants pictures: a list's slot (the list's entity and the slot's number), the viewer, a
/// Transfers row…
pub type Owner = (EntityId, u8);

#[derive(Clone)]
pub struct Want {
    pub key: PicKey,
    /// On screen: fetched first, and animated.
    pub visible: bool,
}

enum JobState {
    Queued,
    Running { cancel: CancellationToken, _task: Task<()> },
}

struct Job {
    state: JobState,
    visible: bool,
    lane: SharedString,
    /// Order of arrival: rows are handed over top to bottom, nearest the viewport first.
    seq: u64,
}

/// Counters for the measurements.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub fetched: u64,
    pub fetched_bytes: u64,
    pub decoded: u64,
    /// µs spent decoding (background), summed.
    pub decode_us: u64,
    pub decode_max_us: u64,
    pub cancelled: u64,
    pub evicted: u64,
    pub failed: u64,
    /// Sources refused for their size (see the module doc).
    pub too_large: u64,
    /// Animation frames shown.
    pub frames: u64,
    /// Frames decoded for animations (kept or streamed).
    pub anim_decoded: u64,
    /// Timers alive now (one per playing animation).
    pub playing: usize,
    /// Pictures painted for the first time (their atlas upload is in that paint), and the µs
    /// those first paints took on the UI thread.
    pub uploads: u64,
    pub upload_us: u64,
    pub upload_max_us: u64,
}

struct Anim {
    source: Option<Box<FrameSource>>,
    /// Frame 0 and its delay (its bytes are already counted in `entry.bytes` as `still.bytes`).
    first: (Arc<RenderImage>, Duration),
    /// Every frame so far while they fit [`ANIM_KEEP_BUDGET`]; `complete` once a loop ended
    /// with all of them kept (then nothing decodes any more).
    kept: Vec<(Arc<RenderImage>, Duration)>,
    kept_bytes: usize,
    keeping: bool,
    complete: bool,
    /// Index of the frame shown (into `kept` when complete).
    current: usize,
    current_delay: Duration,
    /// The decoded frame after the current one, while streaming.
    next: Option<(Arc<RenderImage>, Duration)>,
    /// The timer for the current frame ran out: advance as soon as the next frame is here.
    due: bool,
    loops_done: u32,
    loops: Loops,
    finished: bool,
    /// True once off-screen or window-hidden released `source` and extra frames.
    suspended: bool,
    reopening: Option<(Option<CancellationToken>, Task<()>)>,
    timer: Option<Task<()>>,
    decoding: Option<Task<()>>,
    /// Painted since the last advance (else the window doesn't show it: stop).
    painted: bool,
    placement: Placement,
}

/// See the module doc.
pub struct Pictures {
    fetcher: Rc<dyn Fetcher>,
    entries: HashMap<PicKey, Entry>,
    /// Sources refused for their size (see the module doc): no entry, no fetch, no decode.
    too_large: HashSet<Source>,
    encoded: Encoded,
    large_anims: Encoded,
    local_oversized: HashMap<Source, Bytes>,
    wants: HashMap<Owner, Vec<Want>>,
    /// Derived from `wants`: how many owners want each key, and the visible ones.
    pinned: HashMap<PicKey, u32>,
    visible: HashSet<PicKey>,
    jobs: HashMap<Source, Job>,
    running: HashMap<SharedString, usize>,
    decode_queue: VecDeque<(PicKey, Option<Bytes>)>,
    decoding: HashMap<PicKey, Decoding>,
    anims: HashMap<PicKey, Anim>,
    clock: u64,
    decoded_bytes: usize,
    placeholders: Placeholders,
    windows: HashMap<gpui::WindowId, Subscription>,
    window_hidden: bool,
    /// Image ids painted at least once (their first paint uploads them).
    painted_ids: HashSet<gpui::ImageId>,
    /// Screens: fetch (from memory) and decode within the call that asks.
    sync: bool,
    executing: ExecutingCount,
    /// Tests: every decode, once begun, waits for its sender here before it decodes (a decode
    /// that takes as long as the test wants).
    #[cfg(test)]
    pub(crate) hold_decodes: Option<Rc<std::cell::RefCell<Vec<futures::channel::oneshot::Sender<()>>>>>,
    pub stats: Stats,
}

struct Holder(Entity<Pictures>);

impl Global for Holder {}

impl Pictures {
    /// Installs the pipeline with `fetcher` (the core's in the app, a memory one in screens).
    pub fn install(fetcher: Rc<dyn Fetcher>, cx: &mut App) -> Entity<Pictures> {
        let entity = cx.new(|_| Pictures::new(fetcher));
        cx.set_global(Holder(entity.clone()));
        entity
    }

    /// Screens: everything at once (see `sync`).
    pub fn set_sync(&mut self, sync: bool) {
        self.sync = sync;
    }

    pub fn global(cx: &App) -> Option<Entity<Pictures>> {
        cx.try_global::<Holder>().map(|holder| holder.0.clone())
    }

    fn new(fetcher: Rc<dyn Fetcher>) -> Pictures {
        Pictures {
            fetcher,
            entries: HashMap::new(),
            too_large: HashSet::new(),
            encoded: Encoded::with_limits(ENCODED_BUDGET, MAX_ENCODED_ITEM_BYTES),
            large_anims: Encoded::with_limits(LARGE_ANIM_BUDGET, LARGE_ANIM_BUDGET),
            local_oversized: HashMap::new(),
            wants: HashMap::new(),
            pinned: HashMap::new(),
            visible: HashSet::new(),
            jobs: HashMap::new(),
            running: HashMap::new(),
            decode_queue: VecDeque::new(),
            decoding: HashMap::new(),
            anims: HashMap::new(),
            clock: 0,
            decoded_bytes: 0,
            placeholders: Placeholders::default(),
            windows: HashMap::new(),
            window_hidden: false,
            painted_ids: HashSet::new(),
            sync: false,
            executing: ExecutingCount::default(),
            #[cfg(test)]
            hold_decodes: None,
            stats: Stats::default(),
        }
    }

    /// What `key` looks like now (no side effects: call [`Self::request`] for one not wanted).
    pub fn look(&self, key: &PicKey) -> Look {
        if self.too_large.contains(&key.source) {
            return Look::TooLarge;
        }
        match self.entries.get(key).map(|entry| &entry.state) {
            Some(State::Ready(picture)) => Look::Ready(picture.clone()),
            Some(State::Failed(error)) => Look::Failed(error.clone()),
            _ => Look::Waiting,
        }
    }

    /// Whether `source` was refused for its size (every box of it is [`Look::TooLarge`]).
    pub fn is_too_large(&self, source: &Source) -> bool {
        self.too_large.contains(source)
    }

    /// The closest picture of the same source already decoded for another box: shown scaled
    /// while the right size decodes (a resize), so nothing ever flashes back to the blur.
    pub fn stand_in(&self, key: &PicKey) -> Option<Picture> {
        self.entries
            .iter()
            .filter(|(other, entry)| other.source == key.source && other.fit == key.fit && matches!(entry.state, State::Ready(_)))
            .min_by_key(|(other, _)| (other.w as i64 - key.w as i64).abs() + (other.h as i64 - key.h as i64).abs())
            .and_then(|(_, entry)| match &entry.state {
                State::Ready(picture) => Some(picture.clone()),
                _ => None,
            })
    }

    /// The file of `source` now (a copy, a save): from memory when it is there, else fetched
    /// outside the queues (one request, the caller's).
    pub fn fetch_now(&mut self, source: &Source, cx: &mut Context<Self>) -> Task<Result<Bytes, SharedString>> {
        if let Some(bytes) = self.encoded.get(source).or_else(|| self.large_anims.get(source)) {
            return Task::ready(Ok(bytes));
        }
        note_fetch(source, cx);
        self.fetcher.fetch(source, CancellationToken::new(), cx)
    }

    /// Forgets a failure of `key` and asks again (the viewer's Retry). A picture refused for its
    /// size stays refused: nothing is fetched.
    pub fn retry(&mut self, key: &PicKey, view: Option<EntityId>, cx: &mut Context<Self>) {
        if self.entries.get(key).is_some_and(|e| matches!(e.state, State::Failed(_))) {
            self.entries.remove(key);
        }
        self.request(key, view, cx);
    }

    /// Hands over bytes the app holds (see [`Source::Local`]): kept in the encoded LRU when
    /// within [`MAX_ENCODED_ITEM_BYTES`], or staged once for its pending decode. Cheap to repeat.
    pub fn provide(&mut self, source: Source, bytes: Bytes) {
        if self.encoded.map.contains_key(&source) || self.large_anims.map.contains_key(&source) || self.local_oversized.contains_key(&source) {
            return;
        }
        if matches!(source, Source::Local(_)) && bytes.len() > MAX_ENCODED_ITEM_BYTES {
            if self.local_oversized.len() >= 4
                && let Some(oldest) = self.local_oversized.keys().next().cloned()
            {
                self.local_oversized.remove(&oldest);
            }
            self.local_oversized.insert(source, bytes);
            return;
        }
        self.encoded.insert(source, bytes);
    }

    /// Decoded bytes held now (CPU copies), and encoded bytes.
    pub fn bytes(&self) -> (usize, usize) {
        (self.decoded_bytes, self.encoded.total)
    }

    /// Encoded bytes held for large animations (bounded by [`LARGE_ANIM_BUDGET`]).
    pub fn large_anim_bytes(&self) -> usize {
        self.large_anims.total
    }

    /// Current unpinned decoded budget: [`DECODED_BUDGET_ACTIVE`] while any owner wants media,
    /// [`DECODED_BUDGET_IDLE`] when all wanted sets are empty.
    pub fn decoded_budget(&self) -> usize {
        if self.wants.values().any(|keys| !keys.is_empty()) {
            DECODED_BUDGET_ACTIVE
        } else {
            DECODED_BUDGET_IDLE
        }
    }

    /// The keys some owner wants on screen now.
    pub fn visible_keys(&self) -> Vec<PicKey> {
        self.visible.iter().cloned().collect()
    }

    /// Decoded bytes of the ready pictures, counted again from the entries (a check on
    /// [`Self::bytes`]'s running total), and how many there are.
    pub fn ready_bytes(&self) -> (usize, usize) {
        self.entries.values().filter(|e| matches!(e.state, State::Ready(_))).fold((0, 0), |(b, n), e| (b + e.bytes, n + 1))
    }

    /// Decoded bytes of the pictures some owner wants on screen now, and how many of them are in.
    pub fn visible_bytes(&self) -> (usize, usize) {
        self.visible.iter().filter_map(|k| self.entries.get(k)).filter(|e| matches!(e.state, State::Ready(_))).fold((0, 0), |(b, n), e| (b + e.bytes, n + 1))
    }

    /// Decoded bytes of pictures no owner wants (what [`Self::decoded_budget`] bounds).
    pub fn unpinned_bytes(&self) -> usize {
        self.entries.iter().filter(|(k, e)| !self.pinned.contains_key(*k) && e.waiters.is_empty()).map(|(_, e)| e.bytes).sum()
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Still decodes executing now (on any thread).
    pub fn decodes_executing(&self) -> usize {
        self.executing.now.load(Ordering::Relaxed)
    }

    /// The most still decodes that executed at once since the last call; counting starts again.
    pub fn take_decode_peak(&self) -> usize {
        self.executing.peak.swap(self.executing.now.load(Ordering::Relaxed), Ordering::Relaxed)
    }

    /// Fetches in flight or queued.
    pub fn pending(&self) -> usize {
        self.jobs.len() + self.decode_queue.len() + self.decoding.len()
    }

    /// Animations whose timer runs now.
    pub fn playing(&self) -> usize {
        self.anims.values().filter(|anim| anim.timer.is_some()).count()
    }

    /// `view` draws `key` now (a row on screen before the list told its slots, the viewer, a
    /// Transfers row): fetch it if nobody did, and notify `view` when it arrives.
    pub fn request(&mut self, key: &PicKey, view: Option<EntityId>, cx: &mut Context<Self>) {
        self.enter(key, view);
        self.pump(cx);
    }

    /// Records `key` as waiting (with `view` to notify) and queues its fetch or decode, without
    /// starting anything yet.
    fn enter(&mut self, key: &PicKey, view: Option<EntityId>) {
        if self.too_large.contains(&key.source) {
            // Refused for its size: it looks [`Look::TooLarge`] already, nothing to fetch.
            return;
        }
        self.clock += 1;
        let already_wanted = view.is_some_and(|v| {
            self.wants.iter().any(|((entity, _), list)| *entity == v && list.iter().any(|w| &w.key == key))
        });
        let waiter = if already_wanted { None } else { view };
        if let Some(entry) = self.entries.get_mut(key) {
            entry.used = self.clock;
            if let (State::Waiting, Some(view)) = (&entry.state, waiter)
                && !entry.waiters.contains(&view)
            {
                entry.waiters.push(view);
            }
            return;
        }
        log::debug!("[pictures] wanted {:?} at {}×{} device px", key.source, key.w, key.h);
        self.entries.insert(
            key.clone(),
            Entry { state: State::Waiting, bytes: 0, used: self.clock, waiters: waiter.into_iter().collect(), started: Instant::now() },
        );
        self.queue(key);
    }

    /// Replaces what `owner` wants (an empty list: nothing any more).
    pub fn set_wants(&mut self, owner: Owner, wants: Vec<Want>, cx: &mut Context<Self>) {
        let old_wants = self.wants.remove(&owner).unwrap_or_default();
        if !wants.is_empty() {
            self.wants.insert(owner, wants.clone());
        }
        self.pinned.clear();
        self.visible.clear();
        for list in self.wants.values() {
            for want in list {
                *self.pinned.entry(want.key.clone()).or_default() += 1;
                if want.visible {
                    self.visible.insert(want.key.clone());
                }
            }
        }
        // Clear stale `entry.waiters` added by `Tile::paint` (`request(key, Some(view), cx)`)
        // for keys no longer wanted by any slot of `owner.0`, or all entries when `owner.0`
        // leaves completely.
        {
            let still_wanted_by_entity: HashSet<&PicKey> = self
                .wants
                .iter()
                .filter(|((entity, _), _)| *entity == owner.0)
                .flat_map(|(_, list)| list.iter().map(|w| &w.key))
                .collect();
            if wants.is_empty() && still_wanted_by_entity.is_empty() {
                for entry in self.entries.values_mut() {
                    entry.waiters.retain(|w| *w != owner.0);
                }
            } else {
                for old in &old_wants {
                    if !still_wanted_by_entity.contains(&old.key)
                        && let Some(entry) = self.entries.get_mut(&old.key)
                    {
                        entry.waiters.retain(|w| *w != owner.0);
                    }
                }
            }
        }
        // New wants queue; the visible ones jump the fetch queue.
        for want in &wants {
            self.enter(&want.key, None);
            if let Some(job) = self.jobs.get_mut(&want.key.source) {
                job.visible |= want.visible;
            }
        }
        // A failure is forgotten when its row goes: coming back retries (as a remounted
        // `<img>` asks again).
        let pinned = &self.pinned;
        self.entries.retain(|key, entry| !matches!(entry.state, State::Failed(_)) || pinned.contains_key(key));
        self.cancel_unwanted(cx);
        self.update_animations(cx);
        self.evict(cx);
        self.pump(cx);
    }

    fn wanted(&self, key: &PicKey) -> bool {
        self.pinned.contains_key(key) || self.entries.get(key).is_some_and(|entry| !entry.waiters.is_empty())
    }

    /// Waiting keys nobody wants any more go; a fetch whose keys all went is cancelled.
    fn cancel_unwanted(&mut self, _cx: &mut Context<Self>) {
        let gone: Vec<PicKey> = self
            .entries
            .iter()
            .filter(|(key, entry)| matches!(entry.state, State::Waiting) && !self.pinned.contains_key(*key) && entry.waiters.is_empty())
            .map(|(key, _)| key.clone())
            .collect();
        for key in &gone {
            self.entries.remove(key);
            // A decode that hasn't begun is stopped before it does and frees its slot now; one
            // that has begun keeps its slot until it ends (`decoded` then drops its result).
            match self.decoding.get(key) {
                Some(d) if d.state.compare_exchange(QUEUED, CANCELLED, Ordering::AcqRel, Ordering::Acquire).is_err() => {}
                _ => {
                    self.decoding.remove(key);
                    self.stats.cancelled += 1;
                }
            }
        }
        self.decode_queue.retain(|(key, _)| !gone.contains(key));
        let live: HashSet<&Source> = self.entries.iter().filter(|(_, e)| matches!(e.state, State::Waiting)).map(|(k, _)| &k.source).collect();
        let dead: Vec<Source> = self.jobs.keys().filter(|source| !live.contains(source)).cloned().collect();
        for source in dead {
            if let Some(job) = self.jobs.remove(&source)
                && let JobState::Running { cancel, .. } = job.state
            {
                cancel.cancel();
                if let Some(count) = self.running.get_mut(&job.lane) {
                    *count = count.saturating_sub(1);
                }
            }
        }
    }

    fn push_decode(&mut self, key: PicKey, bytes: Option<Bytes>) {
        if let Some(existing) = self.decode_queue.iter_mut().find(|(k, _)| *k == key) {
            if existing.1.is_none() {
                existing.1 = bytes;
            }
            return;
        }
        if self.decoding.contains_key(&key) {
            return;
        }
        if self.visible.contains(&key) {
            self.decode_queue.push_front((key, bytes));
        } else {
            self.decode_queue.push_back((key, bytes));
        }
    }

    /// A waiting key: decode from the encoded copy, or fetch (started by the next [`Self::pump`]).
    fn queue(&mut self, key: &PicKey) {
        if let Some(bytes) = self.local_oversized.remove(&key.source) {
            self.push_decode(key.clone(), Some(bytes));
            return;
        }
        if let Some(bytes) = self.encoded.get(&key.source).or_else(|| self.large_anims.get(&key.source)) {
            self.push_decode(key.clone(), Some(bytes));
            return;
        }
        if !self.jobs.contains_key(&key.source) {
            let (lane, _) = self.fetcher.lane(&key.source);
            let visible = self.visible.contains(key);
            self.clock += 1;
            self.jobs.insert(key.source.clone(), Job { state: JobState::Queued, visible, lane, seq: self.clock });
        }
    }

    /// Starts what the limits allow: decodes (visible first), then fetches (visible first;
    /// a decode whose file was evicted meanwhile queues a fetch).
    fn pump(&mut self, cx: &mut Context<Self>) {
        while self.decoding.len() < DECODES {
            let Some((key, queued_bytes)) = self.decode_queue.pop_front() else { break };
            if !self.wanted(&key) {
                continue;
            }
            let Some(bytes) = queued_bytes.or_else(|| self.encoded.get(&key.source)).or_else(|| self.large_anims.get(&key.source)) else {
                // Evicted meanwhile: fetch again.
                self.queue(&key);
                continue;
            };
            let spec = key.spec();
            let state = Arc::new(AtomicU8::new(QUEUED));
            if self.sync {
                let started = Instant::now();
                let result = decode_any(bytes, spec);
                self.decoding.insert(key.clone(), Decoding { _task: Task::ready(()), state });
                self.decoded(key, result, started.elapsed(), cx);
                continue;
            }
            let flag = state.clone();
            let count = self.executing.clone();
            #[cfg(test)]
            let hold = self.hold_decodes.as_ref().map(|senders| {
                let (tx, rx) = futures::channel::oneshot::channel::<()>();
                senders.borrow_mut().push(tx);
                rx
            });
            let decode = cx.background_spawn(async move {
                // Cancelled before it began: no decode.
                flag.compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire).ok()?;
                let _executing = Executing::begin(count);
                #[cfg(test)]
                if let Some(hold) = hold {
                    let _ = hold.await;
                }
                let started = Instant::now();
                let result = decode_any(bytes, spec);
                Some((result, started.elapsed()))
            });
            let task = cx.spawn({
                let key = key.clone();
                async move |this, cx| {
                    let Some((result, took)) = decode.await else { return };
                    let _ = this.update(cx, |this, cx| this.decoded(key, result, took, cx));
                }
            });
            self.decoding.insert(key, Decoding { _task: task, state });
        }
        loop {
            let next = self
                .jobs
                .iter()
                .filter(|(source, job)| {
                    matches!(job.state, JobState::Queued) && self.running.get(&job.lane).copied().unwrap_or(0) < self.fetcher.lane(source).1
                })
                .max_by_key(|(_, job)| (job.visible, std::cmp::Reverse(job.seq)))
                .map(|(source, _)| source.clone());
            let Some(source) = next else { break };
            note_fetch(&source, cx);
            if self.sync
                && let Some(result) = self.fetcher.fetch_sync(&source)
            {
                let job = self.jobs.get_mut(&source).expect("queued above");
                *self.running.entry(job.lane.clone()).or_default() += 1;
                self.fetched(source, result, cx);
                continue;
            }
            let cancel = CancellationToken::new();
            let fetch = self.fetcher.fetch(&source, cancel.clone(), cx);
            let task = cx.spawn({
                let source = source.clone();
                async move |this, cx| {
                    let result = fetch.await;
                    let _ = this.update(cx, |this, cx| this.fetched(source, result, cx));
                }
            });
            let job = self.jobs.get_mut(&source).expect("queued above");
            *self.running.entry(job.lane.clone()).or_default() += 1;
            job.state = JobState::Running { cancel, _task: task };
        }
    }

    fn fetched(&mut self, source: Source, result: Result<Bytes, SharedString>, cx: &mut Context<Self>) {
        let Some(job) = self.jobs.remove(&source) else { return };
        if let Some(count) = self.running.get_mut(&job.lane) {
            *count = count.saturating_sub(1);
        }
        let waiting: Vec<PicKey> =
            self.entries.iter().filter(|(key, entry)| key.source == source && matches!(entry.state, State::Waiting)).map(|(key, _)| key.clone()).collect();
        match result {
            Ok(bytes) => {
                self.stats.fetched += 1;
                self.stats.fetched_bytes += bytes.len() as u64;
                self.encoded.insert(source, bytes.clone());
                for key in waiting {
                    self.push_decode(key, Some(bytes.clone()));
                }
            }
            Err(error) => {
                self.stats.failed += 1;
                for key in waiting {
                    self.fail(&key, error.clone(), cx);
                }
            }
        }
        self.pump(cx);
    }

    fn fail(&mut self, key: &PicKey, error: SharedString, cx: &mut Context<Self>) {
        log::debug!("[pictures] {:?}: {error}", key.source);
        cx.emit(Settled { source: key.source.clone(), ok: false });
        let Some(entry) = self.entries.get_mut(key) else { return };
        entry.state = State::Failed(error);
        let waiters = std::mem::take(&mut entry.waiters);
        self.notify_for(key, waiters, cx);
    }

    fn decoded(&mut self, key: PicKey, result: Result<Decoded, DecodeError>, took: Duration, cx: &mut Context<Self>) {
        self.decoding.remove(&key);
        let us = took.as_micros() as u64;
        self.stats.decoded += 1;
        self.stats.decode_us += us;
        self.stats.decode_max_us = self.stats.decode_max_us.max(us);
        if !self.wanted(&key) {
            // The row went before its picture arrived.
            self.entries.remove(&key);
            self.stats.cancelled += 1;
            self.pump(cx);
            return;
        }
        match result {
            Ok(decoded) => {
                let picture = Picture { image: Arc::new(decoded.still.image), placement: decoded.still.placement, natural: decoded.still.natural };
                self.clock += 1;
                let used = self.clock;
                if let Some(entry) = self.entries.get_mut(&key) {
                    log::trace!("[pictures] {:?} ready after {:?}", key.source, entry.started.elapsed());
                    entry.state = State::Ready(picture.clone());
                    entry.bytes = decoded.still.bytes;
                    entry.used = used;
                    self.decoded_bytes += decoded.still.bytes;
                    let waiters = std::mem::take(&mut entry.waiters);
                    if let Some(source) = decoded.anim {
                        if source.bytes().len() > MAX_ENCODED_ITEM_BYTES {
                            self.large_anims.insert(key.source.clone(), source.bytes().clone());
                        }
                        self.anims.insert(key.clone(), Anim::new(source, picture, decoded.first_delay));
                    }
                    self.notify_for(&key, waiters, cx);
                }
                cx.emit(Settled { source: key.source.clone(), ok: true });
                self.update_animations(cx);
                self.evict(cx);
            }
            Err(DecodeError::TooLarge) => {
                self.stats.too_large += 1;
                self.refuse(&key.source, cx);
            }
            Err(DecodeError::Failed(error)) => {
                self.stats.failed += 1;
                self.fail(&key, error.into(), cx);
            }
        }
        self.pump(cx);
    }

    /// `source` was refused for its size (by a decode here, or by the viewer's own decode of an
    /// original): every box of it is [`Look::TooLarge`] from now on, its waiting keys go (their
    /// views are told), its file leaves the encoded cache, and nothing of it is fetched or decoded
    /// again.
    pub fn refuse(&mut self, source: &Source, cx: &mut Context<Self>) {
        if self.too_large.contains(source) {
            return;
        }
        log::debug!("[pictures] {source:?}: too large to show");
        if self.too_large.len() >= TOO_LARGE_KEPT {
            self.too_large.clear();
        }
        self.too_large.insert(source.clone());
        self.encoded.remove(source);
        self.large_anims.remove(source);
        self.local_oversized.remove(source);
        self.decode_queue.retain(|(key, _)| &key.source != source);
        let keys: Vec<PicKey> = self.entries.keys().filter(|key| &key.source == source).cloned().collect();
        for key in keys {
            let Some(entry) = self.entries.remove(&key) else { continue };
            let waiters = entry.waiters.clone();
            if matches!(entry.state, State::Ready(_)) {
                self.release(key.clone(), entry, cx);
            }
            self.notify_for(&key, waiters, cx);
        }
        cx.emit(Settled { source: source.clone(), ok: false });
    }

    /// Redraw whoever shows `key`: the owners that want it and the extra waiters.
    fn notify_for(&self, key: &PicKey, waiters: Vec<EntityId>, cx: &mut Context<Self>) {
        let mut views = waiters;
        for (owner, wants) in &self.wants {
            if !views.contains(&owner.0) && wants.iter().any(|want| &want.key == key) {
                views.push(owner.0);
            }
        }
        for view in views {
            notify_view(cx, view);
        }
    }

    /// Unwanted decoded pictures beyond the budget go, least recently wanted first.
    fn evict(&mut self, cx: &mut Context<Self>) {
        let budget = self.decoded_budget();
        let unpinned: usize = self
            .entries
            .iter()
            .filter(|(key, entry)| !self.pinned.contains_key(*key) && entry.waiters.is_empty() && matches!(entry.state, State::Ready(_)))
            .map(|(_, entry)| entry.bytes)
            .sum();
        if unpinned <= budget {
            return;
        }
        let mut candidates: Vec<(u64, PicKey)> = self
            .entries
            .iter()
            .filter(|(key, entry)| !self.pinned.contains_key(*key) && entry.waiters.is_empty() && matches!(entry.state, State::Ready(_)))
            .map(|(key, entry)| (entry.used, key.clone()))
            .collect();
        candidates.sort_by_key(|(used, _)| *used);
        let mut over = unpinned - budget;
        for (_, key) in candidates {
            if over == 0 {
                break;
            }
            if let Some(entry) = self.entries.remove(&key) {
                over = over.saturating_sub(entry.bytes);
                self.release(key, entry, cx);
            }
        }
    }

    fn release(&mut self, key: PicKey, entry: Entry, cx: &mut App) {
        self.decoded_bytes = self.decoded_bytes.saturating_sub(entry.bytes);
        self.stats.evicted += 1;
        let mut images: Vec<Arc<RenderImage>> = Vec::new();
        let mut push_unique = |img: Arc<RenderImage>| {
            if !images.iter().any(|existing| existing.id == img.id) {
                images.push(img);
            }
        };
        if let State::Ready(picture) = entry.state {
            push_unique(picture.image);
        }
        if let Some(mut anim) = self.anims.remove(&key) {
            if let Some((Some(cancel), _)) = anim.reopening.take() {
                cancel.cancel();
            }
            push_unique(anim.first.0);
            for (image, _) in anim.kept {
                push_unique(image);
            }
            if let Some((image, _)) = anim.next {
                push_unique(image);
            }
        }
        for image in &images {
            self.painted_ids.remove(&image.id);
        }
        drop_images(images, cx);
    }

    /// Forgets everything (sign-out): pictures, files, timers.
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        let entries: Vec<(PicKey, Entry)> = self.entries.drain().collect();
        for (key, entry) in entries {
            self.release(key, entry, cx);
        }
        for (_, job) in self.jobs.drain() {
            if let JobState::Running { cancel, .. } = job.state {
                cancel.cancel();
            }
        }
        self.running.clear();
        self.decode_queue.clear();
        // Decodes that began keep their slots until they end (their results find no entry).
        self.decoding.retain(|_, d| d.state.compare_exchange(QUEUED, CANCELLED, Ordering::AcqRel, Ordering::Acquire).is_err());
        self.encoded = Encoded::with_limits(ENCODED_BUDGET, MAX_ENCODED_ITEM_BYTES);
        self.large_anims = Encoded::with_limits(LARGE_ANIM_BUDGET, LARGE_ANIM_BUDGET);
        self.local_oversized.clear();
        self.too_large.clear();
        self.wants.clear();
        self.pinned.clear();
        self.visible.clear();
        self.decoded_bytes = 0;
        let placeholders = std::mem::take(&mut self.placeholders);
        drop_images(placeholders.order.into_iter().filter_map(|hash| placeholders.map.get(&hash).cloned().flatten()).collect(), cx);
    }

    // ── Placeholders ─────────────────────────────────────────────────────────────────────────

    /// The ThumbHash `hash` (base64) as a small bordered bitmap with its decoded size, memoised.
    /// `None` for an empty or malformed hash (the flat fill shows instead).
    pub fn placeholder(&mut self, hash: &str, cx: &mut App) -> Option<(Arc<RenderImage>, (u32, u32))> {
        if hash.is_empty() {
            return None;
        }
        if let Some(found) = self.placeholders.map.get(hash) {
            return found.clone().map(|image| {
                let size = image.size(0);
                (image, (size.width.0 as u32 - 2, size.height.0 as u32 - 2))
            });
        }
        let decoded = decibell_attachments::thumbhash::decode_b64(hash).and_then(|d| {
            let rgba = image::RgbaImage::from_raw(d.width, d.height, d.rgba)?;
            Some(Arc::new(decode::render_image(&rgba)))
        });
        let key: SharedString = SharedString::from(hash.to_string());
        self.placeholders.map.insert(key.clone(), decoded.clone());
        self.placeholders.order.push_back(key);
        if self.placeholders.order.len() > PLACEHOLDERS {
            // A quarter at once, as the renderer trims its map.
            let mut gone = Vec::new();
            for _ in 0..PLACEHOLDERS / 4 {
                if let Some(old) = self.placeholders.order.pop_front()
                    && let Some(Some(image)) = self.placeholders.map.remove(&old)
                {
                    gone.push(image);
                }
            }
            // Painted this frame perhaps: dropped from the atlas after it.
            cx.defer(move |cx| drop_images(gone, cx));
        }
        decoded.map(|image| {
            let size = image.size(0);
            (image, (size.width.0 as u32 - 2, size.height.0 as u32 - 2))
        })
    }

    // ── Animations ───────────────────────────────────────────────────────────────────────────

    /// Whether `image` was painted before (its upload done); records it.
    pub fn first_paint(&mut self, image: &RenderImage) -> bool {
        if self.painted_ids.len() > 4096 {
            // Ids of pictures long gone (released ones are removed): start over.
            self.painted_ids.clear();
        }
        self.painted_ids.insert(image.id)
    }

    /// The first paint of a picture took `us` (its upload to the atlas included).
    pub fn note_upload(&mut self, us: u64) {
        self.stats.uploads += 1;
        self.stats.upload_us += us;
        self.stats.upload_max_us = self.stats.upload_max_us.max(us);
    }

    /// The tile of an animated key painted: it is on screen in a visible window.
    pub fn painted(&mut self, key: &PicKey, window: &mut Window, cx: &mut Context<Self>) {
        let handle = window.window_handle().window_id();
        if let std::collections::hash_map::Entry::Vacant(slot) = self.windows.entry(handle) {
            let pictures = cx.entity().downgrade();
            let subscription = window.observe_window_visibility(move |visibility, _, cx| {
                let _ = pictures.update(cx, |this, cx| {
                    this.window_hidden = !visibility.is_visible();
                    this.update_animations(cx);
                });
            });
            slot.insert(subscription);
        }
        if let Some(anim) = self.anims.get_mut(key) {
            anim.painted = true;
            if anim.timer.is_none() && !anim.finished && self.visible.contains(key) && !self.window_hidden {
                let (key, this) = (key.clone(), cx.weak_entity());
                cx.defer(move |cx| {
                    let _ = this.update(cx, |this, cx| this.update_animations_for(&key, cx));
                });
            }
        }
    }

    fn update_animations(&mut self, cx: &mut Context<Self>) {
        let keys: Vec<PicKey> = self.anims.keys().cloned().collect();
        for key in keys {
            self.update_animations_for(&key, cx);
        }
        self.stats.playing = self.playing();
    }

    /// Starts or stops `key`'s timer: it runs only while a list shows the picture and the
    /// window is visible. When off-screen or hidden, all extra animation frames and the
    /// full-canvas [`FrameSource`] are released, leaving only frame 0 in `self.entries`.
    fn update_animations_for(&mut self, key: &PicKey, cx: &mut Context<Self>) {
        let should = self.visible.contains(key) && !self.window_hidden;
        if !should {
            self.suspend_anim(key, cx);
            return;
        }
        let Some(anim) = self.anims.get_mut(key) else { return };
        if anim.finished {
            anim.timer = None;
            anim.due = false;
            return;
        }
        if anim.suspended {
            if anim.reopening.is_none() {
                self.reopen_anim(key, cx);
            }
            return;
        }
        if anim.timer.is_some() || anim.due {
            return;
        }
        anim.painted = true;
        self.arm(key, cx);
        self.prefetch_frame(key, cx);
    }

    fn suspend_anim(&mut self, key: &PicKey, cx: &mut Context<Self>) {
        let Some(anim) = self.anims.get_mut(key) else { return };
        anim.timer = None;
        anim.due = false;
        anim.painted = false;
        anim.decoding = None;
        if let Some((Some(cancel), _)) = anim.reopening.take() {
            cancel.cancel();
        }
        anim.source = None;
        let first_image = anim.first.0.clone();
        let first_id = first_image.id;
        let mut gone: Vec<Arc<RenderImage>> = Vec::new();
        let push_gone = |img: Arc<RenderImage>, gone: &mut Vec<Arc<RenderImage>>| {
            if img.id != first_id && !gone.iter().any(|g| g.id == img.id) {
                gone.push(img);
            }
        };
        if let Some((img, _)) = anim.next.take() {
            push_gone(img, &mut gone);
        }
        for (img, _) in anim.kept.drain(..) {
            push_gone(img, &mut gone);
        }
        let freed_bytes = std::mem::take(&mut anim.kept_bytes);
        anim.keeping = true;
        anim.complete = false;
        anim.current = 0;
        anim.current_delay = anim.first.1;
        anim.loops_done = 0;
        anim.finished = false;
        anim.suspended = true;

        if freed_bytes > 0 {
            self.decoded_bytes = self.decoded_bytes.saturating_sub(freed_bytes);
        }
        if let Some(entry) = self.entries.get_mut(key) {
            if freed_bytes > 0 {
                entry.bytes = entry.bytes.saturating_sub(freed_bytes);
            }
            if let State::Ready(picture) = &mut entry.state {
                let previous = std::mem::replace(&mut picture.image, first_image);
                push_gone(previous, &mut gone);
            }
        }
        for img in &gone {
            self.painted_ids.remove(&img.id);
        }
        if !gone.is_empty() {
            drop_images(gone, cx);
        }
    }

    fn reopen_anim(&mut self, key: &PicKey, cx: &mut Context<Self>) {
        let cached = self.encoded.get(&key.source).or_else(|| self.large_anims.get(&key.source));
        if self.sync {
            let bytes = cached.or_else(|| self.fetcher.fetch_sync(&key.source).and_then(Result::ok));
            if let Some(bytes) = bytes
                && let Ok(Some(mut source)) = FrameSource::open(bytes)
                && source.next_frame().is_ok()
            {
                if source.bytes().len() > MAX_ENCODED_ITEM_BYTES {
                    self.large_anims.insert(key.source.clone(), source.bytes().clone());
                }
                self.anim_reopened(key, Ok(Box::new(source)), cx);
            }
            return;
        }
        if let Some(bytes) = cached {
            let open = cx.background_spawn(async move {
                let mut source = FrameSource::open(bytes)?.ok_or_else(|| String::from("not an animation"))?;
                source.next_frame()?;
                Ok::<Box<FrameSource>, String>(Box::new(source))
            });
            let key_clone = key.clone();
            let task = cx.spawn(async move |this, cx| {
                let opened = open.await;
                let _ = this.update(cx, |this, cx| this.anim_reopened(&key_clone, opened, cx));
            });
            if let Some(anim) = self.anims.get_mut(key) {
                anim.reopening = Some((None, task));
            }
            return;
        }
        let cancel = CancellationToken::new();
        note_fetch(&key.source, cx);
        let fetch = self.fetcher.fetch(&key.source, cancel.clone(), cx);
        let source_key = key.source.clone();
        let key_clone = key.clone();
        let task = cx.spawn(async move |this, cx| {
            let bytes = match fetch.await {
                Ok(bytes) => bytes,
                Err(_) => {
                    let _ = this.update(cx, |this, _| {
                        if let Some(anim) = this.anims.get_mut(&key_clone) {
                            anim.reopening = None;
                        }
                    });
                    return;
                }
            };
            let _ = this.update(cx, |this, _| {
                this.stats.fetched += 1;
                this.stats.fetched_bytes += bytes.len() as u64;
                if !this.too_large.contains(&source_key) {
                    if bytes.len() > MAX_ENCODED_ITEM_BYTES {
                        this.large_anims.insert(source_key, bytes.clone());
                    } else {
                        this.encoded.insert(source_key, bytes.clone());
                    }
                }
            });
            let opened = cx
                .background_spawn(async move {
                    let mut source = FrameSource::open(bytes)?.ok_or_else(|| String::from("not an animation"))?;
                    source.next_frame()?;
                    Ok::<Box<FrameSource>, String>(Box::new(source))
                })
                .await;
            let _ = this.update(cx, |this, cx| this.anim_reopened(&key_clone, opened, cx));
        });
        if let Some(anim) = self.anims.get_mut(key) {
            anim.reopening = Some((Some(cancel), task));
        }
    }

    fn anim_reopened(&mut self, key: &PicKey, opened: Result<Box<FrameSource>, String>, cx: &mut Context<Self>) {
        let should = self.visible.contains(key) && !self.window_hidden;
        let Some(anim) = self.anims.get_mut(key) else { return };
        anim.reopening = None;
        if !should {
            return;
        }
        match opened {
            Ok(source) => {
                anim.source = Some(source);
                anim.kept.clear();
                anim.kept.push(anim.first.clone());
                anim.kept_bytes = 0;
                anim.keeping = true;
                anim.complete = false;
                anim.current = 0;
                anim.current_delay = anim.first.1;
                anim.suspended = false;
                anim.painted = true;
                self.arm(key, cx);
                self.prefetch_frame(key, cx);
                self.stats.playing = self.playing();
            }
            Err(_) => {
                anim.finished = true;
            }
        }
    }

    fn arm(&mut self, key: &PicKey, cx: &mut Context<Self>) {
        let Some(anim) = self.anims.get_mut(key) else { return };
        let delay = anim.current_delay;
        let key = key.clone();
        anim.timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |this, cx| this.tick(&key, cx));
        }));
    }

    fn tick(&mut self, key: &PicKey, cx: &mut Context<Self>) {
        let Some(anim) = self.anims.get_mut(key) else { return };
        anim.timer = None;
        if !anim.painted {
            // Nothing drew the last frame: the window doesn't show it (minimised, covered on a
            // compositor that stops frames). The next paint starts it again.
            self.stats.playing = self.playing();
            return;
        }
        anim.due = true;
        self.advance(key, cx);
    }

    /// Shows the next frame if it is decoded and due.
    fn advance(&mut self, key: &PicKey, cx: &mut Context<Self>) {
        let Some(anim) = self.anims.get_mut(key) else { return };
        if !anim.due {
            return;
        }
        let next = if anim.complete {
            let index = (anim.current + 1) % anim.kept.len().max(1);
            if index == 0 {
                anim.loops_done += 1;
            }
            anim.current = index;
            anim.kept.get(index).cloned()
        } else {
            anim.next.take()
        };
        if let Loops::Times(times) = anim.loops
            && anim.loops_done >= times
        {
            anim.finished = true;
            anim.due = false;
            anim.source = None;
            return;
        }
        let Some((image, delay)) = next else {
            // Not decoded yet: shown when it is.
            self.prefetch_frame(key, cx);
            return;
        };
        anim.due = false;
        anim.painted = false;
        anim.current_delay = delay;
        let first_id = anim.first.0.id;
        let keeps_previous = anim.keeping || anim.complete;
        let previous = self.entries.get_mut(key).and_then(|entry| match &mut entry.state {
            State::Ready(picture) => Some(std::mem::replace(&mut picture.image, image.clone())),
            _ => None,
        });
        // A streamed frame leaves the atlas once the next one shows; kept frames and frame 0 stay.
        if let (Some(previous), false) = (previous, keeps_previous)
            && previous.id != first_id
            && previous.id != image.id
        {
            self.painted_ids.remove(&previous.id);
            cx.defer(move |cx| drop_images(vec![previous], cx));
        }
        self.stats.frames += 1;
        self.notify_for(key, Vec::new(), cx);
        self.arm(key, cx);
        self.prefetch_frame(key, cx);
    }

    /// Decodes the frame after the current one in the background (unless every frame is kept
    /// or one is already on its way).
    fn prefetch_frame(&mut self, key: &PicKey, cx: &mut Context<Self>) {
        let Some(anim) = self.anims.get_mut(key) else { return };
        if anim.complete || anim.suspended || anim.next.is_some() || anim.decoding.is_some() || anim.finished {
            return;
        }
        let Some(mut source) = anim.source.take() else { return };
        let placement = anim.placement;
        let task = cx.background_spawn(async move {
            let mut looped = false;
            let frame = match source.next_frame() {
                Ok(Some(frame)) => Ok(Some(frame)),
                Ok(None) => {
                    looped = true;
                    source.restart().and_then(|_| source.next_frame())
                }
                Err(e) => Err(e),
            };
            let frame = frame.map(|frame| {
                frame.map(|(rgba, delay)| {
                    let fitted = decode::fit_pixels(&rgba, &placement);
                    (decode::render_image(&fitted), delay, ((fitted.width() + 2) * (fitted.height() + 2) * 4) as usize)
                })
            });
            (source, frame, looped)
        });
        let key = key.clone();
        anim.decoding = Some(cx.spawn(async move |this, cx| {
            let (source, frame, looped) = task.await;
            let _ = this.update(cx, |this, cx| this.frame_decoded(&key, source, frame, looped, cx));
        }));
    }

    #[allow(clippy::type_complexity)]
    fn frame_decoded(
        &mut self,
        key: &PicKey,
        source: Box<FrameSource>,
        frame: Result<Option<(RenderImage, Duration, usize)>, String>,
        looped: bool,
        cx: &mut Context<Self>,
    ) {
        let should = self.visible.contains(key) && !self.window_hidden;
        let Some(anim) = self.anims.get_mut(key) else { return };
        anim.decoding = None;
        if !should || anim.suspended {
            return;
        }
        anim.source = Some(source);
        self.stats.anim_decoded += 1;
        let (image, delay, bytes) = match frame {
            Ok(Some(frame)) => frame,
            // A broken frame or an empty file: stay on what shows.
            _ => {
                anim.finished = true;
                anim.timer = None;
                anim.source = None;
                return;
            }
        };
        let image = Arc::new(image);
        if looped {
            anim.loops_done += 1;
            if anim.keeping {
                // The whole loop fitted: play it from memory from now on.
                anim.complete = true;
                anim.source = None;
                anim.current = anim.kept.len().saturating_sub(1);
                // The frame just decoded is frame 0 again, which is kept already.
                cx.defer(move |cx| drop_images(vec![image], cx));
                self.advance(key, cx);
                return;
            }
        }
        if anim.keeping {
            if anim.kept_bytes + bytes <= ANIM_KEEP_BUDGET {
                anim.kept.push((image.clone(), delay));
                anim.kept_bytes += bytes;
            } else {
                // Too long to keep: from now on frames are decoded as they play.
                anim.keeping = false;
                let first_id = anim.first.0.id;
                let current_id = self.entries.get(key).and_then(|entry| match &entry.state {
                    State::Ready(picture) => Some(picture.image.id),
                    _ => None,
                });
                let mut gone: Vec<Arc<RenderImage>> = Vec::new();
                for (img, _) in anim.kept.drain(..) {
                    if img.id != first_id && Some(img.id) != current_id && !gone.iter().any(|g| g.id == img.id) {
                        self.painted_ids.remove(&img.id);
                        gone.push(img);
                    }
                }
                self.decoded_bytes = self.decoded_bytes.saturating_sub(anim.kept_bytes);
                if let Some(entry) = self.entries.get_mut(key) {
                    entry.bytes = entry.bytes.saturating_sub(anim.kept_bytes);
                }
                anim.kept_bytes = 0;
                if !gone.is_empty() {
                    cx.defer(move |cx| drop_images(gone, cx));
                }
            }
        }
        if let Some(anim) = self.anims.get_mut(key) {
            if anim.keeping {
                self.decoded_bytes += bytes;
                if let Some(entry) = self.entries.get_mut(key) {
                    entry.bytes += bytes;
                }
            }
            anim.next = Some((image, delay));
        }
        self.advance(key, cx);
    }
}

impl Anim {
    fn new(source: Box<FrameSource>, first: Picture, first_delay: Duration) -> Anim {
        let loops = source.loops;
        let first_pair = (first.image.clone(), first_delay);
        Anim {
            source: Some(source),
            first: first_pair.clone(),
            kept: vec![first_pair],
            kept_bytes: 0,
            keeping: true,
            complete: false,
            current: 0,
            current_delay: first_delay,
            next: None,
            due: false,
            loops_done: 0,
            loops,
            finished: false,
            suspended: false,
            reopening: None,
            timer: None,
            decoding: None,
            painted: false,
            placement: first.placement,
        }
    }
}

/// Self-tests: every fetch the pipeline starts (the queue's, [`Pictures::fetch_now`]'s) records its
/// source here while the global is set, so a test can tell what was fetched and when.
#[derive(Default)]
pub struct FetchLog {
    pub sources: std::cell::RefCell<Vec<Source>>,
}

impl Global for FetchLog {}

fn note_fetch(source: &Source, cx: &App) {
    if let Some(log) = cx.try_global::<FetchLog>() {
        log.sources.borrow_mut().push(source.clone());
    }
}

/// Redraws `view` (a list, the viewer) from inside the store's update.
fn notify_view(cx: &mut App, view: EntityId) {
    cx.notify(view);
}

fn drop_images(images: Vec<Arc<RenderImage>>, cx: &mut App) {
    for image in images {
        cx.drop_image(image, None);
    }
}

/// What a decode produced: the still (an animation's first frame) and, for an animation, its
/// frame source positioned after that frame.
struct Decoded {
    still: decode::Still,
    anim: Option<Box<FrameSource>>,
    first_delay: Duration,
}

/// A `data:image/…;base64,…` picture (a community's, from central) as a key drawn in a
/// `w` × `h` box (`object-cover`): its bytes handed over as a local file.
pub fn data_url_key(data: &str, w: f32, h: f32, scale: f32, cx: &mut App) -> Option<PicKey> {
    use base64::Engine as _;
    use std::hash::{Hash, Hasher};
    let pictures = Pictures::global(cx)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut hasher);
    let source = Source::Local(hasher.finish());
    let key = PicKey::new(source.clone(), Spec { width: w, height: h, scale, fit: Fit::Cover, upscale: true });
    let needs = {
        let p = pictures.read(cx);
        !p.entries.contains_key(&key)
            && !p.encoded.map.contains_key(&source)
            && !p.large_anims.map.contains_key(&source)
            && !p.local_oversized.contains_key(&source)
    };
    if needs {
        let payload = data.split_once(',').map(|(_, p)| p)?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(payload).ok()?;
        pictures.update(cx, |p, _| p.provide(source, Bytes::from(bytes)));
    }
    Some(key)
}

fn decode_any(bytes: Bytes, spec: Spec) -> Result<Decoded, DecodeError> {
    // Over the caps by its header: refused before either decoder sees it (a header the probe
    // can't read is left to the decoders, which say what is wrong with it).
    if let Ok(probe) = decibell_attachments::picture_limits::probe(&bytes) {
        probe.check()?;
    }
    if matches!(decode::sniff(&bytes), decode::Kind::Gif | decode::Kind::WebP)
        && let Some(mut source) = FrameSource::open(bytes.clone())?
    {
        let (first, delay) = source.next_frame()?.ok_or("an animation without frames")?;
        let placement = decode::place(spec, source.size);
        let fitted = decode::fit_pixels(&first, &placement);
        drop(first);
        let still = decode::Still {
            bytes: ((fitted.width() + 2) * (fitted.height() + 2) * 4) as usize,
            image: decode::render_image(&fitted),
            placement,
            natural: source.size,
        };
        drop(fitted);
        // One frame: a still after all (peeked on the single open decoder).
        let animated = source.has_second_frame()?;
        return Ok(Decoded { still, anim: animated.then(|| Box::new(source)), first_delay: delay });
    }
    Ok(Decoded { still: decode::decode_still(&bytes, spec)?, anim: None, first_delay: Duration::ZERO })
}

// ── The encoded LRU ─────────────────────────────────────────────────────────────────────────

/// Files by source, counted by `len()`. That is what they hold because the fetchers hand over
/// buffers of exactly the file's size (`Attachments::fetch_all`, `RemoteImages::fetch`; a
/// `Bytes` made from a `Vec` keeps the whole capacity), local files are copied at their length,
/// and a kept file shares its buffer with the animation playing it (no copy).
struct Encoded {
    map: HashMap<Source, (Bytes, u64)>,
    order: BTreeMap<u64, Source>,
    tick: u64,
    total: usize,
    budget: usize,
    max_item: usize,
}

impl Encoded {
    fn with_limits(budget: usize, max_item: usize) -> Self {
        Self { map: HashMap::new(), order: BTreeMap::new(), tick: 0, total: 0, budget, max_item }
    }

    fn get(&mut self, source: &Source) -> Option<Bytes> {
        let (bytes, tick) = self.map.get_mut(source)?;
        self.order.remove(tick);
        self.tick += 1;
        *tick = self.tick;
        self.order.insert(self.tick, source.clone());
        Some(bytes.clone())
    }

    fn remove(&mut self, source: &Source) {
        if let Some((old, tick)) = self.map.remove(source) {
            self.order.remove(&tick);
            self.total -= old.len();
        }
    }

    fn insert(&mut self, source: Source, bytes: Bytes) {
        self.remove(&source);
        if bytes.len() > self.max_item {
            return;
        }
        self.tick += 1;
        self.total += bytes.len();
        self.order.insert(self.tick, source.clone());
        self.map.insert(source, (bytes, self.tick));
        while self.total > self.budget {
            let Some((_, oldest)) = self.order.pop_first() else { break };
            if let Some((bytes, _)) = self.map.remove(&oldest) {
                self.total -= bytes.len();
            }
        }
    }
}

#[derive(Default)]
struct Placeholders {
    map: HashMap<SharedString, Option<Arc<RenderImage>>>,
    order: VecDeque<SharedString>,
}

#[cfg(test)]
mod tests;
