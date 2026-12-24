//! What the UI asks for: store updates plus the core call, as the renderer's handlers
//! do them (`handleLogin`, `openServer`, `refetchRoster`, …). Plain functions over
//! `&mut App`; each names the renderer code it ports.

pub mod annotations;
pub mod auth;
pub mod calls;
pub mod chat;
pub mod clips;
pub mod devices;
pub mod dm;
pub mod e2ee;
pub mod friends;
pub mod hotkeys;
pub mod notifications;
pub mod p2p_transfer;
pub mod presence;
pub mod servers;
pub mod settings;
pub mod soundboard;
pub mod sounds;
pub mod takeover;
pub mod threads;
pub mod transfers;
pub mod voice;
