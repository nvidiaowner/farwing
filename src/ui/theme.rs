//! Shared visual language for every native UI surface.
//! Layout is page-specific; palette, typography and control density live here.
use egui::{Color32, FontId, Stroke};
use std::sync::{LazyLock, atomic::{AtomicBool, Ordering}};

macro_rules! palette {
    ($($name:ident: $light:expr, $dark:expr;)*) => {
        $(pub fn $name() -> Color32 {
            let [r, g, b] = if light_mode() { $light } else { $dark };
            Color32::from_rgb(r, g, b)
        })*
    };
}

palette! {
    bg_color: [245, 247, 250], [22, 26, 33];
    sidebar_color: [233, 237, 243], [16, 20, 26];
    surface_color: [255, 255, 255], [31, 37, 47];
    line_color: [196, 205, 218], [45, 53, 66];
    text_color: [26, 35, 49], [231, 235, 242];
    muted_color: [78, 91, 111], [156, 167, 184];
    accent_color: [35, 96, 183], [75, 136, 235];
    green_color: [20, 111, 75], [102, 207, 156];
    amber_color: [140, 86, 10], [238, 190, 111];
    red_color: [172, 52, 65], [241, 125, 132];
    hover_color: [222, 231, 245], [44, 54, 69];
    window_border_color: [140, 155, 177], [78, 101, 139];
    border_focus_color: [82, 121, 180], [81, 107, 142];
    selected_color: [212, 226, 248], [33, 51, 77];
    selection_color: [191, 216, 250], [40, 70, 112];
    active_color: [196, 218, 246], [36, 60, 92];
    disabled_color: [130, 136, 145], [90, 90, 90];
}

pub const DANGER_FILL: Color32 = Color32::from_rgb(161, 56, 67);
pub const CONTROLLED_BG: Color32 = Color32::from_rgb(30, 91, 180);
pub fn viewer_scrim_color() -> Color32 {
    if light_mode() { Color32::from_rgb(244, 247, 251) } else { Color32::from_rgba_premultiplied(8, 10, 14, 232) }
}
pub const CONNECTION_WALLPAPER_DIM: u8 = 166;
pub const CONNECTION_WALLPAPER_DETAIL_DIM: u8 = 212;

pub const BODY: f32 = 14.0;
pub const COMPACT_TEXT: f32 = 13.0;
pub const DIAGNOSTIC_POPUP_WIDTH: f32 = 320.0;
pub const TASK_PROGRESS_HEIGHT: f32 = 3.0;
pub const SMALL: f32 = 12.0;
pub const TINY: f32 = 11.0;
pub const ICON_STROKE: f32 = 1.35;
pub const VIEWER_CAPTION_BUTTON: f32 = 30.0;
pub const VIEWER_ACTIONS_WIDTH: f32 = 180.0;
pub const VIEWER_FLOATING_WIDTH: f32 = 1100.0;
pub const VIEWER_FULLSCREEN_HANDLE_HIT_SIZE: egui::Vec2 = egui::vec2(340.0, 14.0);
pub const VIEWER_FULLSCREEN_HANDLE_SIZE: egui::Vec2 = egui::vec2(280.0, 4.0);
pub const VIEWER_FULLSCREEN_HANDLE_CENTER_Y: f32 = 10.0;
pub const SESSION_STATUS_WIDTH: f32 = 280.0;
pub const INPUT_WARNING_WIDTH: f32 = 360.0;
pub const INPUT_WARNING_MARGIN: f32 = 12.0;
pub const NOTIFICATION_WIDTH: f32 = 380.0;
pub const NOTIFICATION_MARGIN: f32 = 16.0;
pub const NOTIFICATION_PADDING: egui::Margin = egui::Margin::symmetric(12, 10);
pub const NOTIFICATION_GAP: f32 = 4.0;
pub const NOTIFICATION_HEADER_HEIGHT: f32 = 20.0;
pub const NOTIFICATION_ACTION_HEIGHT: f32 = 26.0;
pub const NOTIFICATION_ACTION_GAP: f32 = 8.0;
pub const NOTIFICATION_PROGRESS_HEIGHT: f32 = 4.0;
pub const NOTIFICATION_MIN_HEIGHT: f32 = 80.0;
pub const NOTIFICATION_MAX_HEIGHT: f32 = 520.0;
pub const MICRO: f32 = 10.0;
pub const SECTION: f32 = 16.0;
pub const DIALOG_TITLE: f32 = 21.0;
pub const UPDATE_DIALOG_WIDTH: f32 = 520.0;
pub const MAINTENANCE_WINDOW_SIZE: [f32; 2] = [580.0, 340.0];
pub const DEVICE_STATUS_SIZE: [f32; 2] = [106.0, 26.0];
pub const REMOTE_UPGRADE_WIDTH: f32 = 408.0;
pub const DIALOG_MARGIN: i8 = 20;
pub const MESSAGE_DIALOG_WIDTH: f32 = 440.0;
pub const DIALOG_HEADER_HEIGHT: f32 = 32.0;
pub const DIALOG_HEADING: f32 = 18.0;
pub const DIALOG_HEADER_GAP: f32 = 16.0;
pub const DIALOG_ACTION_GAP: f32 = 20.0;
pub const DIALOG_ACTION_WIDTH: f32 = 104.0;
pub const RELEASE_NOTES_HEIGHT: f32 = 300.0;
pub const TITLE: f32 = 25.0;
/// Height of the logo's mark in the sidebar, sign-in card and loading page.
pub const LOGO_SIDEBAR: f32 = 22.0;
pub const LOGO_LOGIN: f32 = 32.0;
pub const LOGO_LOADING: f32 = 44.0;
pub const CONTROL_HEIGHT: f32 = 34.0;
pub const INPUT_MARGIN: egui::Margin = egui::Margin::symmetric(12, 6);
pub const INPUT_COMPACT_MARGIN: egui::Margin = egui::Margin::symmetric(8, 4);
pub const MAPPING_WINDOW_SIZE: [f32; 2] = [920.0, 520.0];
pub const FILES_WINDOW_SIZE: [f32; 2] = [1280.0, 820.0];
pub const FILES_WINDOW_MIN: [f32; 2] = [940.0, 640.0];
pub const FILES_MARGIN: i8 = 16;
pub const FILES_TASK_HEIGHT: f32 = 224.0;
pub const FILES_ROW_HEIGHT: f32 = 30.0;
pub const FILES_DIALOG_WIDTH: f32 = 480.0;
pub const FILES_PANE_MIN: f32 = 420.0;
pub const FILES_PANE_MIN_HEIGHT: f32 = 300.0;
pub const FILES_SPLITTER: f32 = 16.0;
pub const FILES_QUEUE_ROW: f32 = 50.0;
pub const FILES_DATE_WIDTH: f32 = 124.0;
pub const FILES_SIZE_WIDTH: f32 = 78.0;
pub const FILES_NAV_HEIGHT: f32 = 30.0;
pub const FILES_BROWSER_HEADER: f32 = 138.0;
pub const MAPPING_WINDOW_MIN: [f32; 2] = [880.0, 480.0];
pub const MAPPING_MARGIN: i8 = 20;
pub const MAPPING_ROW_HEIGHT: f32 = 72.0;
pub const MAPPING_LINE_HEIGHT: f32 = 20.0;
pub const MAPPING_TABLE_HEADER: f32 = 34.0;
pub const MAPPING_DIALOG_WIDTH: f32 = 560.0;
pub const MAPPING_EMPTY_HEIGHT: f32 = 202.0;
pub const MAPPING_ENDPOINT_HEIGHT: f32 = 192.0;
pub const SERVICE_SWITCH_SIZE: egui::Vec2 = egui::vec2(48.0, 26.0);
pub const COMPACT_HEIGHT: f32 = 26.0;
pub const DIAGNOSTICS_BODY_MIN_HEIGHT: f32 = 350.0;
pub const DIAGNOSTICS_LABEL_WIDTH: f32 = 106.0;
pub const DIAGNOSTICS_ROW_HEIGHT: f32 = 28.0;
pub const DIAGNOSTICS_GAP: f32 = 10.0;
pub const DIAGNOSTICS_ACTION_WIDTH: f32 = 112.0;
pub const MENU_HEIGHT: f32 = 28.0;
pub const MENU_GROUP_GAP: f32 = 8.0;
pub const AUDIO_MENU_WIDTH: f32 = 320.0;
pub const AUDIO_WINDOW_SIZE: [f32; 2] = [480.0, 464.0];
pub const AUDIO_COMPACT_SIZE: [f32; 2] = [420.0, 140.0];
pub const SHORTCUT_ROW_HEIGHT: f32 = 56.0;
pub const SHORTCUT_LABEL_WIDTH: f32 = 212.0;
pub const PERFORMANCE_WIDTH: f32 = 540.0;
pub const PERFORMANCE_LABEL_WIDTH: f32 = 102.0;
pub const PERFORMANCE_ROW_HEIGHT: f32 = 44.0;
pub const SCREEN_TAB_HEIGHT: f32 = 30.0;
pub const WINDOW_TITLE_CONTENT_HEIGHT: f32 = 36.0;
// The controls add 4 px at the right; together with the frame stroke this
// matches the 7 px above/below a 30 px button in the 36 px caption content.
pub const WINDOW_TITLE_MARGIN: egui::Margin = egui::Margin {
    left: 10,
    right: 2,
    top: 3,
    bottom: 3,
};
pub const WINDOW_TITLE_STROKE: f32 = 1.0;
pub const WINDOW_CONTROLS_WIDTH: f32 = 106.0;
pub const CONNECTION_CONTENT_WIDTH: f32 = 440.0;
pub const CONNECTION_STAGE_WIDTH: f32 = 224.0;
pub const CONNECTION_DETAIL_TIME_WIDTH: f32 = 64.0;
pub const CONNECTION_DETAIL_TITLE_WIDTH: f32 = 160.0;
pub const VIEWER_IDENTITY_MAX_WIDTH: f32 = 200.0;
pub const WINDOW_LOGO_SIZE: f32 = 24.0;
pub const VIEWER_IDENTITY_GAP: f32 = 16.0;
pub const DEVICE_MENU_WIDTH: f32 = 248.0;
pub const DEVICE_MENU_ROW_HEIGHT: f32 = 46.0;
pub const DEVICE_MENU_ROW_GAP: f32 = 2.0;
pub const SCREEN_TAB_MIN_WIDTH: f32 = 108.0;
pub const SCREEN_TAB_MAX_WIDTH: f32 = 184.0;
pub const CONTEXT_MENU_WIDTH: f32 = 248.0;
pub const NAV_HEIGHT: f32 = 36.0;
pub const SIDEBAR_WIDTH: f32 = 188.0;
pub const ASSIST_SHARE_WIDTH: f32 = 112.0;
pub const CONTROL_RADIUS: u8 = 5;
pub const PANEL_RADIUS: u8 = 8;

pub fn typography(style: &mut egui::Style, height: f32) {
    let size = if height < CONTROL_HEIGHT {
        COMPACT_TEXT
    } else {
        BODY
    };
    style
        .text_styles
        .insert(egui::TextStyle::Body, FontId::proportional(size));
    style
        .text_styles
        .insert(egui::TextStyle::Button, FontId::proportional(size));
    style
        .text_styles
        .insert(egui::TextStyle::Small, FontId::proportional(SMALL));
    style
        .text_styles
        .insert(egui::TextStyle::Heading, FontId::proportional(TITLE));
}

static LIGHT: LazyLock<AtomicBool> = LazyLock::new(|| {
    AtomicBool::new(crate::product::local_data_dir().is_ok_and(|p| p.join("light-theme").is_file()))
});

pub fn light_mode() -> bool {
    LIGHT.load(Ordering::Relaxed)
}

pub fn set_light_mode(light: bool) -> anyhow::Result<()> {
    let dir = crate::product::local_data_dir()?;
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("light-theme");
    if light { std::fs::write(file, b"")?; }
    else if file.exists() { std::fs::remove_file(file)?; }
    LIGHT.store(light, Ordering::Relaxed);
    Ok(())
}

pub fn refresh(ctx: &egui::Context) {
    if (ctx.theme() == egui::Theme::Light) != light_mode() { configure(ctx); }
}

pub fn configure(ctx: &egui::Context) {
    let theme = if light_mode() { egui::Theme::Light } else { egui::Theme::Dark };
    ctx.set_theme(theme);
    let mut style = (*ctx.style_of(theme)).clone();
    style.visuals = theme.default_visuals();
    style.visuals.panel_fill = bg_color();
    style.visuals.window_fill = bg_color();
    style.visuals.extreme_bg_color = sidebar_color();
    style.visuals.override_text_color = Some(text_color());
    style.visuals.weak_text_color = Some(muted_color());
    style.visuals.error_fg_color = red_color();
    style.visuals.warn_fg_color = amber_color();
    style.visuals.selection.bg_fill = selection_color();
    style.visuals.selection.stroke = Stroke::new(1.0, accent_color());
    style.visuals.window_corner_radius = PANEL_RADIUS.into();
    super::controls::configure(&mut style, CONTROL_HEIGHT);
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.interaction.selectable_labels = false;
    ctx.set_style_of(theme, style);
}

/// Graph colors communicate different node/port meanings within the same theme.
pub mod graph {
    use egui::Color32;
    pub const SOURCE: Color32 = Color32::from_rgb(77, 190, 178);
    pub const VIDEO: Color32 = Color32::from_rgb(101, 161, 240);
    pub const OVERLAY: Color32 = Color32::from_rgb(183, 136, 235);
    pub const INPUT: Color32 = Color32::from_rgb(232, 128, 137);
    pub const ANALYSIS: Color32 = Color32::from_rgb(225, 180, 91);
    pub const PORT_FRAME: Color32 = Color32::from_rgb(90, 160, 255);
    pub const PORT_DRAW: Color32 = Color32::from_rgb(100, 215, 150);
    pub const PORT_LAYER: Color32 = Color32::from_rgb(205, 145, 255);
    pub const PORT_DETECTIONS: Color32 = Color32::from_rgb(240, 185, 80);
    pub const PORT_INPUT: Color32 = Color32::from_rgb(240, 110, 110);
    pub const PORT_ACTIVATION: Color32 = Color32::from_rgb(240, 210, 110);
}
pub const ANNOTATION_BUTTON: f32 = 30.0;
pub const ANNOTATION_PANEL_MARGIN: i8 = 8;
pub const ANNOTATION_HEADER_HEIGHT: f32 = 22.0;
pub const ANNOTATION_ROW_GAP: f32 = 6.0;
pub const ANNOTATION_CLEAR_WIDTH: f32 = 360.0;
pub const ANNOTATION_WIDTH: f32 = 300.0;
pub const ANNOTATION_TOOL_SIZE: f32 = 32.0;
pub const ANNOTATION_TOOL_GAP: f32 = 4.0;
pub const ANNOTATION_PICKER_WIDTH: f32 = 256.0;
pub const ANNOTATION_COLOR_WIDTH: f32 = 100.0;
pub const ANNOTATION_SIZE_WIDTH: f32 = 96.0;
pub const ANNOTATION_BOARD_PICKER_WIDTH: f32 = 220.0;
pub const ANNOTATION_BOARD_SWATCH: egui::Vec2 = egui::vec2(68.0, 54.0);
pub const ANNOTATION_BRAND_PADDING: f32 = 24.0;
pub const ANNOTATION_BRAND_LOGO_SIZE: f32 = 56.0;
pub const ANNOTATION_BRAND_TITLE_SIZE: f32 = 26.0;
pub const ANNOTATION_BRAND_INFO_SIZE: f32 = 13.0;
pub const ANNOTATION_BRAND_GAP: f32 = 16.0;
pub const ANNOTATION_BRAND_ON_LIGHT: [[u8; 3]; 2] = [[45, 58, 76], [104, 119, 137]];
pub const ANNOTATION_BRAND_ON_DARK: [[u8; 3]; 2] = [[223, 231, 241], [153, 174, 191]];
pub const ANNOTATION_COLOR_PLANE_HEIGHT: f32 = 148.0;
pub const ANNOTATION_COLOR_BAR_HEIGHT: f32 = 14.0;
/// White, dark and green; the names are `i18n::controls` `board_*`.
pub const ANNOTATION_BOARD_COLORS: [[u8; 3]; 3] = [[255, 255, 255], [24, 28, 32], [20, 74, 58]];
pub const ANNOTATION_COLORS: [[u8; 3]; 6] = [
    [255, 68, 68],
    [255, 190, 64],
    [83, 211, 159],
    [67, 145, 255],
    [198, 115, 255],
    [255, 255, 255],
];

/// Other participants' click rings over the picture, by mouse button.
pub const POINTER_LEFT_CLICK: Color32 = Color32::from_rgb(0x3B, 0x82, 0xF6);
pub const POINTER_RIGHT_CLICK: Color32 = Color32::from_rgb(0xF9, 0x73, 0x16);
pub const POINTER_MIDDLE_CLICK: Color32 = Color32::from_rgb(0x9C, 0xA3, 0xAF);
pub const PARTICIPANTS_MENU_WIDTH: f32 = 300.0;
pub const PARTICIPANTS_ROW_HEIGHT: f32 = 36.0;
