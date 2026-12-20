/// Audible floor (dBFS) for lighting the speaking ring when audio is actively transmitted.
///
/// Sits comfortably above digital silence (−96 dBFS) and noise-suppressed empty-room floors
/// (~−72 to −78 dBFS), while still catching very quiet whispers, faint sounds, and low-gain
/// microphones (−64 to −50 dBFS) that the transmit gate genuinely sends to peers.
pub const AUDIBLE_OPEN_DB: f32 = -64.0;
/// Hysteresis below [`AUDIBLE_OPEN_DB`] so quiet voices hovering near the floor never chatter.
pub const AUDIBLE_CLOSE_DB: f32 = -68.0;

/// Immediate onset (1 × 20 ms frame): `TxGate` / `FLAG_SILENCE` already gate non-speech, so
/// waiting multiple frames only added lag and dropped short quiet sounds.
const SPEAKING_TRIGGER_FRAMES: u32 = 1;
/// Brief hold (5 × 20 ms = 100 ms) so short consonant pauses or a single lost packet do not
/// flicker the ring mid-word.
const SILENCE_CLEAR_FRAMES: u32 = 5;

pub struct SpeakingDetector {
    speaking: bool,
    consecutive_speaking: u32,
    consecutive_silent: u32,
}

impl SpeakingDetector {
    pub fn new() -> Self {
        SpeakingDetector {
            speaking: false,
            consecutive_speaking: 0,
            consecutive_silent: 0,
        }
    }

    /// Audible transmitted-audio speaking detection: lights the ring whenever the user is
    /// actively transmitting audio (`transmitting == true`) above the audible floor, using
    /// [`AUDIBLE_OPEN_DB`] / [`AUDIBLE_CLOSE_DB`] hysteresis to avoid chatter.
    pub fn process_transmitted(&mut self, transmitting: bool, rms_db: f32) -> Option<bool> {
        let threshold = if self.speaking { AUDIBLE_CLOSE_DB } else { AUDIBLE_OPEN_DB };
        self.process_threshold(transmitting && rms_db >= threshold)
    }

    /// Threshold-based speaking detection: caller provides whether audio is active this frame.
    pub fn process_threshold(&mut self, above_threshold: bool) -> Option<bool> {
        if above_threshold {
            self.consecutive_speaking += 1;
            self.consecutive_silent = 0;
        } else {
            self.consecutive_silent += 1;
            self.consecutive_speaking = 0;
        }

        if !self.speaking && self.consecutive_speaking >= SPEAKING_TRIGGER_FRAMES {
            self.speaking = true;
            return Some(true);
        }
        if self.speaking && self.consecutive_silent >= SILENCE_CLEAR_FRAMES {
            self.speaking = false;
            return Some(false);
        }
        None
    }

    /// Immediately clears speaking state (e.g., local mute, push-to-mute, or mic disconnect).
    /// Returns `Some(false)` if the ring was lit, else `None`.
    pub fn clear_immediate(&mut self) -> Option<bool> {
        let was = self.speaking;
        self.reset();
        was.then_some(false)
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking
    }

    pub fn reset(&mut self) {
        self.speaking = false;
        self.consecutive_speaking = 0;
        self.consecutive_silent = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_transmitted_voice_lights_ring_immediately() {
        let mut det = SpeakingDetector::new();
        assert_eq!(det.process_transmitted(true, -58.0), Some(true));
        assert!(det.is_speaking());

        let mut det2 = SpeakingDetector::new();
        assert_eq!(det2.process_transmitted(true, -63.5), Some(true));
        assert!(det2.is_speaking());
    }

    #[test]
    fn inaudible_silence_never_lights_ring_even_when_gate_open() {
        let mut det = SpeakingDetector::new();
        for _ in 0..20 {
            assert_eq!(det.process_transmitted(true, -75.0), None);
            assert_eq!(det.process_transmitted(true, -96.0), None);
        }
        assert!(!det.is_speaking());
    }

    #[test]
    fn gated_or_silence_flagged_frames_never_light_ring() {
        let mut det = SpeakingDetector::new();
        for _ in 0..10 {
            assert_eq!(det.process_transmitted(false, -20.0), None);
        }
        assert!(!det.is_speaking());
    }

    #[test]
    fn hysteresis_and_hold_prevent_mid_word_flicker() {
        let mut det = SpeakingDetector::new();
        assert_eq!(det.process_transmitted(true, -60.0), Some(true));
        // Quiet dip inside hysteresis zone (-68..-64 dB) stays lit indefinitely.
        for _ in 0..10 {
            assert_eq!(det.process_transmitted(true, -67.0), None);
        }
        assert!(det.is_speaking());
        // Four silent frames (80 ms) hold; the fifth (100 ms) clears.
        for _ in 0..4 {
            assert_eq!(det.process_transmitted(false, -96.0), None);
            assert!(det.is_speaking());
        }
        assert_eq!(det.process_transmitted(false, -96.0), Some(false));
        assert!(!det.is_speaking());
    }

    #[test]
    fn clear_immediate_turns_off_without_hold_delay() {
        let mut det = SpeakingDetector::new();
        assert_eq!(det.clear_immediate(), None);
        assert_eq!(det.process_transmitted(true, -40.0), Some(true));
        assert_eq!(det.clear_immediate(), Some(false));
        assert!(!det.is_speaking());
        assert_eq!(det.clear_immediate(), None);
    }
}
