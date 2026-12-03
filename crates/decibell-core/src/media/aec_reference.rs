//! Section 1b of the voice loop: which signal each AEC3 stage cancels this
//! tick. Moved out of `run_audio_pipeline` unchanged (audit 2, C-3) so tests
//! can drive the choice without devices.
//!
//! The primary stage prefers the system-wide speaker loopback (it cancels
//! games, browser video and music as well as Decibell) once it is ready, and
//! takes Decibell's own mix (`OutputMix`'s in-app tap) while the loopback
//! starts and for good if it fails. The cascaded secondary stage runs only
//! while its own loopback (the second output device) is ready, and stops if
//! that one fails.

use std::sync::Mutex;

use ringbuf::{traits::Consumer, HeapCons};

use super::aec_loopback::AecLoopback;
use super::audio_device::OutputPullStats;
use super::capture_chain::CaptureChain;

/// What the loop reads of a loopback capture.
pub(crate) trait RenderSource {
    fn is_failed(&self) -> bool;
    fn is_ready(&self) -> bool;
    fn sample_rate(&self) -> u32;
    fn consumer_mut(&mut self) -> &mut HeapCons<f32>;
}

impl RenderSource for AecLoopback {
    fn is_failed(&self) -> bool {
        AecLoopback::is_failed(self)
    }
    fn is_ready(&self) -> bool {
        AecLoopback::is_ready(self)
    }
    fn sample_rate(&self) -> u32 {
        AecLoopback::sample_rate(self)
    }
    fn consumer_mut(&mut self) -> &mut HeapCons<f32> {
        AecLoopback::consumer_mut(self)
    }
}

/// The loop's echo-reference state, borrowed for one tick.
pub(crate) struct AecReference<'a, L> {
    pub loopback: &'a mut Option<L>,
    /// The primary stage is fed from `loopback` (not the in-app tap).
    pub using_system_loopback: &'a mut bool,
    /// The rate the primary stage's reference is resampled from.
    pub render_rate: &'a mut u32,
    pub secondary_loopback: &'a mut Option<L>,
    pub secondary_active: &'a mut bool,
    pub secondary_render_rate: &'a mut u32,
}

/// Feed the echo canceller's stage(s) their reference for this tick. Called
/// while echo cancellation is on and Studio Mode off.
pub(crate) fn feed_aec_reference<L: RenderSource>(
    chain: &mut CaptureChain,
    st: AecReference<'_, L>,
    main_pull: &OutputPullStats,
    render_ref_cons: &Mutex<HeapCons<f32>>,
    output_sample_rate: u32,
) {
    let AecReference {
        loopback: aec_loopback,
        using_system_loopback: aec_using_system_loopback,
        render_rate: aec_render_rate,
        secondary_loopback: aec_secondary_loopback,
        secondary_active: aec_secondary_active,
        secondary_render_rate: aec_secondary_render_rate,
    } = st;
    let mut fed_from_system = false;
    if let Some(lb) = aec_loopback.as_mut() {
        if lb.is_failed() {
            log::info!("[pipeline] System AEC loopback unavailable — using in-app OutputMix render reference");
            *aec_loopback = None;
            if *aec_using_system_loopback {
                *aec_using_system_loopback = false;
                main_pull.set_aec_active(true);
                if let Ok(mut c) = render_ref_cons.lock() { while c.try_pop().is_some() {} }
                if *aec_render_rate != output_sample_rate {
                    *aec_render_rate = output_sample_rate;
                    chain.set_render_rate(*aec_render_rate);
                } else {
                    chain.clear_render();
                }
            }
        } else if lb.is_ready() {
            let rate = lb.sample_rate();
            if !*aec_using_system_loopback {
                *aec_using_system_loopback = true;
                main_pull.set_aec_active(false);
                if let Ok(mut c) = render_ref_cons.lock() { while c.try_pop().is_some() {} }
                if rate != *aec_render_rate {
                    *aec_render_rate = rate;
                    chain.set_render_rate(rate);
                } else {
                    chain.clear_render();
                }
                log::info!("[pipeline] AEC3 switched to system-wide speaker loopback ({}Hz)", rate);
            } else if rate != *aec_render_rate {
                *aec_render_rate = rate;
                chain.set_render_rate(rate);
            }
            chain.feed_render(lb.consumer_mut());
            fed_from_system = true;
        }
    }
    if !fed_from_system {
        if *aec_render_rate != output_sample_rate {
            *aec_render_rate = output_sample_rate;
            chain.set_render_rate(*aec_render_rate);
        }
        if let Ok(mut rr_cons) = render_ref_cons.lock() {
            chain.feed_render(&mut rr_cons);
        }
    }

    // Secondary cascaded AEC3 stage (only active when two distinct
    // output devices are in play, e.g. headset voice + desk speakers).
    if let Some(lb2) = aec_secondary_loopback.as_mut() {
        if lb2.is_failed() {
            log::info!("[pipeline] Secondary AEC loopback unavailable — disabling cascaded AEC3 stage");
            *aec_secondary_loopback = None;
            if *aec_secondary_active {
                *aec_secondary_active = false;
                chain.set_secondary_aec(false);
            }
        } else if lb2.is_ready() {
            let rate = lb2.sample_rate();
            if !*aec_secondary_active {
                *aec_secondary_active = true;
                *aec_secondary_render_rate = rate;
                chain.set_secondary_render_rate(rate);
                chain.set_secondary_aec(true);
                log::info!("[pipeline] Cascaded secondary AEC3 active ({}Hz)", rate);
            } else if rate != *aec_secondary_render_rate {
                *aec_secondary_render_rate = rate;
                chain.set_secondary_render_rate(rate);
            }
            chain.feed_secondary_render(lb2.consumer_mut());
        }
    }
}
