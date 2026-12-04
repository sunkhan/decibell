//! The Decibell desktop client.

// The shipped Windows build opens no console window; development builds keep theirs (stderr).
#![cfg_attr(all(windows, feature = "ship"), windows_subsystem = "windows")]

use std::process::ExitCode;

use decibell_app::{args::Args, boot};

#[cfg(all(target_os = "linux", target_env = "gnu"))]
extern "C" fn configure_glibc_malloc() {
    // Pin glibc's mmap threshold at 128 KiB (disabling dynamic growth up to 32 MiB) and cap
    // per-thread arena count. Multi-hundred-KiB / multi-MiB image decodes, video frame buffers,
    // and FFmpeg/CUDA host allocations then come from mmap and unmap back to the OS immediately
    // on drop instead of lingering in 64 MiB thread arenas or inflating 2 MiB transparent huge
    // pages on kernels with THP=always.
    // Development builds only: DECIBELL_MALLOC_DEFAULTS leaves glibc's defaults, to measure what the
    // pin costs and saves (audit 2, D-26). Read with getenv: this runs before `main`.
    #[cfg(not(feature = "ship"))]
    if !unsafe { libc::getenv(c"DECIBELL_MALLOC_DEFAULTS".as_ptr()) }.is_null() {
        return;
    }
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_ARENA_MAX, 4);
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[used]
#[unsafe(link_section = ".init_array")]
static CONFIGURE_GLIBC_MALLOC: extern "C" fn() = configure_glibc_malloc;

fn main() -> ExitCode {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    configure_glibc_malloc();

    // First: the panic hook that decides between "caught, carry on" and "report and end the
    // process" (the release profile unwinds so the core's guarded workers recover, as in Electron;
    // a panic nothing catches still ends the process: decibell_release::crash).
    decibell_release::crash::install_panic_hook();
    decibell_harness::perf::start();
    // SVT-AV1 (the software screen-share encoder of last resort) prints its whole configuration to
    // stderr every time it opens unless told otherwise; level 1 keeps its errors. A value the user
    // set wins.
    if std::env::var_os("SVT_LOG").is_none() {
        // SAFETY: nothing has spawned a thread yet (`perf::start` only reads the clock), so no
        // other thread can be reading the environment.
        unsafe { std::env::set_var("SVT_LOG", "1") };
    }
    match Args::parse(std::env::args().skip(1)) {
        Ok(args) => {
            for arg in &args.ignored {
                eprintln!("decibell: ignoring unknown argument {arg:?}");
            }
            boot::run(args)
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
    }
}
