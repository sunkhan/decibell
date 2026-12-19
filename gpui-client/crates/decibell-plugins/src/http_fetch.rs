//! Allow-listed HTTPS-only fetcher with SSRF guards, strict redirect
//! re-validation, and streaming gzip/deflate decompression capped on decoded
//! bytes.

use std::collections::BTreeSet;
use std::future::Future;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use flate2::write::{DeflateDecoder, GzDecoder};
use http_body_util::{BodyExt, Empty};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use url::{Host, Position, Url};

use crate::error::PluginError;

const MAX_REDIRECTS: usize = 3;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const FEED_SLICE: usize = 4 * 1024;

// Same RFC/IANA non-public blocks as `decibell-unfurl/src/public_net.rs`.
const V4_BLOCKED: &[(Ipv4Addr, u8)] = &[
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 88, 99, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];

const V6_BLOCKED: &[(Ipv6Addr, u8)] = &[
    (Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 0), 96),
    (Ipv6Addr::new(0, 0, 0, 0, 0xffff, 0, 0, 0), 96),
    (Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0), 96),
    (Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0), 48),
    (Ipv6Addr::new(0x100, 0, 0, 0, 0, 0, 0, 0), 64),
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16),
    (Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7),
    (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
    (Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0), 10),
    (Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8),
];

fn in_v4(ip: Ipv4Addr, net: Ipv4Addr, prefix: u8) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    };
    u32::from(ip) & mask == u32::from(net) & mask
}

fn in_v6(ip: Ipv6Addr, net: Ipv6Addr, prefix: u8) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(prefix))
    };
    u128::from(ip) & mask == u128::from(net) & mask
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !V4_BLOCKED.iter().any(|&(net, p)| in_v4(v4, net, p))
                && !V6_BLOCKED
                    .iter()
                    .any(|&(net, p)| in_v6(v4.to_ipv6_mapped(), net, p))
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                if V4_BLOCKED.iter().any(|&(net, p)| in_v4(mapped, net, p)) {
                    return false;
                }
            }
            !V6_BLOCKED.iter().any(|&(net, p)| in_v6(v6, net, p))
        }
    }
}

pub trait Resolve: Send + Sync {
    fn resolve(
        &self,
        host: String,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + '_>>;
}

struct SystemResolver;

impl Resolve for SystemResolver {
    fn resolve(
        &self,
        host: String,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + '_>> {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), port)).await?;
            Ok(addrs.collect())
        })
    }
}

#[derive(Debug, Clone)]
pub struct FetchResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// HTTPS-only, allow-listed, SSRF-guarded HTTP/1.1 fetcher.
pub struct HttpFetcher {
    allow_loopback: bool,
    resolver: Arc<dyn Resolve>,
    tls: OnceLock<Arc<rustls::ClientConfig>>,
    #[cfg(test)]
    extra_roots: Vec<rustls::pki_types::CertificateDer<'static>>,
}

impl Default for HttpFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpFetcher {
    pub fn new() -> Self {
        Self {
            allow_loopback: false,
            resolver: Arc::new(SystemResolver),
            tls: OnceLock::new(),
            #[cfg(test)]
            extra_roots: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_tests(
        resolver: Arc<dyn Resolve>,
        extra_roots: Vec<rustls::pki_types::CertificateDer<'static>>,
    ) -> Self {
        Self {
            allow_loopback: true,
            resolver,
            tls: OnceLock::new(),
            extra_roots,
        }
    }

    fn tls_config(&self) -> Result<Arc<rustls::ClientConfig>, PluginError> {
        if let Some(cfg) = self.tls.get() {
            return Ok(cfg.clone());
        }
        #[cfg_attr(not(test), allow(unused_mut))]
        let mut roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[cfg(test)]
        for cert in &self.extra_roots {
            roots
                .add(cert.clone())
                .map_err(|e| PluginError::HttpFetch(format!("bad test root cert: {e}")))?;
        }
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| PluginError::HttpFetch(format!("tls init failed: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let arc = Arc::new(cfg);
        let _ = self.tls.set(arc.clone());
        Ok(arc)
    }

    fn check_url_allowed(&self, raw: &str, allow_hosts: &BTreeSet<String>) -> Result<(Url, String, u16), PluginError> {
        let url = Url::parse(raw).map_err(|e| PluginError::HttpFetch(format!("invalid URL: {e}")))?;
        if url.scheme() != "https" {
            return Err(PluginError::HttpFetch("only https:// URLs are allowed".into()));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(PluginError::HttpFetch("URL userinfo is not allowed".into()));
        }
        let host = match url.host() {
            Some(Host::Domain(d)) => d.to_ascii_lowercase(),
            Some(Host::Ipv4(ip)) => {
                if !(self.allow_loopback && ip.is_loopback()) && !is_public_ip(IpAddr::V4(ip)) {
                    return Err(PluginError::HttpFetch("non-public IP literal denied".into()));
                }
                return Err(PluginError::HttpFetch("IP literals are not permitted in allow_hosts".into()));
            }
            Some(Host::Ipv6(ip)) => {
                if !(self.allow_loopback && ip.is_loopback()) && !is_public_ip(IpAddr::V6(ip)) {
                    return Err(PluginError::HttpFetch("non-public IP literal denied".into()));
                }
                return Err(PluginError::HttpFetch("IP literals are not permitted in allow_hosts".into()));
            }
            None => return Err(PluginError::HttpFetch("missing host".into())),
        };
        if !allow_hosts.contains(&host) {
            return Err(PluginError::CapabilityDenied(format!(
                "host '{host}' is not in capabilities.http_fetch.allow_hosts"
            )));
        }
        let port = url.port().unwrap_or(443);
        Ok((url, host, port))
    }

    pub async fn get_allowed(
        &self,
        raw_url: &str,
        allow_hosts: &[String],
        max_bytes: usize,
    ) -> Result<FetchResponse, PluginError> {
        let allow_set: BTreeSet<String> = allow_hosts
            .iter()
            .map(|h| h.to_ascii_lowercase())
            .collect();
        tokio::time::timeout(
            REQUEST_TIMEOUT,
            self.get_with_redirects(raw_url, &allow_set, max_bytes),
        )
        .await
        .map_err(|_| PluginError::HttpFetch("request timed out".into()))?
    }

    async fn get_with_redirects(
        &self,
        initial_url: &str,
        allow_hosts: &BTreeSet<String>,
        max_bytes: usize,
    ) -> Result<FetchResponse, PluginError> {
        let mut current = initial_url.to_string();
        for hop in 0..=MAX_REDIRECTS {
            let (url, host, port) = self.check_url_allowed(&current, allow_hosts)?;
            let addrs = self
                .resolver
                .resolve(host.clone(), port)
                .await
                .map_err(|e| PluginError::HttpFetch(format!("DNS resolve failed: {e}")))?;
            if addrs.is_empty() {
                return Err(PluginError::HttpFetch("DNS returned no addresses".into()));
            }
            for addr in &addrs {
                let ip = addr.ip();
                let allowed = is_public_ip(ip) || (self.allow_loopback && ip.is_loopback());
                if !allowed {
                    return Err(PluginError::HttpFetch(format!(
                        "resolved address {ip} is non-public"
                    )));
                }
            }

            let tls_cfg = self.tls_config()?;
            let tcp = TcpStream::connect(addrs[0])
                .await
                .map_err(|e| PluginError::HttpFetch(format!("connect failed: {e}")))?;
            let server_name = ServerName::try_from(host.clone())
                .map_err(|_| PluginError::HttpFetch("invalid TLS server name".into()))?;
            let tls_stream = tokio_rustls::TlsConnector::from(tls_cfg)
                .connect(server_name, tcp)
                .await
                .map_err(|e| PluginError::HttpFetch(format!("TLS handshake failed: {e}")))?;

            let io = TokioIo::new(tls_stream);
            let (mut sender, conn) = http1::handshake(io)
                .await
                .map_err(|e| PluginError::HttpFetch(format!("HTTP handshake failed: {e}")))?;
            tokio::spawn(async move {
                let _ = conn.await;
            });

            let path = &url[Position::BeforePath..Position::AfterQuery];
            let host_hdr = if port == 443 {
                host.clone()
            } else {
                format!("{host}:{port}")
            };
            let req = http::Request::builder()
                .method(http::Method::GET)
                .uri(if path.is_empty() { "/" } else { path })
                .header(http::header::HOST, host_hdr)
                .header(http::header::USER_AGENT, "Decibell-Plugin-Host/1")
                .header(http::header::ACCEPT_ENCODING, "gzip, deflate")
                .header(http::header::CONNECTION, "close")
                .body(Empty::<Bytes>::new())
                .map_err(|e| PluginError::HttpFetch(e.to_string()))?;

            let resp = sender
                .send_request(req)
                .await
                .map_err(|e| PluginError::HttpFetch(format!("request failed: {e}")))?;
            let status = resp.status();

            if matches!(
                status.as_u16(),
                301 | 302 | 303 | 307 | 308
            ) {
                if hop == MAX_REDIRECTS {
                    return Err(PluginError::HttpFetch("too many redirects".into()));
                }
                let loc = resp
                    .headers()
                    .get(http::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| PluginError::HttpFetch("redirect missing Location".into()))?;
                let next = url
                    .join(loc)
                    .map_err(|e| PluginError::HttpFetch(format!("invalid redirect URL: {e}")))?;
                current = next.to_string();
                continue;
            }

            let encoding = resp
                .headers()
                .get(http::header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();

            let body = read_decoded_capped(resp.into_body(), &encoding, max_bytes).await?;
            return Ok(FetchResponse {
                status: status.as_u16(),
                body,
            });
        }
        Err(PluginError::HttpFetch("too many redirects".into()))
    }
}

struct CappedWriter {
    buf: Vec<u8>,
    max: usize,
}

impl Write for CappedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "decoded response exceeds size cap",
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn read_decoded_capped(
    mut body: hyper::body::Incoming,
    encoding: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, PluginError> {
    enum Decoder {
        Plain(Vec<u8>),
        Gzip(GzDecoder<CappedWriter>),
        Deflate(DeflateDecoder<CappedWriter>),
    }

    let mut dec = match encoding {
        "" | "identity" => Decoder::Plain(Vec::new()),
        "gzip" | "x-gzip" => Decoder::Gzip(GzDecoder::new(CappedWriter {
            buf: Vec::new(),
            max: max_bytes,
        })),
        "deflate" => Decoder::Deflate(DeflateDecoder::new(CappedWriter {
            buf: Vec::new(),
            max: max_bytes,
        })),
        other => {
            return Err(PluginError::HttpFetch(format!(
                "unsupported content-encoding: '{other}'"
            )));
        }
    };

    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|e| PluginError::HttpFetch(e.to_string()))?;
        let Ok(chunk) = frame.into_data() else {
            continue;
        };
        match &mut dec {
            Decoder::Plain(buf) => {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(PluginError::HttpFetch("response exceeds size cap".into()));
                }
                buf.extend_from_slice(&chunk);
            }
            Decoder::Gzip(gz) => {
                for slice in chunk.chunks(FEED_SLICE) {
                    gz.write_all(slice)
                        .map_err(|e| PluginError::HttpFetch(format!("gzip decode error: {e}")))?;
                }
            }
            Decoder::Deflate(df) => {
                for slice in chunk.chunks(FEED_SLICE) {
                    df.write_all(slice)
                        .map_err(|e| PluginError::HttpFetch(format!("deflate decode error: {e}")))?;
                }
            }
        }
    }

    match dec {
        Decoder::Plain(buf) => Ok(buf),
        Decoder::Gzip(gz) => Ok(gz
            .finish()
            .map_err(|e| PluginError::HttpFetch(format!("gzip finish error: {e}")))?
            .buf),
        Decoder::Deflate(df) => Ok(df
            .finish()
            .map_err(|e| PluginError::HttpFetch(format!("deflate finish error: {e}")))?
            .buf),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use http::{Request, Response, StatusCode};
    use http_body_util::Full;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use tokio::net::TcpListener;

    struct FixedResolver(SocketAddr);
    impl Resolve for FixedResolver {
        fn resolve(
            &self,
            _host: String,
            _port: u16,
        ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + '_>> {
            let addr = self.0;
            Box::pin(async move { Ok(vec![addr]) })
        }
    }

    #[test]
    fn public_ip_blocks_private_loopback_metadata_and_mapped() {
        assert!(is_public_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(is_public_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        for bad in [
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
            IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V6(Ipv4Addr::new(127, 0, 0, 1).to_ipv6_mapped()),
            IpAddr::V6(Ipv4Addr::new(169, 254, 169, 254).to_ipv6_mapped()),
        ] {
            assert!(!is_public_ip(bad), "expected blocked: {bad}");
        }
    }

    #[tokio::test]
    async fn https_fetch_happy_path_redirect_block_and_gzip_cap() {
        let cert = rcgen::generate_simple_self_signed(vec!["allowed.example".into()]).unwrap();
        let cert_der = cert.cert.der().clone();
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            cert.signing_key.serialize_der().into(),
        );
        let server_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .unwrap(),
        );
        let acceptor = tokio_rustls::TlsAcceptor::from(server_cfg);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let io = TokioIo::new(tls);
                    let svc = service_fn(|req: Request<hyper::body::Incoming>| async move {
                        let resp = match req.uri().path() {
                            "/ok" => Response::builder()
                                .status(StatusCode::OK)
                                .body(Full::new(Bytes::from_static(b"{\"patch\":\"7.38\"}")))
                                .unwrap(),
                            "/redir-bad" => Response::builder()
                                .status(StatusCode::FOUND)
                                .header(http::header::LOCATION, "https://evil.example/secret")
                                .body(Full::new(Bytes::new()))
                                .unwrap(),
                            "/bomb" => {
                                let mut enc = GzEncoder::new(Vec::new(), Compression::best());
                                enc.write_all(&vec![b'A'; 64 * 1024]).unwrap();
                                let gz = enc.finish().unwrap();
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(http::header::CONTENT_ENCODING, "gzip")
                                    .body(Full::new(Bytes::from(gz)))
                                    .unwrap()
                            }
                            _ => Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(Full::new(Bytes::new()))
                                .unwrap(),
                        };
                        Ok::<_, hyper::Error>(resp)
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let fetcher = HttpFetcher::for_tests(
            Arc::new(FixedResolver(SocketAddr::from(([127, 0, 0, 1], port)))),
            vec![cert_der],
        );
        let allow = vec!["allowed.example".to_string()];

        // Reject http:// and off-allowlist host.
        assert!(fetcher.get_allowed(&format!("http://allowed.example:{port}/ok"), &allow, 1024).await.is_err());
        assert!(matches!(
            fetcher.get_allowed(&format!("https://other.example:{port}/ok"), &allow, 1024).await,
            Err(PluginError::CapabilityDenied(_))
        ));

        // Happy path HTTPS GET.
        let ok = fetcher
            .get_allowed(&format!("https://allowed.example:{port}/ok"), &allow, 1024)
            .await
            .unwrap();
        assert_eq!(ok.status, 200);
        assert_eq!(ok.body, b"{\"patch\":\"7.38\"}");

        // Redirect off allow-list blocked.
        assert!(matches!(
            fetcher.get_allowed(&format!("https://allowed.example:{port}/redir-bad"), &allow, 1024).await,
            Err(PluginError::CapabilityDenied(_))
        ));

        // Gzip decompression bomb capped on decoded bytes.
        assert!(fetcher
            .get_allowed(&format!("https://allowed.example:{port}/bomb"), &allow, 4096)
            .await
            .is_err());

        srv.abort();
    }
}
