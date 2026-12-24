//! Wayland viewer with zero-copy DMA-BUF scanout, SHM fallback, stacked HUD subsurface,
//! pure-Rust XKB (`kbvm`), pointer-lock FPS mouse-look, and clipboard sync.

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use calloop::generic::Generic;
use calloop::ping::{PingSource, make_ping};
use calloop::{Dispatcher, EventLoop, Interest, Mode, PostAction};
use kbvm::lookup::LookupTable;
use kbvm::xkb::Context as XkbContext;
use kbvm::xkb::diagnostic::WriteToLog;
use kbvm::{Components, Keycode};
use log::{debug, info, warn};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, FrameCallbackData};
use smithay_client_toolkit::data_device_manager::data_device::{DataDevice, DataDeviceHandler};
use smithay_client_toolkit::data_device_manager::data_offer::{DataOfferHandler, DragOffer};
use smithay_client_toolkit::data_device_manager::data_source::{
    CopyPasteSource, DataSourceHandler,
};
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, WritePipe};
use smithay_client_toolkit::dispatch2::Dispatch2;
use smithay_client_toolkit::dmabuf::{DmabufFeedback, DmabufHandler, DmabufState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::seat::pointer_constraints::{
    PointerConstraintsHandler, PointerConstraintsState,
};
use smithay_client_toolkit::seat::relative_pointer::{
    RelativeMotionEvent, RelativePointerHandler, RelativePointerState,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::subcompositor::SubcompositorState;
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use wayland_client::backend::{ObjectId, ReadEventsGuard, WaylandError};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::wl_keyboard::KeyState;
use wayland_client::protocol::{
    wl_buffer, wl_data_device, wl_data_source, wl_keyboard, wl_output, wl_pointer, wl_region,
    wl_seat, wl_shm, wl_subsurface, wl_surface,
};
use wayland_client::{Connection, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_feedback_v1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_confined_pointer_v1, zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1;
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};

use crate::config::DisplayMode;
use crate::dbus_client::{
    DisplayCommand, DmaBufScanout, PIXMAN_X8R8G8B8, QemuDisplayClient, ScanoutEvent, ShmFramebuffer,
};
use crate::hud::render_hud;
use crate::input::{GuestAction, HostEvent, InputEngine, letterbox_rect, window_to_guest_norm};
use crate::instance::{live_status, load_instance};
use crate::ipc::{IpcRequest, send_request};
use crate::keymap::{MouseButton, TouchProfile};
use crate::paths::AppPaths;

/// Interval between steps of a running tap, swipe, or pinch gesture.
const GESTURE_TICK: Duration = Duration::from_millis(8);

/// Configuration options for launching the Wayland viewer.
#[derive(Debug, Clone, Default)]
pub struct ViewerOptions {
    /// Optional touch-mapper profile path (or profile name in `$XDG_CONFIG_HOME/droid/profiles/`).
    pub profile: Option<PathBuf>,
    /// Start with touch-mapper enabled immediately in Normal mode.
    pub keymap_on: bool,
    /// Start with coordinate picker enabled.
    pub picker_on: bool,
    /// Optional auto-exit timeout in milliseconds (used by headless verification tests).
    pub exit_after_ms: Option<u64>,
}

/// Attach the Wayland viewer to an already-running instance.
pub fn attach_viewer(paths: &AppPaths, name: &str, options: ViewerOptions) -> Result<()> {
    let config = load_instance(paths, name)?;
    let status = live_status(paths, name).with_context(|| {
        format!("instance {name:?} is not running (start it with `droid start {name}`)")
    })?;

    let profile =
        load_profile_for_viewer(paths, options.profile.as_deref(), config.profile.as_deref())?;
    let (waker, wakeups) = make_ping().context("create D-Bus wakeup source")?;
    let dbus_client = QemuDisplayClient::connect(
        &status.dbus_addr,
        0,
        true,
        Duration::from_secs(10),
        Some(waker),
    )
    .context("connect Wayland viewer to QEMU D-Bus display")?;

    let (gw, gh) = dbus_client.initial_size();
    let control_sock = paths.control_socket(name);
    let title = format!("droid - {name}");

    run_wayland_loop(
        &title,
        gw.max(config.width),
        gh.max(config.height),
        status.mode,
        Some((dbus_client, wakeups)),
        Some(control_sock),
        Some(profile),
        options,
    )
}

/// Launch a standalone SHM demo viewer (no VM required) for headless `cage` + `grim` verification
/// of Wayland presentation, HUD subsurface compositing, keymap hints, and coordinate picker.
pub fn run_demo_viewer(
    width: u32,
    height: u32,
    mode: DisplayMode,
    options: ViewerOptions,
) -> Result<()> {
    let profile = if let Some(path) = options.profile.as_deref() {
        TouchProfile::load(path)?
    } else {
        TouchProfile::default_fps_profile()
    };
    run_wayland_loop(
        "droid - demo",
        width,
        height,
        mode,
        None,
        None,
        Some(profile),
        options,
    )
}

fn load_profile_for_viewer(
    paths: &AppPaths,
    cli_override: Option<&std::path::Path>,
    instance_default: Option<&str>,
) -> Result<TouchProfile> {
    if let Some(p) = cli_override {
        if p.is_file() {
            return TouchProfile::load(p);
        }
        let by_name = paths.profiles_dir().join(format!("{}.toml", p.display()));
        if by_name.is_file() {
            return TouchProfile::load(&by_name);
        }
        bail!(
            "touch profile not found at {} or {}",
            p.display(),
            by_name.display()
        );
    }
    if let Some(name) = instance_default {
        let p = PathBuf::from(name);
        if p.is_file() {
            return TouchProfile::load(&p);
        }
        let by_name = paths.profiles_dir().join(format!("{name}.toml"));
        if by_name.is_file() {
            return TouchProfile::load(&by_name);
        }
    }
    Ok(TouchProfile::default_fps_profile())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Wayland viewer entrypoint wires display source, control socket, profile, and options"
)]
fn run_wayland_loop(
    title: &str,
    initial_w: u32,
    initial_h: u32,
    initial_mode: DisplayMode,
    dbus: Option<(QemuDisplayClient, PingSource)>,
    control_sock: Option<PathBuf>,
    profile: Option<TouchProfile>,
    options: ViewerOptions,
) -> Result<()> {
    let (dbus_client, dbus_wakeups) = dbus.unzip();
    let conn = Connection::connect_to_env().context("connect to Wayland display")?;
    let (globals, mut event_queue) =
        registry_queue_init::<ViewerApp>(&conn).context("init Wayland registry")?;
    let qh = event_queue.handle();

    let registry_state = RegistryState::new(&globals);
    let compositor = CompositorState::bind(&globals, &qh).context("bind wl_compositor")?;
    let subcompositor =
        SubcompositorState::bind(compositor.wl_compositor().clone(), &globals, &qh).ok();
    let xdg_shell = XdgShell::bind(&globals, &qh).context("bind xdg_wm_base")?;
    let shm = Shm::bind(&globals, &qh).context("bind wl_shm")?;
    let output_state = OutputState::new(&globals, &qh);
    let seat_state = SeatState::new(&globals, &qh);
    let dmabuf_state = DmabufState::new(&globals, &qh);
    let pointer_constraints = PointerConstraintsState::bind(&globals, &qh);
    let relative_pointer_state = RelativePointerState::bind(&globals, &qh);
    let data_device_manager = DataDeviceManagerState::bind(&globals, &qh).ok();
    let viewporter = globals
        .bind::<wp_viewporter::WpViewporter, _, _>(&qh, 1..=1, NoopDispatch)
        .ok();

    let main_surface = compositor.create_surface(&qh);
    let window = xdg_shell.create_window(main_surface, WindowDecorations::RequestServer, &qh);
    window.set_title(title);
    window.set_app_id("droid");
    window.set_min_size(Some((320, 240)));

    let main_viewport = viewporter
        .as_ref()
        .map(|vp| vp.get_viewport(window.wl_surface(), &qh, NoopDispatch));

    // Layer 1: aspect-preserved guest video subsurface (empty input region so pointer coords stay
    // window-relative on `window.wl_surface()`).
    let (video_subsurface, video_surface, video_viewport) = if let Some(sub) = &subcompositor {
        let (sub_surf, wl_surf) = sub.create_subsurface(window.wl_surface().clone(), &qh);
        sub_surf.place_above(window.wl_surface());
        sub_surf.set_desync();
        let empty_region = compositor.wl_compositor().create_region(&qh, NoopDispatch);
        wl_surf.set_input_region(Some(&empty_region));
        empty_region.destroy();
        let vp = viewporter
            .as_ref()
            .map(|v| v.get_viewport(&wl_surf, &qh, NoopDispatch));
        (Some(sub_surf), Some(wl_surf), vp)
    } else {
        (None, None, None)
    };

    // Layer 2: stacked HUD overlay subsurface placed above video, aligned to the same letterbox rect.
    let (hud_subsurface, hud_surface) = if let Some(sub) = &subcompositor {
        let (sub_surf, wl_surf) = sub.create_subsurface(window.wl_surface().clone(), &qh);
        if let Some(vs) = &video_surface {
            sub_surf.place_above(vs);
        } else {
            sub_surf.place_above(window.wl_surface());
        }
        sub_surf.set_desync();
        let empty_region = compositor.wl_compositor().create_region(&qh, NoopDispatch);
        wl_surf.set_input_region(Some(&empty_region));
        empty_region.destroy();
        (Some(sub_surf), Some(wl_surf))
    } else {
        (None, None)
    };

    window.commit();

    let backdrop_pool = SlotPool::new(4096, &shm).context("create backdrop wl_shm pool")?;
    let main_pool = SlotPool::new((initial_w * initial_h * 4) as usize, &shm)
        .context("create main wl_shm pool")?;
    let hud_pool = SlotPool::new((initial_w * initial_h * 4) as usize, &shm)
        .context("create HUD wl_shm pool")?;

    let mut input = InputEngine::new(initial_w, initial_h, initial_mode);
    if let Some(prof) = &profile {
        let _ = input.load_profile(prof);
    }
    if options.keymap_on {
        let _ = input.set_keymap_enabled(true);
    }

    let mut shm_fb = ShmFramebuffer::default();
    if dbus_client.is_none() {
        // Populate crisp synthetic Android-style demo frame when running in demo/headless mode.
        populate_demo_frame(&mut shm_fb, initial_w, initial_h);
    }

    let mut app = ViewerApp {
        registry_state,
        output_state,
        seat_state,
        shm,
        dmabuf_state,
        pointer_constraints,
        relative_pointer_state,
        data_device_manager,
        window,
        main_viewport,
        video_subsurface,
        video_surface,
        video_viewport,
        hud_subsurface,
        hud_surface,
        backdrop_pool,
        main_pool,
        hud_pool,
        active_backdrop_buf: None,
        active_dmabuf_buf: None,
        active_shm_buf: None,
        active_hud_buf: None,
        pending_dmabufs: Vec::new(),
        dmabuf_seq: 0,
        dmabuf_crop: None,
        dmabuf_y0_top: false,
        last_dmabuf_sig: None,
        configured: false,
        closed: false,
        win_w: initial_w,
        win_h: initial_h,
        guest_w: initial_w,
        guest_h: initial_h,
        shm_fb,
        backdrop_dirty: true,
        dmabuf_dirty: false,
        shm_dirty: dbus_client.is_none(),
        hud_dirty: true,
        video_frame_pending: false,
        hud_frame_pending: false,
        last_tick: None,
        dbus_cmd: dbus_client.as_ref().map(QemuDisplayClient::command_sender),
        dbus_client,
        control_sock,
        profile,
        input,
        pointer: None,
        relative_pointer: None,
        locked_pointer: None,
        keyboard: None,
        kbvm_table: None,
        kbvm_components: Components::default(),
        data_device: None,
        clipboard_source: None,
        clipboard_text: String::new(),
        last_input_serial: 0,
    };

    if options.picker_on {
        let _ = app.input.handle_event(HostEvent::Key {
            evdev: 29,
            pressed: true,
        });
        let _ = app.input.handle_event(HostEvent::Key {
            evdev: 42,
            pressed: true,
        });
        let _ = app.input.handle_event(HostEvent::Key {
            evdev: 25,
            pressed: true,
        });
        for k in [29, 42, 25] {
            let _ = app.input.handle_event(HostEvent::Key {
                evdev: k,
                pressed: false,
            });
        }
        app.hud_dirty = true;
    }

    // Complete initial Wayland configure roundtrip.
    event_queue
        .roundtrip(&mut app)
        .context("initial Wayland roundtrip")?;

    // Every source only has to end the wait: the loop body then drains whatever is ready.
    let mut event_loop: EventLoop<()> = EventLoop::try_new().context("create event loop")?;
    let wayland_source = Dispatcher::new(
        Generic::new(conn.clone(), Interest::READ, Mode::Level),
        |_, _, _| Ok(PostAction::Continue),
    );
    let wayland_token = event_loop
        .handle()
        .register_dispatcher(wayland_source.clone())
        .context("watch Wayland connection")?;
    if let Some(wakeups) = dbus_wakeups {
        event_loop
            .handle()
            .insert_source(wakeups, |(), (), ()| {})
            .map_err(|err| err.error)
            .context("watch D-Bus wakeups")?;
    }

    let exit_at = options
        .exit_after_ms
        .map(|ms| Instant::now() + Duration::from_millis(ms));

    loop {
        event_queue
            .dispatch_pending(&mut app)
            .context("dispatch Wayland queue")?;
        if app.closed || exit_at.is_some_and(|at| Instant::now() >= at) {
            return Ok(());
        }
        app.drain_dbus_events(&qh);
        let tick_at = app.advance_gestures(&qh);
        app.present_pending(&qh);

        // Also wait for the socket to drain if the compositor is not keeping up with requests.
        let wait_writable = !flush_wayland(&conn)?;
        if wayland_source.as_source_ref().interest.writable != wait_writable {
            wayland_source.as_source_mut().interest.writable = wait_writable;
            event_loop
                .handle()
                .update(&wayland_token)
                .context("update Wayland readiness interest")?;
        }

        let Some(read_guard) = event_queue.prepare_read() else {
            continue;
        };
        let timeout = [tick_at, exit_at]
            .into_iter()
            .flatten()
            .min()
            .map(|at| at.saturating_duration_since(Instant::now()));
        event_loop
            .dispatch(timeout, &mut ())
            .context("wait for viewer events")?;
        read_wayland(read_guard)?;
    }
}

/// Send buffered requests; `false` means the socket is full and some are still queued.
fn flush_wayland(conn: &Connection) -> Result<bool> {
    match conn.flush() {
        Ok(()) => Ok(true),
        Err(WaylandError::Io(err))
            if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
        {
            Ok(false)
        }
        Err(err) => Err(err).context("Wayland display connection failed while flushing"),
    }
}

/// Queue the events that have arrived, if any, without blocking.
fn read_wayland(guard: ReadEventsGuard) -> Result<()> {
    match guard.read() {
        Ok(_) => Ok(()),
        Err(WaylandError::Io(err))
            if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
        {
            Ok(())
        }
        Err(err) => Err(err).context("Wayland display connection failed while reading"),
    }
}

fn populate_demo_frame(fb: &mut ShmFramebuffer, width: u32, height: u32) {
    let mut raw = vec![0u8; (width * height * 4) as usize];
    for y in 0..height {
        for x in 0..width {
            let off = ((y * width + x) * 4) as usize;
            // Subtle slate-blue gradient backdrop with a crisp center grid for visual verification.
            let r = 18u8.saturating_add(((x * 24) / width.max(1)) as u8);
            let g = 24u8.saturating_add(((y * 28) / height.max(1)) as u8);
            let b = 36u8.saturating_add((((x + y) * 32) / (width + height).max(1)) as u8);
            let grid = x % 64 == 0 || y % 64 == 0;
            raw[off] = if grid { b.saturating_add(16) } else { b };
            raw[off + 1] = if grid { g.saturating_add(14) } else { g };
            raw[off + 2] = if grid { r.saturating_add(12) } else { r };
            raw[off + 3] = 0xff;
        }
    }
    fb.apply_scanout(width, height, width * 4, PIXMAN_X8R8G8B8, &raw);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DmabufSignature {
    width: u32,
    height: u32,
    backing_width: u32,
    backing_height: u32,
    x: u32,
    y: u32,
    fourcc: u32,
    modifier: u64,
    num_planes: usize,
    y0_top: bool,
}

struct PendingDmabuf {
    params_id: ObjectId,
    seq: u64,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    backing_width: u32,
    backing_height: u32,
    fourcc: u32,
    modifier: u64,
    num_planes: usize,
    y0_top: bool,
}

struct ViewerApp {
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    shm: Shm,
    dmabuf_state: DmabufState,
    pointer_constraints: PointerConstraintsState,
    relative_pointer_state: RelativePointerState,
    data_device_manager: Option<DataDeviceManagerState>,

    window: Window,
    main_viewport: Option<wp_viewport::WpViewport>,
    video_subsurface: Option<wl_subsurface::WlSubsurface>,
    video_surface: Option<wl_surface::WlSurface>,
    video_viewport: Option<wp_viewport::WpViewport>,
    hud_subsurface: Option<wl_subsurface::WlSubsurface>,
    hud_surface: Option<wl_surface::WlSurface>,
    backdrop_pool: SlotPool,
    main_pool: SlotPool,
    hud_pool: SlotPool,

    active_backdrop_buf: Option<Buffer>,
    active_dmabuf_buf: Option<wl_buffer::WlBuffer>,
    active_shm_buf: Option<Buffer>,
    active_hud_buf: Option<Buffer>,
    pending_dmabufs: Vec<PendingDmabuf>,
    dmabuf_seq: u64,
    dmabuf_crop: Option<(u32, u32, u32, u32, u32, u32)>,
    dmabuf_y0_top: bool,
    last_dmabuf_sig: Option<DmabufSignature>,

    configured: bool,
    closed: bool,
    win_w: u32,
    win_h: u32,
    guest_w: u32,
    guest_h: u32,

    shm_fb: ShmFramebuffer,
    backdrop_dirty: bool,
    dmabuf_dirty: bool,
    shm_dirty: bool,
    hud_dirty: bool,
    /// The compositor still owes a frame callback for the last SHM video commit.
    video_frame_pending: bool,
    /// The compositor still owes a frame callback for the last HUD commit.
    hud_frame_pending: bool,
    /// When the running gestures were last advanced (`None` while none is running).
    last_tick: Option<Instant>,

    dbus_client: Option<QemuDisplayClient>,
    dbus_cmd: Option<Sender<DisplayCommand>>,
    control_sock: Option<PathBuf>,
    profile: Option<TouchProfile>,
    input: InputEngine,

    pointer: Option<wl_pointer::WlPointer>,
    relative_pointer: Option<zwp_relative_pointer_v1::ZwpRelativePointerV1>,
    locked_pointer: Option<zwp_locked_pointer_v1::ZwpLockedPointerV1>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    kbvm_table: Option<LookupTable>,
    kbvm_components: Components,

    data_device: Option<DataDevice>,
    clipboard_source: Option<CopyPasteSource>,
    clipboard_text: String,
    last_input_serial: u32,
}

impl ViewerApp {
    fn drain_dbus_events(&mut self, qh: &QueueHandle<Self>) {
        let mut events = Vec::new();
        if let Some(client) = &self.dbus_client {
            while let Some(ev) = client.try_recv_event() {
                events.push(ev);
            }
        }
        for ev in events {
            match ev {
                ScanoutEvent::ShmScanout {
                    width,
                    height,
                    stride,
                    pixman_format,
                    data,
                } => {
                    self.dmabuf_seq = self.dmabuf_seq.wrapping_add(1);
                    if let Some(buf) = self.active_dmabuf_buf.take() {
                        buf.destroy();
                    }
                    self.dmabuf_dirty = false;
                    self.dmabuf_crop = None;
                    self.dmabuf_y0_top = false;
                    self.last_dmabuf_sig = None;
                    let dims_changed =
                        self.guest_w != width.max(1) || self.guest_h != height.max(1);
                    self.guest_w = width.max(1);
                    self.guest_h = height.max(1);
                    self.input.set_dimensions(self.guest_w, self.guest_h);
                    self.shm_fb
                        .apply_scanout(width, height, stride, pixman_format, &data);
                    self.shm_dirty = true;
                    if dims_changed {
                        self.backdrop_dirty = true;
                        self.hud_dirty = true;
                    }
                }
                ScanoutEvent::ShmUpdate {
                    x,
                    y,
                    width,
                    height,
                    stride,
                    pixman_format,
                    data,
                } => {
                    self.shm_fb
                        .apply_update(x, y, width, height, stride, pixman_format, &data);
                    self.shm_dirty = true;
                }
                ScanoutEvent::DmaBufScanout(scanout) => {
                    self.attach_dmabuf(scanout, qh);
                }
                ScanoutEvent::DmaBufUpdate {
                    x,
                    y,
                    width,
                    height,
                } => {
                    if self.configured && self.active_dmabuf_buf.is_some() {
                        self.present_dmabuf_frame(Some((x, y, width, height)), false);
                    } else if self.active_dmabuf_buf.is_some() {
                        self.dmabuf_dirty = true;
                    }
                }
                ScanoutEvent::ClipboardText(text) => {
                    self.set_host_clipboard(text, qh);
                }
                ScanoutEvent::Disabled | ScanoutEvent::CursorDefine { .. } => {}
            }
        }
    }

    /// Advance running gestures and return when they are next due, or `None` if none is running.
    fn advance_gestures(&mut self, qh: &QueueHandle<Self>) -> Option<Instant> {
        if !self.input.has_timed_gesture() {
            self.last_tick = None;
            return None;
        }
        let now = Instant::now();
        let mut last = *self.last_tick.get_or_insert(now);
        let elapsed = now.duration_since(last);
        if elapsed >= GESTURE_TICK {
            let dt_ms = u32::try_from(elapsed.as_millis()).unwrap_or(u32::MAX);
            // Carry the sub-millisecond remainder over so gestures keep their configured duration.
            last += Duration::from_millis(u64::from(dt_ms));
            self.last_tick = Some(last);
            self.process_host_event(HostEvent::Tick { dt_ms }, qh);
        }
        if !self.input.has_timed_gesture() {
            // The next gesture may start much later, and that pause is not part of it.
            self.last_tick = None;
            return None;
        }
        Some(last + GESTURE_TICK)
    }

    /// Present whatever changed since the last call, once the window is configured.
    ///
    /// SHM video and HUD redraws copy whole frames, so they wait for the compositor's frame
    /// callback. A resize skips that wait: every layer has to change size together.
    fn present_pending(&mut self, qh: &QueueHandle<Self>) {
        if !self.configured {
            return;
        }
        let resized = self.backdrop_dirty;
        if self.backdrop_dirty {
            self.present_backdrop();
        }
        if self.dmabuf_dirty && self.active_dmabuf_buf.is_some() {
            self.present_dmabuf_frame(None, true);
        }
        if self.shm_dirty
            && self.active_dmabuf_buf.is_none()
            && (resized || !self.video_frame_pending)
        {
            self.present_shm_frame(qh);
        }
        if self.hud_dirty && (resized || !self.hud_frame_pending) {
            self.present_hud_overlay(qh);
        }
    }

    fn content_rect(&self) -> (i32, i32, u32, u32) {
        let (ox, oy, rw, rh) = letterbox_rect(self.win_w, self.win_h, self.guest_w, self.guest_h);
        (
            ox.round() as i32,
            oy.round() as i32,
            (rw.round().max(1.0)) as u32,
            (rh.round().max(1.0)) as u32,
        )
    }

    fn attach_dmabuf(&mut self, scanout: DmaBufScanout, qh: &QueueHandle<Self>) {
        if scanout.planes.is_empty() || scanout.width == 0 || scanout.height == 0 {
            return;
        }
        let Ok(params) = self.dmabuf_state.create_params(qh) else {
            warn!("compositor does not expose zwp_linux_dmabuf_v1; waiting for SHM scanout");
            return;
        };
        for (idx, plane) in scanout.planes.iter().enumerate() {
            let Ok(plane_idx) = u32::try_from(idx) else {
                break;
            };
            params.add(
                plane.fd.as_fd(),
                plane_idx,
                plane.offset,
                plane.stride,
                scanout.modifier,
            );
        }
        let bw_u = scanout.backing_width.max(scanout.width);
        let bh_u = scanout.backing_height.max(scanout.height);
        let bw = i32::try_from(bw_u).unwrap_or(1);
        let bh = i32::try_from(bh_u).unwrap_or(1);
        let sig = DmabufSignature {
            width: scanout.width,
            height: scanout.height,
            backing_width: bw_u,
            backing_height: bh_u,
            x: scanout.x,
            y: scanout.y,
            fourcc: scanout.fourcc,
            modifier: scanout.modifier,
            num_planes: scanout.planes.len(),
            y0_top: scanout.y0_top,
        };
        if self.last_dmabuf_sig != Some(sig) {
            debug!(
                "importing DMA-BUF: {}x{} backing={}x{} crop=({}, {}) fourcc={} mod=0x{:016x} planes={} y0_top={}",
                scanout.width,
                scanout.height,
                bw_u,
                bh_u,
                scanout.x,
                scanout.y,
                format_fourcc(scanout.fourcc),
                scanout.modifier,
                scanout.planes.len(),
                scanout.y0_top,
            );
            self.last_dmabuf_sig = Some(sig);
        }

        // Always pass empty flags (`0`) and handle OpenGL bottom-up (`y0_top == true`) scanouts
        // via `wl_surface::set_buffer_transform(Flipped180)`: wlroots rejects any non-zero
        // `zwp_linux_buffer_params_v1::Flags` (including `YInvert`). Use async `create` rather
        // than `create_immed` so compositor rejections deliver a non-fatal `failed` event instead
        // of killing the Wayland connection with protocol error 7.
        let params_obj = params.create(
            bw,
            bh,
            scanout.fourcc,
            zwp_linux_buffer_params_v1::Flags::empty(),
        );
        self.dmabuf_seq = self.dmabuf_seq.wrapping_add(1);
        self.pending_dmabufs.push(PendingDmabuf {
            params_id: params_obj.id(),
            seq: self.dmabuf_seq,
            x: scanout.x,
            y: scanout.y,
            width: scanout.width,
            height: scanout.height,
            backing_width: bw_u,
            backing_height: bh_u,
            fourcc: scanout.fourcc,
            modifier: scanout.modifier,
            num_planes: scanout.planes.len(),
            y0_top: scanout.y0_top,
        });
    }

    fn present_dmabuf_frame(&mut self, damage: Option<(i32, i32, i32, i32)>, commit_parent: bool) {
        let Some(buf) = &self.active_dmabuf_buf else {
            self.dmabuf_dirty = false;
            return;
        };
        let (bw, bh) = self
            .dmabuf_crop
            .map(|(_, _, _, _, bw, bh)| {
                (
                    i32::try_from(bw).unwrap_or(1),
                    i32::try_from(bh).unwrap_or(1),
                )
            })
            .unwrap_or((
                i32::try_from(self.guest_w.max(1)).unwrap_or(1),
                i32::try_from(self.guest_h.max(1)).unwrap_or(1),
            ));
        // QEMU's `y0_top` follows `VIRTIO_GPU_RESOURCE_FLAG_Y_0_TOP` / OpenGL convention:
        // `false` = standard DRM/Wayland top-down memory layout (row 0 at top),
        // `true` = bottom-up memory layout requiring a vertical flip (`Flipped180`) on Wayland.
        let transform = if self.dmabuf_y0_top {
            wl_output::Transform::Flipped180
        } else {
            wl_output::Transform::Normal
        };
        let surf = self
            .video_surface
            .as_ref()
            .unwrap_or_else(|| self.window.wl_surface());
        surf.set_buffer_transform(transform);
        surf.attach(Some(buf), 0, 0);
        match damage {
            Some((x, y, w, h)) => {
                let (dx, dy, dw, dh) = dmabuf_damage_rect(x, y, w, h, bh, self.dmabuf_y0_top);
                surf.damage_buffer(dx, dy, dw, dh);
            }
            None => {
                surf.damage_buffer(0, 0, bw, bh);
            }
        }
        self.apply_video_viewport();
        surf.commit();
        if commit_parent && self.video_surface.is_some() {
            self.window.commit();
        }
        self.dmabuf_dirty = false;
    }

    fn apply_video_viewport(&self) {
        let (ox, oy, rw, rh) = self.content_rect();
        if let Some(sub) = &self.video_subsurface {
            sub.set_position(ox, oy);
            if let Some(vp) = &self.video_viewport {
                if let Some((cx, cy, cw, ch, bw, bh)) = self.dmabuf_crop
                    && (cx != 0 || cy != 0 || cw != bw || ch != bh)
                {
                    let src_y = dmabuf_viewport_source_y(cy, ch, bh, self.dmabuf_y0_top);
                    vp.set_source(
                        f64::from(cx),
                        f64::from(src_y),
                        f64::from(cw),
                        f64::from(ch),
                    );
                } else {
                    vp.set_source(-1.0, -1.0, -1.0, -1.0);
                }
                vp.set_destination(
                    i32::try_from(rw).unwrap_or(1),
                    i32::try_from(rh).unwrap_or(1),
                );
            }
        } else if let Some(vp) = &self.main_viewport {
            vp.set_destination(
                i32::try_from(self.win_w.max(1)).unwrap_or(1),
                i32::try_from(self.win_h.max(1)).unwrap_or(1),
            );
        }
    }

    fn present_backdrop(&mut self) {
        if self.video_surface.is_none() {
            self.backdrop_dirty = false;
            return;
        }
        let (buf_w, buf_h) = if self.main_viewport.is_some() {
            (1i32, 1i32)
        } else {
            (
                i32::try_from(self.win_w.max(1)).unwrap_or(1),
                i32::try_from(self.win_h.max(1)).unwrap_or(1),
            )
        };
        let stride = buf_w * 4;
        match self
            .backdrop_pool
            .create_buffer(buf_w, buf_h, stride, wl_shm::Format::Xrgb8888)
        {
            Ok((buffer, canvas)) => {
                let (pxs, _) = canvas.as_chunks_mut::<4>();
                for px in pxs {
                    // Matte dark slate backdrop for letterbox bars.
                    *px = [0x17, 0x10, 0x0c, 0xff];
                }
                let surf = self.window.wl_surface();
                if let Err(err) = buffer.attach_to(surf) {
                    warn!("attach backdrop buffer failed: {err}");
                    return;
                }
                if let Some(vp) = &self.main_viewport {
                    vp.set_destination(
                        i32::try_from(self.win_w.max(1)).unwrap_or(1),
                        i32::try_from(self.win_h.max(1)).unwrap_or(1),
                    );
                }
                self.apply_video_viewport();
                if let Some(hud_sub) = &self.hud_subsurface {
                    let (ox, oy, _, _) = self.content_rect();
                    hud_sub.set_position(ox, oy);
                }
                surf.damage_buffer(0, 0, buf_w, buf_h);
                surf.commit();
                self.active_backdrop_buf = Some(buffer);
                self.backdrop_dirty = false;
            }
            Err(err) => warn!("allocate backdrop SHM buffer failed: {err}"),
        }
    }

    fn present_shm_frame(&mut self, qh: &QueueHandle<Self>) {
        let w = self.shm_fb.width;
        let h = self.shm_fb.height;
        if w == 0 || h == 0 || self.shm_fb.argb.is_empty() {
            return;
        }
        let stride = i32::try_from(w * 4).unwrap_or(0);
        let iw = i32::try_from(w).unwrap_or(0);
        let ih = i32::try_from(h).unwrap_or(0);

        match self
            .main_pool
            .create_buffer(iw, ih, stride, wl_shm::Format::Xrgb8888)
        {
            Ok((buffer, canvas)) => {
                let copy_len = canvas.len().min(self.shm_fb.argb.len());
                canvas[..copy_len].copy_from_slice(&self.shm_fb.argb[..copy_len]);
                let surf = self
                    .video_surface
                    .as_ref()
                    .unwrap_or_else(|| self.window.wl_surface());
                surf.set_buffer_transform(wl_output::Transform::Normal);
                if let Err(err) = buffer.attach_to(surf) {
                    warn!("attach SHM buffer failed: {err}");
                    return;
                }
                surf.damage_buffer(0, 0, iw, ih);
                self.apply_video_viewport();
                surf.frame(qh, FrameCallbackData(surf.clone()));
                surf.commit();
                self.video_frame_pending = true;
                if self.video_surface.is_some() {
                    self.window.commit();
                }
                self.active_shm_buf = Some(buffer);
                self.shm_dirty = false;
            }
            Err(err) => warn!("allocate main SHM buffer ({w}x{h}) failed: {err}"),
        }
    }

    fn present_hud_overlay(&mut self, qh: &QueueHandle<Self>) {
        let Some(hud_surf) = self.hud_surface.clone() else {
            self.hud_dirty = false;
            return;
        };
        let (ox, oy, w, h) = self.content_rect();
        let hud_state = self.input.hud_state();
        let canvas = render_hud(w, h, &hud_state, self.profile.as_ref());
        let iw = i32::try_from(w).unwrap_or(1);
        let ih = i32::try_from(h).unwrap_or(1);
        let stride = i32::try_from(w * 4).unwrap_or(4);

        match self
            .hud_pool
            .create_buffer(iw, ih, stride, wl_shm::Format::Argb8888)
        {
            Ok((buffer, dst)) => {
                let src = canvas.as_argb_bytes();
                let copy_len = dst.len().min(src.len());
                dst[..copy_len].copy_from_slice(&src[..copy_len]);
                if let Some(sub) = &self.hud_subsurface {
                    sub.set_position(ox, oy);
                }
                if let Err(err) = buffer.attach_to(&hud_surf) {
                    warn!("attach HUD subsurface buffer failed: {err}");
                    return;
                }
                hud_surf.damage_buffer(0, 0, iw, ih);
                hud_surf.frame(qh, FrameCallbackData(hud_surf.clone()));
                hud_surf.commit();
                self.hud_frame_pending = true;
                self.window.commit();
                self.active_hud_buf = Some(buffer);
                self.hud_dirty = false;
            }
            Err(err) => warn!("allocate HUD SHM buffer ({w}x{h}) failed: {err}"),
        }
    }

    fn process_host_event(&mut self, event: HostEvent, qh: &QueueHandle<Self>) {
        let actions = self.input.handle_event(event);
        for action in actions {
            match action {
                GuestAction::Key { qnum, pressed } => {
                    if let Some(tx) = &self.dbus_cmd {
                        let _ = tx.send(DisplayCommand::Key { qnum, pressed });
                    }
                }
                GuestAction::MouseAbs { x, y } => {
                    if let Some(tx) = &self.dbus_cmd {
                        let _ = tx.send(DisplayCommand::MouseAbs { x, y });
                    }
                }
                GuestAction::MouseButton { button, pressed } => {
                    if let Some(tx) = &self.dbus_cmd {
                        let _ = tx.send(DisplayCommand::MouseButton { button, pressed });
                    }
                }
                GuestAction::Touch { kind, slot, x, y } => {
                    if let Some(tx) = &self.dbus_cmd {
                        let _ = tx.send(DisplayCommand::Touch { kind, slot, x, y });
                    }
                }
                GuestAction::RequestModeSwitch(mode) => {
                    info!("switching live display mode to {mode}");
                    if let Some(sock) = self.control_sock.clone() {
                        thread::spawn(move || {
                            if let Err(err) = send_request(
                                &sock,
                                &IpcRequest::Mode {
                                    set: Some(mode),
                                    toggle: false,
                                },
                            ) {
                                warn!("live mode switch IPC failed: {err:#}");
                            }
                        });
                    }
                }
                GuestAction::SetPointerLock(locked) => {
                    self.set_pointer_lock(locked, qh);
                }
                GuestAction::CopyClipboard(text) => {
                    info!("copied picked coordinates to clipboard: {text}");
                    self.set_host_clipboard(text, qh);
                }
                GuestAction::HudDirty => {
                    self.hud_dirty = true;
                }
            }
        }
    }

    fn set_pointer_lock(&mut self, lock: bool, qh: &QueueHandle<Self>) {
        if lock {
            if self.locked_pointer.is_some() {
                return;
            }
            if let Some(ptr) = &self.pointer {
                match self.pointer_constraints.lock_pointer(
                    self.window.wl_surface(),
                    ptr,
                    None,
                    zwp_pointer_constraints_v1::Lifetime::Persistent,
                    qh,
                ) {
                    Ok(locked) => self.locked_pointer = Some(locked),
                    Err(err) => warn!("pointer lock unavailable: {err}"),
                }
            }
        } else if let Some(locked) = self.locked_pointer.take() {
            locked.destroy();
        }
    }

    fn set_host_clipboard(&mut self, text: String, qh: &QueueHandle<Self>) {
        self.clipboard_text = text;
        if let (Some(mgr), Some(dev)) = (&self.data_device_manager, &self.data_device) {
            let source =
                mgr.create_copy_paste_source(qh, ["text/plain;charset=utf-8", "text/plain"]);
            source.set_selection(dev, self.last_input_serial);
            self.clipboard_source = Some(source);
        }
    }
}

impl CompositorHandler for ViewerApp {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        if self.hud_surface.as_ref() == Some(surface) {
            self.hud_frame_pending = false;
        } else {
            self.video_frame_pending = false;
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for ViewerApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

impl WindowHandler for ViewerApp {
    fn request_close(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _window: &Window) {
        self.closed = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        if let Some(w) = configure.new_size.0 {
            self.win_w = w.get();
        }
        if let Some(h) = configure.new_size.1 {
            self.win_h = h.get();
        }
        self.configured = true;
        self.backdrop_dirty = true;
        self.hud_dirty = true;
        if self.active_dmabuf_buf.is_none() {
            self.shm_dirty = true;
        } else {
            self.dmabuf_dirty = true;
        }
    }
}

impl ShmHandler for ViewerApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl DmabufHandler for ViewerApp {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_feedback(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _proxy: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        _feedback: DmabufFeedback,
    ) {
    }

    fn created(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        params: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        buffer: wl_buffer::WlBuffer,
    ) {
        let pending = self
            .pending_dmabufs
            .iter()
            .position(|p| p.params_id == params.id())
            .map(|idx| self.pending_dmabufs.remove(idx));
        params.destroy();

        let Some(pending) = pending else {
            buffer.destroy();
            return;
        };
        if pending.seq < self.dmabuf_seq {
            buffer.destroy();
            return;
        }

        let dims_changed = self.guest_w != pending.width || self.guest_h != pending.height;
        self.dmabuf_y0_top = pending.y0_top;
        self.dmabuf_crop = Some((
            pending.x,
            pending.y,
            pending.width,
            pending.height,
            pending.backing_width,
            pending.backing_height,
        ));
        self.guest_w = pending.width;
        self.guest_h = pending.height;
        self.input.set_dimensions(self.guest_w, self.guest_h);

        if dims_changed {
            self.backdrop_dirty = true;
            self.hud_dirty = true;
        }

        let first_dmabuf = self.active_dmabuf_buf.is_none();
        let old_buf = self.active_dmabuf_buf.replace(buffer);
        self.dmabuf_dirty = true;
        if self.configured {
            self.present_dmabuf_frame(None, first_dmabuf || dims_changed);
        }
        if let Some(old) = old_buf {
            old.destroy();
        }
    }

    fn failed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        params: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
    ) {
        let pending = self
            .pending_dmabufs
            .iter()
            .position(|p| p.params_id == params.id())
            .map(|idx| self.pending_dmabufs.remove(idx));
        params.destroy();

        if let Some(p) = pending {
            warn!(
                "compositor rejected DMA-BUF import ({}x{} backing={}x{} fourcc={} mod=0x{:016x} planes={} y0_top={})",
                p.width,
                p.height,
                p.backing_width,
                p.backing_height,
                format_fourcc(p.fourcc),
                p.modifier,
                p.num_planes,
                p.y0_top,
            );
        } else {
            warn!("compositor rejected DMA-BUF import");
        }
    }

    fn released(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _buffer: &wl_buffer::WlBuffer,
    ) {
    }
}

impl SeatHandler for ViewerApp {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.data_device.is_none()
            && let Some(mgr) = &self.data_device_manager
        {
            self.data_device = Some(mgr.get_data_device(qh, &seat));
        }
    }

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Keyboard if self.keyboard.is_none() => {
                self.keyboard = Some(seat.get_keyboard(qh, KbdDispatch));
            }
            Capability::Pointer if self.pointer.is_none() => {
                if let Ok(ptr) = self.seat_state.get_pointer(qh, &seat) {
                    if let Ok(rel) = self.relative_pointer_state.get_relative_pointer(&ptr, qh) {
                        self.relative_pointer = Some(rel);
                    }
                    self.pointer = Some(ptr);
                }
            }
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Keyboard => {
                if let Some(kbd) = self.keyboard.take() {
                    kbd.release();
                }
            }
            Capability::Pointer => {
                if let Some(lock) = self.locked_pointer.take() {
                    lock.destroy();
                }
                if let Some(rel) = self.relative_pointer.take() {
                    rel.destroy();
                }
                if let Some(ptr) = self.pointer.take() {
                    ptr.release();
                }
            }
            _ => {}
        }
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {
    }
}

impl PointerHandler for ViewerApp {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for ev in events {
            match ev.kind {
                PointerEventKind::Enter { serial } => {
                    self.last_input_serial = serial;
                    let (nx, ny) = window_to_guest_norm(
                        ev.position.0,
                        ev.position.1,
                        self.win_w,
                        self.win_h,
                        self.guest_w,
                        self.guest_h,
                    );
                    self.process_host_event(HostEvent::PointerAbs { x: nx, y: ny }, qh);
                }
                PointerEventKind::Motion { .. } => {
                    let (nx, ny) = window_to_guest_norm(
                        ev.position.0,
                        ev.position.1,
                        self.win_w,
                        self.win_h,
                        self.guest_w,
                        self.guest_h,
                    );
                    self.process_host_event(HostEvent::PointerAbs { x: nx, y: ny }, qh);
                }
                PointerEventKind::Press { button, serial, .. } => {
                    self.last_input_serial = serial;
                    if let Some(btn) = MouseButton::from_evdev(button) {
                        self.process_host_event(
                            HostEvent::PointerButton {
                                button: btn,
                                pressed: true,
                            },
                            qh,
                        );
                    }
                }
                PointerEventKind::Release { button, serial, .. } => {
                    self.last_input_serial = serial;
                    if let Some(btn) = MouseButton::from_evdev(button) {
                        self.process_host_event(
                            HostEvent::PointerButton {
                                button: btn,
                                pressed: false,
                            },
                            qh,
                        );
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let delta = if vertical.discrete != 0 {
                        -f64::from(vertical.discrete)
                    } else if vertical.absolute.abs() > f64::EPSILON {
                        -vertical.absolute
                    } else {
                        0.0
                    };
                    if delta != 0.0 {
                        self.process_host_event(HostEvent::PointerScroll { delta_y: delta }, qh);
                    }
                }
                PointerEventKind::Leave { .. } => {}
            }
        }
    }
}

impl PointerConstraintsHandler for ViewerApp {
    fn confined(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _confined_pointer: &zwp_confined_pointer_v1::ZwpConfinedPointerV1,
        _surface: &wl_surface::WlSurface,
        _pointer: &wl_pointer::WlPointer,
    ) {
    }

    fn unconfined(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _confined_pointer: &zwp_confined_pointer_v1::ZwpConfinedPointerV1,
        _surface: &wl_surface::WlSurface,
        _pointer: &wl_pointer::WlPointer,
    ) {
    }

    fn locked(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _locked_pointer: &zwp_locked_pointer_v1::ZwpLockedPointerV1,
        _surface: &wl_surface::WlSurface,
        _pointer: &wl_pointer::WlPointer,
    ) {
        debug!("Wayland pointer lock engaged");
    }

    fn unlocked(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _locked_pointer: &zwp_locked_pointer_v1::ZwpLockedPointerV1,
        _surface: &wl_surface::WlSurface,
        _pointer: &wl_pointer::WlPointer,
    ) {
        debug!("Wayland pointer lock released");
    }
}

impl RelativePointerHandler for ViewerApp {
    fn relative_pointer_motion(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _relative_pointer: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
        _pointer: &wl_pointer::WlPointer,
        event: RelativeMotionEvent,
    ) {
        self.process_host_event(
            HostEvent::PointerRel {
                dx: event.delta_unaccel.0,
                dy: event.delta_unaccel.1,
            },
            qh,
        );
    }
}

impl DataDeviceHandler for ViewerApp {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &wl_data_device::WlDataDevice,
        _x: f64,
        _y: f64,
        _wl_surface: &wl_surface::WlSurface,
    ) {
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &wl_data_device::WlDataDevice,
    ) {
    }

    fn motion(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &wl_data_device::WlDataDevice,
        _x: f64,
        _y: f64,
    ) {
    }

    fn selection(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &wl_data_device::WlDataDevice,
    ) {
        let Some(dev) = &self.data_device else {
            return;
        };
        let Some(offer) = dev.data().selection_offer() else {
            return;
        };
        let mime = if offer.with_mime_types(|m| m.iter().any(|t| t == "text/plain;charset=utf-8")) {
            "text/plain;charset=utf-8"
        } else if offer.with_mime_types(|m| m.iter().any(|t| t == "text/plain")) {
            "text/plain"
        } else {
            return;
        };
        if let Ok(mut pipe) = offer.receive(mime.to_string())
            && let Some(tx) = self.dbus_cmd.clone()
        {
            thread::spawn(move || {
                let mut buf = String::new();
                if pipe.read_to_string(&mut buf).is_ok() && !buf.is_empty() {
                    let _ = tx.send(DisplayCommand::SetClipboardText(buf));
                }
            });
        }
    }

    fn drop_performed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &wl_data_device::WlDataDevice,
    ) {
    }
}

impl DataOfferHandler for ViewerApp {
    fn source_actions(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _offer: &mut DragOffer,
        _actions: DndAction,
    ) {
    }

    fn selected_action(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _offer: &mut DragOffer,
        _actions: DndAction,
    ) {
    }
}

impl DataSourceHandler for ViewerApp {
    fn accept_mime(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &wl_data_source::WlDataSource,
        _mime: Option<String>,
    ) {
    }

    fn send_request(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &wl_data_source::WlDataSource,
        _mime: String,
        mut fd: WritePipe,
    ) {
        let _ = fd.write_all(self.clipboard_text.as_bytes());
    }

    fn cancelled(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &wl_data_source::WlDataSource,
    ) {
        self.clipboard_source = None;
    }

    fn dnd_dropped(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &wl_data_source::WlDataSource,
    ) {
    }

    fn dnd_finished(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &wl_data_source::WlDataSource,
    ) {
    }

    fn action(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &wl_data_source::WlDataSource,
        _action: DndAction,
    ) {
    }
}

struct KbdDispatch;
struct NoopDispatch;

impl Dispatch2<wl_keyboard::WlKeyboard, ViewerApp> for KbdDispatch {
    fn event(
        &self,
        state: &mut ViewerApp,
        _proxy: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _conn: &Connection,
        qh: &QueueHandle<ViewerApp>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if matches!(format, WEnum::Value(wl_keyboard::KeymapFormat::XkbV1)) {
                    let file = File::from(fd);
                    match read_xkb_keymap_bytes(&file, size) {
                        Ok(Some(bytes)) => {
                            let ctx = XkbContext::default();
                            match ctx.keymap_from_bytes(WriteToLog, None, &bytes) {
                                Ok(keymap) => {
                                    state.kbvm_table =
                                        Some(keymap.to_builder().build_lookup_table());
                                }
                                Err(err) => debug!("kbvm failed to parse compositor keymap: {err}"),
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            debug!("failed to read compositor XKB keymap ({size} bytes): {err}");
                        }
                    }
                }
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                state.kbvm_components.mods_pressed = kbvm::ModifierMask(mods_depressed);
                state.kbvm_components.mods_latched = kbvm::ModifierMask(mods_latched);
                state.kbvm_components.mods_locked = kbvm::ModifierMask(mods_locked);
                state.kbvm_components.group_locked = kbvm::GroupIndex(group);
                state.kbvm_components.update_effective();
            }
            wl_keyboard::Event::Key {
                serial,
                key,
                state: key_state,
                ..
            } => {
                state.last_input_serial = serial;
                let pressed = matches!(key_state, WEnum::Value(KeyState::Pressed));
                if let Some(table) = &state.kbvm_table {
                    let xkb_kc = Keycode::from_evdev(key);
                    let _lookup = table.lookup(
                        state.kbvm_components.group,
                        state.kbvm_components.mods,
                        xkb_kc,
                    );
                }
                state.process_host_event(
                    HostEvent::Key {
                        evdev: key,
                        pressed,
                    },
                    qh,
                );
            }
            wl_keyboard::Event::Leave { .. } => {
                state.process_host_event(HostEvent::FocusLost, qh);
            }
            _ => {}
        }
    }
}

impl Dispatch2<wl_region::WlRegion, ViewerApp> for NoopDispatch {
    fn event(
        &self,
        _state: &mut ViewerApp,
        _proxy: &wl_region::WlRegion,
        _event: wl_region::Event,
        _conn: &Connection,
        _qh: &QueueHandle<ViewerApp>,
    ) {
    }
}

impl Dispatch2<wp_viewporter::WpViewporter, ViewerApp> for NoopDispatch {
    fn event(
        &self,
        _state: &mut ViewerApp,
        _proxy: &wp_viewporter::WpViewporter,
        _event: wp_viewporter::Event,
        _conn: &Connection,
        _qh: &QueueHandle<ViewerApp>,
    ) {
    }
}

impl Dispatch2<wp_viewport::WpViewport, ViewerApp> for NoopDispatch {
    fn event(
        &self,
        _state: &mut ViewerApp,
        _proxy: &wp_viewport::WpViewport,
        _event: wp_viewport::Event,
        _conn: &Connection,
        _qh: &QueueHandle<ViewerApp>,
    ) {
    }
}

delegate_registry!(ViewerApp);

impl ProvidesRegistryState for ViewerApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState,];
}

delegate_dispatch2!(ViewerApp);

const MAX_KEYMAP_BYTES: usize = 16 * 1024 * 1024;

/// Read a Wayland `wl_keyboard::keymap` FD starting at offset 0 via `pread`, without advancing the
/// compositor's shared open-file-description offset.
fn read_xkb_keymap_bytes(file: &File, size: u32) -> std::io::Result<Option<Vec<u8>>> {
    let Ok(len) = usize::try_from(size) else {
        return Ok(None);
    };
    if len == 0 || len > MAX_KEYMAP_BYTES {
        return Ok(None);
    }
    let mut bytes = vec![0u8; len];
    file.read_exact_at(&mut bytes, 0)?;
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    if bytes.is_empty() {
        Ok(None)
    } else {
        Ok(Some(bytes))
    }
}

fn dmabuf_viewport_source_y(cy: u32, ch: u32, bh: u32, y0_top: bool) -> u32 {
    if y0_top {
        bh.saturating_sub(cy.saturating_add(ch))
    } else {
        cy
    }
}

fn dmabuf_damage_rect(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    bh: i32,
    y0_top: bool,
) -> (i32, i32, i32, i32) {
    let x = x.max(0);
    let y = y.max(0);
    let w = w.max(1);
    let h = h.max(1);
    if y0_top {
        let flipped_y = bh.saturating_sub(y.saturating_add(h)).max(0);
        let clamped_h = h.min(bh.saturating_sub(flipped_y)).max(1);
        (x, flipped_y, w, clamped_h)
    } else {
        (x, y, w, h)
    }
}

fn format_fourcc(fourcc: u32) -> String {
    let bytes = fourcc.to_le_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        format!(
            "{}{}{}{} (0x{fourcc:08x})",
            char::from(bytes[0]),
            char::from(bytes[1]),
            char::from(bytes[2]),
            char::from(bytes[3])
        )
    } else {
        format!("0x{fourcc:08x}")
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, SeekFrom, Write};

    use super::*;

    #[test]
    fn read_xkb_keymap_ignores_shared_eof_cursor() {
        let mut tmp = tempfile::tempfile().expect("create tempfile");
        let payload = b"xkb_keymap { xkb_keycodes \"test\" {}; };\0";
        tmp.write_all(payload).expect("write keymap");
        // Simulate a shared compositor memfd whose open-file-description offset is already at EOF.
        let end = tmp.seek(SeekFrom::End(0)).expect("seek end");
        assert_eq!(end, payload.len() as u64);

        let bytes = read_xkb_keymap_bytes(&tmp, u32::try_from(payload.len()).expect("len fits"))
            .expect("pread keymap")
            .expect("non-empty keymap");
        assert_eq!(bytes, &payload[..payload.len() - 1]);

        // Verify `pread` did not move the shared file offset.
        let pos = tmp.stream_position().expect("read pos");
        assert_eq!(pos, end);
    }

    #[test]
    fn read_xkb_keymap_skips_zero_and_nul_only() {
        let mut tmp = tempfile::tempfile().expect("create tempfile");
        tmp.write_all(&[0, 0, 0]).expect("write nuls");
        assert!(read_xkb_keymap_bytes(&tmp, 0).expect("zero size").is_none());
        assert!(
            read_xkb_keymap_bytes(&tmp, 3)
                .expect("nul-only keymap")
                .is_none()
        );
    }

    #[test]
    fn dmabuf_flipped_viewport_and_damage_math() {
        assert_eq!(dmabuf_viewport_source_y(100, 400, 1080, false), 100);
        assert_eq!(dmabuf_viewport_source_y(100, 400, 1080, true), 580);
        assert_eq!(
            dmabuf_damage_rect(10, 20, 300, 200, 1080, false),
            (10, 20, 300, 200)
        );
        assert_eq!(
            dmabuf_damage_rect(10, 20, 300, 200, 1080, true),
            (10, 860, 300, 200)
        );
        assert_eq!(format_fourcc(0x3432_5258), "XR24 (0x34325258)");
    }
}
