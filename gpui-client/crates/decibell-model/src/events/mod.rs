//! The router: every event the core emits, matched once and handed to the stores.
//!
//! One module per event area, mirroring the renderer's hooks: `auth.rs`
//! (`useAuthEvents`), `servers.rs` (`useServerEvents`), `connection.rs`
//! (`useCentralConnectionStatus`), `users.rs` (`userDirectory.ts`); `todo.rs` lists what
//! the features still to be ported will take, as empty functions with the renderer file
//! each one ports. **Both matches (here and in `users.rs`) name all 87 variants with no
//! wildcard**: a new core event doesn't compile until someone decides where it goes.
//!
//! Called by the pump for each item of a batch, inside one `App::update`
//! (`crate::pump`). Handlers run on the UI thread and only touch stores; anything slow
//! goes through `crate::call`.

pub mod auth;
pub mod calls;
pub mod chat;
pub mod connection;
pub mod dm;
pub mod e2ee;
pub mod friends;
pub mod misc;
pub mod notifications;
pub mod presence;
pub mod servers;
#[cfg(test)]
mod tests;
pub mod todo;
pub mod users;
pub mod voice;

use decibell_core::events::CoreEvent;
use gpui::App;

use crate::Model;
use crate::pump::Incoming;

/// Apply one queued item.
pub fn apply(model: &Model, item: Incoming, cx: &mut App) {
    match item {
        Incoming::Core(event) => route(model, event, cx),
        Incoming::Thumbnail(thumbnail) => todo::m3::stream_thumbnail(model, thumbnail, cx),
    }
}

/// Emit an answer no store keeps to the views that listen for it (`stores/bus.rs`).
fn answer(model: &Model, event: CoreEvent, cx: &mut App) {
    model.answers.update(cx, |_, cx| cx.emit(event));
}

/// Hand `event` to the stores. The users directory sees it first (so a handler that
/// reads a name finds it), then its own area.
pub fn route(model: &Model, event: CoreEvent, cx: &mut App) {
    users::directory(model, &event, cx);
    use CoreEvent as E;
    match event {
        // ── Connections, sign-in, account ──
        E::ConnectionLost(p) => {
            connection::lost(model, &p, cx);
            servers::connection_lost(model, &p, cx);
            dm::connection_lost(model, &p, cx);
        }
        E::ConnectionRestored(p) => {
            connection::restored(model, &p, cx);
            servers::connection_restored(model, &p, cx);
        }
        E::ConnectFailed(p) => {
            connection::connect_failed(model, &p, cx);
            servers::connect_failed(model, &p, cx);
        }
        E::LoginSucceeded(p) => auth::login_succeeded(model, &p, cx),
        E::UserRenamed(p) => auth::user_renamed(model, &p, cx),
        E::AvatarChanged(p) => todo::m3::avatar_changed(model, &p, cx),
        E::LoginFailed(p) => auth::login_failed(model, &p, cx),
        E::RegisterResponded(p) => auth::register_responded(model, &p, cx),
        E::LoggedOut(p) => auth::logged_out(model, &p, cx),
        E::DevicesChanged(p) => todo::m3::devices_changed(model, &p, cx),
        E::SessionTokenUpdated => todo::m2::session_token_updated(model, cx),

        // ── Communities: list, membership, connection ──
        E::ServerListReceived(p) => servers::server_list_received(model, &p, cx),
        E::MembershipsReceived(p) => servers::memberships_received(model, &p, cx),
        E::MembershipAdded(p) => servers::membership_added(model, &p, cx),
        E::MembershipRemoved(p) => servers::membership_removed(model, &p, cx),
        E::CommunityAuthResponded(p) => servers::community_auth_responded(model, &p, cx),

        // ── Messages and channels ──
        E::MessageReceived(p) => todo::m2::message_received(model, p, cx),
        E::ChannelHistoryReceived(p) => todo::m2::channel_history_received(model, p, cx),
        E::ChannelPruned(p) => todo::m2::channel_pruned(model, &p, cx),
        E::ChannelUpdated(p) => {
            servers::channel_updated(model, &p, cx);
            answer(model, E::ChannelUpdated(p), cx);
        }
        E::ChannelWipeResponded(p) => answer(model, E::ChannelWipeResponded(p), cx),
        E::ChannelWiped(p) => todo::m2::channel_wiped(model, &p, cx),

        // ── Friends + presence ──
        E::UserListUpdated(p) => todo::m3::user_list_updated(model, &p, cx),
        E::PresenceDelta(p) => todo::m3::presence_delta(model, &p, cx),
        E::OwnPresence(p) => todo::m3::own_presence(model, &p, cx),
        E::LocalActivityChanged(p) => presence::local_activity_changed(model, &p, cx),
        // The compositor's idle edges, after `CoreIdleSource` subscribed (Wayland).
        E::SystemIdleChanged(p) => {
            let threshold = std::time::Duration::from_secs(u64::from(p.threshold_seconds));
            model.live.presence.auto_away.update(cx, |a, cx| a.pushed(p.idle, threshold, cx));
        }
        E::FriendListReceived(p) => {
            todo::m3::friend_list_received(model, &p, cx);
            crate::actions::annotations::enforce_focused_permission(model, cx);
        }
        E::FriendActionResponded(p) => {
            todo::m3::friend_action_responded(model, &p, cx);
            crate::actions::annotations::enforce_focused_permission(model, cx);
        }

        // ── Members + moderation ──
        E::MemberListReceived(p) => servers::member_list_received(model, &p, cx),
        E::ModActionResponded(p) => {
            servers::mod_action_responded(model, &p, cx);
            answer(model, E::ModActionResponded(p), cx);
        }
        E::ChannelMessageRejected(p) => todo::m2::channel_message_rejected(model, &p, cx),
        E::MembershipRevoked(p) => servers::membership_revoked(model, &p, cx),
        // Also answers: an open member search (Server Settings) patches its loaded pages with
        // the deltas and drops a deleted role's id (`useMemberSearch`'s listeners).
        E::RoleListReceived(p) => {
            servers::role_list_received(model, &p, cx);
            answer(model, E::RoleListReceived(p), cx);
        }
        E::MemberUpsert(p) => {
            servers::member_upsert(model, &p, cx);
            answer(model, E::MemberUpsert(p), cx);
        }
        E::MemberRemove(p) => {
            servers::member_remove(model, &p, cx);
            answer(model, E::MemberRemove(p), cx);
        }
        E::BanListReceived(p) => servers::ban_list_received(model, &p, cx),
        E::ServerMetaUpdated(p) => servers::server_meta_updated(model, &p, cx),
        E::ServerUpdateResponded(p) => answer(model, E::ServerUpdateResponded(p), cx),
        E::AuditLogReceived(p) => answer(model, E::AuditLogReceived(p), cx),
        E::MemberSearchReceived(p) => answer(model, E::MemberSearchReceived(p), cx),
        E::MessageSearchReceived(p) => todo::m2::message_search_received(model, p, cx),
        E::StorageInfoReceived(p) => answer(model, E::StorageInfoReceived(p), cx),
        E::VoiceForceNotify(p) => todo::m3::voice_force_notify(model, &p, cx),

        // ── Roles + permissions, channel management ──
        E::ChannelOverwritesReceived(p) => servers::channel_overwrites_received(model, &p, cx),
        E::RoleActionResponded(p) => {
            servers::role_action_responded(model, &p, cx);
            answer(model, E::RoleActionResponded(p), cx);
        }
        E::ChannelListUpdated(p) => servers::channel_list_updated(model, &p, cx),
        E::ChannelActionResponded(p) => {
            servers::channel_action_responded(model, &p, cx);
            answer(model, E::ChannelActionResponded(p), cx);
        }

        // ── Invites ──
        E::InviteListReceived(p) => servers::invite_list_received(model, &p, cx),
        E::InviteCreateResponded(p) => {
            servers::invite_create_responded(model, &p, cx);
            answer(model, E::InviteCreateResponded(p), cx);
        }
        E::InviteRevokeResponded(p) => servers::invite_revoke_responded(model, &p, cx),

        // ── Voice ──
        E::VoicePresenceUpdated(p) => todo::m3::voice_presence_updated(model, &p, cx),
        E::VoiceStateChanged(p) => todo::m3::voice_state_changed(model, &p, cx),
        E::HotkeyAction(p) => todo::m3::hotkey_action(model, &p, cx),
        E::HotkeysStatus(p) => todo::m3::hotkeys_status(model, &p, cx),
        E::VoiceUserSpeaking(p) => todo::m3::voice_user_speaking(model, &p, cx),
        E::VoiceUserWhispering(p) => voice::voice_user_whispering(model, &p, cx),
        E::VoiceMutedSpeaking(p) => voice::voice_muted_speaking(model, &p, cx),
        E::VoiceStudioMode(p) => voice::voice_studio_mode(model, &p, cx),
        E::VoiceUserStudioMode(p) => voice::voice_user_studio_mode(model, &p, cx),
        E::VoiceEngineState(p) => voice::voice_engine_state(model, &p, cx),
        E::VoiceUserStateChanged(p) => todo::m3::voice_user_state_changed(model, &p, cx),
        E::VoiceInputLevel(p) => todo::m3::voice_input_level(model, &p, cx),
        E::VoicePingUpdated(p) => todo::m3::voice_ping_updated(model, &p, cx),
        E::VoiceConnectionStats(p) => todo::m3::voice_connection_stats(model, &p, cx),
        E::VoiceError(p) => todo::m3::voice_error(model, &p, cx),
        E::AudioDevicesChanged => voice::audio_devices_changed(model, cx),

        // ── Streaming ──
        E::StreamPresenceUpdated(p) => todo::m3::stream_presence_updated(model, &p, cx),
        E::StreamCodecChanged(p) => todo::m3::stream_codec_changed(model, &p, cx),
        E::StreamGpuFallback(p) => todo::m3::stream_gpu_fallback(model, &p, cx),
        E::StreamCaptureEnded => todo::m3::stream_capture_ended(model, cx),
        E::KeyframeRequested => {
            todo::m3::keyframe_requested(model, cx);
            // Also to listeners: a stream fed with pre-encoded frames (`send_video_frame`, the
            // headless stream-from-file step) forces its keyframes itself, as the renderer's
            // WebCodecs path did.
            answer(model, E::KeyframeRequested, cx);
        }
        E::NativeStreamFailed(p) => todo::m3::native_stream_failed(model, &p, cx),
        E::CapsRefreshed => todo::m3::caps_refreshed(model, cx),
        E::TakeoverStateChanged(p) => model.live.voice.takeover.update(cx, |t, cx| t.set(p, cx)),
        E::StreamPluginData(p) => model.plugins.update(cx, |pl, cx| pl.on_inbound_sideband(&p, cx)),
        E::StreamAnnotation(p) => crate::actions::annotations::on_inbound_annotation(model, &p, cx),
        E::StreamAnnotationPolicy(p) => crate::actions::annotations::on_inbound_call_policy(model, &p, cx),

        // ── DMs ──
        E::DmConversationsReceived(p) => todo::m2::dm_conversations_received(model, p, cx),
        E::DmHistoryReceived(p) => todo::m2::dm_history_received(model, p, cx),
        E::DmReadSynced(p) => todo::m2::dm_read_synced(model, &p, cx),
        E::DmMessageDeleteResponded(p) => todo::m2::dm_message_delete_responded(model, &p, cx),
        E::DmMessageDeleted(p) => todo::m2::dm_message_deleted(model, &p, cx),
        E::ChannelMessageDeleteResponded(p) => todo::m2::channel_message_delete_responded(model, &p, cx),
        E::ChannelMessageDeleted(p) => todo::m2::channel_message_deleted(model, &p, cx),
        E::DmMessageEditResponded(p) => todo::m2::dm_message_edit_responded(model, &p, cx),
        E::DmMessageEdited(p) => todo::m2::dm_message_edited(model, p, cx),

        // ── Encryption ──
        E::E2eeStatusChanged(p) => todo::m3::e2ee_status_changed(model, &p, cx),
        E::E2eePeerChanged(p) => todo::m3::e2ee_peer_changed(model, &p, cx),
        E::VoiceE2eeState(p) => todo::m3::voice_e2ee_state(model, &p, cx),
        E::ChannelMessageEditResponded(p) => todo::m2::channel_message_edit_responded(model, &p, cx),
        E::ChannelMessageEdited(p) => todo::m2::channel_message_edited(model, p, cx),

        // ── Server pictures ──
        E::ServerPictureUpdateResponded(p) => {
            servers::server_picture_update_responded(model, &p, cx);
            answer(model, E::ServerPictureUpdateResponded(p), cx);
        }
        E::ServerPictureReceived(p) => servers::server_picture_received(model, p, cx),
        E::ServerPictureChanged(p) => servers::server_picture_changed(model, &p, cx),

        // ── P2P DM calls ──
        E::CallSignal(p) => todo::m3::call_signal(model, &p, cx),
        E::CallConnected(p) => todo::m3::call_connected(model, &p, cx),
        E::CallFailed(p) => todo::m3::call_failed(model, &p, cx),
        E::CallDropped(p) => todo::m3::call_dropped(model, &p, cx),

        // ── Threads & Forums ──
        E::ThreadCreateResponded(p) => {
            servers::thread_create_responded(model, &p, cx);
            answer(model, E::ThreadCreateResponded(p), cx);
        }
        E::ThreadCreated(p) => servers::thread_created(model, &p, cx),
        E::ThreadListReceived(p) => {
            servers::thread_list_received(model, &p, cx);
            answer(model, E::ThreadListReceived(p), cx);
        }
        E::ThreadUpdateResponded(p) => {
            servers::thread_update_responded(model, &p, cx);
            answer(model, E::ThreadUpdateResponded(p), cx);
        }
        E::ThreadUpdated(p) => servers::thread_updated(model, &p, cx),
        E::ThreadDeleteResponded(p) => {
            servers::thread_delete_responded(model, &p, cx);
            answer(model, E::ThreadDeleteResponded(p), cx);
        }
        E::ThreadDeleted(p) => servers::thread_deleted(model, &p, cx),
        E::ThreadMembersReceived(p) => {
            servers::thread_members_received(model, &p, cx);
            answer(model, E::ThreadMembersReceived(p), cx);
        }
        E::ThreadMemberUpdated(p) => servers::thread_member_updated(model, &p, cx),
        E::ForumTagsUpdated(p) => servers::forum_tags_updated(model, &p, cx),

        // ── Notifications, read state, typing ──
        E::ChannelReadSynced(p) => notifications::channel_read_synced(model, &p, cx),
        E::TypingReceived(p) => notifications::typing_received(model, &p, cx),
        E::DmTypingReceived(p) => notifications::dm_typing_received(model, &p, cx),
        E::NotificationSettingsReceived(p) => notifications::notification_settings_received(model, &p, cx),
        E::NotificationSettingUpdated(p) => {
            notifications::notification_setting_updated(model, &p, cx);
            answer(model, E::NotificationSettingUpdated(p), cx);
        }
        E::NotificationSettingSynced(p) => notifications::notification_setting_synced(model, &p, cx),

        // ── Message reactions ──
        E::MessageReactionsUpdated(p) => chat::message_reactions_updated(model, &p, cx),
        E::ReactionActionResponded(p) => chat::reaction_action_responded(model, &p, cx),
        E::ReactionUsersReceived(p) => answer(model, E::ReactionUsersReceived(p), cx),
        E::DmReactionUpdated(p) => dm::dm_reaction_updated(model, &p, cx),
        E::DmReactionActionResponded(p) => dm::dm_reaction_action_responded(model, &p, cx),

        // ── Community soundboards ──
        E::SoundboardListReceived(p) => {
            if p.success {
                let server = crate::ids::ServerId::from_wire(&p.server_id);
                let comm = model.communities.update(cx, |c, cx| c.ensure(server, cx));
                comm.soundboard.update(cx, |sb, cx| sb.set_list(p.sounds.clone(), p.config.clone(), cx));
            }
            answer(model, E::SoundboardListReceived(p), cx);
        }
        E::SoundboardUpsert(p) => {
            let server = crate::ids::ServerId::from_wire(&p.server_id);
            let comm = model.communities.update(cx, |c, cx| c.ensure(server, cx));
            comm.soundboard.update(cx, |sb, cx| sb.upsert(p.sound.clone(), cx));
        }
        E::SoundboardDeleted(p) => {
            let server = crate::ids::ServerId::from_wire(&p.server_id);
            crate::actions::soundboard::evict_sound(server, p.sound_id);
            if let Some(comm) = model.community(server, cx) {
                comm.soundboard.update(cx, |sb, cx| sb.remove(p.sound_id, cx));
            }
        }
        E::SoundboardActionResponded(p) => answer(model, E::SoundboardActionResponded(p), cx),
        E::SoundboardConfigUpdated(p) => {
            let server = crate::ids::ServerId::from_wire(&p.server_id);
            let comm = model.communities.update(cx, |c, cx| c.ensure(server, cx));
            comm.soundboard.update(cx, |sb, cx| sb.set_config(p.config.clone(), cx));
        }
        E::SoundboardConfigUpdateResponded(p) => {
            if p.success {
                let server = crate::ids::ServerId::from_wire(&p.server_id);
                let comm = model.communities.update(cx, |c, cx| c.ensure(server, cx));
                comm.soundboard.update(cx, |sb, cx| sb.set_config(p.config.clone(), cx));
            }
            answer(model, E::SoundboardConfigUpdateResponded(p), cx);
        }
        E::SoundboardPlayEvent(p) => {
            crate::actions::soundboard::handle_play_event(model, &p, cx);
            answer(model, E::SoundboardPlayEvent(p), cx);
        }
        E::SoundboardPlayRejected(p) => {
            if !p.reason.is_empty() {
                model.toasts.update(cx, |t, cx| {
                    t.error("Soundboard", Some(p.reason.clone().into()), cx);
                });
            }
            answer(model, E::SoundboardPlayRejected(p), cx);
        }
        E::SoundboardUserPlaying(p) => {
            if p.uid > 0 {
                model.live.voice.speaking.update(cx, |s, cx| s.set_soundboard(p.uid, p.playing, cx));
            }
        }

        // ── Community server-side clipping & Clips Gallery ──
        E::ClipConfigUpdated(p) => {
            let server = crate::ids::ServerId::from_wire(&p.server_id);
            let comm = model.communities.update(cx, |c, cx| c.ensure(server, cx));
            comm.clips.update(cx, |cl, cx| cl.set_config(p.config.clone(), cx));
        }
        E::ClipConfigUpdateResponded(p) => {
            if p.success {
                let server = crate::ids::ServerId::from_wire(&p.server_id);
                let comm = model.communities.update(cx, |c, cx| c.ensure(server, cx));
                comm.clips.update(cx, |cl, cx| cl.set_config(p.config.clone(), cx));
            }
            answer(model, E::ClipConfigUpdateResponded(p), cx);
        }
        E::ClipCreated(p) => {
            let server = crate::ids::ServerId::from_wire(&p.server_id);
            if p.success {
                if let Some(clip) = p.clip.clone() {
                    let dur = crate::actions::clips::format_clip_duration(clip.duration_ms.max(0) as u64);
                    let size = crate::actions::clips::format_clip_size(clip.size_bytes.max(0) as u64);
                    let fallback: gpui::SharedString = if clip.streamer_name.is_empty() {
                        format!("user_{}", clip.streamer_uid).into()
                    } else {
                        clip.streamer_name.clone().into()
                    };
                    let streamer = model.users.read(cx).name_of(clip.streamer_uid, &fallback).to_string();
                    let app_part = if clip.source_app.trim().is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", clip.source_app.trim())
                    };
                    let clip_for_action = clip.clone();
                    let comm = model.communities.update(cx, |c, cx| c.ensure(server, cx));
                    comm.clips.update(cx, |cl, cx| cl.upsert_my_clip(clip, cx));
                    let action = crate::stores::toasts::ToastAction {
                        label: gpui::SharedString::from("Trim & Publish"),
                        run: std::rc::Rc::new(move |cx| {
                            crate::actions::clips::open_server_clips_tab(
                                server,
                                crate::stores::navigation::ClipsTab::MyClips,
                                cx,
                            );
                            crate::actions::clips::download_and_open_server_private_clip(
                                server,
                                clip_for_action.clone(),
                                |_, _| {},
                                cx,
                            );
                        }),
                    };
                    model.toasts.update(cx, |t, cx| {
                        t.push(
                            crate::stores::toasts::Severity::Success,
                            "Clip saved to My Clips",
                            Some(gpui::SharedString::from(format!("{streamer}{app_part} · {dur} · {size}"))),
                            Some(std::time::Duration::from_secs(8)),
                            Some(action),
                            cx,
                        );
                    });
                }
            } else if !p.message.is_empty() {
                model.toasts.update(cx, |t, cx| {
                    t.error("Couldn't create server clip", Some(p.message.clone().into()), cx);
                });
            }
            answer(model, E::ClipCreated(p), cx);
        }
        E::ClipListReceived(p) => {
            if p.success {
                let server = crate::ids::ServerId::from_wire(&p.server_id);
                let comm = model.communities.update(cx, |c, cx| c.ensure(server, cx));
                comm.clips.update(cx, |cl, cx| {
                    cl.set_lists(
                        p.my_clips.clone(),
                        p.gallery_clips.clone(),
                        p.unshared_clips.clone(),
                        cx,
                    );
                });
            }
            answer(model, E::ClipListReceived(p), cx);
        }
        E::ClipDeleteResponded(p) => {
            if !p.success && !p.message.is_empty() {
                model.toasts.update(cx, |t, cx| {
                    t.error("Couldn't delete clip", Some(p.message.clone().into()), cx);
                });
            }
            answer(model, E::ClipDeleteResponded(p), cx);
        }
        E::ClipDeleted(p) => {
            let server = crate::ids::ServerId::from_wire(&p.server_id);
            if let Some(comm) = model.community(server, cx) {
                comm.clips.update(cx, |cl, cx| cl.remove_clip(p.clip_id, cx));
            }
        }
        E::ClipGalleryUpserted(p) => {
            let server = crate::ids::ServerId::from_wire(&p.server_id);
            let comm = model.communities.update(cx, |c, cx| c.ensure(server, cx));
            comm.clips.update(cx, |cl, cx| cl.upsert_gallery_clip(p.clip.clone(), cx));
        }
        E::StreamClipLimitReached(p) => {
            let body = if p.message.is_empty() {
                format!(
                    "Server clippable stream limit reached ({} max). Server-side clipping is disabled for this stream.",
                    p.max_clippable_streams
                )
            } else {
                p.message.clone()
            };
            model.toasts.update(cx, |t, cx| {
                t.push(
                    crate::stores::toasts::Severity::Warning,
                    "Server clipping limit reached",
                    Some(gpui::SharedString::from(body)),
                    Some(std::time::Duration::from_secs(10)),
                    None,
                    cx,
                );
            });
        }

        // ── Direct P2P file transfers ──
        E::P2pTransferUpdate(snap) => {
            let prev_state = model
                .live
                .transfers
                .read(cx)
                .p2p()
                .iter()
                .find(|x| x.transfer_id == snap.transfer_id)
                .map(|x| x.state);
            let is_new_offer = model.live.transfers.update(cx, |t, cx| t.upsert_p2p(snap.clone(), cx));

            // Insert the session-live inline card in the peer's DM timeline once on first sight
            // (skipping Arc<Message> allocations & slice scans on every 250 ms progress tick).
            if prev_state.is_none() && snap.peer_uid > 0 {
                let fallback_peer: gpui::SharedString = snap.peer_name.clone().into();
                let peer_name = model.name_of(snap.peer_uid, &fallback_peer, cx);
                let (sender_uid, sender_name) = match snap.direction {
                    crate::live::transfers::P2pTransferDirection::Send => {
                        let auth = model.auth.read(cx);
                        (auth.uid, auth.username.clone().unwrap_or_default())
                    }
                    crate::live::transfers::P2pTransferDirection::Receive => (snap.peer_uid, peer_name.clone()),
                };
                crate::actions::dm::unclose_dm(model, snap.peer_uid, cx);
                let slice = model
                    .dm
                    .list
                    .update(cx, |list, cx| list.ensure(snap.peer_uid, peer_name, cx).slice.clone());
                let row = std::sync::Arc::new(crate::chat::Message::p2p_transfer(
                    snap.transfer_id.clone().into(),
                    sender_name,
                    sender_uid,
                    snap.started_at,
                ));
                slice.update(cx, |s, cx| s.ensure_p2p_transfer(row, cx));
            }

            let viewing_peer_dm = model.dm.list.read(cx).displayed() == Some(snap.peer_uid);
            if is_new_offer {
                let fallback: gpui::SharedString = snap.peer_name.clone().into();
                let sender = model.name_of(snap.peer_uid, &fallback, cx);
                let size = crate::live::transfers::format_size(snap.total_bytes);
                let viewing_active = {
                    let list = model.dm.list.read(cx);
                    model.nav.read(cx).active_view == crate::stores::navigation::ActiveView::Dm
                        && list.active_peer == Some(snap.peer_uid)
                        && list.reading() == Some(snap.peer_uid)
                };
                let window_focused = cx.active_window().is_some();
                let dm_muted = model
                    .notifications
                    .read(cx)
                    .is_dm_muted(snap.peer_uid, crate::stores::notifications::unix_now_secs());
                let dnd = crate::stores::notifications::is_dnd(model.live.presence.own.read(cx).display());
                let app_settings = model.settings.read(cx).get();
                let desktop_enabled = app_settings.desktop_notifications_enabled;
                let overlay_notif_enabled =
                    app_settings.overlay.enabled && app_settings.overlay.notifications.enabled;
                let hide_preview = app_settings.hide_notification_preview;

                // Evaluate notifications identically to a normal incoming DM (sound + flash + OS banner).
                let decision = crate::stores::notifications::evaluate_notification(
                    crate::stores::notifications::NotifyInput {
                        is_dm: true,
                        from_self: false,
                        actively_reading: viewing_active && window_focused,
                        window_focused,
                        dnd,
                        muted: dm_muted,
                        level: crate::stores::notifications::NotificationLevel::All,
                        is_mention: false,
                        sound_on_cooldown: false,
                        desktop_notifications_enabled: desktop_enabled || overlay_notif_enabled,
                    },
                );
                if let Some(sound) = decision.play_sound {
                    model.live.cues.update(cx, |c, cx| c.play(sound, cx));
                }
                if decision.flash_window {
                    model.live.cues.update(cx, |c, cx| c.flash(cx));
                }
                if decision.desktop_banner {
                    let notif_body: gpui::SharedString = if hide_preview {
                        format!("{sender} wants to send you files").into()
                    } else if snap.is_folder && snap.file_count > 1 {
                        format!("{sender} wants to send {} files: {} ({size})", snap.file_count, snap.display_name).into()
                    } else {
                        format!("{sender} wants to send a file: {} ({size})", snap.display_name).into()
                    };
                    model.live.desktop_notifications.update(cx, |dn, cx| {
                        dn.show(
                            crate::live::DesktopNotification {
                                tag: format!("p2p-offer:{}", snap.transfer_id).into(),
                                title: sender.clone(),
                                body: notif_body,
                                sender_uid: snap.peer_uid,
                                sender_name: sender.clone(),
                                context_label: "Direct P2P Transfer".into(),
                                is_mention: false,
                                target: crate::live::NotificationNavTarget::Dm { peer: snap.peer_uid },
                            },
                            cx,
                        );
                    });
                }

                // In-app toast when currently focused on a different channel/server (respecting mute/DND).
                if !viewing_peer_dm && !dm_muted && !dnd {
                    let body = if snap.is_folder && snap.file_count > 1 {
                        format!("{} ({} files, {})", snap.display_name, snap.file_count, size)
                    } else {
                        format!("{} ({})", snap.display_name, size)
                    };
                    let peer_uid = snap.peer_uid;
                    let open_name = sender.clone();
                    model.toasts.update(cx, |t, cx| {
                        t.push(
                            crate::stores::toasts::Severity::Info,
                            format!("{sender} wants to send files"),
                            Some(body.into()),
                            Some(std::time::Duration::from_secs(12)),
                            Some(crate::stores::toasts::ToastAction {
                                label: "Open DM".into(),
                                run: std::rc::Rc::new(move |cx| {
                                    crate::actions::dm::open_dm(peer_uid, open_name.clone(), cx);
                                }),
                            }),
                            cx,
                        );
                    });
                }
            } else if snap.direction == crate::live::transfers::P2pTransferDirection::Send
                && snap.state == crate::live::transfers::P2pTransferState::Failed
                && prev_state != Some(crate::live::transfers::P2pTransferState::Failed)
                && !snap.resumable
                && !viewing_peer_dm
                && let Some(reason) = snap.error.as_ref().filter(|r| !r.is_empty())
            {
                // Surface recipient privacy / offline refusals as a toast when not already viewing the DM.
                model.toasts.update(cx, |t, cx| {
                    t.push(
                        crate::stores::toasts::Severity::Info,
                        "P2P transfer unavailable",
                        Some(reason.clone().into()),
                        Some(std::time::Duration::from_secs(7)),
                        None,
                        cx,
                    );
                });
            }
        }
        E::P2pTransferRemoved(p) => {
            let peer_uid = model
                .live
                .transfers
                .read(cx)
                .p2p()
                .iter()
                .find(|x| x.transfer_id == p.transfer_id)
                .map(|x| x.peer_uid);
            model.live.transfers.update(cx, |t, cx| t.remove_p2p(&p.transfer_id, cx));
            if let Some(peer) = peer_uid
                && let Some(slice) = model.dm.list.read(cx).slice(peer).cloned()
            {
                slice.update(cx, |s, cx| s.remove_p2p_transfer(&p.transfer_id, cx));
            }
        }
        E::P2pTransferSettingsUpdated(p) => {
            // Seed current names of whitelisted UIDs into usersStore so renames stay live.
            model.users.update(cx, |u, cx| {
                u.remember(p.whitelist.iter().map(|w| (w.uid, w.username.as_str())), true, cx);
            });
            model.live.transfers.update(cx, |t, cx| t.set_p2p_privacy(p, cx));
        }
    }
}
