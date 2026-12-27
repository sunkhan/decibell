#pragma once
// Zero-knowledge server-side rolling DVR for MLS-encrypted community streams.
// See docs/superpowers/specs/2026-12-25-server-side-clipping-design.md.
//
// Design invariants:
// - The Boost.Asio io_context thread NEVER blocks on DVR writes or disk I/O.
//   Incoming UDP datagrams are pushed into a bounded non-blocking queue
//   (drop-on-full) and drained by one dedicated worker thread.
// - Raw MLS-encrypted UDP datagrams (VIDEO_SEALED, FEC, STREAM_AUDIO_SEALED,
//   AUDIO_SEALED) are buffered verbatim; the server never holds any MLS key.
// - Users who opted out (`clip_opt_out == true`) NEVER have their voice
//   packets buffered, and toggling opt-out mid-session retroactively purges
//   all of their already-buffered voice packets across every ring/segment.
// - Frozen clips are written in the compact `.dcdvr` format:
//     Header:  8 bytes magic "DCDVR1\0\0"
//     Records: [ts_us: i64 LE][pkt_type: u8][sender_uid: i64 LE][len: u16 LE][raw: len bytes]

#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <deque>
#include <filesystem>
#include <fstream>
#include <functional>
#include <iostream>
#include <map>
#include <mutex>
#include <string>
#include <system_error>
#include <thread>
#include <unordered_map>
#include <unordered_set>
#include <utility>
#include <vector>

#include "../common/udp_packet.hpp"

namespace chatproj {

struct ClipDvrConfig {
    int32_t dvr_mode = 1;                 // 0 = Off, 1 = RAM (default), 2 = Disk
    int32_t max_clippable_streams = 4;    // 0 = unlimited
    int32_t max_duration_secs = 60;       // [15, 60]
    int32_t dvr_buffer_cap_mb = 512;      // [64, 16384]
};

struct ClipRegisterResult {
    bool clippable = false;
    bool limit_hit = false;
    int32_t max_clippable_streams = 0;
    int32_t active_clippable_streams = 0;
};

struct ClipFreezeResult {
    bool ok = false;
    std::string error;
    int32_t duration_ms = 0;
    int64_t size_bytes = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    int32_t codec = 1;
    std::string source_app;
};

class ClipDvrManager {
public:
    static constexpr const char kMagic[8] = {'D', 'C', 'D', 'V', 'R', '1', '\0', '\0'};
    static constexpr uint8_t kPktTypeAnnotationSealed = 22; // 0x16: MLS-sealed STREAM_ANNOTATION record
    static constexpr size_t kMaxQueueItems = 16384;
    static constexpr size_t kMaxQueueBytes = 24 * 1024 * 1024;
    static constexpr size_t kMaxDatagramBytes = 1400;
    static constexpr size_t kMaxAnnotationBytes = 16400;
    static constexpr size_t kMaxAnnotationHistory = 2048;
    static constexpr int64_t kMaxAnnotationBytesPerStream = 512 * 1024;
    static constexpr int64_t kAnnotationRetentionUs = 10LL * 60 * 1'000'000LL;
    static constexpr int64_t kSegmentDurationUs = 2'000'000; // 2s segments in Disk mode

    explicit ClipDvrManager(std::string temp_root)
        : temp_root_(std::move(temp_root)) {
        if (!temp_root_.empty()) {
            std::error_code ec;
            std::filesystem::create_directories(temp_root_, ec);
        }
        worker_ = std::thread([this]() { worker_loop_(); });
    }

    ~ClipDvrManager() {
        stop();
    }

    ClipDvrManager(const ClipDvrManager&) = delete;
    ClipDvrManager& operator=(const ClipDvrManager&) = delete;

    void stop() {
        bool expected = false;
        if (!stopped_.compare_exchange_strong(expected, true)) return;
        {
            std::lock_guard<std::mutex> lock(queue_mu_);
            queue_cv_.notify_all();
        }
        if (worker_.joinable()) worker_.join();
        // Clean up any temporary disk DVR segments on shutdown.
        if (!temp_root_.empty()) {
            std::error_code ec;
            std::filesystem::remove_all(temp_root_, ec);
        }
    }

    void update_config(const ClipDvrConfig& cfg) {
        {
            std::lock_guard<std::mutex> lock(state_mu_);
            cfg_ = cfg;
            dvr_mode_atomic_.store(cfg.dvr_mode, std::memory_order_relaxed);
            if (cfg.dvr_mode == 0) {
                // Turning DVR off releases all active stream buffers immediately.
                clear_all_disk_segments_locked_();
                streams_.clear();
                voice_rings_.clear();
                total_ram_bytes_ = 0;
                total_disk_bytes_ = 0;
                sync_active_keys_locked_();
            } else {
                // Evict excess buffers if duration or cap shrank.
                const int64_t now = now_us_();
                prune_all_locked_(now);
            }
        }
    }

    ClipDvrConfig config() const {
        std::lock_guard<std::mutex> lock(state_mu_);
        return cfg_;
    }

    // Called from io_context when a stream starts. Allocates a clippable slot if
    // DVR is enabled, streamer allows clipping, and max_clippable_streams has room.
    ClipRegisterResult register_stream(const std::string& channel_id,
                                       int64_t streamer_uid,
                                       bool allow_clipping,
                                       int32_t codec,
                                       uint32_t width,
                                       uint32_t height,
                                       std::string source_app = {}) {
        std::lock_guard<std::mutex> lock(state_mu_);
        ClipRegisterResult res;
        res.max_clippable_streams = cfg_.max_clippable_streams;
        res.active_clippable_streams = static_cast<int32_t>(streams_.size());

        const StreamKey key{channel_id, streamer_uid};
        // Remove any stale entry for the same streamer in this channel first.
        auto existing = streams_.find(key);
        if (existing != streams_.end()) {
            erase_stream_locked_(existing);
            sync_active_keys_locked_();
            res.active_clippable_streams = static_cast<int32_t>(streams_.size());
        }

        if (cfg_.dvr_mode == 0 || !allow_clipping) {
            return res;
        }
        if (cfg_.max_clippable_streams > 0 &&
            static_cast<int32_t>(streams_.size()) >= cfg_.max_clippable_streams) {
            res.limit_hit = true;
            return res;
        }

        StreamRing ring;
        ring.channel_id = channel_id;
        ring.streamer_uid = streamer_uid;
        ring.codec = codec;
        ring.width = width;
        ring.height = height;
        ring.source_app = std::move(source_app);
        if (cfg_.dvr_mode == 2 && !temp_root_.empty()) {
            ring.disk_dir = make_stream_dir_(channel_id, streamer_uid);
            std::error_code ec;
            std::filesystem::create_directories(ring.disk_dir, ec);
        }
        streams_.emplace(key, std::move(ring));
        // Ensure a voice ring exists for this channel.
        if (voice_rings_.find(channel_id) == voice_rings_.end()) {
            VoiceRing vr;
            vr.channel_id = channel_id;
            if (cfg_.dvr_mode == 2 && !temp_root_.empty()) {
                vr.disk_dir = make_voice_dir_(channel_id);
                std::error_code ec;
                std::filesystem::create_directories(vr.disk_dir, ec);
            }
            voice_rings_.emplace(channel_id, std::move(vr));
        }
        sync_active_keys_locked_();
        res.clippable = true;
        res.active_clippable_streams = static_cast<int32_t>(streams_.size());
        return res;
    }

    void update_stream_meta(const std::string& channel_id,
                            int64_t streamer_uid,
                            int32_t codec,
                            uint32_t width,
                            uint32_t height) {
        std::lock_guard<std::mutex> lock(state_mu_);
        auto it = streams_.find(StreamKey{channel_id, streamer_uid});
        if (it == streams_.end()) return;
        it->second.codec = codec;
        if (width > 0) it->second.width = width;
        if (height > 0) it->second.height = height;
    }

    void unregister_stream(const std::string& channel_id, int64_t streamer_uid) {
        std::lock_guard<std::mutex> lock(state_mu_);
        auto it = streams_.find(StreamKey{channel_id, streamer_uid});
        if (it != streams_.end()) {
            erase_stream_locked_(it);
            // If no clippable streams remain in this channel, drop its voice ring too.
            bool any_in_channel = false;
            for (const auto& [k, _] : streams_) {
                if (k.channel_id == channel_id) { any_in_channel = true; break; }
            }
            if (!any_in_channel) {
                auto vit = voice_rings_.find(channel_id);
                if (vit != voice_rings_.end()) {
                    erase_voice_ring_locked_(vit);
                }
            }
            sync_active_keys_locked_();
        }
    }

    bool is_stream_clippable(const std::string& channel_id, int64_t streamer_uid) const {
        if (dvr_mode_atomic_.load(std::memory_order_relaxed) == 0 ||
            active_stream_count_.load(std::memory_order_relaxed) == 0) {
            return false;
        }
        std::lock_guard<std::mutex> lock(state_mu_);
        return streams_.find(StreamKey{channel_id, streamer_uid}) != streams_.end();
    }

    // Strict voice privacy opt-out. When `opt_out == true`, the user's voice
    // packets are never buffered AND any previously buffered voice packets from
    // this uid are immediately purged from RAM rings and disk segments.
    void set_user_opt_out(int64_t uid, bool opt_out) {
        if (uid <= 0) return;
        {
            std::lock_guard<std::mutex> lock(opt_out_mu_);
            if (opt_out) opted_out_uids_.insert(uid);
            else opted_out_uids_.erase(uid);
        }
        if (opt_out) {
            std::lock_guard<std::mutex> lock(state_mu_);
            for (auto& [_, vr] : voice_rings_) {
                purge_uid_from_voice_ring_locked_(vr, uid);
            }
        }
    }

    bool is_user_opted_out(int64_t uid) const {
        std::lock_guard<std::mutex> lock(opt_out_mu_);
        return opted_out_uids_.count(uid) > 0;
    }

    // ---- Non-blocking hot-path ingress (called from io_context UDP relay) ----

    void enqueue_video(const std::string& channel_id,
                       int64_t streamer_uid,
                       uint8_t pkt_type,
                       bool is_keyframe,
                       const char* data,
                       size_t len) {
        if (dvr_mode_atomic_.load(std::memory_order_relaxed) == 0 ||
            active_stream_count_.load(std::memory_order_relaxed) == 0 ||
            len == 0 || len > kMaxDatagramBytes) {
            return;
        }
        if (!is_stream_active_fast_(channel_id, streamer_uid)) return;
        enqueue_item_(QueueKind::Video, channel_id, streamer_uid, streamer_uid, pkt_type, is_keyframe, data, len);
    }

    void enqueue_stream_audio(const std::string& channel_id,
                              int64_t streamer_uid,
                              uint8_t pkt_type,
                              const char* data,
                              size_t len) {
        if (dvr_mode_atomic_.load(std::memory_order_relaxed) == 0 ||
            active_stream_count_.load(std::memory_order_relaxed) == 0 ||
            len == 0 || len > kMaxDatagramBytes) {
            return;
        }
        if (!is_stream_active_fast_(channel_id, streamer_uid)) return;
        enqueue_item_(QueueKind::StreamAudio, channel_id, streamer_uid, streamer_uid, pkt_type, false, data, len);
    }

    void enqueue_voice_audio(const std::string& channel_id,
                             int64_t speaker_uid,
                             uint8_t pkt_type,
                             const char* data,
                             size_t len) {
        if (dvr_mode_atomic_.load(std::memory_order_relaxed) == 0 ||
            active_stream_count_.load(std::memory_order_relaxed) == 0 ||
            len == 0 || len > kMaxDatagramBytes) {
            return;
        }
        if (!is_voice_channel_active_fast_(channel_id)) return;
        if (is_user_opted_out(speaker_uid)) return;
        enqueue_item_(QueueKind::VoiceAudio, channel_id, speaker_uid, speaker_uid, pkt_type, false, data, len);
    }

    // Zero-knowledge ingress for MLS-sealed broadcast STREAM_ANNOTATION payloads.
    // Raw record format: [target_uid: i64 LE][seq: u64 LE][sealed_payload...]
    void enqueue_annotation(const std::string& channel_id,
                            int64_t streamer_uid,
                            int64_t sender_uid,
                            int64_t target_uid,
                            uint64_t seq,
                            const std::string& sealed_payload) {
        if (dvr_mode_atomic_.load(std::memory_order_relaxed) == 0 ||
            active_stream_count_.load(std::memory_order_relaxed) == 0 ||
            streamer_uid <= 0 || sender_uid <= 0 ||
            sealed_payload.empty() || sealed_payload.size() + 16 > kMaxAnnotationBytes) {
            return;
        }
        if (!is_stream_active_fast_(channel_id, streamer_uid)) return;
        std::vector<uint8_t> framed(16 + sealed_payload.size());
        write_i64_le_(framed.data() + 0, target_uid);
        write_i64_le_(framed.data() + 8, static_cast<int64_t>(seq));
        std::memcpy(framed.data() + 16, sealed_payload.data(), sealed_payload.size());
        enqueue_item_(QueueKind::Annotation,
                      channel_id,
                      streamer_uid,
                      sender_uid,
                      kPktTypeAnnotationSealed,
                      false,
                      reinterpret_cast<const char*>(framed.data()),
                      framed.size());
    }

    // Freeze the last `requested_duration_secs` (0 = server max) of the target
    // stream + non-opted-out channel voice audio into `out_path` (`.dcdvr`).
    // Runs on a worker or caller thread; writes to `out_path + ".tmp"` and
    // atomically renames.
    ClipFreezeResult freeze_clip(const std::string& channel_id,
                                 int64_t streamer_uid,
                                 int32_t requested_duration_secs,
                                 const std::string& out_path) {
        ClipFreezeResult res;
        // First snapshot opted-out UIDs so even if a packet raced in right
        // before opt-out took effect, it is strictly excluded from the file.
        std::unordered_set<int64_t> opted_out_snapshot;
        {
            std::lock_guard<std::mutex> lock(opt_out_mu_);
            opted_out_snapshot = opted_out_uids_;
        }

        // Snapshot packets under state_mu_ so we release the lock before disk I/O
        // of the final `.dcdvr` file whenever possible.
        std::vector<DvrPacket> stream_pkts;
        std::vector<DvrPacket> voice_pkts;
        std::vector<DvrPacket> ann_pkts;
        std::vector<std::string> stream_seg_files;
        std::vector<std::string> voice_seg_files;
        int32_t dvr_mode = 0;
        int32_t dur_secs = 60;
        int64_t now_us = now_us_();

        {
            std::lock_guard<std::mutex> lock(state_mu_);
            dvr_mode = cfg_.dvr_mode;
            if (dvr_mode == 0) {
                res.error = "Server-side clipping is disabled on this server.";
                return res;
            }
            dur_secs = requested_duration_secs > 0
                ? std::clamp(requested_duration_secs, 5, cfg_.max_duration_secs)
                : cfg_.max_duration_secs;

            auto sit = streams_.find(StreamKey{channel_id, streamer_uid});
            if (sit == streams_.end()) {
                res.error = "This stream is not currently being buffered for clips.";
                return res;
            }
            auto& sr = sit->second;
            res.width = sr.width;
            res.height = sr.height;
            res.codec = sr.codec;
            res.source_app = sr.source_app;
            ann_pkts.assign(sr.ann_packets.begin(), sr.ann_packets.end());

            if (dvr_mode == 1) {
                stream_pkts.assign(sr.ram_packets.begin(), sr.ram_packets.end());
                auto vit = voice_rings_.find(channel_id);
                if (vit != voice_rings_.end()) {
                    voice_pkts.reserve(vit->second.ram_packets.size());
                    for (const auto& vp : vit->second.ram_packets) {
                        if (opted_out_snapshot.count(vp.sender_uid) == 0) {
                            voice_pkts.push_back(vp);
                        }
                    }
                }
            } else if (dvr_mode == 2) {
                flush_stream_segment_locked_(sr);
                for (const auto& seg : sr.segments) {
                    stream_seg_files.push_back(seg.path);
                }
                auto vit = voice_rings_.find(channel_id);
                if (vit != voice_rings_.end()) {
                    flush_voice_segment_locked_(vit->second);
                    for (const auto& seg : vit->second.segments) {
                        voice_seg_files.push_back(seg.path);
                    }
                }
            }
        }

        // In Disk mode, load segments outside state_mu_.
        if (dvr_mode == 2) {
            for (const auto& path : stream_seg_files) {
                read_segment_file_(path, stream_pkts, nullptr);
            }
            for (const auto& path : voice_seg_files) {
                read_segment_file_(path, voice_pkts, &opted_out_snapshot);
            }
        }

        if (stream_pkts.empty()) {
            res.error = "No stream video has been buffered yet. Try again in a moment.";
            return res;
        }

        // Determine clip window [start_us, end_us].
        const int64_t end_us = stream_pkts.back().ts_us > 0 ? stream_pkts.back().ts_us : now_us;
        const int64_t target_start_us = end_us - static_cast<int64_t>(dur_secs) * 1'000'000LL;
        const int64_t grace_start_us = target_start_us - 8'000'000LL; // allow up to 8s earlier IDR

        // Find the best IDR keyframe starting point:
        // 1. Prefer the latest keyframe <= target_start_us (within grace_start_us) so we capture the full requested window.
        // 2. Otherwise use the earliest keyframe >= target_start_us.
        // 3. Otherwise fall back to the earliest buffered packet.
        size_t start_idx = stream_pkts.size();
        for (size_t i = 0; i < stream_pkts.size(); ++i) {
            const auto& p = stream_pkts[i];
            if (p.is_keyframe && p.ts_us >= grace_start_us && p.ts_us <= target_start_us) {
                start_idx = i;
            }
        }
        if (start_idx == stream_pkts.size()) {
            for (size_t i = 0; i < stream_pkts.size(); ++i) {
                const auto& p = stream_pkts[i];
                if (p.is_keyframe && p.ts_us >= target_start_us) {
                    start_idx = i;
                    break;
                }
            }
        }
        if (start_idx == stream_pkts.size()) {
            // Fallback to first packet in window (even if keyframe not yet seen).
            start_idx = 0;
            for (size_t i = 0; i < stream_pkts.size(); ++i) {
                if (stream_pkts[i].ts_us >= target_start_us) {
                    start_idx = i;
                    break;
                }
            }
        }
        const int64_t clip_start_us = stream_pkts[start_idx].ts_us;

        // Merge stream packets [start_idx..], voice packets [clip_start_us..end_us], and
        // stream annotation packets (including pre-clip history ts_us < clip_start_us so
        // pinned drawings already on screen at t=0 replay cleanly).
        std::vector<const DvrPacket*> merged;
        merged.reserve((stream_pkts.size() - start_idx) + voice_pkts.size() + ann_pkts.size());
        for (size_t i = start_idx; i < stream_pkts.size(); ++i) {
            merged.push_back(&stream_pkts[i]);
        }
        for (const auto& vp : voice_pkts) {
            if (vp.ts_us >= clip_start_us && vp.ts_us <= end_us + 200'000LL &&
                opted_out_snapshot.count(vp.sender_uid) == 0) {
                merged.push_back(&vp);
            }
        }
        for (const auto& ap : ann_pkts) {
            if (ap.ts_us <= end_us + 200'000LL) {
                merged.push_back(&ap);
            }
        }
        std::stable_sort(merged.begin(), merged.end(),
                         [](const DvrPacket* a, const DvrPacket* b) { return a->ts_us < b->ts_us; });

        if (merged.empty()) {
            res.error = "No buffered clip data available.";
            return res;
        }

        // Write `.dcdvr` file atomically.
        std::error_code ec;
        std::filesystem::path target(out_path);
        std::filesystem::create_directories(target.parent_path(), ec);
        const std::string tmp_path = out_path + ".tmp";
        std::ofstream out(tmp_path, std::ios::binary | std::ios::trunc);
        if (!out) {
            res.error = "Failed to open clip storage file.";
            return res;
        }
        out.write(kMagic, 8);
        int64_t total_bytes = 8;
        for (const DvrPacket* p : merged) {
            if (p->raw.size() > 65535) continue;
            uint8_t hdr[19];
            write_i64_le_(hdr + 0, p->ts_us - clip_start_us);
            hdr[8] = p->pkt_type;
            write_i64_le_(hdr + 9, p->sender_uid);
            const uint16_t len = static_cast<uint16_t>(p->raw.size());
            hdr[17] = static_cast<uint8_t>(len & 0xFF);
            hdr[18] = static_cast<uint8_t>((len >> 8) & 0xFF);
            out.write(reinterpret_cast<const char*>(hdr), sizeof(hdr));
            out.write(reinterpret_cast<const char*>(p->raw.data()), len);
            total_bytes += static_cast<int64_t>(sizeof(hdr) + len);
        }
        out.flush();
        if (!out.good()) {
            out.close();
            std::filesystem::remove(tmp_path, ec);
            res.error = "Failed to write clip file.";
            return res;
        }
        out.close();
        std::filesystem::rename(tmp_path, out_path, ec);
        if (ec) {
            std::filesystem::remove(tmp_path, ec);
            res.error = "Failed to finalize clip file.";
            return res;
        }

        const int64_t dur_us = std::max<int64_t>(100'000LL, end_us - clip_start_us);
        res.ok = true;
        res.duration_ms = static_cast<int32_t>(dur_us / 1000);
        res.size_bytes = total_bytes;
        return res;
    }

private:
    enum class QueueKind : uint8_t { Video, StreamAudio, VoiceAudio, Annotation };

    struct QueueItem {
        QueueKind kind = QueueKind::Video;
        std::string channel_id;
        int64_t uid = 0;        // streamer_uid for Video/StreamAudio/Annotation, speaker_uid for VoiceAudio
        int64_t sender_uid = 0; // author UID stamped into DvrPacket.sender_uid
        uint8_t pkt_type = 0;
        bool is_keyframe = false;
        int64_t ts_us = 0;
        std::vector<uint8_t> raw;
    };

    struct DvrPacket {
        int64_t ts_us = 0;
        uint8_t pkt_type = 0;
        int64_t sender_uid = 0;
        bool is_keyframe = false;
        std::vector<uint8_t> raw;
    };

    struct DiskSegment {
        std::string path;
        int64_t start_us = 0;
        int64_t end_us = 0;
        int64_t size_bytes = 0;
    };

    struct StreamKey {
        std::string channel_id;
        int64_t streamer_uid = 0;
        bool operator==(const StreamKey& o) const {
            return streamer_uid == o.streamer_uid && channel_id == o.channel_id;
        }
    };

    struct StreamKeyHash {
        size_t operator()(const StreamKey& k) const {
            return std::hash<std::string>{}(k.channel_id) ^
                   (std::hash<int64_t>{}(k.streamer_uid) * 0x9e3779b97f4a7c15ULL);
        }
    };

    struct StreamRing {
        std::string channel_id;
        int64_t streamer_uid = 0;
        int32_t codec = 1;
        uint32_t width = 0;
        uint32_t height = 0;
        std::string source_app;
        // RAM mode
        std::deque<DvrPacket> ram_packets;
        int64_t ram_bytes = 0;
        // Stream annotations (always tiny RAM history, capped at 2048 packets / 512 KiB)
        std::deque<DvrPacket> ann_packets;
        int64_t ann_bytes = 0;
        // Disk mode
        std::string disk_dir;
        std::deque<DiskSegment> segments;
        int64_t disk_bytes = 0;
        uint64_t next_seg_seq = 1;
        std::vector<DvrPacket> active_seg_buf;
        int64_t active_seg_start_us = 0;
    };

    struct VoiceRing {
        std::string channel_id;
        // RAM mode
        std::deque<DvrPacket> ram_packets;
        int64_t ram_bytes = 0;
        // Disk mode
        std::string disk_dir;
        std::deque<DiskSegment> segments;
        int64_t disk_bytes = 0;
        uint64_t next_seg_seq = 1;
        std::vector<DvrPacket> active_seg_buf;
        int64_t active_seg_start_us = 0;
    };

    static int64_t now_us_() {
        return std::chrono::duration_cast<std::chrono::microseconds>(
                   std::chrono::steady_clock::now().time_since_epoch())
            .count();
    }

    static void write_i64_le_(uint8_t* dst, int64_t v) {
        const uint64_t u = static_cast<uint64_t>(v);
        for (int i = 0; i < 8; ++i) dst[i] = static_cast<uint8_t>((u >> (8 * i)) & 0xFF);
    }

    static int64_t read_i64_le_(const uint8_t* src) {
        uint64_t u = 0;
        for (int i = 0; i < 8; ++i) u |= (static_cast<uint64_t>(src[i]) << (8 * i));
        return static_cast<int64_t>(u);
    }

    std::string make_stream_dir_(const std::string& channel_id, int64_t streamer_uid) const {
        const size_t h = std::hash<std::string>{}(channel_id);
        return (std::filesystem::path(temp_root_) /
                ("s_" + std::to_string(h) + "_" + std::to_string(streamer_uid)))
            .string();
    }

    std::string make_voice_dir_(const std::string& channel_id) const {
        const size_t h = std::hash<std::string>{}(channel_id);
        return (std::filesystem::path(temp_root_) / ("v_" + std::to_string(h))).string();
    }

    void enqueue_item_(QueueKind kind,
                       const std::string& channel_id,
                       int64_t uid,
                       int64_t sender_uid,
                       uint8_t pkt_type,
                       bool is_keyframe,
                       const char* data,
                       size_t len) {
        QueueItem item;
        item.kind = kind;
        item.channel_id = channel_id;
        item.uid = uid;
        item.sender_uid = sender_uid;
        item.pkt_type = pkt_type;
        item.is_keyframe = is_keyframe;
        item.ts_us = now_us_();
        item.raw.assign(reinterpret_cast<const uint8_t*>(data),
                        reinterpret_cast<const uint8_t*>(data) + len);

        std::lock_guard<std::mutex> lock(queue_mu_);
        if (stopped_.load(std::memory_order_relaxed)) return;
        if (queue_.size() >= kMaxQueueItems || queued_bytes_ + len > kMaxQueueBytes) {
            return; // Non-blocking drop-on-full: never stall UDP relay.
        }
        queued_bytes_ += len;
        queue_.push_back(std::move(item));
        queue_cv_.notify_one();
    }

    void worker_loop_() {
        std::deque<QueueItem> batch;
        while (true) {
            {
                std::unique_lock<std::mutex> lock(queue_mu_);
                queue_cv_.wait(lock, [this]() {
                    return stopped_.load(std::memory_order_relaxed) || !queue_.empty();
                });
                if (stopped_.load(std::memory_order_relaxed)) break;
                batch.swap(queue_);
                queued_bytes_ = 0;
            }
            process_batch_(batch);
            batch.clear();
        }
    }

    void process_batch_(std::deque<QueueItem>& batch) {
        std::lock_guard<std::mutex> lock(state_mu_);
        if (cfg_.dvr_mode == 0) return;

        int64_t latest_ts = 0;
        for (auto& item : batch) {
            latest_ts = item.ts_us;
            if (item.kind == QueueKind::VoiceAudio) {
                if (is_user_opted_out(item.uid)) continue;
                auto vit = voice_rings_.find(item.channel_id);
                if (vit == voice_rings_.end()) continue;
                DvrPacket pkt;
                pkt.ts_us = item.ts_us;
                pkt.pkt_type = item.pkt_type;
                pkt.sender_uid = item.sender_uid;
                pkt.is_keyframe = false;
                pkt.raw = std::move(item.raw);
                append_voice_packet_locked_(vit->second, std::move(pkt));
            } else if (item.kind == QueueKind::Annotation) {
                auto sit = streams_.find(StreamKey{item.channel_id, item.uid});
                if (sit == streams_.end()) continue;
                DvrPacket pkt;
                pkt.ts_us = item.ts_us;
                pkt.pkt_type = item.pkt_type;
                pkt.sender_uid = item.sender_uid;
                pkt.is_keyframe = false;
                pkt.raw = std::move(item.raw);
                auto& sr = sit->second;
                const int64_t bytes = static_cast<int64_t>(pkt.raw.size() + sizeof(DvrPacket));
                sr.ann_bytes += bytes;
                sr.ann_packets.push_back(std::move(pkt));
                while (sr.ann_packets.size() > kMaxAnnotationHistory ||
                       sr.ann_bytes > kMaxAnnotationBytesPerStream) {
                    const int64_t drop_b = static_cast<int64_t>(
                        sr.ann_packets.front().raw.size() + sizeof(DvrPacket));
                    sr.ann_bytes -= drop_b;
                    sr.ann_packets.pop_front();
                }
            } else {
                auto sit = streams_.find(StreamKey{item.channel_id, item.uid});
                if (sit == streams_.end()) continue;
                DvrPacket pkt;
                pkt.ts_us = item.ts_us;
                pkt.pkt_type = item.pkt_type;
                pkt.sender_uid = item.sender_uid;
                pkt.is_keyframe = item.is_keyframe;
                pkt.raw = std::move(item.raw);
                append_stream_packet_locked_(sit->second, std::move(pkt));
            }
        }
        if (latest_ts > 0) {
            prune_all_locked_(latest_ts);
        }
    }

    void append_stream_packet_locked_(StreamRing& sr, DvrPacket pkt) {
        if (cfg_.dvr_mode == 1) {
            const int64_t bytes = static_cast<int64_t>(pkt.raw.size() + sizeof(DvrPacket));
            sr.ram_bytes += bytes;
            total_ram_bytes_ += bytes;
            sr.ram_packets.push_back(std::move(pkt));
        } else if (cfg_.dvr_mode == 2) {
            if (sr.active_seg_buf.empty()) sr.active_seg_start_us = pkt.ts_us;
            const int64_t ts = pkt.ts_us;
            sr.active_seg_buf.push_back(std::move(pkt));
            if (ts - sr.active_seg_start_us >= kSegmentDurationUs) {
                flush_stream_segment_locked_(sr);
            }
        }
    }

    void append_voice_packet_locked_(VoiceRing& vr, DvrPacket pkt) {
        if (cfg_.dvr_mode == 1) {
            const int64_t bytes = static_cast<int64_t>(pkt.raw.size() + sizeof(DvrPacket));
            vr.ram_bytes += bytes;
            total_ram_bytes_ += bytes;
            vr.ram_packets.push_back(std::move(pkt));
        } else if (cfg_.dvr_mode == 2) {
            if (vr.active_seg_buf.empty()) vr.active_seg_start_us = pkt.ts_us;
            const int64_t ts = pkt.ts_us;
            vr.active_seg_buf.push_back(std::move(pkt));
            if (ts - vr.active_seg_start_us >= kSegmentDurationUs) {
                flush_voice_segment_locked_(vr);
            }
        }
    }

    static bool write_segment_file_(const std::string& path,
                                    const std::vector<DvrPacket>& pkts,
                                    int64_t& out_size) {
        std::ofstream out(path, std::ios::binary | std::ios::trunc);
        if (!out) return false;
        int64_t total = 0;
        for (const auto& p : pkts) {
            if (p.raw.size() > 65535) continue;
            uint8_t hdr[20];
            write_i64_le_(hdr + 0, p.ts_us);
            hdr[8] = p.pkt_type;
            write_i64_le_(hdr + 9, p.sender_uid);
            hdr[17] = p.is_keyframe ? 1 : 0;
            const uint16_t len = static_cast<uint16_t>(p.raw.size());
            hdr[18] = static_cast<uint8_t>(len & 0xFF);
            hdr[19] = static_cast<uint8_t>((len >> 8) & 0xFF);
            out.write(reinterpret_cast<const char*>(hdr), sizeof(hdr));
            out.write(reinterpret_cast<const char*>(p.raw.data()), len);
            total += static_cast<int64_t>(sizeof(hdr) + len);
        }
        out.flush();
        if (!out.good()) return false;
        out_size = total;
        return true;
    }

    static void read_segment_file_(const std::string& path,
                                   std::vector<DvrPacket>& dst,
                                   const std::unordered_set<int64_t>* skip_uids) {
        std::ifstream in(path, std::ios::binary);
        if (!in) return;
        uint8_t hdr[20];
        while (in.read(reinterpret_cast<char*>(hdr), sizeof(hdr))) {
            DvrPacket p;
            p.ts_us = read_i64_le_(hdr + 0);
            p.pkt_type = hdr[8];
            p.sender_uid = read_i64_le_(hdr + 9);
            p.is_keyframe = (hdr[17] != 0);
            const uint16_t len = static_cast<uint16_t>(hdr[18]) |
                                 (static_cast<uint16_t>(hdr[19]) << 8);
            if (len > kMaxDatagramBytes) break;
            p.raw.resize(len);
            if (!in.read(reinterpret_cast<char*>(p.raw.data()), len)) break;
            if (skip_uids && skip_uids->count(p.sender_uid) > 0) continue;
            dst.push_back(std::move(p));
        }
    }

    void flush_stream_segment_locked_(StreamRing& sr) {
        if (sr.active_seg_buf.empty() || sr.disk_dir.empty()) return;
        std::error_code ec;
        std::filesystem::create_directories(sr.disk_dir, ec);
        const std::string path = (std::filesystem::path(sr.disk_dir) /
                                  ("seg_" + std::to_string(sr.next_seg_seq++) + ".bin")).string();
        int64_t sz = 0;
        if (write_segment_file_(path, sr.active_seg_buf, sz)) {
            DiskSegment seg;
            seg.path = path;
            seg.start_us = sr.active_seg_buf.front().ts_us;
            seg.end_us = sr.active_seg_buf.back().ts_us;
            seg.size_bytes = sz;
            sr.disk_bytes += sz;
            total_disk_bytes_ += sz;
            sr.segments.push_back(std::move(seg));
        }
        sr.active_seg_buf.clear();
    }

    void flush_voice_segment_locked_(VoiceRing& vr) {
        if (vr.active_seg_buf.empty() || vr.disk_dir.empty()) return;
        std::error_code ec;
        std::filesystem::create_directories(vr.disk_dir, ec);
        const std::string path = (std::filesystem::path(vr.disk_dir) /
                                  ("seg_" + std::to_string(vr.next_seg_seq++) + ".bin")).string();
        int64_t sz = 0;
        if (write_segment_file_(path, vr.active_seg_buf, sz)) {
            DiskSegment seg;
            seg.path = path;
            seg.start_us = vr.active_seg_buf.front().ts_us;
            seg.end_us = vr.active_seg_buf.back().ts_us;
            seg.size_bytes = sz;
            vr.disk_bytes += sz;
            total_disk_bytes_ += sz;
            vr.segments.push_back(std::move(seg));
        }
        vr.active_seg_buf.clear();
    }

    void prune_all_locked_(int64_t now_us) {
        // Keep max_duration_secs + 6s headroom so IDR alignment finds a clean keyframe.
        const int64_t keep_us = static_cast<int64_t>(cfg_.max_duration_secs + 6) * 1'000'000LL;
        const int64_t cutoff_us = now_us - keep_us;
        const int64_t ann_cutoff_us = now_us - kAnnotationRetentionUs;
        const int64_t cap_bytes = static_cast<int64_t>(std::max(cfg_.dvr_buffer_cap_mb, 64)) * 1024LL * 1024LL;

        for (auto& [_, sr] : streams_) {
            while (!sr.ann_packets.empty() && sr.ann_packets.front().ts_us < ann_cutoff_us) {
                const int64_t b = static_cast<int64_t>(sr.ann_packets.front().raw.size() + sizeof(DvrPacket));
                sr.ann_bytes -= b;
                sr.ann_packets.pop_front();
            }
        }

        if (cfg_.dvr_mode == 1) {
            for (auto& [_, sr] : streams_) {
                while (!sr.ram_packets.empty() && sr.ram_packets.front().ts_us < cutoff_us) {
                    const int64_t b = static_cast<int64_t>(sr.ram_packets.front().raw.size() + sizeof(DvrPacket));
                    sr.ram_bytes -= b;
                    total_ram_bytes_ -= b;
                    sr.ram_packets.pop_front();
                }
            }
            for (auto& [_, vr] : voice_rings_) {
                while (!vr.ram_packets.empty() && vr.ram_packets.front().ts_us < cutoff_us) {
                    const int64_t b = static_cast<int64_t>(vr.ram_packets.front().raw.size() + sizeof(DvrPacket));
                    vr.ram_bytes -= b;
                    total_ram_bytes_ -= b;
                    vr.ram_packets.pop_front();
                }
            }
            // Enforce global RAM cap by trimming oldest packets from the largest stream ring.
            while (total_ram_bytes_ > cap_bytes && !streams_.empty()) {
                StreamRing* largest = nullptr;
                for (auto& [_, sr] : streams_) {
                    if (!sr.ram_packets.empty() && (!largest || sr.ram_bytes > largest->ram_bytes)) {
                        largest = &sr;
                    }
                }
                if (!largest) break;
                // Drop a chunk of packets (up to 64 or until next keyframe) so eviction is O(1) amortized.
                int dropped = 0;
                while (!largest->ram_packets.empty() && dropped < 64) {
                    if (dropped > 0 && largest->ram_packets.front().is_keyframe) break;
                    const int64_t b = static_cast<int64_t>(largest->ram_packets.front().raw.size() + sizeof(DvrPacket));
                    largest->ram_bytes -= b;
                    total_ram_bytes_ -= b;
                    largest->ram_packets.pop_front();
                    ++dropped;
                }
            }
        } else if (cfg_.dvr_mode == 2) {
            std::error_code ec;
            for (auto& [_, sr] : streams_) {
                while (!sr.segments.empty() && sr.segments.front().end_us < cutoff_us) {
                    std::filesystem::remove(sr.segments.front().path, ec);
                    sr.disk_bytes -= sr.segments.front().size_bytes;
                    total_disk_bytes_ -= sr.segments.front().size_bytes;
                    sr.segments.pop_front();
                }
            }
            for (auto& [_, vr] : voice_rings_) {
                while (!vr.segments.empty() && vr.segments.front().end_us < cutoff_us) {
                    std::filesystem::remove(vr.segments.front().path, ec);
                    vr.disk_bytes -= vr.segments.front().size_bytes;
                    total_disk_bytes_ -= vr.segments.front().size_bytes;
                    vr.segments.pop_front();
                }
            }
            while (total_disk_bytes_ > cap_bytes && !streams_.empty()) {
                StreamRing* largest = nullptr;
                for (auto& [_, sr] : streams_) {
                    if (!sr.segments.empty() && (!largest || sr.disk_bytes > largest->disk_bytes)) {
                        largest = &sr;
                    }
                }
                if (!largest) break;
                std::filesystem::remove(largest->segments.front().path, ec);
                largest->disk_bytes -= largest->segments.front().size_bytes;
                total_disk_bytes_ -= largest->segments.front().size_bytes;
                largest->segments.pop_front();
            }
        }
    }

    void purge_uid_from_voice_ring_locked_(VoiceRing& vr, int64_t uid) {
        // Purge RAM ring.
        if (!vr.ram_packets.empty()) {
            std::deque<DvrPacket> kept;
            int64_t removed_bytes = 0;
            for (auto& p : vr.ram_packets) {
                if (p.sender_uid == uid) {
                    removed_bytes += static_cast<int64_t>(p.raw.size() + sizeof(DvrPacket));
                } else {
                    kept.push_back(std::move(p));
                }
            }
            vr.ram_packets.swap(kept);
            vr.ram_bytes -= removed_bytes;
            total_ram_bytes_ -= removed_bytes;
        }
        // Purge active disk segment buffer.
        if (!vr.active_seg_buf.empty()) {
            vr.active_seg_buf.erase(
                std::remove_if(vr.active_seg_buf.begin(), vr.active_seg_buf.end(),
                               [uid](const DvrPacket& p) { return p.sender_uid == uid; }),
                vr.active_seg_buf.end());
        }
        // Rewrite flushed disk segments excluding uid so zero bytes of their voice persist on disk.
        std::unordered_set<int64_t> skip{uid};
        for (auto& seg : vr.segments) {
            std::vector<DvrPacket> kept;
            read_segment_file_(seg.path, kept, &skip);
            int64_t new_sz = 0;
            if (write_segment_file_(seg.path, kept, new_sz)) {
                total_disk_bytes_ += (new_sz - seg.size_bytes);
                vr.disk_bytes += (new_sz - seg.size_bytes);
                seg.size_bytes = new_sz;
            }
        }
    }

    void erase_stream_locked_(std::unordered_map<StreamKey, StreamRing, StreamKeyHash>::iterator it) {
        total_ram_bytes_ -= it->second.ram_bytes;
        total_disk_bytes_ -= it->second.disk_bytes;
        if (!it->second.disk_dir.empty()) {
            std::error_code ec;
            std::filesystem::remove_all(it->second.disk_dir, ec);
        }
        streams_.erase(it);
    }

    void erase_voice_ring_locked_(std::unordered_map<std::string, VoiceRing>::iterator it) {
        total_ram_bytes_ -= it->second.ram_bytes;
        total_disk_bytes_ -= it->second.disk_bytes;
        if (!it->second.disk_dir.empty()) {
            std::error_code ec;
            std::filesystem::remove_all(it->second.disk_dir, ec);
        }
        voice_rings_.erase(it);
    }

    void clear_all_disk_segments_locked_() {
        std::error_code ec;
        for (const auto& [_, sr] : streams_) {
            if (!sr.disk_dir.empty()) std::filesystem::remove_all(sr.disk_dir, ec);
        }
        for (const auto& [_, vr] : voice_rings_) {
            if (!vr.disk_dir.empty()) std::filesystem::remove_all(vr.disk_dir, ec);
        }
    }

    // Must be called with `state_mu_` held. Mirrors the active stream/channel
    // key sets into a dedicated low-contention table so the UDP hot path can
    // skip non-clippable streams without contending on `state_mu_` (disk I/O)
    // or allocating `QueueItem`s that the worker would immediately discard.
    void sync_active_keys_locked_() {
        active_stream_count_.store(static_cast<int32_t>(streams_.size()), std::memory_order_relaxed);
        std::lock_guard<std::mutex> lock(active_keys_mu_);
        active_stream_keys_.clear();
        active_stream_keys_.reserve(streams_.size());
        for (const auto& [k, _] : streams_) {
            active_stream_keys_.insert(k);
        }
        active_voice_channels_.clear();
        active_voice_channels_.reserve(voice_rings_.size());
        for (const auto& [ch, _] : voice_rings_) {
            active_voice_channels_.insert(ch);
        }
    }

    bool is_stream_active_fast_(const std::string& channel_id, int64_t streamer_uid) const {
        std::lock_guard<std::mutex> lock(active_keys_mu_);
        return active_stream_keys_.find(StreamKey{channel_id, streamer_uid}) != active_stream_keys_.end();
    }

    bool is_voice_channel_active_fast_(const std::string& channel_id) const {
        std::lock_guard<std::mutex> lock(active_keys_mu_);
        return active_voice_channels_.find(channel_id) != active_voice_channels_.end();
    }

    std::string temp_root_;
    std::atomic<bool> stopped_{false};
    std::atomic<int32_t> dvr_mode_atomic_{1};
    std::atomic<int32_t> active_stream_count_{0};

    mutable std::mutex active_keys_mu_;
    std::unordered_set<StreamKey, StreamKeyHash> active_stream_keys_;
    std::unordered_set<std::string> active_voice_channels_;

    std::mutex queue_mu_;
    std::condition_variable queue_cv_;
    std::deque<QueueItem> queue_;
    size_t queued_bytes_ = 0;

    mutable std::mutex opt_out_mu_;
    std::unordered_set<int64_t> opted_out_uids_;

    mutable std::mutex state_mu_;
    ClipDvrConfig cfg_;
    std::unordered_map<StreamKey, StreamRing, StreamKeyHash> streams_;
    std::unordered_map<std::string, VoiceRing> voice_rings_;
    int64_t total_ram_bytes_ = 0;
    int64_t total_disk_bytes_ = 0;

    std::thread worker_;
};

} // namespace chatproj
