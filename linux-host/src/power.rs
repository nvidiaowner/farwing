//! Remote power requests pushed over the authenticated account presence
//! connection (`power.request`). The server has already checked the target
//! device's `power` capability/policy and the requester's `power` grant.
//! This host reports the result to `POST /api/v2/power/{request_id}/result`
//! before scheduling the systemd action, because a successful poweroff ends
//! the process before any later report could be delivered.

use crate::server_link::ServerApi;
use farwing_protocol::api::PowerAction;
use farwing_protocol::realtime::PowerRequestPush;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const START_DELAY: Duration = Duration::from_millis(400);

#[derive(Default)]
struct State {
    busy: bool,
    seen: VecDeque<String>,
}

/// Serializes remote power requests across presence reconnects and remembers
/// recently handled request IDs so a redelivered push runs at most once.
#[derive(Clone, Default)]
pub struct Gate(Arc<Mutex<State>>);

impl Gate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Accept one fresh request; duplicates and concurrent requests are ignored.
    pub fn accept(&self, push: &PowerRequestPush) -> bool {
        if uuid::Uuid::parse_str(&push.request_id).is_err() {
            tracing::warn!(request_id = %push.request_id, "discarding power request with invalid id");
            return false;
        }
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.busy || state.seen.contains(&push.request_id) {
            return false;
        }
        if state.seen.len() == 64 {
            state.seen.pop_front();
        }
        state.seen.push_back(push.request_id.clone());
        state.busy = true;
        true
    }

    pub fn finish(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.busy = false;
    }
}

pub async fn handle(api: Arc<ServerApi>, token: String, push: PowerRequestPush, gate: Gate) {
    let request_id = push.request_id.clone();
    let action = push.action;
    tracing::info!(
        %request_id,
        requester_device = %push.requester_device,
        action = ?action,
        "remote power request received"
    );
    let result: Result<(), String> = match action {
        PowerAction::Wake => Err("an online host does not handle wake requests".to_owned()),
        PowerAction::Shutdown | PowerAction::Reboot => preflight().await,
    };
    match result {
        Ok(()) => {
            if let Err(error) = api
                .report_power_result(&token, &request_id, 0, "ok".to_owned())
                .await
            {
                tracing::warn!(
                    %request_id,
                    error = %format!("{error:#}"),
                    "failed to report remote power acceptance"
                );
                gate.finish();
                return;
            }
            tracing::info!(%request_id, ?action, "remote power accepted; scheduling system action");
            let api = Arc::clone(&api);
            let token = token.clone();
            let request_id = request_id.clone();
            let gate = gate.clone();
            tokio::spawn(async move {
                tokio::time::sleep(START_DELAY).await;
                let verb = match action {
                    PowerAction::Shutdown => "poweroff",
                    PowerAction::Reboot => "reboot",
                    PowerAction::Wake => return,
                };
                let outcome = tokio::process::Command::new("sudo")
                    .args(["-n", "systemctl", verb, "--no-block"])
                    .status()
                    .await;
                match outcome {
                    Ok(status) if status.success() => {
                        tracing::info!(%request_id, verb, "remote power command issued");
                    }
                    Ok(status) => {
                        let message = format!("systemctl {verb} exited with {:?}", status.code());
                        tracing::warn!(%request_id, %message);
                        let _ = api
                            .report_power_result(&token, &request_id, -1, message)
                            .await;
                        gate.finish();
                    }
                    Err(error) => {
                        let message = format!("failed to run systemctl {verb}: {error}");
                        tracing::warn!(%request_id, %message);
                        let _ = api
                            .report_power_result(&token, &request_id, -1, message)
                            .await;
                        gate.finish();
                    }
                }
            });
        }
        Err(message) => {
            tracing::warn!(%request_id, %message, "remote power request denied");
            let _ = api
                .report_power_result(&token, &request_id, -1, message)
                .await;
            gate.finish();
        }
    }
}

/// Confirm that the service account can issue systemd power commands without
/// an interactive password before accepting the request.
async fn preflight() -> Result<(), String> {
    let status = tokio::process::Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .await
        .map_err(|error| format!("failed to probe sudo: {error}"))?;
    if !status.success() {
        return Err("passwordless sudo is unavailable".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use farwing_protocol::api::UserSummary;

    fn push(id: &str, action: PowerAction) -> PowerRequestPush {
        PowerRequestPush {
            request_id: id.to_owned(),
            action,
            requester: UserSummary::default(),
            requester_device: "laptop".to_owned(),
        }
    }

    #[test]
    fn gate_accepts_once_and_serializes_requests() {
        let gate = Gate::new();
        let first = push("11111111-1111-4111-8111-111111111111", PowerAction::Shutdown);
        let second = push("22222222-2222-4222-8222-222222222222", PowerAction::Reboot);
        assert!(gate.accept(&first));
        assert!(!gate.accept(&first), "duplicate request id is ignored");
        assert!(!gate.accept(&second), "concurrent request is ignored");
        gate.finish();
        assert!(!gate.accept(&first), "seen request stays rejected");
        assert!(gate.accept(&second));
        assert!(!gate.accept(&push("not-a-uuid", PowerAction::Shutdown)));
    }
}
