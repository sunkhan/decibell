//! The stream players (`StreamPipManager.tsx`, `streamPipHost.ts`): one decoder per stream, any
//! number of [`VideoView`]s on it.
//!
//! The renderer rendered one persistent `StreamVideoPlayer` and moved its DOM node between the
//! grid tile, the focused view and the mini-player so the decoder survived the moves. Here the
//! video hub already shares one decoder between every [`Viewer`] of a stream, so each place just
//! holds a viewer; what has to survive the moves is that some viewer always exists while the
//! stream is "loaded" (`watching.pip`): this global holds one for it, exactly as
//! `StreamPipManager` kept its player mounted. Loading rules (`StreamPipManager`): focusing a
//! stream loads it; a stream no longer watched or no longer live is unloaded.
//!
//! Also here, because they follow the same stores: the window's fullscreen follows
//! `watching.fullscreen` (the model leaves applying it to the app), and a stream that is no longer
//! live anywhere is removed from the hub (its decoder and textures freed).

use std::collections::HashSet;

use decibell_model::stores::navigation::ActiveView;
use decibell_model::{Model, Uid};
use decibell_video::{VideoHub, Viewer};
use gpui::{App, AppContext as _, Context, Entity, Global, Subscription};

use crate::state::VoiceUi;

pub struct Players {
    /// The loaded stream and the viewer that keeps its decoder alive across views.
    pip: Option<(Uid, Viewer)>,
    /// Streamer whose live decoder is temporarily suspended while the viewer is
    /// actively rewound (keeps at most 1 hardware decoder open at a time).
    rewind_suspended: Option<Uid>,
    /// Owners live anywhere at the last look (to remove the ones that ended from the hub).
    live: HashSet<Uid>,
    fullscreen: bool,
    _subscriptions: Vec<Subscription>,
}

struct Handle(Entity<Players>);
impl Global for Handle {}

/// A viewer of `uid`'s stream: while it lives the hub decodes the stream (one decoder for every
/// viewer of it). Create the new viewer before dropping the old one when a stream moves.
/// Our own stream is marked focus-gated (`set_require_active(true)`) so it only decodes while
/// Decibell is the focused window.
pub fn viewer(uid: Uid, cx: &mut App) -> Viewer {
    let stream = VideoHub::global(cx).stream(&uid.to_string());
    let own = cx.try_global::<Model>().is_some_and(|m| m.auth.read(cx).is_me(uid));
    stream.set_require_active(own);
    stream.viewer()
}

impl Players {
    /// Installed once by [`crate::init`]: creates nothing until a stream is loaded.
    pub fn install(cx: &mut App) {
        if cx.has_global::<Handle>() {
            return;
        }
        let Some(model) = cx.try_global::<Model>().cloned() else { return };
        let ui = VoiceUi::global(cx);
        let entity = cx.new(|cx: &mut Context<Players>| {
            let voice = &model.live.voice;
            let subscriptions = vec![
                cx.observe(&voice.watching, |this, _, cx| this.follow(cx)),
                cx.observe(&voice.streams, |this, _, cx| this.follow(cx)),
                cx.observe(&voice.session, |this, _, cx| this.follow(cx)),
                cx.observe(&model.nav, |this, _, cx| this.follow(cx)),
                cx.observe(&model.dm.list, |this, _, cx| this.follow(cx)),
                cx.observe(&model.settings, |this, _, cx| this.follow(cx)),
                cx.observe(&ui, |this, _, cx| this.follow(cx)),
            ];
            Players { pip: None, rewind_suspended: None, live: HashSet::new(), fullscreen: false, _subscriptions: subscriptions }
        });
        cx.set_global(Handle(entity));
    }

    /// The loaded stream (`pipStream`), if its viewer is held.
    pub fn loaded(cx: &App) -> Option<Uid> {
        cx.try_global::<Handle>().and_then(|h| h.0.read(cx).pip.as_ref().map(|(uid, _)| *uid))
    }

    /// Pause (or resume) the live keeper `Viewer` for `uid` while `FocusView` is actively
    /// displaying a Live Rewind session, ensuring only 1 hardware decoder runs at a time.
    pub fn set_rewind_suspended(uid: Option<Uid>, cx: &mut App) {
        if let Some(h) = cx.try_global::<Handle>().map(|h| h.0.clone()) {
            h.update(cx, |this, cx| {
                if this.rewind_suspended != uid {
                    this.rewind_suspended = uid;
                    this.follow(cx);
                }
            });
        }
    }

    fn follow(&mut self, cx: &mut Context<Self>) {
        let model = Model::global(cx).clone();
        let voice = model.live.voice.clone();
        let (connected, call_peer) = {
            let s = voice.session.read(cx);
            (s.connected(), s.call_peer)
        };
        let in_call = call_peer.is_some();
        let me = model.auth.read(cx).uid;
        let session: HashSet<Uid> =
            voice.streams.read(cx).session(connected.as_ref(), in_call).iter().map(|s| s.owner_uid).collect();
        let (focused, pip, watched, fullscreen) = {
            let w = voice.watching.read(cx);
            (w.focused, w.pip, w.list().to_vec(), w.fullscreen)
        };
        // Focusing a stream loads it into the persistent player.
        let mut next = pip;
        if let Some(focused) = focused
            && next != Some(focused)
        {
            next = Some(focused);
        }
        // A stream no longer watched or no longer live is unloaded.
        if let Some(uid) = next
            && !(watched.contains(&uid) && session.contains(&uid))
        {
            next = None;
        }
        if next != pip {
            voice.watching.update(cx, |w, cx| w.set_pip(next, cx));
        }
        // Hold the keeper only while some surface in the current view actually shows the stream
        // (the voice view, the active DM call stage, or a non-dismissed mini player). When the
        // user navigates to a text channel with the mini player off or dismissed, dropping the
        // keeper stops decoding immediately while keeping the watch and stream audio alive.
        let view = model.nav.read(cx).active_view;
        let dm_peer = model.dm.list.read(cx).active_peer;
        let mini_enabled = model.settings.read(cx).get().mini_player_enabled;
        let dm_shows_stream = call_peer.is_some() && view == ActiveView::Dm && dm_peer == call_peer;
        let away_from_stream = view != ActiveView::Voice && !dm_shows_stream;
        let mini_dismissed = VoiceUi::global(cx).update(cx, |u, cx| u.sync_mini_dismiss(next, away_from_stream, cx));
        let keep_uid = next.filter(|&u| {
            Some(u) != self.rewind_suspended && (!away_from_stream || (mini_enabled && !mini_dismissed))
        });
        match keep_uid {
            Some(uid) if self.pip.as_ref().map(|(u, _)| *u) != Some(uid) => {
                // The new viewer first, then the old one goes. It is never drawn itself (the
                // places that show the stream hold their own): a keeper, so a hidden window still
                // pauses the stream (and an unfocused window pauses our own preview).
                let stream = VideoHub::global(cx).stream(&uid.to_string());
                stream.set_require_active(uid == me && me > 0);
                let viewer = stream.keeper();
                self.pip = Some((uid, viewer));
            }
            None => self.pip = None,
            _ => {}
        }

        // Streams that ended anywhere: their hub entries go (decoder, textures).
        let all: HashSet<Uid> = {
            let streams = voice.streams.read(cx);
            let mut all: HashSet<Uid> = streams.all().map(|(uid, _)| *uid).collect();
            all.extend(streams.session(None, true).iter().map(|s| s.owner_uid));
            all
        };
        let ended: Vec<Uid> = self.live.difference(&all).copied().collect();
        if !ended.is_empty() {
            let hub = VideoHub::global(cx);
            let states = crate::video_events::StreamStates::global(cx);
            for uid in ended {
                hub.remove(&uid.to_string());
                states.update(cx, |s, cx| s.forget(uid, cx));
            }
        }
        self.live = all;

        // The window follows `watching.fullscreen` (StreamViewPanel's `appWindow.setFullscreen`).
        if fullscreen != self.fullscreen {
            self.fullscreen = fullscreen;
            cx.defer(move |cx| {
                for window in cx.windows() {
                    let _ = window.update(cx, |_, window, _| {
                        if window.is_fullscreen() != fullscreen {
                            window.toggle_fullscreen();
                        }
                    });
                }
            });
        }
    }
}
