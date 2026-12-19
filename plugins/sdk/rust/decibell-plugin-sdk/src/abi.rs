//! Safe wrappers around `decibell_v1` host imports.
//! On non-`wasm32` targets, these compile to harmless stubs so plugin authors
//! can unit-test their logic with `cargo test`.

use crate::schema::{OverlayScene, SteamConfigRequestPayload};

pub const ERR_OK: i32 = 0;
pub const ERR_CAPABILITY_DENIED: i32 = -1;
pub const ERR_INVALID_ARG: i32 = -2;
pub const ERR_RATE_LIMITED: i32 = -3;
pub const ERR_TOO_LARGE: i32 = -4;
pub const ERR_INTERNAL: i32 = -5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
}

#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "decibell_v1")]
extern "C" {
    fn host_log(level: i32, ptr: *const u8, len: i32);
    fn host_now_ms() -> i64;
    fn host_send_sideband(is_snapshot: i32, ptr: *const u8, len: i32) -> i32;
    fn host_set_overlay(ptr: *const u8, len: i32) -> i32;
    fn host_http_get(req_id: i64, ptr: *const u8, len: i32) -> i32;
    fn host_storage_read(key_ptr: *const u8, key_len: i32) -> u64;
    fn host_storage_write(key_ptr: *const u8, key_len: i32, val_ptr: *const u8, val_len: i32) -> i32;
    fn host_storage_delete(key_ptr: *const u8, key_len: i32) -> i32;
    fn host_request_steam_config(ptr: *const u8, len: i32) -> i32;
}

pub mod host {
    use super::*;

    pub fn log(level: LogLevel, msg: &str) {
        #[cfg(target_arch = "wasm32")]
        unsafe {
            host_log(level as i32, msg.as_ptr(), msg.len() as i32);
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = (level, msg);
    }

    pub fn now_ms() -> i64 {
        #[cfg(target_arch = "wasm32")]
        unsafe {
            return host_now_ms();
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
        }
    }

    pub fn send_sideband(body: &[u8], is_snapshot: bool) -> Result<(), i32> {
        #[cfg(target_arch = "wasm32")]
        {
            let rc = unsafe {
                host_send_sideband(is_snapshot as i32, body.as_ptr(), body.len() as i32)
            };
            if rc == ERR_OK { Ok(()) } else { Err(rc) }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (body, is_snapshot);
            Ok(())
        }
    }

    pub fn set_overlay(scene: &OverlayScene) -> Result<(), i32> {
        let json = serde_json::to_vec(scene).map_err(|_| ERR_INVALID_ARG)?;
        #[cfg(target_arch = "wasm32")]
        {
            let rc = unsafe { host_set_overlay(json.as_ptr(), json.len() as i32) };
            if rc == ERR_OK { Ok(()) } else { Err(rc) }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = json;
            Ok(())
        }
    }

    pub fn http_get(req_id: i64, url: &str) -> Result<(), i32> {
        #[cfg(target_arch = "wasm32")]
        {
            let rc = unsafe { host_http_get(req_id, url.as_ptr(), url.len() as i32) };
            if rc == ERR_OK { Ok(()) } else { Err(rc) }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (req_id, url);
            Ok(())
        }
    }

    pub fn storage_read(key: &str) -> Option<Vec<u8>> {
        #[cfg(target_arch = "wasm32")]
        {
            let packed = unsafe { host_storage_read(key.as_ptr(), key.len() as i32) };
            if packed == 0 {
                return None;
            }
            let ptr = (packed >> 32) as u32 as *mut u8;
            let len = (packed & 0xffff_ffff) as u32 as usize;
            let bytes = unsafe { Vec::from_raw_parts(ptr, len, len) };
            Some(bytes)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = key;
            None
        }
    }

    pub fn storage_write(key: &str, value: &[u8]) -> Result<(), i32> {
        #[cfg(target_arch = "wasm32")]
        {
            let rc = unsafe {
                host_storage_write(
                    key.as_ptr(),
                    key.len() as i32,
                    value.as_ptr(),
                    value.len() as i32,
                )
            };
            if rc == ERR_OK { Ok(()) } else { Err(rc) }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (key, value);
            Ok(())
        }
    }

    pub fn storage_delete(key: &str) -> Result<(), i32> {
        #[cfg(target_arch = "wasm32")]
        {
            let rc = unsafe { host_storage_delete(key.as_ptr(), key.len() as i32) };
            if rc == ERR_OK { Ok(()) } else { Err(rc) }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = key;
            Ok(())
        }
    }

    pub fn request_steam_config(req: &SteamConfigRequestPayload) -> Result<(), i32> {
        let json = serde_json::to_vec(req).map_err(|_| ERR_INVALID_ARG)?;
        #[cfg(target_arch = "wasm32")]
        {
            let rc = unsafe { host_request_steam_config(json.as_ptr(), json.len() as i32) };
            if rc == ERR_OK { Ok(()) } else { Err(rc) }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = json;
            Ok(())
        }
    }
}
