//! The "我的设备" tab: this account's computers, then this device and the
//! account's other logins. Selection and actions always use device IDs.
use super::device_list::{self, Order, StateFilter, Tile};
use super::*;

/// Search, filter and order of one device list.
#[derive(Default)]
pub(super) struct TabState {
    pub search: String,
    pub filter: StateFilter,
    pub order: Order,
}

#[derive(Default)]
pub(super) struct ListUi {
    pub mine: TabState,
    pub shared: TabState,
    pub nearby: String,
    pub recent: String,
    /// The section with this device and the account's other logins.
    others_open: bool,
}

pub(super) enum DeviceAction {
    Details,
    Connect { view_only: bool },
    Audio,
    Camera,
    Tool(DeviceTool),
}

impl DeviceCenterApp {
    pub(super) fn device_action(&mut self, id: String, action: DeviceAction) {
        let mut options = self.media;
        match action {
            DeviceAction::Details => return self.open_details(id),
            DeviceAction::Tool(tool) => return self.open_tool(&id, tool),
            DeviceAction::Connect { view_only } => {
                options.view_only = view_only;
                options.audio_only = false;
            }
            DeviceAction::Audio => {
                options.view_only = true;
                options.audio_only = true;
            }
            DeviceAction::Camera => options.camera_only = true,
        }
        self.selected_device_id = Some(id.clone());
        if self.logout_pending || self.mutation_pending {
            return;
        }
        let Some(device) = self.device_by_id(&id) else {
            self.status = StatusMessage::warning(t().app.no_device_selected);
            return;
        };
        if !options.camera_only && !self.is_viewing_target(&id) {
            self.status = StatusMessage::warning(t().app.device_not_viewable);
            return;
        }
        if let Err(message) = self.connection_issue(device) {
            self.status = StatusMessage::warning(message);
            return;
        }
        self.spawn_viewer(display_alias(device).to_owned(), viewing::Target::Device(id), options);
    }

    /// The account's devices that are not offered for connecting: this
    /// device, phones and tablets. Their details rename or remove them.
    fn other_devices(&self) -> Vec<(DeviceInfo, bool)> {
        let Some(catalog) = &self.catalog else {
            return Vec::new();
        };
        let mut devices: Vec<_> = catalog
            .groups
            .entries()
            .filter(|(_, d)| !self.show_in_watching_list(d))
            .map(|(_, d)| (d.clone(), d.device_id == catalog.groups.current_device_id))
            .collect();
        // This device first, then by name.
        devices.sort_by(|(a, a_current), (b, b_current)| b_current.cmp(a_current).then_with(|| a.list_order(b)));
        devices
    }

    /// The "我的设备" tab of the device page: this account's computers.
    pub(super) fn own_devices_tab(&mut self, ui: &mut egui::Ui) {
        let text = &t().center;
        self.alert(ui);
        crate::ui::controls::observe_notice(
            ui.ctx(),
            "catalog-error",
            text.device_list_not_updated,
            crate::ui::controls::DialogIcon::Warning,
            self.catalog_error.as_deref(),
        );
        let Some(list) = &self.devices else {
            match self.blocker() {
                Some(blocker) => self.blocked_state(ui, blocker),
                None => device_list::empty(ui, text.loading_devices),
            }
            return;
        };
        let mut rows: Vec<_> = list.devices.iter()
            .filter(|device| self.show_in_watching_list(device))
            .collect();
        {
            let state = &mut self.center_ui.device_list.mine;
            device_list::toolbar(ui, &mut state.search, |ui| {
                Order::combo(ui, "mine-order", &mut state.order);
                StateFilter::combo(ui, "mine-filter", &mut state.filter, &rows);
            });
        }
        let count = rows.len();
        let state = &self.center_ui.device_list.mine;
        let query = state.search.trim().to_lowercase();
        let (filter, order) = (state.filter, state.order);
        rows.retain(|d| {
            filter.keeps(d)
                && device_list::matches(
                    &query,
                    &[display_alias(d), &d.device_id, &d.platform_label(), &d.version_name],
                )
        });
        rows.sort_by(|a, b| order.compare(a, b));
        let rows: Vec<_> = rows.into_iter().cloned().collect();
        let others = self.other_devices();
        let mut picked = None;
        crate::ui::controls::page_scroll("device-list").show(ui, |ui| {
            if rows.is_empty() {
                device_list::empty(
                    ui,
                    if count == 0 {
                        text.no_computers
                    } else {
                        text.no_matching_devices
                    },
                );
            }
            for device in &rows {
                if let Some(action) = self.account_row(ui, device, false, false) {
                    picked = Some((device.device_id.clone(), action));
                }
            }
            if !others.is_empty() {
                ui.add_space(10.0);
                if let Some(id) = self.other_devices_section(ui, &others) {
                    picked = Some((id, DeviceAction::Details));
                }
            }
        });
        if let Some((id, action)) = picked {
            self.device_action(id, action);
        }
    }

    /// This device and the logins that are not computers to connect to,
    /// folded by default. Returns the device whose details were asked for.
    fn other_devices_section(
        &mut self,
        ui: &mut egui::Ui,
        devices: &[(DeviceInfo, bool)],
    ) -> Option<String> {
        let open = &mut self.center_ui.device_list.others_open;
        let text = &t().center;
        let (rect, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::click());
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        response.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::CollapsingHeader,
                true,
                *open,
                text.this_and_other_devices,
            )
        });
        if response.clicked() {
            *open = !*open;
        }
        let color = if response.hovered() { text_color() } else { muted_color() };
        let c = rect.left_center() + vec2(7.0, 0.0);
        let stroke = Stroke::new(1.5, color);
        let points = if *open {
            vec![c + vec2(-4.0, -2.0), c + vec2(0.0, 2.0), c + vec2(4.0, -2.0)]
        } else {
            vec![c + vec2(-2.0, -4.0), c + vec2(2.0, 0.0), c + vec2(-2.0, 4.0)]
        };
        ui.painter().add(egui::Shape::line(points, stroke));
        let title = ui.painter().text(
            rect.left_center() + vec2(20.0, 0.0),
            egui::Align2::LEFT_CENTER,
            text.this_and_other_devices,
            FontId::proportional(crate::ui::theme::BODY),
            color,
        );
        ui.painter().text(
            title.right_center() + vec2(8.0, 0.0),
            egui::Align2::LEFT_CENTER,
            (text.device_count)(devices.len()),
            FontId::proportional(crate::ui::theme::SMALL),
            muted_color(),
        );
        if !*open {
            return None;
        }
        let mut picked = None;
        for (device, current) in devices {
            let texture = self.center_ui.wallpapers.texture(
                ui.ctx(),
                &device.device_id,
                &device.wallpaper_url,
            );
            let status = self.device_status(device);
            let chips: Vec<(&str, Color32)> = if *current {
                vec![(text.page_this_device, theme::accent_color())]
            } else {
                Vec::new()
            };
            let detail = detail_line(device);
            let mut details = false;
            let clicked = ui
                .push_id(&device.device_id, |ui| {
                    device_list::row(
                        ui,
                        &device_list::Row {
                            title: display_alias(device),
                            tile: Tile::of(texture.as_ref(), device.platform),
                            status: (!*current).then(|| (status.label(), status.color())),
                            chips: &chips,
                            grants: None,
                            detail: &detail,
                            selected: false,
                        },
                        |ui| {
                            details = ui
                                .add(crate::ui::controls::secondary(t().common.details))
                                .clicked();
                        },
                    )
                })
                .inner;
            if clicked || details {
                picked = Some(device.device_id.clone());
            }
        }
        picked
    }
}

/// "ID … · Windows · 0.1.0": the line under a device's name.
pub(super) fn detail_line(device: &DeviceInfo) -> String {
    format!(
        "ID {} · {} · {}",
        crate::account::api::device_id_text(&device.device_id),
        device.platform_label(),
        if device.version_name.is_empty() {
            t().center.unknown_version
        } else {
            &device.version_name
        }
    )
}

impl DeviceCenterApp {
    /// A computer from this account or a friend's grant, including the friend card.
    pub(super) fn account_row(
        &mut self,
        ui: &mut egui::Ui,
        device: &DeviceInfo,
        on_lan: bool,
        inset: bool,
    ) -> Option<DeviceAction> {
        let id = &device.device_id;
        let status = self.device_status(device);
        let issue = self.viewer_action_issue(device);
        let texture = self.center_ui.wallpapers.texture(ui.ctx(), id, &device.wallpaper_url);
        let chips = on_lan.then(|| (t().center.on_lan, green_color()));
        let row = device_list::Row {
            title: display_alias(device),
            tile: Tile::of(texture.as_ref(), device.platform),
            status: Some((status.label(), status.color())),
            chips: chips.as_slice(),
            grants: device.is_shared().then_some(&device.granted),
            detail: &detail_line(device),
            selected: self.selected_device_id.as_ref() == Some(id),
        };
        let mut action = None;
        let actions = |ui: &mut egui::Ui| {
            if let Some(view_only) = device_list::connection_buttons(ui, issue.as_deref()) {
                action = Some(DeviceAction::Connect { view_only });
            }
            if !device.is_shared() {
                let audio = ui
                    .add_enabled_ui(issue.is_none(), |ui| {
                        crate::ui::controls::audio_output_button(
                            ui,
                            t().center.audio_only_connect,
                            theme::CONTROL_HEIGHT,
                        )
                    })
                    .inner;
                if audio.clicked() {
                    action = Some(DeviceAction::Audio);
                }
                if let Some(reason) = issue {
                    audio.on_disabled_hover_text(reason);
                }
            }
            if device.platform.is_desktop()
                && let Some(list) = &self.devices
            {
                for tool in [DeviceTool::Ports, DeviceTool::Files] {
                    if (!device.is_shared() || device.granted(tool.capability()))
                        && tool.button(ui, device, &list.current_device.device_id, self.logout_pending, None)
                    {
                        action = Some(DeviceAction::Tool(tool));
                    }
                }
            }
            if ui.add(crate::ui::controls::secondary(t().common.details)).clicked() {
                action = Some(DeviceAction::Details);
            }
        };
        let clicked = ui
            .push_id(id, |ui| {
                if inset {
                    device_list::inset_row(ui, &row, actions)
                } else {
                    device_list::row(ui, &row, actions)
                }
            })
            .inner;
        action.or_else(|| clicked.then_some(DeviceAction::Details))
    }
}
