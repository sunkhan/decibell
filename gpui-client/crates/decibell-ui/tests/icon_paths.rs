//! Audit 2, B-11: in the Pure Black themes (the default) every icon a list row paints — hover
//! actions, reply glyphs, locks, a code block's buttons — and every kit `Icon` built a `String`
//! for its `#stroke-scale=` path on every paint. The path is built once per (icon, scale) now; a
//! scroll of the list, frame after frame over rows full of icons, allocates nothing for them.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use decibell_ui::{IconName, scaled_icon_path};

struct Counting;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn note() {
    let _ = COUNTING.try_with(|on| {
        if on.get() {
            let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        }
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note();
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note();
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Allocations `f` made on this thread.
fn allocations(f: impl FnOnce()) -> usize {
    ALLOCATIONS.with(|n| n.set(0));
    COUNTING.with(|c| c.set(true));
    f();
    COUNTING.with(|c| c.set(false));
    ALLOCATIONS.with(Cell::get)
}

/// The icons a screen of message rows paints: per row the hover bar's actions, a reply glyph, a
/// lock and a code block's buttons; twenty rows.
fn screen() -> Vec<IconName> {
    let row = [
        IconName::ChatReply,
        IconName::ChatEdit,
        IconName::ChatTrash,
        IconName::SettingsLock,
        IconName::SettingsLink,
        IconName::ChevronRight,
    ];
    (0..20).flat_map(|_| row).collect()
}

#[test]
fn a_scroll_paints_its_icons_without_allocating() {
    const PURE_BLACK_SCALE: Option<f32> = Some(0.75);
    let icons = screen();
    // The first frame builds each path once.
    let first = allocations(|| {
        for name in &icons {
            std::hint::black_box(scaled_icon_path(*name, PURE_BLACK_SCALE));
        }
    });
    // Each distinct path once (its text, the shared string, the map growing): a few allocations
    // per icon, not per paint.
    assert!(first <= 6 * 6, "the first frame allocated {first} times for 6 distinct icons");
    eprintln!("first frame: {first} allocations for {} icons (6 distinct)", icons.len());
    // Then 600 frames of a scroll (10 s at 60 fps): nothing.
    let scroll = allocations(|| {
        for _ in 0..600 {
            for name in &icons {
                std::hint::black_box(scaled_icon_path(*name, PURE_BLACK_SCALE));
            }
        }
    });
    assert_eq!(scroll, 0, "{scroll} allocations for icon paths over 600 frames");
    // The path is the one the asset loader reads.
    assert_eq!(&*scaled_icon_path(IconName::ChatReply, PURE_BLACK_SCALE), &format!("{}#stroke-scale=0.75", IconName::ChatReply.path()));
    // A theme without a scale: the file's own path, never built.
    assert_eq!(allocations(|| drop(std::hint::black_box(scaled_icon_path(IconName::ChatReply, None)))), 0);
    // What it replaced: a `String` per icon per frame.
    let before = allocations(|| {
        for name in &icons {
            let path: gpui::SharedString = format!("{}#stroke-scale={}", name.path(), 0.75).into();
            std::hint::black_box(path);
        }
    });
    assert!(before >= icons.len(), "{before}");
}
