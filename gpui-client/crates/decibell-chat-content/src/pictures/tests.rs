use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Cursor;

use gpui::TestAppContext;
use image::{Rgba, RgbaImage};

use super::*;

/// An answer held back: what was asked, where the answer goes, and the request's cancellation.
type HeldAnswer = (Source, futures::channel::oneshot::Sender<Result<Bytes, SharedString>>, CancellationToken);

/// A fetcher from memory that records what was asked and can hold answers back.
#[derive(Default)]
struct Fake {
    files: RefCell<HashMap<Source, Bytes>>,
    asked: RefCell<Vec<Source>>,
    hold: RefCell<bool>,
    held: RefCell<Vec<HeldAnswer>>,
}

struct FakeFetcher(Rc<Fake>);

impl Fetcher for FakeFetcher {
    fn fetch(&self, source: &Source, cancel: CancellationToken, cx: &mut App) -> Task<Result<Bytes, SharedString>> {
        self.0.asked.borrow_mut().push(source.clone());
        let found = self.0.files.borrow().get(source).cloned().ok_or(SharedString::new_static("HTTP 404"));
        if *self.0.hold.borrow() {
            let (tx, rx) = futures::channel::oneshot::channel();
            self.0.held.borrow_mut().push((source.clone(), tx, cancel));
            return cx.background_spawn(async move { rx.await.unwrap_or(Err(SharedString::new_static("dropped"))) });
        }
        Task::ready(found)
    }
}

fn png(w: u32, h: u32, color: [u8; 4]) -> Bytes {
    let mut out = Vec::new();
    RgbaImage::from_pixel(w, h, Rgba(color)).write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
    Bytes::from(out)
}

fn attachment(id: i64) -> Source {
    Source::Attachment { server: "1".into(), id, thumb: 640 }
}

fn key(id: i64, w: f32) -> PicKey {
    PicKey::new(attachment(id), Spec { width: w, height: w * 0.5, scale: 1., fit: Fit::Contain, upscale: true })
}

fn setup(cx: &mut TestAppContext) -> (Rc<Fake>, Entity<Pictures>) {
    let fake = Rc::new(Fake::default());
    let pictures = cx.update(|cx| Pictures::install(Rc::new(FakeFetcher(fake.clone())), cx));
    (fake, pictures)
}

fn owner(cx: &mut TestAppContext) -> Owner {
    let view = cx.update(|cx| cx.new(|_| ()));
    (view.entity_id(), 0)
}

#[gpui::test]
fn a_wanted_picture_is_fetched_decoded_at_its_box_and_kept(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    fake.files.borrow_mut().insert(attachment(1), png(640, 320, [200, 10, 10, 255]));
    let list = owner(cx);
    let k = key(1, 300.);
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: true }], cx));
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&k)), Look::Waiting));
    cx.run_until_parked();
    let Look::Ready(picture) = pictures.read_with(cx, |p, _| p.look(&k)) else { panic!("not decoded") };
    // Decoded at the box (300 × 150), not at the file's 640 × 320; one texel of border.
    assert_eq!(picture.placement.out, (300, 150));
    assert_eq!(picture.image.size(0).width.0, 302);
    assert_eq!(picture.natural, (640, 320));
    let (decoded, encoded) = pictures.read_with(cx, |p, _| p.bytes());
    assert_eq!(decoded, 302 * 152 * 4);
    assert!(encoded > 0);
    // Wanted again (another frame of the list): no second fetch.
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: true }], cx));
    cx.run_until_parked();
    assert_eq!(fake.asked.borrow().len(), 1);
    // The same file in another box: decoded again from memory, not fetched.
    let bigger = key(1, 400.);
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: bigger.clone(), visible: true }], cx));
    // While it decodes, the 300 px one stands in.
    assert!(pictures.read_with(cx, |p, _| p.stand_in(&bigger)).is_some());
    cx.run_until_parked();
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&bigger)), Look::Ready(_)));
    assert_eq!(fake.asked.borrow().len(), 1);
}

#[gpui::test]
fn a_row_that_leaves_cancels_its_fetch(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    *fake.hold.borrow_mut() = true;
    fake.files.borrow_mut().insert(attachment(2), png(64, 32, [0, 0, 0, 255]));
    let list = owner(cx);
    let k = key(2, 64.);
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: false }], cx));
    cx.run_until_parked();
    assert_eq!(fake.held.borrow().len(), 1);
    pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
    let (_, _, cancel) = fake.held.borrow_mut().pop().unwrap();
    assert!(cancel.is_cancelled());
    assert_eq!(pictures.read_with(cx, |p, _| (p.entry_count(), p.pending())), (0, 0));
}

#[gpui::test]
fn at_most_six_fetches_per_community_visible_first(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    *fake.hold.borrow_mut() = true;
    let list = owner(cx);
    let mut wants: Vec<Want> = (1..=8).map(|id| Want { key: key(id, 100.), visible: false }).collect();
    wants.push(Want { key: key(9, 100.), visible: true });
    pictures.update(cx, |p, cx| p.set_wants(list, wants, cx));
    cx.run_until_parked();
    let asked = fake.asked.borrow().clone();
    assert_eq!(asked.len(), 6);
    assert_eq!(asked[0], attachment(9), "the visible one first");
}

#[gpui::test]
fn unwanted_pictures_are_evicted_past_the_budget(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    // Each decode is 1002 × 502 × 4 ≈ 2 MB: past both the 12 MiB active and 4 MiB idle budgets.
    for id in 1..=20 {
        fake.files.borrow_mut().insert(attachment(id), png(1000, 500, [id as u8, 0, 0, 255]));
    }
    let list = owner(cx);
    for id in 1..=20 {
        pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: key(id, 1000.), visible: true }], cx));
        cx.run_until_parked();
    }
    pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
    let (decoded, _) = pictures.read_with(cx, |p, _| p.bytes());
    assert!(decoded <= DECODED_BUDGET_IDLE, "{decoded}");
    assert!(decoded <= DECODED_BUDGET, "{decoded}");
    // The most recently wanted stays; the oldest went.
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&key(20, 1000.))), Look::Ready(_)));
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&key(1, 1000.))), Look::Waiting));
}

#[gpui::test]
fn a_failure_is_retried_when_the_row_comes_back(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    let list = owner(cx);
    let k = key(3, 50.);
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: true }], cx));
    cx.run_until_parked();
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&k)), Look::Failed(_)));
    fake.files.borrow_mut().insert(attachment(3), png(100, 50, [1, 2, 3, 255]));
    pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: true }], cx));
    cx.run_until_parked();
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&k)), Look::Ready(_)));
}

/// A PNG of `w` × `h` (1 × 1 of pixels) whose `IHDR` claims `claims`, its CRC made right.
fn png_claiming(claims: (u32, u32)) -> Bytes {
    let mut bomb = png(1, 1, [0, 0, 0, 255]).to_vec();
    // IHDR's width and height (after the 8 byte signature, the chunk's length and type), and its CRC.
    bomb[16..20].copy_from_slice(&claims.0.to_be_bytes());
    bomb[20..24].copy_from_slice(&claims.1.to_be_bytes());
    let mut crc = !0u32;
    for &b in &bomb[12..29] {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    bomb[29..33].copy_from_slice(&(!crc).to_be_bytes());
    Bytes::from(bomb)
}

/// Audit 2, B-16 and owner decision a14: a picture whose header claims more than the caps (here
/// a 60 byte PNG claiming 40,000 × 40,000, 6.4 GB of RGBA) is its own state, [`Look::TooLarge`],
/// told apart from a failure by type: nothing decoded, the file not kept, every box of it too
/// large at once, and nothing fetched again for it: not for another box, not when its row comes
/// back, not on a retry. The header check itself is measured allocation by allocation in
/// `decibell-attachments/tests/picture_bomb.rs`.
#[gpui::test]
fn a_picture_over_the_caps_is_its_own_state_and_never_fetched_again(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    let bomb = png_claiming((40_000, 40_000));
    let probe = decibell_attachments::picture_limits::probe(&bomb).unwrap();
    assert_eq!((probe.width, probe.height), (40_000, 40_000));
    fake.files.borrow_mut().insert(attachment(9), bomb);
    let list = owner(cx);
    let k = key(9, 300.);
    let settled: Rc<RefCell<Vec<bool>>> = Rc::default();
    let record = settled.clone();
    let _subscription = cx.update(|cx| cx.subscribe(&pictures, move |_, event: &Settled, _| record.borrow_mut().push(event.ok)));
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: true }], cx));
    cx.run_until_parked();
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&k)), Look::TooLarge), "not the too-large state");
    assert_eq!(*settled.borrow(), vec![false], "the embeds are told it settled without a picture");
    let (decoded, encoded) = pictures.read_with(cx, |p, _| p.bytes());
    assert_eq!((decoded, encoded), (0, 0), "nothing decoded, the refused file not kept");
    assert_eq!(pictures.read_with(cx, |p, _| (p.stats.too_large, p.stats.failed, p.entry_count(), p.pending())), (1, 0, 0, 0));
    assert_eq!(fake.asked.borrow().len(), 1);
    // Another box of it: too large at once, not fetched.
    let bigger = key(9, 600.);
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&bigger)), Look::TooLarge));
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: bigger.clone(), visible: true }], cx));
    cx.run_until_parked();
    // The row leaves and comes back (a failure would be fetched again then).
    pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: true }], cx));
    cx.run_until_parked();
    // Retry does nothing for it; nor does a view asking for it as it paints.
    let view = cx.update(|cx| cx.new(|_| ())).entity_id();
    pictures.update(cx, |p, cx| {
        p.retry(&k, Some(view), cx);
        p.request(&bigger, Some(view), cx);
    });
    cx.run_until_parked();
    assert_eq!(fake.asked.borrow().len(), 1, "fetched again: {:?}", fake.asked.borrow());
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&k)), Look::TooLarge));
    assert_eq!(pictures.read_with(cx, |p, _| (p.entry_count(), p.pending(), p.stats.decoded)), (0, 0, 1));
    // Sign-out forgets it: the next account's client asks again.
    pictures.update(cx, |p, cx| p.clear(cx));
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&k)), Look::Waiting));
}

/// A failure stays a failure (a damaged file within the caps): told apart from a picture too
/// large by type, not by its words.
#[gpui::test]
fn a_damaged_picture_is_a_failure_not_too_large(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    let whole = png(100, 50, [9, 9, 9, 255]);
    fake.files.borrow_mut().insert(attachment(11), whole.slice(..whole.len() / 2));
    let list = owner(cx);
    let k = key(11, 100.);
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: true }], cx));
    cx.run_until_parked();
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&k)), Look::Failed(_)));
    assert!(!pictures.read_with(cx, |p, _| p.is_too_large(&attachment(11))));
    assert_eq!(pictures.read_with(cx, |p, _| (p.stats.failed, p.stats.too_large)), (1, 0));
}

/// Every format the client decodes, and an animation past the player's own canvas cap, refused
/// for size are [`DecodeError::TooLarge`] (the typed refusal reaches the pipeline from both of
/// its decoders).
#[test]
fn every_refusal_for_size_is_typed() {
    let spec = Spec { width: 100., height: 100., scale: 1., fit: Fit::Contain, upscale: true };
    let refused = |what: &str, bytes: Bytes| match decode_any(bytes, spec) {
        Err(DecodeError::TooLarge) => {}
        Err(DecodeError::Failed(e)) => panic!("{what}: a failure, not too large: {e}"),
        Ok(_) => panic!("{what}: decoded"),
    };
    refused("PNG", png_claiming((9000, 9000)));
    refused("PNG, too wide", png_claiming((40_000, 1)));
    let gif = |w: u16, h: u16| {
        let mut out = Vec::from(&b"GIF89a"[..]);
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&h.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0x3B]);
        Bytes::from(out)
    };
    refused("GIF over the caps", gif(9000, 9000));
    // 5000 × 4000 = 20 MP: within the still caps, past the player's 16 MP canvas.
    refused("GIF over the player's canvas", gif(5000, 4000));
    let mut jpeg = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(16, 16, image::Rgb([1, 2, 3]))).write_to(&mut Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).unwrap();
    let sof = jpeg.windows(2).position(|m| m == [0xFF, 0xC0]).expect("a baseline JPEG");
    jpeg[sof + 5..sof + 7].copy_from_slice(&9000u16.to_be_bytes());
    jpeg[sof + 7..sof + 9].copy_from_slice(&9000u16.to_be_bytes());
    refused("JPEG", Bytes::from(jpeg));
    let mut bmp = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(4, 4, image::Rgb([1, 2, 3]))).write_to(&mut Cursor::new(&mut bmp), image::ImageFormat::Bmp).unwrap();
    bmp[18..22].copy_from_slice(&9000i32.to_le_bytes());
    bmp[22..26].copy_from_slice(&9000i32.to_le_bytes());
    refused("BMP", Bytes::from(bmp));
    // A WebP whose `VP8X` canvas is 9000 × 9000.
    let mut vp8x = vec![0u8, 0, 0, 0];
    vp8x.extend_from_slice(&[(8999u32 & 0xff) as u8, (8999u32 >> 8) as u8, 0, (8999u32 & 0xff) as u8, (8999u32 >> 8) as u8, 0]);
    let mut body = Vec::from(&b"WEBP"[..]);
    body.extend_from_slice(b"VP8X");
    body.extend_from_slice(&(vp8x.len() as u32).to_le_bytes());
    body.extend_from_slice(&vp8x);
    body.extend_from_slice(b"VP8L");
    body.extend_from_slice(&5u32.to_le_bytes());
    body.extend_from_slice(&[0x2f, 0, 0, 0, 0, 0]);
    let mut webp = Vec::from(&b"RIFF"[..]);
    webp.extend_from_slice(&(body.len() as u32).to_le_bytes());
    webp.extend_from_slice(&body);
    refused("WebP", Bytes::from(webp));
    // Within the caps, damaged: a failure.
    let whole = png(100, 50, [9, 9, 9, 255]);
    assert!(matches!(decode_any(whole.slice(..whole.len() / 2), spec), Err(DecodeError::Failed(_))));
}

type Held = Rc<RefCell<Vec<futures::channel::oneshot::Sender<()>>>>;

/// The pipeline with every decode held, once begun, until the test releases it; `n` pictures
/// already in memory (no fetches): keys 100…100 + n.
fn held_pipeline(cx: &mut TestAppContext, n: i64) -> (Entity<Pictures>, Held, Vec<PicKey>) {
    let (_fake, pictures) = setup(cx);
    let held: Held = Rc::default();
    let keys: Vec<PicKey> = (0..n).map(|i| key(100 + i, 120.)).collect();
    pictures.update(cx, |p, _| {
        p.hold_decodes = Some(held.clone());
        for k in &keys {
            p.provide(k.source.clone(), png(64, 32, [(k.w % 255) as u8, 9, 9, 255]));
        }
    });
    (pictures, held, keys)
}

/// Lets the oldest held decode finish (a decode stopped before it began dropped its receiver).
fn release_oldest(held: &Held) -> bool {
    let mut held = held.borrow_mut();
    held.retain(|tx| !tx.is_canceled());
    if held.is_empty() {
        return false;
    }
    let _ = held.remove(0).send(());
    true
}

/// Decodes holding now (begun and waiting for their release).
fn holding(held: &Held) -> usize {
    held.borrow().iter().filter(|tx| !tx.is_canceled()).count()
}

/// Audit 2, B-15: a fast scroll (the wanted rows change every frame) with every decode slow:
/// never more than [`DECODES`] decodes execute at once. A cancelled decode that began holds its
/// slot until it ends; before the fix its slot was handed on at once while it ran on, so a fast
/// scroll had as many running as rows went past.
#[gpui::test]
fn a_fast_scroll_never_runs_more_than_two_decodes(cx: &mut TestAppContext) {
    let (pictures, held, keys) = held_pipeline(cx, 200);
    let list = owner(cx);
    pictures.read_with(cx, |p, _| p.take_decode_peak());
    for step in 0..keys.len() - 4 {
        // Four rows on screen, one row further each frame.
        let wants = keys[step..step + 4].iter().map(|k| Want { key: k.clone(), visible: true }).collect();
        pictures.update(cx, |p, cx| p.set_wants(list, wants, cx));
        cx.run_until_parked();
        let (executing, slots) = pictures.read_with(cx, |p, _| (p.decodes_executing(), p.decoding.len()));
        assert!(executing <= DECODES && slots <= DECODES, "step {step}: {executing} decodes executing, {slots} slots held");
        // Every third frame the oldest running decode ends.
        if step % 3 == 0 {
            release_oldest(&held);
            cx.run_until_parked();
        }
    }
    let peak = pictures.read_with(cx, |p, _| p.take_decode_peak());
    assert!(peak <= DECODES, "{peak} decodes executed at once");
    assert_eq!(peak, DECODES, "the scroll kept both slots busy");
    // Everything ends; the last screen's pictures are in.
    while release_oldest(&held) {
        cx.run_until_parked();
    }
    for k in &keys[keys.len() - 5..keys.len() - 1] {
        assert!(matches!(pictures.read_with(cx, |p, _| p.look(k)), Look::Ready(_)), "{k:?}");
    }
    assert_eq!(pictures.read_with(cx, |p, _| (p.decodes_executing(), p.decoding.len())), (0, 0));
}

/// A decode cancelled before it began frees its slot at once and never decodes; one cancelled
/// after it began holds its slot until it ends, and its picture is dropped (or kept, when its row
/// came back meanwhile).
#[gpui::test]
fn a_cancelled_decode_frees_its_slot_when_it_really_ends(cx: &mut TestAppContext) {
    let (pictures, held, keys) = held_pipeline(cx, 6);
    let list = owner(cx);
    let want = |ks: &[PicKey]| ks.iter().map(|k| Want { key: k.clone(), visible: true }).collect::<Vec<_>>();
    // Two decodes queued, gone again before either began: the next two start at once.
    pictures.update(cx, |p, cx| p.set_wants(list, want(&keys[0..2]), cx));
    pictures.update(cx, |p, cx| p.set_wants(list, want(&keys[2..4]), cx));
    cx.run_until_parked();
    assert_eq!(pictures.read_with(cx, |p, _| (p.decodes_executing(), p.decoding.len())), (2, 2));
    assert_eq!(holding(&held), 2, "the first two never began");
    // Both running ones scrolled away: they keep their slots, the next two wait.
    pictures.update(cx, |p, cx| p.set_wants(list, want(&keys[4..6]), cx));
    cx.run_until_parked();
    assert_eq!(pictures.read_with(cx, |p, _| (p.decodes_executing(), p.decoding.len())), (2, 2));
    assert_eq!(holding(&held), 2, "nothing else began");
    // keys[3] comes back while its decode runs: no second decode of it.
    pictures.update(cx, |p, cx| p.set_wants(list, want(&[keys[3].clone(), keys[4].clone(), keys[5].clone()]), cx));
    cx.run_until_parked();
    assert_eq!(holding(&held), 2);
    // The first ends: its result is dropped, its slot goes to keys[4].
    release_oldest(&held);
    cx.run_until_parked();
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&keys[2])), Look::Waiting));
    assert_eq!(pictures.read_with(cx, |p, _| p.decoding.len()), 2);
    // The rest end: keys[3] (wanted again) is in, and so are 4 and 5; 0 and 1 never decoded.
    while release_oldest(&held) {
        cx.run_until_parked();
    }
    for k in &keys[3..6] {
        assert!(matches!(pictures.read_with(cx, |p, _| p.look(k)), Look::Ready(_)), "{k:?}");
    }
    let stats = pictures.read_with(cx, |p, _| p.stats);
    assert_eq!(stats.decoded, 4, "keys 2, 3, 4, 5");
    assert_eq!(pictures.read_with(cx, |p, _| p.take_decode_peak()), DECODES);
}

fn gif(frames: usize) -> Bytes {
    use image::codecs::gif::{GifEncoder, Repeat};
    use image::{Delay, Frame};
    let mut out = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut out);
        enc.set_repeat(Repeat::Infinite).unwrap();
        for i in 0..frames {
            let frame = Frame::from_parts(RgbaImage::from_pixel(80, 40, Rgba([(i * 40) as u8, 0, 0, 255])), 0, 0, Delay::from_numer_denom_ms(50, 1));
            enc.encode_frame(frame).unwrap();
        }
    }
    Bytes::from(out)
}

#[gpui::test]
fn an_animation_plays_only_while_visible(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    let source = Source::Attachment { server: "1".into(), id: 7, thumb: 0 };
    fake.files.borrow_mut().insert(source.clone(), gif(4));
    let list = owner(cx);
    let k = PicKey::new(source, Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: false }], cx));
    cx.run_until_parked();
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&k)), Look::Ready(_)));
    // Near but not on screen: a still, no timer.
    assert_eq!(pictures.read_with(cx, |p, _| p.playing()), 0);
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: true }], cx));
    cx.run_until_parked();
    assert_eq!(pictures.read_with(cx, |p, _| p.playing()), 1);
    let first = match pictures.read_with(cx, |p, _| p.look(&k)) {
        Look::Ready(p) => p.image.id,
        _ => unreachable!(),
    };
    cx.executor().advance_clock(Duration::from_millis(60));
    cx.run_until_parked();
    let second = match pictures.read_with(cx, |p, _| p.look(&k)) {
        Look::Ready(p) => p.image.id,
        _ => unreachable!(),
    };
    assert_ne!(first, second, "the next frame shows after the first one's delay");
    // Nothing painted the frame (no window here): the timer stops by itself.
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!(pictures.read_with(cx, |p, _| p.playing()), 0);
    // Scrolled away: no timer either.
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: false }], cx));
    assert_eq!(pictures.read_with(cx, |p, _| p.playing()), 0);
}

#[gpui::test]
fn placeholders_decode_once_and_carry_a_border(cx: &mut TestAppContext) {
    let (_, pictures) = setup(cx);
    let hash = decibell_attachments::thumbhash::encode_b64(
        10,
        6,
        RgbaImage::from_fn(10, 6, |x, _| Rgba([x as u8 * 20, 100, 50, 255])).as_raw(),
    );
    let (image, size) = cx.update(|cx| pictures.update(cx, |p, cx| p.placeholder(&hash, cx))).expect("decodes");
    assert_eq!((image.size(0).width.0 as u32, image.size(0).height.0 as u32), (size.0 + 2, size.1 + 2));
    let (again, _) = cx.update(|cx| pictures.update(cx, |p, cx| p.placeholder(&hash, cx))).unwrap();
    assert_eq!(image.id, again.id);
    assert!(cx.update(|cx| pictures.update(cx, |p, cx| p.placeholder("", cx))).is_none());
    assert!(cx.update(|cx| pictures.update(cx, |p, cx| p.placeholder("!!", cx))).is_none());
}

fn padded_bytes(base: Bytes, target_len: usize) -> Bytes {
    let mut buf = base.to_vec();
    if buf.len() < target_len {
        buf.resize(target_len, 0);
    }
    Bytes::from(buf)
}

#[gpui::test]
fn single_frame_vs_multi_frame_gif_peek(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    let s1 = Source::Attachment { server: "1".into(), id: 101, thumb: 0 };
    let s2 = Source::Attachment { server: "1".into(), id: 102, thumb: 0 };
    fake.files.borrow_mut().insert(s1.clone(), gif(1));
    fake.files.borrow_mut().insert(s2.clone(), gif(3));
    let list = owner(cx);
    let k1 = PicKey::new(s1, Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });
    let k2 = PicKey::new(s2, Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });
    pictures.update(cx, |p, cx| {
        p.set_wants(list, vec![Want { key: k1.clone(), visible: true }, Want { key: k2.clone(), visible: true }], cx)
    });
    cx.run_until_parked();
    pictures.read_with(cx, |p, _| {
        assert!(matches!(p.look(&k1), Look::Ready(_)));
        assert!(matches!(p.look(&k2), Look::Ready(_)));
        assert!(!p.anims.contains_key(&k1), "1-frame GIF is treated as a still");
        assert!(p.anims.contains_key(&k2), "multi-frame GIF creates an Anim");
    });
}

#[gpui::test]
fn off_screen_gif_releases_source_and_kept_frames_and_restarts(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    let source = Source::Attachment { server: "1".into(), id: 201, thumb: 0 };
    fake.files.borrow_mut().insert(source.clone(), gif(4));
    let list = owner(cx);
    let k = PicKey::new(source, Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });
    let still_bytes = 82 * 42 * 4;

    // Visible: plays and keeps frames beyond frame 0.
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: true }], cx));
    cx.run_until_parked();
    let frame0_id = match pictures.read_with(cx, |p, _| p.look(&k)) {
        Look::Ready(pic) => pic.image.id,
        _ => panic!("expected ready"),
    };
    cx.executor().advance_clock(Duration::from_millis(60));
    cx.run_until_parked();
    pictures.read_with(cx, |p, _| {
        let anim = p.anims.get(&k).expect("anim");
        assert!(!anim.suspended);
        assert!(anim.kept.len() > 1);
        assert!(anim.kept_bytes > 0);
        assert_eq!(p.bytes().0, still_bytes + anim.kept_bytes);
        assert_eq!(p.ready_bytes().0, p.bytes().0);
    });

    // Scroll off-screen: FrameSource and kept frames are immediately freed, frame 0 stays ready.
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: false }], cx));
    pictures.read_with(cx, |p, _| {
        assert_eq!(p.playing(), 0);
        let anim = p.anims.get(&k).expect("anim");
        assert!(anim.suspended);
        assert!(anim.source.is_none());
        assert!(anim.kept.is_empty());
        assert_eq!(anim.kept_bytes, 0);
        assert!(anim.next.is_none());
        assert_eq!(p.bytes().0, still_bytes);
        assert_eq!(p.ready_bytes().0, still_bytes);
        match p.look(&k) {
            Look::Ready(pic) => assert_eq!(pic.image.id, frame0_id, "restored to frame 0 without flicker"),
            _ => panic!("expected ready"),
        }
    });

    // Scroll back into view: reopens from `encoded` without re-fetching and advances again.
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: true }], cx));
    cx.run_until_parked();
    assert_eq!(fake.asked.borrow().len(), 1, "reopened from encoded cache");
    assert_eq!(pictures.read_with(cx, |p, _| p.playing()), 1);
    cx.executor().advance_clock(Duration::from_millis(60));
    cx.run_until_parked();
    let resumed_id = match pictures.read_with(cx, |p, _| p.look(&k)) {
        Look::Ready(pic) => pic.image.id,
        _ => panic!("expected ready"),
    };
    assert_ne!(resumed_id, frame0_id, "restarted animation advances past frame 0");

    // Large GIF (> MAX_ENCODED_ITEM_BYTES, <= LARGE_ANIM_BUDGET): not retained in `encoded`,
    // kept in `large_anims`, and restarts on scroll-back without refetching (owner decision a15).
    let big_source = Source::Attachment { server: "1".into(), id: 202, thumb: 0 };
    let big_len = MAX_ENCODED_ITEM_BYTES + 1024;
    fake.files.borrow_mut().insert(big_source.clone(), padded_bytes(gif(3), big_len));
    let big_k = PicKey::new(big_source, Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: big_k.clone(), visible: true }], cx));
    cx.run_until_parked();
    pictures.read_with(cx, |p, _| {
        assert!(!p.encoded.map.contains_key(&big_k.source));
        assert_eq!(p.large_anim_bytes(), big_len);
    });
    pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
    pictures.read_with(cx, |p, _| {
        let anim = p.anims.get(&big_k).expect("anim");
        assert!(anim.source.is_none());
        assert!(anim.kept.is_empty());
        assert_eq!(p.large_anim_bytes(), big_len);
    });
    let big_frame0 = match pictures.read_with(cx, |p, _| p.look(&big_k)) {
        Look::Ready(pic) => pic.image.id,
        _ => panic!("expected ready"),
    };
    let asks_before = fake.asked.borrow().len();
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: big_k.clone(), visible: true }], cx));
    // Frame 0 remains visible while reopening.
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&big_k)), Look::Ready(_)));
    cx.run_until_parked();
    assert_eq!(fake.asked.borrow().len(), asks_before, "reopened from the large animations without refetch");
    assert_eq!(pictures.read_with(cx, |p, _| p.playing()), 1);
    cx.executor().advance_clock(Duration::from_millis(60));
    cx.run_until_parked();
    let big_resumed = match pictures.read_with(cx, |p, _| p.look(&big_k)) {
        Look::Ready(pic) => pic.image.id,
        _ => panic!("expected ready"),
    };
    assert_ne!(big_resumed, big_frame0, "large animation advances after reopening from cache");
}

#[gpui::test]
fn large_animations_are_kept_within_their_budget_oldest_first(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    let list = owner(cx);
    let size = 5 << 20;
    let sample = padded_bytes(gif(3), size);
    let src = |id: i64| Source::Attachment { server: "1".into(), id, thumb: 0 };
    let anim_key = |id: i64| PicKey::new(src(id), Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });

    // Eight 5 MiB GIFs shown and scrolled away in turn: at most 6 × 5 = 30 MiB <= 32 MiB kept.
    for id in 1..=8 {
        fake.files.borrow_mut().insert(src(id), sample.clone());
        let k = anim_key(id);
        pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k, visible: true }], cx));
        cx.run_until_parked();
        pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
        assert!(pictures.read_with(cx, |p, _| p.large_anim_bytes()) <= LARGE_ANIM_BUDGET);
    }
    pictures.read_with(cx, |p, _| {
        assert_eq!(p.large_anim_bytes(), 6 * size);
        assert_eq!(p.bytes().1, 0, "large animations do not enter the regular encoded cache");
        for id in 1..=2 {
            assert!(!p.large_anims.map.contains_key(&src(id)), "oldest id {id} evicted");
        }
        for id in 3..=8 {
            assert!(p.large_anims.map.contains_key(&src(id)), "recent id {id} kept");
        }
    });
    assert_eq!(fake.asked.borrow().len(), 8);

    // Showing the last one again does not refetch.
    let k8 = anim_key(8);
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k8, visible: true }], cx));
    cx.run_until_parked();
    assert_eq!(fake.asked.borrow().len(), 8, "most recent large animation reopened without fetch");
    assert_eq!(pictures.read_with(cx, |p, _| p.playing()), 1);

    // Showing the first (evicted) one again refetches and puts it back into `large_anims`.
    let k1 = anim_key(1);
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k1.clone(), visible: true }], cx));
    cx.run_until_parked();
    assert_eq!(fake.asked.borrow().len(), 9, "evicted oldest large animation was refetched");
    assert_eq!(pictures.read_with(cx, |p, _| p.playing()), 1);
    pictures.read_with(cx, |p, _| {
        assert_eq!(p.large_anim_bytes(), 6 * size);
        assert!(p.large_anims.map.contains_key(&src(1)));
        assert!(!p.large_anims.map.contains_key(&src(3)), "oldest remaining id 3 evicted to make room");
    });

    // Scrolling the refetched one away and back again now needs no fetch.
    pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k1, visible: true }], cx));
    cx.run_until_parked();
    assert_eq!(fake.asked.borrow().len(), 9);
    assert_eq!(pictures.read_with(cx, |p, _| p.playing()), 1);
}

/// a15 rule 2: showing a kept animation again (scrolled back, or decoded for another box) makes
/// it the most recently shown, so the next file over the budget pushes out the one shown longest
/// ago instead.
#[gpui::test]
fn showing_a_large_animation_again_makes_it_the_newest(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    let list = owner(cx);
    let size = 5 << 20;
    let sample = padded_bytes(gif(3), size);
    let src = |id: i64| Source::Attachment { server: "1".into(), id, thumb: 0 };
    let anim_key = |id: i64, w: f32| PicKey::new(src(id), Spec { width: w, height: w / 2., scale: 1., fit: Fit::Contain, upscale: true });
    let show = |id: i64, w: f32, cx: &mut TestAppContext| {
        let k = anim_key(id, w);
        pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k, visible: true }], cx));
        cx.run_until_parked();
        assert_eq!(pictures.read_with(cx, |p, _| p.playing()), 1, "id {id} plays");
        pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
    };
    let kept = |cx: &mut TestAppContext| -> Vec<i64> {
        pictures.read_with(cx, |p, _| {
            let mut ids: Vec<i64> = p
                .large_anims
                .map
                .keys()
                .map(|s| match s {
                    Source::Attachment { id, .. } => *id,
                    _ => unreachable!(),
                })
                .collect();
            ids.sort();
            ids
        })
    };

    // Six files, 30 MiB: all kept.
    for id in 1..=6 {
        fake.files.borrow_mut().insert(src(id), sample.clone());
        show(id, 80., cx);
    }
    assert_eq!(kept(cx), vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(fake.asked.borrow().len(), 6);

    // The oldest scrolled back into view: played from the store, and now the newest.
    show(1, 80., cx);
    assert_eq!(fake.asked.borrow().len(), 6, "scrolled back without a fetch");
    fake.files.borrow_mut().insert(src(7), sample.clone());
    show(7, 80., cx);
    assert_eq!(fake.asked.borrow().len(), 7);
    assert_eq!(kept(cx), vec![1, 3, 4, 5, 6, 7], "id 2, shown longest ago, went; id 1, shown again, stayed");

    // Decoded for another box (the same file, a bigger tile): the newest too.
    show(3, 160., cx);
    assert_eq!(fake.asked.borrow().len(), 7, "another box of a kept file decodes without a fetch");
    fake.files.borrow_mut().insert(src(8), sample.clone());
    show(8, 80., cx);
    assert_eq!(fake.asked.borrow().len(), 8);
    assert_eq!(kept(cx), vec![1, 3, 5, 6, 7, 8], "id 4 went; id 3, decoded again, stayed");
    assert_eq!(pictures.read_with(cx, |p, _| p.large_anim_bytes()), 6 * size);
}

/// a15 rule 3, the second path: the decoded picture of a kept animation was evicted (scrolled
/// away, then pushed past the idle budget by a bigger picture), so showing it again starts from
/// nothing, and the file comes from the store (`queue`), not from the network.
#[gpui::test]
fn an_evicted_large_animation_decodes_again_from_the_store(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    let list = owner(cx);
    let size = 5 << 20;
    let s = Source::Attachment { server: "1".into(), id: 501, thumb: 0 };
    fake.files.borrow_mut().insert(s.clone(), padded_bytes(gif(3), size));
    let k = PicKey::new(s.clone(), Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });

    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: true }], cx));
    cx.run_until_parked();
    pictures.read_with(cx, |p, _| {
        assert!(matches!(p.look(&k), Look::Ready(_)));
        assert_eq!(p.playing(), 1);
        assert_eq!(p.large_anim_bytes(), size);
    });
    assert_eq!(fake.asked.borrow().len(), 1);

    // Scrolled away; a picture of about 4.2 MiB decoded comes and goes: past the idle budget
    // (4 MiB) the pictures nobody wants are evicted, the one wanted longest ago (the animation's)
    // first. Its file stays in the store.
    pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
    fake.files.borrow_mut().insert(attachment(502), png(1100, 1000, [10, 20, 30, 255]));
    let big = PicKey::new(attachment(502), Spec { width: 1100., height: 1000., scale: 1., fit: Fit::Contain, upscale: true });
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: big, visible: true }], cx));
    cx.run_until_parked();
    pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
    pictures.read_with(cx, |p, _| {
        assert!(!p.entries.contains_key(&k), "the animation's decoded picture was evicted");
        assert!(!p.anims.contains_key(&k));
        assert_eq!(p.large_anim_bytes(), size);
    });
    assert_eq!(fake.asked.borrow().len(), 2);

    // Shown again: decoded from the kept file, no fetch, and it plays.
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k.clone(), visible: true }], cx));
    cx.run_until_parked();
    assert_eq!(fake.asked.borrow().len(), 2, "decoded again from the store, not fetched");
    let first = match pictures.read_with(cx, |p, _| p.look(&k)) {
        Look::Ready(picture) => picture.image.id,
        _ => panic!("not decoded again"),
    };
    assert_eq!(pictures.read_with(cx, |p, _| p.playing()), 1);
    cx.executor().advance_clock(Duration::from_millis(60));
    cx.run_until_parked();
    let next = match pictures.read_with(cx, |p, _| p.look(&k)) {
        Look::Ready(picture) => picture.image.id,
        _ => panic!("expected ready"),
    };
    assert_ne!(next, first, "it advances past frame 0");
}

#[gpui::test]
fn a_large_still_is_not_kept_with_the_animations(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    let list = owner(cx);
    let size = 5 << 20;
    let gif1_src = Source::Attachment { server: "1".into(), id: 301, thumb: 0 };
    let png_src = Source::Attachment { server: "1".into(), id: 302, thumb: 0 };
    fake.files.borrow_mut().insert(gif1_src.clone(), padded_bytes(gif(1), size));
    fake.files.borrow_mut().insert(png_src.clone(), padded_bytes(png(80, 40, [10, 20, 30, 255]), size));
    let gif1_k = PicKey::new(gif1_src, Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });
    let png_k = PicKey::new(png_src, Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });

    pictures.update(cx, |p, cx| {
        p.set_wants(list, vec![Want { key: gif1_k.clone(), visible: true }, Want { key: png_k.clone(), visible: true }], cx);
    });
    cx.run_until_parked();
    pictures.read_with(cx, |p, _| {
        assert!(matches!(p.look(&gif1_k), Look::Ready(_)));
        assert!(matches!(p.look(&png_k), Look::Ready(_)));
        assert!(!p.anims.contains_key(&gif1_k));
        assert!(!p.anims.contains_key(&png_k));
        assert_eq!(p.large_anim_bytes(), 0);
        assert_eq!(p.bytes().1, 0);
    });
}

#[gpui::test]
fn an_animation_over_the_whole_budget_is_not_kept(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    let list = owner(cx);

    // Keep one 5 MiB animation first so we also check an over-budget file doesn't displace it.
    let kept_len = 5 << 20;
    let kept_src = Source::Attachment { server: "1".into(), id: 351, thumb: 0 };
    let kept_k = PicKey::new(kept_src.clone(), Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });
    fake.files.borrow_mut().insert(kept_src, padded_bytes(gif(3), kept_len));
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: kept_k, visible: true }], cx));
    cx.run_until_parked();
    pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
    assert_eq!(pictures.read_with(cx, |p, _| p.large_anim_bytes()), kept_len);

    // A 33 MiB GIF (> LARGE_ANIM_BUDGET) plays, is not kept, and refetches on scroll-back.
    let huge_src = Source::Attachment { server: "1".into(), id: 352, thumb: 0 };
    let huge_k = PicKey::new(huge_src.clone(), Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });
    fake.files.borrow_mut().insert(huge_src.clone(), padded_bytes(gif(3), LARGE_ANIM_BUDGET + (1 << 20)));
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: huge_k.clone(), visible: true }], cx));
    cx.run_until_parked();
    pictures.read_with(cx, |p, _| {
        assert!(matches!(p.look(&huge_k), Look::Ready(_)));
        assert_eq!(p.playing(), 1);
        assert!(!p.large_anims.map.contains_key(&huge_src));
        assert!(!p.encoded.map.contains_key(&huge_src));
        assert_eq!(p.large_anim_bytes(), kept_len);
    });

    pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
    let asks_before = fake.asked.borrow().len();
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: huge_k.clone(), visible: true }], cx));
    cx.run_until_parked();
    assert_eq!(fake.asked.borrow().len(), asks_before + 1, "over-budget animation refetches on scroll-back");
    pictures.read_with(cx, |p, _| {
        assert_eq!(p.playing(), 1);
        assert!(!p.large_anims.map.contains_key(&huge_src));
        assert_eq!(p.large_anim_bytes(), kept_len);
    });
}

#[gpui::test]
fn clear_and_refuse_forget_the_large_animations(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    let list = owner(cx);
    let size = 5 << 20;
    let sample = padded_bytes(gif(3), size);
    let s1 = Source::Attachment { server: "1".into(), id: 401, thumb: 0 };
    let s2 = Source::Attachment { server: "1".into(), id: 402, thumb: 0 };
    fake.files.borrow_mut().insert(s1.clone(), sample.clone());
    fake.files.borrow_mut().insert(s2.clone(), sample);
    let k1 = PicKey::new(s1.clone(), Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });
    let k2 = PicKey::new(s2.clone(), Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });

    pictures.update(cx, |p, cx| {
        p.set_wants(list, vec![Want { key: k1.clone(), visible: true }, Want { key: k2.clone(), visible: true }], cx);
    });
    cx.run_until_parked();
    assert_eq!(pictures.read_with(cx, |p, _| p.large_anim_bytes()), 2 * size);

    pictures.update(cx, |p, cx| p.refuse(&s1, cx));
    pictures.read_with(cx, |p, _| {
        assert_eq!(p.large_anim_bytes(), size);
        assert!(!p.large_anims.map.contains_key(&s1));
        assert!(p.large_anims.map.contains_key(&s2));
        assert!(matches!(p.look(&k1), Look::TooLarge));
    });

    pictures.update(cx, |p, cx| p.clear(cx));
    pictures.read_with(cx, |p, _| {
        assert_eq!(p.large_anim_bytes(), 0);
        assert_eq!(p.bytes(), (0, 0));
        assert!(p.large_anims.map.is_empty());
    });
}

#[gpui::test]
fn sign_out_clears_all_picture_caches(cx: &mut TestAppContext) {
    let model = cx.update(|cx| decibell_model::Model::init(cx, None));
    let fake = Rc::new(Fake::default());
    cx.update(|cx| crate::install(Rc::new(FakeFetcher(fake.clone())), true, cx));
    let pictures = cx.update(|cx| Pictures::global(cx).expect("installed"));
    model.auth.update(cx, |a, cx| a.login("alice".into(), false, 1, false, cx));

    let still_src = attachment(601);
    let anim_src = Source::Attachment { server: "1".into(), id: 602, thumb: 0 };
    let bomb_src = attachment(603);
    let big_len = MAX_ENCODED_ITEM_BYTES + 1024;
    fake.files.borrow_mut().insert(still_src, png(100, 50, [10, 20, 30, 255]));
    fake.files.borrow_mut().insert(anim_src.clone(), padded_bytes(gif(3), big_len));
    fake.files.borrow_mut().insert(bomb_src.clone(), png_claiming((40_000, 40_000)));

    let list = owner(cx);
    let still_k = key(601, 100.);
    let anim_k = PicKey::new(anim_src, Spec { width: 80., height: 40., scale: 1., fit: Fit::Contain, upscale: true });
    let bomb_k = key(603, 100.);
    pictures.update(cx, |p, cx| {
        p.set_wants(
            list,
            vec![
                Want { key: still_k, visible: true },
                Want { key: anim_k, visible: true },
                Want { key: bomb_k, visible: true },
            ],
            cx,
        );
    });
    cx.run_until_parked();
    pictures.read_with(cx, |p, _| {
        assert!(p.bytes().0 > 0 && p.bytes().1 > 0);
        assert_eq!(p.large_anim_bytes(), big_len);
        assert!(p.is_too_large(&bomb_src));
    });

    model.auth.update(cx, |a, cx| a.logout(cx));
    cx.run_until_parked();
    pictures.read_with(cx, |p, _| {
        assert_eq!(p.bytes(), (0, 0));
        assert_eq!(p.large_anim_bytes(), 0);
        assert!(!p.is_too_large(&bomb_src));
        assert_eq!(p.entry_count(), 0);
        assert_eq!(p.playing(), 0);
    });
}

#[gpui::test]
fn two_tier_decoded_and_encoded_budgets_have_no_large_item_bypass(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    let list = owner(cx);

    // 1. Single oversized file (> MAX_ENCODED_ITEM_BYTES = 4 MiB) must not sit in `Encoded`.
    let huge = padded_bytes(png(100, 50, [10, 20, 30, 255]), MAX_ENCODED_ITEM_BYTES + 512 * 1024);
    fake.files.borrow_mut().insert(attachment(500), huge.clone());
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: key(500, 100.), visible: true }], cx));
    cx.run_until_parked();
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&key(500, 100.))), Look::Ready(_)));
    assert_eq!(pictures.read_with(cx, |p, _| p.bytes().1), 0, "oversized item never enters Encoded");

    // Oversized `Source::Local` handed over via `provide` before `request` still decodes cleanly
    // without remaining in `Encoded`.
    let local_src = Source::Local(999);
    let local_k = PicKey::new(local_src.clone(), Spec { width: 100., height: 50., scale: 1., fit: Fit::Cover, upscale: true });
    pictures.update(cx, |p, cx| {
        p.provide(local_src, huge);
        p.request(&local_k, Some(list.0), cx);
    });
    cx.run_until_parked();
    assert!(matches!(pictures.read_with(cx, |p, _| p.look(&local_k)), Look::Ready(_)));
    assert_eq!(pictures.read_with(cx, |p, _| p.bytes().1), 0, "oversized Source::Local never sits in Encoded");

    // 2. Multiple 3 MiB encoded files never exceed ENCODED_BUDGET (8 MiB).
    for id in 501..=504 {
        fake.files.borrow_mut().insert(attachment(id), padded_bytes(png(64, 32, [id as u8, 1, 2, 255]), 3 * 1024 * 1024));
        pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: key(id, 64.), visible: true }], cx));
        cx.run_until_parked();
        let (_, encoded) = pictures.read_with(cx, |p, _| p.bytes());
        assert!(encoded <= ENCODED_BUDGET, "encoded {encoded} exceeded {ENCODED_BUDGET}");
    }

    // 3. Two-tier DECODED_BUDGET: 12 MiB while wants is non-empty, 4 MiB once wants becomes empty.
    // Each 1000 × 500 decode is 1002 × 502 × 4 = 2,012,016 bytes (~1.92 MiB).
    for id in 1..=10 {
        fake.files.borrow_mut().insert(attachment(id), png(1000, 500, [id as u8, 40, 80, 255]));
        pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: key(id, 1000.), visible: true }], cx));
        cx.run_until_parked();
    }
    let (active_unpinned, active_budget) = pictures.read_with(cx, |p, _| (p.unpinned_bytes(), p.decoded_budget()));
    assert_eq!(active_budget, DECODED_BUDGET_ACTIVE);
    assert!(active_unpinned <= DECODED_BUDGET_ACTIVE, "{active_unpinned}");
    assert!(active_unpinned > DECODED_BUDGET_IDLE, "kept > 4 MiB while actively viewing media: {active_unpinned}");

    // Leave channel (`wants` empty): immediately drops unpinned cache down to <= 4 MiB.
    pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
    let (idle_unpinned, idle_decoded, idle_budget) = pictures.read_with(cx, |p, _| (p.unpinned_bytes(), p.bytes().0, p.decoded_budget()));
    assert_eq!(idle_budget, DECODED_BUDGET_IDLE);
    assert!(idle_unpinned <= DECODED_BUDGET_IDLE, "{idle_unpinned}");
    assert_eq!(idle_decoded, idle_unpinned);
}

#[gpui::test]
fn scroll_out_clears_tile_waiters_and_cancels_inflight_fetches(cx: &mut TestAppContext) {
    let (fake, pictures) = setup(cx);
    *fake.hold.borrow_mut() = true;
    for id in 1..=4 {
        fake.files.borrow_mut().insert(attachment(id), png(64, 32, [id as u8, 0, 0, 255]));
    }
    let list = owner(cx);
    let viewer = owner(cx);
    let (k1, k2, k3, k4) = (key(1, 64.), key(2, 64.), key(3, 64.), key(4, 64.));

    // k1: Tile::paint calls `request` BEFORE `set_wants`; k2: `set_wants` runs then Tile::paint calls `request`.
    pictures.update(cx, |p, cx| p.request(&k1, Some(list.0), cx));
    pictures.update(cx, |p, cx| {
        p.set_wants(list, vec![Want { key: k1.clone(), visible: true }, Want { key: k2.clone(), visible: true }], cx);
        p.request(&k2, Some(list.0), cx);
    });
    // Independent caller (e.g. ImageViewer retry / standalone request) with its own EntityId.
    pictures.update(cx, |p, cx| p.request(&k4, Some(viewer.0), cx));
    cx.run_until_parked();
    assert_eq!(fake.held.borrow().len(), 3);

    // Scroll past k1 and k2 to k3: k1 and k2 must be cancelled immediately, while k4 stays live!
    pictures.update(cx, |p, cx| p.set_wants(list, vec![Want { key: k3.clone(), visible: true }], cx));
    cx.run_until_parked();
    {
        let held = fake.held.borrow();
        let status_of = |src: Source| held.iter().find(|(s, _, _)| *s == src).map(|(_, _, c)| c.is_cancelled()).unwrap();
        assert!(status_of(attachment(1)), "k1 scrolled out -> cancelled");
        assert!(status_of(attachment(2)), "k2 scrolled out -> cancelled");
        assert!(!status_of(attachment(3)), "k3 currently wanted -> still running");
        assert!(!status_of(attachment(4)), "k4 requested by independent viewer -> still running");
    }

    // Channel leave (`Vec::new()`): k3 is cancelled too, k4 remains untouched.
    pictures.update(cx, |p, cx| p.set_wants(list, Vec::new(), cx));
    {
        let held = fake.held.borrow();
        let status_of = |src: Source| held.iter().find(|(s, _, _)| *s == src).map(|(_, _, c)| c.is_cancelled()).unwrap();
        assert!(status_of(attachment(3)), "k3 cancelled on channel leave");
        assert!(!status_of(attachment(4)), "k4 still untouched");
    }
}
