//! The api from a client's side: calls made from a thread outside any tokio
//! runtime (a native client's UI thread) on a non-tokio executor, and the
//! error texts and kinds a few refused calls answer with (the Electron
//! renderer shows and matches these texts; they must not change).

use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, Wake};
use std::time::{Duration, Instant};

use super::{channels, community, devices, presence, servers, streaming, CoreError, ErrorKind};

/// A minimal executor that is not tokio's: polls on the calling thread and
/// parks between wakes. Fails the test instead of hanging.
fn block_on<F: Future>(fut: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Arc::new(Unpark(std::thread::current())).into();
    let mut cx = Context::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
        let now = Instant::now();
        assert!(now < deadline, "an api call hung on a non-tokio executor");
        std::thread::park_timeout(deadline - now);
    }
}

/// The runtime handed to `rt::init`, as `lifecycle::init` would: one for the
/// whole test binary (tests under `#[tokio::test]` keep their own, `rt` uses
/// the current runtime first).
fn core_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("a runtime");
        crate::rt::init(rt.handle().clone());
        rt
    })
}

/// A loopback port nothing listens on.
fn closed_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    l.local_addr().expect("addr").port()
}

/// Called from a plain thread (no runtime context) and awaited on a
/// non-tokio executor, the api neither panics (tokio timers / sockets need a
/// runtime context: `rt::run` gives the body one) nor hangs.
#[test]
fn api_calls_work_from_a_thread_outside_any_runtime() {
    core_runtime();
    crate::state::init();
    let port = closed_port();
    std::thread::spawn(move || {
        assert!(tokio::runtime::Handle::try_current().is_err(), "the test thread must be outside a runtime");

        // What every async api body relies on: a timer and a socket, run
        // through `rt::run` from here.
        let refused = block_on(crate::rt::run(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .map(|_| ())
                .map_err(|e| CoreError::other(e.to_string()))
        }));
        assert!(refused.is_err(), "nothing listens on {port}");
        // spawn / spawn_blocking from outside a runtime, awaited here.
        assert_eq!(block_on(crate::rt::spawn(async { 7 })).unwrap(), 7);
        assert_eq!(block_on(crate::rt::spawn_blocking(|| 8)).unwrap(), 8);

        // Sync api: no runtime needed at all.
        let parsed = servers::parse_invite_link(servers::ParseInviteLinkArgs {
            url: "decibell://invite/127.0.0.1:8082/abc".into(),
        })
        .expect("a link");
        assert_eq!((parsed.host.as_str(), parsed.port, parsed.code.as_str()), ("127.0.0.1", 8082, "ABC"));

        // Async api answering from state alone.
        let caps = block_on(streaming::get_caps()).expect("caps");
        assert!(caps.encode.is_empty() && caps.decode.is_empty());
        let e = block_on(channels::request_channel_history(channels::RequestChannelHistoryArgs {
            server_id: "9".into(),
            channel_id: "general".into(),
            before_id: 0,
            limit: 50,
            around_id: None,
            after_id: None,
        }))
        .unwrap_err();
        assert_eq!((e.message(), e.kind()), ("Not connected to community 9", ErrorKind::NotConnected));
        let e = block_on(devices::list_devices()).err().expect("refused");
        assert_eq!((e.message(), e.kind()), ("Not signed in", ErrorKind::NotSignedIn));
        let e = block_on(super::annotations::send_stream_annotation(
            42,
            0,
            vec![1],
            None,
        ))
        .unwrap_err();
        assert_eq!(e.message(), "Not signed in");

        // Async api that opens a socket: connecting a community dials it
        // (TcpStream::connect) before anything else; nothing listens.
        crate::state::shared().blocking_lock().token = Some("t".into());
        let e = block_on(servers::connect_to_community(servers::ConnectToCommunityArgs {
            server_id: "9".into(),
            host: "127.0.0.1".into(),
            port: port as i32,
        }))
        .unwrap_err();
        crate::state::shared().blocking_lock().token = None;
        assert!(
            e.message().starts_with(&format!("TCP connect to 127.0.0.1:{port} failed")),
            "{}",
            e.message()
        );
    })
    .join()
    .expect("no panic outside a runtime");
}

/// Inside a runtime (the addon: every command runs on napi's), the body runs
/// inline on it, as the commands always did.
#[tokio::test]
async fn inside_a_runtime_the_body_runs_inline() {
    let here = std::thread::current().id();
    let ran_on = crate::rt::run(async move { Ok(std::thread::current().id()) }).await.unwrap();
    assert_eq!(ran_on, here);
}

#[tokio::test]
async fn argument_errors_keep_their_text() {
    crate::state::init();
    let e = presence::set_status(presence::SetStatusArgs { status: "bogus".into() }).await.unwrap_err();
    assert_eq!((e.message(), e.kind()), ("Unknown status: bogus", ErrorKind::InvalidArgument));

    let e = community::voice_mod(community::VoiceModArgs {
        server_id: "1".into(),
        username: None,
        uid: 2,
        action: "launch".into(),
        channel_id: None,
        frequency: None,
    })
    .await
    .unwrap_err();
    assert_eq!((e.message(), e.kind()), ("Unknown voice_mod action 'launch'", ErrorKind::InvalidArgument));

    let e = servers::redeem_invite(servers::RedeemInviteArgs {
        server_id: "1".into(),
        host: "h".into(),
        port: 8082,
        invite_code: "  ".into(),
    })
    .await
    .unwrap_err();
    assert_eq!((e.message(), e.kind()), ("Invite code is empty", ErrorKind::InvalidArgument));
    let e = servers::connect_to_community(servers::ConnectToCommunityArgs {
        server_id: "1".into(),
        host: "h".into(),
        port: 70000,
    })
    .await
    .unwrap_err();
    assert_eq!((e.message(), e.kind()), ("Invalid port", ErrorKind::InvalidArgument));
    let e = servers::request_drop_membership(servers::DropMembershipArgs { server_id: "1.5".into() })
        .await
        .unwrap_err();
    assert_eq!((e.message(), e.kind()), ("Invalid server_id: 1.5", ErrorKind::InvalidArgument));

    let e = super::call::send_call_signal(super::call::SendCallSignalArgs {
        call_id: "c".into(),
        to: "bob".into(),
        to_uid: 2,
        kind: "WAVE".into(),
        pub_key: None,
        candidates: None,
        stream: None,
    })
    .await
    .unwrap_err();
    assert_eq!((e.message(), e.kind()), ("Unknown call signal kind WAVE", ErrorKind::InvalidArgument));

    let e = super::hotkeys::hotkeys_inject(super::hotkeys::HotkeysInjectArgs {
        action: "explode".into(),
        pressed: true,
        source: "cli".into(),
    })
    .unwrap_err();
    assert_eq!((e.message(), e.kind()), ("Unknown hotkey action: explode", ErrorKind::InvalidArgument));
}

#[tokio::test]
async fn calls_without_a_connection_say_so() {
    crate::state::init();
    let e = servers::request_server_list().await.unwrap_err();
    assert_eq!((e.message(), e.kind()), ("Not connected to central server", ErrorKind::NotConnected));
    let e = servers::disconnect_from_community(servers::DisconnectFromCommunityArgs { server_id: "4".into() })
        .await
        .unwrap_err();
    assert_eq!((e.message(), e.kind()), ("Not connected to community 4", ErrorKind::NotConnected));
    let e = servers::update_server_picture("4".to_string(), vec![1u8, 2, 3]).await.unwrap_err();
    assert_eq!((e.message(), e.kind()), ("Not connected to community server 4", ErrorKind::NotConnected));
    let e = super::voice::set_voice_threshold(super::voice::SetVoiceThresholdArgs { threshold_db: -40.0 })
        .await
        .unwrap_err();
    assert_eq!((e.message(), e.kind()), ("Not in a voice channel", ErrorKind::Other));
    let e = super::call::call_watch_stream(super::call::CallWatchStreamArgs { watch: true }).await.unwrap_err();
    assert_eq!((e.message(), e.kind()), ("Not in a call", ErrorKind::Other));
}

/// Audit 2, A-20 / A-13: the core's own connect to a community (the sign-in's
/// auto-rejoin, the silent resume's included) leaves alone a client it finds
/// for that community, by id or by address, whatever its state (a live
/// session keeps its voice and streams); one with no client gets a connect
/// loop at once, which reports each failure with its next try, keeps the
/// community's place, and tries again at once when asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_auto_rejoin_keeps_what_it_finds_and_retries_what_it_cannot_reach() {
    use crate::events::{testing, CoreEvent};
    use crate::net::community::CommunityClient;
    use servers::Rejoin;

    crate::state::init();
    testing::install_recording_sink();
    let state = crate::state::shared();
    let (kept_port, down_port) = (closed_port(), closed_port());
    let (kept, down) = (format!("a20-kept-{kept_port}"), format!("a13-down-{down_port}"));
    let failures = |id: &str| -> Vec<Option<f64>> {
        testing::take_events(|e| matches!(e, CoreEvent::ConnectFailed(p) if p.server_id.as_deref() == Some(id)))
            .into_iter()
            .filter_map(|e| match e {
                CoreEvent::ConnectFailed(p) => Some(p.retry_in_ms),
                _ => None,
            })
            .collect()
    };

    {
        let mut s = state.lock().await;
        s.communities.insert(kept.clone(), CommunityClient::pending(kept.clone(), "127.0.0.1".into(), kept_port, "t".into()));
        let before = s.communities.len();
        // By id and by address (an invite join's "host:port" id): kept, not reconnected.
        let by_id = servers::rejoin_locked(&mut s, &state, kept.clone(), "127.0.0.1".into(), kept_port, "t2".into());
        let by_address = servers::rejoin_locked(&mut s, &state, "7".into(), "127.0.0.1".into(), kept_port, "t2".into());
        assert_eq!((by_id, by_address), (Rejoin::Kept("waiting for a retry"), Rejoin::Kept("waiting for a retry")));
        assert_eq!(s.communities.len(), before);
        let client = s.communities.get(&kept).expect("still there");
        assert!(!client.is_connecting() && !client.is_live(), "no loop was started for it");
        // Nothing there: connecting from now on.
        assert_eq!(servers::rejoin_locked(&mut s, &state, down.clone(), "127.0.0.1".into(), down_port, "t".into()), Rejoin::Connecting);
        assert!(s.communities.contains_key(&down));
    }
    // The first try goes at once and fails (nothing listens): reported with the next try's delay.
    let started = Instant::now();
    let mut seen = Vec::new();
    while seen.is_empty() {
        assert!(started.elapsed() < Duration::from_secs(5), "no connect_failed for the unreachable community");
        tokio::time::sleep(Duration::from_millis(20)).await;
        seen = failures(&down);
    }
    let first = seen[0].expect("a next try");
    assert!((500.0..1500.0).contains(&first), "the first back-off step, not {first} ms");
    {
        let s = state.lock().await;
        let client = s.communities.get(&down).expect("the community keeps its place");
        assert!(client.is_connecting() && !client.is_live());
    }
    // The second failure waits the first step; the third would wait 1–3 s: asked now, it goes now.
    let started = Instant::now();
    let mut seen = Vec::new();
    while seen.is_empty() {
        assert!(started.elapsed() < Duration::from_secs(5), "no second try");
        tokio::time::sleep(Duration::from_millis(20)).await;
        seen = failures(&down);
    }
    let second = seen[0].expect("a next try");
    assert!(second >= 1000.0, "the second back-off step is 1–3 s, not {second} ms");
    state.lock().await.communities.get(&down).expect("there").retry_now();
    let asked = Instant::now();
    let mut seen = Vec::new();
    while seen.is_empty() {
        assert!(asked.elapsed() < Duration::from_millis(800), "retry_now didn't cut the {second} ms back-off short");
        tokio::time::sleep(Duration::from_millis(10)).await;
        seen = failures(&down);
    }

    let mut s = state.lock().await;
    for id in [&kept, &down] {
        if let Some(mut c) = s.communities.remove(id) {
            c.disconnect();
        }
    }
}
