//! One running instance per profile directory (Electron's `requestSingleInstanceLock` and
//! `second-instance`): a second start hands its command line to the first and exits.
//!
//! - **Who is first**: an exclusive lock on a file of the profile (`File::try_lock`), held by the
//!   first instance for its whole life and dropped by the system when it exits, crashed or not.
//!   So two profiles (a test's, a development one, the shipped one) run side by side.
//! - **The hand-over**: Linux / Unix: a Unix socket in the profile (`instance.sock`, mode `0600`), or
//!   in `$XDG_RUNTIME_DIR` named after the profile when that path is too long for a socket; the
//!   first instance accepts only its own user (`SO_PEERCRED`).
//!   Windows: a named pipe named after the profile (only its user can write to it; no remote
//!   clients); the second start lets the first take the foreground (`AllowSetForegroundWindow` on
//!   the pipe server's process id).
//! - **The listener** is one named thread blocked in `accept`: it wakes only when a second start
//!   connects, queues the request for the UI thread (one wake) and answers at once.
//!
//! Message: a 4-byte little-endian length, then the [`Launch`] as JSON. Answer: one byte.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};

use crate::launch::Launch;

/// A request larger than this is refused (a command line is a few hundred bytes).
const MAX_MESSAGE: usize = 64 * 1024;
/// How long a second start keeps trying to reach the first (which may have taken the lock a
/// moment before it listens) before giving up.
const CONNECT_PATIENCE: Duration = Duration::from_secs(3);
/// How long either side waits for the other once connected.
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const ACK: u8 = 1;

/// What [`start`] found.
pub enum Start {
    /// This is the profile's only instance: keep it (the lock lives as long as it does) and
    /// [`Instance::serve`] it once the window is up.
    First(Instance),
    /// Another instance of this profile runs and took the request.
    Forwarded { took: Duration },
}

/// The lock and the endpoint of the first instance.
pub struct Instance {
    lock: File,
    endpoint: Endpoint,
}

/// Where the endpoint of the instance for `profile` lives, and the lock file's path.
#[derive(Debug, Clone)]
pub struct Paths {
    pub lock: PathBuf,
    /// Unix: the socket. Windows: unused (a named pipe, `pipe_name`).
    pub endpoint: PathBuf,
}

impl Paths {
    pub fn for_profile(profile: &Path) -> Result<Paths> {
        std::fs::create_dir_all(profile).with_context(|| format!("creating {}", profile.display()))?;
        let canonical = profile.canonicalize().unwrap_or_else(|_| profile.to_path_buf());
        let lock = canonical.join("instance.lock");
        #[cfg(unix)]
        let endpoint = {
            // In the profile (it goes with it), unless the path is too long for `sun_path` (108
            // bytes on Linux, 104 bytes on macOS): then in `$XDG_RUNTIME_DIR`, `std::env::temp_dir()`,
            // or `/tmp`, named after the profile.
            let in_profile = canonical.join("instance.sock");
            if in_profile.as_os_str().len() > 100 {
                // `"/decibell-0123456789abcdef.sock"` is 31 bytes, leaving room <= 100 bytes total.
                let fallback_dir = std::env::var_os("XDG_RUNTIME_DIR")
                    .map(PathBuf::from)
                    .filter(|d| d.is_dir() && d.as_os_str().len() <= 68)
                    .or_else(|| {
                        let tmp = std::env::temp_dir();
                        (tmp.is_dir() && tmp.as_os_str().len() <= 68).then_some(tmp)
                    })
                    .unwrap_or_else(|| PathBuf::from("/tmp"));
                fallback_dir.join(format!("decibell-{:016x}.sock", fnv1a(&canonical)))
            } else {
                in_profile
            }
        };
        // Windows: the pipe has no file; a path that never exists keeps `remove_endpoint` a no-op.
        #[cfg(not(unix))]
        let endpoint = canonical.join("instance.pipe");
        Ok(Paths { lock, endpoint })
    }
}

/// FNV-1a over the path's bytes: a name that is the same in every process (std's hasher is
/// randomised per process).
fn fnv1a(path: &Path) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Become the profile's instance, or hand `launch` to the one that is.
pub fn start(profile: &Path, launch: &Launch) -> Result<Start> {
    let paths = Paths::for_profile(profile)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&paths.lock)
        .with_context(|| format!("opening {}", paths.lock.display()))?;
    match lock.try_lock() {
        Ok(()) => {
            let endpoint = Endpoint::bind(&paths)?;
            Ok(Start::First(Instance { lock, endpoint }))
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            let started = Instant::now();
            forward(&paths, launch)?;
            Ok(Start::Forwarded { took: started.elapsed() })
        }
        Err(std::fs::TryLockError::Error(e)) => Err(e).with_context(|| format!("locking {}", paths.lock.display())),
    }
}

impl Instance {
    /// Starts the listener: what second starts send arrives on the returned channel (drain it on
    /// the UI thread; nothing is sent while nobody starts the app again).
    pub fn serve(self) -> Result<UnboundedReceiver<Launch>> {
        let (tx, rx) = unbounded();
        let Instance { lock, endpoint } = self;
        std::thread::Builder::new()
            .name("decibell-instance".into())
            .spawn(move || {
                // The lock lives as long as the listener: the process's life.
                let _lock = lock;
                endpoint.accept_loop(tx);
            })
            .context("starting the instance listener")?;
        Ok(rx)
    }

    /// Where its endpoint is (removed again by [`remove_endpoint`] at quit).
    pub fn endpoint_path(&self) -> &Path {
        &self.endpoint.path
    }
}

/// Removes the endpoint's file at quit (the lock file stays: it is only ever locked).
pub fn remove_endpoint(path: &Path) {
    let _ = std::fs::remove_file(path);
}

fn encode(launch: &Launch) -> Result<Vec<u8>> {
    let body = serde_json::to_vec(launch)?;
    let mut message = (body.len() as u32).to_le_bytes().to_vec();
    message.extend(body);
    Ok(message)
}

fn decode(stream: &mut impl Read) -> Result<Launch> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_MESSAGE {
        bail!("a {len}-byte request");
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

/// One accepted connection: read the request, queue it, answer.
fn handle(stream: &mut (impl Read + Write), tx: &UnboundedSender<Launch>) -> Result<()> {
    let launch = decode(stream)?;
    tx.unbounded_send(launch).ok();
    stream.write_all(&[ACK])?;
    Ok(())
}

fn forward(paths: &Paths, launch: &Launch) -> Result<()> {
    let message = encode(launch)?;
    let started = Instant::now();
    loop {
        match Endpoint::connect(paths, &message) {
            Ok(()) => return Ok(()),
            Err(e) if started.elapsed() < CONNECT_PATIENCE => {
                log::debug!("[instance] the running instance isn't listening yet: {e:#}");
                // The first instance holds the lock but has not bound its endpoint yet: a start
                // racing another, never a steady state.
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e).context("the running instance didn't answer"),
        }
    }
}

#[cfg(unix)]
struct Endpoint {
    path: PathBuf,
    listener: std::os::unix::net::UnixListener,
}

#[cfg(unix)]
impl Endpoint {
    fn bind(paths: &Paths) -> Result<Endpoint> {
        use std::os::unix::fs::PermissionsExt as _;
        // We hold the lock: a socket file here is a dead instance's.
        let _ = std::fs::remove_file(&paths.endpoint);
        let listener = std::os::unix::net::UnixListener::bind(&paths.endpoint)
            .with_context(|| format!("listening on {}", paths.endpoint.display()))?;
        std::fs::set_permissions(&paths.endpoint, std::fs::Permissions::from_mode(0o600))?;
        Ok(Endpoint { path: paths.endpoint.clone(), listener })
    }

    fn accept_loop(self, tx: UnboundedSender<Launch>) {
        for stream in self.listener.incoming() {
            let mut stream = match stream {
                Ok(stream) => stream,
                Err(e) => {
                    log::warn!("[instance] accept failed: {e}");
                    continue;
                }
            };
            if !same_user(&stream) {
                log::warn!("[instance] refused a connection from another user");
                continue;
            }
            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            if let Err(e) = handle(&mut stream, &tx) {
                log::warn!("[instance] a second start's request: {e:#}");
            }
        }
    }

    fn connect(paths: &Paths, message: &[u8]) -> Result<()> {
        let mut stream = std::os::unix::net::UnixStream::connect(&paths.endpoint)
            .with_context(|| format!("connecting to {}", paths.endpoint.display()))?;
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        stream.write_all(message)?;
        let mut ack = [0u8; 1];
        stream.read_exact(&mut ack)?;
        if ack[0] != ACK {
            bail!("unexpected answer {}", ack[0]);
        }
        Ok(())
    }
}

/// The peer is this process's user (`SO_PEERCRED`; the socket's mode already keeps others out).
#[cfg(target_os = "linux")]
fn same_user(stream: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd as _;
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes of the sizes given; the descriptor is open.
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    } == 0;
    // SAFETY: getuid has no preconditions.
    ok && cred.uid == unsafe { libc::getuid() }
}

/// The peer is this process's user (`getpeereid`; the socket's mode already keeps others out).
#[cfg(target_os = "macos")]
fn same_user(stream: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd as _;
    let mut euid: libc::uid_t = libc::uid_t::MAX;
    let mut egid: libc::gid_t = libc::gid_t::MAX;
    // SAFETY: `euid` and `egid` are valid for writes; the descriptor is open.
    let ok = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) } == 0;
    // SAFETY: `geteuid` has no preconditions.
    ok && euid == unsafe { libc::geteuid() }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn same_user(_: &std::os::unix::net::UnixStream) -> bool {
    true
}

/// Windows: a named pipe per profile (`\\.\pipe\decibell-<hash of the profile path>`), served by the
/// first instance (`crate::win32::Pipe`). The lock file says who is first; the pipe only carries the
/// hand-over. Its default security lets only the creating user (and administrators, SYSTEM) open it
/// for writing; remote clients are refused (`PIPE_REJECT_REMOTE_CLIENTS`).
#[cfg(windows)]
struct Endpoint {
    path: PathBuf,
    pipe: crate::win32::Pipe,
}

#[cfg(windows)]
fn pipe_name(paths: &Paths) -> String {
    let profile = paths.lock.parent().unwrap_or(&paths.lock);
    format!(r"\\.\pipe\decibell-{:016x}", fnv1a(profile))
}

#[cfg(windows)]
impl Endpoint {
    fn bind(paths: &Paths) -> Result<Endpoint> {
        let pipe = crate::win32::Pipe::create(&pipe_name(paths)).context("creating the instance pipe")?;
        Ok(Endpoint { path: paths.endpoint.clone(), pipe })
    }

    fn accept_loop(self, tx: UnboundedSender<Launch>) {
        loop {
            match self.pipe.accept() {
                Ok(()) => {}
                Err(e) => {
                    // The handle is unusable: no more second starts reach this instance.
                    log::warn!("[instance] the pipe stopped accepting: {e:#}");
                    return;
                }
            }
            let mut stream = self.pipe.stream();
            if let Err(e) = handle(&mut stream, &tx) {
                log::warn!("[instance] a second start's request: {e:#}");
            }
            self.pipe.disconnect();
        }
    }

    fn connect(paths: &Paths, message: &[u8]) -> Result<()> {
        let client = crate::win32::PipeClient::open(&pipe_name(paths))?;
        // The running instance may take the foreground: Windows lets the process the user started
        // (this one) hand that right to another, and GPUI's activation then succeeds there.
        if let Some(pid) = client.server_process_id() {
            crate::win32::allow_foreground(pid);
        }
        let mut stream = client.stream();
        stream.write_all(message)?;
        let mut ack = [0u8; 1];
        stream.read_exact(&mut ack)?;
        if ack[0] != ACK {
            bail!("unexpected answer {}", ack[0]);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;

    #[test]
    fn a_second_start_hands_over_and_profiles_are_apart() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let launch = Launch { links: vec!["decibell://invite/ABCD234567".into()], hotkey: None, activation_token: Some("t1".into()) };
        let Start::First(first) = start(&a, &Launch::default()).unwrap() else { panic!("a: not first") };
        // Another profile is its own instance.
        let Start::First(_other) = start(&b, &Launch::default()).unwrap() else { panic!("b: not first") };
        let mut rx = first.serve().unwrap();
        let Start::Forwarded { took } = start(&a, &launch).unwrap() else { panic!("a again: not forwarded") };
        assert!(took < Duration::from_secs(1), "{took:?}");
        let got = futures::executor::block_on(rx.next()).unwrap();
        assert_eq!(got, launch);
    }

    #[test]
    fn requests_round_trip() {
        let launch = Launch { links: vec![], hotkey: Some("push_to_talk:up".into()), activation_token: None };
        let bytes = encode(&launch).unwrap();
        assert_eq!(decode(&mut bytes.as_slice()).unwrap(), launch);
        let mut huge = ((MAX_MESSAGE + 1) as u32).to_le_bytes().to_vec();
        huge.extend([0u8; 8]);
        assert!(decode(&mut huge.as_slice()).is_err());
    }

    #[test]
    fn names_are_stable() {
        assert_eq!(fnv1a(Path::new("/home/a/.config/decibell")), fnv1a(Path::new("/home/a/.config/decibell")));
        assert_ne!(fnv1a(Path::new("/home/a/.config/decibell")), fnv1a(Path::new("/tmp/p")));
    }

    #[cfg(unix)]
    #[test]
    fn long_profile_path_falls_back_under_sun_path_limit() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a".repeat(50)).join("b".repeat(50));
        let paths = Paths::for_profile(&deep).unwrap();
        assert!(
            paths.endpoint.as_os_str().len() <= 100,
            "endpoint too long for sun_path: {}",
            paths.endpoint.display()
        );
    }
}
