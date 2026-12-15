//! Retain the local relay lease across reconnects and record connection outcomes

use super::ConnectOutcome;
use super::ConnectionEndReason;
use super::REMOTE_CONTROL_ACCOUNT_ID_RETRY_INTERVAL;
use super::RemoteControlEnrollment;
use super::RemoteControlStatusPublisher;
use super::RemoteControlWebsocket;
use super::websocket_response_reports_missing_remote_app_server;
use crate::transport::remote_control::server_api::remote_control_http_status;
use codex_app_server_protocol::RemoteControlConnectionStatus;
use std::io;
use std::time::Duration;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite;
use tokio_util::sync::CancellationToken;
use tracing::warn;

#[derive(Debug)]
pub(super) struct RemoteControlPeerClose {
    pub(super) code: Option<u16>,
}

impl std::fmt::Display for RemoteControlPeerClose {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "websocket disconnected (close code {:?})",
            self.code
        )
    }
}

impl std::error::Error for RemoteControlPeerClose {}

pub(super) fn connection_worker_result_fields(result: &io::Result<()>) -> serde_json::Value {
    let error = result.as_ref().err();
    let close = error.and_then(|error| error.get_ref()?.downcast_ref::<RemoteControlPeerClose>());
    serde_json::json!({
        "error_kind": error.map(|error| format!("{:?}", error.kind())),
        "peer_close_frame": close.is_some(),
        "peer_close_code": close.and_then(|close| close.code),
    })
}

impl RemoteControlStatusPublisher {
    pub(super) fn record(&self, event: &str, fields: serde_json::Value) {
        if let Some(diagnostics) = &self.diagnostics {
            let status = self.status();
            diagnostics.record(
                event,
                serde_json::json!({
                    "installation_id": status.installation_id,
                    "environment_id": status.environment_id,
                    "server_name": status.server_name,
                    "status": status.status,
                    "connection_attempt_id": self.connection_attempt_id,
                    "details": fields,
                }),
            );
        }
    }

    pub(super) fn record_rejection(
        &self,
        response: &tungstenite::http::Response<Option<Vec<u8>>>,
        server_id: &str,
    ) {
        let headers = response.headers();
        let request_id = headers
            .get("x-request-id")
            .or_else(|| headers.get("request-id"))
            .and_then(|value| value.to_str().ok());
        self.record(
            "remote_control_handshake_rejected",
            serde_json::json!({
                "http_status": response.status().as_u16(),
                "request_id": request_id,
                "cf_ray": headers.get("cf-ray").and_then(|value| value.to_str().ok()),
                "server_id": server_id,
                "enrollment_preserved": !websocket_response_reports_missing_remote_app_server(response),
            }),
        );
    }
}

impl RemoteControlWebsocket {
    pub(super) async fn wait_for_owner(
        &mut self,
        shutdown_token: &CancellationToken,
    ) -> Result<(), ConnectOutcome> {
        while self.owner.is_none()
            && let Some(runtime) = &self.runtime
            && runtime.managed_daemon
        {
            match runtime.acquire_shared_owner(&self.installation_id).await {
                Ok(owner) => {
                    self.owner = Some(owner);
                    self.owner_conflict_reported = false;
                    self.status_publisher
                        .publish_status(RemoteControlConnectionStatus::Connecting);
                }
                Err(error) => {
                    self.status_publisher
                        .publish_status(RemoteControlConnectionStatus::Errored);
                    if !self.owner_conflict_reported {
                        self.status_publisher.record(
                            "remote_control_owner_unavailable",
                            serde_json::json!({
                                "error_kind": format!("{:?}", error.kind()),
                                "error": error.to_string(),
                                "managed_daemon": true,
                            }),
                        );
                        warn!("managed remote control cannot acquire local ownership: {error}");
                        self.owner_conflict_reported = true;
                    }
                    tokio::select! {
                        _ = shutdown_token.cancelled() => return Err(ConnectOutcome::Shutdown),
                        _ = self.desired_state_rx.wait_for(|state| !state.is_enabled()) => return Err(ConnectOutcome::Disabled),
                        _ = tokio::time::sleep(REMOTE_CONTROL_ACCOUNT_ID_RETRY_INTERVAL) => {}
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn record_connect_started(
        &mut self,
        app_server_client_name: Option<&str>,
        enrollment: Option<&RemoteControlEnrollment>,
        has_cursor: bool,
    ) {
        self.status_publisher.connection_attempt_id = Some(uuid::Uuid::now_v7().to_string());
        self.status_publisher.record(
            "remote_control_connect_started",
            serde_json::json!({
                "attempt": self.reconnect_attempt.saturating_add(1),
                "managed_daemon": self.managed_daemon(),
                "enrollment_key": app_server_client_name,
                "has_enrollment": enrollment.is_some(),
                "server_id": enrollment.map(|enrollment| &enrollment.server_id),
                "subscribe_cursor_present": has_cursor,
            }),
        );
    }

    pub(super) fn record_connect_failed(
        &self,
        err: &io::Error,
        server_retry_delay: Option<Duration>,
    ) {
        let status = remote_control_http_status(err);
        self.status_publisher.record(
            "remote_control_connect_failed",
            serde_json::json!({
                "attempt": self.reconnect_attempt.saturating_add(1),
                "error_kind": format!("{:?}", err.kind()),
                "http_status": status,
                "server_retry_delay_ms": server_retry_delay.map(|delay| delay.as_millis()),
                "enrollment_conflict": status == Some(409),
            }),
        );
    }

    pub(super) fn record_connection_end(
        &self,
        connection_end_reason: ConnectionEndReason,
        connected_at: Instant,
    ) {
        self.status_publisher.record(
            "remote_control_connection_ended",
            serde_json::json!({
                "reason": format!("{connection_end_reason:?}"),
                "connected_duration_ms": connected_at.elapsed().as_millis(),
                "auth_owner_current": self.auth_manager.owner.is_current(),
                "desired_enabled": self.desired_state_rx.borrow().is_enabled(),
                "local_owner_held": self.owner.is_some(),
            }),
        );
    }
}
