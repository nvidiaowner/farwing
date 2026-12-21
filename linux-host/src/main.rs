//! `farwing-linux-host`: Farwing v3 Linux Host.
//!
//! Pipelines:
//! - RK3588: Headless Wayland (`labwc` on Panthor Mali-G610) → `wlr-screencopy` DMA-BUF
//!   → Rockchip RGA3 (BGRA/XRGB → NV12 + scale) → Rockchip MPP (`rkvenc2` H.265/H.264).
//! - Other Linux (e.g. Ubuntu x86_64): Headless Wayland (pixman, `wl_shm`)
//!   → VA-API hardware H.264/HEVC via `ffmpeg` when available, otherwise
//!   software H.264 (`farwing-h264`).
//! Both feed WebRTC (`farwing-rtc-wire` + FCT v1 for Windows / SCTP for Web) and
//! Wayland Virtual Input.

mod audio;
mod camera;
mod clipboard_image;
mod diagnostics;
mod direct;
mod encoder;
mod files;
mod hid_evdev;
mod identity;
mod pointer_input;
mod ports;
mod power;
#[cfg(rk3588)]
mod rkmpp;
mod rtc_session;
mod server_link;
mod terminal;
mod transport;
mod wayland;
mod wire;

use crate::direct::DirectEndpoint;
use crate::encoder::{EncoderChoice, HwCodec, VideoEncoder};
use crate::identity::HostIdentity;
use crate::rtc_session::HostMediaConfig;
use crate::server_link::{ServerApi, spawn_server_presence};
use crate::transport::{channel, fec_policy, rsfec};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(
    name = "farwing-linux-host",
    version,
    about = "Farwing v3 Linux Remote Desktop Host (RKMPP / VA-API / software H.264, Wayland)"
)]
struct Cli {
    /// Custom path to persistent state JSON (default: ~/.config/farwing-linux-host/state.json)
    #[arg(long, global = true)]
    state: Option<PathBuf>,

    /// Video encoder backend (auto = RKMPP on RK3588, VA-API via ffmpeg when available, software H.264 otherwise)
    #[arg(long, global = true, value_enum, default_value_t = EncoderArg::Auto)]
    encoder: EncoderArg,

    /// DRM render node used by the VA-API encoder (default: auto-detect Intel i915/xe render node)
    #[arg(long, global = true)]
    vaapi_device: Option<String>,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum CodecArg {
    Auto,
    Hevc,
    H264,
}

#[derive(Clone, Copy, ValueEnum)]
enum EncoderArg {
    Auto,
    Software,
    Vaapi,
}

#[derive(Subcommand)]
enum Command {
    /// Register & log this Linux host into your existing Farwing server
    Login {
        /// Farwing server URL, e.g. https://farwing.example.com:8443
        #[arg(long)]
        server: String,
        #[arg(long)]
        username: String,
        /// Account password (or pass FARWING_PASSWORD env var)
        #[arg(long)]
        password: Option<String>,
        /// Optional leaf certificate SHA-256 hex fingerprint for self-signed server
        #[arg(long)]
        pin: Option<String>,
        /// Optional custom device name shown in Farwing
        #[arg(long)]
        name: Option<String>,
    },
    /// Start the Farwing host daemon
    Run {
        /// LAN Direct TLS port (default: 28890)
        #[arg(long, default_value_t = farwing_protocol::direct::DEFAULT_PORT)]
        port: u16,
        /// Headless Wayland resolution width
        #[arg(long, default_value_t = 1920)]
        width: u32,
        /// Headless Wayland resolution height
        #[arg(long, default_value_t = 1080)]
        height: u32,
        /// Target frame rate
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// Default bitrate in kbps (when quality=Auto)
        #[arg(long, default_value_t = 10000)]
        bitrate_kbps: u32,
        /// Preferred video codec (auto = HEVC on RK3588, H.264 elsewhere; VA-API also supports HEVC)
        #[arg(long, value_enum, default_value_t = CodecArg::Auto)]
        codec: CodecArg,
        /// Optional temporary/fixed LAN direct access code (PAKE)
        #[arg(long)]
        code: Option<String>,
        /// Disable connecting to the configured Farwing server (LAN direct only)
        #[arg(long)]
        lan_only: bool,
        /// Reuse an already-running WAYLAND_DISPLAY instead of spawning a headless compositor
        #[arg(long)]
        existing_wayland: bool,
        /// Attach to the unified Wayfire session (DRM/NOOP-1 auto output) and manage its display
        #[arg(long)]
        attach_wayland: bool,
        /// Command producing raw S16LE 48 kHz stereo PCM for desktop audio
        /// (env FARWING_AUDIO_SOURCE; "none" keeps audio_0 silent; default auto-detects parec)
        #[arg(long)]
        audio_source: Option<String>,
        /// Headless Wayland compositor binary to spawn (e.g. wayfire or labwc)
        #[arg(long, default_value = "labwc")]
        compositor: String,
        /// Explicit DRM render node (RK3588 DMA-BUF path; ignored by non-DMA-BUF backends)
        #[arg(long)]
        render_node: Option<String>,
    },
    /// Set or clear the LAN direct access code
    SetCode {
        /// Access code (empty string to disable)
        code: String,
    },
    /// Trust a controller device key for passwordless LAN direct connections
    Trust {
        #[arg(long)]
        device_id: String,
        #[arg(long)]
        public_key: String,
        #[arg(long, default_value = "Trusted Controller")]
        name: String,
    },
    /// Print device ID, public key, server login status, and trusted devices
    Status,
    /// Probe local cameras and capture test frames (set FARWING_DEV_CAMERA=synthetic for a generated camera)
    CameraProbe {
        /// Frames to read from each available camera
        #[arg(long, default_value_t = 3)]
        frames: u32,
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Also encode the captured frames through the host video encoder
        #[arg(long)]
        encode: bool,
    },
    /// Run the capture/encode pipeline self-test (RKMPP on RK3588, VA-API or software H.264 elsewhere)
    Selftest {
        #[arg(long, default_value_t = 1920)]
        width: u32,
        #[arg(long, default_value_t = 1080)]
        height: u32,
        #[arg(long, default_value_t = 30)]
        frames: u32,
        #[arg(long, default_value = "labwc")]
        compositor: String,
        #[arg(long)]
        render_node: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    transport::init_rustls_provider();
    let cli = Cli::parse();
    let encoder_choice = match cli.encoder {
        EncoderArg::Auto => EncoderChoice::Auto,
        EncoderArg::Software => EncoderChoice::Software,
        EncoderArg::Vaapi => EncoderChoice::Vaapi,
    };
    encoder::configure(encoder_choice, cli.vaapi_device.clone())?;
    let host = HostIdentity::load_or_create(cli.state)?;

    match cli.cmd {
        Command::Login {
            server,
            username,
            password,
            pin,
            name,
        } => {
            if let Some(n) = name {
                host.update(|s| s.device_name = n)?;
            }
            let pwd = match password.or_else(|| std::env::var("FARWING_PASSWORD").ok()) {
                Some(p) if !p.is_empty() => p,
                _ => bail!("pass --password <PASS> or set FARWING_PASSWORD"),
            };
            let api = ServerApi::new(&server, pin, host.clone())?;
            let acc = api.login(&username, &pwd).await?;
            println!("Login OK!");
            println!("  Server:    {}", acc.url);
            println!("  Account:   {} ({})", acc.username, acc.user_id);
            println!("  Device ID: {}", host.device_id);
            println!("  Name:      {}", host.device_name());
        }
        Command::SetCode { code } => {
            host.update(|s| {
                s.assist_code = if code.trim().is_empty() {
                    None
                } else {
                    Some(code.trim().to_owned())
                };
            })?;
            println!("Updated assist code.");
        }
        Command::Trust {
            device_id,
            public_key,
            name,
        } => {
            host.add_trusted(device_id.clone(), public_key, name)?;
            println!("Trusted controller device {device_id}");
        }
        Command::Status => {
            let st = host.snapshot();
            println!("Device Name: {}", st.device_name);
            println!("Device ID:   {}", host.device_id);
            println!("Public Key:  {}", host.public_key);
            println!(
                "Assist Code: {}",
                st.assist_code.as_deref().unwrap_or("<disabled>")
            );
            match st.server {
                Some(s) => println!("Server:      {} (user: {})", s.url, s.username),
                None => println!("Server:      <not logged in>"),
            }
            println!(
                "Caches:      own={} friend={} trusted={}",
                st.own_devices.len(),
                st.friend_devices.len(),
                st.trusted_devices.len()
            );
        }
        Command::CameraProbe { frames, json, encode } => {
            run_camera_probe(frames, json, encode)?;
        }
        Command::Selftest {
            width,
            height,
            frames,
            compositor,
            render_node,
        } => {
            run_selftest(&compositor, width, height, frames, render_node)?;
        }
        Command::Run {
            port,
            width,
            height,
            fps,
            bitrate_kbps,
            codec,
            code,
            lan_only,
            existing_wayland,
            attach_wayland,
            audio_source,
            compositor,
            render_node,
        } => {
            if let Some(c) = code {
                host.update(|s| s.assist_code = Some(c))?;
            }
            let render_node =
                render_node.unwrap_or_else(wayland::detect_panthor_render_node);

            // Attach to the unified session-level Wayfire (DRM with NOOP-1
            // fallback output), or spawn a private headless compositor.
            let _compositor = if existing_wayland || attach_wayland {
                None
            } else {
                let (init_w, init_h, init_scale) = if let Some(saved) = host.last_display() {
                    tracing::info!(
                        width = saved.width,
                        height = saved.height,
                        scale = saved.scale,
                        "restoring saved controller display settings"
                    );
                    (saved.width, saved.height, saved.scale)
                } else {
                    (width, height, wayland::recommended_scale_for(height))
                };
                let comp = wayland::HeadlessCompositor::spawn(
                    &compositor,
                    init_w,
                    init_h,
                    fps,
                    init_scale,
                    &render_node,
                )?;
                unsafe {
                    std::env::set_var("XDG_RUNTIME_DIR", &comp.runtime_dir);
                    std::env::set_var("WAYLAND_DISPLAY", &comp.wayland_display);
                }
                Some(comp)
            };
            if attach_wayland {
                let wayland_display = wayland::find_existing_wayland_display(
                    std::time::Duration::from_secs(12),
                )?;
                unsafe {
                    std::env::set_var("WAYLAND_DISPLAY", &wayland_display);
                }
                tracing::info!(wayland_display = %wayland_display, "attached to existing Wayland session");
                if let Some(saved) = host.last_display()
                    && let Err(error) = wayland::apply_output_mode(
                        saved.width,
                        saved.height,
                        fps,
                        saved.scale,
                    )
                {
                    tracing::warn!(%error, "applying saved display settings to existing compositor failed");
                }
            }

            let preferred_codec = match codec {
                CodecArg::Auto => Some(HwCodec::preferred()),
                CodecArg::Hevc => {
                    if !HwCodec::Hevc.supported() {
                        tracing::warn!(
                            "HEVC is not available with the current encoder backend; using H.264"
                        );
                    }
                    Some(HwCodec::Hevc)
                }
                CodecArg::H264 => Some(HwCodec::H264),
            };
            let media_cfg = HostMediaConfig {
                headless: !existing_wayland || attach_wayland,
                render_node: render_node.clone(),
                preferred_codec,
                default_fps: fps,
                default_bitrate_kbps: bitrate_kbps,
                audio_source: audio_source.or_else(|| std::env::var("FARWING_AUDIO_SOURCE").ok()),
            };

            let cancel = CancellationToken::new();

            // 1. Always start LAN Direct TLS 1.3 + LAN Multicast Discovery.
            let direct = DirectEndpoint::start(host.clone(), media_cfg.clone(), port).await?;

            // 2. If logged into user's Farwing server (and not --lan-only), maintain WSS presence.
            if !lan_only {
                if let Some(account) = host.server_account() {
                    spawn_server_presence(
                        host.clone(),
                        account,
                        media_cfg.clone(),
                        cancel.child_token(),
                    );
                } else {
                    tracing::info!(
                        "no Farwing server login configured (run `farwing-linux-host login ...` to connect to your server); LAN direct is active on TCP {}",
                        direct.port
                    );
                }
            }

            tracing::info!(
                device_id = %host.device_id,
                direct_port = direct.port,
                %render_node,
                "farwing-linux-host running; press Ctrl-C to stop"
            );

            tokio::signal::ctrl_c().await?;
            tracing::info!("shutting down farwing-linux-host...");
            cancel.cancel();
            drop(direct);
        }
    }

    Ok(())
}

fn run_camera_probe(frames: u32, json: bool, encode: bool) -> Result<()> {
    use crate::camera::{CameraSource, FRAME_PIXEL_FORMAT, default_mode, display_id, enumerate_cameras};
    use crate::encoder::{FrameControl, HwCodec, VideoEncoder};
    let cameras = enumerate_cameras();
    if json {
        let list: Vec<_> = cameras
            .iter()
            .map(|camera| {
                serde_json::json!({
                    "id": camera.id,
                    "display_id": display_id(&camera.id),
                    "name": camera.name,
                    "unavailable": camera.unavailable,
                    "modes": camera.modes.iter().map(|m| serde_json::json!({
                        "width": m.width,
                        "height": m.height,
                        "fps": m.fps(),
                        "format": m.format.code(),
                    })).collect::<Vec<_>>(),
                    "controls": camera.controls.iter().map(|c| serde_json::json!({
                        "kind": c.kind,
                        "min": c.minimum,
                        "max": c.maximum,
                        "step": c.step,
                        "default": c.default_value,
                        "value": c.value,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        if cameras.iter().any(|c| c.unavailable.is_none()) {
            // Capture results go to stderr in JSON mode so stdout stays a list.
        }
    } else {
        println!("Cameras: {}", cameras.len());
        for camera in &cameras {
            println!(
                "camera id={} display_id={} name={:?} unavailable={:?}",
                camera.id,
                display_id(&camera.id),
                camera.name,
                camera.unavailable.as_deref().unwrap_or("")
            );
            for mode in &camera.modes {
                println!(
                    "  mode {}x{}@{}fps format={}",
                    mode.width,
                    mode.height,
                    mode.fps(),
                    mode.format.code()
                );
            }
            for control in &camera.controls {
                println!(
                    "  control kind={} range={}..{} step={} default={} value={}",
                    control.kind,
                    control.minimum,
                    control.maximum,
                    control.step,
                    control.default_value,
                    control.value
                );
            }
        }
    }
    for camera in &cameras {
        let Some(mode) = default_mode(&camera.modes) else {
            if !json {
                println!(
                    "capture id={} skipped={}",
                    camera.id,
                    camera
                        .unavailable
                        .as_deref()
                        .unwrap_or("no supported capture mode")
                );
            }
            continue;
        };
        let mut source = match CameraSource::open(&camera.id, mode) {
            Ok(source) => source,
            Err(error) => {
                if !json {
                    println!("capture id={} error={error:#}", camera.id);
                }
                continue;
            }
        };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let encode_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut encoder = if encode {
            let codec = if HwCodec::Hevc.supported() {
                HwCodec::Hevc
            } else {
                HwCodec::H264
            };
            let bitrate_kbps = crate::camera::default_bitrate_kbps(mode.width, mode.height, mode.fps());
            match VideoEncoder::new(
                mode.width,
                mode.height,
                mode.fps().clamp(15, 60),
                bitrate_kbps * 1000,
                codec,
            ) {
                Ok(enc) => Some(enc),
                Err(error) => {
                    if !json {
                        println!(
                            "encode id={} init_error={error:#}",
                            camera.id
                        );
                    }
                    None
                }
            }
        } else {
            None
        };
        let started = Instant::now();
        let mut got = 0u32;
        let mut bytes = 0usize;
        let mut last_size = (0u32, 0u32);
        let mut timeouts = 0u32;
        let mut error = None;
        let mut encode_ms = 0u128;
        let mut encoded_ok = 0u32;
        let mut encoded_bytes = 0usize;
        for _ in 0..frames {
            if encoder.is_none() {
                match source.read_frame(std::time::Duration::from_millis(1000), &cancel) {
                    Ok(Some(frame)) => {
                        got += 1;
                        bytes += frame.bgra.len();
                        last_size = (frame.width, frame.height);
                    }
                    Ok(None) => timeouts += 1,
                    Err(e) => {
                        error = Some(format!("{e:#}"));
                        break;
                    }
                }
                continue;
            }
            let enc = encoder.as_mut().unwrap();
            let allow_dmabuf = enc.supports_bgr3_dmabuf();
            let control = FrameControl {
                keyframe: encoded_ok == 0,
                ..Default::default()
            };
            let mut stats: Option<(usize, (u32, u32))> = None;
            let mut encode_elapsed = std::time::Duration::ZERO;
            let mut result = None;
            let read = source.read_frame_with(
                std::time::Duration::from_millis(1000),
                &cancel,
                allow_dmabuf,
                |view| {
                    let t0 = Instant::now();
                    result = Some(match view {
                        crate::camera::CameraFrameView::Bgr3Dmabuf {
                            fd,
                            width,
                            height,
                            stride,
                        } => {
                            stats = Some((
                                stride as usize * height as usize,
                                (width, height),
                            ));
                            enc.encode_bgr3_dmabuf(fd, width, height, stride, control)
                        }
                        crate::camera::CameraFrameView::Bgra(frame) => {
                            stats = Some((frame.bgra.len(), (frame.width, frame.height)));
                            enc.encode_shm(
                                &frame.bgra,
                                frame.width,
                                frame.height,
                                frame.width * 4,
                                FRAME_PIXEL_FORMAT,
                                false,
                                control,
                                &encode_cancel,
                            )
                        }
                    });
                    encode_elapsed += t0.elapsed();
                    Ok(())
                },
            );
            match read {
                Ok(true) => {
                    got += 1;
                    if let Some((size, dims)) = stats {
                        bytes += size;
                        last_size = dims;
                    }
                    encode_ms += encode_elapsed.as_millis();
                    match result {
                        Some(Ok(Some(encoded))) => {
                            encoded_ok += 1;
                            encoded_bytes += encoded.data.len();
                        }
                        Some(Ok(None)) => {}
                        Some(Err(e)) => {
                            error = Some(format!("encode: {e:#}"));
                            break;
                        }
                        None => {
                            error = Some("camera callback produced no frame".to_owned());
                            break;
                        }
                    }
                }
                Ok(false) => timeouts += 1,
                Err(e) => {
                    error = Some(format!("{e:#}"));
                    break;
                }
            }
        }
        let elapsed_ms = started.elapsed().as_millis();
        let line = format!(
            "capture id={} label={} mode={}x{}@{} got={} timeouts={} bytes={} elapsed_ms={} size={}x{} encode_ok={} encode_ms={} encoded_bytes={} error={:?}",
            camera.id,
            source.label(),
            mode.width,
            mode.height,
            mode.fps(),
            got,
            timeouts,
            bytes,
            elapsed_ms,
            last_size.0,
            last_size.1,
            encoded_ok,
            encode_ms,
            encoded_bytes,
            error
        );
        if json {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }
    Ok(())
}

fn run_selftest(
    compositor: &str,
    width: u32,
    height: u32,
    frames: u32,
    render_node: Option<String>,
) -> Result<()> {
    let render_node = render_node.unwrap_or_else(wayland::detect_panthor_render_node);
    println!(
        "=== Farwing Linux Host Pipeline Selftest ({}) ===",
        encoder::backend_description()
    );
    println!("Render node: {render_node} (compositor: {compositor})");
    let comp = wayland::HeadlessCompositor::spawn(compositor, width, height, 60, 100, &render_node)?;
    unsafe {
        std::env::set_var("XDG_RUNTIME_DIR", &comp.runtime_dir);
        std::env::set_var("WAYLAND_DISPLAY", &comp.wayland_display);
    }

    let mut wl = wayland::WaylandBackend::connect(&render_node)?;
    let (ow, oh, ohz) = wl.output_size();
    println!(
        "Wayland headless output: {ow}x{oh}@{ohz}Hz (dmabuf={})",
        wl.using_dmabuf()
    );

    for codec in [HwCodec::Hevc, HwCodec::H264] {
        if !codec.supported() {
            println!(
                "  [{:<14}] skipped (not supported by this host build)",
                codec.name()
            );
            continue;
        }
        let mut enc = VideoEncoder::new(ow, oh, 60, 10_000_000, codec)
            .with_context(|| format!("create {:?}", codec))?;
        let t0 = Instant::now();
        let mut total_bytes = 0usize;
        let mut idr_count = 0u32;
        let mut dmabuf_frames = 0u32;
        let mut shm_frames = 0u32;
        let mut rtp_pkts_total = 0usize;
        let mut encoded_frames = 0u32;
        let mut h264_payloader = webrtc::rtp::codecs::h264::H264Payloader::default();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let pipeline = encoder::use_rk_dmabuf() && ow >= 3840 && oh >= 2160 && wl.using_dmabuf();
        for i in 0..frames + u32::from(pipeline) {
            let control = encoder::FrameControl {
                keyframe: i == 0,
                ..Default::default()
            };
            let encoded = if i == frames {
                wl.discard_prefetch();
                enc.flush_pending()?
            } else {
                let frame = wl.capture_frame(true, &cancel)?;
                match frame {
                    wayland::CapturedFrame::DmaBuf {
                        fd,
                        slot,
                        width,
                        height,
                        stride,
                        format,
                        y_invert,
                    } => {
                        dmabuf_frames += 1;
                        if pipeline {
                            if i + 1 < frames {
                                wl.prefetch_next(true, &cancel, slot, None)?;
                            }
                            enc.pipeline_dmabuf(fd, width, height, stride, format, y_invert, control)?
                        } else {
                            enc.encode_dmabuf(
                                fd,
                                width,
                                height,
                                stride,
                                format,
                                y_invert,
                                control,
                                &cancel,
                            )?
                        }
                    }
                    wayland::CapturedFrame::Shm {
                        data,
                        width,
                        height,
                        stride,
                        format,
                        y_invert,
                    } => {
                        shm_frames += 1;
                        enc.encode_shm(
                            data,
                            width,
                            height,
                            stride,
                            format,
                            y_invert,
                            control,
                            &cancel,
                        )?
                    }
                }
            };
            let Some(encoded) = encoded else { continue };
            if encoded.data.is_empty() {
                continue;
            }
            encoded_frames += 1;
            total_bytes += encoded.data.len();
            if encoded.is_idr {
                idr_count += 1;
            }
            let pkts = match codec {
                HwCodec::Hevc => wire::hevc_rtp_payloads(1160, &encoded.data)?,
                HwCodec::H264 => {
                    use webrtc::rtp::packetizer::Payloader;
                    h264_payloader.payload(1160, &bytes::Bytes::from(encoded.data))?
                }
            };
            rtp_pkts_total += pkts.len();
        }
        if encoder::use_rk_dmabuf() {
            anyhow::ensure!(
                encoded_frames == frames,
                "expected {frames} packets, encoded {encoded_frames}"
            );
        } else {
            anyhow::ensure!(
                encoded_frames > 0 && total_bytes > 0 && idr_count > 0 && rtp_pkts_total > 0,
                "{} selftest produced no video",
                codec.name()
            );
        }
        let elapsed = t0.elapsed().as_secs_f64();
        let fps = f64::from(encoded_frames) / elapsed.max(0.001);
        println!(
            "  [{:<14}] {} frames in {:.2}s ({:.1} fps) | total={} KiB | idr={} | rtp_pkts={} | dmabuf_frames={} | shm_frames={}",
            codec.name(),
            encoded_frames,
            elapsed,
            fps,
            total_bytes / 1024,
            idr_count,
            rtp_pkts_total,
            dmabuf_frames,
            shm_frames
        );
    }

    // Verify virtual input injection flushes cleanly.
    wl.apply_input(wayland::InputCommand::MouseAbsolute { x: 0.5, y: 0.5 });
    wl.apply_input(wayland::InputCommand::ReleaseAll);
    wl.flush()?;
    println!("Wayland virtual pointer/keyboard smoke check: OK");
    println!("=== SELFTEST PASSED ===");
    Ok(())
}
