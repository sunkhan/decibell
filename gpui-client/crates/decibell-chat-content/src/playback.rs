//! The persistent players (`PersistentVideoLayer.tsx`, `PersistentAudioLayer.tsx`,
//! `audioController.ts`, `videoPlaybackState.ts`, `audioPlaybackState.ts`): one video and one
//! audio attachment play at a time, owned here and not by the message row that started them,
//! so playback goes on while the row is scrolled away, trimmed or re-created.
//!
//! * **What plays** is the model's: `chat.video.active` / `chat.audio.active` (the cards set
//!   them, `crate::player`). This entity follows both: a new active attachment gets a
//!   `decibell_media::Player`, the old one's is dropped (its sound fades out). Leaving the
//!   channel clears both, as the renderer's `clearChannel` does, and forgets the channel's
//!   "Paused at" positions (five per channel are kept while it is open).
//! * **Where the picture is drawn**: in the card itself. The card's surface asks
//!   [`video_stage`] for its element; while the row is not drawn the player is told
//!   ([`Playback::set_visible`]) and decodes without copying or presenting a picture.
//! * **Frames**: a picture costs one present of the kept scene (the video crate's presenter),
//!   never a render. The list is redrawn for the controls only: four times a second while
//!   they show a running time (the audio card always, the video's while the pointer is on
//!   it), and not at all while a video plays with its controls hidden. The controls come and go
//!   in 140 ms (`decibell_ui::motion::transition`): the list is redrawn while that value moves
//!   and never after.
//! * **Timers**, each with a live reason: that 250 ms tick, the three seconds after which a
//!   resting pointer hides the video's controls (and, in fullscreen, the cursor), and the
//!   220 ms a single click waits for a second one.

use std::io::{Read, Seek, SeekFrom};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use decibell_attachments::Attachments;
use decibell_attachments::media::{BlockingMediaReader, MediaReader};
use decibell_media::{Open, Phase, Player, Status};
use decibell_model::chat::{Attachment, strip_spoiler_prefix};
use decibell_model::chat::viewers::{ActiveMedia, MediaMenuKind};
use decibell_model::{ChannelId, Model, ServerId, Uid};
use decibell_ui::motion::{self, Transition};
use decibell_ui::{ActiveTheme as _, Icon, IconName, title_tooltip};
use decibell_video::{VideoHub, VideoView};
use futures::StreamExt as _;
use gpui::{
    AnyElement, App, ClickEvent, Context, Corners, DispatchPhase, Entity, FocusHandle, Global, HitboxBehavior, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, ScrollEvent, SharedString, Subscription, Task, Window,
    canvas, div, prelude::*, px,
};

use crate::style::{ContentStyle, label_in};

/// The time display's and the audio card's refresh (the renderer's `timeupdate` cadence).
const TICK: Duration = Duration::from_millis(250);
/// A resting pointer hides the video's controls after this (`resetIdleTimer`).
const IDLE: Duration = Duration::from_millis(3000);
/// A single click toggles play this long after it, unless a second one came (`handleSingleClick`).
const CLICK: Duration = Duration::from_millis(220);
/// The controls and the fullscreen download button come and go briskly with `ease-out`.
const FADE: Transition = Transition::new(140, motion::EASE_OUT);
/// `translate-y-2`: how far they slide while they fade.
const SLIDE: f32 = 8.;
/// Positions kept per channel (`MAX_PER_CHANNEL`).
const RESUME_PER_CHANNEL: usize = 5;

/// Gives a player its bytes: the attachment service's range reader, or a fixture's memory.
pub type SourceProvider = Rc<dyn Fn(ServerId, i64, &App) -> Option<Box<dyn decibell_media::Source>>>;

/// Which bar a drag belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drag {
    VideoSeek,
    VideoVolume,
    AudioSeek,
    AudioVolume,
}

enum PlaybackWake {
    Status,
    DefaultOutput(decibell_model::actions::voice::DefaultRole),
}

struct Playing {
    media: ActiveMedia,
    player: Player,
    status: Status,
}

pub struct Playback {
    video: Option<Playing>,
    audio: Option<Playing>,
    /// (channel, attachment, microseconds): where each was left, newest last.
    resume: Vec<(ChannelId, i64, i64)>,
    hover: bool,
    idle: bool,
    drag: Option<Drag>,
    pub fullscreen: bool,
    video_visible: bool,
    audio_visible: bool,
    /// Views other than the message lists that draw the active audio attachment's card now (the
    /// search results): its time is mirrored while the lists' verdict or any of these says shown.
    audio_shown_by: std::collections::HashSet<gpui::EntityId>,
    focus: FocusHandle,
    /// Set when a video opens or toggles fullscreen so the mounted stage claims keyboard focus
    /// once on its next render without stealing focus later when the user clicks the composer.
    video_focus_pending: std::cell::Cell<bool>,
    /// The audio cards' focus (`tabIndex={-1}` on `AudioItem`'s wrapper): one handle, tracked by
    /// the card that was pressed last.
    audio_focus: FocusHandle,
    audio_focused: Option<i64>,
    /// The audio attachment whose player failed, with why: its card is taller by that line.
    audio_failed: Option<(i64, SharedString)>,
    /// How opaque the video's controls were drawn last (self-tests).
    controls_drawn: std::cell::Cell<f32>,
    ticker: Option<Task<()>>,
    idle_timer: Option<Task<()>>,
    click_timer: Option<Task<()>>,
    provider: Option<SourceProvider>,
    changed: futures::channel::mpsc::UnboundedSender<PlaybackWake>,
    channel: Option<ChannelId>,
    /// The open DM conversation (`model.dm.list.active_peer`).
    conversation: Option<Uid>,
    volumes: (f64, bool, f64, bool),
    /// The saved name of the device players open their sound on ([`output_device`]).
    output: Option<String>,
    /// Active OS default-output watcher while a player is open on a default role
    /// (Windows / macOS; always None on Linux, at rest, or with an explicit device).
    default_output_watch: Option<(
        decibell_model::actions::voice::DefaultRole,
        decibell_model::actions::voice::DefaultOutputWatch,
    )>,
    /// (channel, attachment, picture): the frame each played video stopped on, newest last
    /// (`setVideoPoster`; as many per channel as positions, gone with the channel).
    posters: Vec<(ChannelId, i64, decibell_video::Still)>,
    /// The channel that was left last: nothing of it is kept, whatever stops after the change.
    left: Option<ChannelId>,
    /// A capture's playing card ([`FixtureStage`]).
    #[cfg(feature = "fixtures")]
    fixture_stage: Option<FixtureStage>,
    _pump: Task<()>,
    _subscriptions: Vec<Subscription>,
}

struct Handle(Entity<Playback>);
impl Global for Handle {}

/// The attachment service's reader, made on the player's thread when the service is there.
struct Lazy {
    pending: Option<std::sync::mpsc::Receiver<Arc<Attachments>>>,
    reader: Option<BlockingMediaReader>,
    server: String,
    id: i64,
}

impl Lazy {
    fn reader(&mut self) -> std::io::Result<&mut BlockingMediaReader> {
        if self.reader.is_none() {
            let service = self
                .pending
                .take()
                .and_then(|pending| pending.recv().ok())
                .ok_or_else(|| std::io::Error::other("Not connected"))?;
            self.reader = Some(MediaReader::new(service, &self.server, self.id).blocking());
        }
        self.reader.as_mut().ok_or_else(|| std::io::Error::other("Not connected"))
    }
}

impl Read for Lazy {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.reader()?.read(buffer)
    }
}

impl Seek for Lazy {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.reader()?.seek(to)
    }
}

fn core_source(server: ServerId, id: i64) -> Box<dyn decibell_media::Source> {
    let (tx, rx) = std::sync::mpsc::channel();
    decibell_model::chat::composer::CoreAttachmentService::with_attachments(move |service| {
        let _ = tx.send(service);
    });
    Box::new(Lazy {
        pending: Some(rx),
        reader: None,
        server: server.wire(),
        id,
    })
}

/// The output device attachment sound plays on, by its saved name (`None`: the system's
/// default). Owner, 2026-11-26: attachments are routed like other people's stream audio: the
/// separate stream-output device when that option is on in Settings → Audio, else the voice
/// output device (`set_separate_stream_output` / `set_output_device` in the core's pipeline).
/// Never Chromium's "default output whatever the settings say" (`electron-quirks.md` row 19).
pub fn output_device(cx: &App) -> Option<String> {
    let model = cx.try_global::<Model>()?;
    let settings = model.settings.read(cx).get();
    if settings.separate_stream_output {
        settings.stream_output_device.clone()
    } else {
        settings.output_device.clone()
    }
}

fn volumes(cx: &App) -> (f64, bool, f64, bool) {
    cx.try_global::<Model>().map_or((1., false, 1., false), |model| {
        let settings = model.settings.read(cx).get();
        (
            settings.media_video_volume.unwrap_or(1.),
            settings.media_video_muted,
            settings.media_audio_volume.unwrap_or(1.),
            settings.media_audio_muted,
        )
    })
}

impl Playback {
    /// Creates the players' owner and makes it follow the model. Once, from the crate's install.
    pub fn init(cx: &mut App) {
        if cx.try_global::<Handle>().is_some() {
            return;
        }
        let Some(model) = cx.try_global::<Model>().cloned() else { return };
        let entity = cx.new(|cx: &mut Context<Playback>| {
            let (changed, mut changes) = futures::channel::mpsc::unbounded::<PlaybackWake>();
            // Every player's "my status changed" and OS default-output notifications land here:
            // one wake for however many.
            let pump = cx.spawn(async move |this, cx| {
                while let Some(first) = changes.next().await {
                    let mut status = false;
                    let mut roles: [bool; 2] = [false; 2];
                    let mut record = |wake: PlaybackWake| match wake {
                        PlaybackWake::Status => status = true,
                        PlaybackWake::DefaultOutput(decibell_model::actions::voice::DefaultRole::Console) => roles[0] = true,
                        PlaybackWake::DefaultOutput(decibell_model::actions::voice::DefaultRole::Communications) => roles[1] = true,
                    };
                    record(first);
                    while let Ok(more) = changes.try_recv() {
                        record(more);
                    }
                    if this
                        .update(cx, |this, cx| {
                            if roles[0] {
                                this.os_default_output_changed(decibell_model::actions::voice::DefaultRole::Console);
                            }
                            if roles[1] {
                                this.os_default_output_changed(decibell_model::actions::voice::DefaultRole::Communications);
                            }
                            if status {
                                this.refresh(cx);
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            let subscriptions = vec![
                cx.observe(&model.chat.video, |this, _, cx| this.follow_video(cx)),
                cx.observe(&model.chat.audio, |this, _, cx| this.follow_audio(cx)),
                cx.observe(&model.nav, |this, nav, cx| {
                    let channel = nav.read(cx).active_channel.clone();
                    this.channel_changed(channel, cx);
                }),
                cx.observe(&model.dm.list, |this, list, cx| {
                    let peer = list.read(cx).active_peer;
                    this.conversation_changed(peer, cx);
                }),
                cx.observe(&model.settings, |this, _, cx| this.volumes_changed(cx)),
            ];
            Playback {
                video: None,
                audio: None,
                resume: Vec::new(),
                hover: false,
                idle: false,
                drag: None,
                fullscreen: false,
                video_visible: true,
                audio_visible: true,
                audio_shown_by: std::collections::HashSet::new(),
                focus: cx.focus_handle(),
                video_focus_pending: std::cell::Cell::new(false),
                audio_focus: cx.focus_handle(),
                audio_focused: None,
                audio_failed: None,
                controls_drawn: std::cell::Cell::new(0.),
                ticker: None,
                idle_timer: None,
                click_timer: None,
                provider: None,
                changed,
                channel: model.nav.read(cx).active_channel.clone(),
                conversation: model.dm.list.read(cx).active_peer,
                volumes: volumes(cx),
                output: output_device(cx),
                default_output_watch: None,
                posters: Vec::new(),
                left: None,
                #[cfg(feature = "fixtures")]
                fixture_stage: None,
                _pump: pump,
                _subscriptions: subscriptions,
            }
        });
        cx.set_global(Handle(entity));
    }

    pub fn global(cx: &App) -> Option<Entity<Playback>> {
        cx.try_global::<Handle>().map(|handle| handle.0.clone())
    }

    /// Shows `stage` as the playing video's stage in its card (a capture, where nothing decodes).
    #[cfg(feature = "fixtures")]
    pub fn show_fixture_stage(&mut self, stage: FixtureStage, cx: &mut Context<Self>) {
        self.fixture_stage = Some(stage);
        cx.notify();
    }

    /// Whether `attachment`'s card shows the stage: it is the playing video (or a fixture's).
    fn has_stage(&self, attachment: i64) -> bool {
        #[cfg(feature = "fixtures")]
        if self.fixture_stage.as_ref().is_some_and(|stage| stage.attachment == attachment) {
            return true;
        }
        self.video.as_ref().is_some_and(|video| video.media.attachment_id == attachment)
    }

    /// What the stage of `attachment` shows (`None`: it is not playing).
    fn stage_facts(&self, attachment: i64, corners: Corners<Pixels>) -> Option<StageFacts> {
        if let Some(video) = self.video.as_ref().filter(|video| video.media.attachment_id == attachment) {
            let black = gpui::black();
            return Some(StageFacts {
                playing: self.video_playing() || (video.status.phase == Phase::Loading && video.player.is_playing()),
                server: video.media.server,
                filename: video.media.filename.clone(),
                duration: video.status.duration,
                position: video.player.position(),
                failed: match &video.status.phase {
                    Phase::Failed(reason) => Some(SharedString::from(reason.clone())),
                    _ => None,
                },
                picture: video
                    .player
                    .viewer()
                    .map(|viewer| VideoView::new(viewer).fit(decibell_video::Fit::Contain).corner_radii(corners).backdrop(black).into_any_element()),
            });
        }
        #[cfg(feature = "fixtures")]
        if let Some(stage) = self.fixture_stage.as_ref().filter(|stage| stage.attachment == attachment) {
            return Some(StageFacts {
                playing: false,
                server: stage.server,
                filename: stage.filename.clone(),
                duration: stage.duration,
                position: stage.position,
                failed: None,
                picture: Some(decibell_video::StillView::new(&stage.still).fit(decibell_video::Fit::Contain).corner_radii(corners).into_any_element()),
            });
        }
        None
    }

    /// Fixtures and self-tests: where players read from instead of the attachment service.
    pub fn set_source_provider(&mut self, provider: SourceProvider) {
        self.provider = Some(provider);
    }

    fn open(&mut self, media: &ActiveMedia, video: bool, cx: &mut Context<Self>) -> Playing {
        let source = self
            .provider
            .as_ref()
            .and_then(|provider| provider(media.server, media.attachment_id, cx))
            .unwrap_or_else(|| core_source(media.server, media.attachment_id));
        let start_at = self
            .resume
            .iter()
            .find(|(channel, id, _)| *channel == media.channel && *id == media.attachment_id)
            .map_or(0, |entry| entry.2);
        let (video_volume, video_muted, audio_volume, audio_muted) = self.volumes;
        let changed = self.changed.clone();
        let player = Player::open(Open {
            source,
            video: video.then(|| VideoHub::global(cx)),
            // Never a uid: the hub's live streams are keyed by those.
            key: format!("media:{}:{}", media.server.wire(), media.attachment_id),
            output: decibell_media::device_output(self.output.clone()),
            start_at,
            play: true,
            volume: if video { video_volume } else { audio_volume } as f32,
            muted: if video { video_muted } else { audio_muted },
            on_change: Box::new(move || {
                let _ = changed.unbounded_send(PlaybackWake::Status);
            }),
        });
        let status = player.status();
        Playing {
            media: media.clone(),
            player,
            status,
        }
    }

    /// Keeps where a player was, for "Paused at" and the next play of the same attachment.
    fn remember(&mut self, playing: &Playing) {
        let position = match playing.status.phase {
            Phase::Ended | Phase::Failed(_) | Phase::Loading => 0,
            _ => playing.player.position(),
        };
        let (channel, id) = (playing.media.channel.clone(), playing.media.attachment_id);
        if self.left.as_ref() == Some(&channel) {
            // Stopped by leaving its channel (`clearChannel` drops the channel's entries).
            self.resume.retain(|entry| entry.0 != channel);
            self.posters.retain(|entry| entry.0 != channel);
            return;
        }
        // The frame a video stopped on becomes its card's poster (`PersistentVideoLayer`'s
        // unmount capture): the slot the picture is in, kept; nothing is read back.
        if playing.status.video.is_some()
            && playing.status.has_picture
            && let Some(still) = playing.player.still()
        {
            self.posters.retain(|entry| !(entry.0 == channel && entry.1 == id));
            self.posters.push((channel.clone(), id, still));
            if self.posters.iter().filter(|entry| entry.0 == channel).count() > RESUME_PER_CHANNEL
                && let Some(oldest) = self.posters.iter().position(|entry| entry.0 == channel)
            {
                self.posters.remove(oldest);
            }
        }
        self.resume.retain(|entry| !(entry.0 == channel && entry.1 == id));
        self.resume.push((channel.clone(), id, position));
        let kept = self.resume.iter().filter(|entry| entry.0 == channel).count();
        if kept > RESUME_PER_CHANNEL
            && let Some(oldest) = self.resume.iter().position(|entry| entry.0 == channel)
        {
            self.resume.remove(oldest);
        }
    }

    fn follow_video(&mut self, cx: &mut Context<Self>) {
        let Some(model) = cx.try_global::<Model>().cloned() else { return };
        let active = model.chat.video.read(cx).active.clone();
        if self.video.as_ref().map(|playing| &playing.media) == active.as_ref() {
            return;
        }
        if let Some(old) = self.video.take() {
            self.remember(&old);
        }
        self.hover = false;
        self.idle = false;
        self.drag = None;
        self.video_visible = true;
        self.video = active.map(|media| self.open(&media, true, cx));
        self.video_focus_pending.set(self.video.is_some());
        if self.video.is_none() && self.fullscreen {
            self.fullscreen = false;
        }
        self.timers(cx);
        self.sync_default_output_watch();
        cx.notify();
    }

    fn follow_audio(&mut self, cx: &mut Context<Self>) {
        let Some(model) = cx.try_global::<Model>().cloned() else { return };
        let (active, wanted) = {
            let audio = model.chat.audio.read(cx);
            (audio.active.clone(), audio.playing)
        };
        if self.audio.as_ref().map(|playing| &playing.media) != active.as_ref() {
            if let Some(old) = self.audio.take() {
                self.remember(&old);
            }
            self.audio_visible = true;
            self.audio = active.map(|media| self.open(&media, false, cx));
            self.mirror_audio(cx);
            self.audio_failure(cx);
        } else if let Some(playing) = &self.audio
            && playing.player.is_playing() != wanted
            && !matches!(playing.status.phase, Phase::Loading | Phase::Failed(_))
        {
            // The card's play button flipped the mirrored state (`audioToggle`).
            playing.player.toggle();
        }
        self.timers(cx);
        self.sync_default_output_watch();
    }

    /// Leaving a channel stops what plays in it (`clearChannel`).
    fn channel_changed(&mut self, channel: Option<ChannelId>, cx: &mut Context<Self>) {
        if channel == self.channel {
            return;
        }
        let left = std::mem::replace(&mut self.channel, channel);
        let Some(model) = cx.try_global::<Model>().cloned() else { return };
        model.chat.video.update(cx, |video, cx| video.set_active(None, cx));
        model.chat.audio.update(cx, |audio, cx| audio.set_active(None, cx));
        if let Some(left) = &left {
            self.resume.retain(|entry| entry.0 != *left);
            self.posters.retain(|entry| entry.0 != *left);
        }
        self.left = left;
    }

    /// Another DM conversation was opened (or the open one closed): what plays stops, as on a
    /// channel change. A conversation holds no attachments, so there is no position of its own
    /// to forget.
    fn conversation_changed(&mut self, peer: Option<Uid>, cx: &mut Context<Self>) {
        if peer == self.conversation {
            return;
        }
        self.conversation = peer;
        let Some(model) = cx.try_global::<Model>().cloned() else { return };
        model.chat.video.update(cx, |video, cx| video.set_active(None, cx));
        model.chat.audio.update(cx, |audio, cx| audio.set_active(None, cx));
    }

    /// Keeps `audio_failed` in step with the audio player; the card's height follows it.
    fn audio_failure(&mut self, cx: &mut Context<Self>) {
        let failed = self.audio.as_ref().and_then(|audio| match &audio.status.phase {
            Phase::Failed(reason) => Some((audio.media.attachment_id, SharedString::from(reason.clone()))),
            _ => None,
        });
        if failed != self.audio_failed {
            self.audio_failed = failed;
            decibell_chat::invalidate_slots(cx);
            cx.notify();
        }
    }

    /// Settings → Audio changed which device attachment sound belongs on (the device, the
    /// separate-stream-output switch, or the device behind it): what plays moves there, without
    /// a pop and without the picture waiting (`Player::set_output`).
    fn output_changed(&mut self, cx: &mut Context<Self>) {
        let now = output_device(cx);
        if now == self.output {
            return;
        }
        self.output = now;
        self.sync_default_output_watch();
        for playing in self.video.iter().chain(&self.audio) {
            playing.player.set_output(decibell_media::device_output(self.output.clone()));
        }
    }

    /// Keep an OS default-output watcher alive only while a player is open on a
    /// default device (Windows / macOS; no-op on Linux or with an explicit device).
    fn sync_default_output_watch(&mut self) {
        use decibell_model::actions::voice::{followed_default_role, watch_default_output};
        let active = self.video.is_some() || self.audio.is_some();
        let want = active.then(|| followed_default_role(self.output.as_deref())).flatten();
        if self.default_output_watch.as_ref().map(|(r, _)| *r) == want {
            return;
        }
        self.default_output_watch = None;
        if let Some(role) = want {
            let tx = self.changed.clone();
            if let Some(watch) = watch_default_output(move |changed| {
                if changed == role {
                    let _ = tx.unbounded_send(PlaybackWake::DefaultOutput(changed));
                }
            }) {
                self.default_output_watch = Some((role, watch));
            }
        }
    }

    /// The OS default output for `role` changed while playback follows it: move
    /// active players smoothly to the new endpoint.
    fn os_default_output_changed(&mut self, role: decibell_model::actions::voice::DefaultRole) {
        if decibell_model::actions::voice::followed_default_role(self.output.as_deref()) != Some(role) {
            return;
        }
        for playing in self.video.iter().chain(&self.audio) {
            playing.player.set_output(decibell_media::device_output(self.output.clone()));
        }
    }

    fn volumes_changed(&mut self, cx: &mut Context<Self>) {
        self.output_changed(cx);
        let now = volumes(cx);
        if now == self.volumes {
            return;
        }
        self.volumes = now;
        if let Some(video) = &self.video {
            video.player.set_volume(now.0 as f32, now.1);
        }
        if let Some(audio) = &self.audio {
            audio.player.set_volume(now.2 as f32, now.3);
        }
        cx.notify();
    }

    /// A player's status changed (its thread said so).
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        if let Some(video) = &mut self.video {
            let status = video.player.status();
            if status != video.status {
                video.status = status;
                changed = true;
            }
        }
        if let Some(audio) = &mut self.audio {
            let status = audio.player.status();
            if status != audio.status {
                audio.status = status;
                changed = true;
            }
        }
        if changed {
            self.mirror_audio(cx);
            self.audio_failure(cx);
            self.timers(cx);
            cx.notify();
        }
    }

    /// The audio card draws from the model's mirrored state (`activeAudioStore`).
    fn mirror_audio(&mut self, cx: &mut Context<Self>) {
        let Some(audio) = &self.audio else { return };
        let Some(model) = cx.try_global::<Model>().cloned() else { return };
        let playing = audio.status.phase == Phase::Playing || (audio.status.phase == Phase::Loading && audio.player.is_playing());
        let time = audio.player.position() as f64 / 1e6;
        let duration = audio.status.duration as f64 / 1e6;
        model
            .chat
            .audio
            .update(cx, |store, cx| store.set_playback(Some(playing), Some(time), Some(duration), cx));
    }

    fn video_playing(&self) -> bool {
        self.video.as_ref().is_some_and(|video| video.status.phase == Phase::Playing)
    }

    /// `controlsVisible`: paused, scrubbing, or the pointer moved on the video lately.
    fn controls_visible(&self) -> bool {
        !self.video_playing() || self.drag == Some(Drag::VideoSeek) || (self.hover && !self.idle)
    }

    /// Starts and stops the tick with its reason.
    fn timers(&mut self, cx: &mut Context<Self>) {
        let video = self.video_playing() && (self.video_visible || self.fullscreen) && self.controls_visible();
        let audio = self.audio_shown() && self.audio.as_ref().is_some_and(|audio| audio.status.phase == Phase::Playing);
        if video || audio || self.drag.is_some() {
            if self.ticker.is_none() {
                self.ticker = Some(cx.spawn(async |this, cx| {
                    loop {
                        cx.background_executor().timer(TICK).await;
                        if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                            break;
                        }
                    }
                }));
            }
        } else {
            self.ticker = None;
        }
        if !self.video_playing() {
            self.idle_timer = None;
            self.idle = false;
        }
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        self.mirror_audio(cx);
        if self.video.is_some() && self.controls_visible() {
            cx.notify();
        }
    }

    /// The pointer moved on the video (`resetIdleTimer`).
    fn poke(&mut self, cx: &mut Context<Self>) {
        let shown = self.controls_visible();
        self.hover = true;
        self.idle = false;
        if self.video_playing() {
            self.idle_timer = Some(cx.spawn(async |this, cx| {
                cx.background_executor().timer(IDLE).await;
                let _ = this.update(cx, |this, cx| {
                    this.idle = true;
                    this.idle_timer = None;
                    if this.fullscreen && this.video_playing() && this.drag.is_none() {
                        // `cursor-none` while playing, hovered and idle.
                        cx.hide_cursor_until_mouse_moves();
                    }
                    this.timers(cx);
                    cx.notify();
                });
            }));
        }
        if shown != self.controls_visible() {
            self.timers(cx);
            cx.notify();
        }
    }

    fn set_hover(&mut self, hover: bool, cx: &mut Context<Self>) {
        if hover {
            return self.poke(cx);
        }
        if self.hover {
            self.hover = false;
            self.timers(cx);
            cx.notify();
        }
    }

    /// The list says which rows it draws: a player whose row is not among them shows nothing.
    pub fn set_visible(&mut self, video: Option<bool>, audio: Option<bool>, cx: &mut Context<Self>) {
        if let Some(visible) = video
            && visible != self.video_visible
        {
            self.video_visible = visible;
            if let Some(playing) = &self.video {
                playing.player.set_visible(visible || self.fullscreen);
            }
            self.timers(cx);
        }
        if let Some(visible) = audio
            && visible != self.audio_visible
        {
            let was = self.audio_shown();
            self.audio_visible = visible;
            self.timers(cx);
            if self.audio_shown() && !was {
                self.mirror_audio(cx);
            }
        }
    }

    /// `owner` (a view other than the message lists: the search results) draws the active audio
    /// attachment's card now, or no longer does (a closed view says so as it goes).
    pub fn show_audio_in(&mut self, owner: gpui::EntityId, shown: bool, cx: &mut Context<Self>) {
        let was = self.audio_shown();
        let changed = if shown { self.audio_shown_by.insert(owner) } else { self.audio_shown_by.remove(&owner) };
        if changed && self.audio_shown() != was {
            self.timers(cx);
            if self.audio_shown() {
                self.mirror_audio(cx);
            }
        }
    }

    /// Whether the active audio attachment's card is drawn anywhere (its time is mirrored then).
    fn audio_shown(&self) -> bool {
        self.audio_visible || !self.audio_shown_by.is_empty()
    }

    pub fn active_ids(&self) -> (Option<i64>, Option<i64>) {
        (
            self.video.as_ref().map(|playing| playing.media.attachment_id),
            self.audio.as_ref().map(|playing| playing.media.attachment_id),
        )
    }

    /// Where an attachment that is not playing was left ("Paused at 0:06"), microseconds.
    pub fn paused_at(&self, channel: &ChannelId, attachment: i64) -> Option<i64> {
        self.resume
            .iter()
            .find(|entry| entry.0 == *channel && entry.1 == attachment && entry.2 > 0)
            .map(|entry| entry.2)
    }

    /// Why the audio attachment cannot be played, if it is the active one and failed.
    pub fn audio_error(&self, attachment: i64) -> Option<SharedString> {
        self.audio_failed.as_ref().filter(|failed| failed.0 == attachment).map(|failed| failed.1.clone())
    }

    /// The audio attachment whose player failed, and why (the card's "Failed to load" line).
    pub fn failed_audio(&self) -> Option<&(i64, SharedString)> {
        self.audio_failed.as_ref()
    }

    /// Opens the failed audio attachment's player again (its play button, Space on its card).
    pub fn retry_audio(&mut self, cx: &mut Context<Self>) {
        if let Some(old) = self.audio.take() {
            self.audio = Some(self.open(&old.media, false, cx));
            self.mirror_audio(cx);
            self.audio_failure(cx);
            self.timers(cx);
            cx.notify();
        }
    }

    /// Moves keyboard focus to the active video stage so hotkeys (Space, arrows, F, Escape)
    /// work immediately without needing an extra click on the picture.
    pub fn focus_video(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.video_focus_pending.set(true);
        window.focus(&self.focus, cx);
    }

    /// The audio cards' focus handle, and the card that tracks it.
    pub fn audio_focus(&self) -> (&FocusHandle, Option<i64>) {
        (&self.audio_focus, self.audio_focused)
    }

    /// A press on an audio card: the keys go to it (`onMouseDownCapture` → `focus()`).
    pub fn focus_audio(&mut self, attachment: i64, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.audio_focus, cx);
        if self.audio_focused != Some(attachment) {
            self.audio_focused = Some(attachment);
            cx.notify();
        }
    }

    /// Whether the video's controls are wanted (`controlsVisible`), and how opaque they were
    /// drawn last: 1 shown, 0 gone, in between while they fade (self-tests).
    /// The volumes a player starts with: (video, video muted, audio, audio muted) (self-tests).
    pub fn volumes(&self) -> (f64, bool, f64, bool) {
        self.volumes
    }

    pub fn controls(&self) -> (bool, f32) {
        (self.video.is_some() && self.controls_visible(), self.controls_drawn.get())
    }

    /// What the controls follow: (the pointer on the video, idle there, playing, fullscreen)
    /// (self-tests, to say why the controls are where they are).
    pub fn pointer_state(&self) -> (bool, bool, bool, bool) {
        (self.hover, self.idle, self.video_playing(), self.fullscreen)
    }

    /// The playing video's position and duration, microseconds (self-tests).
    pub fn video_times(&self) -> (i64, i64) {
        self.video.as_ref().map_or((0, 0), |video| (video.player.position(), video.status.duration))
    }

    pub fn video_phase(&self) -> Option<Phase> {
        self.video.as_ref().map(|video| video.status.phase.clone())
    }

    /// The playing video's counters and what the player reports of the file (`media_perf`).
    pub fn video_report(&self) -> Option<(decibell_media::PlayStats, Status)> {
        self.video.as_ref().map(|video| (video.player.stats(), video.player.status()))
    }

    pub fn seek_video_to(&mut self, micros: i64, cx: &mut Context<Self>) {
        self.seek_video(micros, cx);
    }

    fn toggle_video(&mut self, cx: &mut Context<Self>) {
        self.click_timer = None;
        if let Some(video) = &self.video {
            video.player.toggle();
        }
        self.timers(cx);
    }

    fn seek_video(&mut self, micros: i64, cx: &mut Context<Self>) {
        if let Some(video) = &self.video {
            video.player.seek(micros);
            cx.notify();
        }
    }

    /// `audioSeek`.
    pub fn seek_audio(&mut self, ratio: f32, cx: &mut Context<Self>) {
        if let Some(audio) = &self.audio
            && audio.status.duration > 0
        {
            audio.player.seek((ratio.clamp(0., 1.) as f64 * audio.status.duration as f64) as i64);
            self.mirror_audio(cx);
        }
    }

    fn set_fullscreen(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.video.is_none() && on {
            return;
        }
        self.fullscreen = on;
        if window.is_fullscreen() != on {
            window.toggle_fullscreen();
        }
        if let Some(video) = &self.video {
            video.player.set_visible(on || self.video_visible);
            self.video_focus_pending.set(true);
            window.focus(&self.focus, cx);
        }
        self.timers(cx);
        self.sync_default_output_watch();
        cx.notify();
    }

    /// The video card's keys (`handleKey`): space, the arrows (5 s), F, and Escape in fullscreen.
    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(video) = &self.video else { return false };
        match event.keystroke.key.as_str() {
            "space" if !event.is_held => self.toggle_video(cx),
            "space" => {}
            key @ ("left" | "right") => {
                let delta = if key == "right" { 5_000_000 } else { -5_000_000 };
                let target = (video.player.position() + delta).clamp(0, video.status.duration.max(0));
                self.seek_video(target, cx);
            }
            "f" if !event.is_held => self.set_fullscreen(!self.fullscreen, window, cx),
            "f" => {}
            "escape" if self.fullscreen => self.set_fullscreen(false, window, cx),
            _ => return false,
        }
        true
    }

    fn click(&mut self, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        // GPUI also synthesizes `ClickEvent::Keyboard` on Space/Enter key-up for focused elements
        // with `on_click`. `key()` already handles Space on key-down, so letting keyboard clicks
        // schedule the 220 ms `CLICK` timer would toggle playback a second time right after pause.
        if matches!(event, ClickEvent::Keyboard(_)) {
            return;
        }
        if event.click_count() >= 2 {
            // The second click cancels the first one's toggle and goes fullscreen instead.
            self.click_timer = None;
            let on = !self.fullscreen;
            self.set_fullscreen(on, window, cx);
        } else if self.click_timer.is_none() {
            self.click_timer = Some(cx.spawn(async |this, cx| {
                cx.background_executor().timer(CLICK).await;
                let _ = this.update(cx, |this, cx| {
                    this.click_timer = None;
                    this.toggle_video(cx);
                });
            }));
        }
    }

    fn retry_video(&mut self, cx: &mut Context<Self>) {
        if let Some(old) = self.video.take() {
            self.video = Some(self.open(&old.media, true, cx));
            cx.notify();
        }
    }
}

fn clock(micros: i64) -> String {
    let seconds = (micros.max(0) / 1_000_000) as u64;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// The frame a played video stopped on, for its card at rest (`getCachedVideo(…).posterUrl`).
pub fn poster(channel: &ChannelId, attachment: i64, cx: &App) -> Option<decibell_video::Still> {
    let playback = Playback::global(cx)?.read(cx);
    playback
        .posters
        .iter()
        .find(|entry| entry.0 == *channel && entry.1 == attachment)
        .map(|entry| entry.2.clone())
}

/// Whether the persistent video player currently owns this attachment's inline/fullscreen stage.
pub fn is_stage_active(attachment: i64, cx: &App) -> bool {
    Playback::global(cx).is_some_and(|playback| playback.read(cx).has_stage(attachment))
}

/// Formatted timestamp (`0:14`) where a video attachment was left part-way.
pub fn paused_clock(channel: &ChannelId, attachment: i64, cx: &App) -> Option<String> {
    let at = Playback::global(cx)?.read(cx).paused_at(channel, attachment)?;
    (at >= 1_000_000).then(|| clock(at))
}

/// "Paused at 0:06" for a video card's bar, when that attachment was left part-way.
#[allow(dead_code)]
pub fn paused_label(channel: &ChannelId, attachment: i64, cx: &App) -> Option<String> {
    paused_clock(channel, attachment, cx).map(|at| format!("Paused at {at}"))
}

/// Where on a bar the pointer is, 0.0 to 1.0.
type OnRatio = Rc<dyn Fn(f32, &mut Window, &mut App)>;
/// A wheel step over a bar: up or down.
type OnWheel = Rc<dyn Fn(bool, &mut Window, &mut App)>;

/// A bar that reports where on it the pointer is while the button is held (the scrub and
/// volume tracks: `onScrubDown` and friends follow the mouse over the whole window).
fn track(
    kind: Drag,
    playback: Entity<Playback>,
    on_ratio: OnRatio,
    on_wheel: Option<OnWheel>,
) -> impl IntoElement {
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |bounds, hitbox, window, _| {
            window.set_cursor_style(gpui::CursorStyle::PointingHand, &hitbox);
            let ratio = move |x: Pixels| ((x - bounds.left()) / bounds.size.width).clamp(0., 1.);
            {
                let (playback, hitbox, on_ratio) = (playback.clone(), hitbox.clone(), on_ratio.clone());
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble || event.button != MouseButton::Left || !hitbox.is_hovered(window) {
                        return;
                    }
                    playback.update(cx, |playback, cx| {
                        playback.drag = Some(kind);
                        playback.timers(cx);
                    });
                    window.capture_pointer(hitbox.id);
                    on_ratio(ratio(event.position.x), window, cx);
                    cx.stop_propagation();
                });
            }
            {
                let (playback, on_ratio) = (playback.clone(), on_ratio.clone());
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble && playback.read(cx).drag == Some(kind) {
                        on_ratio(ratio(event.position.x), window, cx);
                    }
                });
            }
            {
                let playback = playback.clone();
                window.on_mouse_event(move |_: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble || playback.read(cx).drag != Some(kind) {
                        return;
                    }
                    window.release_pointer();
                    playback.update(cx, |playback, cx| {
                        playback.drag = None;
                        playback.timers(cx);
                        cx.notify();
                    });
                });
            }
            if let Some(on_wheel) = on_wheel.clone() {
                let hitbox = hitbox.clone();
                window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble || !hitbox.should_handle_scroll(window) {
                        return;
                    }
                    let delta = event.delta.pixel_delta(px(20.)).y;
                    if delta == px(0.) {
                        return;
                    }
                    // The volume, not the chat's scroll position.
                    cx.stop_propagation();
                    on_wheel(delta > px(0.), window, cx);
                });
            }
        },
    )
    .absolute()
    .inset_0()
}

fn set_video_volume(volume: f64, cx: &mut App) {
    // `handleVolumeMouse`: zero mutes, anything else unmutes.
    let volume = volume.clamp(0., 1.);
    if let Some(model) = cx.try_global::<Model>().cloned() {
        model.settings.update(cx, |settings, cx| {
            settings.change(
                |values| {
                    values.media_video_volume = Some(volume);
                    values.media_video_muted = volume == 0.;
                },
                cx,
            )
        });
    }
}

/// `audioSetVolume`: works before anything plays.
pub fn set_audio_volume(volume: f64, cx: &mut App) {
    let volume = volume.clamp(0., 1.);
    if let Some(model) = cx.try_global::<Model>().cloned() {
        model.settings.update(cx, |settings, cx| {
            settings.change(
                |values| {
                    values.media_audio_volume = Some(volume);
                    values.media_audio_muted = volume == 0.;
                },
                cx,
            )
        });
    }
}

/// The audio card's scrub track (only the active attachment's, once its duration is known).
pub fn audio_scrub(attachment: i64, cx: &App) -> Option<AnyElement> {
    let playback = Playback::global(cx)?;
    let state = playback.read(cx);
    let audio = state.audio.as_ref().filter(|audio| audio.media.attachment_id == attachment)?;
    if audio.status.duration <= 0 {
        return None;
    }
    let target = playback.clone();
    Some(
        track(
            Drag::AudioSeek,
            playback,
            Rc::new(move |ratio, _, cx| target.update(cx, |playback, cx| playback.seek_audio(ratio, cx))),
            None,
        )
        .into_any_element(),
    )
}

/// The audio card's volume track: a drag sets it, the wheel steps it by 5 %.
pub fn audio_volume_track(cx: &App) -> Option<AnyElement> {
    let playback = Playback::global(cx)?;
    Some(
        track(
            Drag::AudioVolume,
            playback,
            Rc::new(|ratio, _, cx| set_audio_volume(ratio as f64, cx)),
            Some(Rc::new(|up, _, cx| {
                let (_, _, volume, muted) = volumes(cx);
                let shown = if muted { 0. } else { volume };
                set_audio_volume(shown + if up { 0.05 } else { -0.05 }, cx);
            })),
        )
        .into_any_element(),
    )
}

fn icon_button(
    id: &'static str,
    icon: IconName,
    title: &'static str,
    color: gpui::Hsla,
    fullscreen: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let _ = cx;
    let size = if fullscreen { 32. } else { 28. };
    let icon_px = if fullscreen { 15. } else { 14. };
    div()
        .id(id)
        .size(px(size))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .cursor_pointer()
        .hover(|style| style.bg(gpui::white().opacity(0.11)))
        .tooltip(title_tooltip(title))
        .child(Icon::new(icon).size(px(icon_px)).color(color))
        .when(decibell_harness::probes::enabled(), |button| button.relative().children(crate::player::probe(id)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_click(window, cx)
        })
}

/// Crisp solid micro-dot thumb at a bar's fill end, revealed while the pointer hovers the bar.
pub fn thumb(ratio: f32, size: f32, fill: gpui::Hsla, ring: bool, group: impl Into<SharedString>, _cx: &App) -> gpui::Div {
    div()
        .absolute()
        .left(gpui::relative(ratio.clamp(0., 1.)))
        .ml(px(-size / 2.))
        .size(px(size))
        .rounded_full()
        .bg(fill)
        .when(ring, |thumb| {
            thumb.border_1().border_color(gpui::hsla(225. / 360., 0.28, 0.04, 0.9))
        })
        .opacity(0.)
        .group_hover(group, |style| style.opacity(1.))
}

fn bar(ratio: f32, fill_color: gpui::Hsla, group: &'static str, cx: &App) -> gpui::Div {
    let theme = cx.theme();
    div()
        .group(group)
        .relative()
        .h(px(14.))
        .flex()
        .items_center()
        .child(div().absolute().left_0().right_0().h(px(3.)).rounded_full().bg(gpui::white().opacity(0.14)))
        .child(div().absolute().left_0().h(px(3.)).w(gpui::relative(ratio.clamp(0., 1.))).rounded_full().bg(fill_color))
        .child(thumb(ratio, 10., theme.color_text_bright, true, group, cx))
        .children(crate::player::probe(group))
}

/// A playing video's stage for a capture: its picture a fixed still, paused at `position` of
/// `duration` (microseconds), so the controls are up.
#[cfg(feature = "fixtures")]
pub struct FixtureStage {
    pub attachment: i64,
    pub server: ServerId,
    pub filename: SharedString,
    pub still: decibell_video::Still,
    pub position: i64,
    pub duration: i64,
}

/// What a stage shows, from the playing video or a [`FixtureStage`].
struct StageFacts {
    playing: bool,
    server: ServerId,
    filename: SharedString,
    duration: i64,
    position: i64,
    failed: Option<SharedString>,
    picture: Option<AnyElement>,
}

/// What the video card's surface draws while its attachment is the playing one: the picture
/// and, over it, the controls. `None`: this attachment is not playing (the card draws its
/// poster and play button).
#[allow(clippy::too_many_arguments)]
pub fn video_stage(
    attachment: i64,
    menu: Option<(ServerId, Attachment)>,
    corners: Corners<Pixels>,
    fullscreen: bool,
    style: &Rc<ContentStyle>,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let playback = Playback::global(cx)?;
    {
        let state = playback.read(cx);
        if !state.has_stage(attachment) {
            return None;
        }
        if state.fullscreen != fullscreen {
            // The picture is in the fullscreen layer; the card keeps its box black meanwhile.
            return Some(div().size_full().bg(gpui::black()).into_any_element());
        }
    }
    // `transition-all duration-300 ease-out`: 1 shown, 0 gone. Asked for on every draw of the
    // stage, so the value is kept while the controls are away; it asks for the next frame only
    // while it moves.
    let wanted = playback.read(cx).controls_visible();
    let shown = motion::transition_flag(window, cx, (if fullscreen { "media-controls-full" } else { "media-controls" }, attachment as u64), wanted, FADE);
    let state = playback.read(cx);
    state.controls_drawn.set(shown);
    let StageFacts { playing, server, filename, duration, position, failed, picture } = state.stage_facts(attachment, corners)?;
    let black = gpui::black();
    let progress = if duration > 0 { position as f32 / duration as f32 } else { 0. };
    let (volume, muted, _, _) = state.volumes;
    let shown_volume = if muted { 0. } else { volume as f32 };
    let focus = state.focus.clone();
    let focus_now = state.video_focus_pending.replace(false);
    let is_fullscreen = state.fullscreen;
    if focus_now {
        window.focus(&focus, cx);
    }
    let theme = cx.theme();

    let mut stage = div()
        .id(("media-stage", attachment as u64))
        .track_focus(&focus)
        .relative()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(black)
        .rounded_tl(corners.top_left)
        .rounded_tr(corners.top_right)
        .rounded_bl(corners.bottom_left)
        .rounded_br(corners.bottom_right)
        // The wrapper's `overflow-hidden`: the controls slide in from under its edge.
        .overflow_hidden()
        .cursor_pointer()
        .children(picture.map(|picture| div().absolute().inset_0().child(picture)));
    {
        let focus = focus.clone();
        stage = stage
            .capture_any_mouse_down(move |event, window, cx| {
                // Capture phase (`onMouseDownCapture`): pressing any control (fullscreen, play,
                // seek, mute, download) or the picture itself moves keyboard focus to the player
                // before the control stops propagation.
                if event.button == MouseButton::Left {
                    window.focus(&focus, cx);
                }
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            });
    }
    {
        let playback = playback.clone();
        stage = stage.on_mouse_move(move |_, _, cx| playback.update(cx, |playback, cx| playback.poke(cx)));
    }
    {
        let playback = playback.clone();
        stage = stage.on_hover(move |hovered: &bool, _, cx| playback.update(cx, |playback, cx| playback.set_hover(*hovered, cx)));
    }
    {
        let playback = playback.clone();
        stage = stage.on_key_down(move |event, window, cx| {
            if playback.update(cx, |playback, cx| playback.key(event, window, cx)) {
                window.prevent_default();
                cx.stop_propagation();
            }
        });
    }
    if let Some(reason) = failed {
        // Not in the renderer (its `<video>` reloads on an error and otherwise stays black):
        // here the card says why and a click tries again.
        let playback = playback.clone();
        return Some(
            stage
                .child(
                    div()
                        .relative()
                        .max_w(gpui::relative(0.85))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_1()
                        .child(label_in(reason, &style.scrim, decibell_text::Wrapping::TRUNCATE, theme.color_text_secondary))
                        .child(label_in("Click to try again", &style.scrim, decibell_text::Wrapping::NOWRAP, theme.color_text_muted)),
                )
                .on_click(move |_, _, cx| playback.update(cx, |playback, cx| playback.retry_video(cx)))
                .into_any_element(),
        );
    }
    {
        let playback = playback.clone();
        stage = stage.on_click(move |event, window, cx| playback.update(cx, |playback, cx| playback.click(event, window, cx)));
    }
    if let Some((server, a)) = menu {
        stage = stage.on_mouse_down(MouseButton::Right, move |event, _, cx| {
            cx.stop_propagation();
            crate::menu::show_for_attachment(server, &a, event.position, MediaMenuKind::Video, cx);
        });
    }
    if shown <= 0. {
        return Some(stage.into_any_element());
    }
    let slide = px(SLIDE * (1. - shown));
    let pill_bg = crate::attachments::pill_bg();
    let pill_border = crate::attachments::pill_border();
    let dock_bg = gpui::hsla(225. / 360., 0.28, 0.04, 0.88);
    let dock_border = gpui::white().opacity(0.11);
    let inset = if fullscreen { 16. } else { 10. };
    let display_name = SharedString::from(strip_spoiler_prefix(&filename).to_string());

    // Top-left floating filename pill (fades & slides down with controls).
    stage = stage.child(
        div()
            .absolute()
            .left(px(inset))
            .top(px(inset) - slide)
            .max_w(gpui::relative(0.68))
            .px(px(10.))
            .py(px(5.))
            .rounded(px(7.))
            .border_1()
            .border_color(pill_border)
            .bg(pill_bg)
            .opacity(shown)
            .child(crate::style::label(display_name, &style.scrim, decibell_text::Wrapping::TRUNCATE)),
    );

    // Top-right floating download button (40x40 in fullscreen with `media-download` probe, 30x30 inline).
    {
        let dl_size = if fullscreen { 40. } else { 30. };
        let dl_icon = if fullscreen { 16. } else { 14. };
        let dl_id = if fullscreen { "media-download" } else { "media-download-inline" };
        let dl_filename = filename.clone();
        stage = stage.child(
            div()
                .id(dl_id)
                .group(dl_id)
                .absolute()
                .right(px(inset))
                .top(px(inset) - slide)
                .size(px(dl_size))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(if fullscreen { 8. } else { 7. }))
                .border_1()
                .border_color(pill_border)
                .bg(pill_bg)
                .hover(|style| style.bg(gpui::hsla(225. / 360., 0.24, 0.12, 0.94)))
                .opacity(shown)
                .cursor_pointer()
                .tooltip(title_tooltip("Download"))
                .child(Icon::new(IconName::ViewerDownload).size(px(dl_icon)).color(theme.color_text_primary).group_hover(dl_id, theme.color_text_bright))
                .when(fullscreen, |d| d.children(crate::player::probe("media-download")))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let target = crate::actions::Target {
                        server: Some(server),
                        attachment_id: Some(attachment),
                        filename: dl_filename.clone(),
                        mime: None,
                        url: None,
                        page_url: None,
                    };
                    crate::actions::save(&target, decibell_attachments::AttachmentKind::Video, false, cx);
                }),
        );
    }

    // Subtle centered translucent play badge when paused (non-interactive; stage click resumes).
    if !playing {
        stage = stage.child(
            div()
                .relative()
                .w(px(56.))
                .h(px(40.))
                .flex()
                .items_center()
                .justify_center()
                .pl(px(2.))
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(gpui::white().opacity(0.18))
                .bg(pill_bg)
                .opacity(shown)
                .child(Icon::new(IconName::ContentPlay).size(px(18.)).color(theme.color_text_bright)),
        );
    }

    let seek = {
        let target = playback.clone();
        track(
            Drag::VideoSeek,
            playback.clone(),
            Rc::new(move |ratio, _, cx| {
                target.update(cx, |playback, cx| {
                    let duration = playback.video.as_ref().map_or(0, |video| video.status.duration);
                    playback.seek_video((ratio as f64 * duration as f64) as i64, cx);
                })
            }),
            None,
        )
    };
    let volume_track = track(
        Drag::VideoVolume,
        playback.clone(),
        Rc::new(|ratio, _, cx| set_video_volume(ratio as f64, cx)),
        Some(Rc::new(|up, _, cx| {
            let (volume, muted, _, _) = volumes(cx);
            let shown = if muted { 0. } else { volume };
            set_video_volume(shown + if up { 0.05 } else { -0.05 }, cx);
        })),
    );
    let toggle = {
        let playback = playback.clone();
        move |_: &mut Window, cx: &mut App| playback.update(cx, |playback, cx| playback.toggle_video(cx))
    };
    let mute = |_: &mut Window, cx: &mut App| {
        if let Some(model) = cx.try_global::<Model>().cloned() {
            model.settings.update(cx, |settings, cx| settings.change(|values| values.media_video_muted = !values.media_video_muted, cx));
        }
    };
    let full = {
        let playback = playback.clone();
        move |window: &mut Window, cx: &mut App| {
            playback.update(cx, |playback, cx| {
                let on = !playback.fullscreen;
                playback.set_fullscreen(on, window, cx)
            })
        }
    };
    let elapsed = clock(position);
    let total = format!("/ {}", clock(duration));
    // Proposal A Floating Cinema Dock: inset dark translucent bar with 1 px hairline border.
    let controls = div()
        .id("media-controls-dock")
        .absolute()
        .left(px(inset))
        .right(px(inset))
        .bottom(px(inset) - slide)
        .opacity(shown)
        .flex()
        .flex_col()
        .gap(px(4.))
        .px(px(12.))
        .pt(px(8.))
        .pb(px(6.))
        .rounded(px(9.))
        .border_1()
        .border_color(dock_border)
        .bg(dock_bg)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(bar(progress, theme.color_accent, "media-seek-bar", cx).child(seek))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(icon_button(
                    "media-play",
                    if playing { IconName::ContentPause } else { IconName::ContentPlay },
                    if playing { "Pause" } else { "Play" },
                    theme.color_text_bright,
                    fullscreen,
                    toggle,
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .pl(px(2.))
                        .child(label_in(elapsed, &style.scrim_numbers, decibell_text::Wrapping::NOWRAP, theme.color_text_primary))
                        .child(label_in(total, &style.scrim_numbers, decibell_text::Wrapping::NOWRAP, theme.color_text_muted)),
                )
                .child(
                    div()
                        .ml_auto()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(icon_button(
                            "media-mute",
                            if muted { IconName::ContentVolumeMuted } else { IconName::ContentVolume },
                            if muted { "Unmute" } else { "Mute" },
                            if muted { theme.color_text_muted } else { theme.color_text_primary },
                            fullscreen,
                            mute,
                            cx,
                        ))
                        .child(bar(shown_volume, theme.color_text_primary, "media-volume-bar", cx).w(px(64.)).mr(px(4.)).child(volume_track)),
                )
                .child(icon_button(
                    "media-fullscreen",
                    IconName::StageExpand,
                    if is_fullscreen { "Exit fullscreen" } else { "Fullscreen" },
                    theme.color_text_primary,
                    fullscreen,
                    full,
                    cx,
                )),
        );
    Some(stage.child(controls).into_any_element())
}

/// The fullscreen layer: the playing video over the whole window (`position: fixed; inset: 0`).
pub struct FullscreenLayer {
    playback: Option<Entity<Playback>>,
    _subscription: Option<Subscription>,
}

impl FullscreenLayer {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let playback = Playback::global(cx);
        let subscription = playback.as_ref().map(|playback| cx.observe(playback, |_, _, cx| cx.notify()));
        FullscreenLayer {
            playback,
            _subscription: subscription,
        }
    }
}

impl Render for FullscreenLayer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(playback) = self.playback.clone() else {
            return div().into_any_element();
        };
        let state = playback.read(cx);
        let Some(video) = state.video.as_ref().filter(|_| state.fullscreen) else {
            return div().into_any_element();
        };
        let (attachment, style) = (video.media.attachment_id, ContentStyle::get(cx, 1.));
        let stage = video_stage(attachment, None, Corners::default(), true, &style, window, cx);
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(gpui::black())
            .children(stage)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{KeyCode, KeyDownEvent, KeyUpEvent, Keystroke, TestAppContext};
    use std::cell::RefCell;
    use std::sync::Arc;

    /// Blocking dummy source so `Player::open` stays in `Phase::Loading` (controls visible,
    /// no real decode/audio device) until dropped at the end of the test.
    struct HoldSource(Arc<std::sync::atomic::AtomicBool>);

    impl Read for HoldSource {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            while !self.0.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "closed"))
        }
    }

    impl Seek for HoldSource {
        fn seek(&mut self, _: SeekFrom) -> std::io::Result<u64> {
            Ok(0)
        }
    }

    struct VideoFocusHarness {
        attachment: i64,
        composer_focus: FocusHandle,
        composer_keys: Rc<RefCell<Vec<String>>>,
        fs_layer: Entity<FullscreenLayer>,
        _playback_sub: Subscription,
    }

    impl Render for VideoFocusHarness {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let style = ContentStyle::get(cx, 1.);
            let keys = self.composer_keys.clone();
            let stage = video_stage(self.attachment, None, Corners::default(), false, &style, window, cx);
            div()
                .relative()
                .size(px(640.))
                .flex()
                .flex_col()
                .child(div().w(px(640.)).h(px(400.)).children(stage))
                .child(
                    div()
                        .id("fake-composer")
                        .track_focus(&self.composer_focus)
                        .w(px(640.))
                        .h(px(40.))
                        .on_key_down(move |e: &KeyDownEvent, _, _| {
                            keys.borrow_mut().push(e.keystroke.key.clone());
                        }),
                )
                .child(self.fs_layer.clone())
        }
    }

    #[gpui::test]
    fn video_focuses_on_open_and_fullscreen_button_click(cx: &mut TestAppContext) {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_for_provider = stop.clone();
        let composer_keys = Rc::new(RefCell::new(Vec::<String>::new()));

        let model = cx.update(|cx| {
            decibell_ui::Theme::init(cx, decibell_theme::ThemeId::default());
            decibell_harness::probes::enable_for_selftest();
            let engine = decibell_text::Engine::global(cx);
            cx.set_global(crate::Shared { engine, fixture: true });
            let model = decibell_model::Model::init(cx, None);
            Playback::init(cx);
            let playback = Playback::global(cx).expect("playback initialized");
            playback.update(cx, |p, _| {
                p.set_source_provider(Rc::new(move |_, _, _| {
                    Some(Box::new(HoldSource(stop_for_provider.clone())))
                }));
            });
            model
        });

        let (view, wcx) = cx.add_window_view({
            let composer_keys = composer_keys.clone();
            move |_, cx| {
                let playback = Playback::global(cx).expect("playback");
                let sub = cx.observe(&playback, |_, _, cx| cx.notify());
                let fs_layer = cx.new(FullscreenLayer::new);
                VideoFocusHarness {
                    attachment: 42,
                    composer_focus: cx.focus_handle(),
                    composer_keys,
                    fs_layer,
                    _playback_sub: sub,
                }
            }
        });
        wcx.run_until_parked();

        // Start with the composer focused (the normal state in a text channel).
        wcx.update(|window, cx| {
            let composer = view.read(cx).composer_focus.clone();
            window.focus(&composer, cx);
        });
        wcx.run_until_parked();
        assert!(wcx.update(|window, cx| view.read(cx).composer_focus.is_focused(window)));

        // 1. Opening a video immediately claims focus for the video stage.
        let media = ActiveMedia {
            attachment_id: 42,
            server: ServerId::from_central(1),
            channel: ChannelId::from("general"),
            filename: "clip.mp4".into(),
            width: 640,
            height: 360,
        };
        wcx.update(|_, cx| {
            model.chat.video.update(cx, |v, cx| v.set_active(Some(media), cx));
        });
        wcx.run_until_parked();
        assert!(
            wcx.update(|window, cx| Playback::global(cx).unwrap().read(cx).focus.is_focused(window)),
            "opening a video should focus the video player"
        );

        // 2. Clicking back into the composer keeps focus on the composer across re-renders.
        wcx.update(|window, cx| {
            let composer = view.read(cx).composer_focus.clone();
            window.focus(&composer, cx);
            view.update(cx, |_, cx| cx.notify());
        });
        wcx.run_until_parked();
        assert!(
            wcx.update(|window, cx| view.read(cx).composer_focus.is_focused(window)),
            "video stage must not steal focus back once the user focuses the composer"
        );

        // 3. Clicking the fullscreen button on the floating controls dock transfers focus to the
        //    player, enters fullscreen, and routes Escape to the player instead of the composer.
        let fs_bounds = decibell_harness::probes::bounds("media-fullscreen")
            .expect("fullscreen button probe recorded");
        wcx.simulate_click(fs_bounds.center(), gpui::Modifiers::none());
        wcx.run_until_parked();

        let (is_fs, player_focused, composer_focused) = wcx.update(|window, cx| {
            let playback = Playback::global(cx).unwrap();
            (
                playback.read(cx).fullscreen,
                playback.read(cx).focus.is_focused(window),
                view.read(cx).composer_focus.is_focused(window),
            )
        });
        assert!(is_fs, "clicking #media-fullscreen should enter fullscreen");
        assert!(player_focused, "entering fullscreen via button must focus the video player");
        assert!(!composer_focused, "composer must not stay focused in fullscreen");

        // Pressing Escape exits fullscreen and does NOT leak to the composer.
        let esc = Keystroke::parse("escape").unwrap();
        wcx.simulate_event(KeyDownEvent {
            keystroke: esc.clone(),
            is_held: false,
            prefer_character_input: false,
            code: KeyCode::Unknown,
        });
        wcx.simulate_event(KeyUpEvent { keystroke: esc, code: KeyCode::Unknown });
        wcx.run_until_parked();

        let is_fs_after = wcx.update(|_, cx| Playback::global(cx).unwrap().read(cx).fullscreen);
        assert!(!is_fs_after, "Escape should exit fullscreen");
        assert!(
            composer_keys.borrow().is_empty(),
            "keys pressed in fullscreen leaked to composer: {:?}",
            composer_keys.borrow()
        );

        // 4. Pressing Space (both key-down and key-up) pauses the video once and keeps it paused
        //    past the 220 ms click-debounce window (GPUI's keyboard click must not re-toggle it).
        assert!(
            wcx.update(|_, cx| Playback::global(cx).unwrap().read(cx).video.as_ref().unwrap().player.is_playing()),
            "video should start playing before Space"
        );
        let space = Keystroke::parse("space").unwrap();
        wcx.simulate_event(KeyDownEvent {
            keystroke: space.clone(),
            is_held: false,
            prefer_character_input: false,
            code: KeyCode::Unknown,
        });
        wcx.simulate_event(KeyUpEvent { keystroke: space, code: KeyCode::Unknown });
        wcx.run_until_parked();
        wcx.executor().advance_clock(Duration::from_millis(500));
        wcx.run_until_parked();
        assert!(
            !wcx.update(|_, cx| Playback::global(cx).unwrap().read(cx).video.as_ref().unwrap().player.is_playing()),
            "Space should keep the video paused instead of resuming after the click delay"
        );

        // Clean up active video & background thread cleanly.
        stop.store(true, std::sync::atomic::Ordering::Release);
        wcx.update(|_, cx| {
            model.chat.video.update(cx, |v, cx| v.set_active(None, cx));
        });
        wcx.run_until_parked();
    }
}
