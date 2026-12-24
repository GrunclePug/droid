//! Per-instance supervisor daemon managing QEMU, private D-Bus, scanout capture, ADB, and IPC.

use std::env;
use std::fs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use log::{info, warn};

use crate::adb::AdbClient;
use crate::backend::qemu::QemuBackend;
use crate::backend::{Backend, StartOptions};
use crate::config::DisplayMode;
use crate::dbus_client::{DisplayCommand, QemuDisplayClient, ScanoutEvent, ShmFramebuffer};
use crate::input::TouchKind;
use crate::instance::{live_status, load_instance};
use crate::ipc::{
    IpcPayload, IpcRequest, IpcResponse, LiveStatus, read_request, send_request, write_response,
};
use crate::keymap::resolve_android_key_name;
use crate::paths::{AppPaths, write_atomic};

/// Spawn a detached background supervisor process (`droid __supervise <name>`) and wait until
/// its Unix control socket responds to `IpcRequest::Status`.
pub fn start_instance_daemon(
    paths: &AppPaths,
    name: &str,
    options: StartOptions,
) -> Result<LiveStatus> {
    let _cfg = load_instance(paths, name)?;
    if let Some(status) = live_status(paths, name) {
        return Ok(status);
    }

    let exe = env::current_exe().context("locate current droid binary")?;
    let log_dir = paths.instance_log_dir(name);
    fs::create_dir_all(&log_dir)
        .with_context(|| format!("create log dir {}", log_dir.display()))?;
    let sup_log =
        fs::File::create(log_dir.join("supervisor.log")).context("create supervisor log file")?;
    let sup_err = sup_log.try_clone().context("clone supervisor log handle")?;

    let mut cmd = Command::new(exe);
    if let Some(root) = &paths.root_override {
        cmd.arg("--root").arg(root);
    }
    cmd.arg("__supervise").arg(name);
    if options.headless {
        cmd.arg("--headless");
    }
    if options.no_audio {
        cmd.arg("--no-audio");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(sup_log))
        .stderr(Stdio::from(sup_err));

    let mut child = cmd.spawn().context("spawn detached instance supervisor")?;

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Some(status) = live_status(paths, name) {
            return Ok(status);
        }
        if let Ok(Some(exit)) = child.try_wait() {
            let log_text = fs::read_to_string(log_dir.join("supervisor.log")).unwrap_or_default();
            bail!(
                "supervisor for {name:?} exited early ({exit}): {}",
                log_text.trim()
            );
        }
        thread::sleep(Duration::from_millis(100));
    }

    bail!(
        "timed out waiting for supervisor control socket {} to come up",
        paths.control_socket(name).display()
    );
}

/// Run the foreground supervisor loop for a single instance (invoked via `droid __supervise`).
pub fn run_supervisor(paths: &AppPaths, name: &str, options: StartOptions) -> Result<()> {
    let config = load_instance(paths, name)?;
    let runtime_dir = paths.instance_runtime_dir(name);
    fs::create_dir_all(&runtime_dir)
        .with_context(|| format!("create runtime dir {}", runtime_dir.display()))?;

    let control_sock = paths.control_socket(name);
    if control_sock.exists() {
        let _ = fs::remove_file(&control_sock);
    }

    let backend = QemuBackend::default();
    let mut vm = backend.spawn(paths, &config, options)?;
    info!(
        "spawned QEMU PID {} for instance {:?} (dbus={})",
        vm.qemu_pid, config.name, vm.dbus_addr
    );

    // Connect a persistent D-Bus listener for direct input injection & SHM scanout screenshots.
    let display =
        match QemuDisplayClient::connect(&vm.dbus_addr, 0, false, Duration::from_secs(10), None) {
            Ok(client) => Some(client),
            Err(err) => {
                warn!("supervisor D-Bus listener connect failed (will rely on ADB): {err:#}");
                None
            }
        };

    let shm_fb = Arc::new(Mutex::new(ShmFramebuffer::default()));
    let has_scanout = Arc::new(Mutex::new(false));
    let stop_scanout = Arc::new(AtomicBool::new(false));
    let display_cmd = display.as_ref().map(QemuDisplayClient::command_sender);

    // Background scanout consumer thread keeping `shm_fb` fresh without blocking QEMU.
    let scanout_thread = display.map(|client| {
        let fb_ref = Arc::clone(&shm_fb);
        let seen_ref = Arc::clone(&has_scanout);
        let stop_ref = Arc::clone(&stop_scanout);
        thread::Builder::new()
            .name(format!("droid-scanout-{name}"))
            .spawn(move || {
                while !stop_ref.load(Ordering::Relaxed) {
                    match client.recv_event_timeout(Duration::from_millis(100)) {
                        Some(ScanoutEvent::ShmScanout {
                            width,
                            height,
                            stride,
                            pixman_format,
                            data,
                        }) => {
                            if let Ok(mut fb) = fb_ref.lock() {
                                fb.apply_scanout(width, height, stride, pixman_format, &data);
                            }
                            if let Ok(mut seen) = seen_ref.lock() {
                                *seen = true;
                            }
                        }
                        Some(ScanoutEvent::ShmUpdate {
                            x,
                            y,
                            width,
                            height,
                            stride,
                            pixman_format,
                            data,
                        }) => {
                            if let Ok(mut fb) = fb_ref.lock() {
                                fb.apply_update(x, y, width, height, stride, pixman_format, &data);
                            }
                        }
                        Some(ScanoutEvent::DmaBufScanout(_))
                        | Some(ScanoutEvent::DmaBufUpdate { .. }) => {
                            if let Ok(mut seen) = seen_ref.lock() {
                                *seen = true;
                            }
                        }
                        Some(_) | None => {}
                    }
                }
            })
            .ok()
    });

    let listener = UnixListener::bind(&control_sock)
        .with_context(|| format!("bind control socket {}", control_sock.display()))?;
    listener
        .set_nonblocking(true)
        .context("set control socket non-blocking")?;

    let adb = AdbClient::new(config.adb_port);
    let mut current_mode = config.default_mode;

    // Persist runtime metadata for diagnostic inspection.
    let initial_status = LiveStatus {
        name: config.name.clone(),
        supervisor_pid: std::process::id(),
        qemu_pid: vm.qemu_pid,
        headless: options.headless,
        mode: current_mode,
        gpu: config.gpu,
        width: config.width,
        height: config.height,
        dbus_addr: vm.dbus_addr.clone(),
        adb_serial: config.adb_serial(),
        has_scanout: false,
    };
    if let Ok(json) = serde_json::to_vec_pretty(&initial_status) {
        let _ = write_atomic(&paths.runtime_state_file(name), &json);
    }

    let mut stop_requested = false;
    while !stop_requested {
        if !vm.is_running() {
            warn!("QEMU process {} exited unexpectedly", vm.qemu_pid);
            break;
        }

        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let resp = match read_request(&stream) {
                    Ok(req) => handle_ipc_request(
                        req,
                        &config,
                        &vm.dbus_addr,
                        vm.qemu_pid,
                        options.headless,
                        &mut current_mode,
                        &mut stop_requested,
                        display_cmd.as_ref(),
                        &shm_fb,
                        &has_scanout,
                        &adb,
                        &runtime_dir,
                    ),
                    Err(err) => IpcResponse::err(format!("invalid request: {err:#}")),
                };
                let _ = write_response(&mut stream, &resp);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                warn!("control socket accept error: {err}");
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    stop_scanout.store(true, Ordering::Relaxed);
    if let Some(tx) = display_cmd {
        let _ = tx.send(DisplayCommand::Shutdown);
    }
    if let Some(Some(handle)) = scanout_thread {
        let _ = handle.join();
    }
    adb.disconnect();
    vm.stop();
    let _ = fs::remove_file(&control_sock);
    let _ = fs::remove_file(paths.runtime_state_file(name));
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "supervisor IPC dispatcher holds live VM, display, ADB, and framebuffer handles"
)]
fn handle_ipc_request(
    req: IpcRequest,
    config: &crate::config::InstanceConfig,
    dbus_addr: &str,
    qemu_pid: u32,
    headless: bool,
    current_mode: &mut DisplayMode,
    stop_requested: &mut bool,
    display_cmd: Option<&std::sync::mpsc::Sender<DisplayCommand>>,
    shm_fb: &Arc<Mutex<ShmFramebuffer>>,
    has_scanout: &Arc<Mutex<bool>>,
    adb: &AdbClient,
    runtime_dir: &Path,
) -> IpcResponse {
    match req {
        IpcRequest::Status => {
            let seen = has_scanout.lock().map(|g| *g).unwrap_or(false);
            IpcResponse::ok(IpcPayload::Status(LiveStatus {
                name: config.name.clone(),
                supervisor_pid: std::process::id(),
                qemu_pid,
                headless,
                mode: *current_mode,
                gpu: config.gpu,
                width: config.width,
                height: config.height,
                dbus_addr: dbus_addr.to_string(),
                adb_serial: config.adb_serial(),
                has_scanout: seen,
            }))
        }
        IpcRequest::Stop => {
            *stop_requested = true;
            IpcResponse::ok(IpcPayload::Ack {
                message: format!("stopping instance {:?}", config.name),
            })
        }
        IpcRequest::Screenshot { output } => {
            let out_path = output
                .map(PathBuf::from)
                .unwrap_or_else(|| runtime_dir.join("screenshot.png"));
            match capture_screenshot(&out_path, shm_fb, adb, config.width, config.height) {
                Ok((width, height, source)) => IpcResponse::ok(IpcPayload::Screenshot {
                    path: out_path.display().to_string(),
                    width,
                    height,
                    source,
                }),
                Err(err) => IpcResponse::err(format!("screenshot failed: {err:#}")),
            }
        }
        IpcRequest::UiTree => match adb.ui_tree_xml() {
            Ok(xml) => IpcResponse::ok(IpcPayload::UiTree { xml }),
            Err(err) => IpcResponse::err(format!("ui-tree failed: {err:#}")),
        },
        IpcRequest::Tap { x, y, normalized } => {
            let (px, py) = resolve_coords(x, y, normalized, config.width, config.height);
            let res = if let Some(tx) = display_cmd {
                inject_dbus_tap(tx, px, py)
            } else {
                adb.input_tap(px.round() as i32, py.round() as i32)
            };
            match res {
                Ok(()) => IpcResponse::ok(IpcPayload::Ack {
                    message: format!("tapped ({px:.1}, {py:.1})"),
                }),
                Err(err) => IpcResponse::err(format!("tap failed: {err:#}")),
            }
        }
        IpcRequest::Swipe {
            x1,
            y1,
            x2,
            y2,
            duration_ms,
            normalized,
        } => {
            let (sx1, sy1) = resolve_coords(x1, y1, normalized, config.width, config.height);
            let (sx2, sy2) = resolve_coords(x2, y2, normalized, config.width, config.height);
            let res = if let Some(tx) = display_cmd {
                inject_dbus_swipe(tx, sx1, sy1, sx2, sy2, duration_ms.max(20))
            } else {
                adb.input_swipe(
                    sx1.round() as i32,
                    sy1.round() as i32,
                    sx2.round() as i32,
                    sy2.round() as i32,
                    duration_ms,
                )
            };
            match res {
                Ok(()) => IpcResponse::ok(IpcPayload::Ack {
                    message: format!(
                        "swiped ({sx1:.1}, {sy1:.1}) -> ({sx2:.1}, {sy2:.1}) in {duration_ms}ms"
                    ),
                }),
                Err(err) => IpcResponse::err(format!("swipe failed: {err:#}")),
            }
        }
        IpcRequest::TypeText { text } => match adb.input_text(&text) {
            Ok(()) => IpcResponse::ok(IpcPayload::Ack {
                message: format!("typed {} chars", text.chars().count()),
            }),
            Err(err) => IpcResponse::err(format!("type failed: {err:#}")),
        },
        IpcRequest::Key { key } => {
            let token = resolve_android_key_name(&key);
            match adb.input_keyevent(&token) {
                Ok(()) => IpcResponse::ok(IpcPayload::Ack {
                    message: format!("sent key {token}"),
                }),
                Err(err) => IpcResponse::err(format!("key failed: {err:#}")),
            }
        }
        IpcRequest::Mode { set, toggle } => {
            let target = if toggle {
                Some(current_mode.toggled())
            } else {
                set
            };
            if let Some(next_mode) = target {
                match adb.apply_display_mode(next_mode, config.normal_dpi, config.desktop_dpi) {
                    Ok(()) => {
                        *current_mode = next_mode;
                        IpcResponse::ok(IpcPayload::Mode { mode: next_mode })
                    }
                    Err(err) => IpcResponse::err(format!("mode switch failed: {err:#}")),
                }
            } else {
                IpcResponse::ok(IpcPayload::Mode {
                    mode: *current_mode,
                })
            }
        }
        IpcRequest::ApkInstall { path } => match adb.apk_install(Path::new(&path)) {
            Ok(output) => IpcResponse::ok(IpcPayload::Text { output }),
            Err(err) => IpcResponse::err(format!("apk install failed: {err:#}")),
        },
        IpcRequest::Launch {
            package,
            activity,
            freeform,
        } => {
            let use_freeform = freeform.unwrap_or(*current_mode == DisplayMode::Desktop);
            match adb.launch(&package, activity.as_deref(), use_freeform) {
                Ok(output) => IpcResponse::ok(IpcPayload::Text { output }),
                Err(err) => IpcResponse::err(format!("launch failed: {err:#}")),
            }
        }
        IpcRequest::Logcat { lines, filter } => match adb.logcat(lines, filter.as_deref()) {
            Ok(output) => IpcResponse::ok(IpcPayload::Text { output }),
            Err(err) => IpcResponse::err(format!("logcat failed: {err:#}")),
        },
    }
}

fn resolve_coords(x: f64, y: f64, normalized: bool, width: u32, height: u32) -> (f64, f64) {
    if normalized {
        (
            x.clamp(0.0, 1.0) * f64::from(width.saturating_sub(1)),
            y.clamp(0.0, 1.0) * f64::from(height.saturating_sub(1)),
        )
    } else {
        (
            x.clamp(0.0, f64::from(width.saturating_sub(1))),
            y.clamp(0.0, f64::from(height.saturating_sub(1))),
        )
    }
}

fn inject_dbus_tap(tx: &std::sync::mpsc::Sender<DisplayCommand>, x: f64, y: f64) -> Result<()> {
    tx.send(DisplayCommand::Touch {
        kind: TouchKind::Begin,
        slot: 9,
        x,
        y,
    })
    .context("send Touch Begin")?;
    thread::sleep(Duration::from_millis(35));
    tx.send(DisplayCommand::Touch {
        kind: TouchKind::End,
        slot: 9,
        x,
        y,
    })
    .context("send Touch End")?;
    Ok(())
}

fn inject_dbus_swipe(
    tx: &std::sync::mpsc::Sender<DisplayCommand>,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    duration_ms: u32,
) -> Result<()> {
    let steps = (duration_ms / 16).clamp(2, 60);
    let step_delay = Duration::from_millis(u64::from(duration_ms) / u64::from(steps));
    tx.send(DisplayCommand::Touch {
        kind: TouchKind::Begin,
        slot: 9,
        x: x1,
        y: y1,
    })
    .context("send Swipe Begin")?;
    for i in 1..=steps {
        thread::sleep(step_delay);
        let t = f64::from(i) / f64::from(steps);
        let x = x1 + (x2 - x1) * t;
        let y = y1 + (y2 - y1) * t;
        tx.send(DisplayCommand::Touch {
            kind: TouchKind::Update,
            slot: 9,
            x,
            y,
        })
        .context("send Swipe Update")?;
    }
    tx.send(DisplayCommand::Touch {
        kind: TouchKind::End,
        slot: 9,
        x: x2,
        y: y2,
    })
    .context("send Swipe End")?;
    Ok(())
}

fn capture_screenshot(
    out_path: &Path,
    shm_fb: &Arc<Mutex<ShmFramebuffer>>,
    adb: &AdbClient,
    fallback_w: u32,
    fallback_h: u32,
) -> Result<(u32, u32, String)> {
    // Prefer direct scanout buffer when SHM frames are present; fall back to ADB screencap
    // for zero-copy DMA-BUF-only scanouts so screenshots always work headlessly with `unsafe_code = "forbid"`.
    if let Ok(fb) = shm_fb.lock()
        && fb.width > 0
        && fb.height > 0
    {
        let png_bytes = fb.encode_png()?;
        write_atomic(out_path, &png_bytes)?;
        return Ok((fb.width, fb.height, String::from("scanout")));
    }

    let png_bytes = adb.screencap_png()?;
    let (w, h) = png_dimensions(&png_bytes).unwrap_or((fallback_w, fallback_h));
    write_atomic(out_path, &png_bytes)?;
    Ok((w, h, String::from("adb")))
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG IHDR chunk starts at offset 16 (width: u32 BE, height: u32 BE).
    if bytes.len() < 24 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some((w, h))
}

/// Stop a running instance cleanly through its Unix control socket.
pub fn stop_instance(paths: &AppPaths, name: &str) -> Result<String> {
    let sock = paths.control_socket(name);
    let resp = send_request(&sock, &IpcRequest::Stop)?;
    if !resp.ok {
        bail!(
            "stop failed: {}",
            resp.error.unwrap_or_else(|| "unknown error".into())
        );
    }
    // Wait briefly for the control socket to disappear so callers can immediately snapshot/rm.
    let deadline = Instant::now() + Duration::from_secs(5);
    while sock.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    Ok(format!("stopped instance {name:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_normalized_and_pixel_coords() {
        let (x, y) = resolve_coords(0.5, 0.25, true, 1001, 2001);
        assert!((x - 500.0).abs() < 1e-6);
        assert!((y - 500.0).abs() < 1e-6);

        let (px, py) = resolve_coords(9999.0, -5.0, false, 1280, 720);
        assert!((px - 1279.0).abs() < 1e-6);
        assert!((py - 0.0).abs() < 1e-6);
    }

    #[test]
    fn extracts_png_ihdr_dimensions() {
        let mut fake = vec![0u8; 24];
        fake[0..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        fake[16..20].copy_from_slice(&1920u32.to_be_bytes());
        fake[20..24].copy_from_slice(&1080u32.to_be_bytes());
        assert_eq!(png_dimensions(&fake), Some((1920, 1080)));
    }
}
