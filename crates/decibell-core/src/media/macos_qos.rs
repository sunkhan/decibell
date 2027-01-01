//! Apple Silicon QoS scheduling hints and CoreAudio Audio Workgroup membership.
//!
//! These are strictly OS scheduler placement hints: they never alter audio sample pipelines,
//! ring buffers, resamplers, or CoreAudio HAL callbacks.

#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::mem;
use std::ptr;

/// `<sys/qos.h>` ABI constants (frozen since OS X 10.10).
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
const QOS_CLASS_USER_INITIATED: u32 = 0x19;
const QOS_CLASS_UTILITY: u32 = 0x11;
const QOS_CLASS_BACKGROUND: u32 = 0x09;

/// `kAudioDevicePropertyIOThreadOSWorkgroup` (`'oswg'`), `kAudioObjectPropertyScopeGlobal` (`'glob'`).
const K_AUDIO_DEVICE_PROPERTY_IO_THREAD_OS_WORKGROUP: u32 = u32::from_be_bytes(*b"oswg");
const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;

#[repr(C)]
struct AudioObjectPropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

/// Exact ABI layout of `os_workgroup_join_token_opaque_s` on 64-bit Darwin (`<os/workgroup_base.h>`).
#[repr(C)]
struct OsWorkgroupJoinToken {
    sig: u32,
    opaque: [u8; 36],
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyData(
        object_id: u32,
        address: *const AudioObjectPropertyAddress,
        qualifier_data_size: u32,
        qualifier_data: *const c_void,
        io_data_size: *mut u32,
        out_data: *mut c_void,
    ) -> i32;
}

unsafe extern "C" {
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    fn pthread_self() -> *mut c_void;
    fn os_workgroup_join(wg: *mut c_void, token_out: *mut OsWorkgroupJoinToken) -> i32;
    fn os_workgroup_leave(wg: *mut c_void, token: *mut OsWorkgroupJoinToken);
    fn os_release(object: *mut c_void);
}

/// Hint macOS to schedule the current thread on Performance cores for low-latency audio work.
pub(crate) fn set_thread_qos_user_interactive() {
    unsafe {
        let _ = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

/// Hint macOS to schedule the current thread for user-initiated media work.
#[allow(dead_code)]
pub fn set_thread_qos_user_initiated() {
    unsafe {
        let _ = pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED, 0);
    }
}

/// Hint macOS to schedule the current thread on Efficiency cores for utility background work.
#[allow(dead_code)]
pub fn set_thread_qos_utility() {
    unsafe {
        let _ = pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0);
    }
}

/// Hint macOS to schedule the current thread on Efficiency cores for lowest-priority housekeeping.
#[allow(dead_code)]
pub fn set_thread_qos_background() {
    unsafe {
        let _ = pthread_set_qos_class_self_np(QOS_CLASS_BACKGROUND, 0);
    }
}

/// RAII membership in a CoreAudio device's real-time I/O Audio Workgroup (`os_workgroup_t`).
///
/// Must be dropped on the same OS thread that joined it (LIFO order if nested). Joining the
/// output device's Audio Workgroup informs the Apple Silicon scheduler that this DSP thread
/// collaborates with the CoreAudio HAL I/O thread for deterministic, pop-free scheduling on
/// Performance cores.
pub(crate) struct AudioWorkgroupGuard {
    workgroup: *mut c_void,
    token: OsWorkgroupJoinToken,
    owner_thread: *mut c_void,
}

impl AudioWorkgroupGuard {
    /// Queries `kAudioDevicePropertyIOThreadOSWorkgroup` for `audio_device_id` and joins the
    /// calling thread into it. Returns `None` cleanly if the device does not expose a workgroup
    /// (e.g. some virtual/aggregate drivers) or if joining fails.
    pub(crate) fn join_device(audio_device_id: u32) -> Option<Self> {
        if audio_device_id == 0 {
            return None;
        }
        let addr = AudioObjectPropertyAddress {
            selector: K_AUDIO_DEVICE_PROPERTY_IO_THREAD_OS_WORKGROUP,
            scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut workgroup: *mut c_void = ptr::null_mut();
        let mut size = mem::size_of::<*mut c_void>() as u32;
        // SAFETY: `workgroup` is a valid out-pointer sized for one `os_workgroup_t`.
        let status = unsafe {
            AudioObjectGetPropertyData(
                audio_device_id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                (&mut workgroup as *mut *mut c_void).cast(),
            )
        };
        if status != 0 || size as usize != mem::size_of::<*mut c_void>() || workgroup.is_null() {
            return None;
        }
        let mut token = OsWorkgroupJoinToken {
            sig: 0,
            opaque: [0u8; 36],
        };
        // SAFETY: `workgroup` is a live retained `os_workgroup_t`; `token` matches the 64-bit
        // macOS ABI layout of `os_workgroup_join_token_s`.
        let joined = unsafe { os_workgroup_join(workgroup, &mut token) };
        if joined != 0 {
            unsafe { os_release(workgroup) };
            log::debug!(
                "[audio] CoreAudio workgroup join declined for device {audio_device_id}: errno {joined}"
            );
            return None;
        }
        log::debug!("[audio] joined CoreAudio IO workgroup for device {audio_device_id}");
        Some(Self {
            workgroup,
            token,
            owner_thread: unsafe { pthread_self() },
        })
    }
}

impl Drop for AudioWorkgroupGuard {
    fn drop(&mut self) {
        // SAFETY: `os_workgroup_leave` must be called on the thread that joined; if dropped
        // from the matching thread we leave cleanly, then release the `os_workgroup_t`.
        unsafe {
            if pthread_self() == self.owner_thread {
                os_workgroup_leave(self.workgroup, &mut self.token);
            }
            os_release(self.workgroup);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::traits::HostTrait;

    #[test]
    fn qos_hints_and_default_workgroup_are_safe() {
        set_thread_qos_user_initiated();
        // `0` (kAudioObjectUnknown) must be a clean no-op.
        assert!(AudioWorkgroupGuard::join_device(0).is_none());
        let host = cpal::default_host();
        if let Some(dev) = host.default_output_device() {
            let id = dev.audio_device_id();
            // Joining and immediately dropping must never crash or abort (id may be 0
            // under headless/sandboxed runners without CoreAudio HAL access).
            let guard = AudioWorkgroupGuard::join_device(id);
            eprintln!("CoreAudio default output device id={id}, workgroup joined={}", guard.is_some());
        }
    }
}
