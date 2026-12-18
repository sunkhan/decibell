//! Account-scoped notification settings & mutes (synced across devices via central).

use crate::api::CoreError;
use crate::net::connection::build_packet;
use crate::net::proto::{
    packet, NotificationSetting, NotificationSettingsRequest, NotificationSettingsSetRequest,
};
use crate::state;

pub async fn request_notification_settings() -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let (write_tx, data) = {
            let s = state_arc.lock().await;
            let central = s
                .central
                .as_ref()
                .ok_or_else(|| CoreError::other("Not connected to central server"))?;
            let tx = central
                .connection_write_tx()
                .ok_or_else(|| CoreError::other("Central connection lost"))?;
            let token = s.token.clone();
            let pkt = build_packet(
                packet::Type::NotificationSettingsReq,
                packet::Payload::NotificationSettingsReq(NotificationSettingsRequest {}),
                token.as_deref(),
            );
            (tx, pkt)
        };

        match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(CoreError::other("Connection closed")),
            Err(_) => Err(CoreError::other("Send timed out")),
        }
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
#[derive(Debug, Clone)]
pub struct SetNotificationSettingArgs {
    /// 0 = GLOBAL, 1 = SERVER, 2 = CHANNEL, 3 = DM
    pub scope: i32,
    pub server_id: i64,
    pub target_id: String,
    /// 0 = INHERIT, 1 = ALL, 2 = MENTIONS, 3 = MARKERS, 4 = NOTHING
    pub level: i32,
    /// 0 = unmuted, -1 = muted indefinitely, >0 = unix seconds until expiry
    pub muted_until: i64,
    pub suppress_everyone: bool,
    pub suppress_roles: bool,
}

pub async fn set_notification_setting(args: SetNotificationSettingArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let state_arc = state::shared();
        let (write_tx, data) = {
            let s = state_arc.lock().await;
            let central = s
                .central
                .as_ref()
                .ok_or_else(|| CoreError::other("Not connected to central server"))?;
            let tx = central
                .connection_write_tx()
                .ok_or_else(|| CoreError::other("Central connection lost"))?;
            let token = s.token.clone();
            let pkt = build_packet(
                packet::Type::NotificationSettingsSetReq,
                packet::Payload::NotificationSettingsSetReq(NotificationSettingsSetRequest {
                    setting: Some(NotificationSetting {
                        scope: args.scope,
                        server_id: args.server_id,
                        target_id: args.target_id,
                        level: args.level,
                        muted_until: args.muted_until,
                        suppress_everyone: args.suppress_everyone,
                        suppress_roles: args.suppress_roles,
                    }),
                }),
                token.as_deref(),
            );
            (tx, pkt)
        };

        match tokio::time::timeout(std::time::Duration::from_secs(5), write_tx.send(data)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(CoreError::other("Connection closed")),
            Err(_) => Err(CoreError::other("Send timed out")),
        }
    })
    .await
}
