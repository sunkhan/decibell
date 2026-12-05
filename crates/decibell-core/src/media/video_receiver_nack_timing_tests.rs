//! The viewer's NACK and hold timing against the receive loop's cadence (a11, review F2):
//! a maintenance pass every 25 ms at every phase, at 120, 60 and 30 fps, plus a 5 fps frame
//! sent in two bursts. Time is moved by ageing the receiver's own timestamps, so the checks
//! read the rules and not how busy the machine is.

use super::*;

const PASS_EVERY_US: u64 = 25_000;
const STREAMER: &str = "streamer1";

fn packet(frame_id: u32, index: u16, total: u16, keyframe: bool) -> UdpVideoPacket {
    let payload = [frame_id as u8, index as u8, 0xAB];
    UdpVideoPacket::new(STREAMER, frame_id, index, total, keyframe, &payload)
}

/// Everything the receiver remembers the time of is `d` older: `d` has passed.
fn age(r: &mut VideoReceiver, d: Duration) {
    for s in r.senders.values_mut() {
        for a in s.frames_in_progress.values_mut() {
            a.created_at -= d;
            a.last_packet_at -= d;
        }
        for held in s.pending_delivery.values_mut() {
            held.0 -= d;
        }
        for t in s.nack_tracking.values_mut() {
            t.0 -= d;
        }
        if let Some(t) = s.last_pli.as_mut() {
            *t -= d;
        }
        if let Some(k) = s.last_keyframe.as_mut() {
            k.1 -= d;
        }
        for e in s.early_fec.iter_mut() {
            e.at -= d;
        }
        // `last_activity` is left alone: it only tells a restart after 1 s of silence.
    }
}

/// A receiver with the receive loop's maintenance passes: one every 25 ms, the first at `phase`.
struct Sim {
    r: VideoReceiver,
    now_us: u64,
    next_pass_us: u64,
    /// (when, frame, indices) of every NACK request, and when every keyframe request went out.
    nacks: Vec<(u64, u32, Vec<u16>)>,
    plis: Vec<u64>,
    delivered: Vec<(u64, u32, bool)>,
}

impl Sim {
    fn new(phase_us: u64) -> Sim {
        let mut r = VideoReceiver::new();
        let out = r.process_packet(&packet(0, 0, 1, true));
        assert_eq!(out.len(), 1);
        Sim { r, now_us: 0, next_pass_us: phase_us, nacks: Vec::new(), plis: Vec::new(), delivered: Vec::new() }
    }

    fn move_to(&mut self, t_us: u64) {
        assert!(t_us >= self.now_us);
        age(&mut self.r, Duration::from_micros(t_us - self.now_us));
        self.now_us = t_us;
    }

    /// The time becomes `t_us`; the passes due before it run on the way (a pass at exactly
    /// `t_us` runs before what the caller feeds at `t_us`).
    fn advance_to(&mut self, t_us: u64) {
        while self.next_pass_us <= t_us {
            let at = self.next_pass_us;
            self.move_to(at);
            let (nacks, plis) = self.r.check_missing();
            for n in nacks {
                self.nacks.push((at, n.frame_id, n.missing));
            }
            for _ in plis {
                self.plis.push(at);
            }
            self.r.cleanup_stale();
            self.next_pass_us += PASS_EVERY_US;
        }
        self.move_to(t_us);
    }

    fn feed(&mut self, frame_id: u32, index: u16, total: u16) {
        for f in self.r.process_packet(&packet(frame_id, index, total, false)) {
            self.delivered.push((self.now_us, f.frame_id, f.discontinuity));
        }
    }

    fn held(&self) -> usize {
        self.r.senders.values().map(|s| s.pending_delivery.len()).sum()
    }
}

/// The frame intervals of 120, 60 and 30 fps, in microseconds.
const INTERVALS_US: [(u32, u64); 3] = [(120, 8_333), (60, 16_667), (30, 33_333)];
/// Every phase of the 25 ms cadence, a millisecond apart.
fn phases() -> impl Iterator<Item = u64> {
    (0..25u64).map(|ms| ms * 1_000)
}

/// Frame 1 (9 fragments: groups 0..=4 and 5..=8) arrives at 0 without its last two, a hole
/// its parity can't fill; frame 2 arrives whole one frame interval later and is held.
fn tail_hole_then_successor(phase_us: u64, interval_us: u64) -> Sim {
    let mut sim = Sim::new(phase_us);
    for i in 0..7 {
        sim.feed(1, i, 9);
    }
    sim.advance_to(interval_us);
    for i in 0..3 {
        sim.feed(2, i, 3);
    }
    assert!(sim.delivered.is_empty());
    assert_eq!(sim.held(), 1);
    sim
}

/// F2: at 120 fps a pass 33 to 40 ms after the lossy frame's last fragment found the hole "not
/// quiet for 40 ms yet", so not live, with the successor already held for 25 ms: it dropped
/// the chain and asked for a keyframe without one NACK. A later frame's arrival proves the tail
/// was sent, so the hole is NACKed on the first pass after it, at every phase and frame rate.
#[test]
fn a_tail_hole_with_a_held_successor_is_nacked_and_repaired() {
    for (fps, interval_us) in INTERVALS_US {
        for phase_us in phases() {
            let at = format!("{fps} fps, pass phase {} ms", phase_us / 1_000);
            let mut sim = tail_hole_then_successor(phase_us, interval_us);
            // Nothing was asked for while the tail could still have been on its way.
            assert!(sim.nacks.is_empty() && sim.plis.is_empty(), "{at}: {:?} {:?}", sim.nacks, sim.plis);

            // The first pass after the successor NACKs the hole: within 25 ms.
            sim.advance_to(interval_us + PASS_EVERY_US);
            assert_eq!(sim.nacks.len(), 1, "{at}");
            let (nacked_at, frame, ref missing) = sim.nacks[0];
            assert_eq!((frame, missing.as_slice()), (1, &[7u16, 8][..]), "{at}");
            assert!(nacked_at > interval_us && nacked_at <= interval_us + PASS_EVERY_US, "{at}: NACK at {nacked_at}");
            assert!(sim.plis.is_empty(), "{at}");

            // The resend comes 40 ms later (past the 25 ms hold): both frames, in order, whole.
            sim.advance_to(nacked_at + 40_000);
            assert_eq!(sim.held(), 1, "{at}: the successor is still held");
            sim.feed(1, 7, 9);
            sim.feed(1, 8, 9);
            let got: Vec<(u32, bool)> = sim.delivered.iter().map(|d| (d.1, d.2)).collect();
            assert_eq!(got, vec![(1, false), (2, false)], "{at}");

            // And nothing follows: no second NACK, no keyframe request.
            sim.advance_to(nacked_at + 600_000);
            assert_eq!(sim.nacks.len(), 1, "{at}");
            assert!(sim.plis.is_empty(), "{at}: keyframe requests at {:?}", sim.plis);
        }
    }
}

/// The same hole when no resend ever comes: two NACKs 75 ms apart (the first pass at least
/// 70 ms after the first), then exactly one keyframe request, 150 ms after the first NACK,
/// which is 150 to 175 ms after the successor arrived.
#[test]
fn a_tail_that_never_comes_ends_in_one_keyframe_request() {
    for (fps, interval_us) in INTERVALS_US {
        for phase_us in phases() {
            let at = format!("{fps} fps, pass phase {} ms", phase_us / 1_000);
            let mut sim = tail_hole_then_successor(phase_us, interval_us);
            sim.advance_to(interval_us + 1_000_000);

            assert_eq!(sim.nacks.len(), 2, "{at}: {:?}", sim.nacks);
            let first = sim.nacks[0].0;
            assert!(first > interval_us && first <= interval_us + PASS_EVERY_US, "{at}");
            assert_eq!(sim.nacks[1].0, first + 75_000, "{at}");
            for n in &sim.nacks {
                assert_eq!((n.1, n.2.as_slice()), (1, &[7u16, 8][..]), "{at}");
            }
            assert_eq!(sim.plis, vec![first + 150_000], "{at}");
            assert!(sim.delivered.is_empty(), "{at}");
            assert_eq!(sim.held(), 0, "{at}: the held frame was given up with the chain");
            assert!(!sim.r.has_pending(), "{at}: nothing left to wake the loop for");
        }
    }
}

/// A stream with no loss: every frame is handed over by the datagram that completes it, at
/// the moment it arrives, nothing is ever held, and no pass asks for anything, whether a frame
/// comes in one burst or paced across 40 % of its interval with passes in between.
#[test]
fn a_clean_session_delivers_on_arrival_and_asks_for_nothing() {
    for (fps, interval_us) in INTERVALS_US {
        for phase_us in phases() {
            let at = format!("{fps} fps, pass phase {} ms", phase_us / 1_000);
            let mut sim = Sim::new(phase_us);
            let mut want = Vec::new();
            for frame in 1..=40u32 {
                let start = frame as u64 * interval_us;
                // Every tenth frame is big and paced: 60 fragments over 40 % of the interval.
                let (total, spread_us) = if frame % 10 == 0 { (60u16, interval_us * 2 / 5) } else { (9, 0) };
                for i in 0..total {
                    sim.advance_to(start + spread_us * i as u64 / total as u64);
                    sim.feed(frame, i, total);
                    assert_eq!(sim.held(), 0, "{at}: frame {frame} held");
                }
                want.push((sim.now_us, frame, false));
            }
            sim.advance_to(41 * interval_us + 500_000);
            assert_eq!(sim.delivered, want, "{at}: each frame at its last fragment's arrival");
            assert!(sim.nacks.is_empty(), "{at}: {:?}", sim.nacks);
            assert!(sim.plis.is_empty(), "{at}: {:?}", sim.plis);
        }
    }
}

/// M2-3: a 5 fps frame of 25 to 48 datagrams goes out in two bursts 50 ms apart
/// (`video_pipeline::MAX_PACE_GAP`). With the tail counted as lost after 40 ms of quiet, a
/// pass between 40 and 50 ms NACKed the whole second burst before it was sent.
#[test]
fn the_second_burst_of_a_slow_frame_is_not_nacked_before_it_is_sent() {
    let gap_us = crate::media::video_pipeline::MAX_PACE_GAP.as_micros() as u64;
    for phase_us in phases() {
        let at = format!("pass phase {} ms", phase_us / 1_000);
        let mut sim = Sim::new(phase_us);
        // 40 fragments: 0..=19 with their 4 parity datagrams are the first burst of 24.
        for i in 0..20 {
            sim.feed(1, i, 40);
        }
        sim.advance_to(gap_us);
        assert!(sim.nacks.is_empty(), "{at}: NACKed before the second burst: {:?}", sim.nacks);
        for i in 20..40 {
            sim.feed(1, i, 40);
        }
        assert_eq!(sim.delivered.len(), 1, "{at}");
        sim.advance_to(gap_us + 500_000);
        assert!(sim.nacks.is_empty() && sim.plis.is_empty(), "{at}");
    }
}

/// A frame that stops with no later frame behind it (the stream's last before a pause) is
/// still NACKed once it has been quiet for `TAIL_QUIET`.
#[test]
fn a_stalled_last_frame_is_nacked_after_the_quiet_time() {
    for phase_us in phases() {
        let mut sim = Sim::new(phase_us);
        for i in 0..7 {
            sim.feed(1, i, 9);
        }
        let quiet = TAIL_QUIET.as_micros() as u64;
        sim.advance_to(quiet - 1_000);
        assert!(sim.nacks.is_empty(), "phase {phase_us}: {:?}", sim.nacks);
        sim.advance_to(quiet + PASS_EVERY_US);
        assert_eq!(sim.nacks.len(), 1, "phase {phase_us}");
        assert_eq!(sim.nacks[0].2, vec![7, 8]);
        assert!(sim.plis.is_empty());
    }
}

/// M2-1: a frame lost whole (nothing to NACK) beside one with a NACKed hole. The chain can't
/// resume without a keyframe whatever is resent, so the held frame waits the 25 ms of a gap
/// with nothing to wait for, not 150 ms for the other frame's resends.
#[test]
fn a_wholly_lost_frame_beside_a_nacked_one_is_not_waited_for() {
    for phase_us in phases() {
        let at = format!("pass phase {} ms", phase_us / 1_000);
        let mut sim = Sim::new(phase_us);
        // Frame 1 never arrives. Frame 2 has a hole parity can't fill; frame 3 is whole.
        for i in [0u16, 3, 4, 5, 6, 7, 8] {
            sim.feed(2, i, 9);
        }
        sim.advance_to(8_333);
        for i in 0..3 {
            sim.feed(3, i, 3);
        }
        assert_eq!(sim.held(), 1, "{at}");
        sim.advance_to(8_333 + 1_000_000);
        assert_eq!(sim.plis.len(), 1, "{at}: {:?}", sim.plis);
        let asked = sim.plis[0] - 8_333;
        assert!(asked > 25_000 && asked <= 50_000, "{at}: keyframe asked {asked} us after the held frame");
        assert!(sim.delivered.is_empty(), "{at}");
    }
}
