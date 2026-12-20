#!/usr/bin/env bash
# Install the unified AllinBoom RK3588 Win11 desktop session for Farwing:
#   - one Wayfire session (headless,libinput with no monitor; drm,libinput when
#     an HDMI/DP connector is connected), driven by ~/.config/wayfire.ini
#   - one Farwing host service that attaches to that session (--attach-wayland)
#   - one display-hotplug watcher that restarts the session between the two modes
#   - native uinput multi-touch (requires /dev/uinput for group input)
#   - Chromium launchers use the native Wayland wrapper
#
# Run as the desktop user (not root); sudo is used only for the udev rule.
# The Win11 XFCE/Wayfire theme files in ~/.config, ~/.themes and ~/.icons are
# user data and are preserved; this script only adds the required config bits.
set -euo pipefail

if [ "$(id -u)" -eq 0 ]; then
    echo "Run as the desktop user, not root." >&2
    exit 1
fi
linux_host_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

echo "==> Chinese UI translations (Qt/LXQt/pcmanfm-qt)"
sudo apt-get install -y --no-install-recommends \
    pcmanfm-qt-l10n libfm-qt-l10n qt6-translations-l10n liblxqt-l10n

echo "==> PulseAudio system audio capture (parec default sink monitor)"
# The ALSA pulse hook from libasound2-plugins routes ALSA apps into
# PulseAudio, so parec --device=@DEFAULT_MONITOR@ captures desktop sound.
sudo apt-get install -y --no-install-recommends \
    pulseaudio pulseaudio-utils libasound2-plugins

echo "==> uinput permission for native touch"
printf '%s\n' 'KERNEL=="uinput", SUBSYSTEM=="misc", GROUP="input", MODE="0660", OPTIONS+="static_node=uinput"' \
    | sudo tee /etc/udev/rules.d/60-farwing-uinput.rules >/dev/null
sudo udevadm control --reload-rules
if [ -e /dev/uinput ]; then
    sudo chgrp input /dev/uinput
    sudo chmod 660 /dev/uinput
fi
if ! id -nG | tr ' ' '\n' | grep -qx input; then
    echo "WARNING: add this user to group 'input' (sudo usermod -aG input $USER), then re-login." >&2
fi

echo "==> Chromium native Wayland launcher"
mkdir -p "$HOME/.local/bin" "$HOME/.local/share/applications"
cat > "$HOME/.local/bin/chromium" <<'SH'
#!/bin/sh
exec /usr/bin/chromium \
  --ozone-platform=wayland \
  --enable-wayland-ime \
  --disable-features=Vulkan \
  --enable-gpu-rasterization \
  --enable-zero-copy \
  --ignore-gpu-blocklist \
  --enable-smooth-scrolling \
  "$@"
SH
chmod +x "$HOME/.local/bin/chromium"
python3 - <<'PY'
from pathlib import Path
src = Path('/usr/share/applications/chromium.desktop').read_text(encoding='utf-8').splitlines()
out = []
for line in src:
    if line.startswith('Exec='):
        line = f'Exec={Path.home()}/.local/bin/chromium %U'
    out.append(line)
dst = Path.home() / '.local/share/applications/chromium.desktop'
dst.write_text('\n'.join(out) + '\n', encoding='utf-8')
PY

echo "==> unified Wayfire session wrapper (DRM when monitor connected, headless otherwise)"
cat > "$HOME/.local/bin/allinboom-wayfire" <<'SH'
#!/bin/sh
set -eu
export PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin"
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export LANG=zh_CN.UTF-8 LC_ALL=zh_CN.UTF-8 LANGUAGE=zh_CN:zh LC_MESSAGES=zh_CN.UTF-8
export XDG_CURRENT_DESKTOP=XFCE XDG_SESSION_TYPE=wayland XDG_SESSION_DESKTOP=wayfire
export GTK_THEME=Fluent-round-Light-compact
export XCURSOR_THEME=farwing-blank XCURSOR_SIZE=24
export QT_QPA_PLATFORM="wayland;xcb" QT_QPA_PLATFORMTHEME=lxqt
export GDK_BACKEND=wayland,x11
export MOZ_ENABLE_WAYLAND=1 ELECTRON_OZONE_PLATFORM_HINT=wayland
export GTK_IM_MODULE=fcitx QT_IM_MODULE=fcitx XMODIFIERS=@im=fcitx SDL_IM_MODULE=fcitx
export WLR_RENDER_DRM_DEVICE=/dev/dri/renderD130
export WLR_LIBINPUT_NO_DEVICES=1
export LIBSEAT_BACKEND=seatd
connected=0
for s in /sys/class/drm/card0-*/status; do
    [ -e "$s" ] || continue
    case "${s##*/}" in *Writeback*) continue ;; esac
    if [ "$(cat "$s")" = "connected" ]; then connected=1; fi
done
if [ "$connected" = "1" ]; then
    export WLR_BACKENDS=drm,libinput
    export WLR_DRM_DEVICES=/dev/dri/card0
else
    export WLR_BACKENDS=headless,libinput
fi
exec /usr/bin/wayfire "$@"
SH
chmod +x "$HOME/.local/bin/allinboom-wayfire"

cat > "$HOME/.local/bin/allinboom-display-watch" <<'SH'
#!/bin/sh
set -eu
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=$XDG_RUNTIME_DIR/bus}"
state() {
    for s in /sys/class/drm/card0-*/status; do
        [ -e "$s" ] || continue
        case "${s##*/}" in *Writeback*) continue ;; esac
        if [ "$(cat "$s")" = "connected" ]; then echo display; return; fi
    done
    echo headless
}
prev=$(state)
while sleep 1; do
    cur=$(state)
    if [ "$cur" != "$prev" ]; then
        echo "display mode: $prev -> $cur; restarting unified Wayfire session"
        prev=$cur
        systemctl --user restart allinboom-wayfire.service || true
    fi
done
SH
chmod +x "$HOME/.local/bin/allinboom-display-watch"

echo "==> wayfire.ini: headless/NOOP output and decoration ignore rules"
python3 - <<'PY'
from pathlib import Path
p = Path.home() / '.config/wayfire.ini'
if not p.exists():
    raise SystemExit("missing ~/.config/wayfire.ini (Win11 theme config)")
lines = p.read_text(encoding='utf-8').splitlines()
out = []
for line in lines:
    if line.startswith('ignore_views ='):
        line = ('ignore_views = app_id is "chromium" | app_id is "Chromium" | '
                'app_id is "chromium-browser" | app_id is "fai-eye" | '
                'app_id is "opencode" | app_id is "OpenCode" | '
                'app_id contains "wrapper" | title contains "wrapper"')
    out.append(line)
text = '\n'.join(out) + '\n'
for header, mode in [('[output:HEADLESS-1]', '3840x2160@60000'), ('[output:NOOP-1]', '3840x2160@60000')]:
    if header not in text:
        text += f'\n{header}\nmode = {mode}\nposition = 0,0\nscale = 2.000000\n'
p.write_text(text, encoding='utf-8')
PY

echo "==> systemd user units"
mkdir -p "$HOME/.config/systemd/user"
cat > "$HOME/.config/systemd/user/allinboom-wayfire.service" <<'UNIT'
[Unit]
Description=AllinBoom unified Win11 Wayfire desktop (DRM or headless)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=%h/.local/bin/allinboom-wayfire
Restart=on-failure
RestartSec=2
TimeoutStopSec=5
KillMode=control-group

[Install]
WantedBy=default.target
UNIT
cat > "$HOME/.config/systemd/user/allinboom-display-watch.service" <<'UNIT'
[Unit]
Description=AllinBoom display hotplug watcher
After=allinboom-wayfire.service

[Service]
Type=simple
ExecStart=%h/.local/bin/allinboom-display-watch
Restart=always
RestartSec=2

[Install]
WantedBy=default.target
UNIT
cat > "$HOME/.config/systemd/user/farwing-linux-host.service" <<'UNIT'
[Unit]
Description=Farwing Linux Host (attached to unified AllinBoom Wayfire desktop)
After=network-online.target allinboom-wayfire.service
Wants=network-online.target
Requires=allinboom-wayfire.service
PartOf=allinboom-wayfire.service

[Service]
Type=simple
ExecStart=/usr/local/bin/farwing-linux-host run --attach-wayland --width 3840 --height 2160 --fps 60 --bitrate-kbps 40000
Restart=always
RestartSec=3
TimeoutStopSec=5
KillMode=control-group
Environment=RUST_LOG=info
Environment=PATH=/usr/local/bin:/usr/bin:/bin
Environment=LANG=zh_CN.UTF-8
Environment=LC_ALL=zh_CN.UTF-8
Environment=XDG_CURRENT_DESKTOP=XFCE

[Install]
WantedBy=default.target
UNIT

echo "==> retiring legacy X11/VNC desktop scripts"
mkdir -p "$HOME/.local/share/allinboom-retired"
systemctl --user stop allinboom-desktop.service 2>/dev/null || true
for f in "$HOME/.local/bin/allinboom-connect" "$HOME/.local/bin/allinboom-desktop" \
         "$HOME/.config/systemd/user/allinboom-desktop.service"; do
    [ -e "$f" ] && mv -f "$f" "$HOME/.local/share/allinboom-retired/"
done
for d in "$HOME/.config/labwc" "$HOME/.config/labwc.pre-win11.bak" \
         "$HOME/.config/farwing-linux-host/desktop"; do
    [ -e "$d" ] && mv -f "$d" "$HOME/.local/share/allinboom-retired/"
done

echo "==> installing farwing-linux-host"
if [ -x "$linux_host_dir/target/release/farwing-linux-host" ]; then
    sudo install -m 0755 "$linux_host_dir/target/release/farwing-linux-host" /usr/local/bin/farwing-linux-host
fi

export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
[ -S "$XDG_RUNTIME_DIR/bus" ] && export DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus"
systemctl --user stop farwing-linux-host.service 2>/dev/null || true
pkill -f '/usr/local/bin/farwing-linux-host' 2>/dev/null || true
pkill -x wayfire 2>/dev/null || true
sleep 1
rm -f "$XDG_RUNTIME_DIR"/wayland-*
systemctl --user daemon-reload
systemctl --user enable allinboom-wayfire.service allinboom-display-watch.service farwing-linux-host.service >/dev/null
systemctl --user enable pulseaudio.socket pulseaudio.service >/dev/null 2>&1 || true
systemctl --user restart pulseaudio.socket pulseaudio.service 2>/dev/null || true
systemctl --user restart allinboom-wayfire.service
sleep 3
systemctl --user restart allinboom-display-watch.service
systemctl --user restart farwing-linux-host.service
sleep 3
systemctl --user is-active allinboom-wayfire.service allinboom-display-watch.service farwing-linux-host.service
