use super::{model::FileEntry, service::*};
use crate::ui::{controls, theme, window_manager};
use crate::i18n::t;
use anyhow::Result;
use egui::vec2;
use std::sync::Arc;
mod browser;
mod queue;
use crate::ui::controls::files;
use browser::Pane;

pub(crate) fn open(
    client: Arc<crate::account::client::AuthenticatedClient>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
) -> Result<()> {
    open_for_paste(client, device, options, None)
}

pub(crate) fn open_for_paste(
    client: Arc<crate::account::client::AuthenticatedClient>,
    device: crate::account::api::DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
    paste: Option<Record>,
) -> Result<()> {
    crate::account::api::validate_device_id(&device.device_id)?;
    let runtime = tokio::runtime::Handle::current();
    let key = format!("files:{}:{}", client.device_id(), device.device_id);
    let viewport = egui::ViewportBuilder::default()
        .with_title(format!("{} · {} · {}", crate::APP_NAME, device.alias, t().features.transfer_title))
        .with_icon(crate::ui::branding::icon())
        .with_inner_size(theme::FILES_WINDOW_SIZE)
        .with_min_inner_size(theme::FILES_WINDOW_MIN);
    // A second Open only focuses the existing window; its factory never runs.
    // Submit through the shared service independently of window creation.
    let handle = super::service::start(client.clone(), device.clone(), options);
    let sender = handle.clone();
    let folders = paste.as_ref().map(|record| {
        let parent = std::path::Path::new(&record.source).parent().unwrap().to_string_lossy().into_owned();
        match record.direction {
            Direction::Upload => (parent, record.destination.clone()),
            Direction::Download => (record.destination.clone(), parent),
        }
    });
    window_manager::send(window_manager::Request::Open {
        key,
        config: crate::ui::WindowConfig {
            viewport,
            centered: true,
            notification: false,
        },
        factory: Box::new(move |ctx, _| {
            theme::configure(ctx);
            let _enter = runtime.enter();
            let previous = handle.snapshot();
            let local = if let Some((local, _)) = &folders {
                local.clone()
            } else if previous.local.path.is_empty() {
                super::storage::known_folder(&windows::Win32::UI::Shell::FOLDERID_Downloads)
                    .filter(|p| p.is_dir())
                    .map_or_else(|| ":/".into(), |p| p.to_string_lossy().into_owned())
            } else {
                previous.local.path
            };
            let remote = if let Some((_, remote)) = folders {
                remote
            } else if previous.remote.path.is_empty() {
                ":/".into()
            } else {
                previous.remote.path
            };
            let error = handle.send(Command::Browse(false, local.clone())).err().map(|e| e.to_string());
            Box::new(Window {
                client,
                local_name: crate::platform::windows::device_profile::computer_name()
                    .unwrap_or_else(|_| t().features.transfer_this_pc.into()),
                alias: device.alias,
                handle,
                local: Pane::new(local, false),
                remote: Pane::new(remote, true),
                connection_generation: 0,
                dialog: None,
                error,
                policy: 2,
                mutation: previous.mutation,
                split: 0.5,
                queue: queue::Queue::default(),
                active_remote: false,
            })
        }),
    })?;
    if let Some(record) = paste {
        let state = sender.snapshot();
        if !state.connected && !state.connecting {
            sender.send(Command::Connect)?;
        }
        sender.send(Command::Add(vec![record]))?;
    }
    Ok(())
}
struct Window {
    client: Arc<crate::account::client::AuthenticatedClient>,
    local_name: String,
    alias: String,
    handle: Handle,
    local: Pane,
    remote: Pane,
    connection_generation: u64,
    dialog: Option<Dialog>,
    error: Option<String>,
    policy: i32,
    mutation: u64,
    split: f32,
    queue: queue::Queue,
    active_remote: bool,
}

enum Dialog {
    Transfer(Vec<Record>),
    Create(bool, String, String),
    Rename(bool, String, String),
    Delete(bool, FileEntry),
    Cancel(String),
}
enum Action {
    RefreshBoth,
    Connect,
    Browse(String),
    Transfer,
    Create,
    Rename(FileEntry),
    Delete(FileEntry),
}
impl crate::ui::App for Window {
    fn ui(&mut self, ui: &mut egui::Ui) {
        if !self.client.is_active() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let s = self.handle.snapshot();
        if self.mutation != s.mutation {
            self.refresh(s.connected);
            self.mutation = s.mutation;
        } else if s.connected && self.connection_generation != s.connection_generation {
            self.submit(Command::Browse(true, self.remote.path.clone()));
        }
        if s.connected {
            self.connection_generation = s.connection_generation;
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::bg_color()).inner_margin(theme::FILES_MARGIN))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.;
                if let Some(error) = self.error.take() {
                    crate::ui::controls::notice(
                        ui.ctx(),
                        "file-operation-error",
                        t().features.transfer_title,
                        crate::ui::controls::DialogIcon::Error,
                        error,
                    );
                }
                crate::ui::controls::observe_notice(
                    ui.ctx(),
                    "file-service-error",
                    t().features.transfer_title,
                    crate::ui::controls::DialogIcon::Error,
                    s.error.as_deref(),
                );
                let area = ui.available_rect_before_wrap();
                let max_queue =
                    (area.height() - theme::FILES_PANE_MIN_HEIGHT - theme::FILES_SPLITTER).max(140.);
                let queue_height =
                    if self.queue.collapsed { 38. } else { self.queue.height.clamp(140., max_queue) };
                let panes = egui::Rect::from_min_max(
                    area.min,
                    area.right_bottom() - vec2(0., queue_height + theme::FILES_SPLITTER),
                );
                let min = (theme::FILES_PANE_MIN / panes.width()).min(0.49);
                self.split = self.split.clamp(min, 1. - min);
                let divider_x = panes.left() + panes.width() * self.split;
                let divider = egui::Rect::from_min_max(
                    egui::pos2(divider_x - theme::FILES_SPLITTER / 2., panes.top()),
                    egui::pos2(divider_x + theme::FILES_SPLITTER / 2., panes.bottom()),
                );
                let split_response = files::divider(ui, divider, ui.id().with("file-pane-divider"), true);
                if split_response.dragged()
                    && let Some(pos) = split_response.interact_pointer_pos()
                {
                    self.split = ((pos.x - panes.left()) / panes.width()).clamp(min, 1. - min);
                }
                let left = egui::Rect::from_min_max(panes.min, divider.left_bottom());
                let right = egui::Rect::from_min_max(divider.right_top(), panes.max);
                let keyboard = self.dialog.is_none();
                for (remote, rect) in [(false, left), (true, right)] {
                    let (pane, name) = if remote {
                        (&mut self.remote, &self.alias)
                    } else {
                        (&mut self.local, &self.local_name)
                    };
                    if let Some(action) =
                        browser::show(ui, rect, pane, &s, remote, name, &mut self.active_remote, keyboard)
                    {
                        self.action(remote, action, &s);
                    }
                }
                let separator = egui::Rect::from_min_size(
                    panes.left_bottom(),
                    vec2(panes.width(), theme::FILES_SPLITTER),
                );
                let response = files::divider(ui, separator, ui.id().with("file-queue-divider"), false);
                if response.dragged()
                    && let Some(pos) = response.interact_pointer_pos()
                {
                    self.queue.collapsed = false;
                    self.queue.height = (area.bottom() - pos.y).clamp(140., max_queue);
                }
                let queue_rect = egui::Rect::from_min_max(separator.left_bottom(), area.max);
                if let Some(action) = queue::show(ui, queue_rect, &mut self.queue, &s, &self.alias) {
                    match action {
                        queue::Action::Command(c) => self.submit(c),
                        queue::Action::Cancel(key) => self.dialog = Some(Dialog::Cancel(key)),
                    }
                }
                ui.allocate_rect(area, egui::Sense::hover());
            });
        self.dialog(ui.ctx());
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(150));
    }
}
impl Window {
    fn submit(&mut self, c: Command) {
        if let Err(error) = self.handle.send(c) {
            self.error = Some(error.to_string());
        }
    }
    fn refresh(&mut self, connected: bool) {
        self.submit(Command::Browse(false, self.local.path.clone()));
        if connected {
            self.submit(Command::Browse(true, self.remote.path.clone()));
        }
    }
    fn action(&mut self, remote: bool, a: Action, s: &Snapshot) {
        match a {
            Action::RefreshBoth => self.refresh(s.connected),
            Action::Connect => self.submit(Command::Connect),
            Action::Browse(path) => self.submit(Command::Browse(remote, path)),
            Action::Create => {
                let source = if remote { &s.remote } else { &s.local };
                self.dialog = Some(Dialog::Create(remote, source.path.clone(), String::new()));
            }
            Action::Rename(e) => self.dialog = Some(Dialog::Rename(remote, e.full_path, e.name)),
            Action::Delete(e) => self.dialog = Some(Dialog::Delete(remote, e)),
            Action::Transfer => {
                let pane = if remote { &self.remote } else { &self.local };
                let (source, target) = if remote { (&s.remote, &s.local) } else { (&s.local, &s.remote) };
                let direction = if remote { Direction::Download } else { Direction::Upload };
                let records = source
                    .entries
                    .iter()
                    .filter(|e| pane.selection.contains(&e.full_path))
                    .map(|e| Record::new(direction, e.full_path.clone(), target.path.clone(), self.policy))
                    .collect();
                self.dialog = Some(Dialog::Transfer(records));
            }
        }
    }
    fn dialog(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.dialog else { return };
        let (yes, no) = operation_prompt(ctx, d, &mut self.policy);
        if yes {
            let d = self.dialog.take().unwrap();
            match d {
                Dialog::Transfer(mut r) => {
                    for r in &mut r {
                        r.policy = self.policy;
                    }
                    self.submit(Command::Add(r));
                }
                Dialog::Create(a, b, c) => self.submit(Command::Create(a, b, c)),
                Dialog::Rename(a, b, c) => self.submit(Command::Rename(a, b, c)),
                Dialog::Delete(a, e) => {
                    self.submit(Command::Delete(a, e.full_path, e.entry_type < 4))
                }
                Dialog::Cancel(k) => self.submit(Command::Cancel(k)),
            }
        } else if no {
            self.dialog = None;
        }
    }
}
fn operation_prompt(ctx: &egui::Context, d: &mut Dialog, policy: &mut i32) -> (bool, bool) {
    let mut yes = false;
    let mut no = false;
    let response = egui::Modal::new(egui::Id::new("file-operation"))
        .frame(controls::dialog_frame())
        .show(ctx, |ui| {
            ui.set_width(theme::FILES_DIALOG_WIDTH);
            let text = &t().features;
            let title = match d {
                Dialog::Transfer(r) => {
                    if r.first().is_some_and(|r| r.direction == Direction::Upload) {
                        text.transfer_send_files
                    } else {
                        text.transfer_receive_files
                    }
                }
                Dialog::Create(..) => text.transfer_new_folder,
                Dialog::Rename(..) => text.transfer_rename,
                Dialog::Delete(..) => text.transfer_delete_title,
                Dialog::Cancel(..) => text.transfer_cancel_title,
            };
            no = crate::ui::controls::dialog_header(
                ui,
                title,
                match d {
                    Dialog::Create(..) | Dialog::Rename(..) => controls::DialogIcon::Edit,
                    Dialog::Cancel(..) | Dialog::Delete(..) => controls::DialogIcon::Warning,
                    Dialog::Transfer(..) => controls::DialogIcon::Files,
                },
                true,
            );
            match d {
                Dialog::Transfer(records) => {
                    ui.label((text.transfer_items)(records.len()));
                    egui::ScrollArea::vertical()
                        .id_salt("file-transfer-confirm-items")
                        .max_height(120.)
                        .show(ui, |ui| {
                            for record in records.iter() {
                                ui.add(egui::Label::new(&record.source).truncate());
                            }
                        });
                    if let Some(r) = records.first() {
                        ui.label((text.transfer_destination)(&r.destination));
                    }
                    ui.add_space(12.);
                    egui::ComboBox::from_id_salt("file-conflict")
                        .selected_text(match *policy {
                            1 => text.transfer_conflict_overwrite,
                            3 => text.transfer_conflict_skip,
                            _ => text.transfer_conflict_keep_both,
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(policy, 2, text.transfer_conflict_keep_both);
                            ui.selectable_value(policy, 1, text.transfer_conflict_overwrite);
                            ui.selectable_value(policy, 3, text.transfer_conflict_skip);
                        });
                }
                Dialog::Create(_, path, name) | Dialog::Rename(_, path, name) => {
                    ui.label(path.as_str());
                    ui.add_sized(
                        [ui.available_width(), theme::CONTROL_HEIGHT],
                        controls::singleline(name, theme::CONTROL_HEIGHT),
                    );
                }
                Dialog::Delete(remote, e) => {
                    ui.label((text.transfer_side_path)(
                        if *remote { text.transfer_remote } else { text.transfer_local },
                        &e.full_path,
                    ));
                    ui.label(if e.entry_type < 4 {
                        text.transfer_delete_folder_body
                    } else {
                        text.transfer_delete_file_body
                    });
                }
                Dialog::Cancel(_) => {
                    ui.label(text.transfer_cancel_keeps_completed);
                }
            }
            let (accept, dismiss) = crate::ui::controls::dialog_actions(
                ui,
                Some(
                    crate::ui::controls::DialogAction::new(text.transfer_confirm)
                        .danger(matches!(d, Dialog::Delete(..))),
                ),
                Some(t().common.cancel),
            );
            yes = accept;
            no |= dismiss;
        });
    (yes, no || response.should_close())
}

fn size(n: u64) -> String {
    if n >= 1 << 30 {
        format!("{:.1} GiB", n as f64 / (1u64 << 30) as f64)
    } else if n >= 1 << 20 {
        format!("{:.1} MiB", n as f64 / (1u64 << 20) as f64)
    } else if n >= 1024 {
        format!("{:.1} KiB", n as f64 / 1024.)
    } else {
        format!("{n} B")
    }
}
