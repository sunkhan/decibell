//! Community soundboard actions: playback, per-peer volume/mute, local preview,
//! upload, CRUD, config updates, and bounded RAM + disk caching for Ogg/Opus clips.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use decibell_core::api::soundboard as core_sb;
use decibell_core::events::{SoundboardConfigPayload, SoundboardPlayEventPayload, SoundboardSoundPayload};
use decibell_core::media::ogg_opus::DecodedSoundboard;
use gpui::App;

use crate::chat::composer::CoreAttachmentService;
use crate::ids::{ServerId, Uid};
use crate::live::voice::gain;
use crate::Model;

/// Maximum decoded PCM memory kept during an active voice session (~32 MiB).
const MAX_RAM_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// Ignore a play event whose HTTP download took longer than this to arrive.
const MAX_PLAY_STALENESS: Duration = Duration::from_millis(1800);

struct CacheEntry {
    sha256: String,
    sound: DecodedSoundboard,
    last_used: Instant,
    bytes: usize,
}

#[derive(Default)]
struct RamCache {
    entries: HashMap<(ServerId, i64), CacheEntry>,
    total_bytes: usize,
}

impl RamCache {
    fn get(&mut self, server: ServerId, sound_id: i64, sha256: &str) -> Option<DecodedSoundboard> {
        let entry = self.entries.get_mut(&(server, sound_id))?;
        if !sha256.is_empty() && entry.sha256 != sha256 {
            return None;
        }
        entry.last_used = Instant::now();
        Some(entry.sound.clone())
    }

    fn insert(&mut self, server: ServerId, sound_id: i64, sha256: String, sound: DecodedSoundboard) {
        let bytes = sound.pcm_l.len() * 4 * if sound.stereo { 2 } else { 1 };
        if let Some(old) = self.entries.remove(&(server, sound_id)) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        while self.total_bytes + bytes > MAX_RAM_CACHE_BYTES && !self.entries.is_empty() {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(&k, _)| k);
            if let Some(k) = oldest {
                if let Some(ev) = self.entries.remove(&k) {
                    self.total_bytes = self.total_bytes.saturating_sub(ev.bytes);
                }
            } else {
                break;
            }
        }
        self.total_bytes += bytes;
        self.entries.insert(
            (server, sound_id),
            CacheEntry { sha256, sound, last_used: Instant::now(), bytes },
        );
    }

    fn remove(&mut self, server: ServerId, sound_id: i64) {
        if let Some(old) = self.entries.remove(&(server, sound_id)) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }
}

fn ram_cache() -> &'static Mutex<RamCache> {
    static CACHE: OnceLock<Mutex<RamCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(RamCache::default()))
}

fn disk_cache_path(server: ServerId, sound_id: i64, sha256: &str) -> Option<PathBuf> {
    let base = crate::core::default_user_data_dir().ok()?;
    let tag: String = sha256.chars().take(12).filter(|c| c.is_ascii_hexdigit()).collect();
    let suffix = if tag.is_empty() { "v0".to_string() } else { tag };
    Some(
        base.join("cache")
            .join("soundboard")
            .join(server.wire())
            .join(format!("{sound_id}_{suffix}.ogg")),
    )
}

fn read_disk_cache(server: ServerId, sound_id: i64, sha256: &str) -> Option<Vec<u8>> {
    let path = disk_cache_path(server, sound_id, sha256)?;
    std::fs::read(path).ok()
}

fn write_disk_cache(server: ServerId, sound_id: i64, sha256: &str, bytes: &[u8]) {
    let Some(path) = disk_cache_path(server, sound_id, sha256) else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("ogg.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

pub fn evict_sound(server: ServerId, sound_id: i64) {
    ram_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(server, sound_id);
}

pub fn on_voice_left() {
    core_sb::stop_all_in_voice();
    ram_cache().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

// ── Per-peer soundboard volume, mute, and master volume ─────────────────────

pub fn set_user_soundboard_volume(uid: Uid, db: f64, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    model.settings.update(cx, |s, cx| s.change(|v| gain::set_soundboard_user_db(v, uid, db), cx));
    let eff = gain::soundboard_effective_gain(model.settings.read(cx).get(), uid) as f32;
    core_sb::set_user_soundboard_volume(uid, eff);
}

pub fn toggle_soundboard_local_mute(uid: Uid, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    model.settings.update(cx, |s, cx| {
        s.change(|v| {
            gain::toggle_soundboard_local_mute(v, uid);
        }, cx)
    });
    let eff = gain::soundboard_effective_gain(model.settings.read(cx).get(), uid) as f32;
    core_sb::set_user_soundboard_volume(uid, eff);
}

pub fn set_soundboard_master_volume(volume: f64, muted_all: bool, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    let vol = volume.clamp(0.0, 2.0);
    model.settings.update(cx, |s, cx| {
        s.change(|v| {
            v.soundboard_master_volume = vol;
            v.soundboard_muted_all = muted_all;
        }, cx)
    });
    core_sb::set_soundboard_master_volume(vol as f32, muted_all);
}

pub fn toggle_soundboard_favorite(server: ServerId, sound_id: i64, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    let key = server.wire();
    model.settings.update(cx, |s, cx| {
        s.change(
            |v| {
                let list = v.soundboard_favorites.entry(key.clone()).or_default();
                if let Some(pos) = list.iter().position(|&id| id == sound_id) {
                    list.remove(pos);
                } else {
                    list.push(sound_id);
                }
                if list.is_empty() {
                    v.soundboard_favorites.remove(&key);
                }
            },
            cx,
        );
    });
}

/// Immediately silence all active local soundboard playback (both in-voice and local preview).
pub fn stop_all_playback() {
    core_sb::stop_all_in_voice();
    core_sb::stop_preview();
}

pub fn apply_saved_gains(model: &Model, uids: &[Uid], cx: &App) {
    let settings = model.settings.read(cx).get();
    core_sb::set_soundboard_master_volume(
        settings.soundboard_master_volume as f32,
        settings.soundboard_muted_all,
    );
    for &uid in uids {
        let eff = gain::soundboard_effective_gain(settings, uid) as f32;
        core_sb::set_user_soundboard_volume(uid, eff);
    }
}

// ── Wire requests ───────────────────────────────────────────────────────────

pub fn list_soundboard(server: ServerId, cx: &mut App) {
    crate::call::call(cx, core_sb::list_soundboard(server.wire()), |res, _| {
        if let Err(e) = res {
            log::warn!("list_soundboard: {e}");
        }
    });
}

pub fn play_soundboard(server: ServerId, sound_id: i64, cx: &mut App) {
    crate::call::call(cx, core_sb::play_soundboard(server.wire(), sound_id), |res, _| {
        if let Err(e) = res {
            log::warn!("play_soundboard: {e}");
        }
    });
}

pub fn update_soundboard(
    server: ServerId,
    sound_id: i64,
    name: String,
    emoji: String,
    volume_percent: i32,
    cx: &mut App,
) {
    crate::call::call(
        cx,
        core_sb::update_soundboard(core_sb::UpdateSoundboardArgs {
            server_id: server.wire(),
            sound_id,
            name,
            emoji,
            volume_percent,
        }),
        |res, _| {
            if let Err(e) = res {
                log::warn!("update_soundboard: {e}");
            }
        },
    );
}

pub fn delete_soundboard(server: ServerId, sound_id: i64, cx: &mut App) {
    crate::call::call(cx, core_sb::delete_soundboard(server.wire(), sound_id), |res, _| {
        if let Err(e) = res {
            log::warn!("delete_soundboard: {e}");
        }
    });
}

pub fn update_soundboard_config(server: ServerId, cfg: SoundboardConfigPayload, cx: &mut App) {
    crate::call::call(
        cx,
        core_sb::update_soundboard_config(core_sb::UpdateSoundboardConfigArgs {
            server_id: server.wire(),
            max_sounds: cfg.max_sounds,
            max_file_bytes: cfg.max_file_bytes,
            max_duration_ms: cfg.max_duration_ms,
            max_concurrent_plays: cfg.max_concurrent_plays,
        }),
        |res, _| {
            if let Err(e) = res {
                log::warn!("update_soundboard_config: {e}");
            }
        },
    );
}

/// Upload an encoded Ogg/Opus soundboard clip via `POST /soundboard`.
pub fn upload_soundboard(
    server: ServerId,
    name: String,
    emoji: String,
    volume_percent: i32,
    ogg_bytes: Vec<u8>,
    on_done: impl FnOnce(Result<SoundboardSoundPayload, String>, &mut App) + 'static,
    cx: &mut App,
) {
    let Some(svc) = CoreAttachmentService::attachments() else {
        on_done(Err("Attachment service not ready.".into()), cx);
        return;
    };
    let server_wire = server.wire();
    let (tx, rx) = futures::channel::oneshot::channel();
    crate::core::spawn_detached(async move {
        let res = svc
            .upload_soundboard(&server_wire, &name, &emoji, volume_percent, ogg_bytes)
            .await
            .map(|u| SoundboardSoundPayload {
                id: u.id,
                name: u.name,
                emoji: u.emoji,
                uploader_uid: u.uploader_uid,
                uploader_name: u.uploader_name,
                created_at: u.created_at,
                duration_ms: u.duration_ms,
                size_bytes: u.size_bytes,
                volume_percent: u.volume_percent,
                sha256: u.sha256,
            })
            .map_err(|e| e.to_string());
        let _ = tx.send(res);
    });
    cx.spawn(async move |cx| {
        let res = rx.await.unwrap_or_else(|_| Err("Upload cancelled.".into()));
        let _ = cx.update(move |cx| on_done(res, cx));
    })
    .detach();
}

// ── Inbound voice relay playback & local preview ────────────────────────────

/// Fetch & decode a soundboard clip (RAM cache -> disk cache -> HTTPS GET).
async fn load_or_fetch_decoded(
    server: ServerId,
    sound_id: i64,
    sha256: String,
) -> Result<DecodedSoundboard, String> {
    if let Some(hit) = ram_cache().lock().unwrap_or_else(|e| e.into_inner()).get(server, sound_id, &sha256) {
        return Ok(hit);
    }
    if let Some(disk_bytes) = read_disk_cache(server, sound_id, &sha256) {
        if let Ok(decoded) = core_sb::decode_ogg_opus(&disk_bytes) {
            ram_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(server, sound_id, sha256, decoded.clone());
            return Ok(decoded);
        }
    }
    let svc = CoreAttachmentService::attachments().ok_or_else(|| "Attachment service not ready".to_string())?;
    let raw = svc
        .fetch_soundboard(&server.wire(), sound_id)
        .await
        .map_err(|e| e.to_string())?;
    write_disk_cache(server, sound_id, &sha256, &raw);
    let decoded = core_sb::decode_ogg_opus(&raw)?;
    ram_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(server, sound_id, sha256, decoded.clone());
    Ok(decoded)
}

/// Handle an authoritative `SOUNDBOARD_PLAY_EVENT` relayed by the community server.
pub fn handle_play_event(model: &Model, ev: &SoundboardPlayEventPayload, cx: &mut App) {
    let server = ServerId::from_wire(&ev.server_id);
    let session = model.live.voice.session.read(cx);
    let Some((conn_server, conn_channel)) = session.connected() else { return };
    if conn_server != server || &*conn_channel != ev.channel_id {
        return;
    }
    let deafened = session.deafened;
    let settings = model.settings.read(cx).get();
    let peer_muted = gain::soundboard_locally_muted(settings, ev.uid);
    let all_muted = settings.soundboard_muted_all;
    let clip_gain = (ev.volume_percent.clamp(10, 200) as f32) / 100.0;

    // Ensure the core mixer has this peer's latest gain applied.
    let eff_user_gain = gain::soundboard_effective_gain(settings, ev.uid) as f32;
    core_sb::set_user_soundboard_volume(ev.uid, eff_user_gain);
    core_sb::set_soundboard_master_volume(
        settings.soundboard_master_volume as f32,
        settings.soundboard_muted_all,
    );

    // If locally muted or deafened: track silently so the player's blue glow ring
    // STILL shows accurately for the clip's duration (with DJ re-triggers) without
    // wasting bandwidth downloading unplayed audio.
    if deafened || peer_muted || all_muted {
        core_sb::track_silent_in_voice(ev.play_id, ev.uid, ev.sound_id, ev.duration_ms.max(100) as u32);
        return;
    }

    // Fast path: RAM cache hit -> 0 ms latency (crisp DJ re-triggering!).
    if let Some(decoded) = ram_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(server, ev.sound_id, &ev.sha256)
    {
        core_sb::play_decoded_in_voice(ev.play_id, ev.uid, ev.sound_id, &decoded, clip_gain);
        return;
    }

    // Slow path: disk cache or HTTPS download off the UI thread.
    let arrived = Instant::now();
    let play_id = ev.play_id;
    let uid = ev.uid;
    let sound_id = ev.sound_id;
    let sha256 = ev.sha256.clone();
    let channel_id = ev.channel_id.clone();
    let (tx, rx) = futures::channel::oneshot::channel();
    crate::core::spawn_detached(async move {
        let res = load_or_fetch_decoded(server, sound_id, sha256).await;
        let _ = tx.send(res);
    });
    cx.spawn(async move |cx| {
        let Ok(Ok(decoded)) = rx.await else { return };
        if arrived.elapsed() > MAX_PLAY_STALENESS {
            return;
        }
        let _ = cx.update(move |cx| {
            let Some(model) = cx.try_global::<Model>() else { return };
            let still_in = model
                .live
                .voice
                .session
                .read(cx)
                .connected()
                .is_some_and(|(s, c)| s == server && &*c == channel_id);
            if still_in && !model.live.voice.session.read(cx).deafened {
                core_sb::play_decoded_in_voice(play_id, uid, sound_id, &decoded, clip_gain);
            }
        });
    })
    .detach();
}

/// Locally audition a server soundboard clip (never broadcasts to voice).
pub fn preview_sound(server: ServerId, sound: SoundboardSoundPayload, cx: &mut App) {
    let output_device = cx.try_global::<Model>().and_then(|m| {
        let s = m.settings.read(cx).get();
        core_sb::set_soundboard_master_volume(s.soundboard_master_volume as f32, s.soundboard_muted_all);
        s.output_device.clone()
    });
    let gain = (sound.volume_percent.clamp(10, 200) as f32) / 100.0;
    if let Some(decoded) = ram_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(server, sound.id, &sound.sha256)
    {
        core_sb::play_preview(decoded, gain, output_device);
        return;
    }
    let sound_id = sound.id;
    let sha256 = sound.sha256;
    crate::core::spawn_detached(async move {
        if let Ok(decoded) = load_or_fetch_decoded(server, sound_id, sha256).await {
            core_sb::play_preview(decoded, gain, output_device);
        }
    });
}

/// Locally audition an arbitrary 48 kHz PCM slice (used by the upload audio cropper).
pub fn preview_pcm(pcm_l: Vec<f32>, pcm_r: Vec<f32>, stereo: bool, gain: f32, cx: &App) {
    if pcm_l.is_empty() {
        return;
    }
    let output_device = cx.try_global::<Model>().and_then(|m| {
        let s = m.settings.read(cx).get();
        core_sb::set_soundboard_master_volume(s.soundboard_master_volume as f32, s.soundboard_muted_all);
        s.output_device.clone()
    });
    let duration_ms = ((pcm_l.len() as u64 * 1000) / 48_000).max(1) as u32;
    let arc_l: Arc<[f32]> = pcm_l.into();
    let arc_r: Arc<[f32]> = if stereo { pcm_r.into() } else { Arc::clone(&arc_l) };
    let sound = DecodedSoundboard { pcm_l: arc_l, pcm_r: arc_r, stereo, rate: 48_000, duration_ms };
    core_sb::play_preview(sound, gain.clamp(0.0, 2.5), output_device);
}

pub fn set_preview_gain(gain: f32) {
    core_sb::set_preview_gain(gain);
}

pub fn stop_preview() {
    core_sb::stop_preview();
}

pub fn preview_progress() -> Option<(usize, usize)> {
    core_sb::preview_progress()
}
