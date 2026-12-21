//! Soundboard HTTP upload (`POST /soundboard`) and download (`GET /soundboard/<id>`)
//! over the community server's pinned HTTPS/1.1 attachment endpoint.

use std::time::Duration;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CONTENT_TYPE};
use http::Method;
use serde::Deserialize;

use crate::http::{ReqBody, Target};
use crate::{Attachments, Error};

/// Response returned by `POST /soundboard`.
#[derive(Clone, Debug, Deserialize)]
pub struct UploadedSoundboard {
    pub id: i64,
    pub name: String,
    pub emoji: String,
    pub uploader_uid: i64,
    pub uploader_name: String,
    pub created_at: i64,
    pub duration_ms: i32,
    pub size_bytes: i64,
    pub volume_percent: i32,
    pub sha256: String,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: Option<String>,
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

impl Attachments {
    /// Upload an encoded Ogg/Opus soundboard clip to `POST /soundboard`.
    pub async fn upload_soundboard(
        &self,
        server_id: &str,
        name: &str,
        emoji: &str,
        volume_percent: i32,
        ogg_bytes: Vec<u8>,
    ) -> Result<UploadedSoundboard, Error> {
        let target = self
            .target(server_id)
            .ok_or_else(|| Error::Network("Community attachment endpoint unavailable".into()))?;
        let ep = target.endpoint();
        let headers = vec![
            (CONTENT_TYPE, HeaderValue::from_static("audio/ogg")),
            (
                HeaderName::from_static("x-sound-name"),
                HeaderValue::from_str(&percent_encode(name)).map_err(|_| Error::Invalid("bad sound name"))?,
            ),
            (
                HeaderName::from_static("x-sound-emoji"),
                HeaderValue::from_str(&percent_encode(emoji)).map_err(|_| Error::Invalid("bad emoji"))?,
            ),
            (
                HeaderName::from_static("x-sound-volume"),
                HeaderValue::from_str(&volume_percent.clamp(10, 200).to_string())
                    .map_err(|_| Error::Invalid("bad volume"))?,
            ),
        ];
        let body_bytes = Bytes::from(ogg_bytes);
        let resp = self
            .http
            .send(
                Target { endpoint: &ep, jwt: &target.jwt },
                Method::POST,
                "/soundboard",
                &headers,
                move || ReqBody::Full(Some(body_bytes.clone())),
                Duration::from_secs(30),
            )
            .await?;
        let status = resp.status;
        let raw = resp.collect(128 * 1024).await?;
        if (200..300).contains(&status) {
            serde_json::from_slice::<UploadedSoundboard>(&raw)
                .map_err(|_| Error::Invalid("malformed soundboard upload response"))
        } else {
            let msg = serde_json::from_slice::<ErrorBody>(&raw)
                .ok()
                .and_then(|b| b.error)
                .unwrap_or_else(|| format!("Upload failed (HTTP {status})"));
            Err(Error::Network(msg))
        }
    }

    /// Download an Ogg/Opus soundboard clip from `GET /soundboard/<sound_id>`.
    pub async fn fetch_soundboard(&self, server_id: &str, sound_id: i64) -> Result<Bytes, Error> {
        let target = self
            .target(server_id)
            .ok_or_else(|| Error::Network("Community attachment endpoint unavailable".into()))?;
        let ep = target.endpoint();
        let path = format!("/soundboard/{sound_id}");
        let resp = self
            .http
            .send(
                Target { endpoint: &ep, jwt: &target.jwt },
                Method::GET,
                &path,
                &[],
                || ReqBody::Empty,
                Duration::from_secs(20),
            )
            .await?;
        let status = resp.status;
        if !(200..300).contains(&status) {
            resp.drain().await;
            return Err(Error::Network(format!("Download failed (HTTP {status})")));
        }
        // Server max soundboard file size is 5 MiB; give a slight ceiling margin.
        resp.collect(6 * 1024 * 1024).await
    }
}
