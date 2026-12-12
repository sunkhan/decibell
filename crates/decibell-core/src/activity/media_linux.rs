//! Linux MPRIS2 (`org.mpris.MediaPlayer2.*`) event-driven media watcher over D-Bus.
//!
//! Uses `zbus::Connection::session()` which works transparently under BOTH
//! `zbus-async-io` (GPUI client) and `zbus-tokio` without ever adding tokio-only
//! D-Bus requirements. Subscribes to `PropertiesChanged` on `/org/mpris/MediaPlayer2`
//! and `NameOwnerChanged` on `org.freedesktop.DBus` — zero polling at rest.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::sync::mpsc::UnboundedSender;
use zbus::zvariant::OwnedValue;
use zbus::{Connection, MatchRule, MessageStream};

use super::media::{supported_music_player, MediaSnapshot};
use super::now_unix_secs;

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const MPRIS_ROOT_IFACE: &str = "org.mpris.MediaPlayer2";

pub fn spawn(out_tx: UnboundedSender<Option<MediaSnapshot>>) -> tokio::task::JoinHandle<()> {
    crate::rt::spawn(async move {
        if let Err(e) = run_mpris(out_tx).await {
            log::debug!("[activity/mpris] MPRIS watcher stopped: {e}");
        }
    })
}

async fn run_mpris(out_tx: UnboundedSender<Option<MediaSnapshot>>) -> Result<(), String> {
    let conn = Connection::session()
        .await
        .map_err(|e| format!("session bus: {e}"))?;

    // Subscribe to PropertiesChanged on any MPRIS player and NameOwnerChanged for player join/exit.
    let props_rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.DBus.Properties")
        .map_err(|e| e.to_string())?
        .member("PropertiesChanged")
        .map_err(|e| e.to_string())?
        .path(MPRIS_PATH)
        .map_err(|e| e.to_string())?
        .build();
    let owner_rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.DBus")
        .map_err(|e| e.to_string())?
        .member("NameOwnerChanged")
        .map_err(|e| e.to_string())?
        .build();

    let mut props_stream = MessageStream::for_match_rule(props_rule, &conn, Some(64))
        .await
        .map_err(|e| e.to_string())?;
    let mut owner_stream = MessageStream::for_match_rule(owner_rule, &conn, Some(64))
        .await
        .map_err(|e| e.to_string())?;

    let mut last_sent: Option<MediaSnapshot> = None;
    let initial = find_playing_snapshot(&conn).await;
    if initial != last_sent {
        last_sent = initial.clone();
        if out_tx.send(initial).is_err() {
            return Ok(());
        }
    }

    let debounce = tokio::time::sleep(Duration::from_secs(3600));
    tokio::pin!(debounce);
    let mut dirty = false;

    loop {
        tokio::select! {
            msg = props_stream.next() => {
                if msg.is_none() {
                    break;
                }
                dirty = true;
                debounce.as_mut().reset(tokio::time::Instant::now() + Duration::from_millis(500));
            }
            msg = owner_stream.next() => {
                let Some(Ok(msg)) = msg else {
                    if msg.is_none() { break; }
                    continue;
                };
                if let Ok((name, _, _)) = msg.body().deserialize::<(String, String, String)>() {
                    if name.starts_with(MPRIS_PREFIX) {
                        dirty = true;
                        debounce.as_mut().reset(tokio::time::Instant::now() + Duration::from_millis(500));
                    }
                }
            }
            _ = &mut debounce, if dirty => {
                dirty = false;
                let snap = find_playing_snapshot(&conn).await;
                if snap != last_sent {
                    last_sent = snap.clone();
                    if out_tx.send(snap).is_err() {
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

async fn find_playing_snapshot(conn: &Connection) -> Option<MediaSnapshot> {
    let reply = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListNames",
            &(),
        )
        .await
        .ok()?;
    let names: Vec<String> = reply.body().deserialize().ok()?;
    for bus_name in names.into_iter().filter(|n| n.starts_with(MPRIS_PREFIX)) {
        if let Some(snap) = inspect_player(conn, &bus_name).await {
            return Some(snap);
        }
    }
    None
}

async fn inspect_player(conn: &Connection, bus_name: &str) -> Option<MediaSnapshot> {
    let status: String = get_dbus_prop(conn, bus_name, MPRIS_PLAYER_IFACE, "PlaybackStatus")
        .await
        .and_then(|v| String::try_from(v).ok())?;
    if status != "Playing" {
        return None;
    }

    let source_id = bus_name.trim_start_matches(MPRIS_PREFIX);
    let identity: String = get_dbus_prop(conn, bus_name, MPRIS_ROOT_IFACE, "Identity")
        .await
        .and_then(|v| String::try_from(v).ok())
        .unwrap_or_else(|| source_id.to_string());
    let player_name = supported_music_player(source_id, &identity)?;

    let meta_val = get_dbus_prop(conn, bus_name, MPRIS_PLAYER_IFACE, "Metadata").await?;
    let meta: HashMap<String, OwnedValue> = HashMap::try_from(meta_val).ok()?;

    let title = meta
        .get("xesam:title")
        .and_then(|v| String::try_from(v.clone()).ok())
        .unwrap_or_default();
    let artist = meta
        .get("xesam:artist")
        .and_then(|v| Vec::<String>::try_from(v.clone()).ok())
        .map(|list| list.join(", "))
        .unwrap_or_default();
    let album = meta
        .get("xesam:album")
        .and_then(|v| String::try_from(v.clone()).ok())
        .unwrap_or_default();
    let length_us = meta
        .get("mpris:length")
        .and_then(value_as_i64)
        .unwrap_or(0);
    let pos_us = get_dbus_prop(conn, bus_name, MPRIS_PLAYER_IFACE, "Position")
        .await
        .and_then(|v| value_as_i64(&v))
        .unwrap_or(0);

    let (started_at, ends_at) = if length_us > 0 && length_us <= 86_400_000_000 {
        let total_secs = length_us / 1_000_000;
        let pos_secs = (pos_us / 1_000_000).clamp(0, total_secs);
        let now = now_unix_secs();
        (now - pos_secs, now - pos_secs + total_secs)
    } else {
        (0, 0)
    };

    Some(MediaSnapshot {
        source_id: source_id.to_string(),
        player_name: player_name.to_string(),
        title,
        artist,
        album,
        is_playing: true,
        started_at,
        ends_at,
    })
}

async fn get_dbus_prop(
    conn: &Connection,
    dest: &str,
    iface: &str,
    prop: &str,
) -> Option<OwnedValue> {
    let reply = conn
        .call_method(
            Some(dest),
            MPRIS_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(iface, prop),
        )
        .await
        .ok()?;
    reply.body().deserialize::<OwnedValue>().ok()
}

fn value_as_i64(v: &OwnedValue) -> Option<i64> {
    if let Ok(x) = i64::try_from(v.clone()) {
        return Some(x);
    }
    if let Ok(x) = u64::try_from(v.clone()) {
        return i64::try_from(x).ok();
    }
    None
}
