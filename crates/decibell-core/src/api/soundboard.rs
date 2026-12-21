//! Community soundboard control-plane requests and local audio mixer commands.

use crate::api::CoreError;
use crate::media::ogg_opus::{self, DecodedSoundboard};
use crate::media::soundboard;
use crate::net::connection::build_packet;
use crate::net::proto::{
    packet, SoundboardConfigUpdateRequest, SoundboardDeleteRequest, SoundboardListRequest,
    SoundboardPlayRequest, SoundboardUpdateRequest,
};
use crate::state;

async fn send_for_server(
    server_id: &str,
    pkt_type: packet::Type,
    payload: packet::Payload,
) -> Result<(), CoreError> {
    let state_arc = state::shared();
    let (write_tx, data) = {
        let s = state_arc.lock().await;
        let client = s.communities.get(server_id).ok_or_else(|| {
            CoreError::other(format!("Not connected to community {}", server_id))
        })?;
        let tx = client
            .connection_write_tx()
            .ok_or_else(|| CoreError::other("Community connection lost"))?;
        let pkt = build_packet(pkt_type, payload, None);
        (tx, pkt)
    };

    match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(CoreError::other("Connection closed")),
        Err(_) => Err(CoreError::other("Send timed out")),
    }
}

pub async fn list_soundboard(server_id: String) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &server_id,
            packet::Type::SoundboardListReq,
            packet::Payload::SoundboardListReq(SoundboardListRequest {}),
        )
        .await
    })
    .await
}

pub struct UpdateSoundboardArgs {
    pub server_id: String,
    pub sound_id: i64,
    pub name: String,
    pub emoji: String,
    pub volume_percent: i32,
}

pub async fn update_soundboard(args: UpdateSoundboardArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::SoundboardUpdateReq,
            packet::Payload::SoundboardUpdateReq(SoundboardUpdateRequest {
                sound_id: args.sound_id,
                name: args.name,
                emoji: args.emoji,
                volume_percent: args.volume_percent,
            }),
        )
        .await
    })
    .await
}

pub async fn delete_soundboard(server_id: String, sound_id: i64) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &server_id,
            packet::Type::SoundboardDeleteReq,
            packet::Payload::SoundboardDeleteReq(SoundboardDeleteRequest { sound_id }),
        )
        .await
    })
    .await
}

pub struct UpdateSoundboardConfigArgs {
    pub server_id: String,
    pub max_sounds: i32,
    pub max_file_bytes: i64,
    pub max_duration_ms: i32,
    pub max_concurrent_plays: i32,
}

pub async fn update_soundboard_config(args: UpdateSoundboardConfigArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &args.server_id,
            packet::Type::SoundboardConfigUpdateReq,
            packet::Payload::SoundboardConfigUpdateReq(SoundboardConfigUpdateRequest {
                max_sounds: args.max_sounds,
                max_file_bytes: args.max_file_bytes,
                max_duration_ms: args.max_duration_ms,
                max_concurrent_plays: args.max_concurrent_plays,
            }),
        )
        .await
    })
    .await
}

pub async fn play_soundboard(server_id: String, sound_id: i64) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_for_server(
            &server_id,
            packet::Type::SoundboardPlayReq,
            packet::Payload::SoundboardPlayReq(SoundboardPlayRequest { sound_id }),
        )
        .await
    })
    .await
}

// ── Local codec & audio mixer bindings ──────────────────────────────

pub fn encode_ogg_opus(pcm_l: &[f32], pcm_r: Option<&[f32]>, bitrate_bps: i32) -> Result<Vec<u8>, String> {
    ogg_opus::encode_ogg_opus(pcm_l, pcm_r, bitrate_bps)
}

pub fn decode_ogg_opus(bytes: &[u8]) -> Result<DecodedSoundboard, String> {
    ogg_opus::decode_ogg_opus(bytes)
}

pub fn set_user_soundboard_volume(uid: i64, linear_gain: f32) {
    soundboard::set_user_gain(uid, linear_gain);
}

pub fn set_soundboard_master_volume(volume: f32, muted_all: bool) {
    soundboard::set_master_volume(volume, muted_all);
}

pub fn set_preview_gain(linear_gain: f32) {
    soundboard::set_preview_gain(linear_gain);
}

pub fn play_decoded_in_voice(
    play_id: u64,
    uid: i64,
    sound_id: i64,
    sound: &DecodedSoundboard,
    clip_gain: f32,
) -> bool {
    soundboard::play_in_voice(play_id, uid, sound_id, sound, clip_gain)
}

pub fn track_silent_in_voice(play_id: u64, uid: i64, sound_id: i64, duration_ms: u32) -> bool {
    soundboard::track_silent_in_voice(play_id, uid, sound_id, duration_ms)
}

pub fn stop_all_in_voice() {
    soundboard::stop_all_in_voice();
}

pub fn play_preview(sound: DecodedSoundboard, gain: f32, output_device: Option<String>) {
    soundboard::play_preview(sound, gain, output_device);
}

pub fn stop_preview() {
    soundboard::stop_preview();
}

pub fn preview_progress() -> Option<(usize, usize)> {
    soundboard::preview_progress()
}
