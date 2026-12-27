#pragma once
#include <cstdint>
#include <cstddef>

namespace chatproj {

// Sender ID size: 32 bytes. Upstream it carries the connection's UDP key;
// the relay stamps the sender's uid in decimal before forwarding.
// The community server maps tokens→sessions separately, so full JWTs are not
// needed in every UDP packet.  This saves 224 bytes/packet vs the old 256.
constexpr uint16_t SENDER_ID_SIZE = 32;

// Max payload per UDP packet — audio, video and FEC alike. Mirrors the
// Electron client (native/src/media/packet.rs MAX_PAYLOAD_SIZE and
// video_packet.rs UDP_MAX_PAYLOAD): 1200 keeps the largest datagram
// (UdpVideoPacket = 45 + 1200 = 1245 bytes) under the PPPoE / VPN / tunnel
// MTUs that shrink the classic 1472-byte budget, and leaves room for the
// 25-byte sealed envelope of P2P DM calls (1270 B). Audio can't exceed it:
// the client's Opus output buffer is one byte smaller than this cap (Opus
// fits the frame to its buffer) and bitrates are clamped to 320 kbps on
// both ends (~800 B per 20 ms frame). Was 1400 through 0.7.8 — the client
// had chunked video at 1200 since 0.5.4, so the C++ structs over-allocated.
constexpr uint16_t UDP_MAX_PAYLOAD = 1200;

#pragma pack(push, 1) // Force 1-byte alignment to prevent padding issues across architectures

enum UdpPacketType : uint8_t {
    AUDIO = 0,
    VIDEO = 1,
    KEYFRAME_REQUEST = 2,
    NACK = 3,
    FEC = 4,
    PING = 5,
    STREAM_AUDIO = 6,
    // MLS-encrypted voice channels (2026-09-03): same headers as the plain
    // twins, payload sealed per sender under the channel's epoch keys. The
    // relay treats 7 like AUDIO, 8 like STREAM_AUDIO, 9 like VIDEO; FEC over
    // sealed chunks keeps type 4. A client that predates these drops them
    // (unknown type) rather than feeding ciphertext to a decoder.
    AUDIO_SEALED = 7,
    STREAM_AUDIO_SEALED = 8,
    VIDEO_SEALED = 9,
    // Return-routability (review S11). The relay never binds or moves a
    // session's endpoint because a keyed datagram came from somewhere new
    // — the source address is unauthenticated, so that let a member point
    // the whole channel's audio and every watched stream at any victim.
    // A keyed datagram from an address that isn't the bound one gets a
    // BIND_CHALLENGE sent there instead; only a BIND_ECHO from that same
    // address carrying the cookie binds it (QUIC's PATH_CHALLENGE idea).
    BIND_CHALLENGE = 10,
    BIND_ECHO = 11,
    // Remote game takeover input (docs/superpowers/specs/2026-12-13-remote-game-takeover-design.md).
    // REMOTE_INPUT rides inside P2P DM MediaSocket::Sealed; REMOTE_INPUT_SEALED
    // carries an MLS-sealed payload over the community media UDP relay.
    REMOTE_INPUT = 12,
    REMOTE_INPUT_SEALED = 13,
    // 14 = ANNOTATION, 15 = ANNOTATION_ACK (P2P DM call MediaSocket::Sealed only)
    // Voice whispers: same header as AUDIO / AUDIO_SEALED, relayed strictly to
    // sessions whose uid is in the sender's whisper_targets_ list and never
    // recorded into the shared channel DVR ring.
    WHISPER_AUDIO = 16,
    WHISPER_AUDIO_SEALED = 17
};

// Random cookie: 8 bytes, as QUIC's PATH_CHALLENGE. An off-path guesser
// gets one 2^-64 try per datagram. Each new candidate address draws a fresh
// one, lives 10 s and is single-use (src/community/udp_path.hpp).
constexpr uint16_t UDP_BIND_COOKIE_SIZE = 8;

// Max missing packet indices per NACK — keeps packet under MTU
constexpr uint16_t NACK_MAX_ENTRIES = 64;

// VideoCodec wire values are owned by proto/messages.proto (chatproj::VideoCodec).
// UdpVideoPacket.codec stays a plain uint8_t for fixed packet layout — cast
// to/from chatproj::VideoCodec at the boundaries that actually need names.
//   0 = CODEC_UNKNOWN (legacy VP9 slot, retired)
//   1 = CODEC_H264_HW (hardware H.264, preserves existing wire value)
//   2 = CODEC_H264_SW (x264)
//   3 = CODEC_H265
//   4 = CODEC_AV1

// Max payload per remote game takeover input datagram (compact state snapshot
// + 28-byte MLS envelope stays well under this cap).
constexpr uint16_t REMOTE_INPUT_MAX_PAYLOAD = 256;

// Viewer → streamer remote game takeover input datagram on the media UDP socket.
// Upstream sender_id carries the requester's UDP key; the community relay
// authenticates it, verifies same voice channel, and overwrites sender_id with
// the sender's decimal uid before forwarding to target_id.
struct UdpRemoteInputPacket {
    uint8_t  packet_type;                         // REMOTE_INPUT (12) or REMOTE_INPUT_SEALED (13)
    char     sender_id[SENDER_ID_SIZE];           // UDP key upstream; sender decimal uid downstream
    char     target_id[SENDER_ID_SIZE];           // Streamer's uid, decimal, NUL-padded
    uint16_t sequence;                            // Wrapping sequence number
    uint16_t payload_size;                        // <= REMOTE_INPUT_MAX_PAYLOAD
    uint8_t  payload[REMOTE_INPUT_MAX_PAYLOAD];
};

// Sent by a viewer to request the streamer to emit a keyframe immediately (PLI)
struct UdpKeyframeRequest {
    uint8_t packet_type;                    // Should be UdpPacketType::KEYFRAME_REQUEST
    char sender_id[SENDER_ID_SIZE];         // UDP key of the requester (zeroed when relayed)
    char target_id[SENDER_ID_SIZE];         // Streamer's uid, decimal, NUL-padded
};

struct UdpAudioPacket {
    uint8_t packet_type;                // Should be UdpPacketType::AUDIO
    char sender_id[SENDER_ID_SIZE];     // UDP key upstream; the sender's uid (decimal) downstream
    uint16_t sequence;                  // Sequence number to drop out-of-order packets
    uint16_t payload_size;              // Exact size of the compressed audio data
    uint8_t payload[UDP_MAX_PAYLOAD];
};

// Sent by a viewer to request retransmission of specific missing video packets
struct UdpNackPacket {
    uint8_t packet_type;                    // Should be UdpPacketType::NACK
    char sender_id[SENDER_ID_SIZE];         // UDP key of the requester (zeroed when relayed)
    char target_id[SENDER_ID_SIZE];         // Streamer's uid, decimal, NUL-padded
    uint32_t frame_id;                      // Frame containing missing packets
    uint16_t nack_count;                    // Number of entries in missing_indices
    uint16_t missing_indices[NACK_MAX_ENTRIES]; // Indices of missing packets
};

// XOR-based Forward Error Correction — 1 FEC packet per group of data packets.
// If exactly 1 packet in the group is lost, the receiver can reconstruct it
// by XOR-ing the FEC payload with all other received packets in the group.
constexpr uint16_t FEC_GROUP_SIZE = 5;

struct UdpFecPacket {
    uint8_t packet_type;                // Should be UdpPacketType::FEC
    char sender_id[SENDER_ID_SIZE];     // Same as video packets
    uint32_t frame_id;                  // Which frame this FEC covers
    uint16_t group_start;               // First packet_index in the group
    uint16_t group_count;               // Number of data packets in this FEC group
    uint16_t payload_size_xor;          // XOR of all payload_sizes in the group
    uint8_t payload[UDP_MAX_PAYLOAD];   // XOR of all payloads (zero-padded to UDP_MAX_PAYLOAD)
};

struct UdpVideoPacket {
    uint8_t packet_type;                // Should be UdpPacketType::VIDEO
    char sender_id[SENDER_ID_SIZE];     // UDP key upstream; the sender's uid (decimal) downstream
    uint32_t frame_id;                  // Frame number
    uint16_t packet_index;              // Index of this packet within the frame
    uint16_t total_packets;             // Total packets for this frame
    uint16_t payload_size;              // Size of the video chunk
    uint8_t is_keyframe;                // Non-zero if this chunk belongs to a keyframe
    uint8_t codec;                      // VideoCodec: see enum above
    uint8_t payload[UDP_MAX_PAYLOAD];
};

// Relay → client, to a source that sent a keyed datagram but isn't the
// session's bound endpoint on that socket. Same size as the echo, so a
// client never answers with more bytes than it was sent (and the relay
// only challenges in reply to a datagram at least this big).
struct UdpBindChallenge {
    uint8_t packet_type;                    // BIND_CHALLENGE
    char sender_id[SENDER_ID_SIZE];         // all zero; the client writes its UDP key here
    uint8_t cookie[UDP_BIND_COOKIE_SIZE];   // random, per candidate address
};

// Client → relay, from the same socket: the challenge with the type
// flipped and the session's UDP key in sender_id. Binds that endpoint
// when it comes from the challenged address with the live cookie.
struct UdpBindEcho {
    uint8_t packet_type;                    // BIND_ECHO
    char sender_id[SENDER_ID_SIZE];         // UDP key of the session
    uint8_t cookie[UDP_BIND_COOKIE_SIZE];   // copied from the challenge
};
#pragma pack(pop)

static_assert(sizeof(UdpBindChallenge) == 1 + SENDER_ID_SIZE + UDP_BIND_COOKIE_SIZE,
              "41-byte bind challenge (native/src/media/packet.rs BIND_PACKET_SIZE)");
static_assert(sizeof(UdpBindEcho) == sizeof(UdpBindChallenge),
              "the echo must never be bigger than the challenge");

// Largest datagram any client can send (the video struct: its header is
// the biggest) — sizes the relay's receive buffers so no packet type is
// ever truncated by receive_from.
constexpr std::size_t UDP_MAX_DATAGRAM =
    sizeof(UdpAudioPacket) > sizeof(UdpVideoPacket)
        ? (sizeof(UdpAudioPacket) > sizeof(UdpFecPacket) ? sizeof(UdpAudioPacket)
                                                          : sizeof(UdpFecPacket))
        : (sizeof(UdpVideoPacket) > sizeof(UdpFecPacket) ? sizeof(UdpVideoPacket)
                                                          : sizeof(UdpFecPacket));

}