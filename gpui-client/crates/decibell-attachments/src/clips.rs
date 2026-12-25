//! Community server-side clips HTTP transport over the pinned HTTPS/1.1 attachment endpoint:
//! - `GET /clips/<id>/thumbnail` — fetch JPEG thumbnail (owner-only for private clips)
//! - `GET /clips/<id>` — stream `.dcdvr` (private) or `.mp4` (published) to a local file
//! - `POST /clips/publish/init` + `PATCH /clips/publish/<id>` + optional `POST /clips/publish/<id>/thumbnail`
//!   + `POST /clips/publish/<id>/complete` — resumable chunked publish to Server Clips gallery.

use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CONTENT_TYPE};
use http::Method;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::http::{ReqBody, Target};
use crate::{Attachments, Error};

const PUBLISH_CHUNK_BYTES: usize = 1024 * 1024; // 1 MiB PATCH chunks

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishClipMeta {
    pub title: String,
    pub channel_id: String,
    pub stream_id: String,
    pub streamer_uid: i64,
    pub duration_ms: i32,
    pub width: u32,
    pub height: u32,
    pub codec: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_app: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedClipResponse {
    pub id: i64,
    pub title: String,
    pub size_bytes: i64,
    pub is_published: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PublishInitResponse {
    id: i64,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: Option<String>,
}

fn err_from_body(status: u16, raw: &[u8]) -> Error {
    let msg = serde_json::from_slice::<ErrorBody>(raw)
        .ok()
        .and_then(|b| b.error)
        .unwrap_or_else(|| format!("Request failed (HTTP {status})"));
    Error::Network(msg)
}

impl Attachments {
    /// Fetch a clip's JPEG thumbnail from `GET /clips/<clip_id>/thumbnail`.
    pub async fn fetch_clip_thumbnail(&self, server_id: &str, clip_id: i64) -> Result<Bytes, Error> {
        let target = self
            .target(server_id)
            .ok_or_else(|| Error::Network("Community attachment endpoint unavailable".into()))?;
        let ep = target.endpoint();
        let path = format!("/clips/{clip_id}/thumbnail");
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
            return Err(Error::Network(format!("Thumbnail fetch failed (HTTP {status})")));
        }
        resp.collect(1024 * 1024).await
    }

    /// Stream `GET /clips/<clip_id>` directly to `dest_path` (atomic `.tmp` + rename).
    pub async fn download_clip_to_file(
        &self,
        server_id: &str,
        clip_id: i64,
        dest_path: &Path,
    ) -> Result<u64, Error> {
        let target = self
            .target(server_id)
            .ok_or_else(|| Error::Network("Community attachment endpoint unavailable".into()))?;
        let ep = target.endpoint();
        let path = format!("/clips/{clip_id}");
        let mut resp = self
            .http
            .send(
                Target { endpoint: &ep, jwt: &target.jwt },
                Method::GET,
                &path,
                &[],
                || ReqBody::Empty,
                Duration::from_secs(60),
            )
            .await?;
        let status = resp.status;
        if !(200..300).contains(&status) {
            let raw = resp.collect(32 * 1024).await.unwrap_or_default();
            return Err(err_from_body(status, &raw));
        }
        if let Some(parent) = dest_path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let tmp = dest_path.with_extension("dl.tmp");
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| Error::Network(format!("Could not create download file: {e}")))?;
        let mut total = 0u64;
        while let Some(chunk) = resp.frame().await? {
            file.write_all(&chunk)
                .await
                .map_err(|e| Error::Network(format!("Write failed: {e}")))?;
            total += chunk.len() as u64;
        }
        file.flush()
            .await
            .map_err(|e| Error::Network(format!("Flush failed: {e}")))?;
        drop(file);
        tokio::fs::rename(&tmp, dest_path)
            .await
            .map_err(|e| Error::Network(format!("Finalize download failed: {e}")))?;
        Ok(total)
    }

    /// Publish a finalized MP4 clip to the community's Server Clips gallery using
    /// resumable chunked upload (`POST /clips/publish/init` -> `PATCH` -> optional
    /// `POST /thumbnail` -> `POST /complete`).
    pub async fn publish_clip(
        &self,
        server_id: &str,
        meta: PublishClipMeta,
        mp4_path: &Path,
        thumbnail_jpeg: Option<Vec<u8>>,
    ) -> Result<PublishedClipResponse, Error> {
        let target = self
            .target(server_id)
            .ok_or_else(|| Error::Network("Community attachment endpoint unavailable".into()))?;
        let ep = target.endpoint();
        let file_meta = tokio::fs::metadata(mp4_path)
            .await
            .map_err(|e| Error::Network(format!("Could not read clip file: {e}")))?;
        let total_size = file_meta.len();
        if total_size == 0 {
            return Err(Error::Invalid("Clip file is empty"));
        }

        // 1. POST /clips/publish/init
        let init_json = serde_json::json!({
            "title": meta.title,
            "channelId": meta.channel_id,
            "streamId": meta.stream_id,
            "streamerUid": meta.streamer_uid,
            "size": total_size,
            "durationMs": meta.duration_ms,
            "width": meta.width,
            "height": meta.height,
            "codec": meta.codec,
            "sourceApp": meta.source_app,
        });
        let init_bytes = Bytes::from(init_json.to_string());
        let init_headers = vec![(CONTENT_TYPE, HeaderValue::from_static("application/json"))];
        let resp = self
            .http
            .send(
                Target { endpoint: &ep, jwt: &target.jwt },
                Method::POST,
                "/clips/publish/init",
                &init_headers,
                move || ReqBody::Full(Some(init_bytes.clone())),
                Duration::from_secs(30),
            )
            .await?;
        let status = resp.status;
        let raw = resp.collect(64 * 1024).await?;
        if !(200..300).contains(&status) {
            return Err(err_from_body(status, &raw));
        }
        let init_res: PublishInitResponse = serde_json::from_slice(&raw)
            .map_err(|_| Error::Invalid("malformed publish init response"))?;
        let clip_id = init_res.id;

        // 2. PATCH /clips/publish/<id> in 1 MiB chunks
        let mut file = tokio::fs::File::open(mp4_path)
            .await
            .map_err(|e| Error::Network(format!("Failed to open clip file: {e}")))?;
        let mut offset = 0u64;
        let mut buf = vec![0u8; PUBLISH_CHUNK_BYTES];
        let patch_path = format!("/clips/publish/{clip_id}");
        while offset < total_size {
            let mut filled = 0usize;
            while filled < buf.len() && offset + (filled as u64) < total_size {
                let n = file
                    .read(&mut buf[filled..])
                    .await
                    .map_err(|e| Error::Network(format!("Read error: {e}")))?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            let chunk = Bytes::copy_from_slice(&buf[..filled]);
            let headers = vec![
                (CONTENT_TYPE, HeaderValue::from_static("application/offset+octet-stream")),
                (
                    HeaderName::from_static("upload-offset"),
                    HeaderValue::from_str(&offset.to_string()).map_err(|_| Error::Invalid("bad offset"))?,
                ),
            ];
            let resp = self
                .http
                .send(
                    Target { endpoint: &ep, jwt: &target.jwt },
                    Method::PATCH,
                    &patch_path,
                    &headers,
                    move || ReqBody::Full(Some(chunk.clone())),
                    Duration::from_secs(60),
                )
                .await?;
            let status = resp.status;
            if !(200..300).contains(&status) {
                let raw = resp.collect(32 * 1024).await.unwrap_or_default();
                return Err(err_from_body(status, &raw));
            }
            resp.drain().await;
            offset += filled as u64;
        }

        // 3. Optional POST /clips/publish/<id>/thumbnail
        if let Some(thumb) = thumbnail_jpeg {
            if !thumb.is_empty() && thumb.len() <= 512 * 1024 {
                let thumb_bytes = Bytes::from(thumb);
                let thumb_path = format!("/clips/publish/{clip_id}/thumbnail");
                let headers = vec![(CONTENT_TYPE, HeaderValue::from_static("image/jpeg"))];
                if let Ok(resp) = self
                    .http
                    .send(
                        Target { endpoint: &ep, jwt: &target.jwt },
                        Method::POST,
                        &thumb_path,
                        &headers,
                        move || ReqBody::Full(Some(thumb_bytes.clone())),
                        Duration::from_secs(20),
                    )
                    .await
                {
                    resp.drain().await;
                }
            }
        }

        // 4. POST /clips/publish/<id>/complete
        let complete_path = format!("/clips/publish/{clip_id}/complete");
        let resp = self
            .http
            .send(
                Target { endpoint: &ep, jwt: &target.jwt },
                Method::POST,
                &complete_path,
                &[],
                || ReqBody::Empty,
                Duration::from_secs(30),
            )
            .await?;
        let status = resp.status;
        let raw = resp.collect(64 * 1024).await?;
        if !(200..300).contains(&status) {
            return Err(err_from_body(status, &raw));
        }
        serde_json::from_slice::<PublishedClipResponse>(&raw)
            .map_err(|_| Error::Invalid("malformed publish complete response"))
    }
}
