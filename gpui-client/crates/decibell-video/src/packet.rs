//! One encoded frame's bytes on their way to FFmpeg, owned, never copied.
//!
//! The receive path hands the hub a buffer it owns; [`Packet`] carries that buffer (whatever
//! type it is) into an `AVPacket` as a refcounted `AVBufferRef` whose free callback drops the
//! buffer. If the buffer came from a pool, its `Drop` is what returns it there, so the producer
//! gets its allocation back when FFmpeg lets go of the packet.
//!
//! FFmpeg reads up to [`PADDING`] bytes past the end of a packet (its bitstream readers load
//! whole words), and requires them to be zero. A buffer says how much zeroed memory follows its
//! bytes ([`PacketBytes::zero_padding`]); one that cannot promise [`PADDING`] is copied (one
//! `memcpy` of the encoded frame) into a recycled buffer that can, and handed back at once. That
//! is counted ([`copies`]): it is what a producer's buffer type should make unnecessary.
//!
//! No allocation per packet on our side: the owner sits inline in a small fixed-size carrier,
//! and carriers are recycled.

use std::mem::{MaybeUninit, align_of, size_of};
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

/// `AV_INPUT_BUFFER_PADDING_SIZE`.
pub const PADDING: usize = 64;

/// An owned byte buffer a [`Packet`] can carry. Implemented here for `Vec<u8>`-backed buffers;
/// the app implements it for the core's pooled frame buffer (one line, see the crate docs).
///
/// # Safety
/// `bytes()` must return the same slice (same address) for as long as the value lives, also
/// after the value itself has been moved, and `zero_padding()` bytes directly after it must be
/// readable and zero.
pub unsafe trait PacketBytes: Send + 'static {
    fn bytes(&self) -> &[u8];
    /// How many readable, zeroed bytes follow `bytes()`.
    fn zero_padding(&self) -> usize {
        0
    }
}

/// A `Vec<u8>` with [`PADDING`] zeroed bytes of spare capacity after its contents.
pub struct PaddedVec(Vec<u8>);

impl PaddedVec {
    /// Takes the vector as it is when it has the spare capacity (the usual case for a buffer
    /// that was reserved with it, or reused); otherwise grows it, which may move the bytes
    /// (counted in [`regrows`]).
    pub fn new(mut bytes: Vec<u8>) -> Self {
        if bytes.capacity() - bytes.len() < PADDING {
            REGROWS.fetch_add(1, Ordering::Relaxed);
            bytes.reserve_exact(PADDING);
        }
        // Safety: the spare capacity is at least PADDING bytes.
        unsafe { std::ptr::write_bytes(bytes.as_mut_ptr().add(bytes.len()), 0, PADDING) };
        Self(bytes)
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.0
    }
}

// Safety: a Vec's heap block does not move with the Vec, and `new` zeroed PADDING bytes after it.
unsafe impl PacketBytes for PaddedVec {
    fn bytes(&self) -> &[u8] {
        &self.0
    }
    fn zero_padding(&self) -> usize {
        PADDING
    }
}

/// Padded copies of frames whose own buffer had no padding, between uses.
static SPARES: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
const MAX_SPARES: usize = 16;

/// A padded copy that goes back to [`SPARES`] when FFmpeg is done with it.
struct Spare(PaddedVec);

// Safety: as `PaddedVec`.
unsafe impl PacketBytes for Spare {
    fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }
    fn zero_padding(&self) -> usize {
        PADDING
    }
}

impl Drop for Spare {
    fn drop(&mut self) {
        let bytes = std::mem::take(&mut self.0.0);
        let mut spares = SPARES.lock();
        if spares.len() < MAX_SPARES {
            spares.push(bytes);
        }
    }
}

const INLINE_WORDS: usize = 6;

/// Where a packet's owner lives while FFmpeg holds the packet. Boxed once, then recycled.
struct Carrier {
    owner: MaybeUninit<[usize; INLINE_WORDS]>,
    /// Drops the owner in `owner`. `None`: the carrier is empty.
    drop_owner: Option<unsafe fn(*mut u8)>,
    data: *const u8,
    len: usize,
}

// Safety: the owner is `Send` (`PacketBytes: Send`), and `data` points into it.
unsafe impl Send for Carrier {}

// Boxed: a carrier's address is the `opaque` FFmpeg hands back, so it must not move.
#[allow(clippy::vec_box)]
static CARRIERS: Mutex<Vec<Box<Carrier>>> = Mutex::new(Vec::new());
/// More than one stream's queue holds while a slow decoder start is caught up with
/// (`queue::CATCH_UP`), so that such a burst does not free carriers it allocates again later.
const MAX_IDLE_CARRIERS: usize = 96;
static COPIES: AtomicU64 = AtomicU64::new(0);
static REGROWS: AtomicU64 = AtomicU64::new(0);

/// Packets that had to be copied because their buffer had no zeroed padding.
pub fn copies() -> u64 {
    COPIES.load(Ordering::Relaxed)
}

/// Packet carriers waiting to be reused (tests: a producer that wants to know that the next
/// packets allocate none).
#[doc(hidden)]
pub fn idle_carriers() -> usize {
    CARRIERS.lock().len()
}

/// `Vec<u8>` packets whose vector had to grow for the padding (a possible move of the bytes).
/// 0 when the producer reserves [`PADDING`] spare bytes.
pub fn regrows() -> u64 {
    REGROWS.load(Ordering::Relaxed)
}

/// One encoded frame's bytes, owned, with FFmpeg's padding in place.
pub struct Packet {
    /// `Some` until the packet is dropped or handed to C.
    carrier: Option<Box<Carrier>>,
}

impl Packet {
    /// Carries `owner` without copying its bytes. An owner without [`PADDING`] zeroed bytes
    /// after its contents is copied into a buffer that has them (counted in [`copies`]).
    pub fn new<T: PacketBytes>(owner: T) -> Packet {
        if owner.zero_padding() < PADDING {
            // One memcpy of the encoded frame into a buffer of ours that has the padding. The
            // buffers are recycled, so this path still allocates nothing once warm; the owner
            // goes back to where it came from at once.
            COPIES.fetch_add(1, Ordering::Relaxed);
            let bytes = owner.bytes();
            let mut padded = SPARES.lock().pop().unwrap_or_default();
            padded.clear();
            padded.reserve(bytes.len() + PADDING);
            padded.extend_from_slice(bytes);
            drop(owner);
            return Packet::new(Spare(PaddedVec::new(padded)));
        }
        let recycled = CARRIERS.lock().pop();
        let mut carrier = recycled.unwrap_or_else(|| {
            Box::new(Carrier {
                owner: MaybeUninit::uninit(),
                drop_owner: None,
                data: std::ptr::null(),
                len: 0,
            })
        });
        if size_of::<T>() <= size_of::<[usize; INLINE_WORDS]>()
            && align_of::<T>() <= align_of::<usize>()
        {
            unsafe fn drop_inline<T>(owner: *mut u8) {
                // Safety: `owner` holds a `T` written below.
                unsafe { std::ptr::drop_in_place(owner.cast::<T>()) }
            }
            let slot = carrier.owner.as_mut_ptr().cast::<T>();
            // Safety: the slot is large and aligned enough, and empty.
            let bytes = unsafe {
                slot.write(owner);
                (*slot).bytes()
            };
            carrier.data = bytes.as_ptr();
            carrier.len = bytes.len();
            carrier.drop_owner = Some(drop_inline::<T>);
        } else {
            // An owner too large to sit inline (none of ours is): one box per packet.
            unsafe fn drop_boxed<T>(owner: *mut u8) {
                // Safety: `owner` holds a `Box<T>` written below.
                unsafe { std::ptr::drop_in_place(owner.cast::<Box<T>>()) }
            }
            let boxed = Box::new(owner);
            let bytes = boxed.bytes();
            carrier.data = bytes.as_ptr();
            carrier.len = bytes.len();
            // Safety: a Box is one word.
            unsafe { carrier.owner.as_mut_ptr().cast::<Box<T>>().write(boxed) };
            carrier.drop_owner = Some(drop_boxed::<T>);
        }
        Packet {
            carrier: Some(carrier),
        }
    }

    fn carrier(&self) -> &Carrier {
        self.carrier
            .as_ref()
            .expect("a live packet has its carrier")
    }

    pub fn len(&self) -> usize {
        self.carrier().len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn bytes(&self) -> &[u8] {
        let carrier = self.carrier();
        // Safety: `data` / `len` are the owner's slice, alive while the carrier holds it.
        unsafe { std::slice::from_raw_parts(carrier.data, carrier.len) }
    }

    /// Gives the packet to C: data, length and the `opaque` for [`Packet::free_raw`] (the body
    /// of an `av_buffer_create` free callback).
    pub(crate) fn into_raw(mut self) -> (*mut u8, usize, *mut std::ffi::c_void) {
        let carrier = self.carrier.take().expect("a live packet has its carrier");
        (
            carrier.data as *mut u8,
            carrier.len,
            Box::into_raw(carrier).cast(),
        )
    }

    /// # Safety
    /// `opaque` came from [`Packet::into_raw`] and is not used again.
    pub(crate) unsafe fn free_raw(opaque: *mut std::ffi::c_void) {
        // Safety: see above.
        let carrier = unsafe { Box::from_raw(opaque.cast::<Carrier>()) };
        drop(Packet {
            carrier: Some(carrier),
        });
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        let Some(mut carrier) = self.carrier.take() else {
            return;
        };
        if let Some(drop_owner) = carrier.drop_owner.take() {
            // Safety: the carrier holds the owner `drop_owner` was made for.
            unsafe { drop_owner(carrier.owner.as_mut_ptr().cast()) };
        }
        carrier.data = std::ptr::null();
        carrier.len = 0;
        let mut idle = CARRIERS.lock();
        if idle.len() < MAX_IDLE_CARRIERS {
            idle.push(carrier);
        }
    }
}

/// Today's receive path hands over a `Vec<u8>`: it is taken as it is (its bytes do not move
/// when it has [`PADDING`] bytes of spare capacity).
impl From<Vec<u8>> for Packet {
    fn from(bytes: Vec<u8>) -> Packet {
        Packet::new(PaddedVec::new(bytes))
    }
}

/// 16-byte UUID matching `decibell_core::media::video_packet::ENCODER_TAG_UUID`.
const ENCODER_TAG_UUID: [u8; 16] = *b"DECIBELL-ENC-V1!";

/// Extract the streamer's [`crate::codec::EncodeBackend`] from Decibell's
/// in-band keyframe metadata (H.264 SEI before VCL, HEVC Suffix SEI at the
/// end, or AV1 `OBU_METADATA` ITU-T T.35 after `OBU_SEQUENCE_HEADER`).
/// Runs on keyframes only, in O(1) time with zero allocations.
pub(crate) fn extract_encoder_tag(
    codec: crate::codec::Codec,
    data: &[u8],
) -> Option<crate::codec::EncodeBackend> {
    use crate::codec::{Codec, EncodeBackend};
    match codec {
        Codec::H264 => {
            // Walk Annex B NALs up to the first VCL slice (types 1..=5).
            let mut i = 0;
            let len = data.len();
            while i + 4 <= len {
                let nal_start = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                    i + 3
                } else if i + 5 <= len
                    && data[i] == 0
                    && data[i + 1] == 0
                    && data[i + 2] == 0
                    && data[i + 3] == 1
                {
                    i + 4
                } else {
                    i += 1;
                    continue;
                };
                if nal_start >= len {
                    break;
                }
                let nal_type = data[nal_start] & 0x1F;
                if (1..=5).contains(&nal_type) {
                    break;
                }
                // SEI: nal_hdr(0x06), payloadType(0x05), payloadSize(0x11), UUID(16), tag(1), 0x80
                if nal_type == 6
                    && nal_start + 21 <= len
                    && data[nal_start + 1] == 0x05
                    && data[nal_start + 2] == 0x11
                    && data[nal_start + 3..nal_start + 19] == ENCODER_TAG_UUID
                    && data[nal_start + 20] == 0x80
                {
                    return EncodeBackend::from_wire_tag(data[nal_start + 19]);
                }
                i = nal_start + 1;
            }
            None
        }
        Codec::Hevc => {
            // Suffix SEI (nal_unit_type = 40 -> 0x50, 0x01) is appended at the
            // end of the keyframe with either a 4-byte Annex B start code or
            // a 4-byte BE HVCC length (22 = 0x16).
            if data.len() < 26 {
                return None;
            }
            let tail = &data[data.len() - 26..];
            let valid_prefix =
                tail[0..4] == [0x00, 0x00, 0x00, 0x01] || tail[0..4] == 22u32.to_be_bytes();
            if valid_prefix
                && tail[4] == 0x50
                && tail[5] == 0x01
                && tail[6] == 0x05
                && tail[7] == 0x11
                && tail[8..24] == ENCODER_TAG_UUID
                && tail[25] == 0x80
            {
                return EncodeBackend::from_wire_tag(tail[24]);
            }
            None
        }
        Codec::Av1 => {
            // Walk leading OBUs (TD, SEQ_HDR, METADATA) until the first frame OBU.
            let mut i = 0;
            while i < data.len() {
                let header = data[i];
                let obu_type = (header >> 3) & 0x0F;
                let has_ext = (header & 0x04) != 0;
                let has_size = (header & 0x02) != 0;
                i += 1 + has_ext as usize;
                if !has_size {
                    break;
                }
                let (mut size, mut shift) = (0usize, 0u32);
                loop {
                    let &b = data.get(i)?;
                    i += 1;
                    size |= ((b & 0x7F) as usize) << shift;
                    shift += 7;
                    if b & 0x80 == 0 {
                        break;
                    }
                    if shift > 28 {
                        return None;
                    }
                }
                let end = i.checked_add(size)?;
                if end > data.len() {
                    break;
                }
                // OBU_METADATA (type 5): metadata_type(4), country_code(0xB5), UUID(16), tag(1), 0x80
                if obu_type == 5
                    && size == 20
                    && data[i] == 0x04
                    && data[i + 1] == 0xB5
                    && data[i + 2..i + 18] == ENCODER_TAG_UUID
                    && data[i + 19] == 0x80
                {
                    return EncodeBackend::from_wire_tag(data[i + 18]);
                }
                if obu_type == 3 || obu_type == 6 {
                    // OBU_FRAME_HEADER or OBU_FRAME: metadata always precedes frames.
                    break;
                }
                i = end;
            }
            None
        }
        _ => None,
    }
}

/// Inspect an HEVC keyframe's `hvcC` configuration record or inline SPS NAL
/// (Annex B or 4-byte length-prefixed HVCC) to detect `(is_444, is_deep)`:
/// - `is_444`: `chroma_format_idc == 3`
/// - `is_deep`: `bit_depth_luma_minus8 > 0 || bit_depth_chroma_minus8 > 0` (> 8-bit)
/// Used before opening a decoder so 8-bit 4:4:4 routes to NVDEC 4:4:4 while 10-bit
/// streams skip straight to software without poisoning `Selector::skip_wide`.
pub(crate) fn hevc_chroma_and_depth(data: &[u8], description: Option<&[u8]>) -> (bool, bool) {
    // Fast path: ISO/IEC 14496-15 §8.3.3.1.2 HEVCDecoderConfigurationRecord.
    // Byte 16: `reserved(6) | chromaFormat(2)`; 3 = 4:4:4.
    // Byte 17: `reserved(5) | bitDepthLumaMinus8(3)`.
    // Byte 18: `reserved(5) | bitDepthChromaMinus8(3)`.
    if let Some(desc) = description {
        if desc.len() >= 17 && desc[0] == 1 {
            let is_444 = (desc[16] & 0x03) == 3;
            let is_deep = desc.len() >= 19
                && (((desc[17] & 0x07) > 0) || ((desc[18] & 0x07) > 0));
            return (is_444, is_deep);
        }
    }
    // Bitstream path: check exact 4-byte length-prefixed HVCC framing FIRST so an HVCC
    // NAL of length 322/323 (`00 00 01 42`/`43`) cannot be mistaken for an Annex B SPS
    // and HVCC keyframes without `description` don't scan linearly byte-by-byte.
    let sps = if looks_like_exact_hvcc(data) {
        find_hevc_sps_hvcc(data)
    } else {
        find_hevc_sps_annexb(data).or_else(|| find_hevc_sps_hvcc(data))
    };
    if let Some(sps) = sps {
        if let Some((chroma, is_deep)) = hevc_sps_chroma_and_depth(sps) {
            return (chroma == 3, is_deep);
        }
    }
    (false, false)
}

#[cfg(test)]
pub(crate) fn is_hevc_444(data: &[u8], description: Option<&[u8]>) -> bool {
    hevc_chroma_and_depth(data, description).0
}

/// True when `data` is an Annex B byte-stream access unit (`00 00 01` or `00 00 00 01`
/// start code) rather than 4-byte length-prefixed HVCC/AVCC framing. Used by `hub.rs`
/// to drop a stale cached `hvcC`/`avcC` record if an encoder switches from length-prefixed
/// extradata mode to Annex B mid-stream.
pub(crate) fn is_annex_b_stream(codec: crate::Codec, data: &[u8]) -> bool {
    let starts_with_sc = (data.len() >= 3 && data[0] == 0 && data[1] == 0 && data[2] == 1)
        || (data.len() >= 4 && data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 1);
    if !starts_with_sc {
        return false;
    }
    match codec {
        crate::Codec::Hevc => !looks_like_exact_hvcc(data),
        crate::Codec::H264 => !looks_like_exact_avcc(data),
        _ => false,
    }
}

/// True iff `data` partitions cleanly into one or more 4-byte BE length-prefixed H.264
/// NAL units with valid H.264 header bits (`forbidden_zero_bit == 0` and
/// `nal_unit_type != 0`).
fn looks_like_exact_avcc(data: &[u8]) -> bool {
    if data.len() < 5 {
        return false;
    }
    let mut i = 0;
    let mut count = 0usize;
    while i < data.len() {
        if i + 4 > data.len() {
            return false;
        }
        let nal_len = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        i += 4;
        if nal_len < 1 || i.checked_add(nal_len).is_none_or(|end| end > data.len()) {
            return false;
        }
        let hdr = data[i];
        if (hdr & 0x80) != 0 || !(1..=23).contains(&(hdr & 0x1F)) {
            return false;
        }
        i += nal_len;
        count += 1;
    }
    count > 0
}

/// True iff `data` partitions cleanly into one or more 4-byte BE length-prefixed HEVC
/// NAL units with valid HEVC header bits (`forbidden_zero_bit == 0` and
/// `nuh_temporal_id_plus1 >= 1`).
fn looks_like_exact_hvcc(data: &[u8]) -> bool {
    if data.len() < 6 {
        return false;
    }
    let mut i = 0;
    let mut count = 0usize;
    while i < data.len() {
        if i + 4 > data.len() {
            return false;
        }
        let nal_len = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        i += 4;
        if nal_len < 2 || i.checked_add(nal_len).is_none_or(|end| end > data.len()) {
            return false;
        }
        if (data[i] & 0x80) != 0 || (data[i + 1] & 0x07) == 0 {
            return false;
        }
        i += nal_len;
        count += 1;
    }
    count > 0
}

fn find_hevc_sps_annexb(data: &[u8]) -> Option<&[u8]> {
    let mut i = 0;
    let len = data.len();
    while i + 4 <= len {
        let start = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            Some(i + 3)
        } else if i + 5 <= len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            Some(i + 4)
        } else {
            None
        };
        if let Some(nal_start) = start {
            if nal_start + 2 <= len {
                let nal_type = (data[nal_start] >> 1) & 0x3F;
                // Parameter sets always precede VCL slice NALs (`nal_type < 32`) in Annex B
                // access units; bail BEFORE scanning the slice body so keyframes without an
                // inline SPS stay O(1) instead of linearly scanning 100-300 KB.
                if nal_type < 32 {
                    return None;
                }
                let mut end = nal_start + 2;
                while end + 3 <= len {
                    if data[end] == 0 && data[end + 1] == 0 && (data[end + 2] == 1 || (end + 4 <= len && data[end + 2] == 0 && data[end + 3] == 1)) {
                        break;
                    }
                    end += 1;
                }
                if end + 3 > len {
                    end = len;
                }
                if nal_type == 33 {
                    return Some(&data[nal_start..end]);
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    None
}

fn find_hevc_sps_hvcc(data: &[u8]) -> Option<&[u8]> {
    let mut i = 0;
    while i + 4 <= data.len() {
        let nal_len = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        i += 4;
        if nal_len < 2 || i.checked_add(nal_len).is_none_or(|end| end > data.len()) {
            return None;
        }
        let nal_type = (data[i] >> 1) & 0x3F;
        if nal_type == 33 {
            return Some(&data[i..i + nal_len]);
        }
        if nal_type < 32 {
            return None;
        }
        i += nal_len;
    }
    None
}

/// Parse `(chroma_format_idc, is_deep)` from an HEVC SPS NAL unit (including its 2-byte
/// NAL header) per ITU-T H.265 §7.3.2.2.1 & §7.3.3.
fn hevc_sps_chroma_and_depth(nal: &[u8]) -> Option<(u32, bool)> {
    if nal.len() < 16 {
        return None;
    }
    // Unescape RBSP (strip 0x03 emulation prevention bytes) up to 128 bytes
    // — far more than needed to reach chroma_format_idc even with 7 sublayers.
    let mut rbsp = [0u8; 128];
    let mut rbsp_len = 0usize;
    let mut zeros = 0u8;
    for &b in &nal[2..] {
        if rbsp_len == rbsp.len() {
            break;
        }
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp[rbsp_len] = b;
        rbsp_len += 1;
        zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
    }
    let bytes = &rbsp[..rbsp_len];
    let mut bit = 0usize;
    let read_bits = |bit: &mut usize, n: usize| -> Option<u32> {
        if *bit + n > bytes.len() * 8 {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..n {
            let byte = bytes[*bit / 8];
            let shift = 7 - (*bit % 8);
            val = (val << 1) | ((byte >> shift) as u32 & 1);
            *bit += 1;
        }
        Some(val)
    };
    let read_ue = |bit: &mut usize| -> Option<u32> {
        let mut leading_zeros = 0usize;
        while read_bits(bit, 1)? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let rest = read_bits(bit, leading_zeros)?;
        Some(((1u32 << leading_zeros) - 1).checked_add(rest)?)
    };

    let _vps_id = read_bits(&mut bit, 4)?;
    let max_sub_layers_minus1 = read_bits(&mut bit, 3)? as usize;
    let _temporal_nesting = read_bits(&mut bit, 1)?;
    // profile_tier_level(1, max_sub_layers_minus1): 12 fixed general bytes.
    if bit + 96 > bytes.len() * 8 {
        return None;
    }
    bit += 96;
    if max_sub_layers_minus1 > 0 {
        let mut sub_profile = [false; 8];
        let mut sub_level = [false; 8];
        for i in 0..max_sub_layers_minus1.min(8) {
            sub_profile[i] = read_bits(&mut bit, 1)? != 0;
            sub_level[i] = read_bits(&mut bit, 1)? != 0;
        }
        bit += 2 * 8usize.saturating_sub(max_sub_layers_minus1);
        for i in 0..max_sub_layers_minus1.min(8) {
            if sub_profile[i] {
                bit += 88;
            }
            if sub_level[i] {
                bit += 8;
            }
        }
    }
    let _sps_id = read_ue(&mut bit)?;
    let chroma = read_ue(&mut bit)?;
    let is_deep = (|| -> Option<bool> {
        if chroma == 3 {
            let _separate_colour_plane = read_bits(&mut bit, 1)?;
        }
        let _pic_w = read_ue(&mut bit)?;
        let _pic_h = read_ue(&mut bit)?;
        let conformance_window = read_bits(&mut bit, 1)?;
        if conformance_window != 0 {
            for _ in 0..4 {
                let _ = read_ue(&mut bit)?;
            }
        }
        let bd_luma_minus8 = read_ue(&mut bit)?;
        let bd_chroma_minus8 = read_ue(&mut bit)?;
        Some(bd_luma_minus8 > 0 || bd_chroma_minus8 > 0)
    })()
    .unwrap_or(false);
    Some((chroma, is_deep))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Bare(Vec<u8>);

    // Safety: a Vec's heap block does not move with it; no padding is promised.
    unsafe impl PacketBytes for Bare {
        fn bytes(&self) -> &[u8] {
            &self.0
        }
    }

    fn padding_is_zero(packet: &Packet) -> bool {
        // Safety: every packet has PADDING readable bytes after its contents.
        let tail = unsafe {
            std::slice::from_raw_parts(packet.bytes().as_ptr().add(packet.len()), PADDING)
        };
        tail.iter().all(|&byte| byte == 0)
    }

    #[test]
    fn a_vec_with_spare_capacity_is_carried_where_it_is() {
        let mut bytes = Vec::with_capacity(100 + PADDING);
        bytes.extend_from_slice(&[7u8; 100]);
        let address = bytes.as_ptr();
        let packet = Packet::from(bytes);
        assert_eq!(packet.bytes().as_ptr(), address);
        assert_eq!(packet.bytes(), &[7u8; 100]);
        assert!(padding_is_zero(&packet));
    }

    #[test]
    fn an_owner_without_padding_is_copied_and_dropped_at_once() {
        let before = copies();
        let packet = Packet::new(Bare(vec![9u8; 100]));
        assert!(copies() > before);
        assert_eq!(packet.bytes(), &[9u8; 100]);
        assert!(padding_is_zero(&packet));
        // Through the C hand-over and back.
        let (data, len, opaque) = packet.into_raw();
        assert_eq!((unsafe { *data }, len), (9, 100));
        unsafe { Packet::free_raw(opaque) };
    }

    #[test]
    fn hevc_444_detected_from_hvcc_description() {
        let mut hvcc_420 = vec![0u8; 23];
        hvcc_420[0] = 1;
        hvcc_420[16] = 0xFD; // chroma_format_idc = 1 (4:2:0)
        assert!(!is_hevc_444(&[], Some(&hvcc_420)));

        let mut hvcc_444 = hvcc_420.clone();
        hvcc_444[16] = 0xFF; // chroma_format_idc = 3 (4:4:4)
        assert!(is_hevc_444(&[], Some(&hvcc_444)));
        assert_eq!(hevc_chroma_and_depth(&[], Some(&hvcc_444)), (true, false));

        // 10-bit 4:4:4 (`bitDepthLumaMinus8 = 2`, `bitDepthChromaMinus8 = 2`)
        let mut hvcc_444_10 = hvcc_444.clone();
        hvcc_444_10[17] = 0xFA;
        hvcc_444_10[18] = 0xFA;
        assert_eq!(hevc_chroma_and_depth(&[], Some(&hvcc_444_10)), (true, true));
    }

    #[test]
    fn annex_b_vs_avcc_hvcc_detection_handles_ambiguous_lengths() {
        use crate::Codec;

        // H.264 AVCC single NAL of length 260 (`00 00 01 04`, starts with 3-byte start code!)
        let mut avcc_260 = Vec::with_capacity(264);
        avcc_260.extend_from_slice(&260u32.to_be_bytes());
        avcc_260.push(0x65); // valid IDR NAL (type 5)
        avcc_260.resize(264, 0x88);
        assert!(looks_like_exact_avcc(&avcc_260));
        assert!(!is_annex_b_stream(Codec::H264, &avcc_260));

        // H.264 AVCC 1-byte NAL (`00 00 00 01` + 1-byte NAL type 9 AUD)
        let avcc_1 = [0x00, 0x00, 0x00, 0x01, 0x09];
        assert!(looks_like_exact_avcc(&avcc_1));
        assert!(!is_annex_b_stream(Codec::H264, &avcc_1));

        // H.264 AVCC rejects RTP-only NAL types 24..=31 and forbidden_zero_bit == 1
        let mut bad_rtp = avcc_260.clone();
        bad_rtp[4] = 28; // FU-A
        assert!(!looks_like_exact_avcc(&bad_rtp));
        let mut bad_fzb = avcc_260.clone();
        bad_fzb[4] = 0x85;
        assert!(!looks_like_exact_avcc(&bad_fzb));

        // Real H.264 Annex B (with trailing zero padding) is recognized as Annex B
        let annexb_h264 = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1F, 0, 0, 0, 1, 0x65, 0x88, 0, 0];
        assert!(is_annex_b_stream(Codec::H264, &annexb_h264));

        // HEVC HVCC single NAL of length 322 (`00 00 01 42`, starts with `00 00 01`)
        let mut hvcc_322 = Vec::with_capacity(326);
        hvcc_322.extend_from_slice(&322u32.to_be_bytes());
        hvcc_322.extend_from_slice(&[0x42, 0x01]); // SPS, temporal_id_plus1 = 1
        hvcc_322.resize(326, 0x11);
        assert!(looks_like_exact_hvcc(&hvcc_322));
        assert!(!is_annex_b_stream(Codec::Hevc, &hvcc_322));

        // Real HEVC Annex B
        let annexb_hevc = [0, 0, 0, 1, 0x42, 0x01, 0x01, 0x00, 0, 0, 0, 1, 0x26, 0x01, 0xAF];
        assert!(is_annex_b_stream(Codec::Hevc, &annexb_hevc));
    }

    #[test]
    fn hevc_444_detected_from_annexb_and_hvcc_sps_with_emulation_prevention() {
        // Minimal HEVC SPS NAL (type 33 -> header 0x42, 0x01):
        //   byte 2: vps_id=0, max_sub_layers_minus1=0, temporal_nesting=1 -> 0x01
        //   bytes 3..15: 12-byte profile_tier_level (with 00 00 03 00 inside to test RBSP unescaping!)
        //   Exp-Golomb tail:
        //     sps_id = 0 -> bit `1`
        //     chroma_format_idc = 3 -> `00100` (code 3 => leading_zeros=2, rest=00 -> 1 00100 = 0b1001_0000 = 0x90)
        //     chroma_format_idc = 1 -> `010`   (code 1 => leading_zeros=1, rest=0  -> 1 010   = 0b1010_0000 = 0xA0)
        let mut sps_444 = vec![0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01];
        // 12-byte PTL containing an emulation prevention byte (00 00 03 00) -> 13 raw bytes = 12 RBSP bytes.
        sps_444.extend_from_slice(&[0x04, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x99]);
        sps_444.push(0x90); // sps_id=0 (1), chroma_format_idc=3 (00100)
        assert!(is_hevc_444(&sps_444, None));

        let mut sps_420 = sps_444.clone();
        *sps_420.last_mut().unwrap() = 0xA0; // sps_id=0 (1), chroma_format_idc=1 (010)
        assert!(!is_hevc_444(&sps_420, None));

        // 4-byte length-prefixed HVCC framing without description also works.
        let nal = &sps_444[4..];
        let mut hvcc_pkt = Vec::new();
        hvcc_pkt.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        hvcc_pkt.extend_from_slice(nal);
        assert!(is_hevc_444(&hvcc_pkt, None));
    }

    #[test]
    fn encoder_tag_extracted_for_h264_hevc_and_av1() {
        use crate::codec::{Codec, EncodeBackend};

        // H.264 Annex B: SPS + SEI + IDR
        let mut h264 = vec![0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x06, 0x05, 0x11];
        h264.extend_from_slice(&ENCODER_TAG_UUID);
        h264.extend_from_slice(&[EncodeBackend::Nvenc.wire_tag(), 0x80, 0, 0, 0, 1, 0x65, 0x88]);
        assert_eq!(extract_encoder_tag(Codec::H264, &h264), Some(EncodeBackend::Nvenc));
        assert_eq!(extract_encoder_tag(Codec::H264, &[0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x65]), None);

        // HEVC Annex B Suffix SEI
        let mut hevc = vec![0, 0, 0, 1, 0x26, 0x01, 0xAF, 0, 0, 0, 1, 0x50, 0x01, 0x05, 0x11];
        hevc.extend_from_slice(&ENCODER_TAG_UUID);
        hevc.extend_from_slice(&[EncodeBackend::Qsv.wire_tag(), 0x80]);
        assert_eq!(extract_encoder_tag(Codec::Hevc, &hevc), Some(EncodeBackend::Qsv));

        // HEVC HVCC (4-byte BE length 22) Suffix SEI
        let mut hevc_lp = vec![0, 0, 0, 3, 0x26, 0x01, 0xAF];
        hevc_lp.extend_from_slice(&22u32.to_be_bytes());
        hevc_lp.extend_from_slice(&[0x50, 0x01, 0x05, 0x11]);
        hevc_lp.extend_from_slice(&ENCODER_TAG_UUID);
        hevc_lp.extend_from_slice(&[EncodeBackend::Vaapi.wire_tag(), 0x80]);
        assert_eq!(extract_encoder_tag(Codec::Hevc, &hevc_lp), Some(EncodeBackend::Vaapi));

        // AV1: TD + SEQ_HDR + OBU_METADATA + size-less FRAME
        let mut av1 = vec![0x12, 0x00, 0x0A, 0x03, 1, 2, 3, 0x2A, 0x14, 0x04, 0xB5];
        av1.extend_from_slice(&ENCODER_TAG_UUID);
        av1.extend_from_slice(&[EncodeBackend::SoftwareSvtAv1.wire_tag(), 0x80, 0x30, 9, 9]);
        assert_eq!(extract_encoder_tag(Codec::Av1, &av1), Some(EncodeBackend::SoftwareSvtAv1));
    }
}
