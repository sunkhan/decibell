/// Rust equivalents of the C++ structs in src/common/udp_packet.hpp.
/// Must be byte-compatible for UDP relay through the C++ community server.

/// Tag prepended to HEVC/AV1 keyframe payloads when the sender ships a
/// separate decoder description (hvcC / av1C). Receivers strip this
/// prefix so `frame.data` is just bitstream and `frame.description`
/// carries the WebCodecs decoder configuration record.
/// Wire layout when present: `[4 magic][u32 BE: desc_len][desc][bitstream]`.
/// Bit-identical to tauri-client's encoder so old and new streamers
/// interop.
pub const WIRE_DESCRIPTION_MAGIC: [u8; 4] = [0xDE, 0xC1, 0xBE, 0x11];

pub const SENDER_ID_SIZE: usize = 32;
/// Max bytes of codec data per UDP video packet. Sized to fit comfortably
/// within typical PPPoE / VPN / tunnel MTUs (1492 - 28 IP/UDP - 45 packet
/// header = 1419 max). 1200 mirrors Discord's choice and gives ~200 bytes
/// of margin against the most aggressive consumer-network MTU shrinkage.
/// Was 1400 through 0.5.3.
pub const UDP_MAX_PAYLOAD: usize = 1200;
pub const NACK_MAX_ENTRIES: usize = 64;

pub const PACKET_TYPE_VIDEO: u8 = 1;
pub const PACKET_TYPE_KEYFRAME_REQUEST: u8 = 2;
pub const PACKET_TYPE_NACK: u8 = 3;
pub const PACKET_TYPE_FEC: u8 = 4;

pub const FEC_GROUP_SIZE: u16 = 5;

pub const CODEC_UNKNOWN: u8 = 0;
pub const CODEC_H264_HW: u8 = 1;
pub const CODEC_H264_SW: u8 = 2;
pub const CODEC_H265: u8 = 3;
pub const CODEC_AV1: u8 = 4;

/// 16-byte UUID identifying Decibell's in-band keyframe encoder-path tag.
/// Contains no `0x00` bytes so H.264/HEVC SEI RBSP never needs emulation
/// prevention (`0x03`) insertion.
pub const ENCODER_TAG_UUID: [u8; 16] = *b"DECIBELL-ENC-V1!";

/// Compact non-zero wire tag identifying the streamer's encoder backend,
/// embedded inside codec-standard keyframe metadata (H.264 SEI, HEVC Suffix
/// SEI, AV1 `OBU_METADATA`). Ignored by decoders and older clients; requires
/// zero server changes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderWireTag {
    Nvenc = 1,
    Amf = 2,
    Qsv = 3,
    Vaapi = 4,
    SoftwareSvtAv1 = 5,
    VideoToolbox = 6,
}

impl EncoderWireTag {
    pub fn from_backend(backend: super::encoder_backend::Backend) -> Self {
        use super::encoder_backend::Backend;
        match backend {
            Backend::Nvenc => Self::Nvenc,
            Backend::Amf => Self::Amf,
            Backend::Qsv => Self::Qsv,
            Backend::Vaapi => Self::Vaapi,
            Backend::VideoToolbox => Self::VideoToolbox,
            Backend::Software => Self::SoftwareSvtAv1,
        }
    }
}

/// Write a keyframe's bitstream into `out` with Decibell's codec-standard
/// encoder metadata embedded (H.264 `user_data_unregistered` SEI before the
/// first VCL NAL, HEVC Suffix `user_data_unregistered` SEI at the end, or
/// AV1 `OBU_METADATA` ITU-T T.35 after `OBU_SEQUENCE_HEADER`).
///
/// Returns `true` if `out` was populated with the tagged bitstream, or `false`
/// if `data` should be sent unchanged (unknown codec or unexpected framing).
pub fn inject_keyframe_encoder_tag(
    codec: u8,
    hevc_length_prefixed: bool,
    tag: EncoderWireTag,
    data: &[u8],
    out: &mut Vec<u8>,
) -> bool {
    out.clear();
    match codec {
        CODEC_H264_HW | CODEC_H264_SW => {
            let Some(insert_at) = find_h264_first_vcl_start(data) else {
                return false;
            };
            // H.264 SEI NAL: start_code(4) + nal_hdr(0x06) + payloadType(0x05)
            // + payloadSize(17 = 0x11) + UUID(16) + tag(1) + rbsp_trailing(0x80).
            let mut sei = [0u8; 25];
            sei[0..4].copy_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            sei[4] = 0x06;
            sei[5] = 0x05;
            sei[6] = 0x11;
            sei[7..23].copy_from_slice(&ENCODER_TAG_UUID);
            sei[23] = tag as u8;
            sei[24] = 0x80;
            out.reserve(data.len() + sei.len());
            out.extend_from_slice(&data[..insert_at]);
            out.extend_from_slice(&sei);
            out.extend_from_slice(&data[insert_at..]);
            true
        }
        CODEC_H265 => {
            if data.is_empty() {
                return false;
            }
            // HEVC Suffix SEI (nal_unit_type = 40 -> 0x50, 0x01):
            // prefix(4) + nal_hdr(2) + payloadType(0x05) + payloadSize(0x11)
            // + UUID(16) + tag(1) + rbsp_trailing(0x80) = 26 bytes (22-byte NAL).
            let mut sei = [0u8; 26];
            if hevc_length_prefixed {
                sei[0..4].copy_from_slice(&22u32.to_be_bytes());
            } else {
                sei[0..4].copy_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            }
            sei[4] = 0x50;
            sei[5] = 0x01;
            sei[6] = 0x05;
            sei[7] = 0x11;
            sei[8..24].copy_from_slice(&ENCODER_TAG_UUID);
            sei[24] = tag as u8;
            sei[25] = 0x80;
            out.reserve(data.len() + sei.len());
            out.extend_from_slice(data);
            out.extend_from_slice(&sei);
            true
        }
        CODEC_AV1 => {
            let Some(insert_at) = find_av1_after_sequence_header(data) else {
                return false;
            };
            // AV1 OBU_METADATA (obu_type=5, has_size=1 -> 0x2A), obu_size=20 (0x14),
            // metadata_type=4 (ITUT_T35), country_code=0xB5, UUID(16), tag(1),
            // trailing_bits(0x80).
            let mut obu = [0u8; 22];
            obu[0] = 0x2A;
            obu[1] = 0x14;
            obu[2] = 0x04;
            obu[3] = 0xB5;
            obu[4..20].copy_from_slice(&ENCODER_TAG_UUID);
            obu[20] = tag as u8;
            obu[21] = 0x80;
            out.reserve(data.len() + obu.len());
            out.extend_from_slice(&data[..insert_at]);
            out.extend_from_slice(&obu);
            out.extend_from_slice(&data[insert_at..]);
            true
        }
        _ => false,
    }
}

/// Byte offset of the Annex B start code of the first H.264 VCL NAL unit
/// (`nal_unit_type` in `1..=5`), so an SEI NAL inserted here sits cleanly
/// after SPS/PPS and before the first slice per ITU-T H.264 §7.4.1.2.3.
fn find_h264_first_vcl_start(data: &[u8]) -> Option<usize> {
    let mut i = 0;
    let len = data.len();
    while i + 4 <= len {
        let (sc_start, nal_pos) = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            (i, i + 3)
        } else if i + 5 <= len
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            (i, i + 4)
        } else {
            i += 1;
            continue;
        };
        let nal_type = data[nal_pos] & 0x1F;
        if (1..=5).contains(&nal_type) {
            return Some(sc_start);
        }
        i = nal_pos + 1;
    }
    None
}

/// Byte offset immediately after the first `OBU_SEQUENCE_HEADER` in an AV1
/// low-overhead bitstream temporal unit, so an `OBU_METADATA` inserted here
/// never appends behind a size-less final `OBU_FRAME`.
fn find_av1_after_sequence_header(data: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < data.len() {
        let header = data[i];
        let obu_type = (header >> 3) & 0x0F;
        let has_ext = (header & 0x04) != 0;
        let has_size = (header & 0x02) != 0;
        i += 1 + has_ext as usize;
        if !has_size {
            return None;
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
            return None;
        }
        if obu_type == 1 {
            return Some(end);
        }
        i = end;
    }
    None
}

#[repr(C, packed)]
#[derive(Clone)]
pub struct UdpVideoPacket {
    pub packet_type: u8,
    pub sender_id: [u8; SENDER_ID_SIZE],
    pub frame_id: u32,
    pub packet_index: u16,
    pub total_packets: u16,
    pub payload_size: u16,
    /// Keyframe flag on the wire. Stored as a raw byte, not a Rust `bool`:
    /// `from_bytes` copies this straight off an untrusted datagram, and a
    /// `bool` holding any value other than 0/1 is instant undefined
    /// behavior. Read it through `is_keyframe()`.
    pub is_keyframe: u8,
    pub codec: u8,
    pub payload: [u8; UDP_MAX_PAYLOAD],
}

#[repr(C, packed)]
#[derive(Clone)]
pub struct UdpKeyframeRequest {
    pub packet_type: u8,
    pub sender_id: [u8; SENDER_ID_SIZE],
    pub target_id: [u8; SENDER_ID_SIZE],
}

#[repr(C, packed)]
#[derive(Clone)]
pub struct UdpNackPacket {
    pub packet_type: u8,
    pub sender_id: [u8; SENDER_ID_SIZE],
    pub target_id: [u8; SENDER_ID_SIZE],
    pub frame_id: u32,
    pub nack_count: u16,
    pub missing_indices: [u16; NACK_MAX_ENTRIES],
}

/// XOR-based Forward Error Correction packet. One FEC packet per group of
/// `FEC_GROUP_SIZE` video packets. If exactly 1 packet in the group is lost,
/// the receiver can reconstruct it by XOR-ing the FEC payload with all other
/// received packets in the group.
#[repr(C, packed)]
#[derive(Clone)]
pub struct UdpFecPacket {
    pub packet_type: u8,
    pub sender_id: [u8; SENDER_ID_SIZE],
    pub frame_id: u32,
    pub group_start: u16,
    pub group_count: u16,
    pub payload_size_xor: u16,
    pub payload: [u8; UDP_MAX_PAYLOAD],
}

/// Bytes before a VIDEO / VIDEO_SEALED packet's payload.
pub const VIDEO_HEADER_SIZE: usize = std::mem::size_of::<UdpVideoPacket>() - UDP_MAX_PAYLOAD;
/// Largest VIDEO / VIDEO_SEALED datagram on the wire: header + full chunk.
pub const VIDEO_DATAGRAM_MAX: usize = VIDEO_HEADER_SIZE + UDP_MAX_PAYLOAD;
/// Bytes before a NACK packet's `missing_indices` array:
/// type(1) + sender_id(32) + target_id(32) + frame_id(4) + nack_count(2) = 71.
pub const NACK_HEADER_SIZE: usize = std::mem::size_of::<UdpNackPacket>() - NACK_MAX_ENTRIES * 2;

/// Write one VIDEO / VIDEO_SEALED datagram directly into `out` with the exact
/// wire layout `UdpVideoPacket::wire_bytes` produces, returning its byte
/// length. Lets `VideoSender` build each packet in place in its resend history
/// slot with no intermediate struct copy.
#[allow(clippy::too_many_arguments)]
pub fn write_video_datagram(
    out: &mut [u8; VIDEO_DATAGRAM_MAX],
    packet_type: u8,
    sender_id: &[u8; SENDER_ID_SIZE],
    frame_id: u32,
    packet_index: u16,
    total: u16,
    keyframe: bool,
    codec: u8,
    chunk: &[u8],
) -> usize {
    let len = chunk.len().min(UDP_MAX_PAYLOAD);
    out[0] = packet_type;
    out[1..1 + SENDER_ID_SIZE].copy_from_slice(sender_id);
    out[33..37].copy_from_slice(&frame_id.to_le_bytes());
    out[37..39].copy_from_slice(&packet_index.to_le_bytes());
    out[39..41].copy_from_slice(&total.to_le_bytes());
    out[41..43].copy_from_slice(&(len as u16).to_le_bytes());
    out[43] = keyframe as u8;
    out[44] = codec;
    out[VIDEO_HEADER_SIZE..VIDEO_HEADER_SIZE + len].copy_from_slice(&chunk[..len]);
    VIDEO_HEADER_SIZE + len
}

/// A VIDEO / VIDEO_SEALED datagram read in place: its header fields and a
/// borrow of its payload, so the receive loop copies a fragment's bytes only
/// once, into the frame being reassembled (`UdpVideoPacket::from_bytes`
/// copies the whole datagram into the struct first). Parsed by the same
/// rules as `from_bytes`.
#[derive(Clone, Copy)]
pub struct VideoFragment<'a> {
    pub sender_id: &'a [u8; SENDER_ID_SIZE],
    pub frame_id: u32,
    pub packet_index: u16,
    pub total_packets: u16,
    pub is_keyframe: bool,
    pub codec: u8,
    pub payload: &'a [u8],
}

impl<'a> VideoFragment<'a> {
    pub fn parse(buf: &'a [u8]) -> Option<Self> {
        if buf.len() < VIDEO_HEADER_SIZE {
            return None;
        }
        let u16_at = |o: usize| u16::from_le_bytes([buf[o], buf[o + 1]]);
        // Like from_bytes: however many payload bytes arrived, up to
        // payload_size and UDP_MAX_PAYLOAD.
        let size = (u16_at(41) as usize)
            .min(buf.len() - VIDEO_HEADER_SIZE)
            .min(UDP_MAX_PAYLOAD);
        Some(VideoFragment {
            sender_id: buf[1..1 + SENDER_ID_SIZE].try_into().ok()?,
            frame_id: u32::from_le_bytes(buf[33..37].try_into().ok()?),
            packet_index: u16_at(37),
            total_packets: u16_at(39),
            is_keyframe: buf[43] != 0,
            codec: buf[44],
            payload: &buf[VIDEO_HEADER_SIZE..VIDEO_HEADER_SIZE + size],
        })
    }
}

/// A FEC datagram read in place (see [`VideoFragment`]). Only a full-size one
/// parses: a shorter datagram would leave a zero-filled payload tail that
/// silently corrupts XOR recovery.
#[derive(Clone, Copy)]
pub struct FecFragment<'a> {
    pub sender_id: &'a [u8; SENDER_ID_SIZE],
    pub frame_id: u32,
    pub group_start: u16,
    pub group_count: u16,
    pub payload_size_xor: u16,
    pub payload: &'a [u8; UDP_MAX_PAYLOAD],
}

impl<'a> FecFragment<'a> {
    pub fn parse(buf: &'a [u8]) -> Option<Self> {
        if buf.len() < std::mem::size_of::<UdpFecPacket>() {
            return None;
        }
        let u16_at = |o: usize| u16::from_le_bytes([buf[o], buf[o + 1]]);
        Some(FecFragment {
            sender_id: buf[1..1 + SENDER_ID_SIZE].try_into().ok()?,
            frame_id: u32::from_le_bytes(buf[33..37].try_into().ok()?),
            group_start: u16_at(37),
            group_count: u16_at(39),
            payload_size_xor: u16_at(41),
            payload: buf[43..43 + UDP_MAX_PAYLOAD].try_into().ok()?,
        })
    }
}

/// A NACK datagram read in place (see [`VideoFragment`]). The community relay
/// accepts 71..=199 bytes and zeroes `sender_id` before forwarding; a
/// header-only 71-byte NACK carries 0 indices and parses to an empty index
/// slice.
#[derive(Clone, Copy)]
pub struct NackFragment<'a> {
    pub frame_id: u32,
    pub indices: &'a [u8],
}

impl<'a> NackFragment<'a> {
    pub fn parse(buf: &'a [u8]) -> Option<Self> {
        if buf.len() < NACK_HEADER_SIZE {
            return None;
        }
        let frame_id = u32::from_le_bytes(buf[65..69].try_into().ok()?);
        let claimed = u16::from_le_bytes([buf[69], buf[70]]) as usize;
        let available = (buf.len() - NACK_HEADER_SIZE) / 2;
        let count = claimed.min(NACK_MAX_ENTRIES).min(available);
        Some(NackFragment {
            frame_id,
            indices: &buf[NACK_HEADER_SIZE..NACK_HEADER_SIZE + count * 2],
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = u16> + '_ {
        self.indices
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
    }
}

pub(crate) fn fill_id(dest: &mut [u8; SENDER_ID_SIZE], src: &str) {
    let bytes = src.as_bytes();
    let len = bytes.len().min(SENDER_ID_SIZE);
    dest[..len].copy_from_slice(&bytes[..len]);
}

impl UdpVideoPacket {
    /// Construct a video packet with an explicit codec byte. Used by the
    /// video send pipeline so the per-packet codec field reflects the
    /// active encoder rather than always the H.264_HW default.
    pub fn new_with_codec(
        sender_id_str: &str,
        frame_id: u32,
        packet_index: u16,
        total_packets: u16,
        is_keyframe: bool,
        codec: u8,
        data: &[u8],
    ) -> Self {
        let mut pkt = Self::new(sender_id_str, frame_id, packet_index, total_packets, is_keyframe, data);
        pkt.codec = codec;
        pkt
    }

    pub fn new(
        sender_id_str: &str,
        frame_id: u32,
        packet_index: u16,
        total_packets: u16,
        is_keyframe: bool,
        data: &[u8],
    ) -> Self {
        let mut sender_id = [0u8; SENDER_ID_SIZE];
        fill_id(&mut sender_id, sender_id_str);

        let mut payload = [0u8; UDP_MAX_PAYLOAD];
        let data_len = data.len().min(UDP_MAX_PAYLOAD);
        payload[..data_len].copy_from_slice(&data[..data_len]);

        UdpVideoPacket {
            packet_type: PACKET_TYPE_VIDEO,
            sender_id,
            frame_id,
            packet_index,
            total_packets,
            payload_size: data_len as u16,
            is_keyframe: is_keyframe as u8,
            codec: CODEC_H264_HW,
            payload,
        }
    }

    /// Borrow the compact wire representation: header (45 bytes) + actual
    /// payload bytes in place, with zero heap allocation.
    pub fn wire_bytes(&self) -> &[u8] {
        let ps = ({ self.payload_size } as usize).min(UDP_MAX_PAYLOAD);
        let total = VIDEO_HEADER_SIZE + ps;
        // SAFETY: `Self` is `#[repr(C, packed)]` with no padding bytes, every
        // field is initialized, and `payload` immediately follows the 45-byte
        // header up to `UDP_MAX_PAYLOAD`.
        unsafe { std::slice::from_raw_parts(self as *const Self as *const u8, total) }
    }

    /// Serialize to a compact byte vector: header (45 bytes) + actual payload only.
    /// This saves hundreds of bytes per packet vs the old fixed 1445-byte format.
    /// The C++ server broadcasts `bytes_recvd` so compact packets relay correctly.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.wire_bytes().to_vec()
    }

    /// Deserialize from bytes. Accepts both compact (header + payload) and full-size buffers.
    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        let header_size = std::mem::size_of::<Self>() - UDP_MAX_PAYLOAD; // 45 bytes
        if buf.len() < header_size {
            return None;
        }
        let mut pkt = Self {
            packet_type: 0,
            sender_id: [0; SENDER_ID_SIZE],
            frame_id: 0,
            packet_index: 0,
            total_packets: 0,
            payload_size: 0,
            is_keyframe: 0,
            codec: 0,
            payload: [0; UDP_MAX_PAYLOAD],
        };
        // Copy header fields
        unsafe {
            std::ptr::copy_nonoverlapping(
                buf.as_ptr(),
                &mut pkt as *mut Self as *mut u8,
                header_size,
            );
        }
        // Copy payload (however many bytes are available, up to payload_size)
        let ps = { pkt.payload_size } as usize;
        let available = buf.len() - header_size;
        let copy_len = ps.min(available).min(UDP_MAX_PAYLOAD);
        pkt.payload[..copy_len].copy_from_slice(&buf[header_size..header_size + copy_len]);
        // Clamp the size field to what was actually copied. A datagram
        // claiming payload_size > UDP_MAX_PAYLOAD (or longer than the
        // datagram itself) would otherwise survive with the lie intact
        // and panic payload_data()'s slice on the recv thread.
        pkt.payload_size = copy_len as u16;
        Some(pkt)
    }

    pub fn sender_id_str(&self) -> String {
        let end = self.sender_id.iter().position(|&b| b == 0).unwrap_or(SENDER_ID_SIZE);
        String::from_utf8_lossy(&self.sender_id[..end]).to_string()
    }

    /// Allocation-free comparison against an already-known sender id —
    /// the recv loop checks the streamer per packet (up to ~2000/sec),
    /// which must not cost a String per datagram.
    pub fn sender_id_matches(&self, other: &str) -> bool {
        let end = self.sender_id.iter().position(|&b| b == 0).unwrap_or(SENDER_ID_SIZE);
        self.sender_id[..end] == *other.as_bytes()
    }

    pub fn payload_data(&self) -> &[u8] {
        // Copy from packed struct to avoid unaligned access
        let size = { self.payload_size } as usize;
        &self.payload[..size]
    }

    /// Wire-safe keyframe flag. The field is a raw byte off the network,
    /// so it is stored as `u8` and normalized to a `bool` here.
    pub fn is_keyframe(&self) -> bool {
        self.is_keyframe != 0
    }

    /// This packet as the receive path's borrowed view.
    pub fn fragment(&self) -> VideoFragment<'_> {
        VideoFragment {
            sender_id: &self.sender_id,
            frame_id: { self.frame_id },
            packet_index: { self.packet_index },
            total_packets: { self.total_packets },
            is_keyframe: self.is_keyframe(),
            codec: self.codec,
            payload: self.payload_data(),
        }
    }
}

impl UdpKeyframeRequest {
    pub fn new(sender_id_str: &str, target: &str) -> Self {
        let mut sender_id = [0u8; SENDER_ID_SIZE];
        fill_id(&mut sender_id, sender_id_str);
        let mut target_id = [0u8; SENDER_ID_SIZE];
        fill_id(&mut target_id, target);

        UdpKeyframeRequest {
            packet_type: PACKET_TYPE_KEYFRAME_REQUEST,
            sender_id,
            target_id,
        }
    }

    /// Borrow the full wire representation in place without allocating.
    pub fn wire_bytes(&self) -> &[u8] {
        let total = std::mem::size_of::<Self>();
        // SAFETY: `Self` is `#[repr(C, packed)]` with no padding bytes and all
        // fields initialized.
        unsafe { std::slice::from_raw_parts(self as *const Self as *const u8, total) }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.wire_bytes().to_vec()
    }
}

impl UdpFecPacket {
    pub fn new(
        sender_id_str: &str,
        frame_id: u32,
        group_start: u16,
        group_count: u16,
        payload_size_xor: u16,
        xor_payload: &[u8; UDP_MAX_PAYLOAD],
    ) -> Self {
        let mut sender_id = [0u8; SENDER_ID_SIZE];
        fill_id(&mut sender_id, sender_id_str);

        UdpFecPacket {
            packet_type: PACKET_TYPE_FEC,
            sender_id,
            frame_id,
            group_start,
            group_count,
            payload_size_xor,
            payload: *xor_payload,
        }
    }

    /// This packet as the receive path's borrowed view.
    pub fn fragment(&self) -> FecFragment<'_> {
        FecFragment {
            sender_id: &self.sender_id,
            frame_id: { self.frame_id },
            group_start: { self.group_start },
            group_count: { self.group_count },
            payload_size_xor: { self.payload_size_xor },
            payload: &self.payload,
        }
    }

    /// Borrow the full wire representation in place without allocating.
    /// FEC payloads are always `UDP_MAX_PAYLOAD` (XOR of zero-padded payloads),
    /// so the wire form is the full struct size (1243 bytes).
    pub fn wire_bytes(&self) -> &[u8] {
        let total = std::mem::size_of::<Self>();
        // SAFETY: `Self` is `#[repr(C, packed)]` with no padding bytes and all
        // fields initialized.
        unsafe { std::slice::from_raw_parts(self as *const Self as *const u8, total) }
    }

    /// Serialize to compact bytes: header + actual max payload.
    /// FEC payloads are always UDP_MAX_PAYLOAD (XOR of zero-padded payloads),
    /// so the compact form is the full struct size.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.wire_bytes().to_vec()
    }
}

impl UdpNackPacket {
    pub fn new(sender_id_str: &str, target: &str, frame_id: u32, missing: &[u16]) -> Self {
        let mut sender_id = [0u8; SENDER_ID_SIZE];
        fill_id(&mut sender_id, sender_id_str);
        let mut target_id = [0u8; SENDER_ID_SIZE];
        fill_id(&mut target_id, target);

        let count = missing.len().min(NACK_MAX_ENTRIES);
        let mut missing_indices = [0u16; NACK_MAX_ENTRIES];
        missing_indices[..count].copy_from_slice(&missing[..count]);

        UdpNackPacket {
            packet_type: PACKET_TYPE_NACK,
            sender_id,
            target_id,
            frame_id,
            nack_count: count as u16,
            missing_indices,
        }
    }

    /// Borrow the full wire representation in place without allocating.
    pub fn wire_bytes(&self) -> &[u8] {
        let total = std::mem::size_of::<Self>();
        // SAFETY: `Self` is `#[repr(C, packed)]` with no padding bytes and all
        // fields initialized.
        unsafe { std::slice::from_raw_parts(self as *const Self as *const u8, total) }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.wire_bytes().to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_packet_roundtrip() {
        let data = b"hello video frame";
        let pkt = UdpVideoPacket::new("testuser", 42, 0, 3, true, data);
        let bytes = pkt.to_bytes();
        let decoded = UdpVideoPacket::from_bytes(&bytes).unwrap();
        // Copy fields from packed struct to avoid unaligned reference UB
        let ptype = decoded.packet_type;
        let fid = decoded.frame_id;
        let pidx = decoded.packet_index;
        let total = decoded.total_packets;
        let kf = decoded.is_keyframe();
        let codec = decoded.codec;
        let psize = decoded.payload_size;
        assert_eq!(ptype, PACKET_TYPE_VIDEO);
        assert_eq!(fid, 42);
        assert_eq!(pidx, 0);
        assert_eq!(total, 3);
        assert!(kf);
        assert_eq!(codec, CODEC_H264_HW);
        assert_eq!(psize, data.len() as u16);
        assert_eq!(decoded.payload_data(), data);
        assert_eq!(decoded.sender_id_str(), "testuser");
    }

    #[test]
    fn video_packet_size_matches_cpp() {
        // C++ struct: 1 + 32 + 4 + 2 + 2 + 2 + 1 + 1 + UDP_MAX_PAYLOAD
        // = 45 + UDP_MAX_PAYLOAD bytes. Server uses bytes_recvd for
        // relay so the actual wire size (header + payload_size) is what
        // matters per packet; this test guards against header drift.
        const VIDEO_HEADER_SIZE: usize = 45;
        assert_eq!(std::mem::size_of::<UdpVideoPacket>(), VIDEO_HEADER_SIZE + UDP_MAX_PAYLOAD);
    }

    #[test]
    fn video_packet_compact_serialization() {
        let data = b"hello video frame";
        let pkt = UdpVideoPacket::new("testuser", 42, 0, 3, true, data);
        let bytes = pkt.to_bytes();
        // Header (45 bytes) + payload (17 bytes) = 62 bytes, NOT 1445
        let header_size = std::mem::size_of::<UdpVideoPacket>() - UDP_MAX_PAYLOAD;
        assert_eq!(bytes.len(), header_size + data.len());
        // Should still round-trip correctly
        let decoded = UdpVideoPacket::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.payload_data(), data);
        assert_eq!(decoded.sender_id_str(), "testuser");
    }

    #[test]
    fn keyframe_request_roundtrip() {
        let req = UdpKeyframeRequest::new("viewer1", "streamer1");
        let bytes = req.to_bytes();
        assert_eq!(bytes[0], PACKET_TYPE_KEYFRAME_REQUEST);
        let sender = String::from_utf8_lossy(&bytes[1..8]).trim_matches('\0').to_string();
        assert_eq!(sender, "viewer1");
    }

    #[test]
    fn fec_packet_size_matches_cpp() {
        // C++ struct: 1 + 32 + 4 + 2 + 2 + 2 + UDP_MAX_PAYLOAD
        // = 43 + UDP_MAX_PAYLOAD bytes. FEC payload is always full
        // UDP_MAX_PAYLOAD (XOR of zero-padded packet payloads).
        const FEC_HEADER_SIZE: usize = 43;
        assert_eq!(std::mem::size_of::<UdpFecPacket>(), FEC_HEADER_SIZE + UDP_MAX_PAYLOAD);
    }

    #[test]
    fn fec_packet_roundtrip() {
        let mut xor_payload = [0u8; UDP_MAX_PAYLOAD];
        xor_payload[0] = 0xAB;
        xor_payload[1] = 0xCD;
        let pkt = UdpFecPacket::new("streamer1", 42, 0, 5, 1234, &xor_payload);
        let bytes = pkt.to_bytes();
        assert_eq!(bytes[0], PACKET_TYPE_FEC);
        assert_eq!(bytes.len(), std::mem::size_of::<UdpFecPacket>());
        // Verify sender_id at offset 1
        let sender = String::from_utf8_lossy(&bytes[1..10]).trim_matches('\0').to_string();
        assert_eq!(sender, "streamer1");
    }

    #[test]
    fn nack_packet_stores_missing_indices() {
        let missing = vec![2u16, 5, 7];
        let nack = UdpNackPacket::new("viewer1", "streamer1", 100, &missing);
        let count = nack.nack_count;
        let m0 = nack.missing_indices[0];
        let m1 = nack.missing_indices[1];
        let m2 = nack.missing_indices[2];
        assert_eq!(count, 3);
        assert_eq!(m0, 2);
        assert_eq!(m1, 5);
        assert_eq!(m2, 7);
    }

    #[test]
    fn from_bytes_clamps_lying_payload_size() {
        // A datagram whose header claims payload_size=65535 but only
        // carries 4 bytes. Before the clamp this survived parsing with
        // the lie intact and panicked payload_data()'s slice on the
        // recv thread — remotely triggerable by anything that can hit
        // the media port.
        let pkt = UdpVideoPacket::new("streamer1", 1, 0, 1, false, b"data");
        let mut raw = pkt.to_bytes();
        // payload_size lives at offset 41..43 (packed, little-endian):
        // type(1) + sender_id(32) + frame_id(4) + index(2) + total(2).
        raw[41] = 0xFF;
        raw[42] = 0xFF;

        let parsed = UdpVideoPacket::from_bytes(&raw).expect("parses");
        let ps = { parsed.payload_size };
        assert_eq!(ps, 4); // clamped to what actually arrived
        assert_eq!(parsed.payload_data(), b"data"); // and no panic
    }

    /// The receive loop's in-place views read exactly what the struct copies
    /// read, lying sizes and short datagrams included.
    #[test]
    fn fragment_views_match_the_struct_parsers() {
        let pkt = UdpVideoPacket::new_with_codec("4242", 0xA1B2_C3D4, 7, 9, true, 3, b"payload bytes");
        let mut cases = vec![pkt.to_bytes()];
        // payload_size lies high (clamped to what arrived) and above the cap.
        let mut lying = pkt.to_bytes();
        lying[41] = 0xFF;
        lying[42] = 0x00;
        cases.push(lying.clone());
        lying.extend(std::iter::repeat_n(0xEE, 2000));
        cases.push(lying);
        cases.push(pkt.to_bytes()[..VIDEO_HEADER_SIZE].to_vec());
        for bytes in &cases {
            let a = UdpVideoPacket::from_bytes(bytes).unwrap();
            let b = VideoFragment::parse(bytes).unwrap();
            let f = a.fragment();
            for v in [b, f] {
                assert_eq!(v.sender_id, &a.sender_id);
                assert_eq!(v.frame_id, { a.frame_id });
                assert_eq!(v.packet_index, { a.packet_index });
                assert_eq!(v.total_packets, { a.total_packets });
                assert_eq!(v.is_keyframe, a.is_keyframe());
                assert_eq!(v.codec, a.codec);
                assert_eq!(v.payload, a.payload_data());
            }
        }
        assert!(VideoFragment::parse(&cases[0][..VIDEO_HEADER_SIZE - 1]).is_none());

        let mut xor = [0u8; UDP_MAX_PAYLOAD];
        xor[0] = 0xAB;
        xor[UDP_MAX_PAYLOAD - 1] = 0xCD;
        let fec = UdpFecPacket::new("4242", 42, 5, 5, 1234, &xor);
        let bytes = fec.to_bytes();
        let v = FecFragment::parse(&bytes).unwrap();
        assert_eq!(v.sender_id, &fec.sender_id);
        assert_eq!((v.frame_id, v.group_start, v.group_count, v.payload_size_xor), (42, 5, 5, 1234));
        assert_eq!(v.payload, &xor);
        let f = fec.fragment();
        assert_eq!((f.frame_id, f.group_start, f.group_count, f.payload_size_xor), (42, 5, 5, 1234));
        assert!(FecFragment::parse(&bytes[..bytes.len() - 1]).is_none());
    }

    #[test]
    fn sender_id_matches_is_alloc_free_equivalent() {
        let pkt = UdpVideoPacket::new("alice", 1, 0, 1, false, b"x");
        assert!(pkt.sender_id_matches("alice"));
        assert!(!pkt.sender_id_matches("alicia"));
        assert!(!pkt.sender_id_matches("ali"));
        assert!(!pkt.sender_id_matches(""));
        assert_eq!(pkt.sender_id_str(), "alice");
    }

    #[test]
    fn written_video_datagrams_match_the_struct() {
        let mut seed = 0x5EED_CAFE_1234_5678u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            seed
        };
        let senders = [
            "",
            "7",
            "streamer-4242",
            "0123456789abcdef0123456789abcdef",
            "0123456789abcdef0123456789abcdef_extra",
        ];
        let lens = [0usize, 1, 17, 513, UDP_MAX_PAYLOAD, UDP_MAX_PAYLOAD + 77];
        for (case, (&sender, &len)) in senders.iter().zip(lens.iter().cycle()).enumerate() {
            let ptype = if case % 2 == 0 { PACKET_TYPE_VIDEO } else { 9 };
            let frame_id = (next() >> 32) as u32;
            let packet_index = (next() >> 48) as u16;
            let total = ((next() >> 48) as u16).max(1);
            let keyframe = case % 3 == 0;
            let codec = (case % 5) as u8;
            let chunk: Vec<u8> = (0..len).map(|_| (next() >> 56) as u8).collect();

            let mut pkt = UdpVideoPacket::new_with_codec(
                sender,
                frame_id,
                packet_index,
                total,
                keyframe,
                codec,
                &chunk,
            );
            pkt.packet_type = ptype;

            let mut sender_wire = [0u8; SENDER_ID_SIZE];
            fill_id(&mut sender_wire, sender);
            let mut out = [0xAAu8; VIDEO_DATAGRAM_MAX];
            let n = write_video_datagram(
                &mut out,
                ptype,
                &sender_wire,
                frame_id,
                packet_index,
                total,
                keyframe,
                codec,
                &chunk,
            );
            assert_eq!(&out[..n], pkt.wire_bytes(), "case {case} (len={len})");
        }
    }

    #[test]
    fn nack_fragment_reads_what_viewers_send_and_the_relay_relays() {
        assert_eq!(NACK_HEADER_SIZE, 71);
        assert_eq!(std::mem::size_of::<UdpNackPacket>(), 199);

        // Full 199-byte packet as a viewer sends it.
        let pkt = UdpNackPacket::new("viewer1", "streamer1", 0x1234_5678, &[2, 5, 19, 63]);
        let full = pkt.wire_bytes();
        assert_eq!(full.len(), 199);
        assert_eq!(full, pkt.to_bytes().as_slice());
        let parsed = NackFragment::parse(full).expect("199-byte NACK parses");
        assert_eq!(parsed.frame_id, 0x1234_5678);
        assert_eq!(parsed.iter().collect::<Vec<_>>(), vec![2, 5, 19, 63]);

        // As the community relay forwards it: sender_id zeroed.
        let mut relayed = full.to_vec();
        relayed[1..1 + SENDER_ID_SIZE].fill(0);
        let parsed = NackFragment::parse(&relayed).expect("relayed NACK parses");
        assert_eq!(parsed.frame_id, 0x1234_5678);
        assert_eq!(parsed.iter().collect::<Vec<_>>(), vec![2, 5, 19, 63]);

        // Relay minimum 71 bytes (header only): parses to nothing even if count claims > 0.
        let header_only = &relayed[..NACK_HEADER_SIZE];
        let parsed = NackFragment::parse(header_only).expect("71-byte header parses");
        assert_eq!(parsed.frame_id, 0x1234_5678);
        assert_eq!(parsed.iter().next(), None);

        // Under 71 bytes: None.
        assert!(NackFragment::parse(&relayed[..NACK_HEADER_SIZE - 1]).is_none());
        assert!(NackFragment::parse(&[]).is_none());

        // Lying count above NACK_MAX_ENTRIES clamped to 64 on a full packet.
        let mut lying = relayed.clone();
        lying[69..71].copy_from_slice(&u16::MAX.to_le_bytes());
        let parsed = NackFragment::parse(&lying).expect("lying count clamped");
        assert_eq!(parsed.iter().count(), NACK_MAX_ENTRIES);

        // Lying count above available bytes in a short relayed packet (71 + 5 bytes -> 2 indices).
        let short_lying = &lying[..NACK_HEADER_SIZE + 5];
        let parsed = NackFragment::parse(short_lying).expect("short lying clamped");
        assert_eq!(parsed.iter().collect::<Vec<_>>(), vec![2, 5]);
    }

    #[test]
    fn inject_keyframe_encoder_tag_places_metadata_per_codec_spec() {
        let mut out = Vec::new();
        // H.264 Annex B: SPS + PPS + IDR -> SEI inserted right before IDR.
        let h264 = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E,
            0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80,
            0, 0, 0, 1, 0x65, 0x88, 0x84,
        ];
        assert!(inject_keyframe_encoder_tag(CODEC_H264_HW, false, EncoderWireTag::Nvenc, &h264, &mut out));
        assert_eq!(out.len(), h264.len() + 25);
        assert_eq!(&out[..16], &h264[..16]);
        assert_eq!(&out[16..23], &[0, 0, 0, 1, 0x06, 0x05, 0x11]);
        assert_eq!(&out[23..39], &ENCODER_TAG_UUID);
        assert_eq!(out[39], EncoderWireTag::Nvenc as u8);
        assert_eq!(out[40], 0x80);
        assert_eq!(&out[41..], &h264[16..]);

        // HEVC Annex B: Suffix SEI appended with 4-byte start code.
        let hevc = [0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x01];
        assert!(inject_keyframe_encoder_tag(CODEC_H265, false, EncoderWireTag::Qsv, &hevc, &mut out));
        assert_eq!(out.len(), hevc.len() + 26);
        assert_eq!(&out[..hevc.len()], &hevc);
        assert_eq!(&out[hevc.len()..hevc.len() + 8], &[0, 0, 0, 1, 0x50, 0x01, 0x05, 0x11]);
        assert_eq!(out[out.len() - 2], EncoderWireTag::Qsv as u8);
        assert_eq!(out[out.len() - 1], 0x80);

        // HEVC HVCC (Linux): Suffix SEI appended with 4-byte BE length 22 (0x16).
        let hevc_lp = [0, 0, 0, 4, 0x26, 0x01, 0xAF, 0x01];
        assert!(inject_keyframe_encoder_tag(CODEC_H265, true, EncoderWireTag::Vaapi, &hevc_lp, &mut out));
        assert_eq!(&out[hevc_lp.len()..hevc_lp.len() + 4], &22u32.to_be_bytes());
        assert_eq!(out[out.len() - 2], EncoderWireTag::Vaapi as u8);

        // AV1: TD + SEQ_HDR + size-less FRAME -> OBU_METADATA inserted right after SEQ_HDR.
        let av1 = [0x12, 0x00, 0x0A, 0x03, 1, 2, 3, 0x30, 9, 9];
        assert!(inject_keyframe_encoder_tag(CODEC_AV1, false, EncoderWireTag::SoftwareSvtAv1, &av1, &mut out));
        assert_eq!(out.len(), av1.len() + 22);
        assert_eq!(&out[..7], &av1[..7]);
        assert_eq!(&out[7..11], &[0x2A, 0x14, 0x04, 0xB5]);
        assert_eq!(&out[11..27], &ENCODER_TAG_UUID);
        assert_eq!(out[27], EncoderWireTag::SoftwareSvtAv1 as u8);
        assert_eq!(out[28], 0x80);
        assert_eq!(&out[29..], &av1[7..]);
    }
}
