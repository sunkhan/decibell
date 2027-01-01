//! What a stream's decoder thread drives: a [`PictureDecoder`] made by the platform's
//! [`Backend`], and the FFmpeg plumbing both the hardware and the software decoders share.
//!
//! The software decoder lives here because it is the same on every platform: FFmpeg's own
//! H.264 / HEVC decoders or dav1d, handing each picture's planes to an [`Uploader`] (the
//! platform's way of getting them into textures).

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use ffmpeg_sys_next as ff;
use parking_lot::Mutex;

use crate::codec::{Codec, CodecSupport, DecodeBackend, DecodePath};
use crate::select::Order;
use crate::packet::{PADDING, Packet};
use crate::stats::Counters;

/// Why a decode or an open failed, as far as recovery cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The GPU device the decoder lives on is gone (or was replaced). Every decoder on it is
    /// dead; decode again once the renderer has a new device.
    DeviceLost,
    /// This decoder failed; another one (software) may work.
    Decoder,
}

#[derive(Debug)]
pub(crate) struct DecodeError {
    pub failure: Failure,
    pub message: String,
}

impl DecodeError {
    pub fn decoder(message: impl Into<String>) -> Self {
        Self {
            failure: Failure::Decoder,
            message: message.into(),
        }
    }

    pub fn device_lost(message: impl Into<String>) -> Self {
        Self {
            failure: Failure::DeviceLost,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub(crate) type DecodeResult<T> = Result<T, DecodeError>;

/// One row of a published picture's luma plane, read back from where the renderer samples it.
/// For tests: the test streams carry their frame number as a barcode in the top rows.
#[derive(Clone, Debug)]
pub struct LumaRow {
    /// The serial of the frame (1-based count of packets handed to this stream's decoders).
    pub serial: u64,
    pub width: u32,
    pub height: u32,
    pub row: u32,
    pub bytes: Vec<u8>,
}

/// A pending request for a [`LumaRow`] of the next published picture.
#[derive(Default)]
pub(crate) struct CaptureCell {
    wanted: AtomicBool,
    request: Mutex<Option<(f32, mpsc::Sender<LumaRow>)>>,
}

impl CaptureCell {
    pub fn request(&self, y_fraction: f32) -> mpsc::Receiver<LumaRow> {
        let (sender, receiver) = mpsc::channel();
        *self.request.lock() = Some((y_fraction, sender));
        self.wanted.store(true, Ordering::Release);
        receiver
    }

    /// The row to read from a picture `height` rows tall, when a capture is pending.
    pub fn take(&self, height: u32) -> Option<(u32, mpsc::Sender<LumaRow>)> {
        if !self.wanted.swap(false, Ordering::AcqRel) {
            return None;
        }
        let (y_fraction, sender) = self.request.lock().take()?;
        let row = ((height as f32 * y_fraction) as u32).min(height.saturating_sub(1));
        Some((row, sender))
    }
}

/// What a decoder needs to know about the frame it is given.
pub(crate) struct FrameCx<'a> {
    pub counters: &'a Counters,
    /// The frame's serial: the tag its picture is published with.
    pub serial: u64,
    pub capture: &'a CaptureCell,
    /// A timed stream's clock (a file being played) and the epoch of the packet in hand:
    /// decoded pictures wait for it before they are published. `None`: a live stream, whose
    /// pictures are published as they are decoded.
    pub timing: Option<(&'a dyn crate::timed::Timing, u32)>,
}

impl FrameCx<'_> {
    /// Whether the decoded picture with this presentation time is to be published. A live
    /// stream: always, at once. A timed one: waits until the picture is due, and may then say
    /// no (decoded only to reach a seek target, or nothing shows the stream).
    pub fn admit(&self, pts: i64) -> bool {
        match self.timing {
            None => true,
            Some((timing, epoch)) => timing.admit(epoch, pts) == crate::timed::Admit::Show,
        }
    }
}

pub(crate) trait PictureDecoder: Send {
    fn backend(&self) -> DecodeBackend;
    fn path(&self) -> DecodePath {
        self.backend().path()
    }
    /// Decodes one whole encoded frame and hands the pictures it yields to the stream's
    /// surface. Returns how many were handed over (0 or 1: streams have no reordering).
    fn decode(
        &mut self,
        packet: Packet,
        keyframe: bool,
        pts: i64,
        cx: &FrameCx<'_>,
    ) -> DecodeResult<u32>;
    /// Forgets what was decoded so far, keeping the decoder open (a seek in a file). False:
    /// this decoder cannot; the hub opens a new one instead.
    fn flush(&mut self) -> bool {
        false
    }
}

/// What the hub asks of the platform.
pub(crate) trait Backend: Send + Sync + 'static {
    /// The decoders this machine could use, best first (`select.rs` walks it). Software only
    /// while the renderer has no device.
    fn order(&self) -> Order;
    /// Opens `backend`'s decoder for a stream. An error that is not a device loss means this
    /// decoder does not work for the codec here.
    fn open(
        &self,
        backend: DecodeBackend,
        codec: Codec,
        description: Option<&[u8]>,
        target: &crate::hub::StreamTarget,
    ) -> DecodeResult<Box<dyn PictureDecoder>>;
    /// Whether a decoder can be opened now (false between a device loss and the renderer's
    /// new device).
    fn ready(&self) -> bool;
    /// Makes the renderer abandon its device as after a real loss (tests).
    fn simulate_device_loss(&self);
    /// What `backend` would do with `codec` as far as can be told without opening a decoder
    /// (the driver's lists, the FFmpeg build): `path` is `None` when it certainly cannot.
    fn support(&self, backend: DecodeBackend, codec: Codec) -> CodecSupport;
    /// Names the GPU and its driver version: what a probe's result is valid for. `None`: the
    /// renderer has no device yet.
    fn device_key(&self) -> Option<String>;
    /// Whether a 10 / 12-bit picture keeps its depth on the way to the renderer (16-bit plane
    /// textures) or is uploaded as its 8 most significant bits.
    fn deep_planes(&self) -> bool {
        false
    }
    /// Whether `backend` has a hardware 4:4:4 unpack path for `codec` on the current GPU.
    /// When `false`, 4:4:4 streams skip `backend` silently (without firing `BackendFailed` or
    /// poisoning 4:2:0 `Selector::skip`) and go straight to the next backend / software decode.
    fn supports_wide_chroma(&self, _backend: DecodeBackend, _codec: Codec) -> bool {
        false
    }
    /// Plane textures alive in the process (tests: that a closed stream frees them).
    fn live_textures(&self) -> i64;
    /// Lets the renderer's device notice which of its submissions the GPU has finished, so the
    /// pictures they sampled are released. Does not wait.
    fn collect(&self);
}

pub(crate) fn av_error(code: c_int) -> String {
    let mut buffer = [0 as c_char; 128];
    // Safety: the buffer is writable for its length; av_strerror terminates it.
    unsafe {
        ff::av_strerror(code, buffer.as_mut_ptr(), buffer.len());
        CStr::from_ptr(buffer.as_ptr())
            .to_string_lossy()
            .into_owned()
    }
}

/// Whether FFmpeg was built with a software decoder for `codec`.
pub(crate) fn has_software_decoder(codec: Codec) -> bool {
    !find_decoder(codec, false).is_null()
}

/// What the software decoders do with `codec`.
pub(crate) fn software_support(codec: Codec) -> CodecSupport {
    let has = has_software_decoder(codec);
    CodecSupport {
        codec,
        path: has.then_some(DecodePath::Software),
        backend: has.then_some(DecodeBackend::Software),
        probed: false,
        max_size: None,
    }
}

fn find_decoder(codec: Codec, hardware: bool) -> *const ff::AVCodec {
    // Safety: lookups in FFmpeg's static codec table.
    unsafe {
        match codec {
            Codec::H264 => ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_H264),
            Codec::Hevc => ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_HEVC),
            // FFmpeg's own AV1 decoder only decodes through a hwaccel; dav1d is the software one.
            Codec::Av1 if hardware => ff::avcodec_find_decoder_by_name(c"av1".as_ptr()),
            Codec::Av1 => ff::avcodec_find_decoder_by_name(c"libdav1d".as_ptr()),
            Codec::Vp8 if hardware => std::ptr::null(),
            Codec::Vp8 => ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_VP8),
            // FFmpeg's own VP9 decoder is both: software, and the host of the hwaccels.
            Codec::Vp9 => ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_VP9),
        }
    }
}

/// FFmpeg's log level follows `DECIBELL_VIDEO_FFMPEG_LOG` (a number, FFmpeg's scale: 16 error,
/// 24 warning, 32 info, 40 verbose); errors only by default. Set once, at the first open.
fn init_logging() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let level = std::env::var("DECIBELL_VIDEO_FFMPEG_LOG")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(16);
        // Safety: a global integer in libavutil.
        unsafe { ff::av_log_set_level(level) };
    });
}

unsafe extern "C" fn free_packet(opaque: *mut c_void, _data: *mut u8) {
    // Safety: `opaque` is the carrier `send` handed to av_buffer_create, freed once.
    unsafe { Packet::free_raw(opaque) };
}

/// An open `AVCodecContext` with the one packet and one frame it is driven through.
pub(crate) struct FfDecoder {
    context: *mut ff::AVCodecContext,
    packet: *mut ff::AVPacket,
    pub frame: *mut ff::AVFrame,
}

// Safety: used by one decoder thread at a time; FFmpeg contexts are not thread-affine.
unsafe impl Send for FfDecoder {}

pub(crate) type GetFormat =
    unsafe extern "C" fn(*mut ff::AVCodecContext, *const ff::AVPixelFormat) -> ff::AVPixelFormat;

/// The body of a hardware decoder's `get_format`: `wanted` or nothing (failing the stream's
/// first packet, so that it moves to the next decoder instead of FFmpeg decoding on the CPU
/// behind our back).
///
/// # Safety
/// `formats` is the list FFmpeg passes to `get_format`, terminated by `AV_PIX_FMT_NONE`.
pub(crate) unsafe fn pick_format(
    formats: *const ff::AVPixelFormat,
    wanted: ff::AVPixelFormat,
) -> ff::AVPixelFormat {
    // Safety: the caller's contract; read as integers (a value this FFmpeg knows and the
    // bindings do not must not become an invalid Rust enum).
    unsafe {
        let mut format = formats.cast::<c_int>();
        while *format != -1 {
            if *format == wanted as c_int {
                return wanted;
            }
            format = format.add(1);
        }
    }
    ff::AVPixelFormat::AV_PIX_FMT_NONE
}

impl FfDecoder {
    /// `hardware`: the device context to decode on and the `get_format` that picks its pixel
    /// format; `None` decodes in software on `threads` slice / tile threads. `description` is
    /// the stream's out-of-band configuration record (hvcC / av1C / avcC), when it has one.
    pub fn open(
        codec: Codec,
        description: Option<&[u8]>,
        hardware: Option<(*mut ff::AVBufferRef, GetFormat)>,
        threads: usize,
        reorder: bool,
    ) -> DecodeResult<Self> {
        init_logging();
        let decoder = find_decoder(codec, hardware.is_some());
        if decoder.is_null() {
            return Err(DecodeError::decoder(format!(
                "FFmpeg has no {} decoder for {}",
                if hardware.is_some() {
                    "hardware"
                } else {
                    "software"
                },
                codec.label()
            )));
        }
        // Safety: plain FFmpeg object setup; every pointer is checked before use and freed on
        // the error paths by `Drop`.
        unsafe {
            let context = ff::avcodec_alloc_context3(decoder);
            if context.is_null() {
                return Err(DecodeError::decoder("avcodec_alloc_context3 failed"));
            }
            let mut this = Self {
                context,
                packet: std::ptr::null_mut(),
                frame: std::ptr::null_mut(),
            };
            // Streams have no reordering: every packet in gives its picture out. A file may
            // have B-frames: its decoder gives pictures out in presentation order.
            if !reorder {
                (*context).flags |= ff::AV_CODEC_FLAG_LOW_DELAY as c_int;
            }
            (*context).pkt_timebase = ff::AVRational {
                num: 1,
                den: 1_000_000,
            };
            if let Some(description) = description.filter(|bytes| !bytes.is_empty()) {
                let extradata = ff::av_mallocz(description.len() + PADDING).cast::<u8>();
                if extradata.is_null() {
                    return Err(DecodeError::decoder("out of memory"));
                }
                std::ptr::copy_nonoverlapping(description.as_ptr(), extradata, description.len());
                (*context).extradata = extradata;
                (*context).extradata_size = description.len() as c_int;
            }
            match hardware {
                Some((device, get_format)) => {
                    (*context).hw_device_ctx = ff::av_buffer_ref(device);
                    (*context).get_format = Some(get_format);
                    (*context).thread_count = 1;
                }
                None => {
                    (*context).thread_count = threads.max(1) as c_int;
                    // Frame threads would add a frame of delay per thread.
                    (*context).thread_type = ff::FF_THREAD_SLICE as c_int;
                }
            }
            let opened = ff::avcodec_open2(context, decoder, std::ptr::null_mut());
            if opened < 0 {
                return Err(DecodeError::decoder(format!(
                    "opening the {} decoder: {}",
                    codec.label(),
                    av_error(opened)
                )));
            }
            this.packet = ff::av_packet_alloc();
            this.frame = ff::av_frame_alloc();
            if this.packet.is_null() || this.frame.is_null() {
                return Err(DecodeError::decoder("out of memory"));
            }
            Ok(this)
        }
    }

    /// Hands one encoded frame to the decoder. The packet's buffer is not copied: FFmpeg holds
    /// it by reference and its owner is dropped when FFmpeg is done with it.
    pub fn send(&mut self, packet: Packet, keyframe: bool, pts: i64) -> DecodeResult<()> {
        if packet.is_empty() {
            // The end of a file (`TimedFrame::end`): the pictures the decoder still holds for
            // reordering come out. A live stream never sends an empty frame.
            drop(packet);
            // Safety: a null packet starts draining.
            let sent = unsafe { ff::avcodec_send_packet(self.context, std::ptr::null()) };
            if sent < 0 && sent != ff::AVERROR_EOF {
                return Err(DecodeError::decoder(format!(
                    "avcodec_send_packet (end): {}",
                    av_error(sent)
                )));
            }
            return Ok(());
        }
        let (data, len, opaque) = packet.into_raw();
        // Safety: `self.packet` is a blank packet; the buffer is alive until `free_packet`.
        unsafe {
            let buffer = ff::av_buffer_create(
                data,
                len,
                Some(free_packet),
                opaque,
                ff::AV_BUFFER_FLAG_READONLY as c_int,
            );
            if buffer.is_null() {
                Packet::free_raw(opaque);
                return Err(DecodeError::decoder("out of memory"));
            }
            let packet = self.packet;
            (*packet).buf = buffer;
            (*packet).data = data;
            (*packet).size = len as c_int;
            (*packet).pts = pts;
            (*packet).dts = pts;
            (*packet).flags = if keyframe {
                ff::AV_PKT_FLAG_KEY as c_int
            } else {
                0
            };
            let sent = ff::avcodec_send_packet(self.context, packet);
            // Drops our reference; the decoder keeps its own for as long as it reads the bytes.
            ff::av_packet_unref(packet);
            if sent < 0 {
                return Err(DecodeError::decoder(format!(
                    "avcodec_send_packet: {}",
                    av_error(sent)
                )));
            }
        }
        Ok(())
    }

    /// The next decoded picture into `self.frame` (unref it when done). False: none ready.
    pub fn receive(&mut self) -> DecodeResult<bool> {
        // Safety: context and frame are valid for the decoder's life.
        let received = unsafe { ff::avcodec_receive_frame(self.context, self.frame) };
        if received == ff::AVERROR(ff::EAGAIN) || received == ff::AVERROR_EOF {
            return Ok(false);
        }
        if received < 0 {
            return Err(DecodeError::decoder(format!(
                "avcodec_receive_frame: {}",
                av_error(received)
            )));
        }
        Ok(true)
    }

    /// Forgets everything decoded so far (a seek): the next packet must be a keyframe.
    pub fn flush(&mut self) {
        // Safety: the context is open.
        unsafe { ff::avcodec_flush_buffers(self.context) };
    }

    /// The presentation time of the frame in `self.frame`, in the packets' time base.
    pub fn frame_pts(&self) -> i64 {
        // Safety: the frame is valid.
        unsafe {
            let frame = self.frame;
            if (*frame).best_effort_timestamp != ff::AV_NOPTS_VALUE {
                (*frame).best_effort_timestamp
            } else {
                (*frame).pts
            }
        }
    }

    pub fn unref_frame(&mut self) {
        // Safety: the frame is valid; unref of an empty frame is a no-op.
        unsafe { ff::av_frame_unref(self.frame) };
    }

    /// What the frame in `self.frame` is.
    pub fn frame_info(&self) -> FrameInfo {
        // Safety: the frame is valid. Enum fields are read as integers: a value this FFmpeg
        // knows and the bindings do not must not become an invalid Rust enum.
        unsafe {
            let frame = self.frame;
            let int = |field: *const c_int| field.read();
            let format = int(std::ptr::addr_of!((*frame).format));
            let (sw_format, coded) = if (*frame).hw_frames_ctx.is_null() {
                (format, ((*frame).width, (*frame).height))
            } else {
                let frames = (*(*frame).hw_frames_ctx)
                    .data
                    .cast::<ff::AVHWFramesContext>();
                (
                    int(std::ptr::addr_of!((*frames).sw_format).cast()),
                    ((*frames).width, (*frames).height),
                )
            };
            let colorspace = int(std::ptr::addr_of!((*frame).colorspace).cast());
            let transfer = int(std::ptr::addr_of!((*frame).color_trc).cast());
            let primaries = int(std::ptr::addr_of!((*frame).color_primaries).cast());
            // Bits per sample, from the format's descriptor (8 when FFmpeg has none).
            let descriptor = if sw_format >= 0
                && sw_format < ff::AVPixelFormat::AV_PIX_FMT_NB as c_int
            {
                ff::av_pix_fmt_desc_get(std::mem::transmute::<c_int, ff::AVPixelFormat>(sw_format))
            } else {
                std::ptr::null()
            };
            let depth = if descriptor.is_null() {
                8
            } else {
                (*descriptor).comp[0].depth.clamp(8, 16) as u8
            };
            let transfer = match (transfer, primaries) {
                (16, _) => Transfer::Pq,  // AVCOL_TRC_SMPTE2084
                (18, _) => Transfer::Hlg, // AVCOL_TRC_ARIB_STD_B67
                (_, 9) => Transfer::Bt2020Sdr, // AVCOL_PRI_BT2020
                _ => Transfer::Sdr,
            };
            let range = int(std::ptr::addr_of!((*frame).color_range).cast());
            let chroma_location = int(std::ptr::addr_of!((*frame).chroma_location).cast());
            let height = (*frame).height.max(0) as u32;
            FrameInfo {
                width: (*frame).width.max(0) as u32,
                height,
                coded_width: coded.0.max(0) as u32,
                coded_height: coded.1.max(0) as u32,
                format,
                sw_format,
                color: ColorInfo {
                    matrix: match colorspace {
                        5 | 6 => Matrix::Bt601,   // AVCOL_SPC_BT470BG, SMPTE170M
                        9 | 10 => Matrix::Bt2020, // AVCOL_SPC_BT2020_NCL, _CL
                        1 => Matrix::Bt709,
                        // Unspecified: HDR and wide-gamut pictures are BT.2020; else what the
                        // streamer sends (BT.709 for HD).
                        _ if transfer != Transfer::Sdr => Matrix::Bt2020,
                        _ if height < 720 => Matrix::Bt601,
                        _ => Matrix::Bt709,
                    },
                    full_range: range == 2, // AVCOL_RANGE_JPEG
                    // AVCHROMA_LOC_CENTER = 2; the encoders here produce left-sited chroma
                    // (or say nothing, which means the same).
                    chroma_centered: chroma_location == 2,
                    depth,
                    transfer,
                },
                data: [
                    (*frame).data[0],
                    (*frame).data[1],
                    (*frame).data[2],
                    (*frame).data[3],
                ],
                linesize: [
                    (*frame).linesize[0],
                    (*frame).linesize[1],
                    (*frame).linesize[2],
                ],
            }
        }
    }
}

impl Drop for FfDecoder {
    fn drop(&mut self) {
        // Safety: each pointer is null or owned by this decoder.
        unsafe {
            ff::avcodec_free_context(&mut self.context);
            ff::av_packet_free(&mut self.packet);
            ff::av_frame_free(&mut self.frame);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Matrix {
    Bt601,
    Bt709,
    Bt2020,
}

/// What a picture's R'G'B' is: ordinary video, or something the draw has to bring to the SDR
/// target (the renderer's `SurfaceTransfer`, GPUI patch `0031`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Transfer {
    Sdr,
    /// HDR10: SMPTE ST 2084 on BT.2020 primaries.
    Pq,
    /// HLG (ARIB STD-B67) on BT.2020 primaries.
    Hlg,
    /// Gamma-encoded BT.2020 (wide-gamut SDR).
    Bt2020Sdr,
}

/// A picture's colour description, as the frame carries it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ColorInfo {
    pub matrix: Matrix,
    pub full_range: bool,
    pub chroma_centered: bool,
    /// Bits per sample: 8, or 10 / 12 (files only; a deeper picture's planes hold 16-bit
    /// samples).
    pub depth: u8,
    pub transfer: Transfer,
}

pub(crate) struct FrameInfo {
    /// The picture's size (the image behind it may be larger: coded size).
    pub width: u32,
    pub height: u32,
    /// The size of the image behind a hardware frame (its frames pool's): the picture is its
    /// top-left part.
    pub coded_width: u32,
    pub coded_height: u32,
    /// `AVPixelFormat` of the frame.
    pub format: c_int,
    /// For a hardware frame: what its image holds.
    pub sw_format: c_int,
    pub color: ColorInfo,
    pub data: [*mut u8; 4],
    pub linesize: [c_int; 3],
}

/// A software-decoded 4:2:0 or 4:4:4 picture: where its planes are in memory. 8-bit
/// (`color.depth`), or deeper with two bytes a sample (native order).
pub(crate) struct SwPicture<'a> {
    pub width: u32,
    pub height: u32,
    pub color: ColorInfo,
    /// A deep picture's samples have their code in the high bits (P010); else in the low bits
    /// (yuv420p10 / yuv444p10).
    pub high_bits: bool,
    /// True when the chroma planes are full `(width, height)` resolution (4:4:4); false for
    /// half-size 4:2:0 `(width.div_ceil(2), height.div_ceil(2))`.
    pub chroma_full_res: bool,
    pub luma: Plane<'a>,
    pub chroma: Chroma<'a>,
}

#[derive(Clone, Copy)]
pub(crate) struct Plane<'a> {
    /// `stride * (rows - 1) + row_bytes` bytes.
    pub bytes: &'a [u8],
    pub stride: usize,
}

impl Plane<'_> {
    pub fn row(&self, y: usize, len: usize) -> &[u8] {
        &self.bytes[y * self.stride..y * self.stride + len]
    }
}

pub(crate) enum Chroma<'a> {
    /// U and V as separate half-size planes (FFmpeg's H.264 / HEVC decoders, dav1d).
    Planar(Plane<'a>, Plane<'a>),
    /// Interleaved U, V (NV12).
    Interleaved(Plane<'a>),
}

impl SwPicture<'_> {
    /// Chroma plane dimensions: full `(width, height)` for 4:4:4, half-size rounded up for 4:2:0.
    pub fn chroma_size(&self) -> (u32, u32) {
        if self.chroma_full_res {
            (self.width, self.height)
        } else {
            (self.width.div_ceil(2), self.height.div_ceil(2))
        }
    }

    /// Bytes per sample in the planes.
    pub fn sample_bytes(&self) -> usize {
        if self.color.depth > 8 { 2 } else { 1 }
    }

    /// How far a deep sample is shifted left to have its code in the high bits of 16.
    pub fn widen_shift(&self) -> u32 {
        if self.high_bits { 0 } else { 16 - self.color.depth as u32 }
    }

    /// How far a deep sample is shifted right to leave its 8 most significant bits.
    pub fn narrow_shift(&self) -> u32 {
        if self.high_bits { 8 } else { self.color.depth as u32 - 8 }
    }
}

/// 16-bit samples (native order) shifted left by `shift`, into `out` (as many samples).
pub(crate) fn widen_row(out: &mut [u8], row: &[u8], shift: u32) {
    for (out, sample) in out.as_chunks_mut::<2>().0.iter_mut().zip(row.as_chunks::<2>().0) {
        *out = (u16::from_ne_bytes(*sample) << shift).to_ne_bytes();
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn interleave_uv_row_avx2(dst: &mut [u8], u: &[u8], v: &[u8], n: usize) -> usize {
    use std::arch::x86_64::{
        __m256i, _mm256_loadu_si256, _mm256_permute2x128_si256, _mm256_storeu_si256,
        _mm256_unpackhi_epi8, _mm256_unpacklo_epi8,
    };
    let simd_end = n & !31;
    let u_ptr = u.as_ptr();
    let v_ptr = v.as_ptr();
    let d_ptr = dst.as_mut_ptr();
    let mut offset = 0usize;
    while offset < simd_end {
        unsafe {
            let vu = _mm256_loadu_si256(u_ptr.add(offset).cast::<__m256i>());
            let vv = _mm256_loadu_si256(v_ptr.add(offset).cast::<__m256i>());
            let lo_lanes = _mm256_unpacklo_epi8(vu, vv);
            let hi_lanes = _mm256_unpackhi_epi8(vu, vv);
            let out0 = _mm256_permute2x128_si256::<0x20>(lo_lanes, hi_lanes);
            let out1 = _mm256_permute2x128_si256::<0x31>(lo_lanes, hi_lanes);
            let out = d_ptr.add(offset * 2);
            _mm256_storeu_si256(out.cast::<__m256i>(), out0);
            _mm256_storeu_si256(out.add(32).cast::<__m256i>(), out1);
        }
        offset += 32;
    }
    offset
}

/// Interleaves planar 8-bit `u` and `v` chroma rows (`len = n`) into `dst` (`len = 2 * n`)
/// as `[u0, v0, u1, v1, ...]`. Uses 32-byte AVX2 (64-byte write-combining stores) when
/// available on x86_64, falling back to 16-byte SSE2 / aarch64 NEON and an 8-byte `u64` +
/// scalar tail.
pub(crate) fn interleave_uv_row(dst: &mut [u8], u: &[u8], v: &[u8]) {
    let n = u.len().min(v.len()).min(dst.len() / 2);
    let mut offset = 0usize;

    #[cfg(target_arch = "x86_64")]
    {
        if n >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // Safety: `avx2` is detected at runtime and `n <= u.len(), v.len(), dst.len() / 2`.
            offset = unsafe { interleave_uv_row_avx2(dst, u, v, n) };
        }
        use std::arch::x86_64::{
            __m128i, _mm_loadu_si128, _mm_storeu_si128, _mm_unpackhi_epi8, _mm_unpacklo_epi8,
        };
        let simd_end = n & !15;
        // Safety: SSE2 is mandatory on x86_64, and `offset + 16 <= n` guarantees
        // `u[offset..offset+16]`, `v[offset..offset+16]`, and `dst[offset*2..offset*2+32]`
        // are all in-bounds.
        unsafe {
            let u_ptr = u.as_ptr();
            let v_ptr = v.as_ptr();
            let d_ptr = dst.as_mut_ptr();
            while offset < simd_end {
                let vu = _mm_loadu_si128(u_ptr.add(offset).cast::<__m128i>());
                let vv = _mm_loadu_si128(v_ptr.add(offset).cast::<__m128i>());
                let lo = _mm_unpacklo_epi8(vu, vv);
                let hi = _mm_unpackhi_epi8(vu, vv);
                let out = d_ptr.add(offset * 2);
                _mm_storeu_si128(out.cast::<__m128i>(), lo);
                _mm_storeu_si128(out.add(16).cast::<__m128i>(), hi);
                offset += 16;
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{vld1q_u8, vst1q_u8, vzip1q_u8, vzip2q_u8};
        let simd_end = n & !15;
        unsafe {
            let u_ptr = u.as_ptr();
            let v_ptr = v.as_ptr();
            let d_ptr = dst.as_mut_ptr();
            while offset < simd_end {
                let vu = vld1q_u8(u_ptr.add(offset));
                let vv = vld1q_u8(v_ptr.add(offset));
                let lo = vzip1q_u8(vu, vv);
                let hi = vzip2q_u8(vu, vv);
                let out = d_ptr.add(offset * 2);
                vst1q_u8(out, lo);
                vst1q_u8(out.add(16), hi);
                offset += 16;
            }
        }
    }

    while offset + 4 <= n {
        let packed = [
            u[offset],
            v[offset],
            u[offset + 1],
            v[offset + 1],
            u[offset + 2],
            v[offset + 2],
            u[offset + 3],
            v[offset + 3],
        ];
        let word = u64::from_ne_bytes(packed);
        dst[offset * 2..offset * 2 + 8].copy_from_slice(&word.to_ne_bytes());
        offset += 4;
    }
    while offset < n {
        dst[offset * 2] = u[offset];
        dst[offset * 2 + 1] = v[offset];
        offset += 1;
    }
}

/// 16-bit samples (native order) shifted right by `shift`, as bytes.
pub(crate) fn narrow_row(out: &mut [u8], row: &[u8], shift: u32) {
    for (out, sample) in out.iter_mut().zip(row.as_chunks::<2>().0) {
        *out = (u16::from_ne_bytes(*sample) >> shift) as u8;
    }
}

/// A 10 / 12-bit picture's 8 most significant bits, for an uploader whose textures are 8-bit
/// (a device without 16-bit normalised formats, the OpenGL fallback, Direct3D's software
/// slots): luma rows packed, chroma interleaved. The buffers are kept between pictures.
#[derive(Default)]
pub(crate) struct Narrow {
    luma: Vec<u8>,
    chroma: Vec<u8>,
}

impl Narrow {
    pub fn picture<'a>(&'a mut self, deep: &SwPicture<'_>) -> SwPicture<'a> {
        let (width, height) = (deep.width as usize, deep.height as usize);
        let (cw, ch) = deep.chroma_size();
        let (chroma_w, chroma_h) = (cw as usize, ch as usize);
        let shift = deep.narrow_shift();
        self.luma.resize(width * height, 0);
        self.chroma.resize(chroma_w * 2 * chroma_h, 0);
        for (y, out) in self.luma.chunks_exact_mut(width).enumerate() {
            narrow_row(out, deep.luma.row(y, width * 2), shift);
        }
        for (y, out) in self.chroma.chunks_exact_mut(chroma_w * 2).enumerate() {
            match &deep.chroma {
                Chroma::Interleaved(plane) => narrow_row(out, plane.row(y, chroma_w * 4), shift),
                Chroma::Planar(u, v) => {
                    let (u, v) = (
                        u.row(y, chroma_w * 2).as_chunks::<2>().0,
                        v.row(y, chroma_w * 2).as_chunks::<2>().0,
                    );
                    for ((pair, u), v) in out.as_chunks_mut::<2>().0.iter_mut().zip(u).zip(v) {
                        pair[0] = (u16::from_ne_bytes(*u) >> shift) as u8;
                        pair[1] = (u16::from_ne_bytes(*v) >> shift) as u8;
                    }
                }
            }
        }
        SwPicture {
            width: deep.width,
            height: deep.height,
            color: ColorInfo { depth: 8, ..deep.color },
            high_bits: false,
            chroma_full_res: deep.chroma_full_res,
            luma: Plane { bytes: &self.luma, stride: width },
            chroma: Chroma::Interleaved(Plane { bytes: &self.chroma, stride: chroma_w * 2 }),
        }
    }
}

/// A planar YUV layout with more chroma than 4:2:0: 4:2:2, 4:4:0 or 4:4:4 (H.264 High 4:2:2 /
/// High 4:4:4 Predictive, HEVC range extensions, VP9 profiles 1 and 3, AV1 High / Professional),
/// at 8, 10 or 12 bits in the low bits of little-endian samples, without alpha. Only files have
/// them, and only the software decoder takes them: it brings the chroma to 4:2:0 for the slots
/// ([`ChromaDown`]; quirk #60).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WideChroma {
    /// log2 of the chroma's horizontal and vertical subsampling (0 or 1; never both 1).
    pub shift_w: u8,
    pub shift_h: u8,
    /// Bits per sample: 8, 10 or 12.
    pub depth: u8,
    /// A `yuvj` format: full range whatever the frame says.
    pub jpeg: bool,
}

pub(crate) fn wide_chroma(format: c_int) -> Option<WideChroma> {
    if format < 0 || format >= ff::AVPixelFormat::AV_PIX_FMT_NB as c_int {
        return None;
    }
    // Safety: a value inside the enum's range; the descriptor is FFmpeg's static table entry.
    let descriptor = unsafe { ff::av_pix_fmt_desc_get(std::mem::transmute::<c_int, ff::AVPixelFormat>(format)).as_ref()? };
    let refused = ff::AV_PIX_FMT_FLAG_BE
        | ff::AV_PIX_FMT_FLAG_PAL
        | ff::AV_PIX_FMT_FLAG_BITSTREAM
        | ff::AV_PIX_FMT_FLAG_HWACCEL
        | ff::AV_PIX_FMT_FLAG_RGB
        | ff::AV_PIX_FMT_FLAG_ALPHA
        | ff::AV_PIX_FMT_FLAG_BAYER
        | ff::AV_PIX_FMT_FLAG_FLOAT
        | ff::AV_PIX_FMT_FLAG_XYZ;
    if descriptor.nb_components != 3
        || descriptor.flags & ff::AV_PIX_FMT_FLAG_PLANAR as u64 == 0
        || descriptor.flags & refused as u64 != 0
    {
        return None;
    }
    let (shift_w, shift_h) = (descriptor.log2_chroma_w, descriptor.log2_chroma_h);
    if shift_w > 1 || shift_h > 1 || (shift_w, shift_h) == (1, 1) {
        return None;
    }
    let depth = descriptor.comp[0].depth;
    let sample = if depth > 8 { 2 } else { 1 };
    // Three planes of one sample each, the code in the low bits, every component as deep.
    let separate = descriptor.comp[..3]
        .iter()
        .enumerate()
        .all(|(index, comp)| comp.plane == index as c_int && comp.step == sample && comp.offset == 0 && comp.shift == 0 && comp.depth == depth);
    if !separate || !matches!(depth, 8 | 10 | 12) {
        return None;
    }
    let jpeg = [ff::AVPixelFormat::AV_PIX_FMT_YUVJ422P, ff::AVPixelFormat::AV_PIX_FMT_YUVJ444P, ff::AVPixelFormat::AV_PIX_FMT_YUVJ440P]
        .iter()
        .any(|&jpeg| format == jpeg as c_int);
    Some(WideChroma { shift_w, shift_h, depth: depth as u8, jpeg })
}

/// The bits per sample of a 4:2:2 / 4:4:0 / 4:4:4 layout the software decoder plays (`None`:
/// not one of those). For the demuxer, to accept such a file (`AVCodecParameters::format`).
pub fn wide_chroma_depth(format: c_int) -> Option<u8> {
    wide_chroma(format).map(|wide| wide.depth)
}

// swscale's flags (stable values; an enum since FFmpeg 8, macros before).
const SWS_BICUBIC: c_int = 0x4;
const SWS_ACCURATE_RND: c_int = 0x40000;

/// Brings a [`WideChroma`] picture's chroma to 4:2:0: each chroma plane scaled by swscale as a
/// grey image of its own (bicubic, exact rounding) into a buffer kept between pictures, at the
/// source's depth. Luma is never touched: the uploader reads it from the decoder's frame as it
/// does a 4:2:0 picture's. Siting: halving the width puts the chroma between two luma columns
/// (centred), keeping it leaves 4:2:2's co-sited columns (left); halving the height always puts
/// it between two rows, as both 4:2:0 conventions have it.
pub(crate) struct ChromaDown {
    sws: *mut ff::SwsContext,
    made_for: Option<ScalerKey>,
    stride: usize,
    planes: [Vec<u8>; 2],
}

/// What a [`ChromaDown`]'s scaler was made for: the source format and the chroma's size in and out.
type ScalerKey = (c_int, (usize, usize), (usize, usize));

// Safety: the scaler is used and freed by whichever thread owns the decoder, one at a time.
unsafe impl Send for ChromaDown {}

impl Default for ChromaDown {
    fn default() -> Self {
        Self { sws: std::ptr::null_mut(), made_for: None, stride: 0, planes: [Vec::new(), Vec::new()] }
    }
}

impl Drop for ChromaDown {
    fn drop(&mut self) {
        // Safety: null or made by `sws_getContext` here.
        unsafe { ff::sws_freeContext(self.sws) };
    }
}

impl ChromaDown {
    /// The frame's U and V at 4:2:0 (`(width + 1) / 2 × (height + 1) / 2` samples).
    fn convert(&mut self, info: &FrameInfo, wide: WideChroma) -> DecodeResult<(Plane<'_>, Plane<'_>)> {
        let (width, height) = (info.width as usize, info.height as usize);
        let input = (width.div_ceil(1 << wide.shift_w), height.div_ceil(1 << wide.shift_h));
        let output = (width.div_ceil(2), height.div_ceil(2));
        let sample = if wide.depth > 8 { 2 } else { 1 };
        let key = (info.format, input, output);
        if self.made_for != Some(key) {
            let grey = match wide.depth {
                8 => ff::AVPixelFormat::AV_PIX_FMT_GRAY8,
                10 => ff::AVPixelFormat::AV_PIX_FMT_GRAY10LE,
                _ => ff::AVPixelFormat::AV_PIX_FMT_GRAY12LE,
            };
            // Safety: the old scaler is ours; the sizes are positive (checked by the caller).
            unsafe {
                ff::sws_freeContext(self.sws);
                self.made_for = None;
                self.sws = ff::sws_getContext(
                    input.0 as c_int,
                    input.1 as c_int,
                    grey,
                    output.0 as c_int,
                    output.1 as c_int,
                    grey,
                    SWS_BICUBIC | SWS_ACCURATE_RND,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                );
            }
            if self.sws.is_null() {
                return Err(DecodeError::decoder(format!(
                    "swscale cannot bring {}x{} chroma to {}x{}",
                    input.0, input.1, output.0, output.1
                )));
            }
            // Rows rounded up for swscale's vector writes, and room past the last one.
            self.stride = (output.0 * sample).next_multiple_of(64);
            for plane in &mut self.planes {
                plane.clear();
                plane.resize(self.stride * output.1 + 64, 0);
            }
            self.made_for = Some(key);
        }
        for (index, plane) in self.planes.iter_mut().enumerate() {
            let source = [info.data[index + 1] as *const u8, std::ptr::null(), std::ptr::null(), std::ptr::null()];
            let source_stride = [info.linesize[index + 1], 0, 0, 0];
            let target = [plane.as_mut_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()];
            let target_stride = [self.stride as c_int, 0, 0, 0];
            // Safety: a decoded frame's plane holds `linesize × rows` bytes; the buffer holds
            // `stride × rows` and the padding.
            let rows = unsafe {
                ff::sws_scale(self.sws, source.as_ptr(), source_stride.as_ptr(), 0, input.1 as c_int, target.as_ptr(), target_stride.as_ptr())
            };
            if rows <= 0 {
                return Err(DecodeError::decoder(format!("swscale failed on the chroma ({})", av_error(rows))));
            }
        }
        let bytes = self.stride * (output.1 - 1) + output.0 * sample;
        Ok((
            Plane { bytes: &self.planes[0][..bytes], stride: self.stride },
            Plane { bytes: &self.planes[1][..bytes], stride: self.stride },
        ))
    }
}

/// Gets software pictures to where the renderer samples them.
pub(crate) trait Uploader: Send {
    /// Uploads the picture and makes it the stream's newest. False: no slot was free.
    fn upload(&mut self, picture: &SwPicture<'_>, cx: &FrameCx<'_>) -> DecodeResult<bool>;
}

/// How many slice / tile threads a software decoder gets: enough for 1080p60 of any codec and
/// 1440p120 H.264 (docs/video-design.md §11), few enough that a fallback stream does not take
/// the machine.
pub(crate) fn software_threads() -> usize {
    std::thread::available_parallelism()
        .map(|cores| cores.get() / 2)
        .unwrap_or(2)
        .clamp(1, 4)
}

pub(crate) struct SoftwareDecoder {
    decoder: FfDecoder,
    uploader: Box<dyn Uploader>,
    /// Made at a file's first 4:2:2 / 4:4:4 picture.
    chroma: Option<ChromaDown>,
}

impl SoftwareDecoder {
    pub fn open(
        codec: Codec,
        description: Option<&[u8]>,
        uploader: Box<dyn Uploader>,
        reorder: bool,
    ) -> DecodeResult<Self> {
        Ok(Self {
            decoder: FfDecoder::open(codec, description, None, software_threads(), reorder)?,
            uploader,
            chroma: None,
        })
    }

    fn hand_over(&mut self, cx: &FrameCx<'_>) -> DecodeResult<bool> {
        let info = self.decoder.frame_info();
        if let Some(wide) = wide_chroma(info.format) {
            return self.hand_over_wide(&info, wide, cx);
        }
        let is = |format: ff::AVPixelFormat| info.format == format as c_int;
        // 8-bit, and the 10 / 12-bit layouts the software decoders give (files only: the
        // streamer sends 8-bit).
        let planar_deep = is(ff::AVPixelFormat::AV_PIX_FMT_YUV420P10LE) || is(ff::AVPixelFormat::AV_PIX_FMT_YUV420P12LE);
        let planar = is(ff::AVPixelFormat::AV_PIX_FMT_YUV420P) || is(ff::AVPixelFormat::AV_PIX_FMT_YUVJ420P) || planar_deep;
        let interleaved_deep = is(ff::AVPixelFormat::AV_PIX_FMT_P010LE);
        let interleaved = is(ff::AVPixelFormat::AV_PIX_FMT_NV12) || interleaved_deep;
        if !planar && !interleaved {
            return Err(DecodeError::decoder(format!(
                "unsupported picture format {} (only 4:2:0, 8 to 12 bits)",
                info.format
            )));
        }
        let deep = planar_deep || interleaved_deep;
        let sample = if deep { 2 } else { 1 };
        let (width, height) = (info.width as usize, info.height as usize);
        let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
        let luma_row = width * sample;
        let chroma_row = if interleaved {
            chroma_width * 2 * sample
        } else {
            chroma_width * sample
        };
        let planes_needed = if interleaved { 2 } else { 3 };
        let bad_planes = width == 0
            || height == 0
            || info.data.iter().take(planes_needed).any(|p| p.is_null())
            || info.linesize[0] <= 0
            || (info.linesize[0] as usize) < luma_row
            || info.linesize[1] <= 0
            || (info.linesize[1] as usize) < chroma_row
            || (!interleaved && (info.linesize[2] <= 0 || (info.linesize[2] as usize) < chroma_row));
        if bad_planes {
            return Err(DecodeError::decoder(
                "the decoder returned an empty picture",
            ));
        }
        // Safety: FFmpeg guarantees `linesize * rows` readable bytes per plane of a decoded
        // frame; the slices end at the last row's last pixel.
        let plane = |index: usize, rows: usize, row_bytes: usize| unsafe {
            let stride = info.linesize[index] as usize;
            Plane {
                bytes: std::slice::from_raw_parts(
                    info.data[index],
                    stride * (rows - 1) + row_bytes,
                ),
                stride,
            }
        };
        let mut color = info.color;
        color.full_range |= info.format == ff::AVPixelFormat::AV_PIX_FMT_YUVJ420P as c_int;
        if !deep {
            color.depth = 8;
        }
        let picture = SwPicture {
            width: info.width,
            height: info.height,
            color,
            high_bits: interleaved_deep,
            chroma_full_res: false,
            luma: plane(0, height, width * sample),
            chroma: if interleaved {
                Chroma::Interleaved(plane(1, chroma_height, chroma_width * 2 * sample))
            } else {
                Chroma::Planar(
                    plane(1, chroma_height, chroma_width * sample),
                    plane(2, chroma_height, chroma_width * sample),
                )
            },
        };
        cx.counters.set_size(info.width, info.height);
        cx.counters.set_chroma_444(false);
        self.uploader.upload(&picture, cx)
    }

    /// A 4:2:2 / 4:4:0 / 4:4:4 picture:
    /// - True 4:4:4 (`shift_w == 0 && shift_h == 0`): handed over at full `(width, height)`
    ///   chroma resolution with `chroma_centered = true` (`chroma_offset = [0, 0]`) so crisp
    ///   colored text, code, and art never get subsampled.
    /// - 4:2:2 / 4:4:0 (video files): chroma brought to 4:2:0 ([`ChromaDown`]), then uploaded as
    ///   any 4:2:0 picture of its depth.
    fn hand_over_wide(&mut self, info: &FrameInfo, wide: WideChroma, cx: &FrameCx<'_>) -> DecodeResult<bool> {
        let (width, height) = (info.width as usize, info.height as usize);
        let sample = if wide.depth > 8 { 2 } else { 1 };
        let is_444 = wide.shift_w == 0 && wide.shift_h == 0;
        let cw = width.div_ceil(1usize << wide.shift_w);
        if width == 0
            || height == 0
            || info.data.iter().take(3).any(|p| p.is_null())
            || info.linesize[0] <= 0
            || (info.linesize[0] as usize) < width * sample
            || info.linesize[1] <= 0
            || (info.linesize[1] as usize) < cw * sample
            || info.linesize[2] <= 0
            || (info.linesize[2] as usize) < cw * sample
        {
            return Err(DecodeError::decoder("the decoder returned an empty picture"));
        }
        let mut color = info.color;
        color.full_range |= wide.jpeg;
        color.depth = wide.depth;
        if is_444 {
            color.chroma_centered = true;
            let plane = |index: usize| unsafe {
                let stride = info.linesize[index] as usize;
                Plane {
                    bytes: std::slice::from_raw_parts(
                        info.data[index],
                        stride * (height - 1) + width * sample,
                    ),
                    stride,
                }
            };
            let picture = SwPicture {
                width: info.width,
                height: info.height,
                color,
                high_bits: false,
                chroma_full_res: true,
                luma: plane(0),
                chroma: Chroma::Planar(plane(1), plane(2)),
            };
            cx.counters.set_size(info.width, info.height);
            cx.counters.set_chroma_444(true);
            return self.uploader.upload(&picture, cx);
        }
        let Self { uploader, chroma, .. } = self;
        let (u, v) = chroma.get_or_insert_with(ChromaDown::default).convert(info, wide)?;
        color.chroma_centered = wide.shift_w == 0;
        let stride = info.linesize[0] as usize;
        let picture = SwPicture {
            width: info.width,
            height: info.height,
            color,
            high_bits: false,
            chroma_full_res: false,
            // Safety: as `hand_over`'s planes.
            luma: Plane {
                bytes: unsafe { std::slice::from_raw_parts(info.data[0], stride * (height - 1) + width * sample) },
                stride,
            },
            chroma: Chroma::Planar(u, v),
        };
        cx.counters.set_size(info.width, info.height);
        cx.counters.set_chroma_444(false);
        uploader.upload(&picture, cx)
    }
}

impl PictureDecoder for SoftwareDecoder {
    fn backend(&self) -> DecodeBackend {
        DecodeBackend::Software
    }

    fn decode(
        &mut self,
        packet: Packet,
        keyframe: bool,
        pts: i64,
        cx: &FrameCx<'_>,
    ) -> DecodeResult<u32> {
        self.decoder.send(packet, keyframe, pts)?;
        let mut published = 0;
        while self.decoder.receive()? {
            cx.counters.frame_decoded(cx.serial);
            if !cx.admit(self.decoder.frame_pts()) {
                self.decoder.unref_frame();
                continue;
            }
            let handed = self.hand_over(cx);
            self.decoder.unref_frame();
            if handed? {
                published += 1;
            }
        }
        Ok(published)
    }

    fn flush(&mut self) -> bool {
        self.decoder.flush();
        true
    }
}

/// The frame number a test stream's picture carries: 16 cells across the top rows, most
/// significant bit first, white = 1 (`tools/streamgen`). `row` is a luma row inside the band.
pub fn barcode(row: &[u8]) -> u32 {
    let width = row.len();
    (0..16).fold(0, |number, cell| {
        let x = (cell * 2 + 1) * width / 32;
        number << 1 | (row[x] > 128) as u32
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_barcode() {
        let width = 1920;
        let number = 0b1010_0000_1111_0101u32;
        let row: Vec<u8> = (0..width)
            .map(|x| {
                if (number >> (15 - x * 16 / width)) & 1 == 1 {
                    235
                } else {
                    16
                }
            })
            .collect();
        assert_eq!(barcode(&row), number);
    }

    #[test]
    fn every_codec_has_a_software_decoder() {
        for codec in Codec::ALL {
            assert!(has_software_decoder(codec), "{codec:?}");
        }
    }

    #[test]
    fn wide_chroma_layouts() {
        use ff::AVPixelFormat::*;
        let wide = |format: ff::AVPixelFormat| wide_chroma(format as c_int).map(|w| (w.shift_w, w.shift_h, w.depth, w.jpeg));
        assert_eq!(wide(AV_PIX_FMT_YUV422P), Some((1, 0, 8, false)));
        assert_eq!(wide(AV_PIX_FMT_YUVJ422P), Some((1, 0, 8, true)));
        assert_eq!(wide(AV_PIX_FMT_YUV444P), Some((0, 0, 8, false)));
        assert_eq!(wide(AV_PIX_FMT_YUV440P), Some((0, 1, 8, false)));
        assert_eq!(wide(AV_PIX_FMT_YUV422P10LE), Some((1, 0, 10, false)));
        assert_eq!(wide(AV_PIX_FMT_YUV444P12LE), Some((0, 0, 12, false)));
        // 4:2:0 is the slots' own; RGB, alpha, big-endian, 16-bit, 4:1:1, interleaved and
        // hardware frames are not converted.
        for format in [
            AV_PIX_FMT_YUV420P,
            AV_PIX_FMT_YUV420P10LE,
            AV_PIX_FMT_NV12,
            AV_PIX_FMT_GBRP,
            AV_PIX_FMT_YUVA444P,
            AV_PIX_FMT_YUV444P10BE,
            AV_PIX_FMT_YUV444P16LE,
            AV_PIX_FMT_YUV411P,
            AV_PIX_FMT_NV16,
            AV_PIX_FMT_CUDA,
        ] {
            assert_eq!(wide(format), None, "{format:?}");
        }
        assert_eq!(wide_chroma(-1), None);
    }

    /// A frame of `format` whose planes are `planes` (each `stride` bytes a row).
    fn frame(format: ff::AVPixelFormat, (width, height): (u32, u32), planes: &mut [Vec<u8>; 3], strides: [usize; 3]) -> FrameInfo {
        FrameInfo {
            width,
            height,
            coded_width: width,
            coded_height: height,
            format: format as c_int,
            sw_format: format as c_int,
            color: ColorInfo { matrix: Matrix::Bt709, full_range: false, chroma_centered: false, depth: 8, transfer: Transfer::Sdr },
            data: [
                planes[0].as_mut_ptr(),
                planes[1].as_mut_ptr(),
                planes[2].as_mut_ptr(),
                std::ptr::null_mut(),
            ],
            linesize: strides.map(|stride| stride as c_int),
        }
    }

    #[test]
    fn chroma_down_halves_what_has_more_than_four_two_zero() {
        let (width, height) = (64usize, 32usize);
        // 4:4:4: U is 60 on the left half and 200 on the right, V a flat 90.
        let mut planes = [
            vec![0u8; width * height],
            (0..width * height).map(|i| if i % width < width / 2 { 60 } else { 200 }).collect(),
            vec![90u8; width * height],
        ];
        let info = frame(ff::AVPixelFormat::AV_PIX_FMT_YUV444P, (width as u32, height as u32), &mut planes, [width; 3]);
        let wide = wide_chroma(info.format).unwrap();
        let mut down = ChromaDown::default();
        let (u, v) = down.convert(&info, wide).unwrap();
        let (half_w, half_h) = (width / 2, height / 2);
        for y in 0..half_h {
            let (u, v) = (u.row(y, half_w), v.row(y, half_w));
            assert!(v.iter().all(|&s| s == 90), "row {y}: {v:?}");
            // Flat away from the edge (bicubic rings next to it), the edge where it was.
            assert!(u[..half_w / 2 - 2].iter().all(|&s| s == 60), "row {y}: {u:?}");
            assert!(u[half_w / 2 + 2..].iter().all(|&s| s == 200), "row {y}: {u:?}");
            assert!(u[half_w / 2 - 1] < 130 && u[half_w / 2] > 130, "row {y}: {u:?}");
        }

        // 4:2:2 at 10 bits: the columns are kept, rows halved; a vertical edge in V.
        let chroma_w = width / 2;
        let sample = |v: u16| v.to_le_bytes();
        let mut planes = [
            vec![0u8; width * 2 * height],
            (0..chroma_w * height).flat_map(|i| sample(if (i % chroma_w) % 2 == 0 { 100 } else { 900 })).collect(),
            (0..chroma_w * height).flat_map(|i| sample(if i / chroma_w < height / 2 { 200 } else { 800 })).collect(),
        ];
        let info = frame(ff::AVPixelFormat::AV_PIX_FMT_YUV422P10LE, (width as u32, height as u32), &mut planes, [width * 2, chroma_w * 2, chroma_w * 2]);
        let wide = wide_chroma(info.format).unwrap();
        let (u, v) = down.convert(&info, wide).unwrap();
        let read = |plane: &Plane<'_>, y: usize| -> Vec<u16> { plane.row(y, half_w * 2).as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect() };
        for y in 0..half_h {
            // Every other column 100 / 900: unchanged across, as each row pair agrees.
            let u = read(&u, y);
            assert!(u.iter().enumerate().all(|(x, &s)| s == if x % 2 == 0 { 100 } else { 900 }), "row {y}: {u:?}");
            let v = read(&v, y);
            // (Bicubic over- and undershoots within two rows of the edge.)
            let want = if y < half_h / 2 - 2 { Some(200) } else if y > half_h / 2 + 1 { Some(800) } else { None };
            if let Some(want) = want {
                assert!(v.iter().all(|&s| s == want), "row {y}: {v:?}");
            }
        }
    }

    #[test]
    fn narrow_preserves_full_res_444_chroma() {
        let (w, h) = (8usize, 4usize);
        let y_plane: Vec<u8> = (0..w * h).flat_map(|i| ((i as u16) << 2).to_ne_bytes()).collect();
        // Alternating 1-pixel U/V stripes: would be averaged away if mistakenly halved to 4:2:0.
        let u_plane: Vec<u8> = (0..w * h)
            .flat_map(|i| (if i % 2 == 0 { 100u16 << 2 } else { 220u16 << 2 }).to_ne_bytes())
            .collect();
        let v_plane: Vec<u8> = (0..w * h)
            .flat_map(|i| (if i % 2 == 0 { 200u16 << 2 } else { 40u16 << 2 }).to_ne_bytes())
            .collect();
        let deep = SwPicture {
            width: w as u32,
            height: h as u32,
            color: ColorInfo {
                matrix: Matrix::Bt709,
                full_range: false,
                chroma_centered: true,
                depth: 10,
                transfer: Transfer::Sdr,
            },
            high_bits: false,
            chroma_full_res: true,
            luma: Plane { bytes: &y_plane, stride: w * 2 },
            chroma: Chroma::Planar(
                Plane { bytes: &u_plane, stride: w * 2 },
                Plane { bytes: &v_plane, stride: w * 2 },
            ),
        };
        assert_eq!(deep.chroma_size(), (w as u32, h as u32));
        let mut narrow = Narrow::default();
        let out = narrow.picture(&deep);
        assert!(out.chroma_full_res);
        assert_eq!(out.chroma_size(), (w as u32, h as u32));
        let Chroma::Interleaved(uv) = out.chroma else { panic!("expected interleaved chroma") };
        assert_eq!(uv.stride, w * 2);
        // Every pixel kept its alternating (U, V) pair without 2x2 subsampling.
        let row0 = uv.row(0, w * 2);
        assert_eq!(&row0[0..4], &[100, 200, 220, 40]);
    }

    #[test]
    fn interleave_uv_row_matches_scalar_across_avx2_sse2_and_odd_lengths() {
        for len in [0usize, 1, 2, 3, 4, 7, 15, 16, 17, 31, 32, 33, 47, 48, 49, 63, 64, 65, 97, 129] {
            let u: Vec<u8> = (0..len).map(|i| (i.wrapping_mul(37) & 0xFF) as u8).collect();
            let v: Vec<u8> = (0..len).map(|i| (i.wrapping_mul(91).wrapping_add(13) & 0xFF) as u8).collect();
            let mut dst = vec![0xAAu8; len * 2];
            interleave_uv_row(&mut dst, &u, &v);
            let mut expected = Vec::with_capacity(len * 2);
            for i in 0..len {
                expected.push(u[i]);
                expected.push(v[i]);
            }
            assert_eq!(dst, expected, "mismatch at len={len}");
        }
    }
}
