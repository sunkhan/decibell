//! Bounds on decoding a picture whose bytes came from the network (audit 2, B-16): a link
//! preview's image, an attachment's original or its sender-made thumbnails, an avatar, a server
//! picture, a stream poster, a GIF search tile. A file's header can claim any size: a few hundred
//! bytes of PNG or GIF can declare 65,535 × 65,535 pixels (16 GiB of RGBA), and the `image`
//! crate's default allowance (512 MiB per decode, no dimension cap) let such a file cost hundreds
//! of MB, two decodes at a time. Here the size is read from the header **before** any pixel buffer
//! exists ([`probe`]), and a picture over the caps is refused with no decode at all; the decode
//! itself then runs under an allocation limit to match ([`image_limits`]).
//!
//! **The caps fit the largest picture the client legitimately shows.** A phone's or a camera's
//! full-resolution photo: 48–50 MP phone sensors (8160 × 6120 = 49.9 MP), the 60 MP of a
//! full-frame camera (9504 × 6336), an iPhone panorama (up to 63 MP). [`MAX_PIXELS`] = 2²⁶
//! (67,108,864 px) holds all of them; a 108 MP or 200 MP phone's full-resolution mode is refused
//! (the 200 MP one was already: its RGB decode is over the old 512 MiB allowance). [`MAX_SIDE`]
//! = 32,768 holds a full-page screenshot (Chromium and Firefox capture at most 32,767 px; nothing
//! a camera makes is longer). [`MAX_ALLOC`] is one 8-bit RGBA buffer at the pixel cap (256 MiB):
//! a JPEG decodes to 3 bytes a pixel, a PNG with alpha to 4; a 16-bit PNG that large is refused.
//!
//! Animations: the chat's own player (`FrameSource` in `decibell-chat-content`) decodes one
//! frame at a time on a canvas of at most 16 MP (its existing cap, kept). GPUI's own decoder
//! (avatars, server pictures, the GIF picker's tiles: `gpui::Image`) decodes **every** frame up
//! front as a full canvas, so for it [`check_for_gpui`] also bounds frames × canvas by
//! [`MAX_GPUI_FRAMES_ALLOC`].
//!
//! Formats: what the client shows (JPEG, PNG, GIF, WebP, BMP) by their magic bytes; anything else
//! the `image` crate recognises is measured by its own header reader under the same caps, and a
//! file nobody recognises is refused.
//!
//! **A refusal for size is typed**: [`Error::PictureTooLarge`], told apart from a file that is
//! damaged or not a picture ([`Error::Image`]). It is no failure a retry could mend, so the views
//! say so instead of offering to try again: the image viewer keeps the thumbnail and says the
//! picture is too large to show at full size, and Save still writes the original file (owner
//! decision a14, 2026-12-05). [`over_caps`] answers the same question for a size a message
//! declares, before anything is fetched.

use std::io::Cursor;

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};

use crate::Error;

/// The longest side a network picture may have, in pixels.
pub const MAX_SIDE: u32 = 32_768;
/// The most pixels a network picture may have: 2²⁶.
pub const MAX_PIXELS: u64 = 1 << 26;
/// What one decode may allocate: one 8-bit RGBA buffer at [`MAX_PIXELS`] (256 MiB).
pub const MAX_ALLOC: u64 = MAX_PIXELS * 4;
/// What GPUI's decode of an animation may hold: every frame as a full RGBA canvas (64 MiB: a
/// 512 × 512 animated server picture of 64 frames, or a GIF search tile many times over).
pub const MAX_GPUI_FRAMES_ALLOC: u64 = 64 << 20;

/// What a header says about a picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Probe {
    pub format: ImageFormat,
    /// The canvas (an animation's logical screen), as stored (before EXIF orientation).
    pub width: u32,
    pub height: u32,
    /// Frames in the file: 1 for a still, the image blocks of a GIF, the `ANMF` chunks of an
    /// animated WebP.
    pub frames: u32,
    /// The largest frame rectangle, in pixels (a GIF frame may claim more than its canvas).
    pub largest_frame: u64,
}

impl Probe {
    fn still(format: ImageFormat, (width, height): (u32, u32)) -> Probe {
        Probe { format, width, height, frames: 1, largest_frame: width as u64 * height as u64 }
    }

    /// The picture is within the caps (see the module doc): [`Error::PictureTooLarge`] when it
    /// is over them.
    pub fn check(&self) -> Result<(), Error> {
        let (w, h) = (self.width, self.height);
        if w == 0 || h == 0 {
            return Err(Error::Image(format!("a picture of {w} × {h} pixels")));
        }
        if over_caps(w, h) || self.largest_frame > MAX_PIXELS {
            return Err(Error::PictureTooLarge { width: w, height: h });
        }
        Ok(())
    }
}

/// Whether a picture of `width` × `height` pixels is over the caps ([`MAX_SIDE`], [`MAX_PIXELS`]):
/// for a size a message declares, so that a picture refused anyway isn't fetched to be decoded.
/// An unknown size (0) is not over them.
pub fn over_caps(width: u32, height: u32) -> bool {
    width > MAX_SIDE || height > MAX_SIDE || width as u64 * height as u64 > MAX_PIXELS
}

/// The format by the file's first bytes; `None` when it is none of the formats the client shows.
fn sniff(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::WebP)
    } else if bytes.starts_with(b"BM") {
        Some(ImageFormat::Bmp)
    } else {
        None
    }
}

fn le16(b: &[u8], at: usize) -> Option<u32> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as u32)
}

fn le24(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at + 3)?;
    Some(s[0] as u32 | (s[1] as u32) << 8 | (s[2] as u32) << 16)
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// A PNG's size from its `IHDR`, the chunk that must come first. Read here rather than by the
/// codec, whose header reader refuses a size it couldn't hold before saying what the size is.
fn probe_png(b: &[u8]) -> Result<Probe, Error> {
    let bad = || Error::Image("a damaged PNG".into());
    if b.get(12..16) != Some(&b"IHDR"[..]) {
        return Err(bad());
    }
    Ok(Probe::still(ImageFormat::Png, (be32(b, 16).ok_or_else(bad)?, be32(b, 20).ok_or_else(bad)?)))
}

/// A codec's header reader failed: refused for size when it said the picture is too large to
/// hold (its limits), else a damaged file.
fn header_error(e: image::ImageError) -> Error {
    match e {
        image::ImageError::Limits(_) => Error::PictureTooLarge { width: 0, height: 0 },
        e => Error::Image(e.to_string()),
    }
}

/// A GIF's logical screen and its image blocks, walked without decompressing anything.
fn probe_gif(b: &[u8]) -> Result<Probe, Error> {
    let bad = || Error::Image("a damaged GIF".into());
    // A zero-sized screen is drawn at one pixel (the chat's player does the same).
    let (width, height) = (le16(b, 6).ok_or_else(bad)?.max(1), le16(b, 8).ok_or_else(bad)?.max(1));
    let flags = *b.get(10).ok_or_else(bad)?;
    let mut pos = 13usize;
    if flags & 0x80 != 0 {
        pos += 3 << ((flags & 7) + 1);
    }
    // Data sub-blocks: a length byte, that many bytes, until a zero length.
    let skip_blocks = |mut pos: usize| -> Option<usize> {
        loop {
            let n = *b.get(pos)? as usize;
            pos += 1;
            if n == 0 {
                return Some(pos);
            }
            pos += n;
        }
    };
    let (mut frames, mut largest) = (0u32, 0u64);
    // A file cut short ends the walk: what was counted stands (the decoders stop there too).
    while let Some(&block) = b.get(pos) {
        match block {
            0x21 => match skip_blocks(pos + 2) {
                Some(next) => pos = next,
                None => break,
            },
            0x2C => {
                let (Some(fw), Some(fh), Some(&f)) = (le16(b, pos + 5), le16(b, pos + 7), b.get(pos + 9)) else { break };
                frames += 1;
                largest = largest.max(fw as u64 * fh as u64);
                pos += 10;
                if f & 0x80 != 0 {
                    pos += 3 << ((f & 7) + 1);
                }
                // The LZW minimum code size, then the data.
                match skip_blocks(pos + 1) {
                    Some(next) => pos = next,
                    None => break,
                }
            }
            0x3B => break,
            _ => return Err(bad()),
        }
    }
    Ok(Probe { format: ImageFormat::Gif, width, height, frames: frames.max(1), largest_frame: largest })
}

/// A WebP's canvas (`VP8X`, else its one `VP8 ` / `VP8L` image) and its `ANMF` frames, from the
/// RIFF chunk headers.
fn probe_webp(b: &[u8]) -> Result<Probe, Error> {
    let bad = || Error::Image("a damaged WebP".into());
    let mut pos = 12usize;
    let (mut canvas, mut image, mut frames, mut largest) = (None, None, 0u32, 0u64);
    while let (Some(fourcc), Some(size)) = (b.get(pos..pos + 4), le32(b, pos + 4)) {
        let data = pos + 8;
        match fourcc {
            b"VP8X" => canvas = Some((le24(b, data + 4).ok_or_else(bad)? + 1, le24(b, data + 7).ok_or_else(bad)? + 1)),
            b"VP8 " => {
                // A key frame's start code, then 14-bit width and height.
                if b.get(data + 3..data + 6) != Some(&[0x9d, 0x01, 0x2a][..]) {
                    return Err(bad());
                }
                image = Some((le16(b, data + 6).ok_or_else(bad)? & 0x3fff, le16(b, data + 8).ok_or_else(bad)? & 0x3fff));
            }
            b"VP8L" => {
                if b.get(data) != Some(&0x2f) {
                    return Err(bad());
                }
                let bits = le32(b, data + 1).ok_or_else(bad)?;
                image = Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1));
            }
            b"ANMF" => {
                frames += 1;
                let (fw, fh) = (le24(b, data + 6).ok_or_else(bad)? + 1, le24(b, data + 9).ok_or_else(bad)? + 1);
                largest = largest.max(fw as u64 * fh as u64);
            }
            _ => {}
        }
        // Chunks are padded to an even length.
        pos = data.saturating_add(size as usize).saturating_add(size as usize & 1);
    }
    let (width, height) = canvas.or(image).ok_or_else(bad)?;
    let frames = frames.max(1);
    let largest = if largest == 0 { width as u64 * height as u64 } else { largest };
    Ok(Probe { format: ImageFormat::WebP, width, height, frames, largest_frame: largest })
}

/// What `bytes` claim to be, from their header alone: nothing is decoded and no pixel buffer is
/// made (the headers are read in place, or by the codec's own header reader).
pub fn probe(bytes: &[u8]) -> Result<Probe, Error> {
    match sniff(bytes) {
        Some(ImageFormat::Gif) => probe_gif(bytes),
        Some(ImageFormat::WebP) => probe_webp(bytes),
        Some(ImageFormat::Png) => probe_png(bytes),
        Some(format) => {
            let dims = ImageReader::with_format(Cursor::new(bytes), format).into_dimensions().map_err(header_error)?;
            Ok(Probe::still(format, dims))
        }
        None => {
            let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|e| Error::Image(e.to_string()))?;
            let format = reader.format().ok_or_else(|| Error::Image("not a picture".into()))?;
            let dims = reader.into_dimensions().map_err(header_error)?;
            Ok(Probe::still(format, dims))
        }
    }
}

/// The `image` crate's limits for a network decode: the caps, and [`MAX_ALLOC`].
pub fn image_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_ALLOC);
    limits
}

/// Decodes a still from the network (an animation's first frame), EXIF orientation applied:
/// refused from the header when it is over the caps, then decoded under [`image_limits`].
pub fn decode_network_image(bytes: &[u8]) -> Result<DynamicImage, Error> {
    let probe = probe(bytes)?;
    probe.check()?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), probe.format);
    reader.limits(image_limits());
    let mut decoder = reader.into_decoder().map_err(|e| Error::Image(e.to_string()))?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| Error::Image(e.to_string()))?;
    img.apply_orientation(orientation);
    Ok(img)
}

/// Whether GPUI may decode `bytes` (a `gpui::Image` drawn by `img()`): within the caps, and an
/// animation's frames together within [`MAX_GPUI_FRAMES_ALLOC`] (GPUI decodes them all at once,
/// each as a full canvas, with the `image` crate's GIF decoder that has no limits of its own).
pub fn check_for_gpui(bytes: &[u8]) -> Result<Probe, Error> {
    let probe = probe(bytes)?;
    probe.check()?;
    if probe.frames > 1 && probe.frames as u64 * probe.width as u64 * probe.height as u64 * 4 > MAX_GPUI_FRAMES_ALLOC {
        log::debug!("[pictures] an animation too large for GPUI's decode: {} frames of {} × {}", probe.frames, probe.width, probe.height);
        return Err(Error::PictureTooLarge { width: probe.width, height: probe.height });
    }
    Ok(probe)
}
