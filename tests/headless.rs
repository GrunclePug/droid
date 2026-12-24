//! End-to-end viewer tests inside a private headless `river` session.
//!
//! A stand-in for QEMU serves `org.qemu.Display1` on a private D-Bus, so the real `droid attach`
//! path (control socket, D-Bus, SHM scanout, Wayland presentation, input) runs without a VM.
//!
//! Missing tools fail the tests. Set `DROID_SKIP_HEADLESS=1` to skip them on purpose.

use std::fs::{self, File};
use std::os::fd::OwnedFd as StdOwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use droid::config::{BootConfig, DisplayMode, GpuMode, InstanceConfig};
use droid::dbus_client::PIXMAN_X8R8G8B8;
use droid::ipc::{IpcPayload, IpcResponse, LiveStatus, read_request, write_response};
use droid::paths::AppPaths;
use smithay_client_toolkit::reexports::protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};
use tempfile::TempDir;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_pointer, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use zbus::connection::Builder as ConnBuilder;
use zbus::{OwnedFd, interface};

const INSTANCE: &str = "main";
const GUEST_W: u32 = 640;
const GUEST_H: u32 = 360;
const PATIENCE: Duration = Duration::from_secs(10);

const RED: [u8; 3] = [0xd0, 0x10, 0x20];
const GREEN: [u8; 3] = [0x10, 0xc0, 0x30];
/// Opaque text colour used by the HUD only.
const HUD_TEXT: [u8; 3] = [235, 244, 255];

/// `false` only when the caller opted out; panics if a required tool is missing.
fn headless_enabled() -> bool {
    if std::env::var_os("DROID_SKIP_HEADLESS").is_some_and(|v| v == "1") {
        eprintln!("DROID_SKIP_HEADLESS=1: skipping headless Wayland test");
        return false;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let missing: Vec<&str> = ["river", "swm", "grim", "dbus-daemon"]
        .into_iter()
        .filter(|tool| !std::env::split_paths(&path).any(|dir| dir.join(tool).is_file()))
        .collect();
    assert!(
        missing.is_empty(),
        "headless Wayland tests need {missing:?} in PATH (DROID_SKIP_HEADLESS=1 skips them)"
    );
    true
}

/// Poll `probe` until it returns a value, or panic with `what` after [`PATIENCE`].
fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Child process stopped by PID on drop, with its stderr kept for failure messages.
struct Process {
    child: Child,
    stderr: PathBuf,
}

impl Process {
    fn spawn(command: &mut Command, stderr: PathBuf) -> Self {
        let log = File::create(&stderr).expect("create stderr log");
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("spawn test process");
        Self { child, stderr }
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    fn assert_running(&mut self) {
        if let Some(status) = self.child.try_wait().expect("query child") {
            panic!("process exited early with {status}: {}", self.log());
        }
    }

    fn wait(&mut self, what: &str) -> ExitStatus {
        wait_for(what, || self.child.try_wait().expect("query child"))
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Private headless compositor. `river` is declared first so it stops before its directory goes.
struct Session {
    river: Process,
    display: String,
    dir: TempDir,
}

impl Session {
    fn start() -> Self {
        // Unix socket paths are capped at 108 bytes, so stay directly below /tmp.
        let dir = tempfile::Builder::new()
            .prefix("droid")
            .tempdir_in("/tmp")
            .expect("create private session directory");
        fs::create_dir(dir.path().join("home")).expect("create private XDG home");

        let mut command = isolated("river", dir.path());
        command
            .args(["-no-xwayland", "-c", "exec swm -config /dev/null"])
            .env("WLR_BACKENDS", "headless")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_RENDERER", "pixman");
        let mut river = Process::spawn(&mut command, dir.path().join("river.log"));
        let display = wait_for("river's Wayland socket", || {
            river.assert_running();
            fs::read_dir(dir.path())
                .expect("list runtime directory")
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                .filter(|name| name.starts_with("wayland-") && !name.ends_with(".lock"))
                .find(|name| UnixStream::connect(dir.path().join(name)).is_ok())
        });
        Self {
            river,
            display,
            dir,
        }
    }

    fn command(&self, program: &str) -> Command {
        let mut command = isolated(program, self.dir.path());
        command.env("WAYLAND_DISPLAY", &self.display);
        command
    }

    fn droid(&self, args: &[&str]) -> Process {
        let mut command = self.command(env!("CARGO_BIN_EXE_droid"));
        command.arg("--root").arg(self.dir.path()).args(args);
        Process::spawn(&mut command, self.dir.path().join("droid.log"))
    }

    /// Pixels of the whole output as captured by `grim`, or `None` while there is no output yet.
    fn screenshot(&self) -> Option<Vec<[u8; 3]>> {
        let shot = self.dir.path().join("shot.png");
        let status = self
            .command("grim")
            .arg(&shot)
            .stderr(Stdio::null())
            .status()
            .expect("run grim");
        if !status.success() {
            return None;
        }
        let file = std::io::BufReader::new(File::open(&shot).expect("open screenshot"));
        let mut reader = png::Decoder::new(file)
            .read_info()
            .expect("read PNG header");
        let mut bytes = vec![0; reader.output_buffer_size().expect("screenshot size")];
        let info = reader.next_frame(&mut bytes).expect("decode screenshot");
        let pixels = bytes.chunks_exact(info.color_type.samples());
        Some(pixels.map(|px| [px[0], px[1], px[2]]).collect())
    }

    /// Fraction of the output covered by exactly this colour.
    fn coverage(&self, rgb: [u8; 3]) -> f64 {
        self.screenshot().map_or(0.0, |pixels| {
            pixels.iter().filter(|px| **px == rgb).count() as f64 / pixels.len() as f64
        })
    }

    fn wait_for_colour(&self, viewer: &mut Process, rgb: [u8; 3]) {
        wait_for(&format!("a viewer showing {rgb:?}"), || {
            viewer.assert_running();
            (self.coverage(rgb) > 0.3).then_some(())
        });
    }

    fn pointer(&self) -> Pointer {
        let stream = UnixStream::connect(self.dir.path().join(&self.display))
            .expect("connect to headless river");
        let conn = Connection::from_socket(stream).expect("create Wayland connection");
        let (globals, queue) = registry_queue_init::<Stub>(&conn).expect("read Wayland globals");
        let qh = queue.handle();
        let manager: ZwlrVirtualPointerManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .expect("bind virtual pointer manager");
        let device = manager.create_virtual_pointer(None, &qh, ());
        Pointer { device, queue }
    }
}

/// Command that cannot reach the real session: no inherited sockets, private XDG directories.
fn isolated(program: &str, dir: &Path) -> Command {
    let mut command = Command::new(program);
    for var in [
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "DISPLAY",
        "DBUS_SESSION_BUS_ADDRESS",
        "RUST_LOG",
    ] {
        command.env_remove(var);
    }
    command.env("XDG_RUNTIME_DIR", dir);
    for var in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"] {
        command.env(var, dir.join("home"));
    }
    command
}

struct Stub;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Stub {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Stub: ZwlrVirtualPointerManagerV1);
delegate_noop!(Stub: ZwlrVirtualPointerV1);

/// Virtual mouse in the headless session.
struct Pointer {
    device: ZwlrVirtualPointerV1,
    queue: EventQueue<Stub>,
}

impl Pointer {
    /// Move to a position given in percent of the output.
    fn move_to(&mut self, x: u32, y: u32) {
        self.device.motion_absolute(0, x, y, 100, 100);
        self.commit();
    }

    fn scroll_notch(&mut self) {
        self.device.axis_source(wl_pointer::AxisSource::Wheel);
        self.device
            .axis_discrete(0, wl_pointer::Axis::VerticalScroll, 15.0, 1);
        self.commit();
    }

    fn commit(&mut self) {
        self.device.frame();
        self.queue.roundtrip(&mut Stub).expect("send pointer input");
    }
}

/// Call received by the stand-in for QEMU.
#[derive(Debug)]
enum Call {
    Listener(StdOwnedFd),
    MouseAbs(u32, u32),
    Touch { kind: u32, slot: u64 },
}

struct Console(Sender<Call>);

#[interface(name = "org.qemu.Display1.Console")]
impl Console {
    #[zbus(name = "RegisterListener")]
    fn register_listener(&self, listener: OwnedFd) {
        let _ = self.0.send(Call::Listener(listener.into()));
    }

    #[zbus(property, name = "Width")]
    fn width(&self) -> u32 {
        GUEST_W
    }

    #[zbus(property, name = "Height")]
    fn height(&self) -> u32 {
        GUEST_H
    }
}

struct Mouse(Sender<Call>);

#[interface(name = "org.qemu.Display1.Mouse")]
impl Mouse {
    #[zbus(name = "SetAbsPosition")]
    fn set_abs_position(&self, x: u32, y: u32) {
        let _ = self.0.send(Call::MouseAbs(x, y));
    }
}

struct MultiTouch(Sender<Call>);

#[interface(name = "org.qemu.Display1.MultiTouch")]
impl MultiTouch {
    #[zbus(name = "SendEvent")]
    fn send_event(&self, kind: u32, slot: u64, _x: f64, _y: f64) {
        let _ = self.0.send(Call::Touch { kind, slot });
    }
}

/// Stand-in for a running instance: the supervisor's control socket plus QEMU's D-Bus display.
struct FakeQemu {
    _conn: zbus::Connection,
    _bus: Process,
    calls: Receiver<Call>,
}

impl FakeQemu {
    fn start(root: &Path) -> Self {
        let paths = AppPaths::from_root(root);
        let config = InstanceConfig {
            name: INSTANCE.into(),
            cpus: 1,
            memory_mib: 1024,
            width: GUEST_W,
            height: GUEST_H,
            normal_dpi: 160,
            desktop_dpi: 160,
            adb_port: 5555,
            gpu: GpuMode::Software,
            render_node: PathBuf::from("/dev/null"),
            hostmem_mib: 512,
            audio: false,
            default_mode: DisplayMode::Normal,
            profile: None,
            boot: BootConfig::UefiDisk {
                disk: PathBuf::from("/dev/null"),
                iso: None,
                ovmf_vars: PathBuf::from("/dev/null"),
            },
        };
        config
            .save(&paths.instance_config_path(INSTANCE))
            .expect("write instance config");
        fs::create_dir_all(paths.instance_runtime_dir(INSTANCE)).expect("create runtime dir");

        let socket = paths.dbus_socket(INSTANCE);
        let addr = format!("unix:path={}", socket.display());
        let bus = Process::spawn(
            isolated("dbus-daemon", root)
                .args(["--session", "--nofork", "--nopidfile"])
                .arg(format!("--address={addr}")),
            root.join("dbus.log"),
        );
        wait_for("the private D-Bus", || UnixStream::connect(&socket).ok());

        let (tx, calls) = mpsc::channel();
        let console = "/org/qemu/Display1/Console_0";
        let conn = zbus::block_on(
            ConnBuilder::address(addr.as_str())
                .serve_at(console, Console(tx.clone()))
                .serve_at(console, Mouse(tx.clone()))
                .serve_at(console, MultiTouch(tx))
                .name("org.qemu")
                .build(),
        )
        .expect("serve the QEMU display interface");

        serve_status(&paths, &config, addr);
        Self {
            _conn: conn,
            _bus: bus,
            calls,
        }
    }

    fn next_call(&self, what: &str) -> Call {
        self.calls
            .recv_timeout(PATIENCE)
            .unwrap_or_else(|err| panic!("no {what} from the viewer: {err}"))
    }

    /// Accept the viewer's scanout listener the way QEMU does, as the peer-to-peer server.
    fn accept_listener(&self) -> Scanout {
        let Call::Listener(fd) = self.next_call("RegisterListener call") else {
            panic!("the viewer sent input before registering a listener");
        };
        let conn = zbus::block_on(
            ConnBuilder::unix_stream(UnixStream::from(fd))
                .server(zbus::Guid::generate())
                .p2p()
                .build(),
        )
        .expect("accept the viewer's scanout listener");
        Scanout(conn)
    }
}

/// Answer status requests like the supervisor. The thread ends with the test process.
fn serve_status(paths: &AppPaths, config: &InstanceConfig, dbus_addr: String) {
    let status = LiveStatus {
        name: config.name.clone(),
        supervisor_pid: std::process::id(),
        qemu_pid: std::process::id(),
        headless: true,
        mode: config.default_mode,
        gpu: config.gpu,
        width: config.width,
        height: config.height,
        dbus_addr,
        adb_serial: config.adb_serial(),
        has_scanout: false,
    };
    let listener = UnixListener::bind(paths.control_socket(INSTANCE)).expect("bind control socket");
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            if read_request(&stream).is_ok() {
                let reply = IpcResponse::ok(IpcPayload::Status(status.clone()));
                let _ = write_response(&mut stream, &reply);
            }
        }
    });
}

/// QEMU's side of the scanout listener connection.
struct Scanout(zbus::Connection);

impl Scanout {
    /// Replace the whole framebuffer.
    fn frame(&self, rgb: [u8; 3]) {
        let stride = GUEST_W * 4;
        let data = solid(rgb);
        self.call(
            "Scanout",
            &(GUEST_W, GUEST_H, stride, PIXMAN_X8R8G8B8, data),
        );
    }

    /// Repaint the whole framebuffer as an incremental update.
    fn update(&self, rgb: [u8; 3]) {
        let width = i32::try_from(GUEST_W).expect("guest width fits i32");
        let height = i32::try_from(GUEST_H).expect("guest height fits i32");
        let stride = GUEST_W * 4;
        let data = solid(rgb);
        self.call(
            "Update",
            &(0i32, 0i32, width, height, stride, PIXMAN_X8R8G8B8, data),
        );
    }

    fn call<B>(&self, method: &str, body: &B)
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        zbus::block_on(self.0.call_method(
            None::<&str>,
            "/org/qemu/Display1/Listener",
            Some("org.qemu.Display1.Listener"),
            method,
            body,
        ))
        .unwrap_or_else(|err| panic!("{method} failed: {err}"));
    }
}

fn solid([r, g, b]: [u8; 3]) -> Vec<u8> {
    [b, g, r, 0].repeat((GUEST_W * GUEST_H) as usize)
}

/// Times the main thread of `process` has gone to sleep and been woken so far.
fn main_thread_wakeups(process: &Process) -> u64 {
    let pid = process.child.id();
    let status = fs::read_to_string(format!("/proc/{pid}/task/{pid}/status"))
        .expect("read viewer thread status");
    status
        .lines()
        .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
        .and_then(|count| count.trim().parse().ok())
        .expect("parse context switch count")
}

/// Turn the wheel one notch, which starts a 120 ms pinch that only the gesture timer can finish.
fn expect_pinch(qemu: &FakeQemu, pointer: &mut Pointer) {
    pointer.scroll_notch();
    let (mut begins, mut updates, mut ends) = (Vec::new(), 0, Vec::new());
    let mut started = Instant::now();
    while ends.len() < 2 {
        match qemu.next_call("pinch touches") {
            Call::Touch { kind: 0, slot } => {
                started = Instant::now();
                begins.push(slot);
            }
            Call::Touch { kind: 1, .. } => updates += 1,
            Call::Touch { kind: 2, slot } => ends.push(slot),
            Call::MouseAbs(..) => {}
            other => panic!("unexpected call during pinch: {other:?}"),
        }
    }
    let took = started.elapsed();
    begins.sort_unstable();
    ends.sort_unstable();
    assert_eq!(begins, ends, "every finger that went down must come up");
    assert_eq!(begins.len(), 2, "a pinch uses two fingers");
    assert!(updates >= 4, "pinch jumped to its end ({updates} updates)");
    assert!(
        took >= Duration::from_millis(80),
        "120 ms pinch took {took:?}"
    );
}

#[test]
fn attached_viewer_shows_scanouts_forwards_input_and_sleeps_when_idle() {
    if !headless_enabled() {
        return;
    }
    let mut session = Session::start();
    let qemu = FakeQemu::start(session.dir.path());
    let mut viewer = session.droid(&["attach", INSTANCE, "--keymap"]);
    let scanout = qemu.accept_listener();

    // D-Bus frames alone must wake the viewer, for a new scanout and for later updates.
    scanout.frame(RED);
    session.wait_for_colour(&mut viewer, RED);
    scanout.update(GREEN);
    session.wait_for_colour(&mut viewer, GREEN);
    assert!(session.coverage(RED) < 0.01, "stale frame still visible");

    // Pointer motion wakes it through the Wayland socket and reaches the guest in guest pixels.
    let mut pointer = session.pointer();
    pointer.move_to(50, 50);
    let Call::MouseAbs(x, y) = qemu.next_call("mouse position") else {
        panic!("expected a mouse position first");
    };
    assert!(
        x.abs_diff(GUEST_W / 2) < GUEST_W / 8 && y.abs_diff(GUEST_H / 2) < GUEST_H / 8,
        "centre of the output mapped to guest ({x}, {y})"
    );

    // The second pinch follows an idle pause, which must not count towards its duration.
    expect_pinch(&qemu, &mut pointer);
    thread::sleep(Duration::from_millis(500));
    expect_pinch(&qemu, &mut pointer);

    // With nothing going on, the viewer must sleep: a polling loop wakes hundreds of times here.
    thread::sleep(Duration::from_millis(300));
    let before = main_thread_wakeups(&viewer);
    thread::sleep(Duration::from_secs(1));
    let idle_wakeups = main_thread_wakeups(&viewer) - before;
    viewer.assert_running();
    assert!(
        idle_wakeups < 20,
        "{idle_wakeups} wakeups in an idle second"
    );

    // Losing the compositor must end the viewer with an error, not hang it.
    session.river.kill();
    let status = viewer.wait("the viewer to notice the compositor is gone");
    assert!(!status.success());
    let log = viewer.log();
    assert!(log.contains("Wayland"), "unhelpful error: {log}");
}

#[test]
fn demo_viewer_redraws_its_hud_and_exits_at_its_deadline() {
    if !headless_enabled() {
        return;
    }
    let session = Session::start();
    let mut viewer = session.droid(&["viewer-demo", "--picker"]);
    let before = wait_for("the HUD on screen", || {
        viewer.assert_running();
        session
            .screenshot()
            .filter(|pixels| pixels.contains(&HUD_TEXT))
    });

    // The picker's crosshair spans the window, so moving it changes far more than the cursor.
    let mut pointer = session.pointer();
    pointer.move_to(25, 25);
    wait_for("the crosshair to follow the pointer", || {
        let after = session.screenshot()?;
        let changed = before.iter().zip(&after).filter(|(a, b)| a != b).count();
        (changed > 2000).then_some(())
    });
    viewer.kill();

    let started = Instant::now();
    let mut viewer = session.droid(&["viewer-demo", "--exit-after-ms", "700"]);
    let status = viewer.wait("the demo viewer to exit");
    let took = started.elapsed();
    assert!(status.success(), "demo viewer failed: {}", viewer.log());
    assert!(
        took >= Duration::from_millis(700) && took < Duration::from_secs(4),
        "a 700 ms deadline ended the viewer after {took:?}"
    );
}
