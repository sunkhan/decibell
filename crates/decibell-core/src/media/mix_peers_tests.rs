//! The main output's mix with many peers (audit 2, C-11): its callback
//! allocates nothing however many peers are listed (a peer stays listed 5 s
//! after its last packet, silent ones included), and mixing them one at a
//! time (`add_peer_voice`, passes of `MIX_CHUNK` frames) gives the device the
//! same samples as popping every peer frame by frame together, which is what
//! the callback did.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use super::audio_device::{OutputCtl, OutputMix, OutputPullStats, PeakLimiter, PeerList, MIX_CHUNK};
use super::cue::CueBus;
use super::peer::PeerOutput;
use crate::test_alloc::allocations_on_this_thread;

/// `n` peers with audio queued, every third one stereo (Studio Mode or
/// spatial audio), each a different tone and level.
fn peers(n: usize, frames: usize) -> (PeerList, Vec<HeapProd<f32>>, Vec<bool>) {
    let mut outputs = Vec::new();
    let mut prods = Vec::new();
    let mut stereo = Vec::new();
    for p in 0..n {
        let st = p % 3 == 2;
        let (mut prod, cons) = HeapRb::<f32>::new(48_000 * 8).split();
        let per = if st { 2 } else { 1 };
        for i in 0..frames * per {
            let t = (i / per) as f64 / 48_000.0;
            let amp = (900.0 + 37.0 * p as f64) / 32768.0;
            let v = ((2.0 * std::f64::consts::PI * (110.0 + 23.0 * p as f64) * t).sin() * amp) as f32;
            let _ = prod.try_push(if st && i % 2 == 1 { v * 0.5 } else { v });
        }
        outputs.push(PeerOutput { username: p.to_string(), cons: Arc::new(Mutex::new(cons)), stereo: Arc::new(AtomicBool::new(st)) });
        prods.push(prod);
        stereo.push(st);
    }
    (Arc::new(ArcSwap::from_pointee(outputs)), prods, stereo)
}

fn mix(list: &PeerList) -> OutputMix {
    let ctl = OutputCtl::new(48_000);
    let (_bus, voices) = CueBus::new(48_000, std::thread::current(), u64::MAX);
    OutputMix::new(2, Arc::clone(list), None, Arc::new(OutputPullStats::new(None)), ctl, voices)
}

/// Audit 2, C-11: 9 and 32 peers (and 64), periods from 10 ms to past one
/// pass: no allocation in the callback once it runs. Before, the peers'
/// guards went into a `SmallVec<[_; 8]>`, which spills to the heap from the
/// ninth: shown here on the same guards.
#[test]
fn the_output_callback_allocates_nothing_with_many_peers() {
    for n in [1usize, 8, 9, 32, 64] {
        let (list, _prods, _) = peers(n, 48_000 * 2);
        let mut m = mix(&list);
        let mut buf = vec![0f32; 2 * 3 * MIX_CHUNK];
        m.render(&mut buf[..2 * 480]);
        let before = allocations_on_this_thread();
        for frames in [480usize, 1024, 441, 2 * MIX_CHUNK + 300, 480] {
            m.render(&mut buf[..2 * frames]);
        }
        let allocations = allocations_on_this_thread() - before;
        println!("{n} peers: {allocations} allocations in 5 callbacks");
        assert_eq!(allocations, 0, "{n} peers");
        assert!(buf[..960].iter().any(|s| s.abs() > 0.01), "{n} peers: played");
    }
    // What the callback did: the ninth guard spills.
    let (list, _prods, _) = peers(9, 10);
    let snapshot = list.load();
    let before = allocations_on_this_thread();
    let guards: smallvec::SmallVec<[(std::sync::MutexGuard<HeapCons<f32>>, bool); 8]> =
        snapshot.iter().filter_map(|p| Some((p.cons.try_lock().ok()?, false))).collect();
    assert_eq!(guards.len(), 9);
    assert!(allocations_on_this_thread() > before, "a SmallVec of eight spills at nine");
}

/// The mix, sample for sample, as the callback computes it: each frame,
/// every peer popped once (a stereo ring as L, R), summed as f32, peak-limited.
/// 32 peers, a third of them stereo, periods longer than a pass, rings that run short.
#[test]
fn mixing_peer_by_peer_gives_the_same_samples() {
    for (n, ring_frames) in [(3usize, 48_000usize), (32, 48_000), (32, 1500)] {
        let (list, _prods, stereo) = peers(n, ring_frames);
        // The reference reads copies of the same rings.
        let mut copies: Vec<std::collections::VecDeque<f32>> = list
            .load()
            .iter()
            .map(|p| {
                let c = p.cons.lock().unwrap();
                let (a, b) = c.as_slices();
                a.iter().chain(b).copied().collect()
            })
            .collect();
        let mut m = mix(&list);
        let mut lim = PeakLimiter::new(48_000);
        for frames in [480usize, 2 * MIX_CHUNK + 77, 1024] {
            let mut got = vec![0f32; 2 * frames];
            m.render(&mut got);
            // A stereo peer listed makes the mix stereo (its flag, whatever its ring holds).
            let any_stereo = stereo.iter().any(|s| *s);
            let mut want = Vec::with_capacity(2 * frames);
            for _ in 0..frames {
                let (mut l, mut r) = (0.0f32, 0.0f32);
                for (copy, st) in copies.iter_mut().zip(&stereo) {
                    if *st {
                        if let Some(a) = copy.pop_front() {
                            let b = copy.pop_front().unwrap_or(a);
                            l += a;
                            r += b;
                        }
                    } else if let Some(v) = copy.pop_front() {
                        l += v;
                        r += v;
                    }
                }
                if any_stereo {
                    let (ml, mr) = lim.process_stereo(l, r);
                    want.push(ml);
                    want.push(mr);
                } else {
                    let v = lim.process_mono(l);
                    want.push(v);
                    want.push(v);
                }
            }
            assert!(got == want, "{n} peers, {ring_frames} frames queued, a period of {frames}: the mix differs");
        }
        for (p, copy) in list.load().iter().zip(&copies) {
            assert_eq!(p.cons.lock().unwrap().occupied_len(), copy.len(), "{n} peers: each ring was read as far as the reference");
        }
    }
}
