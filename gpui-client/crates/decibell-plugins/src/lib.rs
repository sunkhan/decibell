#![deny(clippy::all)]

//! Sandboxed WebAssembly (`wasmi`) plugin framework for Decibell.
//!
//! Pure Rust + tokio (no GPUI or `decibell-core` dependency): host integration
//! plugs in via [`HostHooks`] callbacks and renders [`OverlayScene`] /
//! [`OverlayCard`] declaratively in GPUI.

pub mod error;
pub mod http_fetch;
pub mod ingest;
pub mod installer;
pub mod manager;
pub mod manifest;
pub mod runtime;
pub mod schema;
pub mod steam_config;
pub mod storage;

pub use error::PluginError;
pub use installer::{InstalledPlugin, PluginRegistry};
pub use manager::{HostHooks, PluginManager, PluginStatus};
pub use manifest::PluginManifest;
pub use schema::{
    Anchor, AnchorOrigin, CalibrationMeta, Hitbox, HostEvent, InspectorPanel, NormalizedRect,
    OverlayCard, OverlayScene, PluginInitContext, PluginRole, RichSpan, StatIcon, StatItem,
    StatusBadge, SteamConfigOp, SteamConfigRequestPayload, Tone, Widget,
};
