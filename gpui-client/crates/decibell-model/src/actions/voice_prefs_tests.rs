//! What of Settings → Audio a new voice engine is handed (audit 2, C-43): every saved value
//! that the engine doesn't read from the config itself as it starts. The same list goes to a
//! voice channel joined or rejoined and to a DM call (`apply_voice_prefs`).

use decibell_core::config::AppSettings;

use super::{EnginePref, engine_prefs};

/// Every value away from a new profile's: each reaches the engine as saved. Before C-43's fix
/// "Stereo stream audio" was missing, so a saved "on" played stream sound in mono in every new
/// session until the switch was clicked again.
#[test]
fn every_saved_audio_setting_reaches_a_new_engine() {
    let s = AppSettings {
        voice_threshold_db: Some(-33.0),
        aec_enabled: false,
        noise_suppression_level: 2,
        agc_enabled: false,
        auto_sensitivity: false,
        studio_mode: true,
        spatial_audio_enabled: true,
        input_volume: 1.5,
        secondary_input_volume: 0.75,
        secondary_input_processing: true,
        output_volume: 0.25,
        stream_ducking_enabled: true,
        stream_ducking_amount: 70,
        stream_stereo: false,
        spatial_ignore_studio_mode: false,
        ..Default::default()
    };
    assert_eq!(
        engine_prefs(&s),
        [
            EnginePref::Threshold(-33.0),
            EnginePref::EchoCancellation(false),
            EnginePref::NoiseSuppression(2),
            EnginePref::AutoGain(false),
            EnginePref::AutoSensitivity(false),
            EnginePref::StudioMode(true),
            EnginePref::SpatialAudio(true),
            EnginePref::InputVolume(1.5),
            EnginePref::SecondaryInputVolume(0.75),
            EnginePref::SecondaryInputProcessing(true),
            EnginePref::OutputVolume(0.25),
            EnginePref::StreamDucking(true, 70),
            EnginePref::StreamStereo(false),
            EnginePref::SpatialIgnoreStudioMode(false),
        ]
    );
}

/// A new profile's values, and the clamps: the threshold's floor means "always open" (−96 for
/// the core), volumes stay within 0 … 200 %, ducking within 100 %.
#[test]
fn a_new_profile_and_out_of_range_values() {
    let d = AppSettings::default();
    assert_eq!(
        engine_prefs(&d),
        [
            EnginePref::Threshold(-50.0),
            EnginePref::EchoCancellation(true),
            EnginePref::NoiseSuppression(1),
            EnginePref::AutoGain(true),
            EnginePref::AutoSensitivity(true),
            EnginePref::StudioMode(false),
            EnginePref::SpatialAudio(false),
            EnginePref::InputVolume(1.0),
            EnginePref::SecondaryInputVolume(1.0),
            EnginePref::SecondaryInputProcessing(false),
            EnginePref::OutputVolume(1.0),
            EnginePref::StreamDucking(false, 50),
            EnginePref::StreamStereo(true),
            EnginePref::SpatialIgnoreStudioMode(true),
        ]
    );
    let s = AppSettings {
        voice_threshold_db: Some(-60.0),
        input_volume: 3.0,
        secondary_input_volume: 4.0,
        output_volume: -1.0,
        stream_ducking_amount: 250,
        ..Default::default()
    };
    let p = engine_prefs(&s);
    assert_eq!(p[0], EnginePref::Threshold(-96.0));
    assert_eq!(
        (&p[7], &p[8], &p[10], &p[11]),
        (
            &EnginePref::InputVolume(2.0),
            &EnginePref::SecondaryInputVolume(2.0),
            &EnginePref::OutputVolume(0.0),
            &EnginePref::StreamDucking(false, 100),
        )
    );
}
