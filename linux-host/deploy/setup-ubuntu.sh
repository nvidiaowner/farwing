#!/usr/bin/env bash
# Build and install farwing-linux-host on Ubuntu/Debian x86_64 (or any
# non-RK3588 Linux desktop) with a headless labwc desktop and a systemd user
# service. Run as the desktop user (not root); sudo is used for apt/install.
set -euo pipefail

if [ "$(id -u)" -eq 0 ]; then
    echo "Run this script as the desktop user, not root." >&2
    exit 1
fi
if [ "$(uname -s)" != "Linux" ]; then
    echo "This script targets Linux." >&2
    exit 1
fi

start_service=1
for arg in "$@"; do
    case "$arg" in
        --no-service) start_service=0 ;;
        -h|--help)
            echo "Usage: $0 [--no-service]"
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            exit 2
            ;;
    esac
done

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
linux_host_dir="$(cd "$script_dir/.." && pwd)"

echo "==> Installing build and runtime packages"
packages=(
    build-essential pkg-config
    libxkbcommon-dev libgbm-dev libdrm-dev
    labwc wlr-randr wl-clipboard foot ffmpeg
)
if apt-cache show intel-media-va-driver-non-free >/dev/null 2>&1; then
    packages+=(intel-media-va-driver-non-free vainfo)
fi
sudo apt-get update
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "${packages[@]}"

if ! command -v cargo >/dev/null 2>&1 || ! command -v rustc >/dev/null 2>&1; then
    echo "==> Installing Rust toolchain from Ubuntu packages"
    sudo DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends cargo rustc
fi
rust_version="$(rustc --version | awk '{print $2}')"
if [ "$(printf '%s\n' "1.88.0" "$rust_version" | sort -V | head -n1)" != "1.88.0" ]; then
    echo "rustc $rust_version is too old; install Rust >= 1.88 (e.g. via rustup) and rerun." >&2
    exit 1
fi

echo "==> Building farwing-linux-host (release)"
(cd "$linux_host_dir" && cargo build --release)

echo "==> Installing /usr/local/bin/farwing-linux-host"
sudo install -m 0755 "$linux_host_dir/target/release/farwing-linux-host" /usr/local/bin/farwing-linux-host

echo "==> Creating headless labwc desktop profile"
profile="$HOME/.config/farwing-linux-host/desktop"
mkdir -p "$profile/config/labwc"
cat > "$profile/start-labwc" <<'SH'
#!/bin/sh
set -eu
export FW_DESKTOP="$(dirname "$0")"
export XDG_CONFIG_HOME="$FW_DESKTOP/config"
export XDG_CURRENT_DESKTOP=labwc XDG_SESSION_TYPE=wayland
export GDK_BACKEND=wayland,x11
export QT_QPA_PLATFORM="wayland;xcb"
export MOZ_ENABLE_WAYLAND=1
export ELECTRON_OZONE_PLATFORM_HINT=wayland
exec labwc "$@"
SH
chmod +x "$profile/start-labwc"
if [ ! -f "$profile/config/labwc/autostart" ]; then
    cat > "$profile/config/labwc/autostart" <<'SH'
# Applications started inside the Farwing headless Wayland desktop.
foot &
# Examples:
# chromium --ozone-platform=wayland --user-data-dir="$HOME/.config/farwing-linux-host/chromium" &
# foot -e htop &
SH
fi

if [ "$start_service" -eq 1 ]; then
    echo "==> Installing systemd user service"
    unit_dir="$HOME/.config/systemd/user"
    mkdir -p "$unit_dir"
    cat > "$unit_dir/farwing-linux-host.service" <<UNIT
[Unit]
Description=Farwing Linux Host (Wayland)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=/usr/local/bin/farwing-linux-host run --width 1920 --height 1080 --fps 60 --bitrate-kbps 12000 --compositor %h/.config/farwing-linux-host/desktop/start-labwc
Restart=on-failure
RestartSec=3
Environment=RUST_LOG=info

[Install]
WantedBy=default.target
UNIT
    export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
    if [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ] && [ -S "$XDG_RUNTIME_DIR/bus" ]; then
        export DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus"
    fi
    sudo loginctl enable-linger "$USER"
    systemctl --user daemon-reload
    systemctl --user enable farwing-linux-host.service
    systemctl --user restart farwing-linux-host.service
    echo "Service status:"
    systemctl --user --no-pager --lines=5 status farwing-linux-host.service || true
fi

cat <<EOF

Done. Next steps:
  farwing-linux-host selftest --width 1280 --height 720 --frames 30
  farwing-linux-host login --server https://YOUR_SERVER:8443 --username NAME
  farwing-linux-host set-code 123456
  Edit desktop autostart: ~/.config/farwing-linux-host/desktop/config/labwc/autostart
EOF
