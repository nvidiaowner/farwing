//! Performance overlay formatting and presentation modes.
use crate::i18n::t;
use super::{COMPACT_HUD_WIDTH, performance_panel};
use crate::diagnostics::performance::health::{Level, Metric};
use crate::diagnostics::performance::{PerformanceMonitor, PerformanceSnapshot};
use std::time::Duration;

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

pub(super) fn show_compact_performance(
    ctx: &egui::Context,
    stats: &PerformanceSnapshot,
) {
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
            ui.visuals_mut().override_text_color = Some(egui::Color32::WHITE);
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.set_width(COMPACT_HUD_WIDTH);
            compact_hud_line(ui, &format_uptime(stats.uptime), egui::Color32::WHITE);
            compact_hud_line(ui, &stats.connection, connection_color(&stats.connection));
            compact_hud_line(
                ui,
                &format!("{:.0} fps", stats.actual_fps),
                frame_rate_color(stats),
            );
            compact_hud_line(
                ui,
                &format!("{:.1} Mbps", stats.bitrate_mbps),
                egui::Color32::WHITE,
            );
            compact_hud_line(ui, &format_resolution(stats.decoded_resolution), egui::Color32::WHITE);
            let text = &t().viewer;
            let reference = stats.baidu_rtt_ms.map_or_else(|| "—".into(), |v| format!("{v} ms"));
            compact_hud_line(ui, &(text.hud_baidu_rtt)(&reference), crate::ui::theme::MUTED);
            compact_hud_line(
                ui,
                &(text.hud_rtt)(&format_optional_ms(stats.health.value(Metric::Rtt))),
                health_color(stats.health.level(Metric::Rtt)),
            );
            compact_hud_line(
                ui,
                &(text.hud_frame_delay)(&format_optional_ms(
                    stats.health.value(Metric::FrameDelay),
                )),
                health_color(stats.health.level(Metric::FrameDelay)),
            );
            compact_hud_line(
                ui,
                &(text.hud_loss)(
                    &stats
                        .health
                        .value(Metric::Loss)
                        .map_or_else(|| "—".into(), |v| format!("{v:.2}%")),
                ),
                health_color(stats.health.level(Metric::Loss)),
            );
            compact_hud_line(ui, &stats.quality, egui::Color32::WHITE);
        });
}

pub(super) fn compact_performance_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(egui::Color32::from_black_alpha(165))
        .stroke(egui::Stroke::NONE)
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(7, 5))
}

pub(super) fn compact_hud_line(ui: &mut egui::Ui, text: &str, color: egui::Color32) {
    ui.add(
        egui::Label::new(
            egui::RichText::new(text)
                .monospace()
                .size(crate::ui::theme::MICRO)
                .color(color.gamma_multiply(0.78)),
        )
        .truncate(),
    );
}

/// `LAN`/`P2P` good, `TURN` a warning, `SFU` neutral.
pub(super) fn connection_color(connection: &str) -> egui::Color32 {
    if connection.starts_with("P2P") || connection.starts_with("LAN") {
        good_color()
    } else if connection.starts_with("TURN") {
        warning_color()
    } else {
        egui::Color32::WHITE
    }
}

pub(super) fn frame_rate_color(stats: &PerformanceSnapshot) -> egui::Color32 {
    // Receiving more frames than can be presented is not itself a failure.
    health_color(stats.health.level(Metric::PresentationStall))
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
        None => crate::ui::theme::MUTED,
    }
}

pub(super) fn good_color() -> egui::Color32 {
    crate::ui::theme::GREEN
}

pub(super) fn warning_color() -> egui::Color32 {
    crate::ui::theme::AMBER
}

pub(super) fn bad_color() -> egui::Color32 {
    crate::ui::theme::RED
}

pub(super) fn format_optional_ms(value: Option<f64>) -> String {
    value.map_or_else(|| "—".to_owned(), |value| format!("{value:.0} ms"))
}
