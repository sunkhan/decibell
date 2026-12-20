//! Safe Rust SDK for writing Decibell `decibell_v1` WebAssembly plugins.
//!
//! Implement [`Plugin`] and call [`export_plugin!`] once at crate root:
//!
//! ```rust
//! use decibell_plugin_sdk::{export_plugin, HostEvent, OverlayCard, Plugin, PluginInitContext};
//!
//! #[derive(Default)]
//! struct MyPlugin;
//!
//! impl Plugin for MyPlugin {
//!     fn init(&mut self, _ctx: PluginInitContext) -> i32 { 0 }
//!     fn on_event(&mut self, _event: HostEvent) -> i32 { 0 }
//!     fn on_hover(&mut self, _hitbox_id: &str) -> Option<OverlayCard> { None }
//! }
//!
//! export_plugin!(MyPlugin);
//! ```

pub mod abi;
pub mod schema;

pub use abi::{host, LogLevel, ERR_CAPABILITY_DENIED, ERR_INTERNAL, ERR_INVALID_ARG, ERR_OK, ERR_RATE_LIMITED, ERR_TOO_LARGE};
pub use base64;
pub use schema::*;
pub use serde_json;

pub const ABI_VERSION: u32 = 1;

pub trait Plugin: Default + 'static {
    fn init(&mut self, ctx: PluginInitContext) -> i32;
    fn on_event(&mut self, event: HostEvent) -> i32;
    fn on_hover(&mut self, _hitbox_id: &str) -> Option<OverlayCard> {
        None
    }
    fn on_action(&mut self, _action_id: &str) -> i32 {
        0
    }
    fn shutdown(&mut self) {}
}

#[doc(hidden)]
pub fn alloc_buffer(len: i32) -> i32 {
    if len <= 0 {
        return 0;
    }
    let mut v = Vec::<u8>::with_capacity(len as usize);
    let ptr = v.as_mut_ptr();
    std::mem::forget(v);
    ptr as i32
}

#[doc(hidden)]
pub unsafe fn dealloc_buffer(ptr: i32, len: i32) {
    if ptr == 0 || len <= 0 {
        return;
    }
    drop(Vec::from_raw_parts(ptr as *mut u8, 0, len as usize));
}

#[doc(hidden)]
pub fn leak_bytes(mut bytes: Vec<u8>) -> u64 {
    if bytes.is_empty() {
        return 0;
    }
    bytes.shrink_to_fit();
    let len = bytes.len();
    let ptr = bytes.as_mut_ptr() as i32;
    std::mem::forget(bytes);
    ((ptr as u32 as u64) << 32) | (len as u32 as u64)
}

#[macro_export]
macro_rules! export_plugin {
    ($plugin_ty:ty) => {
        static mut __DECIBELL_PLUGIN: Option<$plugin_ty> = None;

        #[allow(static_mut_refs)]
        fn __decibell_plugin() -> &'static mut $plugin_ty {
            unsafe {
                if __DECIBELL_PLUGIN.is_none() {
                    __DECIBELL_PLUGIN = Some(<$plugin_ty as Default>::default());
                }
                __DECIBELL_PLUGIN.as_mut().unwrap()
            }
        }

        #[no_mangle]
        pub extern "C" fn decibell_abi_version() -> u32 {
            $crate::ABI_VERSION
        }

        #[no_mangle]
        pub extern "C" fn alloc(len: i32) -> i32 {
            $crate::alloc_buffer(len)
        }

        #[no_mangle]
        pub extern "C" fn dealloc(ptr: i32, len: i32) {
            unsafe { $crate::dealloc_buffer(ptr, len) }
        }

        #[no_mangle]
        pub extern "C" fn plugin_init(ptr: i32, len: i32) -> i32 {
            let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len.max(0) as usize) };
            let Ok(ctx) = $crate::serde_json::from_slice::<$crate::PluginInitContext>(bytes) else {
                return $crate::ERR_INVALID_ARG;
            };
            <$plugin_ty as $crate::Plugin>::init(__decibell_plugin(), ctx)
        }

        #[no_mangle]
        pub extern "C" fn plugin_shutdown() {
            <$plugin_ty as $crate::Plugin>::shutdown(__decibell_plugin());
        }

        #[no_mangle]
        pub extern "C" fn on_event(ptr: i32, len: i32) -> i32 {
            let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len.max(0) as usize) };
            let Ok(ev) = $crate::serde_json::from_slice::<$crate::HostEvent>(bytes) else {
                return $crate::ERR_INVALID_ARG;
            };
            <$plugin_ty as $crate::Plugin>::on_event(__decibell_plugin(), ev)
        }

        #[no_mangle]
        pub extern "C" fn on_hover(ptr: i32, len: i32) -> u64 {
            let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len.max(0) as usize) };
            let Ok(id) = std::str::from_utf8(bytes) else {
                return 0;
            };
            match <$plugin_ty as $crate::Plugin>::on_hover(__decibell_plugin(), id) {
                Some(card) => match $crate::serde_json::to_vec(&card) {
                    Ok(json) => $crate::leak_bytes(json),
                    Err(_) => 0,
                },
                None => 0,
            }
        }

        #[no_mangle]
        pub extern "C" fn on_action(ptr: i32, len: i32) -> i32 {
            let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len.max(0) as usize) };
            let Ok(id) = std::str::from_utf8(bytes) else {
                return $crate::ERR_INVALID_ARG;
            };
            <$plugin_ty as $crate::Plugin>::on_action(__decibell_plugin(), id)
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct DummyPlugin;
    impl Plugin for DummyPlugin {
        fn init(&mut self, _ctx: PluginInitContext) -> i32 {
            0
        }
        fn on_event(&mut self, _event: HostEvent) -> i32 {
            0
        }
        fn on_hover(&mut self, hitbox_id: &str) -> Option<OverlayCard> {
            (hitbox_id == "ab0").then(|| OverlayCard {
                title: "Test".into(),
                subtitle: None,
                badge: None,
                accent: None,
                header_meta: None,
                body: vec![Widget::Divider],
            })
        }
    }

    export_plugin!(DummyPlugin);

    #[test]
    fn schema_round_trip_and_export_macro() {
        assert_eq!(decibell_abi_version(), 1);
        let scene = OverlayScene {
            status_badge: Some(StatusBadge {
                label: "Active".into(),
                tone: Tone::Accent,
            }),
            hitboxes: vec![Hitbox {
                id: "ab0".into(),
                label: Some("Q".into()),
                anchor: Anchor::PanoramaHeightAnchored {
                    ref_height: 1080.0,
                    origin: AnchorOrigin::BottomCenter,
                    dx: -186.0,
                    dy: -108.0,
                    w: 64.0,
                    h: 64.0,
                },
                layer: 0,
                card: None,
            }],
            ..Default::default()
        };
        let raw = serde_json::to_vec(&scene).unwrap();
        let parsed: OverlayScene = serde_json::from_slice(&raw).unwrap();
        assert_eq!(parsed, scene);
    }
}
