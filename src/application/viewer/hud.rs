//! Performance overlay formatting and presentation modes.
use super::performance_panel;
use crate::diagnostics::performance::health::{Level, Metric};
use crate::diagnostics::performance::{PerformanceMonitor, PerformanceSnapshot};
use crate::i18n::t;
use std::time::Duration;

const COMPACT_HUD_WIDTH: f32 = 139.0;
const HUD_INK: egui::Color32 = egui::Color32::from_rgb(224, 235, 250);
const HUD_MUTED: egui::Color32 = egui::Color32::from_rgb(171, 194, 221);
const HUD_GOOD: egui::Color32 = egui::Color32::from_rgb(110, 231, 183);
const HUD_WARNING: egui::Color32 = egui::Color32::from_rgb(253, 211, 120);
const HUD_BAD: egui::Color32 = egui::Color32::from_rgb(252, 165, 165);

pub(in crate::application) fn show_performance_overlay(
    ctx: &egui::Context,
    performance: &PerformanceMonitor,
    mode: PerformancePanelMode,
    always_visible: bool,
    video_bounds: egui::Rect,
    grid_id: &'static str,
) {
    let stats = performance.snapshot();
    // Keep observing and expire held alerts even on an otherwise idle desktop.
    ctx.request_repaint_after(Duration::from_millis(250));
    super::performance_alerts::show(ctx, &stats.health, video_bounds);
    if !always_visible {
        return;
    }
    match mode {
        PerformancePanelMode::Compact => show_compact_performance(ctx, &stats),
        PerformancePanelMode::Detailed => {
            performance_panel::show(ctx, performance, &stats, grid_id)
        }
    }
}

pub(in crate::application) use crate::features::viewing_settings::PerformancePanelMode;

fn show_compact_performance(ctx: &egui::Context, stats: &PerformanceSnapshot) {
    egui::Window::new(t().viewer.performance_summary)
        .id(egui::Id::new("performance-compact"))
        // This HUD has no controls. In particular, it must not become the
        // foreground layer used by the raw-mouse and annotation hit tests.
        .interactable(false)
        .anchor(egui::Align2::RIGHT_BOTTOM, [-12.0, -44.0])
        .min_width(COMPACT_HUD_WIDTH)
        .max_width(COMPACT_HUD_WIDTH)
        .resizable(false)
        .collapsible(false)
        .title_bar(false)
        .frame(compact_performance_frame())
        .show(ctx, |ui| {
            ui.visuals_mut().override_text_color = Some(HUD_INK);
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.set_width(COMPACT_HUD_WIDTH);
            compact_hud_line(ui, &format_uptime(stats.uptime), HUD_INK);
            compact_hud_line(ui, &stats.connection, connection_color(&stats.connection));
            compact_hud_line(
                ui,
                &format!("{:.0} fps", stats.actual_fps),
                frame_rate_color(stats),
            );
            compact_hud_line(ui, &format!("{:.1} Mbps", stats.bitrate_mbps), HUD_INK);
            compact_hud_line(ui, &session_traffic(stats), HUD_INK);
            let text = &crate::i18n::t().viewer;
            compact_hud_line(ui, &baidu_rtt_line(stats), HUD_MUTED);
            compact_hud_line(
                ui,
                &(text.hud_rtt)(&format_optional_ms(stats.health.value(Metric::Rtt))),
                compact_health_color(stats.health.level(Metric::Rtt)),
            );
            compact_hud_line(
                ui,
                &(text.hud_frame_delay)(&format_optional_ms(
                    stats.health.value(Metric::FrameDelay),
                )),
                compact_health_color(stats.health.level(Metric::FrameDelay)),
            );
            compact_hud_line(
                ui,
                &(text.hud_loss)(
                    &stats
                        .health
                        .value(Metric::Loss)
                        .map_or_else(|| "—".into(), |v| format!("{v:.2}%")),
                ),
                compact_health_color(stats.health.level(Metric::Loss)),
            );
            compact_hud_line(ui, &stats.quality, HUD_INK);
        });
}

pub(super) fn session_traffic(stats: &PerformanceSnapshot) -> String {
    let mut value = stats.session_traffic_bytes as f64;
    let mut unit = "B";
    for next in ["KiB", "MiB", "GiB", "TiB"] {
        if value < 1024.0 { break; }
        value /= 1024.0;
        unit = next;
    }
    format!("{} {value:.1} {unit}", t().viewer.session_traffic)
}

fn compact_performance_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(egui::Color32::from_rgba_unmultiplied(15, 23, 42, 138))
        .stroke(egui::Stroke::new(
            1.0,
            egui::Color32::from_rgba_unmultiplied(67, 84, 112, 155),
        ))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(7, 5))
}

fn compact_hud_line(ui: &mut egui::Ui, text: &str, color: egui::Color32) {
    let (position, galley, _) = egui::Label::new(
        egui::RichText::new(text)
            .monospace()
            .size(crate::ui::theme::SMALL)
            .color(color),
    )
    .truncate()
    .layout_in_ui(ui);
    let painter = ui.painter();
    // Keep the bright figures legible when the remote picture is light.
    painter.galley_with_override_text_color(
        position + egui::vec2(0.0, 1.0),
        galley.clone(),
        egui::Color32::from_black_alpha(180),
    );
    painter.galley(position, galley, color);
}

/// `LAN`/`P2P` good, `TURN` a warning, `SFU` neutral.
pub(super) fn connection_color(connection: &str) -> egui::Color32 {
    if connection.starts_with("P2P") || connection.starts_with("LAN") {
        HUD_GOOD
    } else if connection.starts_with("TURN") {
        HUD_WARNING
    } else {
        HUD_INK
    }
}

pub(super) fn frame_rate_color(stats: &PerformanceSnapshot) -> egui::Color32 {
    // Receiving more frames than can be presented is not itself a failure.
    compact_health_color(stats.health.level(Metric::PresentationStall))
}

fn compact_health_color(level: Option<Level>) -> egui::Color32 {
    match level {
        Some(Level::Normal) => HUD_GOOD,
        Some(Level::Warning) => HUD_WARNING,
        Some(Level::Bad) => HUD_BAD,
        None => HUD_MUTED,
    }
}

pub(super) fn format_uptime(value: Duration) -> String {
    let seconds = value.as_secs();
    let hours = seconds / 3600;
    let minutes = seconds % 3600 / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

pub(super) fn format_resolution(value: Option<(u32, u32)>) -> String {
    value.map_or_else(
        || "—".to_owned(),
        |(width, height)| format!("{width}×{height}"),
    )
}

pub(super) fn health_color(level: Option<Level>) -> egui::Color32 {
    match level {
        Some(Level::Normal) => good_color(),
        Some(Level::Warning) => warning_color(),
        Some(Level::Bad) => bad_color(),
        None => crate::ui::theme::muted_color(),
    }
}

pub(super) fn good_color() -> egui::Color32 {
    crate::ui::theme::green_color()
}

pub(super) fn warning_color() -> egui::Color32 {
    crate::ui::theme::amber_color()
}

pub(super) fn bad_color() -> egui::Color32 {
    crate::ui::theme::red_color()
}

pub(super) fn baidu_rtt_line(stats: &PerformanceSnapshot) -> String {
    (t().viewer.hud_baidu_rtt)(&format_optional_ms(stats.baidu_rtt_ms.map(f64::from)))
}

pub(super) fn format_optional_ms(value: Option<f64>) -> String {
    value.map_or_else(|| "—".to_owned(), |value| format!("{value:.0} ms"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Shape;

    #[test]
    fn compact_hud_is_translucent_and_has_no_audio_meter() {
        let ctx = egui::Context::default();
        let mut stats = (*PerformanceMonitor::new("auto").snapshot()).clone();
        stats.connection = "P2P · UDP".into();
        stats.actual_fps = 29.0;
        stats.baidu_rtt_ms = Some(24);
        let mut output = egui::FullOutput::default();
        for time in [0.0, 0.4] {
            output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(640.0, 360.0),
                    )),
                    ..Default::default()
                },
                |ui| show_compact_performance(ui.ctx(), &stats),
            );
        }
        let mut shapes: Vec<_> = output.shapes.iter().map(|s| &s.shape).collect();
        let mut text = Vec::new();
        let mut translucent_background = false;
        while let Some(shape) = shapes.pop() {
            match shape {
                Shape::Vec(shapes_in_window) => shapes.extend(shapes_in_window),
                Shape::Text(label) => text.push((label.galley.text(), label.pos.y)),
                Shape::Rect(rect) if rect.fill == compact_performance_frame().fill => {
                    translucent_background = (120..150).contains(&rect.fill.a());
                }
                _ => {}
            }
        }
        assert!(translucent_background);
        let row = |value: &str| text.iter().find(|(label, _)| *label == value).map(|(_, y)| *y);
        assert!(row("P2P · UDP").is_some() && row("29 fps").is_some());
        let baidu = (t().viewer.hud_baidu_rtt)("24 ms");
        let remote = (t().viewer.hud_rtt)("—");
        assert!(row(&baidu).unwrap() < row(&remote).unwrap());
        assert!(!text.iter().any(|(label, _)| matches!(*label, "L" | "R" | "dB")));
    }
}
