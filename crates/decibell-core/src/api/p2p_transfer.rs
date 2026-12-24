//! Public core commands for Direct P2P unlimited file transfers.

use std::path::PathBuf;
use std::time::Duration;

use crate::api::CoreError;
use crate::net::connection::build_packet;
use crate::net::proto::{
    packet, P2pTransferSettingsRequest, P2pTransferSettingsSetRequest,
};
use crate::p2p_transfer::{self, P2pTransferPolicy, TransferSnapshot};
use crate::state;

pub struct P2pSendArgs {
    pub peer_uid: i64,
    pub peer_name: String,
    pub paths: Vec<PathBuf>,
}

pub struct P2pAcceptArgs {
    pub transfer_id: String,
    pub dest_dir: PathBuf,
    pub chosen_path: Option<PathBuf>,
}

pub async fn send(args: P2pSendArgs) -> Result<String, CoreError> {
    crate::rt::run(async move {
        p2p_transfer::start_send(state::shared(), args.peer_uid, args.peer_name, args.paths)
            .await
            .map_err(CoreError::other)
    })
    .await
}

pub async fn accept(args: P2pAcceptArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        p2p_transfer::accept_offer(
            state::shared(),
            args.transfer_id,
            args.dest_dir,
            args.chosen_path,
        )
        .await
        .map_err(CoreError::other)
    })
    .await
}

pub async fn decline(transfer_id: String) -> Result<(), CoreError> {
    crate::rt::run(async move {
        p2p_transfer::decline_offer(state::shared(), transfer_id)
            .await
            .map_err(CoreError::other)
    })
    .await
}

pub async fn pause(transfer_id: String) -> Result<(), CoreError> {
    crate::rt::run(async move {
        p2p_transfer::pause_transfer(state::shared(), transfer_id)
            .await
            .map_err(CoreError::other)
    })
    .await
}

pub async fn resume(transfer_id: String) -> Result<(), CoreError> {
    crate::rt::run(async move {
        p2p_transfer::resume_transfer(state::shared(), transfer_id)
            .await
            .map_err(CoreError::other)
    })
    .await
}

pub async fn cancel(transfer_id: String) -> Result<(), CoreError> {
    crate::rt::run(async move {
        p2p_transfer::cancel_transfer(state::shared(), transfer_id)
            .await
            .map_err(CoreError::other)
    })
    .await
}

pub async fn remove(transfer_id: String) -> Result<(), CoreError> {
    crate::rt::run(async move {
        p2p_transfer::remove_transfer(state::shared(), transfer_id).await;
        Ok(())
    })
    .await
}

pub async fn list() -> Result<Vec<TransferSnapshot>, CoreError> {
    crate::rt::run(async move {
        let s = state::shared();
        let guard = s.lock().await;
        Ok(guard.p2p_transfers.list())
    })
    .await
}

pub async fn set_speed_limits(upload_bps: u64, download_bps: u64) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let s = state::shared();
        let guard = s.lock().await;
        guard.p2p_transfers.set_speed_limits(upload_bps, download_bps);
        Ok(())
    })
    .await
}

async fn send_settings_packet(
    pkt_type: packet::Type,
    payload: packet::Payload,
) -> Result<(), CoreError> {
    let (tx, data) = {
        let s = state::shared();
        let guard = s.lock().await;
        let central = guard
            .central
            .as_ref()
            .ok_or_else(|| CoreError::other("Not connected to central server"))?;
        let tx = central
            .connection_write_tx()
            .ok_or_else(|| CoreError::other("Central connection lost"))?;
        let token = guard.token.clone();
        (tx, build_packet(pkt_type, payload, token.as_deref()))
    };
    match tokio::time::timeout(Duration::from_secs(5), tx.send(data)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(CoreError::other("Central connection closed")),
        Err(_) => Err(CoreError::other("Send timed out")),
    }
}

pub async fn request_settings() -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_settings_packet(
            packet::Type::P2pTransferSettingsReq,
            packet::Payload::P2pTransferSettingsReq(P2pTransferSettingsRequest {}),
        )
        .await
    })
    .await
}

pub async fn set_enabled(enabled: bool) -> Result<(), CoreError> {
    crate::rt::run(async move {
        {
            let s = state::shared();
            s.lock().await.p2p_transfers.privacy_enabled = enabled;
        }
        send_settings_packet(
            packet::Type::P2pTransferSettingsSetReq,
            packet::Payload::P2pTransferSettingsSetReq(P2pTransferSettingsSetRequest {
                has_enabled: true,
                enabled,
                has_policy: false,
                policy: 0,
                add_uid: 0,
                add_username: String::new(),
                remove_uid: 0,
            }),
        )
        .await
    })
    .await
}

pub async fn set_policy(policy: P2pTransferPolicy) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_settings_packet(
            packet::Type::P2pTransferSettingsSetReq,
            packet::Payload::P2pTransferSettingsSetReq(P2pTransferSettingsSetRequest {
                has_enabled: false,
                enabled: false,
                has_policy: true,
                policy: policy.to_proto(),
                add_uid: 0,
                add_username: String::new(),
                remove_uid: 0,
            }),
        )
        .await
    })
    .await
}

pub async fn add_whitelist(uid: i64, username: String) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_settings_packet(
            packet::Type::P2pTransferSettingsSetReq,
            packet::Payload::P2pTransferSettingsSetReq(P2pTransferSettingsSetRequest {
                has_enabled: false,
                enabled: false,
                has_policy: false,
                policy: 0,
                add_uid: uid,
                add_username: username,
                remove_uid: 0,
            }),
        )
        .await
    })
    .await
}

pub async fn remove_whitelist(uid: i64) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_settings_packet(
            packet::Type::P2pTransferSettingsSetReq,
            packet::Payload::P2pTransferSettingsSetReq(P2pTransferSettingsSetRequest {
                has_enabled: false,
                enabled: false,
                has_policy: false,
                policy: 0,
                add_uid: 0,
                add_username: String::new(),
                remove_uid: uid,
            }),
        )
        .await
    })
    .await
}
