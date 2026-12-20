# Farwing Linux Host

Native **Farwing Protocol v3** host daemon for Linux, using a headless Wayland
compositor (`labwc` by default) for capture and virtual pointer/keyboard input.

## Encoder backends

| Platform | Backend | Codecs | Capture |
| --- | --- | --- | --- |
| RK3588 (aarch64) | Rockchip RGA3 + RKMPP hardware | HEVC (preferred), H.264 | GBM DMA-BUF zero-copy, `wl_shm` fallback |
| Ubuntu/Debian x86_64 (or other non-RK Linux) | VA-API hardware via an `ffmpeg` child process | H.264 (preferred), HEVC | `wl_shm` (pixman headless renderer) |
| Any Linux without VA-API/ffmpeg | Portable `farwing-h264` software encoder | H.264 | `wl_shm` |

Backend selection is automatic (`--encoder auto`). Override with
`--encoder vaapi` or `--encoder software`; choose a VA-API node explicitly with
`--vaapi-device /dev/dri/renderD129` (the default prefers Intel `i915`/`xe`
render nodes). If software encoding is active, HEVC is not advertised to
controllers and they fall back to H.264.

## Touch and pen input

`farwing-linux-host` advertises `touch` and `pen` in `HELLO.features`. Native
Windows controllers and touch browsers then send `TOUCH` / `PEN` frames.

Each session opens a `uinput` multi-touch device named **Farwing Virtual
Touchscreen** (protocol B slots, pressure, `INPUT_PROP_DIRECT`). The wlroots
compositor must include the `libinput` backend (headless/DRM sessions in
`deploy/setup-wayfire-desktop.sh` use `headless,libinput` or `drm,libinput`) so
the hotplugged device reaches Wayfire and applications as native touch events.

`/dev/uinput` must be writable by the service user (group `input`). Install the
udev rule used by the setup scripts:

```bash
echo 'KERNEL=="uinput", SUBSYSTEM=="misc", GROUP="input", MODE="0660", OPTIONS+="static_node=uinput"' \
  | sudo tee /etc/udev/rules.d/60-farwing-uinput.rules
```

Without uinput permission the host falls back to pointer emulation (single
finger drag/click, pen tip/barrel, two-finger scroll wheel). Malformed frames
and lost control always release every contact and synthetic button.

## Ubuntu quick start (x86_64)

Tested on Ubuntu 26.04 with an Intel N95 (Alder Lake-N UHD Graphics, i915).

```bash
# One-step install: dependencies, release build, headless labwc profile and
# systemd user service (auto-detects VA-API via ffmpeg).
sudo apt-get update
./deploy/setup-ubuntu.sh
# or only build/install dependencies without the service:
./deploy/setup-ubuntu.sh --no-service
```

Manual build/run:

```bash
sudo apt-get install -y build-essential pkg-config libxkbcommon-dev \
  libgbm-dev libdrm-dev labwc wlr-randr wl-clipboard foot ffmpeg \
  intel-media-va-driver-non-free vainfo cargo rustc
cd linux-host
cargo build --release

# Capture -> encode -> RTP self-test (hardware on RK3588, VA-API if available,
# otherwise software H.264).
./target/release/farwing-linux-host selftest --width 1280 --height 720 --frames 30
./target/release/farwing-linux-host --encoder software selftest --width 1280 --height 720 --frames 30

# Login to your Farwing server (optional; LAN direct works without it)
./target/release/farwing-linux-host login --server https://YOUR_SERVER:8443 --username NAME
./target/release/farwing-linux-host set-code 123456

# Run: headless labwc @1080p60 + LAN direct TCP 28890 + discovery + server WSS
./target/release/farwing-linux-host run --width 1920 --height 1080 --fps 60 --bitrate-kbps 12000
```

`rustc` must be >= 1.88 (Ubuntu 26.04 ships 1.93). On older Ubuntu releases
install a current Rust toolchain with rustup first.

### VA-API notes

* VA-API encoding requires `ffmpeg` in `PATH` (or `FARWING_FFMPEG=/path/to/ffmpeg`)
  and a DRM render node. `--encoder auto` falls back to software H.264 when either
  is missing; `--encoder vaapi` fails fast with a clear error instead.
* On Intel N95/N100/N150 (Alder Lake-N UHD Graphics) VA-API provides hardware
  H.264 and HEVC (Main/Main10) encoding; AV1 is decode-only.
* Bitrate/fps changes and keyframe requests restart the ffmpeg VA-API process;
  the fresh process always starts with an IDR frame (one-frame priming delay).

### Headless desktop applications

The host spawns its own headless Wayland compositor, so applications must be
started inside that session. `deploy/setup-ubuntu.sh` creates a labwc wrapper at
`~/.config/farwing-linux-host/desktop/start-labwc` with autostart entries in
`~/.config/farwing-linux-host/desktop/config/labwc/autostart` (starts `foot` by
default). Pass it to the host with:

```bash
farwing-linux-host run --compositor "$HOME/.config/farwing-linux-host/desktop/start-labwc"
```

On RK3588, `./deploy/setup-wayfire-desktop.sh` installs the unified AllinBoom
Win11 Wayfire session: `allinboom-wayfire.service` runs Wayfire with
`headless,libinput` when no monitor is connected and `drm,libinput` when an
HDMI/DP connector is live; `allinboom-display-watch.service` restarts the
session on monitor hotplug. `farwing-linux-host.service` uses
`--attach-wayland` to connect to that running session and manage its output
via `wlr-randr`. The script also installs the uinput rule and makes the
Chromium launcher use the native Wayland wrapper; legacy X11/VNC desktop
scripts are moved to `~/.local/share/allinboom-retired/`.

`--attach-wayland` discovers the existing Wayland socket, applies saved
resolution/scale to its first output, and keeps `DISPLAY_CONFIG` enabled.
`--existing-wayland` remains the passive variant that does not manage display
settings.

## File transfer and clipboard files

The host advertises `files` and `clipboard.files` in `HELLO`. Windows and web
controllers can browse the host filesystem (common places plus `/`), create,
rename and delete entries, upload and download files or folders with resume,
and exchange copied files through the clipboard.

* `FILE` requests and `TRANSFER`/`FLOW` frames use the ordered BULK channel
  and, for transfers over 10 MiB, optional secondary WebRTC lanes. The host
  advertises `files.dual-lane` (legacy desktop + TURN relay) and
  `files.independent-lanes` (separate direct and relay peers), answers
  `RelayOffer` with `RelayAnswer` on SESSION (`file-direct`/`file-relay`
  negotiated data channel 0), assigns one-based chunk `sequence` numbers when
  a dual path is selected, alternates chunks across both lanes for large
  files, and reorders upload chunks arriving on different lanes before
  writing. Clipboard file transfers stay on the desktop BULK channel
  (`clipboard.file-lanes` is not advertised).
* Received clipboard files are saved under
  `~/Downloads/Farwing Clipboard/<timestamp>-<offer>/` and then offered to
  local applications as a `text/uri-list` selection via `wl-copy`.
* Files copied by local applications (`text/uri-list` via `wl-paste`) are
  exported to the controller on demand; large single files can hand off to the
  controller's transfer task.
* Clipboard-file exchange and file operations require both `clipboard` and
  `files` grants (or `files` for the file manager). Partial uploads live in
  `~/.local/share/farwing-linux-host/file-receive/` and hidden
  `.<name>.<task>.downloading` files inside the destination folder, enabling
  resume after a pause or reconnect.

### Clipboard images and large payloads

Image clipboard entries are synchronized in both directions. Local Wayland
`image/png` data is offered to controllers as Windows `CF_DIBV5`, `CF_DIB`
and `PNG`; controller images (`PNG`, `CF_DIBV5` or `CF_DIB`) are converted to
PNG and placed on the Wayland clipboard with `wl-copy --type image/png`.
Clipboard transfers larger than the initial 4 MiB credit use `FLOW` frames on
the BULK channel, so screenshots and file clipboard reads can exceed the
initial window.

## Desktop audio (`audio_0`)

The host sends Opus RTP on the negotiated `audio_0` track. Capture is
delegated to a command that writes raw **S16LE, 48 kHz, stereo** PCM frames
(3840 bytes = 20 ms). `libopus.so.0` is loaded at runtime with `dlopen`, so no
libopus development package is needed to build the host.

* Default: if `parec` is in `PATH`, the host records the PulseAudio/PipeWire
  default sink monitor automatically
  (`parec --raw --format=s16le --rate=48000 --channels=2 --device=@DEFAULT_MONITOR@`).
  `deploy/setup-wayfire-desktop.sh` installs `pulseaudio`, `pulseaudio-utils`
  and `libasound2-plugins`, enables the user PulseAudio service, and Debian's
  ALSA→PulseAudio hook routes ALSA applications to the same default sink.
* Override with `--audio-source '<command>'` or `FARWING_AUDIO_SOURCE`:
  * PulseAudio: `parec --raw --format=s16le --rate=48000 --channels=2 --device=@DEFAULT_MONITOR@`
  * ALSA: `arecord -q -D hw:1,0 -f S16_LE -r 48000 -c 2 -t raw`
  * Disable capture explicitly with `none` or `silent`.
* If no capture source is available, the host logs a notice once and keeps
  `audio_0` silent; remote desktop, files and clipboard keep working.

## Audio quality negotiation

The host publishes the active Opus encoder state (`AudioState{revision, kbps,
effective_bps}`) on the SESSION channel after the initial grants are sent. A
controller may request `64`, `128`, `192` or `256` kbps with an `AudioRequest`;
the host adjusts the live Opus encoder bitrate through a C shim around
`opus_encoder_ctl` (the variadic call must stay variadic on aarch64), bumps the
revision and replies with the new `AudioState`, or returns `PeerError` for an
unsupported rate. Audio is enabled by the default grants (`caps::AUDIO`).

## Port forwarding (TUNNEL / DGRAM)

The host advertises the `ports` device capability and device policy, and
accepts `caps::PORTS` sessions on the `farwing.tunnel.v2` and
`farwing.dgram.v2` data channels. TCP streams use per-stream credit (`FLOW`
with `channel = TUNNEL`, initial 4 MiB, `PORT` data frames up to 64 KiB - 64)
with independent half-close; UDP associations use unreliable
`PORT_DATAGRAM` frames with a 60 s idle timeout. The host resolves target
names itself (5 s), connects only to unicast addresses (10 s timeout), limits
active streams to 64, rejects unspecified/multicast/broadcast targets, and
answers `TURNED_OFF` resets when `caps::PORTS` is revoked.

## Remote power

With the `power` device capability/policy enabled, `power.request` pushes on
the presence WSS trigger a passwordless-sudo preflight, report the accepted
result to `POST /api/v2/power/{request_id}/result`, then run
`sudo -n systemctl poweroff --no-block` or `reboot --no-block`. Requests are
deduplicated by UUID, serialized to one at a time, and `wake` requests for an
online host are rejected with code `-1`.

## Video loss recovery (`video.recovery`)

The host declares `video.recovery` and writes the 6-byte
`urn:farwing:rtp-hdrext:frame-meta` extension on the first RTP packet of every
video frame with monotonic frame ids and a new epoch whenever the encoder is
recreated. Controller `VideoFeedback` arrives on the FCT control stream (and
is also accepted as a SESSION push).

On the RKMPP hardware backend (`native_ltr=true`), the C shim configures two
long-term reference slots (`MppEncRefCfg` with `max_ltr=2`), keyframes are
forced as IDR + LTR slot 0, and once the controller acknowledges the current
epoch a periodic P frame is marked as LTR candidate slot 1. When the
controller reports unrecoverable loss with `VideoFeedback{recover}`, the next
frame is encoded as a non-IDR recovery P frame referencing a controller-held
LTR slot; its frame metadata carries `RECOVERY|REF_LTR` and the referenced
`frame_id`. If no confirmed slot is available, or the request lands on a
natural IDR/encoder error, the host replies with a keyframe and reports the
actual frame type. Hardware decode tests on RK3588 confirm H.264 and HEVC
recovery frames decode cleanly after dropping the intervening frames.

VA-API and software H.264 backends report `native_ltr=false`; they emit plain
keyframes and recovery requests fall back to an IDR via the existing
NACK/PLI/FIR path.

## Remote diagnostics bundle

The SESSION channel answers `DIAGNOSTICS` v2 (`Status`, `Request`, `Cancel`)
when the session holds `caps::DIAGNOSTICS`. The host builds an in-memory
standard ZIP (stored entries) containing `README.txt`, `summary.json`
(version, OS, grants, video/audio state, capabilities) and up to 4 MiB of the
recent `farwing-linux-host` service journal with local home paths redacted. It
never includes state files, tokens, clipboard data, screenshots or arbitrary
remote paths. `Ready{size, sha256, logs, warnings}` is answered on SESSION and
the archive streams as `TRANSFER{kind: DIAGNOSTICS}` on BULK, paced by the
controller's `FLOW{kind: DIAGNOSTICS}` credits; cancellation and concurrent
requests (`BUSY`) are handled while preparing or sending.

## Rich text clipboard

The clipboard offer includes `HTML Format` (Windows CF_HTML with byte-offset
headers) when the Wayland clipboard provides `text/html`, `Rich Text Format`
when it provides `text/rtf`, and plain Unicode text when present. Incoming
controller offers prefer rich text over plain text: `HTML Format`/`text/html`
is converted to HTML and placed on the Wayland clipboard as `text/html`;
`Rich Text Format`/`text/rtf` is placed as `text/rtf`. Images and clipboard
files retain their existing priority.

## Remote cameras (`camera`)

The host advertises the `camera` capability and device policy, declares the
`camera` HELLO feature, and accepts `Purpose::Camera` sessions (requiring
`caps::CAMERA`) alongside desktop sessions that hold the camera grant. It
lists V4L2 capture nodes from `/dev/video*` in `Displays` (`DisplayKind::Camera`)
and `Cameras` pushes, answers `CameraRequest` (`Params`/`Reset`/`Adjust` with
`Cameras`), and switches `video_0` to a camera when `Capture` names its display
ID. Camera sessions expose no desktop display, and camera frames are encoded at
the camera mode's resolution and rate through the existing RKMPP/software
`encode_shm` path with LTR frame control intact.

V4L2 enumeration and capture live in `csrc/camera_shim.c` (multi-planar and
single-planar MMAP capture; NV12, YUYV and BGR3; standard V4L2 picture
adjustments). The `rk_hdmirx` HDMI receiver follows the Rockchip BSP/Radxa
HDMI RX documentation: `/dev/video0` is a Video Capture Multiplanar streaming
node; its input timing comes from `VIDIOC_QUERY_DV_TIMINGS` (4K sources report
3840x2160 at ~59.99 fps with a 593.968 MHz pixel clock), and the BSP driver
exposes/accepts packed BGR3 (`V4L2_PIX_FMT_BGR24`) capture. While the source is
off or renegotiating timing, `QUERY_DV_TIMINGS` fails and the camera is listed
unavailable with `No HDMI input signal`; the inventory is re-probed and
`Displays`/`Cameras` are pushed to the controller within a couple of seconds
when the signal locks or is unplugged again (hot-plug, no restart).

On RK3588 the BGR3 V4L2 buffers are exported with `VIDIOC_EXPBUF` and passed
as DMA-BUF fds to `rk_enc_encode_bgr3_dmabuf`, which lets RGA convert BGR3
straight into the encoder's NV12 MppBuffer before RKMPP encodes it (no CPU
BGRA round-trip; measured ~10 ms for RGA at 4K). Other sources/formats use the
CPU conversion path (row-parallel for large frames) and `encode_shm`. MJPEG
cameras fall back to an uncompressed format when the device offers one; no
JPEG decoder is linked. Cameras that are busy or permission-denied are listed
with their reason, and controls the device does not support are omitted.

For hosts without camera hardware (and automated tests), set
`FARWING_DEV_CAMERA=synthetic` to list a generated 1280x720@30 camera instead of
the machine's nodes. `farwing-linux-host camera-probe [--frames N] [--json]`
prints the enumerated cameras and captures test frames from each available
camera; run it with the environment variable set to exercise the synthetic
source and the full BGRA conversion path.

## RK3588 hardware build

The RK3588 path is unchanged and remains the default on Linux aarch64:

```bash
cd linux-host
cargo build --release
./target/release/farwing-linux-host selftest
./target/release/farwing-linux-host run --width 2560 --height 1440 --fps 60 --bitrate-kbps 16000
```

Requires the Rockchip MPP/RGA libraries under `/usr/local/lib` and headers under
`/usr/local/include` (as before). `--encoder software` forces the portable
software H.264 path even on aarch64.
