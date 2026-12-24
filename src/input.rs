//! Pure-Rust deterministic dual-mode input & touch-mapper state machine.
//!
//! Translates host keyboard/pointer events into guest QEMU keyboard, mouse, and 10-finger
//! multi-touch actions with zero VM dependency so every transition is unit-testable and replayable.

use std::collections::{HashMap, HashSet};

use crate::config::DisplayMode;
use crate::keymap::{MouseButton, TouchProfile, evdev_to_qnum, parse_key_name};

/// Maximum simultaneous multi-touch slots supported by QEMU `virtio-multitouch-pci`.
pub const MAX_TOUCH_SLOTS: usize = 10;

/// Multi-touch event kind matching QEMU `org.qemu.Display1.MultiTouch.SendEvent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchKind {
    /// Touch contact starts (`0`).
    Begin = 0,
    /// Active touch contact moves (`1`).
    Update = 1,
    /// Touch contact ends (`2`).
    End = 2,
    /// Touch contact cancelled (`3`).
    Cancel = 3,
}

impl TouchKind {
    /// Numeric value expected by QEMU `org.qemu.Display1.MultiTouch.SendEvent`.
    pub const fn as_u32(self) -> u32 {
        self as u32
    }
}

/// Host input events fed into [`InputEngine`].
#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    /// Keyboard press or release using Linux evdev keycode (`KEY_*`).
    Key {
        /// Linux evdev keycode.
        evdev: u32,
        /// `true` on press, `false` on release.
        pressed: bool,
    },
    /// Absolute pointer position inside the guest viewport, normalized to `[0.0, 1.0]`.
    PointerAbs {
        /// Normalized horizontal coordinate.
        x: f64,
        /// Normalized vertical coordinate.
        y: f64,
    },
    /// Relative pointer movement delta in pixels (from `zwp_relative_pointer_v1`).
    PointerRel {
        /// Horizontal pixel delta.
        dx: f64,
        /// Vertical pixel delta.
        dy: f64,
    },
    /// Mouse button press or release.
    PointerButton {
        /// Logical mouse button.
        button: MouseButton,
        /// `true` on press, `false` on release.
        pressed: bool,
    },
    /// Vertical scroll wheel delta (positive = scroll up / zoom in, negative = scroll down / zoom out).
    PointerScroll {
        /// Scroll delta.
        delta_y: f64,
    },
    /// Advance time-based gestures (`swipe`, `tap` release, `pinch_zoom`) by `dt_ms` milliseconds.
    Tick {
        /// Elapsed milliseconds.
        dt_ms: u32,
    },
    /// Window lost keyboard/pointer focus — releases all active touches and unlocks pointer.
    FocusLost,
    /// Explicitly switch display mode (`Normal` <-> `Desktop`).
    SetDisplayMode(DisplayMode),
}

/// Output commands emitted by [`InputEngine`] to the guest and Wayland viewer.
#[derive(Debug, Clone, PartialEq)]
pub enum GuestAction {
    /// Passthrough keyboard press/release using QEMU xtkbd key number.
    Key {
        /// QEMU key number.
        qnum: u32,
        /// `true` on press, `false` on release.
        pressed: bool,
    },
    /// Passthrough absolute pointer move in guest display pixels.
    MouseAbs {
        /// Pixel X clamped to `0..width`.
        x: u32,
        /// Pixel Y clamped to `0..height`.
        y: u32,
    },
    /// Passthrough mouse button press/release (QEMU button ID).
    MouseButton {
        /// QEMU button ID (`0..=6`).
        button: u32,
        /// `true` on press, `false` on release.
        pressed: bool,
    },
    /// Multi-touch event in guest pixel coordinates.
    Touch {
        /// Event kind (`Begin`, `Update`, `End`, `Cancel`).
        kind: TouchKind,
        /// Slot index in `0..10`.
        slot: u64,
        /// Pixel X coordinate.
        x: f64,
        /// Pixel Y coordinate.
        y: f64,
    },
    /// Request the supervisor/guest to switch live Normal <-> Desktop mode.
    RequestModeSwitch(DisplayMode),
    /// Request the Wayland viewer to acquire or release pointer lock (`zwp_pointer_constraints_v1`).
    SetPointerLock(bool),
    /// Request the Wayland viewer to copy text (e.g. picked coordinates) to the host clipboard.
    CopyClipboard(String),
    /// Notify the viewer that HUD overlay contents changed and need redrawing.
    HudDirty,
}

/// Snapshot of viewer/HUD state read by [`crate::hud`].
#[derive(Debug, Clone, PartialEq)]
pub struct HudState {
    /// Current Android display mode.
    pub display_mode: DisplayMode,
    /// Whether touch-mapper is currently active (only takes effect in Normal mode).
    pub keymap_enabled: bool,
    /// Whether HUD hint badges are visible.
    pub hud_visible: bool,
    /// Whether pointer-lock mouse-look is currently engaged.
    pub mouse_look_locked: bool,
    /// Whether click-to-copy normalized coordinate picker is active.
    pub picker_active: bool,
    /// Current pointer position in normalized `[0.0, 1.0]` coordinates.
    pub cursor_norm: (f64, f64),
    /// Last picked coordinate formatted for display, if any.
    pub last_picked: Option<(f64, f64)>,
    /// Active profile name, if loaded.
    pub profile_name: Option<String>,
}

/// Deterministic 10-slot touch allocator (`0..MAX_TOUCH_SLOTS`).
#[derive(Debug, Default)]
struct SlotAllocator {
    in_use: [bool; MAX_TOUCH_SLOTS],
}

impl SlotAllocator {
    fn alloc(&mut self) -> Option<u64> {
        for (idx, used) in self.in_use.iter_mut().enumerate() {
            if !*used {
                *used = true;
                return Some(idx as u64);
            }
        }
        None
    }

    fn free(&mut self, slot: u64) {
        if let Ok(idx) = usize::try_from(slot)
            && idx < MAX_TOUCH_SLOTS
        {
            self.in_use[idx] = false;
        }
    }

    fn reset(&mut self) {
        self.in_use = [false; MAX_TOUCH_SLOTS];
    }
}

#[derive(Debug, Clone)]
struct CompiledTap {
    evdev: u32,
    x: f64,
    y: f64,
}

#[derive(Debug, Clone)]
struct CompiledHold {
    evdev: u32,
    x: f64,
    y: f64,
}

#[derive(Debug, Clone)]
struct CompiledSwipe {
    evdev: u32,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    duration_ms: u32,
}

#[derive(Debug, Clone)]
struct CompiledStick {
    up: u32,
    down: u32,
    left: u32,
    right: u32,
    cx: f64,
    cy: f64,
    radius: f64,
    held: [bool; 4], // up, down, left, right
    slot: Option<u64>,
    last_pos: (f64, f64),
}

#[derive(Debug, Clone)]
struct CompiledPinch {
    zoom_in: Option<u32>,
    zoom_out: Option<u32>,
    scroll: bool,
    cx: f64,
    cy: f64,
    min_radius: f64,
    max_radius: f64,
    duration_ms: u32,
}

#[derive(Debug, Clone)]
struct CompiledMouseLook {
    toggle_evdev: u32,
    anchor_x: f64,
    anchor_y: f64,
    recenter_radius: f64,
    sensitivity_x: f64,
    sensitivity_y: f64,
    invert_y: bool,
    fire_pos: Option<(f64, f64)>,
    aim_pos: Option<(f64, f64)>,
}

#[derive(Debug, Clone)]
struct ActiveTap {
    slot: u64,
    x: f64,
    y: f64,
    remaining_ms: u32,
}

#[derive(Debug, Clone)]
struct ActiveSwipe {
    slot: u64,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    elapsed_ms: u32,
    duration_ms: u32,
}

#[derive(Debug, Clone)]
struct ActivePinch {
    slot_a: u64,
    slot_b: u64,
    cx: f64,
    cy: f64,
    start_r: f64,
    end_r: f64,
    elapsed_ms: u32,
    duration_ms: u32,
}

#[derive(Debug, Clone)]
struct ActiveMouseLook {
    slot: Option<u64>,
    cur_x: f64,
    cur_y: f64,
    fire_slot: Option<u64>,
    aim_slot: Option<u64>,
}

/// Pure-Rust deterministic dual-mode input & touch-mapper engine.
#[derive(Debug)]
pub struct InputEngine {
    width: u32,
    height: u32,
    display_mode: DisplayMode,
    keymap_enabled: bool,
    hud_visible: bool,
    picker_active: bool,
    mouse_look_locked: bool,
    cursor_norm: (f64, f64),
    last_picked: Option<(f64, f64)>,

    pressed_keys: HashSet<u32>,
    slots: SlotAllocator,

    profile_name: Option<String>,
    taps: Vec<CompiledTap>,
    holds: Vec<CompiledHold>,
    swipes: Vec<CompiledSwipe>,
    sticks: Vec<CompiledStick>,
    pinches: Vec<CompiledPinch>,
    mouse_look: Option<CompiledMouseLook>,

    active_taps: Vec<ActiveTap>,
    active_holds: HashMap<u32, (u64, f64, f64)>,
    active_swipes: Vec<ActiveSwipe>,
    active_pinches: Vec<ActivePinch>,
    active_mouse_look: ActiveMouseLook,
}

impl InputEngine {
    /// Create a new input engine for a guest framebuffer of size `width x height`.
    pub fn new(width: u32, height: u32, display_mode: DisplayMode) -> Self {
        Self {
            width: width.max(1),
            height: height.max(1),
            display_mode,
            keymap_enabled: false,
            hud_visible: true,
            picker_active: false,
            mouse_look_locked: false,
            cursor_norm: (0.5, 0.5),
            last_picked: None,
            pressed_keys: HashSet::new(),
            slots: SlotAllocator::default(),
            profile_name: None,
            taps: Vec::new(),
            holds: Vec::new(),
            swipes: Vec::new(),
            sticks: Vec::new(),
            pinches: Vec::new(),
            mouse_look: None,
            active_taps: Vec::new(),
            active_holds: HashMap::new(),
            active_swipes: Vec::new(),
            active_pinches: Vec::new(),
            active_mouse_look: ActiveMouseLook {
                slot: None,
                cur_x: 0.5,
                cur_y: 0.5,
                fire_slot: None,
                aim_slot: None,
            },
        }
    }

    /// Update the guest display dimensions (for pixel coordinate conversion).
    pub fn set_dimensions(&mut self, width: u32, height: u32) {
        self.width = width.max(1);
        self.height = height.max(1);
    }

    /// Load a validated [`TouchProfile`] into the engine, releasing any active synthetic touches.
    pub fn load_profile(&mut self, profile: &TouchProfile) -> Vec<GuestAction> {
        let mut out = Vec::new();
        self.release_all_touches(&mut out);

        self.profile_name = Some(profile.name.clone());
        self.taps = profile
            .tap
            .iter()
            .filter_map(|b| {
                Some(CompiledTap {
                    evdev: parse_key_name(&b.key)?,
                    x: b.x,
                    y: b.y,
                })
            })
            .collect();
        self.holds = profile
            .hold
            .iter()
            .filter_map(|b| {
                Some(CompiledHold {
                    evdev: parse_key_name(&b.key)?,
                    x: b.x,
                    y: b.y,
                })
            })
            .collect();
        self.swipes = profile
            .swipe
            .iter()
            .filter_map(|b| {
                Some(CompiledSwipe {
                    evdev: parse_key_name(&b.key)?,
                    x1: b.x1,
                    y1: b.y1,
                    x2: b.x2,
                    y2: b.y2,
                    duration_ms: b.duration_ms.max(1),
                })
            })
            .collect();
        self.sticks = profile
            .wasd_stick
            .iter()
            .filter_map(|b| {
                Some(CompiledStick {
                    up: parse_key_name(&b.up)?,
                    down: parse_key_name(&b.down)?,
                    left: parse_key_name(&b.left)?,
                    right: parse_key_name(&b.right)?,
                    cx: b.cx,
                    cy: b.cy,
                    radius: b.radius,
                    held: [false; 4],
                    slot: None,
                    last_pos: (b.cx, b.cy),
                })
            })
            .collect();
        self.pinches = profile
            .pinch_zoom
            .iter()
            .map(|b| CompiledPinch {
                zoom_in: b.zoom_in_key.as_deref().and_then(parse_key_name),
                zoom_out: b.zoom_out_key.as_deref().and_then(parse_key_name),
                scroll: b.scroll,
                cx: b.cx,
                cy: b.cy,
                min_radius: b.min_radius,
                max_radius: b.max_radius,
                duration_ms: b.duration_ms.max(1),
            })
            .collect();
        self.mouse_look = profile.mouse_look.as_ref().and_then(|ml| {
            Some(CompiledMouseLook {
                toggle_evdev: parse_key_name(&ml.toggle_key)?,
                anchor_x: ml.anchor_x,
                anchor_y: ml.anchor_y,
                recenter_radius: ml.recenter_radius,
                sensitivity_x: ml.sensitivity_x,
                sensitivity_y: ml.sensitivity_y,
                invert_y: ml.invert_y,
                fire_pos: ml.fire_pos.map(|[x, y]| (x, y)),
                aim_pos: ml.aim_pos.map(|[x, y]| (x, y)),
            })
        });

        out.push(GuestAction::HudDirty);
        out
    }

    /// Enable or disable the touch-mapper overlay in Normal mode.
    pub fn set_keymap_enabled(&mut self, enabled: bool) -> Vec<GuestAction> {
        let mut out = Vec::new();
        if self.keymap_enabled != enabled {
            self.keymap_enabled = enabled;
            if !enabled {
                self.release_all_touches(&mut out);
                if self.mouse_look_locked {
                    self.mouse_look_locked = false;
                    out.push(GuestAction::SetPointerLock(false));
                }
            }
            out.push(GuestAction::HudDirty);
        }
        out
    }

    /// Return current HUD state for rendering.
    pub fn hud_state(&self) -> HudState {
        HudState {
            display_mode: self.display_mode,
            keymap_enabled: self.keymap_enabled,
            hud_visible: self.hud_visible,
            mouse_look_locked: self.mouse_look_locked,
            picker_active: self.picker_active,
            cursor_norm: self.cursor_norm,
            last_picked: self.last_picked,
            profile_name: self.profile_name.clone(),
        }
    }

    /// Return whether the touch-mapper is currently intercepting input.
    pub const fn touch_mapper_active(&self) -> bool {
        matches!(self.display_mode, DisplayMode::Normal)
            && self.keymap_enabled
            && !self.picker_active
    }

    /// Return whether a tap, swipe, or pinch is in flight and needs [`HostEvent::Tick`]s to finish.
    pub const fn has_timed_gesture(&self) -> bool {
        !(self.active_taps.is_empty()
            && self.active_swipes.is_empty()
            && self.active_pinches.is_empty())
    }

    /// Process a single [`HostEvent`] and return the deterministic sequence of [`GuestAction`]s.
    pub fn handle_event(&mut self, event: HostEvent) -> Vec<GuestAction> {
        let mut out = Vec::new();
        match event {
            HostEvent::Key { evdev, pressed } => self.handle_key(evdev, pressed, &mut out),
            HostEvent::PointerAbs { x, y } => self.handle_pointer_abs(x, y, &mut out),
            HostEvent::PointerRel { dx, dy } => self.handle_pointer_rel(dx, dy, &mut out),
            HostEvent::PointerButton { button, pressed } => {
                self.handle_pointer_button(button, pressed, &mut out);
            }
            HostEvent::PointerScroll { delta_y } => self.handle_scroll(delta_y, &mut out),
            HostEvent::Tick { dt_ms } => self.handle_tick(dt_ms, &mut out),
            HostEvent::FocusLost => {
                self.pressed_keys.clear();
                self.release_all_touches(&mut out);
                if self.mouse_look_locked {
                    self.mouse_look_locked = false;
                    out.push(GuestAction::SetPointerLock(false));
                    out.push(GuestAction::HudDirty);
                }
            }
            HostEvent::SetDisplayMode(mode) => {
                self.apply_mode(mode, false, &mut out);
            }
        }
        out
    }

    fn ctrl_shift_held(&self) -> bool {
        let ctrl = self.pressed_keys.contains(&29) || self.pressed_keys.contains(&97);
        let shift = self.pressed_keys.contains(&42) || self.pressed_keys.contains(&54);
        ctrl && shift
    }

    fn apply_mode(&mut self, mode: DisplayMode, emit_request: bool, out: &mut Vec<GuestAction>) {
        if self.display_mode == mode {
            return;
        }
        self.display_mode = mode;
        if mode == DisplayMode::Desktop {
            self.release_all_touches(out);
            if self.mouse_look_locked {
                self.mouse_look_locked = false;
                out.push(GuestAction::SetPointerLock(false));
            }
        }
        if emit_request {
            out.push(GuestAction::RequestModeSwitch(mode));
        }
        out.push(GuestAction::HudDirty);
    }

    fn handle_key(&mut self, evdev: u32, pressed: bool, out: &mut Vec<GuestAction>) {
        if pressed {
            let was_down = !self.pressed_keys.insert(evdev);

            // Global viewer hotkeys (strictly avoiding Alt, which `stream` reserves):
            // Ctrl+Shift+M -> live Normal <-> Desktop toggle
            // Ctrl+Shift+K -> toggle Touch-Mapper
            // Ctrl+Shift+H -> toggle HUD overlay
            // Ctrl+Shift+P -> toggle Coordinate Picker
            if !was_down && self.ctrl_shift_held() {
                match evdev {
                    50 => {
                        // M
                        let next = self.display_mode.toggled();
                        self.apply_mode(next, true, out);
                        return;
                    }
                    37 => {
                        // K
                        self.keymap_enabled = !self.keymap_enabled;
                        if !self.keymap_enabled {
                            self.release_all_touches(out);
                            if self.mouse_look_locked {
                                self.mouse_look_locked = false;
                                out.push(GuestAction::SetPointerLock(false));
                            }
                        }
                        out.push(GuestAction::HudDirty);
                        return;
                    }
                    35 => {
                        // H
                        self.hud_visible = !self.hud_visible;
                        out.push(GuestAction::HudDirty);
                        return;
                    }
                    25 => {
                        // P
                        self.picker_active = !self.picker_active;
                        if self.picker_active {
                            self.release_all_touches(out);
                            if self.mouse_look_locked {
                                self.mouse_look_locked = false;
                                out.push(GuestAction::SetPointerLock(false));
                            }
                        }
                        out.push(GuestAction::HudDirty);
                        return;
                    }
                    _ => {}
                }
            }

            // Mouse-look toggle key (profile's toggle_key, default F8) when touch-mapper is active.
            if !was_down
                && self.touch_mapper_active()
                && let Some(ml) = &self.mouse_look
                && evdev == ml.toggle_evdev
            {
                self.toggle_mouse_look(out);
                return;
            }

            // Escape cancels picker or unlocks mouse-look before passing through.
            if !was_down && evdev == 1 {
                if self.picker_active {
                    self.picker_active = false;
                    out.push(GuestAction::HudDirty);
                    return;
                }
                if self.mouse_look_locked {
                    self.toggle_mouse_look(out);
                    return;
                }
            }

            if self.touch_mapper_active() && self.handle_touch_key(evdev, true, was_down, out) {
                return;
            }
        } else {
            self.pressed_keys.remove(&evdev);
            if self.touch_mapper_active() && self.handle_touch_key(evdev, false, false, out) {
                return;
            }
        }

        // Passthrough keyboard event to guest.
        if let Some(qnum) = evdev_to_qnum(evdev) {
            out.push(GuestAction::Key { qnum, pressed });
        }
    }

    fn toggle_mouse_look(&mut self, out: &mut Vec<GuestAction>) {
        self.mouse_look_locked = !self.mouse_look_locked;
        if !self.mouse_look_locked {
            self.release_mouse_look_touches(out);
        }
        out.push(GuestAction::SetPointerLock(self.mouse_look_locked));
        out.push(GuestAction::HudDirty);
    }

    fn handle_touch_key(
        &mut self,
        evdev: u32,
        pressed: bool,
        is_repeat: bool,
        out: &mut Vec<GuestAction>,
    ) -> bool {
        // 1. WASD virtual joystick(s).
        for idx in 0..self.sticks.len() {
            let dir_idx = if evdev == self.sticks[idx].up {
                Some(0)
            } else if evdev == self.sticks[idx].down {
                Some(1)
            } else if evdev == self.sticks[idx].left {
                Some(2)
            } else if evdev == self.sticks[idx].right {
                Some(3)
            } else {
                None
            };
            if let Some(d) = dir_idx {
                if self.sticks[idx].held[d] != pressed {
                    self.sticks[idx].held[d] = pressed;
                    self.update_stick(idx, out);
                }
                return true;
            }
        }

        // 2. Hold bindings.
        if let Some(hold) = self.holds.iter().find(|h| h.evdev == evdev).cloned() {
            if pressed {
                if !is_repeat
                    && !self.active_holds.contains_key(&evdev)
                    && let Some(slot) = self.slots.alloc()
                {
                    let (px, py) = self.norm_to_px(hold.x, hold.y);
                    self.active_holds.insert(evdev, (slot, hold.x, hold.y));
                    out.push(GuestAction::Touch {
                        kind: TouchKind::Begin,
                        slot,
                        x: px,
                        y: py,
                    });
                }
            } else if let Some((slot, x, y)) = self.active_holds.remove(&evdev) {
                let (px, py) = self.norm_to_px(x, y);
                out.push(GuestAction::Touch {
                    kind: TouchKind::End,
                    slot,
                    x: px,
                    y: py,
                });
                self.slots.free(slot);
            }
            return true;
        }

        // 3. Tap bindings.
        if let Some(tap) = self.taps.iter().find(|t| t.evdev == evdev).cloned() {
            if pressed
                && !is_repeat
                && let Some(slot) = self.slots.alloc()
            {
                let (px, py) = self.norm_to_px(tap.x, tap.y);
                out.push(GuestAction::Touch {
                    kind: TouchKind::Begin,
                    slot,
                    x: px,
                    y: py,
                });
                self.active_taps.push(ActiveTap {
                    slot,
                    x: tap.x,
                    y: tap.y,
                    remaining_ms: 40,
                });
            }
            return true;
        }

        // 4. Swipe bindings.
        if let Some(swipe) = self.swipes.iter().find(|s| s.evdev == evdev).cloned() {
            if pressed
                && !is_repeat
                && let Some(slot) = self.slots.alloc()
            {
                let (px, py) = self.norm_to_px(swipe.x1, swipe.y1);
                out.push(GuestAction::Touch {
                    kind: TouchKind::Begin,
                    slot,
                    x: px,
                    y: py,
                });
                self.active_swipes.push(ActiveSwipe {
                    slot,
                    x1: swipe.x1,
                    y1: swipe.y1,
                    x2: swipe.x2,
                    y2: swipe.y2,
                    elapsed_ms: 0,
                    duration_ms: swipe.duration_ms,
                });
            }
            return true;
        }

        // 5. Pinch-zoom keys.
        for pinch in self.pinches.clone() {
            if pinch.zoom_in == Some(evdev) {
                if pressed && !is_repeat {
                    self.start_pinch(&pinch, true, out);
                }
                return true;
            }
            if pinch.zoom_out == Some(evdev) {
                if pressed && !is_repeat {
                    self.start_pinch(&pinch, false, out);
                }
                return true;
            }
        }

        false
    }

    fn update_stick(&mut self, idx: usize, out: &mut Vec<GuestAction>) {
        let [up, down, left, right] = self.sticks[idx].held;
        let dx = f64::from(i8::from(right) - i8::from(left));
        let dy = f64::from(i8::from(down) - i8::from(up));
        let cx = self.sticks[idx].cx;
        let cy = self.sticks[idx].cy;
        let radius = self.sticks[idx].radius;

        if dx == 0.0 && dy == 0.0 {
            if let Some(slot) = self.sticks[idx].slot.take() {
                let (lx, ly) = self.sticks[idx].last_pos;
                let (px, py) = self.norm_to_px(lx, ly);
                out.push(GuestAction::Touch {
                    kind: TouchKind::End,
                    slot,
                    x: px,
                    y: py,
                });
                self.slots.free(slot);
            }
            return;
        }

        let len = (dx * dx + dy * dy).sqrt();
        let target_x = (cx + (dx / len) * radius).clamp(0.0, 1.0);
        let target_y = (cy + (dy / len) * radius).clamp(0.0, 1.0);
        self.sticks[idx].last_pos = (target_x, target_y);
        let (tx, ty) = self.norm_to_px(target_x, target_y);

        if let Some(slot) = self.sticks[idx].slot {
            out.push(GuestAction::Touch {
                kind: TouchKind::Update,
                slot,
                x: tx,
                y: ty,
            });
        } else if let Some(slot) = self.slots.alloc() {
            self.sticks[idx].slot = Some(slot);
            let (cx_px, cy_px) = self.norm_to_px(cx, cy);
            // Begin at stick center, then immediately deflect so Android registers directional drag.
            out.push(GuestAction::Touch {
                kind: TouchKind::Begin,
                slot,
                x: cx_px,
                y: cy_px,
            });
            out.push(GuestAction::Touch {
                kind: TouchKind::Update,
                slot,
                x: tx,
                y: ty,
            });
        }
    }

    fn start_pinch(&mut self, pinch: &CompiledPinch, zoom_in: bool, out: &mut Vec<GuestAction>) {
        let Some(slot_a) = self.slots.alloc() else {
            return;
        };
        let Some(slot_b) = self.slots.alloc() else {
            self.slots.free(slot_a);
            return;
        };
        let (start_r, end_r) = if zoom_in {
            (pinch.min_radius, pinch.max_radius)
        } else {
            (pinch.max_radius, pinch.min_radius)
        };
        let (ax, ay) = self.norm_to_px((pinch.cx - start_r).clamp(0.0, 1.0), pinch.cy);
        let (bx, by) = self.norm_to_px((pinch.cx + start_r).clamp(0.0, 1.0), pinch.cy);

        out.push(GuestAction::Touch {
            kind: TouchKind::Begin,
            slot: slot_a,
            x: ax,
            y: ay,
        });
        out.push(GuestAction::Touch {
            kind: TouchKind::Begin,
            slot: slot_b,
            x: bx,
            y: by,
        });
        self.active_pinches.push(ActivePinch {
            slot_a,
            slot_b,
            cx: pinch.cx,
            cy: pinch.cy,
            start_r,
            end_r,
            elapsed_ms: 0,
            duration_ms: pinch.duration_ms,
        });
    }

    fn handle_pointer_abs(&mut self, x: f64, y: f64, out: &mut Vec<GuestAction>) {
        let nx = x.clamp(0.0, 1.0);
        let ny = y.clamp(0.0, 1.0);
        self.cursor_norm = (nx, ny);

        if self.picker_active {
            out.push(GuestAction::HudDirty);
            return;
        }
        if self.mouse_look_locked && self.touch_mapper_active() {
            return;
        }

        let (px, py) = self.norm_to_mouse_px(nx, ny);
        out.push(GuestAction::MouseAbs { x: px, y: py });
    }

    fn handle_pointer_rel(&mut self, dx: f64, dy: f64, out: &mut Vec<GuestAction>) {
        if !(self.mouse_look_locked && self.touch_mapper_active()) {
            return;
        }
        let Some(ml) = self.mouse_look.clone() else {
            return;
        };
        if dx == 0.0 && dy == 0.0 {
            return;
        }

        let step_x = dx * ml.sensitivity_x;
        let step_y = if ml.invert_y {
            -dy * ml.sensitivity_y
        } else {
            dy * ml.sensitivity_y
        };

        // Start touch at anchor if not yet down.
        let slot = if let Some(slot) = self.active_mouse_look.slot {
            slot
        } else {
            let Some(slot) = self.slots.alloc() else {
                return;
            };
            self.active_mouse_look.slot = Some(slot);
            self.active_mouse_look.cur_x = ml.anchor_x;
            self.active_mouse_look.cur_y = ml.anchor_y;
            let (ax, ay) = self.norm_to_px(ml.anchor_x, ml.anchor_y);
            out.push(GuestAction::Touch {
                kind: TouchKind::Begin,
                slot,
                x: ax,
                y: ay,
            });
            slot
        };

        let next_x = (self.active_mouse_look.cur_x + step_x).clamp(0.01, 0.99);
        let next_y = (self.active_mouse_look.cur_y + step_y).clamp(0.01, 0.99);
        let dist = ((next_x - ml.anchor_x).powi(2) + (next_y - ml.anchor_y).powi(2)).sqrt();

        if dist > ml.recenter_radius {
            // Automatic touch-anchor recentering: lift finger, re-anchor at (anchor_x, anchor_y),
            // then apply the current delta from center so camera panning never stalls at an edge.
            let (old_px, old_py) =
                self.norm_to_px(self.active_mouse_look.cur_x, self.active_mouse_look.cur_y);
            out.push(GuestAction::Touch {
                kind: TouchKind::End,
                slot,
                x: old_px,
                y: old_py,
            });

            let (ax, ay) = self.norm_to_px(ml.anchor_x, ml.anchor_y);
            out.push(GuestAction::Touch {
                kind: TouchKind::Begin,
                slot,
                x: ax,
                y: ay,
            });

            let rec_x = (ml.anchor_x + step_x.clamp(-ml.recenter_radius, ml.recenter_radius))
                .clamp(0.01, 0.99);
            let rec_y = (ml.anchor_y + step_y.clamp(-ml.recenter_radius, ml.recenter_radius))
                .clamp(0.01, 0.99);
            self.active_mouse_look.cur_x = rec_x;
            self.active_mouse_look.cur_y = rec_y;
            let (rx, ry) = self.norm_to_px(rec_x, rec_y);
            out.push(GuestAction::Touch {
                kind: TouchKind::Update,
                slot,
                x: rx,
                y: ry,
            });
        } else {
            self.active_mouse_look.cur_x = next_x;
            self.active_mouse_look.cur_y = next_y;
            let (nx_px, ny_px) = self.norm_to_px(next_x, next_y);
            out.push(GuestAction::Touch {
                kind: TouchKind::Update,
                slot,
                x: nx_px,
                y: ny_px,
            });
        }
    }

    fn handle_pointer_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        out: &mut Vec<GuestAction>,
    ) {
        if self.picker_active {
            if pressed && button == MouseButton::Left {
                let (x, y) = self.cursor_norm;
                self.last_picked = Some((x, y));
                out.push(GuestAction::CopyClipboard(format!(
                    "x = {x:.4}, y = {y:.4}"
                )));
                out.push(GuestAction::HudDirty);
            }
            return;
        }

        // While FPS mouse-look is locked, route Left/Right buttons to fire_pos / aim_pos touches.
        if self.mouse_look_locked
            && self.touch_mapper_active()
            && let Some(ml) = self.mouse_look.clone()
        {
            if button == MouseButton::Left
                && let Some((fx, fy)) = ml.fire_pos
            {
                let (px, py) = self.norm_to_px(fx, fy);
                if pressed {
                    if self.active_mouse_look.fire_slot.is_none()
                        && let Some(slot) = self.slots.alloc()
                    {
                        self.active_mouse_look.fire_slot = Some(slot);
                        out.push(GuestAction::Touch {
                            kind: TouchKind::Begin,
                            slot,
                            x: px,
                            y: py,
                        });
                    }
                } else if let Some(slot) = self.active_mouse_look.fire_slot.take() {
                    out.push(GuestAction::Touch {
                        kind: TouchKind::End,
                        slot,
                        x: px,
                        y: py,
                    });
                    self.slots.free(slot);
                }
                return;
            }
            if button == MouseButton::Right
                && let Some((ax, ay)) = ml.aim_pos
            {
                let (px, py) = self.norm_to_px(ax, ay);
                if pressed {
                    if self.active_mouse_look.aim_slot.is_none()
                        && let Some(slot) = self.slots.alloc()
                    {
                        self.active_mouse_look.aim_slot = Some(slot);
                        out.push(GuestAction::Touch {
                            kind: TouchKind::Begin,
                            slot,
                            x: px,
                            y: py,
                        });
                    }
                } else if let Some(slot) = self.active_mouse_look.aim_slot.take() {
                    out.push(GuestAction::Touch {
                        kind: TouchKind::End,
                        slot,
                        x: px,
                        y: py,
                    });
                    self.slots.free(slot);
                }
                return;
            }
        }

        out.push(GuestAction::MouseButton {
            button: button.to_qemu_button(),
            pressed,
        });
    }

    fn handle_scroll(&mut self, delta_y: f64, out: &mut Vec<GuestAction>) {
        if delta_y == 0.0 || self.picker_active {
            return;
        }
        if self.touch_mapper_active()
            && let Some(pinch) = self.pinches.iter().find(|p| p.scroll).cloned()
        {
            self.start_pinch(&pinch, delta_y > 0.0, out);
            return;
        }
        let btn = if delta_y > 0.0 {
            MouseButton::WheelUp
        } else {
            MouseButton::WheelDown
        };
        out.push(GuestAction::MouseButton {
            button: btn.to_qemu_button(),
            pressed: true,
        });
        out.push(GuestAction::MouseButton {
            button: btn.to_qemu_button(),
            pressed: false,
        });
    }

    fn handle_tick(&mut self, dt_ms: u32, out: &mut Vec<GuestAction>) {
        if dt_ms == 0 {
            return;
        }

        // Advance active taps.
        let mut remaining_taps = Vec::with_capacity(self.active_taps.len());
        for mut tap in std::mem::take(&mut self.active_taps) {
            tap.remaining_ms = tap.remaining_ms.saturating_sub(dt_ms);
            if tap.remaining_ms == 0 {
                let (px, py) = self.norm_to_px(tap.x, tap.y);
                out.push(GuestAction::Touch {
                    kind: TouchKind::End,
                    slot: tap.slot,
                    x: px,
                    y: py,
                });
                self.slots.free(tap.slot);
            } else {
                remaining_taps.push(tap);
            }
        }
        self.active_taps = remaining_taps;

        // Advance active swipes.
        let mut remaining_swipes = Vec::with_capacity(self.active_swipes.len());
        for mut swipe in std::mem::take(&mut self.active_swipes) {
            swipe.elapsed_ms = swipe.elapsed_ms.saturating_add(dt_ms);
            let t = (f64::from(swipe.elapsed_ms) / f64::from(swipe.duration_ms)).min(1.0);
            let x = swipe.x1 + (swipe.x2 - swipe.x1) * t;
            let y = swipe.y1 + (swipe.y2 - swipe.y1) * t;
            let (px, py) = self.norm_to_px(x, y);
            if swipe.elapsed_ms >= swipe.duration_ms {
                out.push(GuestAction::Touch {
                    kind: TouchKind::Update,
                    slot: swipe.slot,
                    x: px,
                    y: py,
                });
                out.push(GuestAction::Touch {
                    kind: TouchKind::End,
                    slot: swipe.slot,
                    x: px,
                    y: py,
                });
                self.slots.free(swipe.slot);
            } else {
                out.push(GuestAction::Touch {
                    kind: TouchKind::Update,
                    slot: swipe.slot,
                    x: px,
                    y: py,
                });
                remaining_swipes.push(swipe);
            }
        }
        self.active_swipes = remaining_swipes;

        // Advance active two-finger pinches.
        let mut remaining_pinches = Vec::with_capacity(self.active_pinches.len());
        for mut pinch in std::mem::take(&mut self.active_pinches) {
            pinch.elapsed_ms = pinch.elapsed_ms.saturating_add(dt_ms);
            let t = (f64::from(pinch.elapsed_ms) / f64::from(pinch.duration_ms)).min(1.0);
            let r = pinch.start_r + (pinch.end_r - pinch.start_r) * t;
            let (ax, ay) = self.norm_to_px((pinch.cx - r).clamp(0.0, 1.0), pinch.cy);
            let (bx, by) = self.norm_to_px((pinch.cx + r).clamp(0.0, 1.0), pinch.cy);

            out.push(GuestAction::Touch {
                kind: TouchKind::Update,
                slot: pinch.slot_a,
                x: ax,
                y: ay,
            });
            out.push(GuestAction::Touch {
                kind: TouchKind::Update,
                slot: pinch.slot_b,
                x: bx,
                y: by,
            });

            if pinch.elapsed_ms >= pinch.duration_ms {
                out.push(GuestAction::Touch {
                    kind: TouchKind::End,
                    slot: pinch.slot_a,
                    x: ax,
                    y: ay,
                });
                out.push(GuestAction::Touch {
                    kind: TouchKind::End,
                    slot: pinch.slot_b,
                    x: bx,
                    y: by,
                });
                self.slots.free(pinch.slot_a);
                self.slots.free(pinch.slot_b);
            } else {
                remaining_pinches.push(pinch);
            }
        }
        self.active_pinches = remaining_pinches;
    }

    fn release_mouse_look_touches(&mut self, out: &mut Vec<GuestAction>) {
        if let Some(slot) = self.active_mouse_look.slot.take() {
            let (px, py) =
                self.norm_to_px(self.active_mouse_look.cur_x, self.active_mouse_look.cur_y);
            out.push(GuestAction::Touch {
                kind: TouchKind::End,
                slot,
                x: px,
                y: py,
            });
            self.slots.free(slot);
        }
        if let Some(slot) = self.active_mouse_look.fire_slot.take() {
            let (x, y) = self
                .mouse_look
                .as_ref()
                .and_then(|m| m.fire_pos)
                .unwrap_or((0.5, 0.5));
            let (px, py) = self.norm_to_px(x, y);
            out.push(GuestAction::Touch {
                kind: TouchKind::End,
                slot,
                x: px,
                y: py,
            });
            self.slots.free(slot);
        }
        if let Some(slot) = self.active_mouse_look.aim_slot.take() {
            let (x, y) = self
                .mouse_look
                .as_ref()
                .and_then(|m| m.aim_pos)
                .unwrap_or((0.5, 0.5));
            let (px, py) = self.norm_to_px(x, y);
            out.push(GuestAction::Touch {
                kind: TouchKind::End,
                slot,
                x: px,
                y: py,
            });
            self.slots.free(slot);
        }
    }

    fn release_all_touches(&mut self, out: &mut Vec<GuestAction>) {
        self.release_mouse_look_touches(out);

        for tap in std::mem::take(&mut self.active_taps) {
            let (px, py) = self.norm_to_px(tap.x, tap.y);
            out.push(GuestAction::Touch {
                kind: TouchKind::End,
                slot: tap.slot,
                x: px,
                y: py,
            });
        }
        for (_, (slot, x, y)) in std::mem::take(&mut self.active_holds) {
            let (px, py) = self.norm_to_px(x, y);
            out.push(GuestAction::Touch {
                kind: TouchKind::End,
                slot,
                x: px,
                y: py,
            });
        }
        for swipe in std::mem::take(&mut self.active_swipes) {
            let (px, py) = self.norm_to_px(swipe.x2, swipe.y2);
            out.push(GuestAction::Touch {
                kind: TouchKind::End,
                slot: swipe.slot,
                x: px,
                y: py,
            });
        }
        for pinch in std::mem::take(&mut self.active_pinches) {
            let (ax, ay) = self.norm_to_px(pinch.cx, pinch.cy);
            out.push(GuestAction::Touch {
                kind: TouchKind::End,
                slot: pinch.slot_a,
                x: ax,
                y: ay,
            });
            out.push(GuestAction::Touch {
                kind: TouchKind::End,
                slot: pinch.slot_b,
                x: ax,
                y: ay,
            });
        }
        for idx in 0..self.sticks.len() {
            self.sticks[idx].held = [false; 4];
            if let Some(slot) = self.sticks[idx].slot.take() {
                let (lx, ly) = self.sticks[idx].last_pos;
                let (px, py) = self.norm_to_px(lx, ly);
                out.push(GuestAction::Touch {
                    kind: TouchKind::End,
                    slot,
                    x: px,
                    y: py,
                });
            }
        }
        self.slots.reset();
    }

    fn norm_to_px(&self, x: f64, y: f64) -> (f64, f64) {
        let max_x = f64::from(self.width.saturating_sub(1));
        let max_y = f64::from(self.height.saturating_sub(1));
        ((x.clamp(0.0, 1.0) * max_x), (y.clamp(0.0, 1.0) * max_y))
    }

    fn norm_to_mouse_px(&self, x: f64, y: f64) -> (u32, u32) {
        let (px, py) = self.norm_to_px(x, y);
        let ix = px.round().max(0.0) as u32;
        let iy = py.round().max(0.0) as u32;
        (
            ix.min(self.width.saturating_sub(1)),
            iy.min(self.height.saturating_sub(1)),
        )
    }
}

/// Map window-local pointer coordinates `(wx, wy)` inside a `win_w x win_h` surface showing a
/// letterboxed `guest_w x guest_h` framebuffer to normalized guest coordinates in `[0.0, 1.0]`.
pub fn window_to_guest_norm(
    wx: f64,
    wy: f64,
    win_w: u32,
    win_h: u32,
    guest_w: u32,
    guest_h: u32,
) -> (f64, f64) {
    let (ox, oy, rw, rh) = letterbox_rect(win_w, win_h, guest_w, guest_h);
    if rw <= 0.0 || rh <= 0.0 {
        return (0.0, 0.0);
    }
    (
        ((wx - ox) / rw).clamp(0.0, 1.0),
        ((wy - oy) / rh).clamp(0.0, 1.0),
    )
}

/// Compute aspect-preserving `(x, y, width, height)` viewport rect for `guest_w x guest_h` inside
/// `win_w x win_h`.
pub fn letterbox_rect(win_w: u32, win_h: u32, guest_w: u32, guest_h: u32) -> (f64, f64, f64, f64) {
    let ww = f64::from(win_w.max(1));
    let wh = f64::from(win_h.max(1));
    let gw = f64::from(guest_w.max(1));
    let gh = f64::from(guest_h.max(1));

    let win_aspect = ww / wh;
    let guest_aspect = gw / gh;
    if win_aspect > guest_aspect {
        let rh = wh;
        let rw = rh * guest_aspect;
        ((ww - rw) * 0.5, 0.0, rw, rh)
    } else {
        let rw = ww;
        let rh = rw / guest_aspect;
        (0.0, (wh - rh) * 0.5, rw, rh)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::SwipeBinding;

    fn engine_with_fps() -> InputEngine {
        let mut engine = InputEngine::new(1000, 1000, DisplayMode::Normal);
        let mut profile = TouchProfile::default_fps_profile();
        profile.swipe.push(SwipeBinding {
            key: "Q".into(),
            x1: 0.2,
            y1: 0.5,
            x2: 0.8,
            y2: 0.5,
            duration_ms: 100,
            label: None,
        });
        let _ = engine.load_profile(&profile);
        let _ = engine.set_keymap_enabled(true);
        engine
    }

    #[test]
    fn wasd_stick_normalizes_diagonal_and_releases_cleanly() {
        let mut engine = engine_with_fps();
        // Press W (evdev 17)
        let actions = engine.handle_event(HostEvent::Key {
            evdev: 17,
            pressed: true,
        });
        assert_eq!(actions.len(), 2);
        assert!(matches!(
            actions[0],
            GuestAction::Touch {
                kind: TouchKind::Begin,
                slot: 0,
                ..
            }
        ));
        // Press D (evdev 32) -> diagonal (up + right) normalized by sqrt(2)
        let diag = engine.handle_event(HostEvent::Key {
            evdev: 32,
            pressed: true,
        });
        assert_eq!(diag.len(), 1);
        if let GuestAction::Touch {
            kind: TouchKind::Update,
            slot: 0,
            x,
            y,
        } = diag[0]
        {
            let expected_x = (0.16 + 0.10 / 2.0_f64.sqrt()) * 999.0;
            let expected_y = (0.74 - 0.10 / 2.0_f64.sqrt()) * 999.0;
            assert!((x - expected_x).abs() < 1.0, "x={x} expected={expected_x}");
            assert!((y - expected_y).abs() < 1.0, "y={y} expected={expected_y}");
        } else {
            panic!("expected diagonal Touch::Update, got {diag:?}");
        }

        // Release both W and D -> emits End on slot 0
        let _ = engine.handle_event(HostEvent::Key {
            evdev: 17,
            pressed: false,
        });
        let end = engine.handle_event(HostEvent::Key {
            evdev: 32,
            pressed: false,
        });
        assert!(matches!(
            end.as_slice(),
            [GuestAction::Touch {
                kind: TouchKind::End,
                slot: 0,
                ..
            }]
        ));
    }

    #[test]
    fn mouse_look_recenters_touch_anchor_automatically() {
        let mut engine = engine_with_fps();
        // Toggle mouse-look with F8 (evdev 66)
        let lock = engine.handle_event(HostEvent::Key {
            evdev: 66,
            pressed: true,
        });
        assert!(lock.contains(&GuestAction::SetPointerLock(true)));
        let _ = engine.handle_event(HostEvent::Key {
            evdev: 66,
            pressed: false,
        });

        // Move right within radius -> Begin + Update
        let step1 = engine.handle_event(HostEvent::PointerRel { dx: 100.0, dy: 0.0 });
        assert_eq!(step1.len(), 2);
        assert!(matches!(
            step1[0],
            GuestAction::Touch {
                kind: TouchKind::Begin,
                ..
            }
        ));
        assert!(matches!(
            step1[1],
            GuestAction::Touch {
                kind: TouchKind::Update,
                ..
            }
        ));

        // Move further right past recenter_radius (0.18, sens=0.0008 -> 200px = 0.16; total 0.24 > 0.18)
        let step2 = engine.handle_event(HostEvent::PointerRel { dx: 200.0, dy: 0.0 });
        assert_eq!(step2.len(), 3, "recenter must emit End, Begin, Update");
        assert!(matches!(
            step2[0],
            GuestAction::Touch {
                kind: TouchKind::End,
                ..
            }
        ));
        assert!(matches!(
            step2[1],
            GuestAction::Touch {
                kind: TouchKind::Begin,
                ..
            }
        ));
        assert!(matches!(
            step2[2],
            GuestAction::Touch {
                kind: TouchKind::Update,
                ..
            }
        ));
    }

    #[test]
    fn swipe_and_pinch_zoom_interpolate_deterministically() {
        let mut engine = engine_with_fps();
        // Swipe Q (evdev 16)
        let start = engine.handle_event(HostEvent::Key {
            evdev: 16,
            pressed: true,
        });
        assert_eq!(start.len(), 1);
        let mid = engine.handle_event(HostEvent::Tick { dt_ms: 50 });
        if let GuestAction::Touch {
            kind: TouchKind::Update,
            x,
            ..
        } = mid[0]
        {
            assert!((x - 0.5 * 999.0).abs() < 1.0);
        } else {
            panic!("expected midpoint swipe update");
        }
        let end = engine.handle_event(HostEvent::Tick { dt_ms: 50 });
        assert!(matches!(
            end.last(),
            Some(GuestAction::Touch {
                kind: TouchKind::End,
                ..
            })
        ));

        // Scroll triggers 2-finger pinch zoom
        let pinch_start = engine.handle_event(HostEvent::PointerScroll { delta_y: 1.0 });
        assert_eq!(pinch_start.len(), 2);
        let pinch_done = engine.handle_event(HostEvent::Tick { dt_ms: 120 });
        let end_count = pinch_done
            .iter()
            .filter(|a| {
                matches!(
                    a,
                    GuestAction::Touch {
                        kind: TouchKind::End,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(end_count, 2);
    }

    #[test]
    fn desktop_mode_switches_to_full_passthrough_and_releases_touches() {
        let mut engine = engine_with_fps();
        // Hold E (evdev 18) in Normal mode
        let _ = engine.handle_event(HostEvent::Key {
            evdev: 18,
            pressed: true,
        });
        // Ctrl+Shift+M switches live to Desktop mode
        let _ = engine.handle_event(HostEvent::Key {
            evdev: 29,
            pressed: true,
        });
        let _ = engine.handle_event(HostEvent::Key {
            evdev: 42,
            pressed: true,
        });
        let switched = engine.handle_event(HostEvent::Key {
            evdev: 50,
            pressed: true,
        });
        assert!(switched.contains(&GuestAction::RequestModeSwitch(DisplayMode::Desktop)));
        assert!(switched.iter().any(|a| matches!(
            a,
            GuestAction::Touch {
                kind: TouchKind::End,
                ..
            }
        )));

        // Release Ctrl/Shift/M, then W passes straight through as keyboard key in Desktop mode!
        for k in [29, 42, 50] {
            let _ = engine.handle_event(HostEvent::Key {
                evdev: k,
                pressed: false,
            });
        }
        let w = engine.handle_event(HostEvent::Key {
            evdev: 17,
            pressed: true,
        });
        assert_eq!(
            w,
            vec![GuestAction::Key {
                qnum: 17,
                pressed: true
            }]
        );
    }

    #[test]
    fn coordinate_picker_copies_normalized_coords() {
        let mut engine = engine_with_fps();
        // Ctrl+Shift+P enables picker
        let _ = engine.handle_event(HostEvent::Key {
            evdev: 29,
            pressed: true,
        });
        let _ = engine.handle_event(HostEvent::Key {
            evdev: 42,
            pressed: true,
        });
        let _ = engine.handle_event(HostEvent::Key {
            evdev: 25,
            pressed: true,
        });
        assert!(engine.hud_state().picker_active);

        let _ = engine.handle_event(HostEvent::PointerAbs { x: 0.25, y: 0.75 });
        let click = engine.handle_event(HostEvent::PointerButton {
            button: MouseButton::Left,
            pressed: true,
        });
        assert!(click.contains(&GuestAction::CopyClipboard(
            "x = 0.2500, y = 0.7500".to_string()
        )));
    }

    #[test]
    fn letterbox_coordinate_transform() {
        // 16:9 guest inside 1920x1200 window -> pillar/letterboxed vertically (1920x1080 centered, y_off=60)
        let (ox, oy, rw, rh) = letterbox_rect(1920, 1200, 1920, 1080);
        assert!((ox - 0.0).abs() < 1e-6);
        assert!((oy - 60.0).abs() < 1e-6);
        assert!((rw - 1920.0).abs() < 1e-6);
        assert!((rh - 1080.0).abs() < 1e-6);

        let (nx, ny) = window_to_guest_norm(960.0, 600.0, 1920, 1200, 1920, 1080);
        assert!((nx - 0.5).abs() < 1e-6);
        assert!((ny - 0.5).abs() < 1e-6);
    }
}
