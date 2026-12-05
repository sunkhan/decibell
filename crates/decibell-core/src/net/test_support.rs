//! Unit tests only: a community server stand-in on loopback TLS (a fresh self-signed certificate,
//! which the client's trust-on-first-use pin takes), speaking the wire's framing. It answers each
//! COMMUNITY_AUTH_REQ as the test says (accept, or refuse with a code and close, as the real server
//! does) and records what each connection sent, for the connection tests of `net` and `api`.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use prost::Message;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_util::codec::Framed;

use super::connection::build_packet;
use super::framing::LengthPrefixCodec;
use super::proto::{packet, CommunityAuthResponse, ModActionResponse, Packet};

/// What the stand-in saw, in order.
#[derive(Default, Debug)]
pub(crate) struct Seen {
    /// TCP connections accepted (before TLS).
    pub tcp: usize,
    /// Connections accepted (TLS done).
    pub connections: usize,
    /// Connections that ended.
    pub closed: usize,
    /// The token of each COMMUNITY_AUTH_REQ.
    pub auths: Vec<String>,
    /// The token of each SESSION_TOKEN_UPDATE.
    pub token_updates: Vec<String>,
    /// Number of LEAVE_SERVER_REQ packets received.
    pub leaves: usize,
}

pub(crate) struct FakeCommunity {
    pub port: u16,
    seen: Arc<Mutex<Seen>>,
}

/// How the stand-in answers a sign-in with this token: `None` accepts, `Some(code)` refuses with
/// that `error_code` and closes the connection.
pub(crate) type Answer = Arc<dyn Fn(&str) -> Option<&'static str> + Send + Sync>;

impl FakeCommunity {
    /// A public community (it adds whoever signs in, as the directory's communities do).
    pub(crate) async fn start(answer: Answer) -> FakeCommunity {
        FakeCommunity::start_listed(answer, true).await
    }

    /// `public`: what its sign-in answer says of itself (`public_listing`). A private one
    /// accepts members only, so a session there never added the account.
    pub(crate) async fn start_listed(answer: Answer, public: bool) -> FakeCommunity {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let der = cert.cert.der().clone();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()));
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der], key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                log.lock().unwrap().tcp += 1;
                let (acceptor, log, answer) = (acceptor.clone(), log.clone(), answer.clone());
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else { return };
                    log.lock().unwrap().connections += 1;
                    let mut framed = Framed::new(tls, LengthPrefixCodec::new());
                    while let Some(Ok(frame)) = framed.next().await {
                        let Ok(packet) = Packet::decode(&frame[..]) else { continue };
                        match packet.payload {
                            Some(packet::Payload::CommunityAuthReq(req)) => {
                                log.lock().unwrap().auths.push(req.jwt_token.clone());
                                let refused = answer(&req.jwt_token);
                                let res = CommunityAuthResponse {
                                    success: refused.is_none(),
                                    message: if refused.is_some() { "Refused.".into() } else { String::new() },
                                    error_code: refused.unwrap_or_default().into(),
                                    public_listing: public,
                                    ..Default::default()
                                };
                                let data = build_packet(packet::Type::CommunityAuthRes, packet::Payload::CommunityAuthRes(res), None);
                                if framed.send(data).await.is_err() || refused.is_some() {
                                    break;
                                }
                            }
                            Some(packet::Payload::SessionTokenUpdate(update)) => {
                                log.lock().unwrap().token_updates.push(update.jwt_token);
                            }
                            Some(packet::Payload::LeaveServerReq(_)) => {
                                log.lock().unwrap().leaves += 1;
                                let res = ModActionResponse {
                                    success: true,
                                    action: "leave".into(),
                                    ..Default::default()
                                };
                                let data = build_packet(
                                    packet::Type::ModActionRes,
                                    packet::Payload::ModActionRes(res),
                                    None,
                                );
                                let _ = framed.send(data).await;
                                break;
                            }
                            _ => {}
                        }
                    }
                    log.lock().unwrap().closed += 1;
                });
            }
        });
        FakeCommunity { port, seen }
    }

    /// Accepts every sign-in.
    pub(crate) async fn accepting() -> FakeCommunity {
        FakeCommunity::start(Arc::new(|_| None)).await
    }

    pub(crate) fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap()
    }

    /// Waits up to `limit` for `ready`; whether it came.
    pub(crate) async fn wait(&self, limit: Duration, ready: impl Fn(&Seen) -> bool) -> bool {
        let started = Instant::now();
        loop {
            if ready(&self.seen()) {
                return true;
            }
            if started.elapsed() > limit {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// A token as central mints one (header.payload.signature), its `exp` `from_now` seconds away
/// (negative: expired); only the payload is read by the client.
pub(crate) fn token(from_now: i64, tag: &str) -> String {
    use base64::Engine as _;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let b64 = |v: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
    let payload = format!(r#"{{"uid":7,"username":"u","exp":{},"tag":"{tag}"}}"#, now + from_now);
    format!("{}.{}.{}", b64(r#"{"alg":"EdDSA","typ":"JWT"}"#), b64(&payload), b64("sig"))
}

/// A private AppState for a test (never the process's shared one: other tests use that).
pub(crate) fn state_with_token(jwt: &str) -> Arc<tokio::sync::Mutex<crate::state::AppState>> {
    let s = crate::state::AppState { token: Some(jwt.to_string()), ..Default::default() };
    Arc::new(tokio::sync::Mutex::new(s))
}

/// Waits up to `limit` for a condition on async state; whether it came.
pub(crate) async fn eventually<F, Fut>(limit: Duration, mut ready: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let started = Instant::now();
    loop {
        if ready().await {
            return true;
        }
        if started.elapsed() > limit {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
