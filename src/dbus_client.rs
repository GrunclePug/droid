//! Pure-Rust `zbus` client for QEMU `-display dbus` (`org.qemu.Display1`).
//!
//! Connects to an instance's private D-Bus daemon, registers a peer-to-peer Unix socketpair
//! listener for zero-copy `ScanoutDMABUF2` / `ScanoutDMABUF` and raw-pixel `Scanout`/`Update`
//! frames, and forwards keyboard, mouse, multi-touch, and clipboard actions.

use std::io::Write;
use std::os::fd::OwnedFd as StdOwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use calloop::ping::Ping;
use log::{debug, warn};
use zbus::connection::Builder as ConnBuilder;
use zbus::{Connection, Fd, OwnedFd, interface, proxy};

use crate::input::TouchKind;

const QEMU_BUS_NAME: &str = "org.qemu";
const LISTENER_PATH: &str = "/org/qemu/Display1/Listener";
const CLIPBOARD_PATH: &str = "/org/qemu/Display1/Clipboard";

/// Pixman `PIXMAN_x8r8g8b8` format constant (`0x20020888`).
pub const PIXMAN_X8R8G8B8: u32 = 0x2002_0888;
/// Pixman `PIXMAN_a8r8g8b8` format constant (`0x20028888`).
pub const PIXMAN_A8R8G8B8: u32 = 0x2002_8888;
/// Pixman `PIXMAN_x8b8g8r8` format constant (`0x20030888`).
pub const PIXMAN_X8B8G8R8: u32 = 0x2003_0888;
/// Pixman `PIXMAN_a8b8g8r8` format constant (`0x20038888`).
pub const PIXMAN_A8B8G8R8: u32 = 0x2003_8888;

/// Descriptor for a single DMA-BUF plane exported by QEMU.
#[derive(Debug)]
pub struct DmaBufPlane {
    /// Owned Linux DMA-BUF file descriptor.
    pub fd: StdOwnedFd,
    /// Byte offset within the buffer.
    pub offset: u32,
    /// Row stride in bytes.
    pub stride: u32,
}

/// Zero-copy DMA-BUF scanout received from QEMU (`ScanoutDMABUF` / `ScanoutDMABUF2`).
#[derive(Debug)]
pub struct DmaBufScanout {
    /// Plane file descriptors, offsets, and strides.
    pub planes: Vec<DmaBufPlane>,
    /// Crop X offset in pixels.
    pub x: u32,
    /// Crop Y offset in pixels.
    pub y: u32,
    /// Visible width in pixels.
    pub width: u32,
    /// Visible height in pixels.
    pub height: u32,
    /// Backing texture width in pixels.
    pub backing_width: u32,
    /// Backing texture height in pixels.
    pub backing_height: u32,
    /// DRM FourCC pixel format code.
    pub fourcc: u32,
    /// DRM format modifier (64-bit).
    pub modifier: u64,
    /// QEMU `y0_top` flag (`false` = standard DRM/Wayland top-down memory layout;
    /// `true` = OpenGL bottom-up layout requiring vertical flip on Wayland).
    pub y0_top: bool,
}

/// Display events emitted from QEMU's listener connection to the viewer or supervisor.
#[derive(Debug)]
pub enum ScanoutEvent {
    /// Full raw-pixel software scanout (`gl=off` or early boot framebuffer).
    ShmScanout {
        /// Framebuffer width in pixels.
        width: u32,
        /// Framebuffer height in pixels.
        height: u32,
        /// Row stride in bytes.
        stride: u32,
        /// Pixman format identifier.
        pixman_format: u32,
        /// Raw pixel bytes.
        data: Vec<u8>,
    },
    /// Partial dirty-rect update for the active SHM scanout.
    ShmUpdate {
        /// Update X offset in pixels.
        x: i32,
        /// Update Y offset in pixels.
        y: i32,
        /// Update width in pixels.
        width: i32,
        /// Update height in pixels.
        height: i32,
        /// Row stride in bytes.
        stride: u32,
        /// Pixman format identifier.
        pixman_format: u32,
        /// Raw pixel bytes for the updated region.
        data: Vec<u8>,
    },
    /// New zero-copy DMA-BUF scanout.
    DmaBufScanout(DmaBufScanout),
    /// Damage notification on the active DMA-BUF scanout.
    DmaBufUpdate {
        /// Damage X offset.
        x: i32,
        /// Damage Y offset.
        y: i32,
        /// Damage width.
        width: i32,
        /// Damage height.
        height: i32,
    },
    /// Guest disabled display output.
    Disabled,
    /// Guest cursor shape update (ARGB8888).
    CursorDefine {
        /// Cursor width.
        width: i32,
        /// Cursor height.
        height: i32,
        /// Hotspot X.
        hot_x: i32,
        /// Hotspot Y.
        hot_y: i32,
        /// ARGB8888 pixel data.
        data: Vec<u8>,
    },
    /// Guest clipboard text grabbed.
    ClipboardText(String),
}

/// Outbound commands sent from the viewer or supervisor to QEMU over D-Bus.
#[derive(Debug, Clone)]
pub enum DisplayCommand {
    /// Press or release a QEMU xtkbd key number.
    Key {
        /// QEMU key number.
        qnum: u32,
        /// `true` on press, `false` on release.
        pressed: bool,
    },
    /// Move absolute mouse pointer to `(x, y)` in guest pixels.
    MouseAbs {
        /// Pixel X.
        x: u32,
        /// Pixel Y.
        y: u32,
    },
    /// Press or release a QEMU mouse button (`0..=6`).
    MouseButton {
        /// QEMU button ID.
        button: u32,
        /// `true` on press, `false` on release.
        pressed: bool,
    },
    /// Send a multi-touch event to `org.qemu.Display1.MultiTouch`.
    Touch {
        /// Touch event kind.
        kind: TouchKind,
        /// Slot index `0..10`.
        slot: u64,
        /// Pixel X.
        x: f64,
        /// Pixel Y.
        y: f64,
    },
    /// Update guest UI geometry (`SetUIInfo`).
    SetUiInfo {
        /// Physical width in mm.
        width_mm: u16,
        /// Physical height in mm.
        height_mm: u16,
        /// Requested pixel width.
        width: u32,
        /// Requested pixel height.
        height: u32,
    },
    /// Publish host UTF-8 text into QEMU's clipboard.
    SetClipboardText(String),
    /// Shut down the D-Bus worker thread cleanly.
    Shutdown,
}

#[proxy(
    interface = "org.qemu.Display1.Console",
    default_service = "org.qemu",
    default_path = "/org/qemu/Display1/Console_0"
)]
trait QemuConsole {
    #[zbus(name = "RegisterListener")]
    fn register_listener(&self, listener: Fd<'_>) -> zbus::Result<()>;

    #[zbus(name = "SetUIInfo")]
    fn set_ui_info(
        &self,
        width_mm: u16,
        height_mm: u16,
        xoff: i32,
        yoff: i32,
        width: u32,
        height: u32,
    ) -> zbus::Result<()>;

    #[zbus(property, name = "Width")]
    fn width(&self) -> zbus::Result<u32>;

    #[zbus(property, name = "Height")]
    fn height(&self) -> zbus::Result<u32>;
}

#[proxy(
    interface = "org.qemu.Display1.Keyboard",
    default_service = "org.qemu",
    default_path = "/org/qemu/Display1/Console_0"
)]
trait QemuKeyboard {
    #[zbus(name = "Press")]
    fn press(&self, keycode: u32) -> zbus::Result<()>;

    #[zbus(name = "Release")]
    fn release(&self, keycode: u32) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.qemu.Display1.Mouse",
    default_service = "org.qemu",
    default_path = "/org/qemu/Display1/Console_0"
)]
trait QemuMouse {
    #[zbus(name = "Press")]
    fn press(&self, button: u32) -> zbus::Result<()>;

    #[zbus(name = "Release")]
    fn release(&self, button: u32) -> zbus::Result<()>;

    #[zbus(name = "SetAbsPosition")]
    fn set_abs_position(&self, x: u32, y: u32) -> zbus::Result<()>;

    #[zbus(name = "RelMotion")]
    fn rel_motion(&self, dx: i32, dy: i32) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.qemu.Display1.MultiTouch",
    default_service = "org.qemu",
    default_path = "/org/qemu/Display1/Console_0"
)]
trait QemuMultiTouch {
    #[zbus(name = "SendEvent")]
    fn send_event(&self, kind: u32, num_slot: u64, x: f64, y: f64) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.qemu.Display1.Clipboard",
    default_service = "org.qemu",
    default_path = "/org/qemu/Display1/Clipboard"
)]
trait QemuClipboard {
    #[zbus(name = "Register")]
    fn register(&self) -> zbus::Result<()>;

    #[zbus(name = "Unregister")]
    fn unregister(&self) -> zbus::Result<()>;

    #[zbus(name = "Grab")]
    fn grab(&self, selection: u32, serial: u32, mimes: Vec<&str>) -> zbus::Result<()>;

    #[zbus(name = "Request")]
    fn request(&self, selection: u32, mimes: Vec<&str>) -> zbus::Result<(String, Vec<u8>)>;
}

/// Sending half of the display event channel, waking the receiver's event loop if it has one.
#[derive(Clone)]
struct EventSender {
    tx: Sender<ScanoutEvent>,
    waker: Option<Ping>,
}

impl EventSender {
    fn send(&self, event: ScanoutEvent) {
        // A failed send means the client is shutting down, so there is nobody left to wake.
        if self.tx.send(event).is_ok()
            && let Some(waker) = &self.waker
        {
            waker.ping();
        }
    }
}

struct ListenerV1 {
    tx: EventSender,
}

#[interface(name = "org.qemu.Display1.Listener")]
impl ListenerV1 {
    #[zbus(name = "Scanout")]
    fn scanout(&self, width: u32, height: u32, stride: u32, pixman_format: u32, data: Vec<u8>) {
        self.tx.send(ScanoutEvent::ShmScanout {
            width,
            height,
            stride,
            pixman_format,
            data,
        });
    }

    #[zbus(name = "Update")]
    #[expect(
        clippy::too_many_arguments,
        reason = "matches QEMU org.qemu.Display1.Listener.Update D-Bus signature"
    )]
    fn update(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        stride: u32,
        pixman_format: u32,
        data: Vec<u8>,
    ) {
        self.tx.send(ScanoutEvent::ShmUpdate {
            x,
            y,
            width,
            height,
            stride,
            pixman_format,
            data,
        });
    }

    #[zbus(name = "ScanoutDMABUF")]
    #[expect(
        clippy::too_many_arguments,
        reason = "matches QEMU org.qemu.Display1.Listener.ScanoutDMABUF D-Bus signature"
    )]
    fn scanout_dmabuf(
        &self,
        dmabuf: OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
        fourcc: u32,
        modifier: u64,
        y0_top: bool,
    ) {
        let fd: StdOwnedFd = dmabuf.into();
        self.tx.send(ScanoutEvent::DmaBufScanout(DmaBufScanout {
            planes: vec![DmaBufPlane {
                fd,
                offset: 0,
                stride,
            }],
            x: 0,
            y: 0,
            width,
            height,
            backing_width: width,
            backing_height: height,
            fourcc,
            modifier,
            y0_top,
        }));
    }

    #[zbus(name = "UpdateDMABUF")]
    fn update_dmabuf(&self, x: i32, y: i32, width: i32, height: i32) {
        self.tx.send(ScanoutEvent::DmaBufUpdate {
            x,
            y,
            width,
            height,
        });
    }

    #[zbus(name = "Disable")]
    fn disable(&self) {
        self.tx.send(ScanoutEvent::Disabled);
    }

    #[zbus(name = "MouseSet")]
    fn mouse_set(&self, _x: i32, _y: i32, _on: i32) {}

    #[zbus(name = "CursorDefine")]
    fn cursor_define(&self, width: i32, height: i32, hot_x: i32, hot_y: i32, data: Vec<u8>) {
        self.tx.send(ScanoutEvent::CursorDefine {
            width,
            height,
            hot_x,
            hot_y,
            data,
        });
    }

    #[zbus(property, name = "Interfaces")]
    fn interfaces(&self) -> Vec<String> {
        vec!["org.qemu.Display1.Listener.Unix.ScanoutDMABUF2".to_string()]
    }
}

struct ListenerDmabuf2 {
    tx: EventSender,
}

#[interface(name = "org.qemu.Display1.Listener.Unix.ScanoutDMABUF2")]
impl ListenerDmabuf2 {
    #[zbus(name = "ScanoutDMABUF2")]
    #[expect(
        clippy::too_many_arguments,
        reason = "matches QEMU org.qemu.Display1.Listener.Unix.ScanoutDMABUF2 D-Bus signature"
    )]
    fn scanout_dmabuf2(
        &self,
        dmabuf: Vec<OwnedFd>,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        offset: Vec<u32>,
        stride: Vec<u32>,
        num_planes: u32,
        fourcc: u32,
        backing_width: u32,
        backing_height: u32,
        modifier: u64,
        y0_top: bool,
    ) {
        let count = usize::try_from(num_planes)
            .unwrap_or(0)
            .min(dmabuf.len())
            .min(offset.len())
            .min(stride.len());
        let mut planes = Vec::with_capacity(count);
        for ((fd, off), strd) in dmabuf.into_iter().zip(offset).zip(stride).take(count) {
            planes.push(DmaBufPlane {
                fd: fd.into(),
                offset: off,
                stride: strd,
            });
        }
        self.tx.send(ScanoutEvent::DmaBufScanout(DmaBufScanout {
            planes,
            x,
            y,
            width,
            height,
            backing_width,
            backing_height,
            fourcc,
            modifier,
            y0_top,
        }));
    }
}

struct ClientClipboard {
    host_text: Arc<Mutex<String>>,
    tx: EventSender,
    bus_conn: Connection,
}

#[interface(name = "org.qemu.Display1.Clipboard")]
impl ClientClipboard {
    #[zbus(name = "Register")]
    fn register(&self) {}

    #[zbus(name = "Unregister")]
    fn unregister(&self) {}

    #[zbus(name = "Grab")]
    async fn grab(&self, selection: u32, _serial: u32, mimes: Vec<String>) {
        if selection != 0 {
            return;
        }
        let wants = if mimes.iter().any(|m| m == "text/plain;charset=utf-8") {
            vec!["text/plain;charset=utf-8"]
        } else if mimes.iter().any(|m| m == "text/plain") {
            vec!["text/plain"]
        } else {
            return;
        };
        if let Ok(proxy) = QemuClipboardProxy::new(&self.bus_conn).await
            && let Ok((_mime, bytes)) = proxy.request(0, wants).await
            && let Ok(text) = String::from_utf8(bytes)
        {
            self.tx.send(ScanoutEvent::ClipboardText(text));
        }
    }

    #[zbus(name = "Release")]
    fn release(&self, _selection: u32) {}

    #[zbus(name = "Request")]
    fn request(&self, selection: u32, _mimes: Vec<String>) -> zbus::fdo::Result<(String, Vec<u8>)> {
        if selection != 0 {
            return Err(zbus::fdo::Error::Failed(
                "only clipboard selection 0 is supported".into(),
            ));
        }
        let text = self
            .host_text
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        Ok(("text/plain;charset=utf-8".to_string(), text.into_bytes()))
    }

    #[zbus(property, name = "Interfaces")]
    fn interfaces(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Active D-Bus client session connected to a running QEMU `-display dbus` instance.
pub struct QemuDisplayClient {
    cmd_tx: Sender<DisplayCommand>,
    event_rx: Receiver<ScanoutEvent>,
    initial_size: (u32, u32),
    worker: Option<JoinHandle<()>>,
}

impl QemuDisplayClient {
    /// Connect to QEMU's private D-Bus address, wait until `org.qemu` is ready, register the P2P
    /// scanout listener (and optionally clipboard sync), and spawn the background I/O thread.
    ///
    /// `waker` is pinged after every queued [`ScanoutEvent`], for callers that sleep in an event
    /// loop and drain with [`Self::try_recv_event`] instead of blocking on the channel.
    pub fn connect(
        dbus_addr: &str,
        head: u32,
        enable_clipboard: bool,
        timeout: Duration,
        waker: Option<Ping>,
    ) -> Result<Self> {
        let addr = dbus_addr.to_string();
        let (cmd_tx, cmd_rx) = mpsc::channel::<DisplayCommand>();
        let (tx, event_rx) = mpsc::channel::<ScanoutEvent>();
        let event_tx = EventSender { tx, waker };
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(u32, u32)>>();

        let worker = thread::Builder::new()
            .name(format!("droid-dbus-{head}"))
            .spawn(move || {
                if let Err(err) = run_dbus_worker(
                    &addr,
                    head,
                    enable_clipboard,
                    timeout,
                    cmd_rx,
                    event_tx,
                    ready_tx,
                ) {
                    warn!("QEMU D-Bus worker exited with error: {err:#}");
                }
            })
            .context("spawn QEMU D-Bus worker thread")?;

        let initial_size = ready_rx
            .recv()
            .context("QEMU D-Bus worker terminated before becoming ready")??;

        Ok(Self {
            cmd_tx,
            event_rx,
            initial_size,
            worker: Some(worker),
        })
    }

    /// Console width and height reported by QEMU at connection time.
    pub const fn initial_size(&self) -> (u32, u32) {
        self.initial_size
    }

    /// Return a cloneable sender for dispatching commands to QEMU.
    pub fn command_sender(&self) -> Sender<DisplayCommand> {
        self.cmd_tx.clone()
    }

    /// Send a single command to the QEMU display worker.
    pub fn send(&self, cmd: DisplayCommand) -> Result<()> {
        self.cmd_tx
            .send(cmd)
            .map_err(|_| anyhow::anyhow!("QEMU D-Bus worker channel closed"))
    }

    /// Drain the next available [`ScanoutEvent`] without blocking.
    pub fn try_recv_event(&self) -> Option<ScanoutEvent> {
        self.event_rx.try_recv().ok()
    }

    /// Wait up to `timeout` for the next [`ScanoutEvent`].
    pub fn recv_event_timeout(&self, timeout: Duration) -> Option<ScanoutEvent> {
        self.event_rx.recv_timeout(timeout).ok()
    }
}

impl Drop for QemuDisplayClient {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(DisplayCommand::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct ConnectedSession<'a> {
    conn: Connection,
    listener_conn: Connection,
    console: QemuConsoleProxy<'a>,
    keyboard: QemuKeyboardProxy<'a>,
    mouse: QemuMouseProxy<'a>,
    touch: QemuMultiTouchProxy<'a>,
    clipboard_proxy: Option<QemuClipboardProxy<'a>>,
    host_clipboard: Arc<Mutex<String>>,
    width: u32,
    height: u32,
}

async fn connect_session(
    dbus_addr: &str,
    head: u32,
    enable_clipboard: bool,
    timeout: Duration,
    event_tx: EventSender,
) -> Result<ConnectedSession<'static>> {
    let console_path = format!("/org/qemu/Display1/Console_{head}");
    let host_clipboard = Arc::new(Mutex::new(String::new()));

    let deadline = Instant::now() + timeout;
    let conn = loop {
        if let Ok(conn) = ConnBuilder::address(dbus_addr).build().await {
            let probe = QemuConsoleProxy::builder(&conn)
                .destination(QEMU_BUS_NAME)
                .path(console_path.as_str())
                .build()
                .await;
            if let Ok(console) = probe
                && console.width().await.is_ok()
            {
                break conn;
            }
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for QEMU D-Bus console at {dbus_addr} ({console_path})");
        }
        thread::sleep(Duration::from_millis(50));
    };

    let console = QemuConsoleProxy::builder(&conn)
        .destination(QEMU_BUS_NAME)
        .path(console_path.clone())
        .build()
        .await?;
    let keyboard = QemuKeyboardProxy::builder(&conn)
        .destination(QEMU_BUS_NAME)
        .path(console_path.clone())
        .build()
        .await?;
    let mouse = QemuMouseProxy::builder(&conn)
        .destination(QEMU_BUS_NAME)
        .path(console_path.clone())
        .build()
        .await?;
    let touch = QemuMultiTouchProxy::builder(&conn)
        .destination(QEMU_BUS_NAME)
        .path(console_path)
        .build()
        .await?;

    let width = console.width().await.unwrap_or(1280);
    let height = console.height().await.unwrap_or(720);

    // Establish peer-to-peer Unix socketpair listener: QEMU authenticates as P2P server, we
    // connect as P2P client serving `/org/qemu/Display1/Listener` (both v1 and ScanoutDMABUF2).
    let (local_stream, peer_stream) =
        UnixStream::pair().context("create Unix socketpair for QEMU listener")?;
    let peer_fd: StdOwnedFd = peer_stream.into();
    let zbus_fd = Fd::from(peer_fd);

    console
        .register_listener(zbus_fd)
        .await
        .context("RegisterListener failed")?;

    let listener_conn = ConnBuilder::unix_stream(local_stream)
        .p2p()
        .serve_at(
            LISTENER_PATH,
            ListenerV1 {
                tx: event_tx.clone(),
            },
        )
        .serve_at(
            LISTENER_PATH,
            ListenerDmabuf2 {
                tx: event_tx.clone(),
            },
        )
        .build()
        .await
        .context("connect P2P D-Bus listener socket")?;

    // Optional bidirectional clipboard registration.
    let clipboard_proxy = if enable_clipboard {
        let _ = conn
            .object_server()
            .at(
                CLIPBOARD_PATH,
                ClientClipboard {
                    host_text: Arc::clone(&host_clipboard),
                    tx: event_tx,
                    bus_conn: conn.clone(),
                },
            )
            .await;
        match QemuClipboardProxy::new(&conn).await {
            Ok(proxy) => {
                if let Err(err) = proxy.register().await {
                    debug!("QEMU clipboard Register skipped: {err}");
                    None
                } else {
                    Some(proxy)
                }
            }
            Err(_) => None,
        }
    } else {
        None
    };

    Ok(ConnectedSession {
        conn,
        listener_conn,
        console,
        keyboard,
        mouse,
        touch,
        clipboard_proxy,
        host_clipboard,
        width,
        height,
    })
}

fn run_dbus_worker(
    dbus_addr: &str,
    head: u32,
    enable_clipboard: bool,
    timeout: Duration,
    cmd_rx: Receiver<DisplayCommand>,
    event_tx: EventSender,
    ready_tx: Sender<Result<(u32, u32)>>,
) -> Result<()> {
    let session = match zbus::block_on(connect_session(
        dbus_addr,
        head,
        enable_clipboard,
        timeout,
        event_tx,
    )) {
        Ok(s) => s,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return Ok(());
        }
    };

    let _ = ready_tx.send(Ok((session.width, session.height)));

    // IMPORTANT: `cmd_rx.recv()` runs OUTSIDE `zbus::block_on` so zbus's helper thread continuously
    // services incoming `ScanoutDMABUF2` / `UpdateDMABUF` calls without blocking QEMU's GPU lock.
    let mut clipboard_serial: u32 = 0;
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            DisplayCommand::Key { qnum, pressed } => {
                let res = zbus::block_on(async {
                    if pressed {
                        session.keyboard.press(qnum).await
                    } else {
                        session.keyboard.release(qnum).await
                    }
                });
                if let Err(err) = res {
                    debug!("Keyboard call failed: {err}");
                }
            }
            DisplayCommand::MouseAbs { x, y } => {
                if let Err(err) = zbus::block_on(session.mouse.set_abs_position(x, y)) {
                    debug!("Mouse.SetAbsPosition({x}, {y}) failed: {err}");
                }
            }
            DisplayCommand::MouseButton { button, pressed } => {
                let res = zbus::block_on(async {
                    if pressed {
                        session.mouse.press(button).await
                    } else {
                        session.mouse.release(button).await
                    }
                });
                if let Err(err) = res {
                    debug!("Mouse button call failed: {err}");
                }
            }
            DisplayCommand::Touch { kind, slot, x, y } => {
                if let Err(err) =
                    zbus::block_on(session.touch.send_event(kind.as_u32(), slot, x, y))
                {
                    debug!("MultiTouch.SendEvent failed: {err}");
                }
            }
            DisplayCommand::SetUiInfo {
                width_mm,
                height_mm,
                width,
                height,
            } => {
                if let Err(err) = zbus::block_on(
                    session
                        .console
                        .set_ui_info(width_mm, height_mm, 0, 0, width, height),
                ) {
                    debug!("Console.SetUIInfo failed: {err}");
                }
            }
            DisplayCommand::SetClipboardText(text) => {
                if let Some(proxy) = &session.clipboard_proxy {
                    if let Ok(mut guard) = session.host_clipboard.lock() {
                        *guard = text;
                    }
                    clipboard_serial = clipboard_serial.wrapping_add(1);
                    let _ = zbus::block_on(proxy.grab(
                        0,
                        clipboard_serial,
                        vec!["text/plain;charset=utf-8"],
                    ));
                }
            }
            DisplayCommand::Shutdown => break,
        }
    }

    if let Some(proxy) = session.clipboard_proxy {
        let _ = zbus::block_on(proxy.unregister());
    }
    drop(session.listener_conn);
    drop(session.conn);
    Ok(())
}

/// CPU-side ARGB8888 framebuffer maintained from QEMU SHM `Scanout` / `Update` events.
#[derive(Debug, Clone, Default)]
pub struct ShmFramebuffer {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Pixels stored as tightly-packed little-endian `XRGB8888` / `ARGB8888` (`[B, G, R, A]` bytes).
    pub argb: Vec<u8>,
}

impl ShmFramebuffer {
    /// Replace the framebuffer with a full `Scanout` event.
    pub fn apply_scanout(
        &mut self,
        width: u32,
        height: u32,
        stride: u32,
        pixman_format: u32,
        data: &[u8],
    ) {
        self.width = width;
        self.height = height;
        let pixel_bytes = usize::try_from(width)
            .unwrap_or(0)
            .saturating_mul(usize::try_from(height).unwrap_or(0))
            .saturating_mul(4);
        self.argb.resize(pixel_bytes, 0);
        self.blit_rect(0, 0, width, height, stride, pixman_format, data);
    }

    /// Blit a partial `Update` rect into the current framebuffer.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors QEMU org.qemu.Display1.Listener.Update fields"
    )]
    pub fn apply_update(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        stride: u32,
        pixman_format: u32,
        data: &[u8],
    ) {
        if x < 0 || y < 0 || width <= 0 || height <= 0 {
            return;
        }
        let Ok(ux) = u32::try_from(x) else { return };
        let Ok(uy) = u32::try_from(y) else { return };
        let Ok(uw) = u32::try_from(width) else { return };
        let Ok(uh) = u32::try_from(height) else {
            return;
        };
        self.blit_rect(ux, uy, uw, uh, stride, pixman_format, data);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal blit helper taking destination rect, stride, format, and pixel slice"
    )]
    fn blit_rect(
        &mut self,
        dx: u32,
        dy: u32,
        rw: u32,
        rh: u32,
        src_stride: u32,
        pixman_format: u32,
        data: &[u8],
    ) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        let dst_w = usize::try_from(self.width).unwrap_or(0);
        let dst_h = usize::try_from(self.height).unwrap_or(0);
        let start_x = usize::try_from(dx).unwrap_or(0);
        let start_y = usize::try_from(dy).unwrap_or(0);
        let copy_w = usize::try_from(rw)
            .unwrap_or(0)
            .min(dst_w.saturating_sub(start_x));
        let copy_h = usize::try_from(rh)
            .unwrap_or(0)
            .min(dst_h.saturating_sub(start_y));
        let stride = usize::try_from(src_stride).unwrap_or(0);
        let swap_rb = matches!(pixman_format, PIXMAN_X8B8G8R8 | PIXMAN_A8B8G8R8);

        for row in 0..copy_h {
            let src_off = row.saturating_mul(stride);
            let dst_off = ((start_y + row) * dst_w + start_x) * 4;
            let row_bytes = copy_w * 4;
            if src_off + row_bytes > data.len() || dst_off + row_bytes > self.argb.len() {
                break;
            }
            let src_row = &data[src_off..src_off + row_bytes];
            let dst_row = &mut self.argb[dst_off..dst_off + row_bytes];
            if swap_rb {
                let (src_px, _) = src_row.as_chunks::<4>();
                let (dst_px, _) = dst_row.as_chunks_mut::<4>();
                for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 0xff;
                }
            } else {
                dst_row.copy_from_slice(src_row);
                let (dst_px, _) = dst_row.as_chunks_mut::<4>();
                for px in dst_px {
                    px[3] = 0xff;
                }
            }
        }
    }

    /// Encode the current framebuffer as an RGBA PNG byte vector.
    pub fn encode_png(&self) -> Result<Vec<u8>> {
        if self.width == 0 || self.height == 0 {
            bail!("framebuffer is empty");
        }
        let mut rgba = vec![0u8; self.argb.len()];
        let (src_px, _) = self.argb.as_chunks::<4>();
        let (dst_px, _) = rgba.as_chunks_mut::<4>();
        for (src, dst) in src_px.iter().zip(dst_px.iter_mut()) {
            dst[0] = src[2]; // R
            dst[1] = src[1]; // G
            dst[2] = src[0]; // B
            dst[3] = 0xff; // A
        }
        encode_rgba_png(self.width, self.height, &rgba)
    }
}

/// Encode tightly-packed RGBA8888 pixels to a PNG byte buffer.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().context("write PNG header")?;
        writer
            .write_image_data(rgba)
            .context("write PNG pixel data")?;
    }
    let _ = out.flush();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_framebuffer_blits_and_encodes_png() {
        let mut fb = ShmFramebuffer::default();
        // 4x2 BGRA (X8R8G8B8 little-endian) solid blue [B=255, G=0, R=0, X=0]
        let mut raw = Vec::new();
        for _ in 0..8 {
            raw.extend_from_slice(&[0xff, 0x00, 0x00, 0x00]);
        }
        fb.apply_scanout(4, 2, 16, PIXMAN_X8R8G8B8, &raw);
        assert_eq!(fb.width, 4);
        assert_eq!(fb.height, 2);
        // Patch pixel (1, 1) to red [B=0, G=0, R=255, X=0]
        fb.apply_update(1, 1, 1, 1, 4, PIXMAN_X8R8G8B8, &[0x00, 0x00, 0xff, 0x00]);
        let off = (4 + 1) * 4;
        assert_eq!(&fb.argb[off..off + 4], &[0x00, 0x00, 0xff, 0xff]);

        let png_bytes = fb.encode_png().unwrap();
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}
