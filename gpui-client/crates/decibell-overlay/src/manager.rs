//! Zero-idle lifecycle manager for Decibell's native overlay surfaces.
//!
//! Opens tightly-bounded click-through `WindowKind::Overlay` windows strictly while active and
//! removes them immediately when idle, focused (when `hide_when_focused` is set), manually hidden,
//! or disabled. Phase 4 plugs the full-output interactive edit canvas into `plan.show_edit_canvas`.

use std::time::{Duration, Instant};

use decibell_core::config::{OverlayPlacement, OverlaySettings, RegisteredGame};
use decibell_core::hotkeys::Action;
use decibell_model::Model;
use decibell_model::live::calls::CallStatus;
use decibell_model::live::hotkeys::bindings as hotkey_bindings;
use decibell_model::live::voice::speaking::{SoundboardPlayingChanged, SpeakingChanged, WhisperingChanged};
use decibell_model::live::{DesktopNotification, OverlayCommand};
use gpui::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, DisplayId, Entity,
    OverlayWindowOptions, Pixels, Size, Subscription, Task, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions,
};

use crate::annotation_overlay::{
    AnnotationOverlayView, CaptureTarget, resolve_capture_target, should_show_annotation_overlay,
};

use crate::edit_canvas::EditCanvasView;
use crate::game_watcher::GameWatcher;
use crate::notifications_hud::{NotificationsHudView, estimate_notifications_hud_size};
use crate::placement::{compute_window_bounds, resolve_display};
use crate::quick_actions_hud::{QuickActionsHudView, estimate_quick_actions_hud_size};
use crate::state::{
    OverlayRuntimeState, SurfaceInputs, compute_surface_plan, select_voice_participants,
    should_prewarm_edit_canvas,
};
use crate::stream_hud::{
    StreamHudView, estimate_stream_hud_size, restore_own_stream_focus_gate, session_streams,
};
use crate::voice_hud::{VoiceHudView, estimate_voice_hud_size};

struct ManagedWindow {
    handle: AnyWindowHandle,
    display_id: DisplayId,
    last_size: Size<Pixels>,
    last_placement: OverlayPlacement,
    exclude_from_capture: bool,
    blur: bool,
    visible: bool,
}

/// Active streamer desktop annotation overlay window (always click-through and
/// capture-excluded; exists strictly while streaming with visible marks).
struct AnnotationWindow {
    handle: AnyWindowHandle,
    display_id: DisplayId,
    last_bounds: Bounds<Pixels>,
    is_window: bool,
    source_id: Option<String>,
    fallback_monitor: Option<String>,
    last_resolved: Instant,
}

/// Minimum interval between Windows `window:` bounds re-queries while tracking.
const ANNOTATION_WINDOW_TRACK_INTERVAL: Duration = Duration::from_millis(100);

/// Keeps `OverlayManager` alive for the lifetime of the app session.
struct OverlayManagerGlobal(#[allow(dead_code)] Entity<OverlayManager>);
impl gpui::Global for OverlayManagerGlobal {}

/// Owns the overlay runtime state and reconciles native overlay windows with model state.
pub struct OverlayManager {
    main_window: AnyWindowHandle,
    runtime: Entity<OverlayRuntimeState>,
    voice_window: Option<ManagedWindow>,
    notif_window: Option<ManagedWindow>,
    quick_actions_window: Option<ManagedWindow>,
    stream_window: Option<ManagedWindow>,
    edit_window: Option<ManagedWindow>,
    annotation_window: Option<AnnotationWindow>,
    annotation_track_task: Option<Task<()>>,
    saved_cursor_hide_mode: Option<gpui::CursorHideMode>,
    game_watcher: Option<GameWatcher>,
    last_registered_games: Vec<RegisteredGame>,
    _subs: Vec<Subscription>,
    _focus_watcher: Option<Entity<FocusWatcher>>,
}

struct FocusWatcher {
    _sub: Subscription,
}

impl OverlayManager {
    /// Installs the overlay manager on the GPUI app, observing settings, voice, calls,
    /// notifications, hotkeys, and main window focus.
    pub fn install(main_window: AnyWindowHandle, cx: &mut App) -> Entity<Self> {
        let model = Model::global(cx).clone();
        let initial_focus = main_window
            .update(cx, |_, window, _| window.is_window_active())
            .unwrap_or(true);
        let runtime = cx.new(|_| {
            let mut rt = OverlayRuntimeState::default();
            rt.main_window_focused = initial_focus;
            rt
        });

        let manager = cx.new(|cx| {
            let mut subs = Vec::new();
            subs.push(cx.observe(&runtime, |this: &mut Self, _, cx| this.reconcile(cx)));
            subs.push(cx.observe(&model.settings, |this: &mut Self, _, cx| this.reconcile(cx)));
            subs.push(cx.observe(&model.live.voice.session, |this: &mut Self, _, cx| {
                this.reconcile(cx);
            }));
            subs.push(cx.observe(&model.live.voice.participants, |this: &mut Self, _, cx| {
                this.reconcile(cx);
            }));
            subs.push(cx.observe(&model.live.voice.streams, |this: &mut Self, _, cx| {
                this.reconcile(cx);
            }));
            subs.push(cx.observe(&model.live.voice.own_stream, |this: &mut Self, _, cx| {
                this.reconcile_annotations(cx);
            }));
            subs.push(cx.observe(&model.live.voice.watching, |this: &mut Self, _, cx| {
                this.reconcile_annotations(cx);
            }));
            subs.push(cx.observe(&model.live.voice.annotations, |this: &mut Self, _, cx| {
                this.reconcile_annotations(cx);
            }));
            subs.push(cx.observe(&model.live.calls, |this: &mut Self, _, cx| this.reconcile(cx)));

            {
                let rt = runtime.clone();
                subs.push(cx.subscribe(
                    &model.live.voice.speaking,
                    move |_, _, ev: &SpeakingChanged, cx| {
                        let hold_ms = Model::global(cx)
                            .settings
                            .read(cx)
                            .get()
                            .overlay
                            .clamped()
                            .voice
                            .speaking_hold_ms;
                        rt.update(cx, |rt, cx| {
                            let sp = Model::global(cx).live.voice.speaking.read(cx);
                            let active = ev.speaking || sp.is_soundboard(ev.uid) || sp.is_whispering(ev.uid);
                            rt.on_speaking_changed(ev.uid, active, hold_ms, cx);
                        });
                    },
                ));
            }
            {
                let rt = runtime.clone();
                subs.push(cx.subscribe(
                    &model.live.voice.speaking,
                    move |_, _, ev: &SoundboardPlayingChanged, cx| {
                        let hold_ms = Model::global(cx)
                            .settings
                            .read(cx)
                            .get()
                            .overlay
                            .clamped()
                            .voice
                            .speaking_hold_ms;
                        rt.update(cx, |rt, cx| {
                            let sp = Model::global(cx).live.voice.speaking.read(cx);
                            let active = ev.playing || sp.is_speaking(ev.uid) || sp.is_whispering(ev.uid);
                            rt.on_speaking_changed(ev.uid, active, hold_ms, cx);
                        });
                    },
                ));
            }
            {
                let rt = runtime.clone();
                subs.push(cx.subscribe(
                    &model.live.voice.speaking,
                    move |_, _, ev: &WhisperingChanged, cx| {
                        let hold_ms = Model::global(cx)
                            .settings
                            .read(cx)
                            .get()
                            .overlay
                            .clamped()
                            .voice
                            .speaking_hold_ms;
                        rt.update(cx, |rt, cx| {
                            let sp = Model::global(cx).live.voice.speaking.read(cx);
                            let active = ev.whispering || sp.is_speaking(ev.uid) || sp.is_soundboard(ev.uid);
                            rt.on_speaking_changed(ev.uid, active, hold_ms, cx);
                        });
                    },
                ));
            }

            {
                let rt = runtime.clone();
                subs.push(cx.subscribe(
                    &model.live.desktop_notifications,
                    move |_, _, notif: &DesktopNotification, cx| {
                        let settings = Model::global(cx).settings.read(cx).get().overlay.clamped();
                        if !settings.enabled || !settings.notifications.enabled {
                            return;
                        }
                        if settings.only_over_games && !rt.read(cx).game_active {
                            return;
                        }
                        rt.update(cx, |rt, cx| {
                            rt.on_notification(notif.clone(), &settings.notifications, cx);
                        });
                    },
                ));
            }

            {
                let rt = runtime.clone();
                subs.push(cx.subscribe(
                    &model.live.overlay_commands,
                    move |_, _, cmd: &OverlayCommand, cx| {
                        rt.update(cx, |rt, cx| match *cmd {
                            OverlayCommand::ToggleLock => rt.toggle_lock(cx),
                            OverlayCommand::ToggleVisible => rt.toggle_visible(cx),
                            OverlayCommand::SetUnlocked(unlocked) => rt.set_unlocked(unlocked, cx),
                        });
                    },
                ));
            }

            // Track main window focus without polling.
            let rt_focus = runtime.clone();
            let focus_watcher = main_window
                .update(cx, |_, window, cx| {
                    cx.new(|cx| FocusWatcher {
                        _sub: cx.observe_window_activation(window, move |_, window, cx| {
                            let active = window.is_window_active();
                            rt_focus.update(cx, |rt, cx| rt.set_main_focused(active, cx));
                        }),
                    })
                })
                .ok();

            let mut mgr = Self {
                main_window,
                runtime,
                voice_window: None,
                notif_window: None,
                quick_actions_window: None,
                stream_window: None,
                edit_window: None,
                annotation_window: None,
                annotation_track_task: None,
                saved_cursor_hide_mode: None,
                game_watcher: None,
                last_registered_games: Vec::new(),
                _subs: subs,
                _focus_watcher: focus_watcher,
            };
            mgr.reconcile(cx);
            mgr
        });
        cx.set_global(OverlayManagerGlobal(manager.clone()));
        let quit_manager = manager.clone();
        cx.on_app_quit(move |cx| {
            let _ = quit_manager.update(cx, |m, cx| m.close_all(cx));
            async {}
        })
        .detach();
        manager
    }

    /// Closes every open overlay surface and clears OS notification suppression.
    pub fn close_all(&mut self, cx: &mut Context<Self>) {
        self.restore_cursor_hide_mode(cx);
        self.game_watcher = None;
        self.last_registered_games.clear();
        close_window(&mut self.voice_window, cx);
        close_window(&mut self.notif_window, cx);
        close_window(&mut self.quick_actions_window, cx);
        close_window(&mut self.stream_window, cx);
        close_window(&mut self.edit_window, cx);
        self.close_annotation_overlay(cx);
        if let Some(model) = cx.try_global::<Model>().cloned() {
            model
                .live
                .overlay_commands
                .update(cx, |o, _| o.set_suppressing_os_notifications(false));
        }
    }

    fn restore_cursor_hide_mode(&mut self, cx: &mut App) {
        if let Some(prev) = self.saved_cursor_hide_mode.take() {
            cx.set_cursor_hide_mode(prev);
        }
    }

    /// The shared runtime entity (for Settings previews or Phase 4 edit canvas).
    pub fn runtime(&self) -> &Entity<OverlayRuntimeState> {
        &self.runtime
    }

    /// Re-evaluates the lifecycle plan and opens, updates, or closes compact overlay windows.
    pub fn reconcile(&mut self, cx: &mut Context<Self>) {
        if self.main_window.update(cx, |_, _, _| ()).is_err() {
            self.close_all(cx);
            return;
        }
        let model = Model::global(cx).clone();
        let settings = model.settings.read(cx).get().overlay.clamped();
        let registered_games = model.settings.read(cx).get().registered_games.clone();
        let supported = cx.supports_native_overlay();

        let need_watcher = supported && settings.enabled && settings.only_over_games;
        if need_watcher {
            if let Some(watcher) = self.game_watcher.as_ref() {
                if self.last_registered_games != registered_games {
                    watcher.update_registered_games(registered_games.clone());
                    self.last_registered_games = registered_games;
                }
            } else {
                self.game_watcher = Some(GameWatcher::start(
                    registered_games.clone(),
                    self.runtime.clone(),
                    cx,
                ));
                self.last_registered_games = registered_games;
            }
        } else {
            self.game_watcher = None;
            self.last_registered_games.clear();
            if self.runtime.read(cx).game_active {
                self.runtime
                    .update(cx, |rt, cx| rt.set_game_active(false, cx));
                return;
            }
        }

        let (in_voice_or_call, muted_speaking, server_id) = {
            let s = model.live.voice.session.read(cx);
            (s.media_session_active(), s.muted_speaking, s.server)
        };
        if !in_voice_or_call && !self.runtime.read(cx).speaking.is_empty() {
            // Clear stale speaking state immediately when leaving voice.
            self.runtime.update(cx, |rt, cx| rt.reset_speaking(cx));
            return;
        }

        let watched_stream_uid = self.runtime.read(cx).watched_stream_uid;
        if let Some(uid) = watched_stream_uid {
            let still_live = in_voice_or_call
                && session_streams(&model, cx)
                    .iter()
                    .any(|s| s.owner_uid == uid);
            if !still_live {
                self.runtime
                    .update(cx, |rt, cx| rt.set_watched_stream(None, cx));
                restore_own_stream_focus_gate(uid, cx);
                return;
            }
        }
        let has_active_stream = watched_stream_uid.is_some();

        let my_uid = model.auth.read(cx).uid;
        let participants = model.live.voice.participants.read(cx).list().to_vec();
        let now = OverlayRuntimeState::now(cx);
        let (selected_rows, overflow) = {
            let rt = self.runtime.read(cx);
            select_voice_participants(
                &participants,
                my_uid,
                muted_speaking,
                settings.voice.show_self_muted_cue,
                settings.voice.display_mode,
                settings.voice.max_users as usize,
                &rt.speaking,
                now,
                |uid, fallback| model.display_name(server_id, uid, fallback, cx),
                |_| false,
                |_| false,
            )
        };
        let has_muted_cue = muted_speaking && settings.voice.show_self_muted_cue;
        let has_voice_content =
            !selected_rows.is_empty() || settings.voice.show_channel_header || has_muted_cue;

        let rt_ref = self.runtime.read(cx);
        let suppress_os = crate::state::should_suppress_os_notifications(
            &settings,
            rt_ref.main_window_focused,
            rt_ref.manually_hidden,
            supported,
            rt_ref.game_active,
        );
        let toast_count = rt_ref.toasts.items().len();
        let has_active_toasts = toast_count > 0;
        let incoming_call_active = model.live.calls.read(cx).status == CallStatus::Incoming;

        let surface_inputs = SurfaceInputs {
            supported,
            unlocked: rt_ref.unlocked,
            manually_hidden: rt_ref.manually_hidden,
            main_window_focused: rt_ref.main_window_focused,
            in_voice_or_call,
            has_voice_content,
            has_active_toasts,
            incoming_call_active,
            has_active_stream,
            game_active: rt_ref.game_active,
        };
        let plan = compute_surface_plan(&settings, surface_inputs);
        let has_interact_binding = hotkey_bindings(model.settings.read(cx).get())
            .iter()
            .any(|b| {
                matches!(
                    b.action,
                    Action::HoldOverlayInteract | Action::ToggleOverlayLock
                ) && !b.keys.is_empty()
            });
        let prewarm_edit = cfg!(windows)
            && should_prewarm_edit_canvas(&settings, surface_inputs, has_interact_binding);
        model
            .live
            .overlay_commands
            .update(cx, |o, _| o.set_suppressing_os_notifications(suppress_os));

        let display = resolve_display(settings.monitor.as_deref(), cx);

        if plan.show_edit_canvas
            && let Some(display) = display.as_ref()
        {
            if self.saved_cursor_hide_mode.is_none() {
                self.saved_cursor_hide_mode = Some(cx.cursor_hide_mode());
                cx.set_cursor_hide_mode(gpui::CursorHideMode::Never);
            }
            hide_window(&mut self.voice_window, cx);
            hide_window(&mut self.notif_window, cx);
            hide_window(&mut self.quick_actions_window, cx);
            hide_window(&mut self.stream_window, cx);
            self.close_annotation_overlay(cx);
            let runtime = self.runtime.clone();
            let main_window = self.main_window;
            sync_edit_canvas_window(
                &mut self.edit_window,
                display.id(),
                display.bounds(),
                &settings,
                true,
                move |_, cx| cx.new(|cx| EditCanvasView::new(runtime, main_window, cx)),
                cx,
            );
            return;
        }
        self.restore_cursor_hide_mode(cx);
        if prewarm_edit
            && let Some(display) = display.as_ref()
        {
            let runtime = self.runtime.clone();
            let main_window = self.main_window;
            sync_edit_canvas_window(
                &mut self.edit_window,
                display.id(),
                display.bounds(),
                &settings,
                false,
                move |_, cx| cx.new(|cx| EditCanvasView::new(runtime, main_window, cx)),
                cx,
            );
        } else {
            close_window(&mut self.edit_window, cx);
        }

        if plan.show_voice_hud
            && let Some(display) = display.as_ref()
        {
            let target_size =
                estimate_voice_hud_size(&settings, selected_rows.len(), overflow, has_muted_cue);
            let runtime = self.runtime.clone();
            sync_compact_window(
                &mut self.voice_window,
                display.id(),
                display.bounds(),
                target_size,
                &settings.voice.placement,
                &settings,
                "decibell-overlay-voice",
                move |_, cx| cx.new(|cx| VoiceHudView::new(runtime, cx)),
                cx,
            );
        } else {
            close_window(&mut self.voice_window, cx);
        }

        if plan.show_notifications
            && let Some(display) = display.as_ref()
        {
            let target_size = estimate_notifications_hud_size(
                &settings,
                toast_count,
                settings.notifications.show_incoming_calls && incoming_call_active,
            );
            let runtime = self.runtime.clone();
            sync_compact_window(
                &mut self.notif_window,
                display.id(),
                display.bounds(),
                target_size,
                &settings.notifications.placement,
                &settings,
                "decibell-overlay-notifications",
                move |_, cx| cx.new(|cx| NotificationsHudView::new(runtime, cx)),
                cx,
            );
        } else {
            close_window(&mut self.notif_window, cx);
        }

        if plan.show_quick_actions
            && let Some(display) = display.as_ref()
        {
            let target_size = estimate_quick_actions_hud_size(&settings);
            sync_compact_window(
                &mut self.quick_actions_window,
                display.id(),
                display.bounds(),
                target_size,
                &settings.quick_actions.placement,
                &settings,
                "decibell-overlay-quick-actions",
                |_, cx| cx.new(QuickActionsHudView::new),
                cx,
            );
        } else {
            close_window(&mut self.quick_actions_window, cx);
        }

        if plan.show_stream_hud
            && let Some(display) = display.as_ref()
        {
            let target_size = estimate_stream_hud_size(&settings);
            let runtime = self.runtime.clone();
            sync_compact_window(
                &mut self.stream_window,
                display.id(),
                display.bounds(),
                target_size,
                &settings.stream.placement,
                &settings,
                "decibell-overlay-stream",
                move |_, cx| cx.new(|cx| StreamHudView::new(runtime, cx)),
                cx,
            );
        } else {
            close_window(&mut self.stream_window, cx);
        }

        self.reconcile_annotations(cx);
    }

    fn close_annotation_overlay(&mut self, cx: &mut App) {
        self.annotation_track_task = None;
        if let Some(managed) = self.annotation_window.take() {
            let _ = managed.handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        }
    }

    /// Reconciles the streamer's transparent, click-through, capture-excluded
    /// desktop annotation overlay independently from the gaming HUD widgets.
    fn reconcile_annotations(&mut self, cx: &mut Context<Self>) {
        // Desktop annotation overlay requires true OS-level capture exclusion
        // (`WDA_EXCLUDEFROMCAPTURE` on Windows, `NSWindowSharingNone` on macOS). On Wayland
        // `exclude_from_capture` is a no-op, so opening it while screen-sharing creates a video
        // feedback loop.
        let supported = cfg!(any(windows, target_os = "macos")) && cx.supports_native_overlay();
        if !supported || !cx.windows().contains(&self.main_window) {
            self.close_annotation_overlay(cx);
            return;
        }
        let model = Model::global(cx).clone();
        let (own_live, source_id) = {
            let own = model.live.voice.own_stream.read(cx);
            (own.is_live(), own.source_id.clone())
        };
        if !own_live {
            self.close_annotation_overlay(cx);
            return;
        }
        // Borrow settings fields without deep-cloning `AppSettings` on every 30 Hz laser tick.
        let (ann_enabled, fallback_monitor) = {
            let s = model.settings.read(cx).get();
            (s.annotation_overlay_enabled, s.overlay.monitor.clone())
        };
        if !ann_enabled {
            self.close_annotation_overlay(cx);
            return;
        }
        let my_uid = model.auth.read(cx).uid;

        let has_visible_marks = if my_uid > 0 {
            let now = Instant::now();
            model.live.voice.annotations.update(cx, |a, _| {
                let _ = a.prune(my_uid, now);
            });
            model
                .live
                .voice
                .annotations
                .read(cx)
                .board(my_uid)
                .is_some_and(|b| !b.is_empty() && !b.hidden_locally)
        } else {
            false
        };

        let edit_canvas_open = self.edit_window.as_ref().is_some_and(|w| w.visible);
        let self_preview_focused = self.runtime.read(cx).main_window_focused
            && my_uid > 0
            && model.live.voice.watching.read(cx).focused == Some(my_uid);

        if !should_show_annotation_overlay(
            supported,
            ann_enabled,
            own_live,
            has_visible_marks,
            edit_canvas_open,
            self_preview_focused,
        ) {
            self.close_annotation_overlay(cx);
            return;
        }

        let now = Instant::now();
        // Fast path: avoid re-querying OS displays/DWM at 30 Hz on every laser tick,
        // while still re-syncing monitor-capture overlays if display bounds/DPI changed.
        if let Some(managed) = self.annotation_window.as_mut()
            && managed.source_id == source_id
            && managed.fallback_monitor == fallback_monitor
            && cx.windows().contains(&managed.handle)
        {
            if !managed.is_window {
                if now.saturating_duration_since(managed.last_resolved)
                    < Duration::from_millis(500)
                {
                    return;
                }
                managed.last_resolved = now;
                let bounds_unchanged = cx
                    .displays()
                    .into_iter()
                    .find(|d| d.id() == managed.display_id)
                    .is_some_and(|d| d.bounds() == managed.last_bounds);
                if bounds_unchanged {
                    return;
                }
            } else if now.saturating_duration_since(managed.last_resolved)
                < Duration::from_millis(80)
            {
                return;
            }
        }

        let Some(target) = resolve_capture_target(
            source_id.as_deref(),
            fallback_monitor.as_deref(),
            cx,
        ) else {
            // Captured window is minimized/hidden/closed: hide the overlay cleanly,
            // but keep the lightweight window tracker alive if we are still sharing a window
            // so restoring the window brings the overlay right back.
            if let Some(managed) = self.annotation_window.take() {
                let _ = managed.handle.update(cx, |_, window, _| {
                    window.remove_window();
                });
            }
            let tracking_window = matches!(
                source_id
                    .as_deref()
                    .and_then(crate::annotation_overlay::parse_source_id),
                Some(crate::annotation_overlay::SourceTarget::Window(_))
            );
            if tracking_window {
                self.ensure_annotation_track_task(cx);
            } else {
                self.annotation_track_task = None;
            }
            return;
        };

        sync_annotation_window(
            &mut self.annotation_window,
            target,
            source_id,
            fallback_monitor,
            now,
            cx,
        );

        if target.is_window && self.annotation_window.is_some() {
            self.ensure_annotation_track_task(cx);
        } else {
            self.annotation_track_task = None;
        }
    }

    fn ensure_annotation_track_task(&mut self, cx: &mut Context<Self>) {
        if self.annotation_track_task.is_some() {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(ANNOTATION_WINDOW_TRACK_INTERVAL)
                    .await;
                let keep_going = this
                    .update(cx, |mgr, cx| {
                        mgr.reconcile_annotations(cx);
                        mgr.annotation_track_task.is_some()
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        });
        self.annotation_track_task = Some(task);
    }
}

fn close_window(slot: &mut Option<ManagedWindow>, cx: &mut App) {
    if let Some(managed) = slot.take() {
        decibell_video::VideoHub::global(cx).set_window_visible(managed.handle, false);
        let _ = managed.handle.update(cx, |_, window, _| {
            window.remove_window();
        });
    }
}

fn hide_window(slot: &mut Option<ManagedWindow>, cx: &mut App) {
    #[cfg(any(windows, target_os = "macos"))]
    {
        if let Some(managed) = slot.as_mut() {
            if !managed.visible {
                return;
            }
            let ok = managed
                .handle
                .update(cx, |_, window, _| {
                    window.set_overlay_visible(false, false);
                })
                .is_ok();
            decibell_video::VideoHub::global(cx).set_window_visible(managed.handle, false);
            if ok {
                managed.visible = false;
            } else {
                *slot = None;
            }
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        close_window(slot, cx);
    }
}

#[allow(clippy::too_many_arguments)]
fn sync_compact_window<V: gpui::Render + 'static>(
    slot: &mut Option<ManagedWindow>,
    display_id: DisplayId,
    display_bounds: Bounds<Pixels>,
    target_size: Size<Pixels>,
    placement: &OverlayPlacement,
    settings: &OverlaySettings,
    namespace: &'static str,
    build: impl FnOnce(&mut gpui::Window, &mut App) -> Entity<V> + 'static,
    cx: &mut App,
) {
    // On Windows DirectComposition handles per-pixel premultiplied alpha natively (legacy
    // acrylic blur paints a rectangular halo behind rounded cards); on macOS `Blurred` attaches
    // a rectangular `NSVisualEffectView` halo behind rounded overlay HUDs.
    #[cfg(any(windows, target_os = "macos"))]
    let background = WindowBackgroundAppearance::Transparent;
    #[cfg(not(any(windows, target_os = "macos")))]
    let background = if settings.style.blur {
        WindowBackgroundAppearance::Blurred
    } else {
        WindowBackgroundAppearance::Transparent
    };

    if let Some(managed) = slot.as_mut()
        && managed.display_id == display_id
    {
        let size_changed = managed.last_size != target_size;
        let placement_changed = managed.last_placement != *placement;
        let capture_changed = managed.exclude_from_capture != settings.exclude_from_capture;
        let blur_changed = managed.blur != settings.style.blur;
        let visibility_changed = !managed.visible;

        if !size_changed
            && !placement_changed
            && !capture_changed
            && !blur_changed
            && !visibility_changed
        {
            return;
        }

        #[cfg(not(target_os = "linux"))]
        let target_bounds = compute_window_bounds(display_bounds, target_size, placement);
        let ok = managed
            .handle
            .update(cx, |_, window, _| {
                if capture_changed {
                    window.set_exclude_from_capture(settings.exclude_from_capture);
                }
                if blur_changed {
                    window.set_background_appearance(background);
                }
                if size_changed || placement_changed {
                    #[cfg(target_os = "linux")]
                    {
                        let (anchor, margin) =
                            crate::placement::layer_shell_anchor_and_margin(placement);
                        if placement_changed {
                            window.set_layer_shell_anchor(anchor);
                            window.set_layer_shell_margin(margin);
                        }
                        if size_changed {
                            window.resize(target_size);
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        window.set_window_bounds(target_bounds);
                    }
                }
                if visibility_changed {
                    window.set_overlay_visible(true, false);
                    window.refresh();
                }
            })
            .is_ok();

        if ok {
            if visibility_changed {
                decibell_video::VideoHub::global(cx).set_window_visible(managed.handle, true);
            }
            managed.last_size = target_size;
            managed.last_placement = placement.clone();
            managed.exclude_from_capture = settings.exclude_from_capture;
            managed.blur = settings.style.blur;
            managed.visible = true;
            return;
        }
        *slot = None;
    }

    // Display changed or no window open yet: close any stale window and open a fresh one.
    close_window(slot, cx);

    let bounds = compute_window_bounds(display_bounds, target_size, placement);
    let options = build_overlay_window_options(
        display_id,
        bounds,
        placement,
        settings.exclude_from_capture,
        background,
        namespace,
    );

    match cx.open_window(options, build) {
        Ok(handle) => {
            let any_handle: AnyWindowHandle = handle.into();
            decibell_video::VideoHub::global(cx).set_window_visible(any_handle, true);
            *slot = Some(ManagedWindow {
                handle: any_handle,
                display_id,
                last_size: target_size,
                last_placement: placement.clone(),
                exclude_from_capture: settings.exclude_from_capture,
                blur: settings.style.blur,
                visible: true,
            });
        }
        Err(err) => {
            log::warn!("[overlay] failed to open {namespace}: {err:#}");
        }
    }
}

fn sync_edit_canvas_window<V: gpui::Render + 'static>(
    slot: &mut Option<ManagedWindow>,
    display_id: DisplayId,
    display_bounds: Bounds<Pixels>,
    settings: &OverlaySettings,
    visible: bool,
    build: impl FnOnce(&mut gpui::Window, &mut App) -> Entity<V> + 'static,
    cx: &mut App,
) {
    if let Some(managed) = slot.as_mut()
        && managed.display_id == display_id
    {
        let capture_changed = managed.exclude_from_capture != settings.exclude_from_capture;
        let size_changed = managed.last_size != display_bounds.size;
        let visibility_changed = managed.visible != visible;
        if capture_changed || size_changed || visibility_changed {
            let ok = managed
                .handle
                .update(cx, |_, window, _| {
                    if capture_changed {
                        window.set_exclude_from_capture(settings.exclude_from_capture);
                    }
                    if size_changed {
                        window.set_window_bounds(display_bounds);
                    }
                    if visibility_changed {
                        window.set_overlay_visible(visible, visible);
                        window.refresh();
                    }
                })
                .is_ok();
            if ok {
                if visibility_changed {
                    decibell_video::VideoHub::global(cx).set_window_visible(managed.handle, visible);
                }
                managed.exclude_from_capture = settings.exclude_from_capture;
                managed.last_size = display_bounds.size;
                managed.visible = visible;
                return;
            }
            *slot = None;
        } else {
            return;
        }
    }

    close_window(slot, cx);

    let options = build_edit_canvas_window_options(
        display_id,
        display_bounds,
        settings.exclude_from_capture,
        visible,
    );
    match cx.open_window(options, build) {
        Ok(handle) => {
            let any_handle: AnyWindowHandle = handle.into();
            decibell_video::VideoHub::global(cx).set_window_visible(any_handle, visible);
            *slot = Some(ManagedWindow {
                handle: any_handle,
                display_id,
                last_size: display_bounds.size,
                last_placement: OverlayPlacement::default(),
                exclude_from_capture: settings.exclude_from_capture,
                blur: false,
                visible,
            });
        }
        Err(err) => {
            log::warn!("[overlay] failed to open edit canvas: {err:#}");
        }
    }
}

fn build_edit_canvas_window_options(
    display_id: DisplayId,
    display_bounds: Bounds<Pixels>,
    exclude_from_capture: bool,
    visible: bool,
) -> WindowOptions {
    #[cfg(target_os = "linux")]
    let layer_shell = {
        use gpui::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
        LayerShellOptions {
            namespace: "decibell-overlay-edit".to_string(),
            layer: Layer::Overlay,
            anchor: Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            exclusive_zone: Some(gpui::px(-1.0)),
            exclusive_edge: None,
            margin: None,
            keyboard_interactivity: KeyboardInteractivity::OnDemand,
        }
    };

    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(display_bounds)),
        display_id: Some(display_id),
        titlebar: None,
        focus: visible,
        show: visible,
        kind: WindowKind::Overlay(OverlayWindowOptions {
            click_through: false,
            no_activate: false,
            exclude_from_capture,
            #[cfg(target_os = "linux")]
            layer_shell,
        }),
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        inactive_frame_interval: None,
        low_power_frame_interval: None,
        ..Default::default()
    }
}

fn build_overlay_window_options(
    display_id: DisplayId,
    bounds: Bounds<Pixels>,
    placement: &OverlayPlacement,
    exclude_from_capture: bool,
    window_background: WindowBackgroundAppearance,
    namespace: &'static str,
) -> WindowOptions {
    #[cfg(target_os = "linux")]
    let layer_shell = {
        let (anchor, margin) = crate::placement::layer_shell_anchor_and_margin(placement);
        gpui::layer_shell::LayerShellOptions {
            namespace: namespace.to_string(),
            layer: gpui::layer_shell::Layer::Overlay,
            anchor,
            exclusive_zone: Some(gpui::px(-1.0)),
            exclusive_edge: None,
            margin: Some(margin),
            keyboard_interactivity: gpui::layer_shell::KeyboardInteractivity::None,
        }
    };
    #[cfg(not(target_os = "linux"))]
    let _ = (placement, namespace);

    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id: Some(display_id),
        titlebar: None,
        focus: false,
        show: true,
        kind: WindowKind::Overlay(OverlayWindowOptions {
            click_through: true,
            no_activate: true,
            exclude_from_capture,
            #[cfg(target_os = "linux")]
            layer_shell,
        }),
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background,
        inactive_frame_interval: None,
        low_power_frame_interval: None,
        ..Default::default()
    }
}

fn sync_annotation_window(
    slot: &mut Option<AnnotationWindow>,
    target: CaptureTarget,
    source_id: Option<String>,
    fallback_monitor: Option<String>,
    now: Instant,
    cx: &mut App,
) {
    if let Some(managed) = slot.as_mut()
        && managed.display_id == target.display_id
    {
        if managed.last_bounds == target.bounds {
            managed.source_id = source_id;
            managed.fallback_monitor = fallback_monitor;
            managed.is_window = target.is_window;
            managed.last_resolved = now;
            return;
        }
        let ok = managed
            .handle
            .update(cx, |_, window, _| {
                #[cfg(not(target_os = "linux"))]
                {
                    window.set_window_bounds(target.bounds);
                }
                #[cfg(target_os = "linux")]
                {
                    window.resize(target.bounds.size);
                }
            })
            .is_ok();
        if ok {
            managed.source_id = source_id;
            managed.fallback_monitor = fallback_monitor;
            managed.is_window = target.is_window;
            managed.last_resolved = now;
            managed.last_bounds = target.bounds;
            return;
        }
        *slot = None;
    }

    if let Some(old) = slot.take() {
        let _ = old.handle.update(cx, |_, window, _| {
            window.remove_window();
        });
    }

    let options = build_annotation_window_options(target.display_id, target.bounds);
    match cx.open_window(options, |_, cx| cx.new(AnnotationOverlayView::new)) {
        Ok(handle) => {
            *slot = Some(AnnotationWindow {
                handle: handle.into(),
                display_id: target.display_id,
                last_bounds: target.bounds,
                is_window: target.is_window,
                source_id,
                fallback_monitor,
                last_resolved: now,
            });
        }
        Err(err) => {
            log::warn!("[overlay] failed to open annotation overlay: {err:#}");
        }
    }
}

fn build_annotation_window_options(
    display_id: DisplayId,
    bounds: Bounds<Pixels>,
) -> WindowOptions {
    #[cfg(target_os = "linux")]
    let layer_shell = {
        use gpui::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
        LayerShellOptions {
            namespace: "decibell-overlay-annotations".to_string(),
            layer: Layer::Overlay,
            anchor: Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            exclusive_zone: Some(gpui::px(-1.0)),
            exclusive_edge: None,
            margin: None,
            keyboard_interactivity: KeyboardInteractivity::None,
        }
    };

    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id: Some(display_id),
        titlebar: None,
        focus: false,
        show: true,
        kind: WindowKind::Overlay(OverlayWindowOptions {
            click_through: true,
            no_activate: true,
            // Always exclude annotations from screen capture so they never
            // feedback-loop back into the outgoing stream.
            exclude_from_capture: true,
            #[cfg(target_os = "linux")]
            layer_shell,
        }),
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        inactive_frame_interval: None,
        low_power_frame_interval: None,
        ..Default::default()
    }
}
