//! Live Stream Rewind HTTPS/1.1 client over the pinned community attachment pool (port 8085):
//! - `GET /dvr/meta?channel_id=<ch>&streamer_uid=<uid>&min_epoch=<ep>`
//! - `GET /dvr/segment?channel_id=<ch>&streamer_uid=<uid>&seq=<seq>`
//!
//! Zero-knowledge: returns opaque `.dcdvr` bytes; MLS decryption stays in `decibell-core`.

use std::time::Duration;

use bytes::Bytes;
use http::Method;
use serde::Deserialize;

use crate::http::{ReqBody, Target};
use crate::Attachments;

/// Hard ceiling for a single 2 s DVR segment (16 MiB covers up to ~64 Mbps bursts).
const MAX_DVR_SEGMENT_BYTES: usize = 16 * 1024 * 1024;
/// Hard ceiling for `/dvr/meta` JSON (typically < 3 KiB for 35 segments).
const MAX_DVR_META_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DvrSegmentMeta {
    pub seq: u64,
    pub start_us: i64,
    pub end_us: i64,
    pub has_keyframe: bool,
    pub first_keyframe_us: i64,
    pub min_epoch: u32,
    pub max_epoch: u32,
    pub bytes: i64,
    pub sealed: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DvrMeta {
    pub dvr_max_secs: i32,
    pub server_now_us: i64,
    pub codec: i32,
    pub width: u32,
    pub height: u32,
    pub active_seq: u64,
    pub segments: Vec<DvrSegmentMeta>,
}

#[derive(Debug, Clone)]
pub struct DvrSegmentPayload {
    pub seq: u64,
    pub sealed: bool,
    pub start_us: i64,
    pub end_us: i64,
    pub bytes: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DvrFetchError {
    /// Segment aged out of the server's rolling ring (`HTTP 410`).
    Gone,
    /// Stream ended, DVR disabled, or caller no longer in the voice channel (`HTTP 403/404`).
    Unavailable,
    /// Per-user DVR rate limit / concurrency cap hit (`HTTP 429`).
    RateLimited,
    /// Transient transport, TLS, timeout, or parse failure.
    Network(String),
}

impl std::fmt::Display for DvrFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gone => write!(f, "DVR segment expired"),
            Self::Unavailable => write!(f, "Live rewind unavailable"),
            Self::RateLimited => write!(f, "Live rewind rate limited"),
            Self::Network(e) => write!(f, "{e}"),
        }
    }
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn header_i64(headers: &http::HeaderMap, name: &str) -> i64 {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
}

impl Attachments {
    /// Query the community server's rolling DVR segment index for a clippable stream.
    pub async fn fetch_dvr_meta(
        &self,
        server_id: &str,
        channel_id: &str,
        streamer_uid: i64,
        min_epoch: u32,
    ) -> Result<DvrMeta, DvrFetchError> {
        let target = self
            .target(server_id)
            .ok_or_else(|| DvrFetchError::Network("Community attachment endpoint unavailable".into()))?;
        let ep = target.endpoint();
        let ch = percent_encode_query(channel_id);
        let path = if min_epoch > 0 {
            format!("/dvr/meta?channel_id={ch}&streamer_uid={streamer_uid}&min_epoch={min_epoch}")
        } else {
            format!("/dvr/meta?channel_id={ch}&streamer_uid={streamer_uid}")
        };
        let resp = self
            .http
            .send(
                Target { endpoint: &ep, jwt: &target.jwt },
                Method::GET,
                &path,
                &[],
                || ReqBody::Empty,
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| DvrFetchError::Network(e.to_string()))?;

        match resp.status {
            200 => {
                let raw = resp
                    .collect(MAX_DVR_META_BYTES)
                    .await
                    .map_err(|e| DvrFetchError::Network(e.to_string()))?;
                serde_json::from_slice::<DvrMeta>(&raw)
                    .map_err(|e| DvrFetchError::Network(format!("Invalid DVR meta JSON: {e}")))
            }
            403 | 404 => {
                resp.drain().await;
                Err(DvrFetchError::Unavailable)
            }
            429 => {
                resp.drain().await;
                Err(DvrFetchError::RateLimited)
            }
            code => {
                resp.drain().await;
                Err(DvrFetchError::Network(format!("DVR meta HTTP {code}")))
            }
        }
    }

    /// Fetch one standalone `.dcdvr` segment (`seq`) over the keep-alive pool.
    pub async fn fetch_dvr_segment(
        &self,
        server_id: &str,
        channel_id: &str,
        streamer_uid: i64,
        seq: u64,
    ) -> Result<DvrSegmentPayload, DvrFetchError> {
        let target = self
            .target(server_id)
            .ok_or_else(|| DvrFetchError::Network("Community attachment endpoint unavailable".into()))?;
        let ep = target.endpoint();
        let ch = percent_encode_query(channel_id);
        let path = format!("/dvr/segment?channel_id={ch}&streamer_uid={streamer_uid}&seq={seq}");
        let resp = self
            .http
            .send(
                Target { endpoint: &ep, jwt: &target.jwt },
                Method::GET,
                &path,
                &[],
                || ReqBody::Empty,
                Duration::from_secs(15),
            )
            .await
            .map_err(|e| DvrFetchError::Network(e.to_string()))?;

        match resp.status {
            200 => {
                let sealed = resp
                    .headers
                    .get("x-dvr-segment-sealed")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s == "1")
                    .unwrap_or(true);
                let start_us = header_i64(&resp.headers, "x-dvr-start-us");
                let end_us = header_i64(&resp.headers, "x-dvr-end-us");
                let bytes = resp
                    .collect(MAX_DVR_SEGMENT_BYTES)
                    .await
                    .map_err(|e| DvrFetchError::Network(e.to_string()))?;
                Ok(DvrSegmentPayload { seq, sealed, start_us, end_us, bytes })
            }
            410 => {
                resp.drain().await;
                Err(DvrFetchError::Gone)
            }
            403 | 404 => {
                resp.drain().await;
                Err(DvrFetchError::Unavailable)
            }
            429 => {
                resp.drain().await;
                Err(DvrFetchError::RateLimited)
            }
            code => {
                resp.drain().await;
                Err(DvrFetchError::Network(format!("DVR segment HTTP {code}")))
            }
        }
    }
}
