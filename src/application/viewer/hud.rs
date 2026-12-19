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
            ui.visuals_mut().override_text_color = Some(crate::ui::theme::text_color());
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.set_width(COMPACT_HUD_WIDTH);
            compact_hud_line(ui, &format_uptime(stats.uptime), crate::ui::theme::text_color());
            compact_hud_line(ui, &stats.connection, connection_color(&stats.connection));
            compact_hud_line(
                ui,
                &format!("{:.0} fps", stats.actual_fps),
                frame_rate_color(stats),
            );
            compact_hud_line(
                ui,
                &format!("{:.1} Mbps", stats.bitrate_mbps),
                crate::ui::theme::text_color(),
            );
            compact_hud_line(ui, &session_traffic(stats), crate::ui::theme::text_color());
            compact_hud_line(ui, &format_resolution(stats.decoded_resolution), crate::ui::theme::text_color());
            let text = &t().viewer;
            let reference = stats.baidu_rtt_ms.map_or_else(|| "—".into(), |v| format!("{v} ms"));
            compact_hud_line(ui, &(text.hud_baidu_rtt)(&reference), crate::ui::theme::muted_color());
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
            compact_hud_line(ui, &stats.quality, crate::ui::theme::text_color());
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

#[test]
fn session_traffic_combines_connections_and_scales_binary_units() {
    let monitor = PerformanceMonitor::new("");
    monitor.add_transport_bytes(512 * 1024);
    monitor.add_transport_bytes(1024 * 1024);
    assert_eq!(session_traffic(&monitor.snapshot()), format!("{} 1.5 MiB", t().viewer.session_traffic));
}

pub(super) fn compact_performance_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(crate::ui::theme::bg_color().gamma_multiply(0.90))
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
                .color(color),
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
        crate::ui::theme::text_color()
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

pub(super) fn format_optional_ms(value: Option<f64>) -> String {
    value.map_or_else(|| "—".to_owned(), |value| format!("{value:.0} ms"))
}
