#!/usr/bin/env bash
# Run as the desktop user. Only the Farwing profile is regenerated on rerun.
# Trixie: wayfire waybar fuzzel foot chromium swaylock htop python3 wl-clipboard wlr-randr.
# Export FAI_EYE_BIN in the host environment if fai-eye isn't on PATH.
# For the user service, replace --compositor wayfire with the printed wrapper path.
set -euo pipefail

profile="${XDG_CONFIG_HOME:-$HOME/.config}/farwing-linux-host/desktop"
mkdir -p "$profile"/{bin,applications,icons/FarwingBlank/cursors}
cat > "$profile/start-wayfire" <<'SH'
#!/bin/sh
set -eu
export FW_DESKTOP="$(dirname "$0")"
export PATH="$FW_DESKTOP/bin:$PATH"
export XDG_DATA_DIRS="$FW_DESKTOP:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
export XDG_CURRENT_DESKTOP=Wayfire XDG_SESSION_TYPE=wayland
export XCURSOR_THEME=FarwingBlank XCURSOR_SIZE=24 XCURSOR_PATH="$FW_DESKTOP/icons"
exec wayfire -c "$FW_DESKTOP/wayfire.ini"
SH

# Xcursor file: single image, nominal size 24, one transparent ARGB pixel.
python3 - "$profile/icons/FarwingBlank/cursors" <<'PY'
import struct
import sys
from pathlib import Path

image = 0xfffd0002
cursor = struct.pack("<17I", 0x72756358, 16, 0x10000, 1, image, 24, 28,
                     36, image, 24, 1, 1, 1, 0, 0, 0, 0)
names = """left_ptr default arrow top_left_arrow pointer hand hand1 hand2 text xterm
ibeam vertical-text cross crosshair plus watch wait progress left_ptr_watch help
question_arrow move all-scroll grab grabbing openhand closedhand not-allowed
forbidden no-drop copy alias context-menu zoom-in zoom-out cell dnd-move dnd-copy
dnd-none sb_h_double_arrow sb_v_double_arrow size_all size_ver size_hor size_bdiag
size_fdiag top_side bottom_side left_side right_side top_left_corner top_right_corner
bottom_left_corner bottom_right_corner n-resize s-resize e-resize w-resize ne-resize
nw-resize se-resize sw-resize ns-resize ew-resize nwse-resize nesw-resize col-resize
row-resize"""
for name in names.split():
    (Path(sys.argv[1]) / name).write_bytes(cursor)
PY

cat > "$profile/wayfire.ini" <<'INI'
[core]
plugins = autostart command move resize place decoration animate blur scale wm-actions switcher grid session-lock foreign-toplevel
background_color = 0.035 0.063 0.11 1.0
close_top_view = <alt> KEY_F4
vwidth = 1
vheight = 1

[autostart]
autostart_wf_shell = false
panel = waybar -c "$FW_DESKTOP/waybar.json" -s "$FW_DESKTOP/waybar.css"

[blur]
method = kawase
kawase_iterations = 2
kawase_offset = 3
blur_by_default = all

[decoration]
active_color = 0.13 0.19 0.29 0.95
inactive_color = 0.08 0.11 0.17 0.9
font = Sans 10

[wm-actions]
toggle_showdesktop = <super> KEY_D

[scale]
toggle = <super> KEY_W

[command]
binding_lock = <super> KEY_L
command_lock = swaylock -c 09101c
binding_monitor = <super> KEY_ESC
command_monitor = fw-foot -e htop
binding_terminal = <super> KEY_ENTER
command_terminal = fw-foot
binding_launcher = <super> KEY_SPACE
command_launcher = fw-launch
binding_browser = <super> KEY_B
command_browser = fw-chromium
binding_eye = <super> KEY_F
command_eye = fw-eye
INI

cat > "$profile/bin/fw-launch" <<'SH'
#!/bin/sh
exec fuzzel --config="$FW_DESKTOP/fuzzel.ini"
SH
cat > "$profile/bin/fw-foot" <<'SH'
#!/bin/sh
exec foot -c "$FW_DESKTOP/foot.ini" "$@"
SH
cat > "$profile/bin/fw-chromium" <<'SH'
#!/bin/sh
exec chromium --user-data-dir="$HOME/.config/farwing-linux-host/chromium" \
    --ozone-platform=wayland --use-gl=angle --use-angle=gles \
    --enable-gpu-rasterization --enable-zero-copy "$@"
SH
cat > "$profile/bin/fw-eye" <<'SH'
#!/bin/sh
exec "${FAI_EYE_BIN:-fai-eye}" --ozone-platform=wayland --use-gl=angle --use-angle=gles \
    --enable-gpu-rasterization --enable-zero-copy "$@"
SH
chmod +x "$profile/start-wayfire" "$profile"/bin/fw-{launch,foot,chromium,eye}

for app in chromium eye foot; do
    case "$app" in
        chromium) name='Chromium GPU'; icon=chromium ;;
        eye) name='FAI EYE GPU'; icon=fai-eye ;;
        foot) name='Foot'; icon=utilities-terminal ;;
    esac
    cat > "$profile/applications/fw-$app.desktop" <<ENTRY
[Desktop Entry]
Type=Application
Name=$name
Exec=fw-$app
Icon=$icon
Categories=Utility;
ENTRY
done

cat > "$profile/waybar.json" <<'JSON'
{
  "layer": "top", "position": "top", "height": 36,
  "margin": "8 12 0 12", "spacing": 4,
  "modules-left": ["custom/apps", "custom/terminal", "custom/web", "custom/eye"],
  "modules-center": ["wlr/taskbar"],
  "modules-right": ["cpu", "memory", "clock", "custom/lock"],
  "custom/apps": {"format": "◆   Apps", "on-click": "fw-launch"},
  "custom/terminal": {"format": "Terminal", "on-click": "fw-foot"},
  "custom/web": {"format": "Chromium", "on-click": "fw-chromium"},
  "custom/eye": {"format": "FAI EYE", "on-click": "fw-eye"},
  "wlr/taskbar": {"format": "{icon}", "icon-size": 20, "on-click": "activate", "on-click-middle": "close"},
  "cpu": {"format": "CPU  {usage}%", "on-click": "fw-foot -e htop"},
  "memory": {"format": "RAM  {percentage}%"},
  "clock": {"format": "{:%a  %m/%d   %H:%M}"},
  "custom/lock": {"format": "Lock", "on-click": "swaylock -c 09101c"}
}
JSON
cat > "$profile/waybar.css" <<'CSS'
* { font: 13px "Sans"; border: none; box-shadow: none; }
window#waybar { background: rgba(20, 30, 48, 0.82); color: #e4edf9;
  border: 1px solid rgba(172, 209, 255, 0.18); border-radius: 13px; }
label, #taskbar button { padding: 0 10px; border-radius: 9px; }
#custom-apps, #custom-eye { color: #80ebdb; font-weight: bold; }
#cpu, #memory { color: #a8c9ef; }
label:hover, #taskbar button:hover, #taskbar button.active { background: rgba(116, 182, 255, 0.2); }
CSS
cat > "$profile/fuzzel.ini" <<'INI'
[main]
font=Sans:size=12
prompt=Run >
width=42
lines=9
horizontal-pad=22
vertical-pad=18
terminal=fw-foot -e
[colors]
background=111c2bee
text=e4edf9ff
match=80ebdbff
selection=29456aff
selection-text=ffffffff
selection-match=80ebdbff
border=57789acc
[border]
width=1
radius=16
INI
cat > "$profile/foot.ini" <<'INI'
[main]
font=monospace:size=11
pad=12x10
[colors]
alpha=0.89
background=0d1624
foreground=e4edf9
regular4=86bfff
regular6=80ebdb
INI

printf 'Start: farwing-linux-host run --compositor "%s/start-wayfire"\n' "$profile"
