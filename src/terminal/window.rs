//! Standalone remote terminal popup opened from a device card.
//!
//! The window owns one headless controller session: it connects, waits for
//! the host's `terminal` feature and the CONTROL grant, opens a terminal and
//! keeps the connection until the window is closed (or reconnects on retry).
use crate::account::api::DeviceInfo;
use crate::account::client::AuthenticatedClient;
use crate::features::stream_control::StreamControlHandle;
use crate::i18n::t;
use crate::media::ConnectionMediaOptions;
use crate::ui::{controls, theme, window_manager};
use anyhow::{Result, ensure};
use egui::RichText;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

static OPEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn open_keys() -> &'static Mutex<HashSet<String>> {
    OPEN.get_or_init(Mutex::default)
}

fn device_key(controller: &str, device: &str) -> String {
    format!("{controller}:{device}")
}

/// Whether a standalone terminal window is currently open for this device.
pub(crate) fn is_open(controller: &str, device: &str) -> bool {
    lock(open_keys()).contains(&device_key(controller, device))
}

enum Phase {
    Connecting,
    Live(StreamControlHandle),
    Failed(String),
}

struct State {
    attempt: u64,
    cancel: Option<CancellationToken>,
    phase: Phase,
}

struct Shared {
    client: Arc<AuthenticatedClient>,
    device: DeviceInfo,
    options: ConnectionMediaOptions,
    runtime: tokio::runtime::Handle,
    stop: CancellationToken,
    state: Mutex<State>,
    key: String,
}

impl Shared {
    /// Starts a fresh session attempt, cancelling any previous one.
    fn begin(self: &Arc<Self>) {
        let cancel = self.stop.child_token();
        let attempt = {
            let mut state = lock(&self.state);
            if let Some(previous) = state.cancel.take() {
                previous.cancel();
            }
            state.attempt = state.attempt.wrapping_add(1);
            state.phase = Phase::Connecting;
            state.cancel = Some(cancel.clone());
            state.attempt
        };
        let shared = Arc::clone(self);
        self.runtime.spawn(async move {
            let error = match run_session(&shared, &cancel).await {
                Ok(()) => None,
                Err(error) => Some(format!("{error:#}")),
            };
            if let Some(error) = error
                && !cancel.is_cancelled()
            {
                let mut state = lock(&shared.state);
                if state.attempt == attempt {
                    state.phase = Phase::Failed(error);
                    state.cancel = None;
                }
            }
        });
    }
}

async fn run_session(shared: &Arc<Shared>, cancel: &CancellationToken) -> Result<()> {
    let client = &shared.client;
    let device = &shared.device;
    let policy = client.feature_catalog().policy_for(device);
    let connection = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(()),
        result = crate::session::controller::ControllerConnection::connect_headless(
            client,
            device,
            policy,
            shared.options,
            cancel,
        ) => result?,
    };
    let result = async {
        let control = connection.stream_control_handle();
        let term = control.terminal().clone();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !control.peer_supports(crate::protocol::peer::feature::TERMINAL) {
            ensure!(Instant::now() < deadline, "{}", t().viewer.terminal_unavailable);
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
        ensure!(
            control.granted().is_none_or(|grants| {
                grants
                    .iter()
                    .any(|cap| cap == farwing_protocol::caps::CONTROL)
            }),
            "{}",
            t().viewer.terminal_unavailable
        );
        term.open("", 120, 32)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = term.snapshot();
            if snapshot.opened {
                break;
            }
            if let Some(error) = snapshot.error {
                anyhow::bail!("{error}");
            }
            ensure!(Instant::now() < deadline, "{}", t().viewer.terminal_timeout);
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_millis(40)) => {}
            }
        }
        {
            let mut state = lock(&shared.state);
            if cancel.is_cancelled() {
                return Ok(());
            }
            state.phase = Phase::Live(control);
        }
        cancel.cancelled().await;
        term.close();
        Ok(())
    }
    .await;
    let _ = connection.close().await;
    result
}

/// Opens (or focuses) the standalone terminal window for `device`.
pub(crate) fn open(
    client: Arc<AuthenticatedClient>,
    device: DeviceInfo,
    options: ConnectionMediaOptions,
) -> Result<()> {
    crate::account::api::validate_device_id(&device.device_id)?;
    ensure!(
        device.device_id != client.device_id(),
        "{}",
        t().viewer.terminal_unavailable
    );
    let runtime = tokio::runtime::Handle::current();
    let registry_key = device_key(&client.device_id(), &device.device_id);
    let key = registry_key.clone();
    let window_key = registry_key.clone();
    let viewport = egui::ViewportBuilder::default()
        .with_title(format!(
            "{} · {} · {}",
            crate::APP_NAME,
            device.alias,
            t().viewer.terminal
        ))
        .with_icon(crate::ui::branding::icon())
        .with_inner_size(theme::TERMINAL_WINDOW_SIZE)
        .with_min_inner_size(theme::TERMINAL_WINDOW_MIN);
    window_manager::send(window_manager::Request::Open {
        key,
        config: crate::ui::WindowConfig {
            viewport,
            centered: true,
            notification: false,
        },
        factory: Box::new(move |ctx, _| {
            theme::configure(ctx);
            let stop = client.ended().child_token();
            let shared = Arc::new(Shared {
                client,
                device,
                options,
                runtime,
                stop,
                state: Mutex::new(State {
                    attempt: 0,
                    cancel: None,
                    phase: Phase::Connecting,
                }),
                key: window_key,
            });
            shared.begin();
            Box::new(TerminalWindow {
                shared,
                input: String::new(),
                focus: true,
            })
        }),
    })?;
    lock(open_keys()).insert(registry_key);
    Ok(())
}

struct TerminalWindow {
    shared: Arc<Shared>,
    input: String,
    focus: bool,
}

impl crate::ui::App for TerminalWindow {
    fn ui(&mut self, ui: &mut egui::Ui) {
        if !self.shared.client.is_active() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let (connecting, failed, live) = {
            let state = lock(&self.shared.state);
            match &state.phase {
                Phase::Connecting => (true, None, None),
                Phase::Failed(error) => (false, Some(error.clone()), None),
                Phase::Live(control) => (false, None, Some(control.clone())),
            }
        };
        let snapshot = live.as_ref().map(|control| control.terminal().snapshot());
        let supported = live.as_ref().is_some_and(|control| {
            control.peer_supports(crate::protocol::peer::feature::TERMINAL)
                && control.granted().is_none_or(|grants| {
                    grants
                        .iter()
                        .any(|cap| cap == farwing_protocol::caps::CONTROL)
                })
        });
        let can_input = supported
            && snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.opened && snapshot.exited.is_none());
        let viewport = ui.ctx().clone();
        let mut retry = false;
        let mut reopen = false;
        let mut close = false;
        let mut send_line = false;
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::bg_color())
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if let Some(error) = &failed {
                        ui.label(RichText::new(error).color(theme::red_color()));
                    } else if connecting {
                        ui.spinner();
                        ui.label(t().viewer.terminal_session_connecting);
                    } else if let Some(snapshot) = &snapshot {
                        if !supported {
                            ui.label(
                                RichText::new(t().viewer.terminal_unavailable)
                                    .color(theme::amber_color()),
                            );
                        } else if let Some(error) = &snapshot.error {
                            ui.label(RichText::new(error).color(theme::red_color()));
                        } else if let Some(code) = snapshot.exited {
                            ui.label(format!("{} ({code})", t().viewer.terminal_exited));
                        } else if snapshot.opened {
                            ui.label(
                                RichText::new("● 已连接").color(theme::green_color()),
                            );
                        } else {
                            ui.spinner();
                            ui.label(t().viewer.terminal_connecting);
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(controls::secondary(t().common.close)).clicked() {
                            close = true;
                        }
                        if failed.is_some()
                            && ui
                                .add(controls::secondary(t().viewer.terminal_retry))
                                .clicked()
                        {
                            retry = true;
                        }
                        if supported
                            && snapshot.as_ref().is_some_and(|snapshot| {
                                snapshot.error.is_some()
                                    || snapshot.exited.is_some()
                                    || !snapshot.opened
                            })
                            && ui
                                .add(controls::secondary(t().viewer.terminal_reopen))
                                .clicked()
                        {
                            reopen = true;
                        }
                    });
                });
                ui.separator();
                let raw = snapshot
                    .as_ref()
                    .map(|snapshot| super::ui::clean_output(&snapshot.output))
                    .unwrap_or_default();
                let input_height = 30.0;
                let output_height = (ui.available_height() - input_height).max(80.0);
                egui::ScrollArea::vertical()
                    .id_salt("terminal-window-output")
                    .stick_to_bottom(true)
                    .max_height(output_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(raw).monospace().size(13.0))
                                .wrap()
                                .selectable(true),
                        );
                    });
                ui.separator();
                if can_input {
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.input)
                            .hint_text(t().viewer.terminal_placeholder)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(f32::INFINITY),
                    );
                    if self.focus {
                        response.request_focus();
                        self.focus = false;
                    }
                    if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        if !self.input.is_empty() {
                            send_line = true;
                        }
                        response.request_focus();
                    }
                }
            });
        if retry {
            self.shared.begin();
            self.focus = true;
        }
        if let Some(control) = &live {
            if reopen {
                if let Err(error) = control.terminal().open("", 120, 32) {
                    tracing::warn!(%error, "reopen remote terminal failed");
                }
                self.focus = true;
            }
            if send_line {
                let line = std::mem::take(&mut self.input);
                if let Err(error) = control.terminal().input_line(&line) {
                    tracing::warn!(%error, "remote terminal input failed");
                }
            }
        }
        if close {
            viewport.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        viewport.request_repaint_after(Duration::from_millis(60));
    }

    fn on_exit(&mut self) {
        if let Some(cancel) = lock(&self.shared.state).cancel.take() {
            cancel.cancel();
        }
        self.shared.stop.cancel();
        lock(open_keys()).remove(&self.shared.key);
    }
}
