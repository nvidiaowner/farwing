//! Viewer overlay for the remote terminal.
use crate::features::stream_control::StreamControlHandle;
use crate::i18n::t;
use egui::RichText;
use std::time::Duration;

#[derive(Default)]
pub(crate) struct TerminalUi {
    pub(crate) open: bool,
    input: String,
    focus: bool,
    requested: bool,
}

impl TerminalUi {
    pub(crate) fn show(&mut self, ctx: &egui::Context, control: &StreamControlHandle) {
        if !self.open {
            self.requested = false;
            return;
        }
        let term = control.terminal();
        let supported = control.peer_supports(farwing_protocol::peer::feature::TERMINAL)
            && control
                .granted()
                .is_none_or(|grants| grants.iter().any(|cap| cap == farwing_protocol::caps::CONTROL));
        if !self.requested && supported {
            self.requested = true;
            if term.snapshot().id.is_none() {
                let _ = term.open("", 120, 32);
            }
        }
        let mut open = self.open;
        let mut reopen = false;
        let mut send_line = false;
        let mut close_session = false;
        egui::Window::new(t().viewer.terminal)
            .id(egui::Id::new("farwing-remote-terminal"))
            .open(&mut open)
            .default_size([780.0, 460.0])
            .min_size([480.0, 260.0])
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                let snapshot = term.snapshot();
                ui.horizontal(|ui| {
                    if !supported {
                        ui.label(RichText::new(t().viewer.terminal_unavailable).color(crate::ui::theme::amber_color()));
                    } else if let Some(error) = &snapshot.error {
                        ui.label(RichText::new(error).color(crate::ui::theme::red_color()));
                    } else if let Some(code) = snapshot.exited {
                        ui.label(format!("{} ({code})", t().viewer.terminal_exited));
                    } else if snapshot.opened {
                        ui.label(RichText::new("● 已连接").color(crate::ui::theme::green_color()));
                    } else {
                        ui.spinner();
                        ui.label(t().viewer.terminal_connecting);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if supported
                            && (!snapshot.opened || snapshot.exited.is_some() || snapshot.error.is_some())
                            && ui.button(t().viewer.terminal_reopen).clicked()
                        {
                            reopen = true;
                        }
                        if snapshot.id.is_some()
                            && snapshot.exited.is_none()
                            && ui.button(t().common.close).clicked()
                        {
                            close_session = true;
                        }
                    });
                });
                ui.separator();
                let input_height = 30.0;
                let output_height = (ui.available_height() - input_height).max(80.0);
                let raw = snapshot.output.clone();
                let visible = clean_output(&raw);
                egui::ScrollArea::vertical()
                    .id_salt("terminal-output")
                    .stick_to_bottom(true)
                    .max_height(output_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(visible).monospace().size(13.0),
                            )
                            .wrap()
                            .selectable(true),
                        );
                    });
                ui.separator();
                if supported && snapshot.opened && snapshot.exited.is_none() {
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
        if reopen {
            let _ = term.open("", 120, 32);
        }
        if close_session {
            term.close();
            self.open = false;
            open = false;
        }
        if send_line {
            let line = std::mem::take(&mut self.input);
            if let Err(error) = term.input_line(&line) {
                tracing::warn!(%error, "remote terminal input failed");
            }
        }
        self.open = open;
        ctx.request_repaint_after(Duration::from_millis(80));
    }
}

/// Drops ANSI escape sequences and normalizes line endings for display.
pub(crate) fn clean_output(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => {
                // Skip a CSI sequence (ESC [ ... final) or a two-byte escape.
                match chars.peek() {
                    Some('[') => {
                        chars.next();
                        for next in chars.by_ref() {
                            if ('@'..='~').contains(&next) {
                                break;
                            }
                        }
                    }
                    Some(']') => {
                        chars.next();
                        for next in chars.by_ref() {
                            if next == '\u{7}' {
                                break;
                            }
                            if next == '\u{1b}' {
                                if matches!(chars.peek(), Some('\\')) {
                                    chars.next();
                                }
                                break;
                            }
                        }
                    }
                    Some(_) => {
                        chars.next();
                    }
                    None => {}
                }
            }
            '\r' => {
                if !matches!(chars.peek(), Some('\n')) {
                    out.push('\n');
                }
            }
            '\n' | '\t' => out.push(ch),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}
