//! A test seam that loses, reorders and duplicates received media datagrams
//! (audit 2, D-12): what `tc netem` does to a link, without root, inside the
//! viewer, so a self-test can stream between two clients on the local stack
//! over a lossy "network" and check what the viewer makes of it.
//!
//! Compiled only with the `media-impair` feature, which only development and
//! test builds turn on (`decibell-model/local-central` does); a shipping build
//! has none of it: `COMPILED` is false there, and the GPUI client's `ship`
//! flavour refuses to build otherwise. Off unless `DECIBELL_MEDIA_IMPAIR` is
//! set, e.g. `loss=0.02,reorder=0.01,dup=0.005,seed=7` (shares of the video
//! and parity datagrams received; a reordered datagram arrives after the next
//! one; the generator is seeded, so a run repeats).
//!
//! The counters (`stats`) are what the self-test reads: what the seam did,
//! the frames FEC completed, the frames delivered, and the deltas delivered
//! whose reference was not the frame delivered just before them (which must
//! stay 0: no picture decoded against a missing reference).

/// Whether this build has the seam.
pub const COMPILED: bool = cfg!(feature = "media-impair");

/// What the seam and the receive path counted since the process started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImpairStats {
    /// `DECIBELL_MEDIA_IMPAIR` was set when a video receive path started.
    pub active: bool,
    /// Video and parity datagrams the seam saw, and what it did to them.
    pub media_datagrams: u64,
    pub dropped: u64,
    pub reordered: u64,
    pub duplicated: u64,
    /// Frames completed by FEC parity.
    pub fec_frames: u64,
    /// Missing fragments filled by a resend for an index this viewer NACKed.
    pub nack_filled: u64,
    /// Frames handed to the decoder, and those of them that were keyframes.
    pub delivered: u64,
    pub keyframes: u64,
    /// Deltas handed over whose predecessor was not the frame handed over
    /// just before them for that streamer.
    pub missing_reference: u64,
    /// Frames that were reassembled but did not open.
    pub not_opened: u64,
}

/// The counters, or None in a build without the seam.
pub fn stats() -> Option<ImpairStats> {
    #[cfg(feature = "media-impair")]
    {
        Some(seam::stats())
    }
    #[cfg(not(feature = "media-impair"))]
    {
        None
    }
}

#[cfg(feature = "media-impair")]
pub(crate) use seam::*;

#[cfg(feature = "media-impair")]
mod seam {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use super::ImpairStats;
    use crate::media::frame_crypto::PACKET_TYPE_VIDEO_SEALED;
    use crate::media::udp_recv::RECV_BUF_SIZE;
    use crate::media::video_packet::{PACKET_TYPE_FEC, PACKET_TYPE_VIDEO};

    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static MEDIA: AtomicU64 = AtomicU64::new(0);
    static DROPPED: AtomicU64 = AtomicU64::new(0);
    static REORDERED: AtomicU64 = AtomicU64::new(0);
    static DUPLICATED: AtomicU64 = AtomicU64::new(0);
    static FEC_FRAMES: AtomicU64 = AtomicU64::new(0);
    static NACK_FILLED: AtomicU64 = AtomicU64::new(0);
    static DELIVERED: AtomicU64 = AtomicU64::new(0);
    static KEYFRAMES: AtomicU64 = AtomicU64::new(0);
    static MISSING_REFERENCE: AtomicU64 = AtomicU64::new(0);
    static NOT_OPENED: AtomicU64 = AtomicU64::new(0);
    /// The last frame handed over per streamer.
    static LAST: Mutex<Vec<(Arc<str>, u32)>> = Mutex::new(Vec::new());

    pub(crate) fn stats() -> ImpairStats {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        ImpairStats {
            active: ACTIVE.load(Ordering::Relaxed),
            media_datagrams: get(&MEDIA),
            dropped: get(&DROPPED),
            reordered: get(&REORDERED),
            duplicated: get(&DUPLICATED),
            fec_frames: get(&FEC_FRAMES),
            nack_filled: get(&NACK_FILLED),
            delivered: get(&DELIVERED),
            keyframes: get(&KEYFRAMES),
            missing_reference: get(&MISSING_REFERENCE),
            not_opened: get(&NOT_OPENED),
        }
    }

    pub(crate) fn note_fec_frame() {
        FEC_FRAMES.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_nack_filled() {
        NACK_FILLED.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_not_opened() {
        NOT_OPENED.fetch_add(1, Ordering::Relaxed);
    }

    /// A frame handed to the decoder: a delta must follow the frame handed
    /// over just before it.
    pub(crate) fn note_delivered(streamer: &Arc<str>, frame_id: u32, keyframe: bool) {
        DELIVERED.fetch_add(1, Ordering::Relaxed);
        if keyframe {
            KEYFRAMES.fetch_add(1, Ordering::Relaxed);
        }
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        match last.iter_mut().find(|(s, _)| s == streamer) {
            Some((_, prev)) => {
                if !keyframe && frame_id != prev.wrapping_add(1) {
                    MISSING_REFERENCE.fetch_add(1, Ordering::Relaxed);
                    log::warn!("[impair] delta {frame_id} of '{streamer}' handed over after frame {prev}");
                }
                *prev = frame_id;
            }
            None => {
                if !keyframe {
                    MISSING_REFERENCE.fetch_add(1, Ordering::Relaxed);
                }
                last.push((streamer.clone(), frame_id));
            }
        }
    }

    /// The seam in front of one video receive path.
    pub(crate) struct Impairment {
        loss: f64,
        reorder: f64,
        dup: f64,
        rng: u64,
        /// A datagram held back to arrive after the next one.
        held: Vec<u8>,
        holding: bool,
    }

    impl Impairment {
        /// From `DECIBELL_MEDIA_IMPAIR`; None when it isn't set (or says nothing).
        pub(crate) fn from_env() -> Option<Self> {
            let spec = std::env::var("DECIBELL_MEDIA_IMPAIR").ok()?;
            let this = Self::parse(&spec)?;
            ACTIVE.store(true, Ordering::Relaxed);
            log::warn!(
                "[impair] received video datagrams: {:.1} % lost, {:.1} % reordered, {:.1} % duplicated (DECIBELL_MEDIA_IMPAIR, a test seam)",
                this.loss * 100.0,
                this.reorder * 100.0,
                this.dup * 100.0
            );
            Some(this)
        }

        pub(crate) fn parse(spec: &str) -> Option<Self> {
            let mut this = Impairment { loss: 0.0, reorder: 0.0, dup: 0.0, rng: 0x9E37_79B9_7F4A_7C15, held: Vec::with_capacity(RECV_BUF_SIZE), holding: false };
            for item in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let (key, value) = item.split_once('=')?;
                match key.trim() {
                    "loss" => this.loss = value.trim().parse::<f64>().ok()?.clamp(0.0, 1.0),
                    "reorder" => this.reorder = value.trim().parse::<f64>().ok()?.clamp(0.0, 1.0),
                    "dup" => this.dup = value.trim().parse::<f64>().ok()?.clamp(0.0, 1.0),
                    "seed" => this.rng = value.trim().parse::<u64>().ok()?.max(1),
                    _ => return None,
                }
            }
            (this.loss + this.reorder + this.dup > 0.0).then_some(this)
        }

        /// xorshift64*, uniform in [0, 1).
        fn next(&mut self) -> f64 {
            self.rng ^= self.rng >> 12;
            self.rng ^= self.rng << 25;
            self.rng ^= self.rng >> 27;
            (self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
        }

        /// One received datagram: hand it to `process` (or not, or twice),
        /// and the one held back after it. Only video and parity datagrams
        /// are impaired; pings and keyframe requests pass.
        pub(crate) fn feed(&mut self, dgram: &[u8], process: &mut dyn FnMut(&[u8])) {
            let media = matches!(dgram.first(), Some(&t) if t == PACKET_TYPE_VIDEO || t == PACKET_TYPE_VIDEO_SEALED || t == PACKET_TYPE_FEC);
            if !media {
                process(dgram);
                return;
            }
            MEDIA.fetch_add(1, Ordering::Relaxed);
            let r = self.next();
            if r < self.loss {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            } else if r < self.loss + self.reorder && !self.holding && dgram.len() <= RECV_BUF_SIZE {
                REORDERED.fetch_add(1, Ordering::Relaxed);
                self.held.clear();
                self.held.extend_from_slice(dgram);
                self.holding = true;
                return;
            } else if r < self.loss + self.reorder + self.dup {
                DUPLICATED.fetch_add(1, Ordering::Relaxed);
                process(dgram);
                process(dgram);
            } else {
                process(dgram);
            }
            if std::mem::take(&mut self.holding) {
                process(&self.held);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_seam_drops_reorders_and_duplicates_its_shares() {
            assert!(Impairment::parse("").is_none());
            assert!(Impairment::parse("loss=0").is_none());
            assert!(Impairment::parse("jitter=3").is_none());
            let mut imp = Impairment::parse("loss=0.1,reorder=0.05,dup=0.05,seed=3").unwrap();
            let mut out: Vec<u32> = Vec::new();
            let ping = [crate::media::packet::PACKET_TYPE_PING, 0];
            for i in 0..10_000u32 {
                let mut d = [PACKET_TYPE_VIDEO; 5];
                d[1..].copy_from_slice(&i.to_le_bytes());
                imp.feed(&d, &mut |x: &[u8]| out.push(u32::from_le_bytes(x[1..5].try_into().unwrap())));
                imp.feed(&ping, &mut |x: &[u8]| assert_eq!(x, ping));
            }
            let missing = (0..10_000u32).filter(|i| !out.contains(i)).count();
            let dups = out.len() + missing - 10_000;
            let late = out.windows(2).filter(|w| w[1] < w[0]).count();
            assert!((800..1200).contains(&missing), "{missing} lost of 10000 at 10 %");
            assert!((350..650).contains(&dups), "{dups} duplicated at 5 %");
            assert!((350..650).contains(&late), "{late} arrived after a later one at 5 %");
        }
    }
}
