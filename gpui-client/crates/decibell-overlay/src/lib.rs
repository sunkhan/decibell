//! Native compositor overlay for Decibell (Windows DirectComposition + Wayland `wlr-layer-shell`).
//!
//! - **Zero idle cost**: compact surfaces exist only while in voice/call, showing a notification
//!   or incoming call, or unlocked for editing.
//! - **Zero polling timers**: speaking hold-decay and toast expiration run on single-shot GPUI
//!   tasks that exist strictly while a deadline is pending.
//! - **Per-row dirtying**: Voice HUD rows subscribe to keyed `SpeakingChanged` events for only
//!   their own uid.

pub mod annotation_overlay;
pub mod edit_canvas;
pub mod game_watcher;
pub mod manager;
pub mod notifications_hud;
pub mod placement;
pub mod quick_actions_hud;
pub mod state;
pub mod stream_hud;
pub mod voice_hud;

pub use annotation_overlay::{
    AnnotationOverlayView, CaptureTarget, SourceTarget, parse_source_id, resolve_capture_target,
    should_show_annotation_overlay,
};
pub use edit_canvas::EditCanvasView;
pub use manager::OverlayManager;
pub use placement::{
    ClampResult, OVERLAY_EDGE_INSET_PX, clamp_drag_position, compute_window_bounds,
    is_bottom_aligned, is_right_aligned, resolve_display,
};
pub use state::{
    OverlayParticipant, OverlayRuntimeState, OverlayToast, OverlayToastQueue, SpeakingHoldTracker,
    SurfaceInputs, SurfacePlan, compute_surface_plan, select_voice_participants,
    should_suppress_os_notifications,
};
