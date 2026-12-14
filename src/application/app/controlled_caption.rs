//! Visible remote-access indicator, driven by the actual host session.
use crate::features::host::Status;
use crate::i18n::t;
use crate::ui::{controls, theme};
use egui::{Align, Color32, Layout, RichText, vec2};

struct Caption {
    title: &'static str,
    source: String,
    duration: String,
}

fn caption(
    status: &Status,
    devices: Option<&crate::account::api::DeviceList>,
    catalog: Option<&super::catalog::Catalog>,
) -> Option<Caption> {
    let text = &t().app;
    let connections = status.participants();
    let controller = connections.iter().find(|c| Some(c.participant) == status.controller);
    let connection = controller.or_else(|| connections.first())?;
    let seconds = connections.iter().filter_map(|c| c.elapsed_seconds).max();
    let title = if connection.observation_lost {
        text.confirming_host
    } else if status.connected {
        if controller.is_some() { text.being_controlled } else { text.being_accessed }
    } else if status.session_active && seconds.is_some() {
        text.connection_lost
    } else {
        return None;
    };
    let device = clean_name(&connection.device_name);
    let who = name(&connection.device_id, &connection.nickname, devices, catalog);
    let mut parts = Vec::new();
    if connections.len() > 1 {
        parts.push((text.several_accessing)(connections.len()));
    }
    if let Some(relation) = Relation::of(&connection.relation, connection.assistance) {
        parts.push(relation.label().into());
    }
    if !device.is_empty() && device != who {
        parts.push(device);
    }
    parts.push(who);
    let duration = match seconds {
        Some(s) if connection.observation_lost => (text.previously_connected_for)(&duration(s)),
        Some(s) => format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60),
        None => text.connected.into(),
    };
    Some(Caption { title, source: parts.join(" · "), duration })
}

pub(super) fn banner(
    ui: &mut egui::Ui,
    status: &Status,
    devices: Option<&crate::account::api::DeviceList>,
    catalog: Option<&super::catalog::Catalog>,
) -> Option<ParticipantAction> {
    let info = caption(status, devices, catalog)?;
    let text = &t().app;
    let color = if status.connected { theme::CONTROLLED_BG } else { theme::DANGER_FILL };
    let mut action = None;
    egui::Panel::top("host-session")
        .resizable(false)
        .exact_size(80.0)
        .frame(egui::Frame::new().fill(color).inner_margin(egui::Margin::symmetric(24, 12)))
        .show(ui, |ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let connections = status.participants();
                if status.session_active && connections.iter().any(|c| c.disconnectable()) {
                    let label =
                        if connections.len() > 1 { text.disconnect_all } else { text.disconnect_remote };
                    let stop = egui::Button::new(RichText::new(label).strong().color(color))
                        .fill(Color32::WHITE)
                        .min_size(vec2(112.0, 36.0));
                    if ui.add(stop).clicked() {
                        let sessions = connections
                            .iter()
                            .filter(|c| c.disconnectable())
                            .map(|c| c.session_id.clone())
                            .collect();
                        action = Some(ParticipantAction::Disconnect(sessions));
                    }
                    let list = ui.add(
                        egui::Button::new(
                            RichText::new(t().center.current_connections).color(Color32::WHITE),
                        )
                        .fill(Color32::TRANSPARENT)
                        .stroke(egui::Stroke::new(1.0, Color32::from_white_alpha(150)))
                        .min_size(vec2(96.0, 36.0)),
                    );
                    egui::Popup::from_toggle_button_response(&list)
                        .gap(24.0)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                        .show(|ui| {
                            ui.set_width(800.0);
                            let rows = participants(status, devices, catalog);
                            let selected = egui::ScrollArea::vertical()
                                .max_height(380.0)
                                .show(ui, |ui| participants_list(ui, &rows))
                                .inner;
                            if let Some(selected) = selected {
                                action = Some(selected);
                                ui.close();
                            }
                        });
                }
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(info.title)
                                .size(theme::DIALOG_TITLE)
                                .strong()
                                .color(Color32::WHITE),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(info.duration).size(theme::DIALOG_HEADING).color(Color32::WHITE),
                        );
                    });
                    ui.add(egui::Label::new(RichText::new(&info.source).color(Color32::WHITE)).truncate())
                        .on_hover_text(info.source);
                });
            });
        });
    action
}

/// A remote participant's name.
fn name(
    device_id: &str,
    nickname: &str,
    devices: Option<&crate::account::api::DeviceList>,
    catalog: Option<&super::catalog::Catalog>,
) -> String {
    // Prefer the server participant matching this session's controller,
    // never the first participant or another device with the same alias.
    let participant =
        devices.and_then(|l| l.current_device.participants_info.iter().find(|p| p.device_id == device_id));
    [
        participant.map(|p| p.nickname.as_str()),
        Some(nickname),
        catalog.and_then(|c| {
            c.groups.entries().find(|(_, d)| d.device_id == device_id).map(|(_, d)| d.alias.as_str())
        }),
    ]
    .into_iter()
    .flatten()
    .map(clean_name)
    .find(|s| !s.is_empty())
    .unwrap_or_else(|| {
        if device_id.is_empty() {
            t().app.remote_device.into()
        } else {
            let start = device_id.char_indices().rev().nth(5).map_or(0, |(i, _)| i);
            (t().app.device_short)(&device_id[start..])
        }
    })
}

/// How the participant relates to this host's account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Relation {
    Own,
    Friend,
    Trusted,
    Visitor,
    /// Someone this device's user let take control while sharing.
    Share,
}

impl Relation {
    fn of(relation: &str, assistance: bool) -> Option<Self> {
        match relation {
            "own" => Some(Self::Own),
            "friend" => Some(Self::Friend),
            "trusted" => Some(Self::Trusted),
            "share" => Some(Self::Share),
            "assist" => Some(Self::Visitor),
            _ if assistance => Some(Self::Visitor),
            _ => None,
        }
    }

    pub(super) fn label(self) -> &'static str {
        let text = &t().app;
        match self {
            Self::Own => text.relation_own,
            Self::Friend => text.relation_friend,
            Self::Trusted => text.relation_trusted,
            Self::Visitor => text.relation_visitor,
            Self::Share => text.relation_share,
        }
    }

    fn color(self) -> egui::Color32 {
        match self {
            Self::Friend => theme::green_color(),
            Self::Visitor | Self::Share => theme::amber_color(),
            Self::Own | Self::Trusted => theme::accent_color(),
        }
    }
}

/// One connected participant in the host GUI.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Participant {
    pub session_id: String,
    pub name: String,
    pub device_name: String,
    /// The participant's device ID, for display.
    pub device_id: String,
    pub relation: Option<Relation>,
    pub duration: String,
    /// The session can be ended now.
    pub disconnectable: bool,
    /// The host owner withdrew keyboard and mouse control.
    pub control_blocked: bool,
    pub controlling: bool,
    /// A visitor this host could trust from now on: its device ID and key.
    pub trust: Option<(String, String)>,
}

/// What the host owner chose for one participant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ParticipantAction {
    Disconnect(Vec<String>),
    /// Withdraw (`true`) or restore (`false`) keyboard and mouse control.
    BlockControl(String, bool),
    /// Trust a visitor's device from now on: its device ID, key and name.
    Trust {
        device_id: String,
        public_key: String,
        name: String,
    },
}

pub(super) fn participants(
    status: &Status,
    devices: Option<&crate::account::api::DeviceList>,
    catalog: Option<&super::catalog::Catalog>,
) -> Vec<Participant> {
    status
        .participants()
        .iter()
        .map(|c| Participant {
            session_id: c.session_id.clone(),
            name: name(&c.device_id, &c.nickname, devices, catalog),
            device_name: clean_name(&c.device_name),
            device_id: if c.device_id.is_empty() {
                crate::account::api::key_id_text(&c.public_key)
            } else {
                crate::account::api::device_id_text(&c.device_id)
            },
            relation: Relation::of(&c.relation, c.assistance),
            duration: if c.observation_lost {
                t().app.confirming_status.into()
            } else {
                c.elapsed_seconds
                    .map(|s| (t().app.connected_for)(&duration(s)))
                    .unwrap_or_else(|| t().app.connecting.into())
            },
            disconnectable: status.session_active && c.disconnectable(),
            control_blocked: c.control_blocked,
            controlling: status.controller == Some(c.participant),
            trust: (status.session_active
                && c.disconnectable()
                && (c.relation == "assist" || (c.assistance && c.relation.is_empty())))
            .then(|| crate::transport::direct::store::device_id_of(&c.public_key))
            .flatten()
            .map(|id| (id, c.public_key.clone())),
        })
        .collect()
}

/// Every participant with its own disconnect and block-control buttons.
pub(super) fn participants_list(
    ui: &mut egui::Ui,
    participants: &[Participant],
) -> Option<ParticipantAction> {
    let mut ended = None;
    let text = &t().app;
    for participant in participants {
        ui.push_id(("participant", &participant.session_id), |ui| {
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), theme::CONTROL_HEIGHT),
                egui::Sense::hover(),
            );
            let mut row = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
            );
            if row
                .add_enabled(participant.disconnectable, controls::secondary(t().common.disconnect))
                .clicked()
            {
                ended = Some(ParticipantAction::Disconnect(vec![participant.session_id.clone()]));
            }
            let label = if participant.control_blocked { text.allow_control } else { text.block_control };
            if row.add_enabled(participant.disconnectable, controls::secondary(label)).clicked() {
                ended = Some(ParticipantAction::BlockControl(
                    participant.session_id.clone(),
                    !participant.control_blocked,
                ));
            }
            if let Some((device_id, public_key)) = &participant.trust
                && row.add(controls::secondary(text.trust)).clicked()
            {
                ended = Some(ParticipantAction::Trust {
                    device_id: device_id.clone(),
                    public_key: public_key.clone(),
                    name: if participant.device_name.is_empty() {
                        participant.name.clone()
                    } else {
                        participant.device_name.clone()
                    },
                });
            }
            row.label(
                egui::RichText::new(&participant.duration).size(theme::SMALL).color(theme::muted_color()),
            );
            row.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                if let Some(relation) = participant.relation {
                    controls::chip(ui, relation.label(), relation.color());
                }
                if participant.controlling {
                    controls::chip(ui, t().viewer.status_in_control, theme::green_color());
                }
                ui.add(
                    egui::Label::new(egui::RichText::new(&participant.name).color(theme::text_color()))
                        .truncate(),
                );
                let device = if participant.device_name.is_empty() {
                    format!("ID {}", participant.device_id)
                } else {
                    format!("{} · ID {}", participant.device_name, participant.device_id)
                };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(device).size(theme::SMALL).color(theme::muted_color()),
                    )
                    .truncate(),
                );
            });
        });
    }
    ended
}

fn clean_name(name: &str) -> String {
    name.chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(64)
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(super) fn duration(seconds: u64) -> String {
    if seconds >= 3600 {
        format!("{}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)
    } else {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(connections: &[(&str, &str, &str, Option<u64>)]) -> Status {
        let mut status = Status {
            connected: true,
            session_active: true,
            ..Default::default()
        };
        for (session, nickname, relation, seconds) in connections {
            status.connections.push(Default::default());
            let connection = status.connections.last_mut().unwrap();
            connection.session_id = (*session).into();
            connection.device_id = format!("device-{session}-123456");
            connection.nickname = (*nickname).into();
            connection.relation = (*relation).into();
            connection.device_name = "办公室电脑".into();
            connection.elapsed_seconds = *seconds;
        }
        status.connection = status.connections.first().cloned();
        status
    }

    #[test]
    fn each_participant_has_its_own_row() {
        let mut status = status(&[
            ("s1", "Alice", "own", Some(65)),
            ("s2", "", "friend", Some(3700)),
            ("", "Carol", "assist", None),
        ]);
        let rows = participants(&status, None, None);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].name, "Alice");
        assert_eq!(rows[0].relation, Some(Relation::Own));
        assert_eq!(rows[0].duration, "已连接 01:05");
        assert!(rows[0].disconnectable);
        // Without a nickname, the device id.
        assert_eq!(rows[1].name, "设备 123456");
        assert_eq!(rows[1].relation, Some(Relation::Friend));
        assert_eq!(rows[1].duration, "已连接 1:01:40");
        // No server session yet: nothing to end.
        assert!(!rows[2].disconnectable);
        assert_eq!(rows[2].relation, Some(Relation::Visitor));
        status.session_active = false;
        assert!(participants(&status, None, None).iter().all(|r| !r.disconnectable));
        assert_eq!(Relation::of("", true), Some(Relation::Visitor));
        assert_eq!(Relation::of("trusted", false), Some(Relation::Trusted));
        assert_eq!(Relation::of("", false), None);
    }

    #[test]
    fn captions_cover_one_or_several_participants() {
        let single = status(&[("s1", "Alice", "friend", Some(5))]);
        let alert = caption(&single, None, None).unwrap();
        assert_eq!(alert.title, t().app.being_accessed);
        assert_eq!(alert.source, "好友 · 办公室电脑 · Alice");
        assert_eq!(alert.duration, "00:00:05");
        let mut several = status(&[
            ("s1", "Alice", "own", Some(5)),
            ("s2", "Bob", "friend", Some(90)),
            ("s3", "Carol", "assist", Some(1)),
        ]);
        several.connections[2].participant = 3;
        several.controller = Some(3);
        let alert = caption(&several, None, None).unwrap();
        assert_eq!(alert.title, t().app.being_controlled);
        assert_eq!(alert.source, "3 台设备已连接 · 访客 · 办公室电脑 · Carol");
        assert_eq!(alert.duration, "00:01:30");
    }

    #[test]
    fn losing_the_resident_does_not_claim_the_session_ended() {
        let mut lost = status(&[("s1", "Alice", "friend", Some(5))]);
        lost.connection.as_mut().unwrap().observation_lost = true;
        lost.connections.clear();
        lost.connected = false;
        lost.session_active = false;
        assert_eq!(caption(&lost, None, None).unwrap().title, t().app.confirming_host);
        assert!(!participants(&lost, None, None)[0].disconnectable);
        assert!(caption(&Status::default(), None, None).is_none());
    }
}
