//! External Rich Presence IPC listeners (Windows Named Pipes & Unix Domain Sockets).
//!
//! Supports two local-only protocols:
//! 1. **Decibell Native IPC** (`decibell-ipc-0`, enabled when `activity_ipc_enabled == true`):
//!    4-byte little-endian `u32` length + UTF-8 JSON (`HANDSHAKE`, `SET_ACTIVITY`, `CLEAR_ACTIVITY`).
//! 2. **Discord-compatible IPC** (`discord-ipc-0..9`, opt-in via `activity_discord_ipc_compat`):
//!    8-byte little-endian `(op: u32, len: u32)` header + UTF-8 JSON (`op=0` HANDSHAKE,
//!    `op=1` FRAME `SET_ACTIVITY`, `op=2` CLOSE, `op=3` PING -> `op=4` PONG).
//!    Always probes for the first available slot so it never clobbers a running Discord client.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedSender;

use crate::net::proto::{ActivityType, UserActivity};

const MAX_FRAME_BYTES: usize = 64 * 1024;
static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

/// Shared table of active IPC clients so multiple connected apps don't stomp each other
/// and disconnecting one client cleanly falls back to another (or `None`).
#[derive(Default)]
struct IpcClientTable {
    entries: HashMap<u64, (u64 /*seq*/, UserActivity)>,
    seq: u64,
}

impl IpcClientTable {
    fn set(&mut self, client_id: u64, activity: Option<UserActivity>) -> Option<UserActivity> {
        match activity {
            Some(act) => {
                self.seq += 1;
                self.entries.insert(client_id, (self.seq, act));
            }
            None => {
                self.entries.remove(&client_id);
            }
        }
        self.current()
    }

    fn remove(&mut self, client_id: u64) -> Option<UserActivity> {
        self.entries.remove(&client_id);
        self.current()
    }

    fn current(&self) -> Option<UserActivity> {
        self.entries
            .values()
            .max_by_key(|(seq, _)| *seq)
            .map(|(_, act)| act.clone())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpcProtocol {
    DecibellNative,
    DiscordCompat,
}

/// Spawn a local IPC listener for `protocol`, pushing the latest resolved IPC `Option<UserActivity>`
/// to `tx`. Aborting the returned handle stops accepting new clients and unlinks any Unix socket.
pub fn spawn_ipc_listener(
    protocol: IpcProtocol,
    tx: UnboundedSender<Option<UserActivity>>,
) -> tokio::task::JoinHandle<()> {
    let table = Arc::new(Mutex::new(IpcClientTable::default()));
    crate::rt::spawn(async move {
        #[cfg(target_os = "windows")]
        run_windows_listener(protocol, table, tx).await;
        #[cfg(unix)]
        run_unix_listener(protocol, table, tx).await;
        #[cfg(not(any(target_os = "windows", unix)))]
        {
            let _ = (protocol, table, tx);
        }
    })
}

fn publish_client_update(
    table: &Arc<Mutex<IpcClientTable>>,
    tx: &UnboundedSender<Option<UserActivity>>,
    client_id: u64,
    activity: Option<UserActivity>,
) {
    let next = table
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .set(client_id, activity);
    let _ = tx.send(next);
}

fn publish_client_disconnect(
    table: &Arc<Mutex<IpcClientTable>>,
    tx: &UnboundedSender<Option<UserActivity>>,
    client_id: u64,
) {
    let next = table
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(client_id);
    let _ = tx.send(next);
}

// ── Windows Named Pipe listener ───────────────────────────────────────────

#[cfg(target_os = "windows")]
async fn run_windows_listener(
    protocol: IpcProtocol,
    table: Arc<Mutex<IpcClientTable>>,
    tx: UnboundedSender<Option<UserActivity>>,
) {
    use tokio::net::windows::named_pipe::ServerOptions;

    let (prefix, range) = match protocol {
        IpcProtocol::DecibellNative => (r"\\.\pipe\decibell-ipc-", 0..4),
        IpcProtocol::DiscordCompat => (r"\\.\pipe\discord-ipc-", 0..10),
    };

    let mut bound: Option<(String, tokio::net::windows::named_pipe::NamedPipeServer)> = None;
    for slot in range {
        let name = format!("{prefix}{slot}");
        match ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
        {
            Ok(server) => {
                log::info!("[activity/ipc] listening on {name}");
                bound = Some((name, server));
                break;
            }
            Err(_) => continue,
        }
    }

    let Some((pipe_name, mut server)) = bound else {
        log::debug!("[activity/ipc] no free named pipe slot for {protocol:?}");
        return;
    };

    loop {
        if server.connect().await.is_err() {
            break;
        }
        let connected = server;
        match ServerOptions::new().create(&pipe_name) {
            Ok(next) => server = next,
            Err(e) => {
                log::warn!("[activity/ipc] failed to create next pipe instance on {pipe_name}: {e}");
                let table = table.clone();
                let tx = tx.clone();
                crate::rt::spawn(async move {
                    handle_connection(protocol, connected, table, tx).await;
                });
                break;
            }
        }
        let table = table.clone();
        let tx = tx.clone();
        crate::rt::spawn(async move {
            handle_connection(protocol, connected, table, tx).await;
        });
    }
}

// ── Unix Domain Socket listener (Linux & macOS) ───────────────────────────

#[cfg(unix)]
async fn run_unix_listener(
    protocol: IpcProtocol,
    table: Arc<Mutex<IpcClientTable>>,
    tx: UnboundedSender<Option<UserActivity>>,
) {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use tokio::net::{UnixListener, UnixStream};

    let runtime_dir = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|s| !s.trim().is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));

    let (prefix, range) = match protocol {
        IpcProtocol::DecibellNative => ("decibell-ipc-", 0..4),
        IpcProtocol::DiscordCompat => ("discord-ipc-", 0..10),
    };

    let mut bound: Option<(PathBuf, UnixListener)> = None;
    for slot in range {
        let path = runtime_dir.join(format!("{prefix}{slot}"));
        if path.exists() {
            // If another process is actively listening, skip to the next slot.
            if UnixStream::connect(&path).await.is_ok() {
                continue;
            }
            let _ = std::fs::remove_file(&path);
        }
        match UnixListener::bind(&path) {
            Ok(listener) => {
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                log::info!("[activity/ipc] listening on {}", path.display());
                bound = Some((path, listener));
                break;
            }
            Err(_) => continue,
        }
    }

    let Some((sock_path, listener)) = bound else {
        log::debug!("[activity/ipc] no free Unix socket slot for {protocol:?}");
        return;
    };

    struct UnlinkOnDrop(PathBuf);
    impl Drop for UnlinkOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = UnlinkOnDrop(sock_path);

    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let table = table.clone();
                let tx = tx.clone();
                crate::rt::spawn(async move {
                    handle_connection(protocol, stream, table, tx).await;
                });
            }
            Err(_) => break,
        }
    }
}

// ── Shared connection handlers ────────────────────────────────────────────

async fn handle_connection<S: AsyncRead + AsyncWrite + Unpin>(
    protocol: IpcProtocol,
    stream: S,
    table: Arc<Mutex<IpcClientTable>>,
    tx: UnboundedSender<Option<UserActivity>>,
) {
    let client_id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
    match protocol {
        IpcProtocol::DecibellNative => handle_native_stream(stream, client_id, &table, &tx).await,
        IpcProtocol::DiscordCompat => handle_discord_stream(stream, client_id, &table, &tx).await,
    }
    publish_client_disconnect(&table, &tx, client_id);
}

// ── Protocol 1: Decibell Native IPC ───────────────────────────────────────

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "SCREAMING_SNAKE_CASE")]
enum NativeCmd {
    Handshake {
        #[serde(default)]
        app_id: String,
        #[serde(default)]
        name: String,
    },
    SetActivity {
        activity: Option<NativeActivityInput>,
    },
    ClearActivity,
}

#[derive(Deserialize)]
struct NativeActivityInput {
    #[serde(default, rename = "type")]
    activity_type: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    details: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    started_at: i64,
    #[serde(default)]
    ends_at: i64,
    #[serde(default)]
    large_text: String,
    #[serde(default)]
    app_id: String,
}

#[derive(Serialize)]
struct NativeReply<'a> {
    event: &'a str,
    version: u32,
}

async fn handle_native_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    client_id: u64,
    table: &Arc<Mutex<IpcClientTable>>,
    tx: &UnboundedSender<Option<UserActivity>>,
) {
    let mut default_app_id = String::new();
    let mut default_name = String::new();

    loop {
        let mut len_buf = [0u8; 4];
        if stream.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let len = u32::from_le_bytes(len_buf) as usize;
        if len == 0 || len > MAX_FRAME_BYTES {
            break;
        }
        let mut payload = vec![0u8; len];
        if stream.read_exact(&mut payload).await.is_err() {
            break;
        }
        let Ok(cmd) = serde_json::from_slice::<NativeCmd>(&payload) else {
            continue;
        };
        match cmd {
            NativeCmd::Handshake { app_id, name } => {
                default_app_id = app_id;
                default_name = name;
                let reply = serde_json::to_vec(&NativeReply {
                    event: "READY",
                    version: 1,
                })
                .unwrap_or_default();
                let header = (reply.len() as u32).to_le_bytes();
                if stream.write_all(&header).await.is_err() || stream.write_all(&reply).await.is_err() {
                    break;
                }
            }
            NativeCmd::SetActivity { activity } => {
                let mapped = activity.and_then(|a| {
                    let name = if a.name.trim().is_empty() {
                        default_name.trim().to_string()
                    } else {
                        a.name.trim().to_string()
                    };
                    if name.is_empty() {
                        return None;
                    }
                    let app_id = if a.app_id.trim().is_empty() {
                        default_app_id.clone()
                    } else {
                        a.app_id
                    };
                    let started_at = normalize_timestamp_secs(a.started_at);
                    let ends_at = normalize_timestamp_secs(a.ends_at);
                    Some(UserActivity {
                        r#type: crate::presence::parse_activity_type(&a.activity_type) as i32,
                        name,
                        details: a.details,
                        state: a.state,
                        started_at,
                        ends_at: if ends_at > started_at && started_at > 0 { ends_at } else { 0 },
                        large_text: a.large_text,
                        app_id,
                        icon: Vec::new(),
                    })
                });
                publish_client_update(table, tx, client_id, mapped);
            }
            NativeCmd::ClearActivity => {
                publish_client_update(table, tx, client_id, None);
            }
        }
    }
}

// ── Protocol 2: Discord-compatible IPC ────────────────────────────────────

const DISCORD_OP_HANDSHAKE: u32 = 0;
const DISCORD_OP_FRAME: u32 = 1;
const DISCORD_OP_CLOSE: u32 = 2;
const DISCORD_OP_PING: u32 = 3;
const DISCORD_OP_PONG: u32 = 4;

async fn write_discord_frame<S: AsyncWrite + Unpin>(
    stream: &mut S,
    op: u32,
    json: &serde_json::Value,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(json).unwrap_or_default();
    let mut header = [0u8; 8];
    header[..4].copy_from_slice(&op.to_le_bytes());
    header[4..8].copy_from_slice(&(body.len() as u32).to_le_bytes());
    stream.write_all(&header).await?;
    stream.write_all(&body).await?;
    Ok(())
}

async fn handle_discord_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    client_id: u64,
    table: &Arc<Mutex<IpcClientTable>>,
    tx: &UnboundedSender<Option<UserActivity>>,
) {
    let mut app_id = String::new();

    loop {
        let mut header = [0u8; 8];
        if stream.read_exact(&mut header).await.is_err() {
            break;
        }
        let op = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        if len > MAX_FRAME_BYTES {
            break;
        }
        let mut body = vec![0u8; len];
        if len > 0 && stream.read_exact(&mut body).await.is_err() {
            break;
        }
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);

        match op {
            DISCORD_OP_HANDSHAKE => {
                if let Some(id) = json.get("client_id").and_then(|v| v.as_str()) {
                    app_id = id.to_string();
                }
                let ready = serde_json::json!({
                    "cmd": "DISPATCH",
                    "data": {
                        "v": 1,
                        "config": {
                            "cdn_host": "cdn.discordapp.com",
                            "api_endpoint": "//discord.com/api",
                            "environment": "production"
                        },
                        "user": {
                            "id": "0",
                            "username": "decibell",
                            "discriminator": "0",
                            "avatar": serde_json::Value::Null
                        }
                    },
                    "evt": "READY",
                    "nonce": serde_json::Value::Null
                });
                if write_discord_frame(&mut stream, DISCORD_OP_FRAME, &ready).await.is_err() {
                    break;
                }
            }
            DISCORD_OP_FRAME => {
                let cmd = json.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
                let nonce = json.get("nonce").cloned().unwrap_or(serde_json::Value::Null);
                if cmd == "SET_ACTIVITY" {
                    let act_val = json.get("args").and_then(|a| a.get("activity"));
                    let parsed = act_val.and_then(|v| parse_discord_activity(v, &app_id));
                    publish_client_update(table, tx, client_id, parsed);
                    let ack = serde_json::json!({
                        "cmd": "SET_ACTIVITY",
                        "data": act_val.cloned().unwrap_or(serde_json::Value::Null),
                        "evt": serde_json::Value::Null,
                        "nonce": nonce
                    });
                    if write_discord_frame(&mut stream, DISCORD_OP_FRAME, &ack).await.is_err() {
                        break;
                    }
                }
            }
            DISCORD_OP_PING => {
                if write_discord_frame(&mut stream, DISCORD_OP_PONG, &json).await.is_err() {
                    break;
                }
            }
            DISCORD_OP_CLOSE => break,
            _ => {}
        }
    }
}

fn parse_discord_activity(v: &serde_json::Value, app_id: &str) -> Option<UserActivity> {
    if v.is_null() {
        return None;
    }
    let obj = v.as_object()?;
    let details = obj.get("details").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let state = obj.get("state").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let large_text = obj
        .get("assets")
        .and_then(|a| a.get("large_text"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let explicit_name = obj.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let name = if !explicit_name.is_empty() {
        explicit_name
    } else if !large_text.is_empty() {
        large_text.clone()
    } else if !details.is_empty() {
        details.clone()
    } else if !app_id.is_empty() {
        format!("App {app_id}")
    } else {
        return None;
    };

    let activity_type = match obj.get("type").and_then(|x| x.as_i64()).unwrap_or(0) {
        2 => ActivityType::ActivityListening as i32,
        3 => ActivityType::ActivityWatching as i32,
        5 => ActivityType::ActivityCompeting as i32,
        _ => ActivityType::ActivityPlaying as i32,
    };

    let started_at = obj
        .get("timestamps")
        .and_then(|t| t.get("start"))
        .and_then(|x| x.as_i64())
        .map(normalize_timestamp_secs)
        .unwrap_or(0);
    let ends_at = obj
        .get("timestamps")
        .and_then(|t| t.get("end"))
        .and_then(|x| x.as_i64())
        .map(normalize_timestamp_secs)
        .unwrap_or(0);

    Some(UserActivity {
        r#type: activity_type,
        name,
        details,
        state,
        started_at,
        ends_at: if ends_at > started_at && started_at > 0 { ends_at } else { 0 },
        large_text,
        app_id: if app_id.is_empty() {
            String::new()
        } else {
            format!("discord:{app_id}")
        },
        icon: Vec::new(),
    })
}

/// Accept both Unix seconds and Unix milliseconds (Discord SDKs send either).
fn normalize_timestamp_secs(raw: i64) -> i64 {
    if raw <= 0 {
        0
    } else if raw > 10_000_000_000 {
        raw / 1000
    } else {
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_ipc_handshake_set_and_disconnect_clears() {
        let (mut client, server) = tokio::io::duplex(4096);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let table = Arc::new(Mutex::new(IpcClientTable::default()));

        let srv = tokio::spawn(handle_connection(
            IpcProtocol::DecibellNative,
            server,
            table,
            tx,
        ));

        // Send HANDSHAKE
        let hs = br#"{"cmd":"HANDSHAKE","app_id":"ide-1","name":"Zed"}"#;
        client.write_all(&(hs.len() as u32).to_le_bytes()).await.unwrap();
        client.write_all(hs).await.unwrap();

        let mut len_buf = [0u8; 4];
        client.read_exact(&mut len_buf).await.unwrap();
        let mut reply = vec![0u8; u32::from_le_bytes(len_buf) as usize];
        client.read_exact(&mut reply).await.unwrap();
        assert!(std::str::from_utf8(&reply).unwrap().contains("READY"));

        // Send SET_ACTIVITY (inherits default name "Zed")
        let set = br#"{"cmd":"SET_ACTIVITY","activity":{"type":"playing","details":"Editing main.rs","started_at":1700000000000}}"#;
        client.write_all(&(set.len() as u32).to_le_bytes()).await.unwrap();
        client.write_all(set).await.unwrap();

        let act = rx.recv().await.unwrap().expect("activity received");
        assert_eq!(act.name, "Zed");
        assert_eq!(act.details, "Editing main.rs");
        assert_eq!(act.started_at, 1_700_000_000);
        assert_eq!(act.app_id, "ide-1");

        // Disconnect clears activity
        drop(client);
        srv.await.unwrap();
        assert_eq!(rx.recv().await.unwrap(), None);
    }

    #[tokio::test]
    async fn discord_ipc_handshake_set_activity_and_disconnect_clears() {
        let (mut client, server) = tokio::io::duplex(4096);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let table = Arc::new(Mutex::new(IpcClientTable::default()));

        let srv = tokio::spawn(handle_connection(
            IpcProtocol::DiscordCompat,
            server,
            table,
            tx,
        ));

        // Discord HANDSHAKE (op=0)
        write_discord_frame(
            &mut client,
            DISCORD_OP_HANDSHAKE,
            &serde_json::json!({"v": 1, "client_id": "123456789"}),
        )
        .await
        .unwrap();

        // Read READY (op=1)
        let mut hdr = [0u8; 8];
        client.read_exact(&mut hdr).await.unwrap();
        let op = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        assert_eq!(op, DISCORD_OP_FRAME);
        let mut body = vec![0u8; len];
        client.read_exact(&mut body).await.unwrap();
        let ready: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(ready["evt"], "READY");

        // Send SET_ACTIVITY
        write_discord_frame(
            &mut client,
            DISCORD_OP_FRAME,
            &serde_json::json!({
                "cmd": "SET_ACTIVITY",
                "nonce": "n1",
                "args": {
                    "pid": 42,
                    "activity": {
                        "name": "Blender",
                        "details": "Sculpting dragon.blend",
                        "state": "Viewport Shading",
                        "timestamps": { "start": 1700000100 },
                        "assets": { "large_text": "Blender 4.3" }
                    }
                }
            }),
        )
        .await
        .unwrap();

        // Read ACK
        client.read_exact(&mut hdr).await.unwrap();
        let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        let mut ack_body = vec![0u8; len];
        client.read_exact(&mut ack_body).await.unwrap();
        let ack: serde_json::Value = serde_json::from_slice(&ack_body).unwrap();
        assert_eq!(ack["nonce"], "n1");

        let act = rx.recv().await.unwrap().expect("discord activity received");
        assert_eq!(act.name, "Blender");
        assert_eq!(act.details, "Sculpting dragon.blend");
        assert_eq!(act.state, "Viewport Shading");
        assert_eq!(act.large_text, "Blender 4.3");
        assert_eq!(act.started_at, 1_700_000_100);
        assert_eq!(act.app_id, "discord:123456789");

        // Disconnect clears activity
        drop(client);
        srv.await.unwrap();
        assert_eq!(rx.recv().await.unwrap(), None);
    }
}
