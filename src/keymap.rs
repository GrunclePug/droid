//! Keycode translation (Linux evdev -> QEMU xtkbd) and touch-mapper TOML profile schema.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Mouse button identifiers matching QEMU `org.qemu.Display1.Mouse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    /// Primary left mouse button (QEMU button 0).
    Left,
    /// Middle mouse button (QEMU button 1).
    Middle,
    /// Secondary right mouse button (QEMU button 2).
    Right,
    /// Scroll wheel up (QEMU button 3).
    WheelUp,
    /// Scroll wheel down (QEMU button 4).
    WheelDown,
    /// Side / back button (QEMU button 5).
    Side,
    /// Extra / forward button (QEMU button 6).
    Extra,
}

impl MouseButton {
    /// Convert to QEMU `org.qemu.Display1.Mouse` button ID.
    pub const fn to_qemu_button(self) -> u32 {
        match self {
            Self::Left => 0,
            Self::Middle => 1,
            Self::Right => 2,
            Self::WheelUp => 3,
            Self::WheelDown => 4,
            Self::Side => 5,
            Self::Extra => 6,
        }
    }

    /// Convert a Linux evdev mouse button code (`BTN_LEFT = 0x110`, etc.) to [`MouseButton`].
    pub const fn from_evdev(code: u32) -> Option<Self> {
        match code {
            0x110 => Some(Self::Left),
            0x111 => Some(Self::Right),
            0x112 => Some(Self::Middle),
            0x113 => Some(Self::Side),
            0x114 => Some(Self::Extra),
            _ => None,
        }
    }
}

/// Convert a Linux evdev keycode (`KEY_*` from `linux/input-event-codes.h`) to a QEMU xtkbd
/// key number used by `org.qemu.Display1.Keyboard.Press` / `Release`.
///
/// Standard set-1 keys `1..=88` map 1:1; extended (`0xE0`-prefixed) keys set bit 7 (`0x80 | code`).
pub const fn evdev_to_qnum(evdev: u32) -> Option<u32> {
    match evdev {
        // 1 (KEY_ESC) ..= 88 (KEY_F12) match AT set-1 scancodes 1:1.
        1..=88 => Some(evdev),
        // Extended keys (E0-prefixed -> 0x80 | set-1 make code).
        96 => Some(0x9c),  // KEY_KPENTER
        97 => Some(0x9d),  // KEY_RIGHTCTRL
        98 => Some(0xb5),  // KEY_KPSLASH
        99 => Some(0xb7),  // KEY_SYSRQ
        100 => Some(0xb8), // KEY_RIGHTALT
        102 => Some(0xc7), // KEY_HOME
        103 => Some(0xc8), // KEY_UP
        104 => Some(0xc9), // KEY_PAGEUP
        105 => Some(0xcb), // KEY_LEFT
        106 => Some(0xcd), // KEY_RIGHT
        107 => Some(0xcf), // KEY_END
        108 => Some(0xd0), // KEY_DOWN
        109 => Some(0xd1), // KEY_PAGEDOWN
        110 => Some(0xd2), // KEY_INSERT
        111 => Some(0xd3), // KEY_DELETE
        113 => Some(0xa0), // KEY_MUTE
        114 => Some(0xae), // KEY_VOLUMEDOWN
        115 => Some(0xb0), // KEY_VOLUMEUP
        116 => Some(0xde), // KEY_POWER
        125 => Some(0xdb), // KEY_LEFTMETA
        126 => Some(0xdc), // KEY_RIGHTMETA
        127 => Some(0xdd), // KEY_COMPOSE / MENU
        _ => None,
    }
}

/// Parse a human-friendly key name (used in touch-mapper TOML profiles) into a Linux evdev code.
pub fn parse_key_name(name: &str) -> Option<u32> {
    match name.trim().to_ascii_uppercase().as_str() {
        "ESC" | "ESCAPE" => Some(1),
        "1" => Some(2),
        "2" => Some(3),
        "3" => Some(4),
        "4" => Some(5),
        "5" => Some(6),
        "6" => Some(7),
        "7" => Some(8),
        "8" => Some(9),
        "9" => Some(10),
        "0" => Some(11),
        "MINUS" | "-" => Some(12),
        "EQUAL" | "=" | "PLUS" => Some(13),
        "BACKSPACE" => Some(14),
        "TAB" => Some(15),
        "Q" => Some(16),
        "W" => Some(17),
        "E" => Some(18),
        "R" => Some(19),
        "T" => Some(20),
        "Y" => Some(21),
        "U" => Some(22),
        "I" => Some(23),
        "O" => Some(24),
        "P" => Some(25),
        "LEFTBRACE" | "[" => Some(26),
        "RIGHTBRACE" | "]" => Some(27),
        "ENTER" | "RETURN" => Some(28),
        "LCTRL" | "LEFTCTRL" | "CTRL" => Some(29),
        "A" => Some(30),
        "S" => Some(31),
        "D" => Some(32),
        "F" => Some(33),
        "G" => Some(34),
        "H" => Some(35),
        "J" => Some(36),
        "K" => Some(37),
        "L" => Some(38),
        "SEMICOLON" | ";" => Some(39),
        "APOSTROPHE" | "'" => Some(40),
        "GRAVE" | "`" => Some(41),
        "LSHIFT" | "LEFTSHIFT" | "SHIFT" => Some(42),
        "BACKSLASH" | "\\" => Some(43),
        "Z" => Some(44),
        "X" => Some(45),
        "C" => Some(46),
        "V" => Some(47),
        "B" => Some(48),
        "N" => Some(49),
        "M" => Some(50),
        "COMMA" | "," => Some(51),
        "DOT" | "." => Some(52),
        "SLASH" | "/" => Some(53),
        "RSHIFT" | "RIGHTSHIFT" => Some(54),
        "SPACE" => Some(57),
        "CAPSLOCK" => Some(58),
        "F1" => Some(59),
        "F2" => Some(60),
        "F3" => Some(61),
        "F4" => Some(62),
        "F5" => Some(63),
        "F6" => Some(64),
        "F7" => Some(65),
        "F8" => Some(66),
        "F9" => Some(67),
        "F10" => Some(68),
        "F11" => Some(87),
        "F12" => Some(88),
        "RCTRL" | "RIGHTCTRL" => Some(97),
        "HOME" => Some(102),
        "UP" => Some(103),
        "PAGEUP" => Some(104),
        "LEFT" => Some(105),
        "RIGHT" => Some(106),
        "END" => Some(107),
        "DOWN" => Some(108),
        "PAGEDOWN" => Some(109),
        "INSERT" => Some(110),
        "DELETE" => Some(111),
        _ => None,
    }
}

/// Format an evdev keycode as a short label suitable for HUD overlays.
pub fn key_short_label(evdev: u32) -> String {
    let static_label = match evdev {
        1 => "ESC",
        2 => "1",
        3 => "2",
        4 => "3",
        5 => "4",
        6 => "5",
        7 => "6",
        8 => "7",
        9 => "8",
        10 => "9",
        11 => "0",
        12 => "-",
        13 => "=",
        14 => "BKSP",
        15 => "TAB",
        16 => "Q",
        17 => "W",
        18 => "E",
        19 => "R",
        20 => "T",
        21 => "Y",
        22 => "U",
        23 => "I",
        24 => "O",
        25 => "P",
        28 => "ENT",
        29 => "CTRL",
        30 => "A",
        31 => "S",
        32 => "D",
        33 => "F",
        34 => "G",
        35 => "H",
        36 => "J",
        37 => "K",
        38 => "L",
        42 => "SHFT",
        44 => "Z",
        45 => "X",
        46 => "C",
        47 => "V",
        48 => "B",
        49 => "N",
        50 => "M",
        57 => "SPC",
        59 => "F1",
        60 => "F2",
        61 => "F3",
        62 => "F4",
        63 => "F5",
        64 => "F6",
        65 => "F7",
        66 => "F8",
        67 => "F9",
        68 => "F10",
        87 => "F11",
        88 => "F12",
        103 => "UP",
        105 => "LT",
        106 => "RT",
        108 => "DN",
        _ => return format!("K{evdev}"),
    };
    static_label.to_string()
}

/// Map a CLI key name (like `"home"`, `"back"`, `"enter"`, `"KEYCODE_BACK"`) to an Android keyevent token.
pub fn resolve_android_key_name(name: &str) -> String {
    let upper = name.trim().to_ascii_uppercase();
    if upper.starts_with("KEYCODE_") || upper.chars().all(|c| c.is_ascii_digit()) {
        return upper;
    }
    match upper.as_str() {
        "HOME" => "KEYCODE_HOME".into(),
        "BACK" => "KEYCODE_BACK".into(),
        "ESC" | "ESCAPE" => "KEYCODE_ESCAPE".into(),
        "ENTER" | "RETURN" => "KEYCODE_ENTER".into(),
        "SPACE" => "KEYCODE_SPACE".into(),
        "TAB" => "KEYCODE_TAB".into(),
        "BACKSPACE" | "DEL" => "KEYCODE_DEL".into(),
        "MENU" => "KEYCODE_MENU".into(),
        "APP_SWITCH" | "RECENTS" => "KEYCODE_APP_SWITCH".into(),
        "POWER" => "KEYCODE_POWER".into(),
        "VOLUME_UP" | "VOLUP" => "KEYCODE_VOLUME_UP".into(),
        "VOLUME_DOWN" | "VOLDOWN" => "KEYCODE_VOLUME_DOWN".into(),
        "UP" => "KEYCODE_DPAD_UP".into(),
        "DOWN" => "KEYCODE_DPAD_DOWN".into(),
        "LEFT" => "KEYCODE_DPAD_LEFT".into(),
        "RIGHT" => "KEYCODE_DPAD_RIGHT".into(),
        other => format!("KEYCODE_{other}"),
    }
}

/// Touch-mapper profile loaded from TOML (per-app or global).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TouchProfile {
    /// Profile display name.
    pub name: String,
    /// Optional Android package name this profile targets.
    #[serde(default)]
    pub package: Option<String>,
    /// Tap bindings (press sends a short tap at normalized `(x, y)`).
    #[serde(default)]
    pub tap: Vec<TapBinding>,
    /// Hold bindings (press begins touch at `(x, y)`, release ends it).
    #[serde(default)]
    pub hold: Vec<HoldBinding>,
    /// Swipe bindings (press triggers a timed drag from `(x1, y1)` to `(x2, y2)`).
    #[serde(default)]
    pub swipe: Vec<SwipeBinding>,
    /// Virtual analog WASD joystick bindings.
    #[serde(default)]
    pub wasd_stick: Vec<WasdStickBinding>,
    /// Two-finger pinch-to-zoom bindings.
    #[serde(default)]
    pub pinch_zoom: Vec<PinchZoomBinding>,
    /// Optional FPS pointer-lock mouse-look configuration.
    #[serde(default)]
    pub mouse_look: Option<MouseLookBinding>,
}

/// Single tap action at normalized `(x, y)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TapBinding {
    /// Key name (e.g. `"Space"`, `"R"`).
    pub key: String,
    /// Normalized X coordinate in `[0.0, 1.0]`.
    pub x: f64,
    /// Normalized Y coordinate in `[0.0, 1.0]`.
    pub y: f64,
    /// Optional HUD hint label (defaults to key name).
    #[serde(default)]
    pub label: Option<String>,
}

/// Touch-and-hold action at normalized `(x, y)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldBinding {
    /// Key name (e.g. `"F"`, `"Shift"`).
    pub key: String,
    /// Normalized X coordinate in `[0.0, 1.0]`.
    pub x: f64,
    /// Normalized Y coordinate in `[0.0, 1.0]`.
    pub y: f64,
    /// Optional HUD hint label.
    #[serde(default)]
    pub label: Option<String>,
}

/// Timed swipe gesture from `(x1, y1)` to `(x2, y2)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwipeBinding {
    /// Trigger key name.
    pub key: String,
    /// Start X in `[0.0, 1.0]`.
    pub x1: f64,
    /// Start Y in `[0.0, 1.0]`.
    pub y1: f64,
    /// End X in `[0.0, 1.0]`.
    pub x2: f64,
    /// End Y in `[0.0, 1.0]`.
    pub y2: f64,
    /// Swipe duration in milliseconds (default 150).
    #[serde(default = "default_swipe_ms")]
    pub duration_ms: u32,
    /// Optional HUD hint label.
    #[serde(default)]
    pub label: Option<String>,
}

const fn default_swipe_ms() -> u32 {
    150
}

/// Virtual 4-key analog joystick centered at `(cx, cy)` with radius `radius`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WasdStickBinding {
    /// Up key (default `"W"`).
    #[serde(default = "default_w")]
    pub up: String,
    /// Down key (default `"S"`).
    #[serde(default = "default_s")]
    pub down: String,
    /// Left key (default `"A"`).
    #[serde(default = "default_a")]
    pub left: String,
    /// Right key (default `"D"`).
    #[serde(default = "default_d")]
    pub right: String,
    /// Center X in `[0.0, 1.0]`.
    pub cx: f64,
    /// Center Y in `[0.0, 1.0]`.
    pub cy: f64,
    /// Normalized stick radius in `(0.0, 0.5]`.
    pub radius: f64,
    /// Optional HUD hint label.
    #[serde(default)]
    pub label: Option<String>,
}

fn default_w() -> String {
    String::from("W")
}
fn default_s() -> String {
    String::from("S")
}
fn default_a() -> String {
    String::from("A")
}
fn default_d() -> String {
    String::from("D")
}

/// Two-finger pinch zoom centered at `(cx, cy)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinchZoomBinding {
    /// Optional key to zoom in (spread fingers apart).
    #[serde(default)]
    pub zoom_in_key: Option<String>,
    /// Optional key to zoom out (pinch fingers together).
    #[serde(default)]
    pub zoom_out_key: Option<String>,
    /// Trigger pinch zoom from mouse scroll wheel (default `true`).
    #[serde(default = "default_true")]
    pub scroll: bool,
    /// Center X in `[0.0, 1.0]`.
    pub cx: f64,
    /// Center Y in `[0.0, 1.0]`.
    pub cy: f64,
    /// Minimum normalized half-span between the two fingers.
    #[serde(default = "default_pinch_min")]
    pub min_radius: f64,
    /// Maximum normalized half-span between the two fingers.
    #[serde(default = "default_pinch_max")]
    pub max_radius: f64,
    /// Duration of one pinch pulse in milliseconds.
    #[serde(default = "default_pinch_ms")]
    pub duration_ms: u32,
}

const fn default_true() -> bool {
    true
}
const fn default_pinch_min() -> f64 {
    0.04
}
const fn default_pinch_max() -> f64 {
    0.16
}
const fn default_pinch_ms() -> u32 {
    120
}

/// FPS pointer-lock mouse-look touch anchor with automatic recentering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MouseLookBinding {
    /// Optional key to toggle pointer-lock mouse-look (default `"F8"`).
    #[serde(default = "default_mouse_look_key")]
    pub toggle_key: String,
    /// Anchor center X in `[0.0, 1.0]` (typically right half of screen, e.g. `0.72`).
    pub anchor_x: f64,
    /// Anchor center Y in `[0.0, 1.0]` (e.g. `0.50`).
    pub anchor_y: f64,
    /// Maximum normalized drift radius from anchor before automatically lifting and recentering.
    #[serde(default = "default_recenter_radius")]
    pub recenter_radius: f64,
    /// Horizontal sensitivity (normalized screen units per relative pointer pixel).
    #[serde(default = "default_sens")]
    pub sensitivity_x: f64,
    /// Vertical sensitivity (normalized screen units per relative pointer pixel).
    #[serde(default = "default_sens")]
    pub sensitivity_y: f64,
    /// Invert vertical camera axis.
    #[serde(default)]
    pub invert_y: bool,
    /// Optional normalized `(x, y)` fire tap bound to left mouse button while mouse-look is locked.
    #[serde(default)]
    pub fire_pos: Option<[f64; 2]>,
    /// Optional normalized `(x, y)` aim/ADS hold bound to right mouse button while mouse-look is locked.
    #[serde(default)]
    pub aim_pos: Option<[f64; 2]>,
}

fn default_mouse_look_key() -> String {
    String::from("F8")
}
const fn default_recenter_radius() -> f64 {
    0.20
}
const fn default_sens() -> f64 {
    0.0008
}

impl TouchProfile {
    /// Built-in default starter profile (WASD stick + jump/interact + pinch + FPS mouse-look).
    pub fn default_fps_profile() -> Self {
        Self {
            name: String::from("default-fps"),
            package: None,
            tap: vec![
                TapBinding {
                    key: "Space".into(),
                    x: 0.88,
                    y: 0.78,
                    label: Some("JUMP".into()),
                },
                TapBinding {
                    key: "R".into(),
                    x: 0.82,
                    y: 0.86,
                    label: Some("RLD".into()),
                },
            ],
            hold: vec![HoldBinding {
                key: "E".into(),
                x: 0.76,
                y: 0.68,
                label: Some("USE".into()),
            }],
            swipe: vec![],
            wasd_stick: vec![WasdStickBinding {
                up: "W".into(),
                down: "S".into(),
                left: "A".into(),
                right: "D".into(),
                cx: 0.16,
                cy: 0.74,
                radius: 0.10,
                label: Some("MOVE".into()),
            }],
            pinch_zoom: vec![PinchZoomBinding {
                zoom_in_key: Some("Equal".into()),
                zoom_out_key: Some("Minus".into()),
                scroll: true,
                cx: 0.50,
                cy: 0.50,
                min_radius: 0.04,
                max_radius: 0.16,
                duration_ms: 120,
            }],
            mouse_look: Some(MouseLookBinding {
                toggle_key: "F8".into(),
                anchor_x: 0.70,
                anchor_y: 0.48,
                recenter_radius: 0.18,
                sensitivity_x: 0.0008,
                sensitivity_y: 0.0008,
                invert_y: false,
                fire_pos: Some([0.90, 0.62]),
                aim_pos: Some([0.90, 0.42]),
            }),
        }
    }

    /// Load and validate a touch-mapper profile from a TOML file.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("read touch profile {}", path.display()))?;
        Self::from_toml_str(&raw).with_context(|| format!("parse touch profile {}", path.display()))
    }

    /// Parse and validate a touch-mapper profile from a TOML string.
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let profile: Self = toml::from_str(raw).context("invalid touch profile TOML")?;
        profile.validate()?;
        Ok(profile)
    }

    /// Validate all key names, normalized coordinates, and radii.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            bail!("profile name must not be empty");
        }
        for b in &self.tap {
            require_key(&b.key, "tap")?;
            require_unit(b.x, "tap.x")?;
            require_unit(b.y, "tap.y")?;
        }
        for b in &self.hold {
            require_key(&b.key, "hold")?;
            require_unit(b.x, "hold.x")?;
            require_unit(b.y, "hold.y")?;
        }
        for b in &self.swipe {
            require_key(&b.key, "swipe")?;
            require_unit(b.x1, "swipe.x1")?;
            require_unit(b.y1, "swipe.y1")?;
            require_unit(b.x2, "swipe.x2")?;
            require_unit(b.y2, "swipe.y2")?;
            if b.duration_ms == 0 {
                bail!("swipe.duration_ms must be > 0");
            }
        }
        for b in &self.wasd_stick {
            require_key(&b.up, "wasd_stick.up")?;
            require_key(&b.down, "wasd_stick.down")?;
            require_key(&b.left, "wasd_stick.left")?;
            require_key(&b.right, "wasd_stick.right")?;
            require_unit(b.cx, "wasd_stick.cx")?;
            require_unit(b.cy, "wasd_stick.cy")?;
            if !(b.radius > 0.0 && b.radius <= 0.5) {
                bail!("wasd_stick.radius must be in (0.0, 0.5] (got {})", b.radius);
            }
        }
        for b in &self.pinch_zoom {
            if let Some(k) = &b.zoom_in_key {
                require_key(k, "pinch_zoom.zoom_in_key")?;
            }
            if let Some(k) = &b.zoom_out_key {
                require_key(k, "pinch_zoom.zoom_out_key")?;
            }
            require_unit(b.cx, "pinch_zoom.cx")?;
            require_unit(b.cy, "pinch_zoom.cy")?;
            if !(b.min_radius > 0.0 && b.max_radius > b.min_radius && b.max_radius <= 0.5) {
                bail!(
                    "pinch_zoom radii invalid: min={} max={} (expected 0 < min < max <= 0.5)",
                    b.min_radius,
                    b.max_radius
                );
            }
            if b.duration_ms == 0 {
                bail!("pinch_zoom.duration_ms must be > 0");
            }
        }
        if let Some(ml) = &self.mouse_look {
            require_key(&ml.toggle_key, "mouse_look.toggle_key")?;
            require_unit(ml.anchor_x, "mouse_look.anchor_x")?;
            require_unit(ml.anchor_y, "mouse_look.anchor_y")?;
            if !(ml.recenter_radius > 0.0 && ml.recenter_radius <= 0.5) {
                bail!(
                    "mouse_look.recenter_radius must be in (0.0, 0.5] (got {})",
                    ml.recenter_radius
                );
            }
            if ml.sensitivity_x <= 0.0 || ml.sensitivity_y <= 0.0 {
                bail!("mouse_look sensitivity must be > 0");
            }
            if let Some([x, y]) = ml.fire_pos {
                require_unit(x, "mouse_look.fire_pos.x")?;
                require_unit(y, "mouse_look.fire_pos.y")?;
            }
            if let Some([x, y]) = ml.aim_pos {
                require_unit(x, "mouse_look.aim_pos.x")?;
                require_unit(y, "mouse_look.aim_pos.y")?;
            }
        }
        Ok(())
    }
}

fn require_key(name: &str, field: &str) -> Result<u32> {
    parse_key_name(name).with_context(|| format!("unknown key {name:?} in {field}"))
}

fn require_unit(val: f64, field: &str) -> Result<()> {
    if !(0.0..=1.0).contains(&val) {
        bail!("{field} must be within 0.0..=1.0 (got {val})");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evdev_to_qnum_maps_standard_and_extended_keys() {
        assert_eq!(evdev_to_qnum(1), Some(1)); // ESC
        assert_eq!(evdev_to_qnum(17), Some(17)); // W
        assert_eq!(evdev_to_qnum(57), Some(57)); // SPACE
        assert_eq!(evdev_to_qnum(103), Some(0xc8)); // UP
        assert_eq!(evdev_to_qnum(108), Some(0xd0)); // DOWN
        assert_eq!(evdev_to_qnum(111), Some(0xd3)); // DELETE
        assert_eq!(evdev_to_qnum(999), None);
    }

    #[test]
    fn parse_and_validate_toml_profile() {
        let raw = r#"
name = "shooter"
package = "com.example.shooter"

[[tap]]
key = "Space"
x = 0.85
y = 0.80
label = "JUMP"

[[hold]]
key = "Shift"
x = 0.12
y = 0.60

[[swipe]]
key = "Q"
x1 = 0.50
y1 = 0.70
x2 = 0.50
y2 = 0.30
duration_ms = 120

[[wasd_stick]]
cx = 0.16
cy = 0.75
radius = 0.10

[[pinch_zoom]]
zoom_in_key = "Equal"
zoom_out_key = "Minus"
cx = 0.50
cy = 0.50

[mouse_look]
toggle_key = "F8"
anchor_x = 0.70
anchor_y = 0.50
recenter_radius = 0.18
sensitivity_x = 0.001
sensitivity_y = 0.001
fire_pos = [0.90, 0.65]
"#;
        let p = TouchProfile::from_toml_str(raw).unwrap();
        assert_eq!(p.name, "shooter");
        assert_eq!(p.tap.len(), 1);
        assert_eq!(p.wasd_stick.len(), 1);
        assert!(p.mouse_look.is_some());
    }

    #[test]
    fn unknown_keys_are_rejected_in_every_table() {
        let good = toml::to_string(&TouchProfile {
            swipe: vec![SwipeBinding {
                key: "Q".into(),
                x1: 0.5,
                y1: 0.7,
                x2: 0.5,
                y2: 0.3,
                duration_ms: 120,
                label: None,
            }],
            ..TouchProfile::default_fps_profile()
        })
        .unwrap();
        assert!(TouchProfile::from_toml_str(&good).is_ok());
        for header in [
            "",
            "[[tap]]\n",
            "[[hold]]\n",
            "[[swipe]]\n",
            "[[wasd_stick]]\n",
            "[[pinch_zoom]]\n",
            "[mouse_look]\n",
        ] {
            let typo = good.replacen(header, &format!("{header}typo_key = 1\n"), 1);
            assert_ne!(typo, good, "{header:?} missing from the sample profile");
            let err = format!("{:#}", TouchProfile::from_toml_str(&typo).unwrap_err());
            assert!(err.contains("typo_key"), "{header:?}: {err}");
        }
    }

    #[test]
    fn invalid_profile_coordinates_and_keys_rejected() {
        let bad_coord = r#"
name = "bad"
[[tap]]
key = "Space"
x = 1.5
y = 0.5
"#;
        assert!(TouchProfile::from_toml_str(bad_coord).is_err());

        let bad_key = r#"
name = "bad"
[[tap]]
key = "NotARealKey"
x = 0.5
y = 0.5
"#;
        assert!(TouchProfile::from_toml_str(bad_key).is_err());
    }
}
