//! Audit 2, B-16: a picture from the network whose header claims a huge size (a decompression
//! bomb: a file of a few hundred bytes declaring tens of thousands of pixels a side) is refused
//! from its header, for every format the client decodes (JPEG, PNG, GIF, WebP, BMP), by both
//! paths: the client's own decode ([`decode_network_image`]: link previews, attachments, the
//! viewer's original) and the check before GPUI decodes one ([`check_for_gpui`]: avatars, server
//! pictures, posters, GIF tiles). A counting allocator measures the largest single allocation
//! each refusal made: none comes near the size the header claims.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::Cursor;

use decibell_attachments::Error;
use decibell_attachments::picture_limits::{MAX_PIXELS, MAX_SIDE, check_for_gpui, decode_network_image, over_caps, probe};
use image::{ImageEncoder, Rgb, RgbImage, Rgba, RgbaImage};

// ── The counting allocator ──────────────────────────────────────────────────────────────────

struct Counting;

thread_local! {
    /// The largest single allocation (or reallocation) asked for on this thread while counting.
    static LARGEST: Cell<usize> = const { Cell::new(0) };
    static COUNTING: Cell<bool> = const { Cell::new(false) };
}

fn note(size: usize) {
    // `try_with`: never touch a thread-local being torn down.
    let _ = COUNTING.try_with(|on| {
        if on.get() {
            let _ = LARGEST.try_with(|l| l.set(l.get().max(size)));
        }
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The largest allocation `f` made on this thread, and what it returned.
fn largest_allocation<T>(f: impl FnOnce() -> T) -> (usize, T) {
    LARGEST.with(|l| l.set(0));
    COUNTING.with(|c| c.set(true));
    let out = f();
    COUNTING.with(|c| c.set(false));
    (LARGEST.with(Cell::get), out)
}

/// Every refusal stays under this (the bombs below are all under 1 KiB of file).
const SMALL: usize = 1 << 20;

/// `bytes` is refused by both paths, from its header, without a large allocation, and the
/// refusal says why: [`Error::PictureTooLarge`], never a failure to decode (owner decision a14:
/// the views tell the two apart by type and offer no retry for a picture refused for its size).
fn refused(what: &str, bytes: &[u8], claims: (u32, u32)) {
    // The header is read for its size (a PNG's `IHDR` here, not by the codec, whose reader
    // refuses a size past 512 MiB before it says what the size is).
    let p = probe(bytes).unwrap_or_else(|e| panic!("{what}: the header unread: {e}"));
    assert_eq!((p.width, p.height), claims, "{what}: the header's size");
    assert!(matches!(p.check(), Err(Error::PictureTooLarge { .. })), "{what}: the check said {:?}", p.check());
    let (largest, decoded) = largest_allocation(|| decode_network_image(bytes));
    match &decoded {
        Err(Error::PictureTooLarge { width, height }) => assert_eq!((*width, *height), claims, "{what}: the refusal's size"),
        other => panic!("{what}: decoded or refused otherwise: {:?}", other.as_ref().map(|i| (i.width(), i.height()))),
    }
    assert!(largest < SMALL, "{what}: the refused decode allocated {largest} bytes at once");
    let (largest, checked) = largest_allocation(|| check_for_gpui(bytes));
    assert!(matches!(checked, Err(Error::PictureTooLarge { .. })), "{what}: let through to GPUI or refused otherwise: {checked:?}");
    assert!(largest < SMALL, "{what}: the refused check allocated {largest} bytes at once");
    eprintln!(
        "{what}: {} bytes claiming {} × {} ({} MB of RGBA): refused, largest allocation {largest} bytes",
        bytes.len(),
        claims.0,
        claims.1,
        claims.0 as u64 * claims.1 as u64 * 4 / 1_000_000
    );
}

// ── Builders ────────────────────────────────────────────────────────────────────────────────

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// A PNG whose IHDR says `w × h` RGBA, with a few bytes of (meaningless) image data.
fn png_bomb(w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    // A zlib stream of a few zero bytes (stored block).
    png_chunk(&mut out, b"IDAT", &[0x78, 0x01, 0x01, 0x04, 0x00, 0xFB, 0xFF, 0, 0, 0, 0, 0x00, 0x04, 0x00, 0x01]);
    png_chunk(&mut out, b"IEND", &[]);
    out
}

/// A real 16 × 16 JPEG with its frame header (SOF0) rewritten to `w × h`.
fn jpeg_bomb(w: u16, h: u16) -> Vec<u8> {
    let mut out = Vec::new();
    let img = RgbImage::from_pixel(16, 16, Rgb([10, 20, 30]));
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80).write_image(img.as_raw(), 16, 16, image::ExtendedColorType::Rgb8).unwrap();
    let sof = out.windows(2).position(|m| m == [0xFF, 0xC0]).expect("a baseline JPEG");
    out[sof + 5..sof + 7].copy_from_slice(&h.to_be_bytes());
    out[sof + 7..sof + 9].copy_from_slice(&w.to_be_bytes());
    out
}

/// A GIF: a logical screen of `screen`, then one image block per entry of `frames` (a 1-pixel
/// image of the given rectangle size), then the trailer.
fn gif(screen: (u16, u16), frames: &[(u16, u16)]) -> Vec<u8> {
    let mut out = Vec::from(&b"GIF89a"[..]);
    out.extend_from_slice(&screen.0.to_le_bytes());
    out.extend_from_slice(&screen.1.to_le_bytes());
    out.extend_from_slice(&[0x80, 0, 0]); // a global colour table of 2 entries
    out.extend_from_slice(&[0, 0, 0, 255, 255, 255]);
    for &(w, h) in frames {
        // A graphic control extension (a delay), then the image.
        out.extend_from_slice(&[0x21, 0xF9, 4, 0, 10, 0, 0, 0]);
        out.push(0x2C);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&h.to_le_bytes());
        out.push(0);
        // LZW minimum code size 2, one data sub-block (clear, a pixel, end), terminator.
        out.extend_from_slice(&[2, 2, 0x4C, 0x01, 0]);
    }
    out.push(0x3B);
    out
}

fn riff(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut body = Vec::from(&b"WEBP"[..]);
    for (kind, data) in chunks {
        body.extend_from_slice(*kind);
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(data);
        if data.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut out = Vec::from(&b"RIFF"[..]);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn le24(v: u32) -> [u8; 3] {
    [v as u8, (v >> 8) as u8, (v >> 16) as u8]
}

/// A real 8 × 8 lossless WebP with its `VP8L` header rewritten to `w × h` (14 bits each: at most
/// 16,384 a side).
fn webp_lossless_bomb(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let img = RgbaImage::from_pixel(8, 8, Rgba([1, 2, 3, 255]));
    image::codecs::webp::WebPEncoder::new_lossless(&mut out).write_image(img.as_raw(), 8, 8, image::ExtendedColorType::Rgba8).unwrap();
    let at = out.windows(4).position(|c| c == b"VP8L").expect("a lossless WebP") + 8;
    assert_eq!(out[at], 0x2f);
    let old = u32::from_le_bytes(out[at + 1..at + 5].try_into().unwrap());
    let bits = (old & !0x0FFF_FFFF) | ((w - 1) & 0x3fff) | (((h - 1) & 0x3fff) << 14);
    out[at + 1..at + 5].copy_from_slice(&bits.to_le_bytes());
    out
}

/// An extended WebP whose `VP8X` canvas is `w × h`, holding `frames` animation frames of
/// `frame` each (or, with no frames, a tiny lossless image).
fn webp_extended(w: u32, h: u32, frames: u32, frame: (u32, u32)) -> Vec<u8> {
    let mut vp8x = vec![if frames > 0 { 0x02 } else { 0x00 }, 0, 0, 0];
    vp8x.extend_from_slice(&le24(w - 1));
    vp8x.extend_from_slice(&le24(h - 1));
    let mut chunks: Vec<(&[u8; 4], Vec<u8>)> = vec![(b"VP8X", vp8x)];
    if frames > 0 {
        chunks.push((b"ANIM", vec![0, 0, 0, 0, 0, 0]));
        for _ in 0..frames {
            let mut anmf = Vec::new();
            anmf.extend_from_slice(&le24(0));
            anmf.extend_from_slice(&le24(0));
            anmf.extend_from_slice(&le24(frame.0 - 1));
            anmf.extend_from_slice(&le24(frame.1 - 1));
            anmf.extend_from_slice(&le24(100));
            anmf.push(0);
            chunks.push((b"ANMF", anmf));
        }
    } else {
        chunks.push((b"VP8L", vec![0x2f, 0, 0, 0, 0]));
    }
    riff(&chunks)
}

/// A real 4 × 4 BMP with its size fields rewritten to `w × h`.
fn bmp_bomb(w: i32, h: i32) -> Vec<u8> {
    let mut out = Vec::new();
    let img = RgbImage::from_pixel(4, 4, Rgb([9, 8, 7]));
    image::codecs::bmp::BmpEncoder::new(&mut out).write_image(img.as_raw(), 4, 4, image::ExtendedColorType::Rgb8).unwrap();
    out[18..22].copy_from_slice(&w.to_le_bytes());
    out[22..26].copy_from_slice(&h.to_le_bytes());
    out
}

// ── The tests ───────────────────────────────────────────────────────────────────────────────

#[test]
fn a_bomb_is_refused_from_its_header_in_every_format() {
    // Over the side cap, and within it but over the pixel cap.
    let wide = MAX_SIDE + 1;
    let square = (MAX_PIXELS as f64).sqrt() as u32 + 100;
    assert!(square <= MAX_SIDE && square as u64 * square as u64 > MAX_PIXELS);

    refused("PNG, too wide", &png_bomb(wide, 1), (wide, 1));
    refused("PNG, too many pixels", &png_bomb(square, square), (square, square));
    refused("PNG, the format's 2^31 - 1", &png_bomb(i32::MAX as u32, i32::MAX as u32), (i32::MAX as u32, i32::MAX as u32));

    refused("JPEG, the format's largest", &jpeg_bomb(u16::MAX, u16::MAX), (65_535, 65_535));
    refused("JPEG, too many pixels", &jpeg_bomb(square as u16, square as u16), (square, square));

    refused("GIF, the format's largest screen", &gif((u16::MAX, u16::MAX), &[(1, 1)]), (65_535, 65_535));
    refused("GIF, a frame larger than its screen", &gif((10, 10), &[(u16::MAX, u16::MAX)]), (10, 10));

    refused("WebP lossless, the format's largest", &webp_lossless_bomb(16_384, 16_384), (16_384, 16_384));
    refused("WebP extended, the format's largest canvas", &webp_extended(1 << 24, 1 << 24, 0, (1, 1)), (1 << 24, 1 << 24));
    refused("WebP animated, a frame over the caps", &webp_extended(100, 100, 1, (1 << 24, 1 << 24)), (100, 100));

    refused("BMP, too wide", &bmp_bomb(wide as i32, 1), (wide, 1));
    refused("BMP, too many pixels", &bmp_bomb(square as i32, square as i32), (square, square));
}

#[test]
fn gpui_gets_no_animation_whose_frames_together_are_too_large() {
    // 1,000 × 1,000 with 100 frames: one frame at a time (the chat's player) is fine; GPUI's
    // decoder would hold all of them (400 MB).
    let gif = gif((1000, 1000), &[(1, 1); 100]);
    let p = probe(&gif).unwrap();
    assert_eq!((p.width, p.height, p.frames), (1000, 1000, 100));
    assert!(p.check().is_ok());
    let (largest, checked) = largest_allocation(|| check_for_gpui(&gif));
    assert!(matches!(checked, Err(Error::PictureTooLarge { width: 1000, height: 1000 })) && largest < SMALL, "{checked:?}, {largest} bytes");
    let webp = webp_extended(1000, 1000, 100, (1000, 1000));
    let p = probe(&webp).unwrap();
    assert_eq!((p.width, p.height, p.frames), (1000, 1000, 100));
    assert!(matches!(check_for_gpui(&webp), Err(Error::PictureTooLarge { .. })));
    // A GIF search tile's size passes.
    assert!(check_for_gpui(&gif_tile()).is_ok());
}

fn gif_tile() -> Vec<u8> {
    gif((220, 165), &[(220, 165); 30])
}

#[test]
fn pictures_within_the_caps_decode() {
    // A phone photo's proportions at a size a test can afford; its decode allocates what its
    // pixels need (RGB, 3 bytes each), and the header reads the same size.
    let mut jpeg = Vec::new();
    let img = RgbImage::from_fn(2000, 1500, |x, y| Rgb([(x % 256) as u8, (y % 256) as u8, 90]));
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 70).write_image(img.as_raw(), 2000, 1500, image::ExtendedColorType::Rgb8).unwrap();
    let (largest, decoded) = largest_allocation(|| decode_network_image(&jpeg));
    let decoded = decoded.unwrap();
    assert_eq!((decoded.width(), decoded.height()), (2000, 1500));
    assert!(largest >= 2000 * 1500 * 3, "{largest}");
    assert!(check_for_gpui(&jpeg).is_ok());
    // Each format the client shows, small and real.
    let rgba = RgbaImage::from_pixel(40, 30, Rgba([200, 100, 50, 255]));
    for format in [image::ImageFormat::Png, image::ImageFormat::Gif, image::ImageFormat::WebP, image::ImageFormat::Bmp, image::ImageFormat::Jpeg] {
        let mut bytes = Vec::new();
        if format == image::ImageFormat::Jpeg || format == image::ImageFormat::Bmp {
            image::DynamicImage::ImageRgba8(rgba.clone()).to_rgb8().write_to(&mut Cursor::new(&mut bytes), format).unwrap();
        } else {
            rgba.write_to(&mut Cursor::new(&mut bytes), format).unwrap();
        }
        let img = decode_network_image(&bytes).unwrap_or_else(|e| panic!("{format:?}: {e}"));
        assert_eq!((img.width(), img.height()), (40, 30), "{format:?}");
        let p = check_for_gpui(&bytes).unwrap_or_else(|e| panic!("{format:?}: {e}"));
        assert_eq!((p.width, p.height, p.frames), (40, 30, 1), "{format:?}");
    }
    // Not a picture at all, or a damaged one within the caps: a failure, not a refusal for size.
    assert!(matches!(decode_network_image(b"<html>not a picture</html>"), Err(Error::Image(_))));
    assert!(matches!(check_for_gpui(b""), Err(Error::Image(_))));
    let mut png = Vec::new();
    rgba.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
    assert!(matches!(decode_network_image(&png[..png.len() / 2]), Err(Error::Image(_))), "a PNG cut in half");
    assert!(matches!(decode_network_image(&png[..20]), Err(Error::Image(_))), "a PNG cut inside its IHDR");
}

/// The caps for a size a message declares (the viewer asks before fetching an original): the
/// largest picture within them passes, a pixel more on either cap doesn't, an unknown size passes.
#[test]
fn a_declared_size_over_the_caps() {
    assert!(!over_caps(0, 0) && !over_caps(MAX_SIDE, 1) && !over_caps(8192, 8192));
    assert_eq!(8192u64 * 8192, MAX_PIXELS);
    assert!(over_caps(MAX_SIDE + 1, 1) && over_caps(1, MAX_SIDE + 1));
    assert!(over_caps(8193, 8192) && over_caps(9000, 9000));
    // A 108 MP phone photo, a 200 MP one; the 50 MP and 60 MP ones pass.
    assert!(over_caps(12_000, 9_000) && over_caps(16_320, 12_240));
    assert!(!over_caps(8160, 6120) && !over_caps(9504, 6336));
}

/// What the check replaced: the shared decoder the uploader keeps (a local file, the user's own
/// choice) takes the PNG bomb's word for it and allocates the whole canvas before it finds the
/// data is a few bytes. (The allocation is zeroed memory nobody touches: no RAM is used.)
#[test]
fn without_the_check_the_bomb_allocates_its_claim() {
    let square = (MAX_PIXELS as f64).sqrt() as u32 + 100;
    let bomb = png_bomb(square, square);
    let (largest, decoded) = largest_allocation(|| decibell_attachments::thumbs::decode_image_bytes(&bomb));
    assert!(decoded.is_err());
    assert!(largest as u64 >= square as u64 * square as u64 * 4, "the unbounded decode allocated only {largest} bytes");
    eprintln!("the unbounded decoder: {} bytes of PNG made it allocate {largest} bytes at once", bomb.len());
}
