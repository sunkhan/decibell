//! A loopback TCP proxy a self-test puts in front of the local stack's central and cuts: every
//! live connection is shut down and new ones are closed at once until it is restored. This is how
//! the tests take central's link away from the app (a network drop, a central restart) without
//! touching the stack, which other tests and agents share: only the proxy the test started is cut.
//!
//! [`Proxy::listen_for_cuts`] lets a check inside the app's child process drive the parent's proxy
//! through files in a directory of the parent's: `cut` cuts, `restore` restores, each answered by
//! `cut-done` / `restored` (no other channel runs between the two processes).

use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;

pub struct Proxy {
    /// Where the app connects (`DECIBELL_CENTRAL=<addr>`).
    pub addr: String,
    state: Arc<ProxyState>,
}

#[derive(Default)]
struct ProxyState {
    /// Where new connections go (`set_upstream` moves them).
    upstream: Mutex<String>,
    cut: AtomicBool,
    stop: AtomicBool,
    accepted: AtomicUsize,
    live: Mutex<Vec<TcpStream>>,
}

impl Proxy {
    /// A proxy on a free loopback port in front of `upstream` (`host:port`).
    pub fn start(upstream: &str) -> Result<Proxy> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?.to_string();
        let state = Arc::new(ProxyState { upstream: Mutex::new(upstream.to_string()), ..ProxyState::default() });
        let s = state.clone();
        std::thread::Builder::new().name("test-proxy".into()).spawn(move || {
            for stream in listener.incoming() {
                if s.stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(client) = stream else { continue };
                if s.cut.load(Ordering::SeqCst) {
                    let _ = client.shutdown(Shutdown::Both);
                    continue;
                }
                let upstream = s.upstream.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let Ok(server) = TcpStream::connect(&upstream) else {
                    let _ = client.shutdown(Shutdown::Both);
                    continue;
                };
                s.accepted.fetch_add(1, Ordering::SeqCst);
                let pairs = [(client.try_clone(), server.try_clone()), (server.try_clone(), client.try_clone())];
                {
                    let mut live = s.live.lock().unwrap_or_else(|e| e.into_inner());
                    live.extend(client.try_clone());
                    live.extend(server.try_clone());
                }
                for (from, to) in pairs {
                    let (Ok(mut from), Ok(mut to)) = (from, to) else { continue };
                    let _ = std::thread::Builder::new().name("test-proxy-pump".into()).spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.shutdown(Shutdown::Both);
                        let _ = from.shutdown(Shutdown::Both);
                    });
                }
            }
        })?;
        Ok(Proxy { addr, state })
    }

    /// Every live connection shut down; new ones refused until [`Proxy::restore`].
    pub fn cut(&self) {
        self.state.cut.store(true, Ordering::SeqCst);
        for stream in self.state.live.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    /// New connections go to `upstream` from now on (a server of the test's standing in for
    /// central: another certificate).
    pub fn set_upstream(&self, upstream: &str) {
        *self.state.upstream.lock().unwrap_or_else(|e| e.into_inner()) = upstream.to_string();
    }

    pub fn restore(&self) {
        self.state.cut.store(false, Ordering::SeqCst);
    }

    /// Connections passed through so far.
    pub fn accepted(&self) -> usize {
        self.state.accepted.load(Ordering::SeqCst)
    }

    /// Cut and restore on the child's word: a thread that looks into `dir` every 50 ms (test code
    /// only) for `cut` and `restore`, acts, and answers with `cut-done` / `restored`. It ends when
    /// the returned guard is dropped.
    pub fn listen_for_cuts(self: &Arc<Self>, dir: &Path) -> Result<CutListener> {
        let stop = Arc::new(AtomicBool::new(false));
        let (proxy, dir, flag) = (self.clone(), dir.to_path_buf(), stop.clone());
        std::thread::Builder::new().name("test-proxy-control".into()).spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                if take(&dir, "cut") {
                    proxy.cut();
                    let _ = std::fs::write(dir.join("cut-done"), b"");
                }
                if take(&dir, "restore") {
                    proxy.restore();
                    let _ = std::fs::write(dir.join("restored"), b"");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        })?;
        Ok(CutListener { stop })
    }
}

/// `dir/name` existed: removed now.
fn take(dir: &Path, name: &str) -> bool {
    std::fs::remove_file(dir.join(name)).is_ok()
}

/// Ends [`Proxy::listen_for_cuts`]' thread when dropped.
pub struct CutListener {
    stop: Arc<AtomicBool>,
}

impl Drop for CutListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// The child's side of [`Proxy::listen_for_cuts`]: ask for `what` (`cut` / `restore`) and the file
/// the parent answers with.
pub fn request(dir: &Path, what: &str) -> Result<PathBuf> {
    let answer = dir.join(match what {
        "cut" => "cut-done",
        _ => "restored",
    });
    let _ = std::fs::remove_file(&answer);
    std::fs::write(dir.join(what), b"")?;
    Ok(answer)
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.cut();
        self.state.stop.store(true, Ordering::SeqCst);
        // Wake the accept.
        let _ = TcpStream::connect(&self.addr);
    }
}
