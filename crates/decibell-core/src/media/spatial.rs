//! Zero-allocation 2D binaural spatial audio processor for remote voice peers.
//!
//! Listener sits at `(0.0, 0.0)` facing `+Y` (up on the 2D stage UI).
//! Each remote peer sits at `(x, y)` inside the unit disc (`hypot(x, y) <= 1.0`):
//! - `x < 0`: left, `x > 0`: right
//! - `y > 0`: front, `y < 0`: behind
//!
//! Psychoacoustic cues synthesized per sample at 48 kHz:
//! 1. **ITD (Interaural Time Difference)**: up to 0.65 ms (~31.2 samples) delay on
//!    the far ear using linear interpolation over a stack-allocated circular buffer.
//! 2. **ILD (Interaural Level Difference)**: equal-power panning with a subtle
//!    acoustic crossfeed floor so hard-panned peers feel natural in headphones.
//! 3. **Head-shadowing low-pass**: gentle 1-pole low-pass on the far ear whose
//!    cutoff drops as azimuth increases, simulating acoustic diffraction around
//!    the listener's head.
//! 4. **Front / back pinna cue**: subtle high-frequency attenuation when `y < 0`
//!    so voices placed behind you sound perceptually distinct from voices in front.
//! 5. **Distance attenuation**: smooth rolloff `1 / (1 + 1.15 * r^2)` down to
//!    ~0.46 at the edge of the stage (audible depth without silencing peers).

use std::f32::consts::{FRAC_1_SQRT_2, FRAC_PI_4, PI};

use super::codec::SAMPLE_RATE;

/// Clamp any `(x, y)` coordinate into the unit disc `hypot(x, y) <= 1.0`.
#[inline]
pub fn clamp_position(x: f32, y: f32) -> [f32; 2] {
    let x = if x.is_finite() { x } else { 0.0 };
    let y = if y.is_finite() { y } else { 0.0 };
    let r = x.hypot(y);
    if r > 1.0 {
        [x / r, y / r]
    } else {
        [x, y]
    }
}

/// Default spatial placement for a peer with no saved custom position.
/// Distributes peers evenly on a comfortable front-to-side arc (radius 0.56)
/// so multiple people immediately separate spatially without piling on center.
pub fn default_position(index: usize, total: usize) -> [f32; 2] {
    if total <= 1 {
        return [0.0, 0.52];
    }
    let radius = 0.58f32;
    let spread = match total {
        2 => 0.95,      // ±~54°
        3 => 1.35,      // -77°, 0°, +77°
        _ => 2.10,      // ±~120° around front & sides
    };
    let frac = index as f32 / (total - 1) as f32; // 0.0 ..= 1.0
    let angle = -spread * 0.5 + frac * spread; // 0 = straight ahead (+Y), + = right (+X)
    [angle.sin() * radius, angle.cos() * radius]
}

const DELAY_CAP: usize = 48; // > 31.2 samples max ITD at 48 kHz
const MAX_ITD_SAMPLES: f32 = 0.00065 * SAMPLE_RATE as f32; // 31.2 samples (~0.65 ms)
const POS_SMOOTH_ALPHA: f32 = 0.0008; // ~26 ms smoothing time constant @ 48 kHz
const ILD_FLOOR: f32 = 0.14;
const ILD_NORM: f32 = 1.0 / (FRAC_1_SQRT_2 * (1.0 - ILD_FLOOR) + ILD_FLOOR);

/// Per-peer real-time binaural spatializer (48 kHz, stack-only, zero allocations).
#[derive(Clone)]
pub struct PeerSpatializer {
    cur_x: f32,
    cur_y: f32,
    seeded: bool,
    delay_l: [f32; DELAY_CAP],
    delay_r: [f32; DELAY_CAP],
    write_idx: usize,
    shadow_l: f32,
    shadow_r: f32,
    rear_l: f32,
    rear_r: f32,
}

impl PeerSpatializer {
    pub fn new() -> Self {
        Self {
            cur_x: 0.0,
            cur_y: 0.52,
            seeded: false,
            delay_l: [0.0; DELAY_CAP],
            delay_r: [0.0; DELAY_CAP],
            write_idx: 0,
            shadow_l: 0.0,
            shadow_r: 0.0,
            rear_l: 0.0,
            rear_r: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.delay_l.fill(0.0);
        self.delay_r.fill(0.0);
        self.write_idx = 0;
        self.shadow_l = 0.0;
        self.shadow_r = 0.0;
        self.rear_l = 0.0;
        self.rear_r = 0.0;
        self.seeded = false;
    }

    #[inline]
    fn read_delayed(buf: &[f32; DELAY_CAP], write_idx: usize, delay_samples: f32) -> f32 {
        let d = delay_samples.clamp(0.0, (DELAY_CAP - 2) as f32);
        let d0 = d as usize;
        let frac = d - d0 as f32;
        let i0 = (write_idx + DELAY_CAP - d0) % DELAY_CAP;
        let i1 = (i0 + DELAY_CAP - 1) % DELAY_CAP;
        buf[i0] + (buf[i1] - buf[i0]) * frac
    }

    #[inline]
    fn step_sample(&mut self, in_l: f32, in_r: f32, target: [f32; 2]) -> (f32, f32) {
        let [tx, ty] = clamp_position(target[0], target[1]);
        if !self.seeded {
            self.cur_x = tx;
            self.cur_y = ty;
            self.seeded = true;
        } else {
            self.cur_x += (tx - self.cur_x) * POS_SMOOTH_ALPHA;
            self.cur_y += (ty - self.cur_y) * POS_SMOOTH_ALPHA;
        }

        let r = self.cur_x.hypot(self.cur_y).min(1.0);
        let dist_gain = 1.0 / (1.0 + 1.15 * r * r);
        let pan = (self.cur_x / (r + 0.14)).clamp(-1.0, 1.0);

        // Write input into ITD delay lines.
        self.delay_l[self.write_idx] = in_l;
        self.delay_r[self.write_idx] = in_r;

        let itd = pan.abs() * MAX_ITD_SAMPLES;
        let (dl, dr) = if pan >= 0.0 {
            (Self::read_delayed(&self.delay_l, self.write_idx, itd), in_r)
        } else {
            (in_l, Self::read_delayed(&self.delay_r, self.write_idx, itd))
        };
        self.write_idx = (self.write_idx + 1) % DELAY_CAP;

        // Head-shadow 1-pole LPF on the far ear: alpha drops from 0.92 (open)
        // down to 0.24 (~2.2 kHz) as |pan| approaches 1.0.
        let far_alpha = 0.92 - pan.abs() * 0.68;
        let (alpha_l, alpha_r) = if pan >= 0.0 {
            (far_alpha, 0.95)
        } else {
            (0.95, far_alpha)
        };
        self.shadow_l += alpha_l * (dl - self.shadow_l);
        self.shadow_r += alpha_r * (dr - self.shadow_r);

        // Front / back pinna shadowing when behind listener (cur_y < 0).
        let back = (-self.cur_y).clamp(0.0, 1.0);
        const REAR_ALPHA: f32 = 0.36; // ~3.5 kHz gentle pinna shelf
        self.rear_l += REAR_ALPHA * (self.shadow_l - self.rear_l);
        self.rear_r += REAR_ALPHA * (self.shadow_r - self.rear_r);
        let rear_wet = 0.55 * back;
        let fl = self.shadow_l + (self.rear_l - self.shadow_l) * rear_wet;
        let fr = self.shadow_r + (self.rear_r - self.shadow_r) * rear_wet;
        let rear_gain = 1.0 - 0.10 * back;

        // Equal-power ILD with acoustic crossfeed floor, unity-normalized at center.
        let theta = (pan + 1.0) * FRAC_PI_4;
        let ild_l = (theta.cos() * (1.0 - ILD_FLOOR) + ILD_FLOOR) * ILD_NORM;
        let ild_r = (theta.sin() * (1.0 - ILD_FLOOR) + ILD_FLOOR) * ILD_NORM;

        let g = dist_gain * rear_gain;
        (fl * ild_l * g, fr * ild_r * g)
    }

    /// Spatialize a mono 48 kHz f32 frame into an interleaved stereo `(L, R)` output buffer.
    pub fn process_mono_to_stereo(&mut self, mono: &[f32], target: [f32; 2], stereo_out: &mut [f32]) {
        debug_assert_eq!(stereo_out.len(), mono.len() * 2);
        for (&s, dst) in mono.iter().zip(stereo_out.chunks_exact_mut(2)) {
            let (l, r) = self.step_sample(s, s, target);
            dst[0] = l;
            dst[1] = r;
        }
    }

    /// A Studio Mode (stereo) frame folded to mono, then placed like a mono voice (a6).
    pub fn process_stereo_folded_in_place(&mut self, stereo: &mut [f32], target: [f32; 2]) {
        for pair in stereo.chunks_exact_mut(2) {
            let m = (pair[0] + pair[1]) * 0.5;
            let (l, r) = self.step_sample(m, m, target);
            pair[0] = l;
            pair[1] = r;
        }
    }
}

/// Human-readable azimuth & distance description for UI readouts (e.g. `"45° Left · 62%"`).
pub fn describe_position(x: f32, y: f32) -> String {
    let [x, y] = clamp_position(x, y);
    let r = x.hypot(y);
    let dist_pct = (r * 100.0).round() as u32;
    if r < 0.08 {
        return "Center".into();
    }
    let deg = (x.atan2(y) * (180.0 / PI)).round() as i32;
    let dir = if deg.abs() <= 12 {
        "Front".to_string()
    } else if deg.abs() >= 168 {
        "Back".to_string()
    } else if deg < 0 {
        format!("{}° Left", deg.abs())
    } else {
        format!("{}° Right", deg)
    };
    format!("{dir} · {dist_pct}%")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::codec::{FRAME_SIZE, STEREO_FRAME_SAMPLES};

    fn sine_frame(freq_hz: f32) -> [f32; FRAME_SIZE] {
        let mut out = [0.0f32; FRAME_SIZE];
        for (i, s) in out.iter_mut().enumerate() {
            let t = i as f32 / SAMPLE_RATE as f32;
            *s = (2.0 * PI * freq_hz * t).sin() * 0.5;
        }
        out
    }

    fn channel_rms(stereo: &[f32]) -> (f32, f32) {
        let mut sl = 0.0f64;
        let mut sr = 0.0f64;
        let n = (stereo.len() / 2) as f64;
        for p in stereo.chunks_exact(2) {
            sl += (p[0] as f64).powi(2);
            sr += (p[1] as f64).powi(2);
        }
        ((sl / n).sqrt() as f32, (sr / n).sqrt() as f32)
    }

    #[test]
    fn spatializer_pans_left_right_attenuates_distance_and_shapes_rear() {
        let tone_mid = sine_frame(600.0);
        let tone_hi = sine_frame(6000.0);
        let mut out = [0.0f32; STEREO_FRAME_SAMPLES];

        // Hard left: Left channel strongly louder than Right.
        let mut sp = PeerSpatializer::new();
        sp.process_mono_to_stereo(&tone_mid, [-0.9, 0.0], &mut out);
        let (l, r) = channel_rms(&out);
        assert!(l > r * 2.5, "hard left should strongly favor L: L={l:.3}, R={r:.3}");

        // Hard right: Right channel strongly louder than Left.
        let mut sp = PeerSpatializer::new();
        sp.process_mono_to_stereo(&tone_mid, [0.9, 0.0], &mut out);
        let (l, r) = channel_rms(&out);
        assert!(r > l * 2.5, "hard right should strongly favor R: L={l:.3}, R={r:.3}");

        // Distance attenuation: near front louder than far front.
        let mut sp_near = PeerSpatializer::new();
        sp_near.process_mono_to_stereo(&tone_mid, [0.0, 0.1], &mut out);
        let (near_l, _) = channel_rms(&out);
        let mut sp_far = PeerSpatializer::new();
        sp_far.process_mono_to_stereo(&tone_mid, [0.0, 0.95], &mut out);
        let (far_l, _) = channel_rms(&out);
        assert!(near_l > far_l * 1.5, "near ({near_l:.3}) should be noticeably louder than far ({far_l:.3})");

        // Front vs Back pinna cue: 6 kHz treble is attenuated behind listener.
        let mut sp_front = PeerSpatializer::new();
        sp_front.process_mono_to_stereo(&tone_hi, [0.0, 0.8], &mut out);
        let (front_hi, _) = channel_rms(&out);
        let mut sp_back = PeerSpatializer::new();
        sp_back.process_mono_to_stereo(&tone_hi, [0.0, -0.8], &mut out);
        let (back_hi, _) = channel_rms(&out);
        assert!(front_hi > back_hi * 1.25, "front 6kHz ({front_hi:.3}) should be brighter than back ({back_hi:.3})");
    }

    #[test]
    fn clamp_and_default_positions_stay_in_unit_disc() {
        let c = clamp_position(3.0, 4.0);
        assert!((c[0] - 0.6).abs() < 1e-5 && (c[1] - 0.8).abs() < 1e-5);
        for total in 1..=8 {
            for i in 0..total {
                let p = default_position(i, total);
                assert!(p[0].hypot(p[1]) <= 1.0);
            }
        }
    }
}
