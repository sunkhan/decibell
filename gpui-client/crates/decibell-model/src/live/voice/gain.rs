//! Per-user playback gain: perceptual loudness percent (`0%–300%`) ↔ dB ↔ linear
//! amplitude mapping, the "locally muted" override, and reading them from `Settings`
//! (`user_volumes_by_uid`, `local_muted_uids`: decimal uids, the core's `config.json`).
//!
//! Perceptual loudness follows Stevens' power law / ISO "+10 dB per doubling":
//! `db(pct) = 10 * log2(pct / 100)` and `gain(pct) = 10^(db / 20) = (pct / 100)^1.661`.
//! Thus `50%` is `-10 dB` (half as loud), `100%` is `0 dB` (unity), `200%` is `+10 dB`
//! (2× as loud), and `300%` is `+15.85 dB` (3× as loud).

use decibell_core::config::AppSettings;

use crate::ids::Uid;

pub const MIN_PERCENT: f64 = 0.0;
pub const DEFAULT_PERCENT: f64 = 100.0;
pub const MAX_PERCENT: f64 = 300.0;

/// Silence floor in dB (below `1%` ≈ `-66.44 dB`, so every integer percent
/// from `1%` to `300%` maps to a distinct dB value without a dead zone).
pub const MIN_DB: f64 = -70.0;
/// Maximum boost in dB: `10 * log2(3)` ≈ `+15.85 dB` (`300%` = 3× perceived loudness).
pub const MAX_DB: f64 = 15.849_625_007_211_562;
pub const DEFAULT_DB: f64 = 0.0;

/// Perceptual loudness percent (`0..=300`) → dB (`MIN_DB..=MAX_DB`).
pub fn percent_to_db(percent: f64) -> f64 {
    let p = percent.clamp(MIN_PERCENT, MAX_PERCENT);
    if p <= 0.0 {
        MIN_DB
    } else {
        (10.0 * (p / 100.0).log2()).clamp(MIN_DB, MAX_DB)
    }
}

/// dB → perceptual loudness percent (`0.0..=300.0`).
pub fn db_to_loudness_percent(db: f64) -> f64 {
    if db <= MIN_DB {
        0.0
    } else {
        (100.0 * 2.0f64.powf(db / 10.0)).clamp(MIN_PERCENT, MAX_PERCENT)
    }
}

/// dB → linear amplitude gain; `<= MIN_DB` is exact digital silence.
pub fn db_to_gain(db: f64) -> f64 {
    if db <= MIN_DB { 0.0 } else { 10f64.powf(db / 20.0) }
}

/// Perceptual loudness percent (`0..=300`) → linear amplitude gain (`0.0..=6.201`).
pub fn percent_to_gain(percent: f64) -> f64 {
    db_to_gain(percent_to_db(percent))
}

pub fn format_db(db: f64) -> String {
    if db <= MIN_DB {
        "Muted".into()
    } else if db.abs() < 0.05 {
        "0 dB".into()
    } else {
        format!("{}{:.1} dB", if db > 0.0 { "+" } else { "" }, db)
    }
}

pub fn db_to_percent(db: f64) -> String {
    if db <= MIN_DB {
        "0%".into()
    } else {
        format!("{}%", db_to_loudness_percent(db).round() as u32)
    }
}

/// A saved key → uid: a positive decimal written canonically (no "007", no "+7").
fn as_uid(key: &str) -> Option<Uid> {
    let n: Uid = key.parse().ok()?;
    (n > 0 && n.to_string() == key).then_some(n)
}

/// The saved volume of `uid`, dB.
pub fn user_db(s: &AppSettings, uid: Uid) -> Option<f64> {
    s.user_volumes_by_uid.iter().find(|(k, _)| as_uid(k) == Some(uid)).map(|(_, db)| *db)
}

pub fn locally_muted(s: &AppSettings, uid: Uid) -> bool {
    s.local_muted_uids.iter().any(|k| as_uid(k) == Some(uid))
}

/// The gain `uid` should play at: 0 when locally muted, else their saved dB.
pub fn effective_gain(s: &AppSettings, uid: Uid) -> f64 {
    if locally_muted(s, uid) { 0.0 } else { db_to_gain(user_db(s, uid).unwrap_or(DEFAULT_DB)) }
}

/// Whether a saved volume or local mute exists for `uid` (`applySavedUserGains` replays
/// only those).
pub fn has_saved_gain(s: &AppSettings, uid: Uid) -> bool {
    user_db(s, uid).is_some() || locally_muted(s, uid)
}

pub fn set_user_db(s: &mut AppSettings, uid: Uid, db: f64) {
    s.user_volumes_by_uid.retain(|k, _| as_uid(k) != Some(uid));
    s.user_volumes_by_uid.insert(uid.to_string(), db.clamp(MIN_DB, MAX_DB));
}

/// Flip `uid`'s local mute; returns the new state.
pub fn toggle_local_mute(s: &mut AppSettings, uid: Uid) -> bool {
    if locally_muted(s, uid) {
        s.local_muted_uids.retain(|k| as_uid(k) != Some(uid));
        false
    } else {
        s.local_muted_uids.push(uid.to_string());
        true
    }
}

// ── Per-peer soundboard volume & mute ───────────────────────────────────────

pub fn soundboard_user_db(s: &AppSettings, uid: Uid) -> Option<f64> {
    s.soundboard_volumes_by_uid
        .iter()
        .find(|(k, _)| as_uid(k) == Some(uid))
        .map(|(_, db)| *db)
}

pub fn soundboard_locally_muted(s: &AppSettings, uid: Uid) -> bool {
    s.soundboard_muted_uids.iter().any(|k| as_uid(k) == Some(uid))
}

pub fn soundboard_effective_gain(s: &AppSettings, uid: Uid) -> f64 {
    if soundboard_locally_muted(s, uid) {
        0.0
    } else {
        db_to_gain(soundboard_user_db(s, uid).unwrap_or(DEFAULT_DB))
    }
}

pub fn set_soundboard_user_db(s: &mut AppSettings, uid: Uid, db: f64) {
    s.soundboard_volumes_by_uid.retain(|k, _| as_uid(k) != Some(uid));
    s.soundboard_volumes_by_uid
        .insert(uid.to_string(), db.clamp(MIN_DB, MAX_DB));
}

pub fn toggle_soundboard_local_mute(s: &mut AppSettings, uid: Uid) -> bool {
    if soundboard_locally_muted(s, uid) {
        s.soundboard_muted_uids.retain(|k| as_uid(k) != Some(uid));
        false
    } else {
        s.soundboard_muted_uids.push(uid.to_string());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gains_and_their_settings() {
        assert_eq!(db_to_gain(MIN_DB), 0.0);
        assert_eq!(db_to_gain(0.0), 1.0);
        assert!((db_to_gain(10.0) - 3.1623).abs() < 0.001);
        assert_eq!(format_db(MIN_DB), "Muted");
        assert_eq!(format_db(0.0), "0 dB");
        assert_eq!(format_db(3.0), "+3.0 dB");
        assert_eq!(format_db(-6.5), "-6.5 dB");

        // Perceptual loudness landmarks: 50% = -10 dB, 100% = 0 dB, 200% = +10 dB, 300% = +15.85 dB.
        assert_eq!(percent_to_db(0.0), MIN_DB);
        assert!((percent_to_db(50.0) - -10.0).abs() < 1e-9);
        assert_eq!(percent_to_db(100.0), 0.0);
        assert!((percent_to_db(200.0) - 10.0).abs() < 1e-9);
        assert!((percent_to_db(300.0) - MAX_DB).abs() < 1e-9);
        assert_eq!(db_to_percent(MIN_DB), "0%");
        assert_eq!(db_to_percent(-10.0), "50%");
        assert_eq!(db_to_percent(0.0), "100%");
        assert_eq!(db_to_percent(10.0), "200%");
        assert_eq!(db_to_percent(MAX_DB), "300%");

        // Every integer percent 0..=300 round-trips cleanly and monotonically.
        let mut prev_db = f64::NEG_INFINITY;
        for pct in 0..=300 {
            let db = percent_to_db(pct as f64);
            assert!(db > prev_db, "percent_to_db not strictly monotonic at {pct}%");
            prev_db = db;
            assert_eq!(db_to_percent(db), format!("{pct}%"));
        }

        let mut s = AppSettings::default();
        s.user_volumes_by_uid.insert("007".into(), 5.0);
        assert_eq!(user_db(&s, 7), None, "non-canonical keys are ignored");
        set_user_db(&mut s, 7, 99.0);
        assert_eq!(user_db(&s, 7), Some(MAX_DB));
        assert!(toggle_local_mute(&mut s, 7));
        assert_eq!(effective_gain(&s, 7), 0.0);
        assert!(!toggle_local_mute(&mut s, 7));
        assert!((effective_gain(&s, 7) - db_to_gain(MAX_DB)).abs() < 1e-9);
        assert!(has_saved_gain(&s, 7) && !has_saved_gain(&s, 8));
    }
}
