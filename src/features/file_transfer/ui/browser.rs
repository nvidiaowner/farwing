use super::{Action, FileEntry, Listing, Snapshot, controls, theme};
use crate::features::file_transfer::model::entry;
use crate::i18n::t;
use crate::ui::controls::files::{self, Icon};
use egui::{Align, Key, Layout, Rect, RichText, Ui, UiBuilder, pos2, vec2};
use std::{collections::HashSet, sync::Arc};

#[derive(Default)]
pub(super) struct Pane {
    pub path: String,
    pub selection: HashSet<String>,
    revision: Option<u64>,
    history: Vec<String>,
    history_index: usize,
    history_target: Option<usize>,
    address: String,
    search: String,
    anchor: Option<String>,
    cursor: Option<String>,
    scroll_to: Option<usize>,
    places: Vec<FileEntry>,
    cache: Arc<Vec<FileEntry>>,
    visible: Vec<usize>,
    sort: usize,
    descending: bool,
    dirty: bool,
}

impl Pane {
    pub fn new(path: String, remote: bool) -> Self {
        Self {
            address: address_text(&path).into(),
            path,
            places: if remote { Vec::new() } else { super::super::service::locations().collect() },
            ..Default::default()
        }
    }

    fn sync(&mut self, list: &Listing, remote: bool) {
        if list.path.is_empty() {
            return;
        }
        if self.revision != Some(list.revision) && !list.busy {
            self.revision = Some(list.revision);
            if self.path != list.path {
                self.selection.clear();
                self.cursor = None;
                self.anchor = None;
                self.scroll_to = Some(0);
                self.search.clear();
                self.path.clone_from(&list.path);
                self.address = address_text(&self.path).into();
            }
            let target = self.history_target.take();
            if list.error.is_none() {
                if let Some(index) = target
                    && self.history.get(index) == Some(&list.path)
                {
                    self.history_index = index;
                } else if self.history.get(self.history_index) != Some(&list.path) {
                    self.history.truncate(self.history_index + 1);
                    self.history.push(list.path.clone());
                    self.history_index = self.history.len() - 1;
                }
                if remote && list.path == ":/" {
                    self.places =
                        list.entries.iter().filter(|e| e.entry_type == entry::DIRECTORY).cloned().collect();
                }
            }
        }
        if !Arc::ptr_eq(&self.cache, &list.entries) || self.dirty {
            self.cache = list.entries.clone();
            self.dirty = false;
            let needle = self.search.to_lowercase();
            self.visible = (0..list.entries.len())
                .filter(|&i| needle.is_empty() || list.entries[i].name.to_lowercase().contains(&needle))
                .collect();
            // Local and remote listings are already in folder-first name order.
            if self.sort == 0 && self.descending {
                self.visible.sort_by_cached_key(|&i| {
                    let e = &list.entries[i];
                    (e.entry_type >= entry::FILE, std::cmp::Reverse(e.name.to_lowercase()))
                });
            } else if self.sort != 0 {
                self.visible.sort_by(|&a, &b| {
                    let (a, b) = (&list.entries[a], &list.entries[b]);
                    let order =
                        if self.sort == 1 { a.modified_ns.cmp(&b.modified_ns) } else { a.size.cmp(&b.size) };
                    (a.entry_type >= entry::FILE)
                        .cmp(&(b.entry_type >= entry::FILE))
                        .then(if self.descending { order.reverse() } else { order })
                });
            }
            if !list.busy && !self.selection.is_empty() {
                let visible: HashSet<_> = self.visible.iter().map(|&i| &list.entries[i].full_path).collect();
                self.selection.retain(|p| visible.contains(p));
            }
        }
    }

    fn select(&mut self, index: usize, list: &Listing, ctrl: bool, shift: bool) {
        let path = list.entries[self.visible[index]].full_path.clone();
        if shift {
            let anchor = self
                .anchor
                .as_ref()
                .and_then(|p| self.visible.iter().position(|&i| &list.entries[i].full_path == p))
                .unwrap_or(index);
            if !ctrl {
                self.selection.clear();
            }
            for i in anchor.min(index)..=anchor.max(index) {
                self.selection.insert(list.entries[self.visible[i]].full_path.clone());
            }
        } else {
            if !ctrl {
                self.selection.clear();
            }
            if ctrl && self.selection.contains(&path) {
                self.selection.remove(&path);
            } else {
                self.selection.insert(path.clone());
            }
            self.anchor = Some(path.clone());
        }
        self.cursor = Some(path);
    }

    fn address_field(
        &mut self,
        ui: &mut Ui,
        id: egui::Id,
        enabled: bool,
        select_all: bool,
    ) -> Option<String> {
        use egui::text::{CCursor, CCursorRange};
        let text = &t().features;
        let width = ui.available_width() - theme::COMPACT_HEIGHT - ui.spacing().item_spacing.x;
        let input = ui.add_sized(
            [width, theme::FILES_NAV_HEIGHT],
            controls::singleline(&mut self.address, theme::FILES_NAV_HEIGHT)
                .id(id)
                .hint_text(text.transfer_address)
                .interactive(enabled)
                .desired_width(width),
        );
        if (input.gained_focus() || select_all)
            && let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), id)
        {
            let end = CCursor::new(self.address.chars().count());
            state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(0), end)));
            state.store(ui.ctx(), id);
        }
        let current = if self.path == ":/" { text.transfer_this_pc } else { &self.path };
        let input = input.on_hover_text(format!("{} · Ctrl+L\n{current}", text.transfer_address));
        if input.lost_focus() {
            let path = entered_path(&self.address);
            if enabled && ui.input(|i| i.key_pressed(Key::Enter)) && !path.is_empty() {
                return Some(path);
            }
            self.address = address_text(&self.path).into();
        }
        None
    }

    fn rows(&mut self, ui: &mut Ui, body: Rect, list: &Listing, nav_enabled: bool) -> Option<Action> {
        let mut action = None;
        ui.scope_builder(UiBuilder::new().max_rect(body), |ui| {
            ui.spacing_mut().item_spacing.y = 0.;
            let mut scroll = egui::ScrollArea::vertical()
                .id_salt("entries")
                .max_height(body.height())
                .auto_shrink([false, false]);
            if let Some(index) = self.scroll_to.take() {
                scroll = scroll.vertical_scroll_offset(index as f32 * theme::FILES_ROW_HEIGHT);
            }
            scroll.show_rows(ui, theme::FILES_ROW_HEIGHT, self.visible.len(), |ui, range| {
                for index in range {
                    let e = &list.entries[self.visible[index]];
                    let modified = if e.modified_ns == 0 {
                        "—".into()
                    } else {
                        chrono::DateTime::from_timestamp((e.modified_ns / 1_000_000_000) as i64, 0)
                            .map(|v| v.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
                            .unwrap_or_else(|| "—".into())
                    };
                    let selected = self.selection.contains(&e.full_path);
                    let size = if e.entry_type < entry::FILE { "—".into() } else { super::size(e.size) };
                    let response = files::file_row(
                        ui,
                        &display_name(e),
                        &modified,
                        &size,
                        e.entry_type,
                        &e.icon_type,
                        selected,
                    );
                    let check = files::checkbox(ui, response.rect, selected, false);
                    if check.clicked() {
                        self.select(index, list, true, false);
                        check.surrender_focus();
                    } else if response.double_clicked() && e.entry_type < entry::FILE && nav_enabled {
                        action = Some(Action::Browse(e.full_path.clone()));
                    } else if response.clicked() {
                        let m = ui.input(|i| i.modifiers);
                        self.select(index, list, m.ctrl, m.shift);
                        response.surrender_focus();
                    }
                    response.on_hover_text(&e.full_path);
                }
            });
        });
        action
    }
}

pub(super) fn show(
    ui: &mut Ui,
    rect: Rect,
    p: &mut Pane,
    snapshot: &Snapshot,
    remote: bool,
    name: &str,
    active: &mut bool,
    keyboard: bool,
) -> Option<Action> {
    let (list, destination) =
        if remote { (&snapshot.remote, &snapshot.local) } else { (&snapshot.local, &snapshot.remote) };
    p.sync(list, remote);
    crate::ui::controls::observe_notice(
        ui.ctx(),
        ("file-directory", remote),
        t().features.transfer_list_failed,
        crate::ui::controls::DialogIcon::Error,
        list.error.as_deref(),
    );
    let mut action = None;
    if ui.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|v| rect.contains(v))) {
        *active = remote;
    }
    let nav_enabled = (!remote || snapshot.connected) && !list.busy;
    let enabled = nav_enabled && !snapshot.operation_busy && list.error.is_none() && !list.path.is_empty();
    let text = &t().features;
    let mut pane = ui.new_child(UiBuilder::new().id_salt(remote).max_rect(rect));
    pane.set_clip_rect(rect.intersect(ui.clip_rect()));
    let ui = &mut pane;
    let inner = rect.shrink2(vec2(10., 0.));
    let row =
        |y: f32, h: f32| Rect::from_min_size(pos2(inner.left(), inner.top() + y), vec2(inner.width(), h));
    let left = Layout::left_to_right(Align::Center);
    let right = Layout::right_to_left(Align::Center);
    let header = UiBuilder::new().max_rect(row(0., 52.)).layout(if remote { left } else { right });
    ui.scope_builder(header, |ui| {
        let label = if remote {
            format!("← {}", text.transfer_download)
        } else {
            format!("{} →", text.transfer_upload)
        };
        let target_open = !destination.busy && destination.error.is_none() && !destination.path.is_empty();
        let send = enabled
            && snapshot.connected
            && !p.selection.is_empty()
            && target_open
            && destination.path != ":/";
        let button =
            ui.add_enabled(send, controls::primary(&label).min_size(vec2(96., theme::CONTROL_HEIGHT)));
        if button.clicked() {
            action = Some(Action::Transfer);
        } else if !target_open {
            button.on_disabled_hover_text(text.transfer_destination_unavailable);
        } else if destination.path == ":/" {
            button.on_disabled_hover_text(text.transfer_destination_not_open);
        }
        ui.with_layout(if remote { right } else { left }, |ui| {
            let side = if remote { text.transfer_remote } else { text.transfer_local };
            let color = if remote { theme::accent_color() } else { theme::muted_color() };
            controls::chip(ui, side, color);
            if remote {
                let (status, color) = if snapshot.connected {
                    (text.transfer_connected, theme::green_color())
                } else if snapshot.connecting {
                    (text.transfer_connecting, theme::muted_color())
                } else {
                    (text.transfer_not_connected, theme::amber_color())
                };
                ui.label(RichText::new(status).color(color).size(theme::SMALL));
                if snapshot.connected {
                    if files::icon(ui, Icon::Refresh, text.transfer_refresh_both, true).clicked() {
                        action = Some(Action::RefreshBoth);
                    }
                } else if !snapshot.connecting && ui.button(text.transfer_reconnect).clicked() {
                    action = Some(Action::Connect);
                }
            }
            ui.add(egui::Label::new(RichText::new(name).size(theme::DIALOG_HEADING).strong()).truncate())
                .on_hover_text(name);
        });
    });

    files::panel(ui, Rect::from_min_max(rect.min + vec2(0., 54.), rect.max), *active == remote);
    controls::configure(ui.style_mut(), theme::COMPACT_HEIGHT);
    ui.spacing_mut().item_spacing = vec2(4., 4.);
    let address_id = ui.id().with("address");
    let search_id = ui.id().with("filter");
    let shortcuts = keyboard && *active == remote && !egui::Popup::is_any_open(ui.ctx());
    let select_address =
        shortcuts && nav_enabled && ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, Key::L));
    if select_address {
        ui.memory_mut(|m| m.request_focus(address_id));
    }
    if shortcuts && ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, Key::F)) {
        ui.memory_mut(|m| m.request_focus(search_id));
    }
    // Enter releases TextEdit focus on the same frame. Never also open a selected folder.
    let table_keys = shortcuts
        && !ui.ctx().egui_wants_keyboard_input()
        && !ui.memory(|m| m.had_focus_last_frame(address_id) || m.had_focus_last_frame(search_id));
    let ctx = ui.ctx().clone();
    let pressed = |key| table_keys && ctx.input(|i| i.key_pressed(key));
    let alt = ui.input(|i| i.modifiers.alt);
    let mut history_action = None;
    let nav = row(63., theme::FILES_NAV_HEIGHT);
    let back = if list.error.is_some() && !p.history.is_empty() {
        Some(p.history_index)
    } else {
        p.history_index.checked_sub(1)
    };
    let forward = p.history_index + 1 < p.history.len();
    ui.scope_builder(UiBuilder::new().max_rect(nav).layout(left), |ui| {
        let navigation = |ui: &mut Ui, icon, label: &str, key, available| {
            files::icon(ui, icon, label, nav_enabled && available).clicked()
                || (nav_enabled
                    && available
                    && pressed(key)
                    && (!matches!(key, Key::ArrowLeft | Key::ArrowRight) || alt))
        };
        if navigation(
            ui,
            Icon::Back,
            &format!("{} · Alt+←", text.transfer_history_back),
            Key::ArrowLeft,
            back.is_some(),
        ) {
            history_action = back;
        }
        if navigation(
            ui,
            Icon::Forward,
            &format!("{} · Alt+→", text.transfer_history_forward),
            Key::ArrowRight,
            forward,
        ) {
            history_action = Some(p.history_index + 1);
        }
        if navigation(
            ui,
            Icon::Up,
            &format!("{} · Backspace", text.transfer_parent_folder),
            Key::Backspace,
            p.path != ":/",
        ) {
            action = Some(Action::Browse(parent(&p.path)));
        }
        if navigation(ui, Icon::Refresh, &format!("{} · F5", t().common.refresh), Key::F5, true) {
            action = Some(Action::Browse(p.path.clone()));
        }
        if let Some(path) = p.address_field(ui, address_id, nav_enabled, select_address) {
            action = Some(Action::Browse(path));
        }
        let places = files::icon(ui, Icon::Collapse, text.transfer_places, nav_enabled);
        egui::Popup::from_toggle_button_response(&places).align(egui::RectAlign::BOTTOM_END).show(|ui| {
            ui.set_width(320.);
            egui::ScrollArea::vertical().max_height(360.).show(ui, |ui| {
                if ui.selectable_label(p.path == ":/", text.transfer_this_pc).clicked() {
                    action = Some(Action::Browse(":/".into()));
                }
                for place in &p.places {
                    let path = &place.full_path;
                    if ui
                        .selectable_label(p.path == *path, display_name(place).as_ref())
                        .on_hover_text(path)
                        .clicked()
                    {
                        action = Some(Action::Browse(path.clone()));
                    }
                }
                let mut recent =
                    p.history.iter().enumerate().rev().filter(|(_, path)| *path != ":/").peekable();
                if recent.peek().is_some() {
                    ui.separator();
                }
                for (i, path) in recent.take(8) {
                    let button = egui::Button::selectable(i == p.history_index, path).truncate();
                    if ui.add(button).on_hover_text(path).clicked() {
                        history_action = Some(i);
                    }
                }
            });
        });
    });

    let one = if p.selection.is_empty() {
        None
    } else {
        list.entries.iter().find(|e| p.selection.contains(&e.full_path))
    };
    let single = enabled && p.selection.len() == 1 && one.is_some_and(|e| e.entry_type != entry::DRIVE);
    ui.scope_builder(UiBuilder::new().max_rect(row(100., 30.)).layout(left), |ui| {
        ui.spacing_mut().item_spacing.x = 12.;
        if ui.add_enabled(enabled && p.path != ":/", egui::Button::new(text.transfer_new_folder)).clicked() {
            action = Some(Action::Create);
        }
        if ui.add_enabled(single, egui::Button::new(text.transfer_rename).frame(false)).clicked() {
            action = one.cloned().map(Action::Rename);
        }
        if ui.add_enabled(single, egui::Button::new(t().common.delete).frame(false)).clicked() {
            action = one.cloned().map(Action::Delete);
        }
        ui.with_layout(right, |ui| {
            let clear = !p.search.is_empty()
                && files::icon(ui, Icon::Close, text.transfer_close_filter, true).clicked();
            let response = ui.add_sized(
                [ui.available_width().min(210.), theme::COMPACT_HEIGHT],
                controls::singleline(&mut p.search, theme::COMPACT_HEIGHT)
                    .id(search_id)
                    .hint_text(text.transfer_filter_hint),
            );
            p.dirty |= response.changed();
            if clear || (response.lost_focus() && ui.input(|i| i.key_pressed(Key::Escape))) {
                p.search.clear();
                p.dirty = true;
            }
            response.on_hover_text(format!("{} · Ctrl+F", text.transfer_filter_files));
        });
    });
    let table = Rect::from_min_max(
        row(theme::FILES_BROWSER_HEADER, 0.).min,
        pos2(inner.right(), inner.bottom() - 28.),
    );
    let header = Rect::from_min_size(table.min + vec2(1., 1.), vec2(table.width() - 2., 30.));
    ui.painter().rect_filled(header, theme::CONTROL_RADIUS, theme::bg_color());
    ui.visuals_mut().widgets.inactive.bg_stroke.color = theme::window_border_color();
    let all = !p.visible.is_empty() && p.selection.len() == p.visible.len();
    let check = files::checkbox(ui, header, all, !all && !p.selection.is_empty());
    if check.clicked() && all {
        p.selection.clear();
    } else if check.clicked() || (table_keys && ui.input(|i| i.modifiers.ctrl && i.key_pressed(Key::A))) {
        p.selection = p.visible.iter().map(|&i| list.entries[i].full_path.clone()).collect();
    }
    for (index, col) in files::file_columns(header).iter().enumerate() {
        let label = match index {
            0 => t().features.transfer_column_name,
            1 => t().features.transfer_column_modified,
            _ => t().features.transfer_column_size,
        };
        let label = if p.sort == index {
            format!("{label} {}", if p.descending { "↓" } else { "↑" })
        } else {
            label.into()
        };
        if files::table_heading(ui, *col, &label, index == 2).clicked() {
            if p.sort == index {
                p.descending = !p.descending;
            } else {
                p.sort = index;
                p.descending = false;
            }
            p.dirty = true;
        }
    }
    ui.painter().line_segment(
        [header.left_bottom(), header.right_bottom()],
        egui::Stroke::new(1., theme::line_color()),
    );
    let body = Rect::from_min_max(header.left_bottom() + vec2(1., 2.), table.max - vec2(2., 2.));
    if table_keys {
        if let Some(e) = one {
            if nav_enabled && pressed(Key::Enter) && e.entry_type < entry::FILE {
                action = Some(Action::Browse(e.full_path.clone()));
            } else if single && pressed(Key::F2) {
                action = Some(Action::Rename(e.clone()));
            } else if single && pressed(Key::Delete) {
                action = Some(Action::Delete(e.clone()));
            }
        }
        if !p.visible.is_empty() {
            let current = || {
                p.cursor
                    .as_ref()
                    .and_then(|path| p.visible.iter().position(|&n| &list.entries[n].full_path == path))
            };
            let next = ui.input(|i| {
                if i.key_pressed(Key::Home) {
                    Some(0)
                } else if i.key_pressed(Key::End) {
                    Some(p.visible.len() - 1)
                } else if i.key_pressed(Key::ArrowDown) {
                    Some(current().map_or(0, |n| (n + 1).min(p.visible.len() - 1)))
                } else if i.key_pressed(Key::ArrowUp) {
                    Some(current().unwrap_or(0).saturating_sub(1))
                } else {
                    None
                }
            });
            if let Some(next) = next {
                p.select(next, list, false, ui.input(|i| i.modifiers.shift));
                p.scroll_to = Some(next);
            }
        }
    }
    action = p.rows(ui, body, list, nav_enabled).or(action);
    if remote && !snapshot.connected && list.path.is_empty() {
        files::empty(
            ui,
            body,
            if snapshot.connecting { text.transfer_connecting } else { text.transfer_not_connected },
        );
    } else if list.busy {
        files::empty(ui, body, text.transfer_reading);
    } else if list.error.is_some() {
        files::empty(ui, body, t().features.transfer_cannot_read_folder);
    } else if p.visible.is_empty() {
        files::empty(
            ui,
            body,
            if p.search.is_empty() {
                t().features.transfer_folder_empty
            } else {
                t().features.transfer_no_matches
            },
        );
    }
    let footer = Rect::from_min_max(pos2(inner.left(), inner.bottom() - 24.), inner.max);
    let status = if p.selection.is_empty() {
        (t().features.transfer_items)(p.visible.len())
    } else {
        (t().features.transfer_items_selected)(p.visible.len(), p.selection.len())
    };
    files::text(ui, footer, &status, theme::muted_color(), false);
    if let Some(index) = history_action {
        action = Some(Action::Browse(p.history[index].clone()));
    }
    if let Some(Action::Browse(path)) = &action {
        p.history_target = history_action;
        if p.path != *path {
            p.selection.clear();
            p.cursor = None;
            p.anchor = None;
            p.scroll_to = Some(0);
            p.search.clear();
            p.path.clone_from(path);
        }
        p.address = address_text(path).into();
    }
    action
}

fn parent(path: &str) -> String {
    if path == ":/" || path == "/" {
        return ":/".into();
    }
    let path = path.trim_end_matches(['\\', '/']);
    match path.rfind(['\\', '/']) {
        Some(0) if path.starts_with('/') => "/".into(),
        Some(i) if i == 2 && path.as_bytes().get(1) == Some(&b':') => path[..=i].into(),
        Some(i) if i > 1 => path[..i].into(),
        _ => ":/".into(),
    }
}

fn address_text(path: &str) -> &str {
    if path == ":/" { "" } else { path }
}

fn entered_path(address: &str) -> String {
    let path = address.trim().trim_matches('"');
    if path.len() == 2 && path.as_bytes()[0].is_ascii_alphabetic() && path.ends_with(':') {
        format!("{path}\\")
    } else {
        path.to_owned()
    }
}

#[test]
fn entering_a_remote_path_does_not_open_the_selected_folder() {
    use egui::{Event, Modifiers};
    let ctx = egui::Context::default();
    ctx.set_fonts(crate::ui::fonts::definitions());
    let mut s = Snapshot { connected: true, ..Default::default() };
    s.remote.path = "D:\\".into();
    s.remote.entries = Arc::new(vec![FileEntry {
        entry_type: entry::DIRECTORY,
        full_path: "D:\\old".into(),
        name: "old".into(),
        ..Default::default()
    }]);
    let mut pane = Pane::new(s.remote.path.clone(), true);
    pane.selection.insert("D:\\old".into());
    let mut active = true;
    let mut frame = |events| {
        let mut action = None;
        let input = egui::RawInput { events, ..Default::default() };
        let mut output = ctx.run_ui(input, |ui| {
            let rect = Rect::from_min_size(pos2(0., 0.), vec2(550., 430.));
            action = show(ui, rect, &mut pane, &s, true, "remote", &mut active, true);
        });
        output.textures_delta.clear();
        action
    };
    let key =
        |key, modifiers| Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers };
    frame(vec![]);
    frame(vec![key(Key::L, Modifiers::CTRL)]);
    frame(vec![Event::Paste(r#""E:\项目 资料""#.into())]);
    let Some(Action::Browse(path)) = frame(vec![key(Key::Enter, Modifiers::NONE)]) else {
        panic!("expected navigation");
    };
    assert_eq!(path, r"E:\项目 资料");
}

/// An entry's name in this side's language: drives and the common
/// locations of a listing's root are named here (a host sends its own
/// language's names).
fn display_name(e: &FileEntry) -> std::borrow::Cow<'_, str> {
    let names = &t().system;
    let location = match e.icon_type.as_str() {
        "document" => names.location_documents,
        "desktop" => names.location_desktop,
        "picture" => names.location_pictures,
        "video" => names.location_videos,
        "music" => names.location_music,
        "download" => names.location_downloads,
        _ => "",
    };
    match e.entry_type {
        entry::DRIVE => format!("{} {}", names.local_disk, e.name).into(),
        entry::DIRECTORY if !location.is_empty() => location.into(),
        _ => e.name.as_str().into(),
    }
}
