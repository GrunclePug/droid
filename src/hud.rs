//! Pure-Rust software ARGB8888 HUD overlay and coordinate picker renderer.
//!
//! Renders into a premultiplied Wayland `wl_shm` `ARGB8888` (`[B, G, R, A]` little-endian) buffer
//! using `noto-sans-mono-bitmap`, with zero external font files or C dependencies.

use noto_sans_mono_bitmap::{FontWeight, RasterHeight, get_raster};

use crate::config::DisplayMode;
use crate::input::HudState;
use crate::keymap::{TouchProfile, key_short_label, parse_key_name};

/// RGBA color tuple `(r, g, b, a)` with straight (non-premultiplied) alpha.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
    /// Alpha channel (`0` = transparent, `255` = opaque).
    pub a: u8,
}

impl Color {
    /// Construct a new straight-alpha RGBA color.
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
}

const BG_PILL: Color = Color::rgba(15, 20, 28, 210);
const BORDER_SUBTLE: Color = Color::rgba(110, 140, 175, 190);
const TEXT_MAIN: Color = Color::rgba(235, 244, 255, 255);
const TEXT_MUTED: Color = Color::rgba(165, 185, 208, 230);
const ACCENT_NORMAL: Color = Color::rgba(56, 189, 248, 235);
const ACCENT_DESKTOP: Color = Color::rgba(245, 158, 11, 235);
const ACCENT_ACTIVE: Color = Color::rgba(52, 211, 153, 235);
const ACCENT_PICKER: Color = Color::rgba(244, 114, 182, 245);
const BADGE_BG: Color = Color::rgba(12, 18, 26, 175);
const BADGE_RING: Color = Color::rgba(96, 195, 245, 215);
const STICK_RING: Color = Color::rgba(52, 211, 153, 195);
const LOOK_RING: Color = Color::rgba(251, 191, 36, 195);

/// Premultiplied Wayland `ARGB8888` software drawing canvas.
#[derive(Debug, Clone)]
pub struct HudCanvas {
    width: u32,
    height: u32,
    /// Little-endian premultiplied `ARGB8888` (`[B, G, R, A]`).
    pixels: Vec<u8>,
}

impl HudCanvas {
    /// Allocate a fully transparent canvas of size `width x height`.
    pub fn new(width: u32, height: u32) -> Self {
        let len = usize::try_from(width)
            .unwrap_or(0)
            .saturating_mul(usize::try_from(height).unwrap_or(0))
            .saturating_mul(4);
        Self {
            width,
            height,
            pixels: vec![0; len],
        }
    }

    /// Canvas width in pixels.
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Canvas height in pixels.
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Raw premultiplied `ARGB8888` bytes suitable for `wl_shm::Format::Argb8888`.
    pub fn as_argb_bytes(&self) -> &[u8] {
        &self.pixels
    }

    /// Convert to straight-alpha `RGBA8888` for PNG export or unit test inspection.
    pub fn to_rgba_bytes(&self) -> Vec<u8> {
        let mut rgba = vec![0u8; self.pixels.len()];
        let (src_px, _) = self.pixels.as_chunks::<4>();
        let (dst_px, _) = rgba.as_chunks_mut::<4>();
        for (src, dst) in src_px.iter().zip(dst_px.iter_mut()) {
            let a = src[3];
            if a == 0 {
                continue;
            }
            if a == 255 {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = 255;
            } else {
                let af = u16::from(a);
                dst[0] = ((u16::from(src[2]) * 255) / af).min(255) as u8;
                dst[1] = ((u16::from(src[1]) * 255) / af).min(255) as u8;
                dst[2] = ((u16::from(src[0]) * 255) / af).min(255) as u8;
                dst[3] = a;
            }
        }
        rgba
    }

    /// Blend a single pixel at `(x, y)` using source-over premultiplied compositing.
    pub fn blend_pixel(&mut self, x: i32, y: i32, color: Color) {
        if color.a == 0 || x < 0 || y < 0 {
            return;
        }
        let Ok(ux) = u32::try_from(x) else { return };
        let Ok(uy) = u32::try_from(y) else { return };
        if ux >= self.width || uy >= self.height {
            return;
        }
        let idx = (usize::try_from(uy).unwrap_or(0) * usize::try_from(self.width).unwrap_or(0)
            + usize::try_from(ux).unwrap_or(0))
            * 4;
        if idx + 4 > self.pixels.len() {
            return;
        }

        let sa = u32::from(color.a);
        let sr = (u32::from(color.r) * sa + 127) / 255;
        let sg = (u32::from(color.g) * sa + 127) / 255;
        let sb = (u32::from(color.b) * sa + 127) / 255;

        let inv_a = 255 - sa;
        let db = u32::from(self.pixels[idx]);
        let dg = u32::from(self.pixels[idx + 1]);
        let dr = u32::from(self.pixels[idx + 2]);
        let da = u32::from(self.pixels[idx + 3]);

        self.pixels[idx] = (sb + (db * inv_a + 127) / 255).min(255) as u8;
        self.pixels[idx + 1] = (sg + (dg * inv_a + 127) / 255).min(255) as u8;
        self.pixels[idx + 2] = (sr + (dr * inv_a + 127) / 255).min(255) as u8;
        self.pixels[idx + 3] = (sa + (da * inv_a + 127) / 255).min(255) as u8;
    }

    /// Fill an axis-aligned rectangle.
    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Color) {
        for py in y..y.saturating_add(h) {
            for px in x..x.saturating_add(w) {
                self.blend_pixel(px, py, color);
            }
        }
    }

    /// Stroke a 1px rectangle outline.
    pub fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Color) {
        if w <= 0 || h <= 0 {
            return;
        }
        self.fill_rect(x, y, w, 1, color);
        self.fill_rect(x, y + h - 1, w, 1, color);
        self.fill_rect(x, y + 1, 1, (h - 2).max(0), color);
        self.fill_rect(x + w - 1, y + 1, 1, (h - 2).max(0), color);
    }

    /// Fill a circle centered at `(cx, cy)` with radius `r`.
    pub fn fill_circle(&mut self, cx: i32, cy: i32, r: i32, color: Color) {
        let r2 = i64::from(r) * i64::from(r);
        for dy in -r..=r {
            for dx in -r..=r {
                if i64::from(dx) * i64::from(dx) + i64::from(dy) * i64::from(dy) <= r2 {
                    self.blend_pixel(cx + dx, cy + dy, color);
                }
            }
        }
    }

    /// Stroke a ring centered at `(cx, cy)` with radius `r` and thickness `thickness`.
    pub fn stroke_circle(&mut self, cx: i32, cy: i32, r: i32, thickness: i32, color: Color) {
        let outer = i64::from(r) * i64::from(r);
        let inner_r = (r - thickness).max(0);
        let inner = i64::from(inner_r) * i64::from(inner_r);
        for dy in -r..=r {
            for dx in -r..=r {
                let d2 = i64::from(dx) * i64::from(dx) + i64::from(dy) * i64::from(dy);
                if d2 <= outer && d2 >= inner {
                    self.blend_pixel(cx + dx, cy + dy, color);
                }
            }
        }
    }

    /// Draw a straight line segment using Bresenham's algorithm.
    pub fn draw_line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: Color) {
        let mut x = x0;
        let mut y = y0;
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;

        loop {
            self.blend_pixel(x, y, color);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    /// Draw ASCII text using `noto-sans-mono-bitmap`, returning total rendered width in pixels.
    pub fn draw_text(
        &mut self,
        x: i32,
        y: i32,
        text: &str,
        weight: FontWeight,
        height: RasterHeight,
        color: Color,
    ) -> i32 {
        let mut pen_x = x;
        for ch in text.chars() {
            let safe_ch = if ch.is_ascii() && !ch.is_ascii_control() {
                ch
            } else {
                '?'
            };
            let Some(raster) = get_raster(safe_ch, weight, height) else {
                continue;
            };
            for (ry, row) in raster.rows().enumerate() {
                for (rx, &intensity) in row.iter().enumerate() {
                    if intensity == 0 {
                        continue;
                    }
                    let alpha = ((u16::from(color.a) * u16::from(intensity)) / 255) as u8;
                    self.blend_pixel(
                        pen_x + i32::try_from(rx).unwrap_or(0),
                        y + i32::try_from(ry).unwrap_or(0),
                        Color::rgba(color.r, color.g, color.b, alpha),
                    );
                }
            }
            pen_x += i32::try_from(raster.width()).unwrap_or(8);
        }
        pen_x - x
    }

    /// Measure the pixel width of an ASCII string at the given weight and height.
    pub fn measure_text(text: &str, weight: FontWeight, height: RasterHeight) -> i32 {
        let mut width = 0i32;
        for ch in text.chars() {
            let safe_ch = if ch.is_ascii() && !ch.is_ascii_control() {
                ch
            } else {
                '?'
            };
            if let Some(raster) = get_raster(safe_ch, weight, height) {
                width += i32::try_from(raster.width()).unwrap_or(8);
            }
        }
        width
    }

    fn draw_badge(&mut self, cx: i32, cy: i32, text: &str, ring: Color) {
        let text_w = Self::measure_text(text, FontWeight::Bold, RasterHeight::Size16);
        let pad_x = 8;
        let box_w = (text_w + pad_x * 2).max(28);
        let box_h = 24;
        let x0 = cx - box_w / 2;
        let y0 = cy - box_h / 2;
        self.fill_rect(x0, y0, box_w, box_h, BADGE_BG);
        self.stroke_rect(x0, y0, box_w, box_h, ring);
        self.draw_text(
            cx - text_w / 2,
            y0 + 4,
            text,
            FontWeight::Bold,
            RasterHeight::Size16,
            TEXT_MAIN,
        );
    }
}

/// Render the complete HUD overlay (status pill, touch-mapper hints, and coordinate picker)
/// into a fresh `width x height` [`HudCanvas`].
pub fn render_hud(
    width: u32,
    height: u32,
    state: &HudState,
    profile: Option<&TouchProfile>,
) -> HudCanvas {
    let mut canvas = HudCanvas::new(width, height);
    if width < 64 || height < 64 {
        return canvas;
    }

    // Nothing to render if HUD is hidden and picker is inactive.
    if !state.hud_visible && !state.picker_active {
        return canvas;
    }

    let fw = f64::from(width.saturating_sub(1));
    let fh = f64::from(height.saturating_sub(1));

    // 1. Read-only touch-mapper keymap hints (Normal mode + keymap enabled + HUD visible).
    if state.hud_visible
        && state.display_mode == DisplayMode::Normal
        && state.keymap_enabled
        && let Some(prof) = profile
    {
        for stick in &prof.wasd_stick {
            let cx = (stick.cx * fw).round() as i32;
            let cy = (stick.cy * fh).round() as i32;
            let r = (stick.radius * fw.min(fh)).round().max(24.0) as i32;
            canvas.fill_circle(cx, cy, r, Color::rgba(16, 26, 36, 110));
            canvas.stroke_circle(cx, cy, r, 2, STICK_RING);
            canvas.draw_badge(cx, cy - r + 10, &short_from_name(&stick.up), STICK_RING);
            canvas.draw_badge(cx, cy + r - 10, &short_from_name(&stick.down), STICK_RING);
            canvas.draw_badge(cx - r + 14, cy, &short_from_name(&stick.left), STICK_RING);
            canvas.draw_badge(cx + r - 14, cy, &short_from_name(&stick.right), STICK_RING);
        }

        for tap in &prof.tap {
            let cx = (tap.x * fw).round() as i32;
            let cy = (tap.y * fh).round() as i32;
            let lbl = tap
                .label
                .as_deref()
                .map(str::to_string)
                .unwrap_or_else(|| short_from_name(&tap.key));
            canvas.draw_badge(cx, cy, &lbl, BADGE_RING);
        }

        for hold in &prof.hold {
            let cx = (hold.x * fw).round() as i32;
            let cy = (hold.y * fh).round() as i32;
            let lbl = hold
                .label
                .as_deref()
                .map(str::to_string)
                .unwrap_or_else(|| short_from_name(&hold.key));
            canvas.draw_badge(cx, cy, &lbl, ACCENT_ACTIVE);
        }

        for swipe in &prof.swipe {
            let x1 = (swipe.x1 * fw).round() as i32;
            let y1 = (swipe.y1 * fh).round() as i32;
            let x2 = (swipe.x2 * fw).round() as i32;
            let y2 = (swipe.y2 * fh).round() as i32;
            canvas.draw_line(x1, y1, x2, y2, ACCENT_NORMAL);
            canvas.fill_circle(x2, y2, 4, ACCENT_NORMAL);
            let lbl = swipe
                .label
                .as_deref()
                .map(str::to_string)
                .unwrap_or_else(|| short_from_name(&swipe.key));
            canvas.draw_badge(x1, y1, &lbl, ACCENT_NORMAL);
        }

        if let Some(ml) = &prof.mouse_look {
            let ax = (ml.anchor_x * fw).round() as i32;
            let ay = (ml.anchor_y * fh).round() as i32;
            let r = (ml.recenter_radius * fw.min(fh)).round().max(28.0) as i32;
            canvas.stroke_circle(ax, ay, r, 1, LOOK_RING);
            canvas.draw_line(ax - 8, ay, ax + 8, ay, LOOK_RING);
            canvas.draw_line(ax, ay - 8, ax, ay + 8, LOOK_RING);
            let tag = if state.mouse_look_locked {
                format!("LOOK* ({})", short_from_name(&ml.toggle_key))
            } else {
                format!("LOOK ({})", short_from_name(&ml.toggle_key))
            };
            canvas.draw_badge(ax, ay - 22, &tag, LOOK_RING);

            if let Some([fx, fy]) = ml.fire_pos {
                canvas.draw_badge(
                    (fx * fw).round() as i32,
                    (fy * fh).round() as i32,
                    "LMB",
                    LOOK_RING,
                );
            }
            if let Some([bx, by]) = ml.aim_pos {
                canvas.draw_badge(
                    (bx * fw).round() as i32,
                    (by * fh).round() as i32,
                    "RMB",
                    LOOK_RING,
                );
            }
        }
    }

    // 2. Top status bar pill.
    if state.hud_visible || state.picker_active {
        let mode_label = match state.display_mode {
            DisplayMode::Normal => "NORMAL",
            DisplayMode::Desktop => "DESKTOP",
        };
        let mode_color = match state.display_mode {
            DisplayMode::Normal => ACCENT_NORMAL,
            DisplayMode::Desktop => ACCENT_DESKTOP,
        };
        let map_status = if state.display_mode == DisplayMode::Desktop {
            "KB/M PASSTHROUGH".to_string()
        } else if state.keymap_enabled {
            match &state.profile_name {
                Some(name) => format!("MAP:ON ({name})"),
                None => "MAP:ON".to_string(),
            }
        } else {
            "MAP:OFF".to_string()
        };

        let mut extra = String::new();
        if state.mouse_look_locked {
            extra.push_str(" | LOOK:LOCKED (ESC)");
        }
        if state.picker_active {
            extra.push_str(" | PICKER (CLICK=COPY, ESC=EXIT)");
        }
        let info = format!(" {map_status}{extra} | C-S-M:Mode C-S-K:Map C-S-H:HUD C-S-P:Pick");

        let mode_w = HudCanvas::measure_text(mode_label, FontWeight::Bold, RasterHeight::Size16);
        let info_w = HudCanvas::measure_text(&info, FontWeight::Regular, RasterHeight::Size16);
        let pill_w = (mode_w + info_w + 28).min(i32::try_from(width).unwrap_or(800) - 16);
        let pill_h = 26;
        let x0 = 10;
        let y0 = 10;

        canvas.fill_rect(x0, y0, pill_w, pill_h, BG_PILL);
        canvas.stroke_rect(x0, y0, pill_w, pill_h, BORDER_SUBTLE);
        canvas.fill_rect(x0 + 2, y0 + 2, mode_w + 12, pill_h - 4, mode_color);
        canvas.draw_text(
            x0 + 8,
            y0 + 5,
            mode_label,
            FontWeight::Bold,
            RasterHeight::Size16,
            Color::rgba(10, 14, 20, 255),
        );
        canvas.draw_text(
            x0 + mode_w + 18,
            y0 + 5,
            &info,
            FontWeight::Regular,
            RasterHeight::Size16,
            TEXT_MUTED,
        );
    }

    // 3. Coordinate picker crosshair + live normalized readout.
    if state.picker_active {
        let cx = (state.cursor_norm.0 * fw).round() as i32;
        let cy = (state.cursor_norm.1 * fh).round() as i32;
        let iw = i32::try_from(width).unwrap_or(0);
        let ih = i32::try_from(height).unwrap_or(0);

        canvas.draw_line(0, cy, iw - 1, cy, Color::rgba(244, 114, 182, 160));
        canvas.draw_line(cx, 0, cx, ih - 1, Color::rgba(244, 114, 182, 160));
        canvas.stroke_circle(cx, cy, 10, 2, ACCENT_PICKER);

        let readout = if let Some((lx, ly)) = state.last_picked {
            format!(
                "x={:.4} y={:.4}  (copied: {:.4}, {:.4})",
                state.cursor_norm.0, state.cursor_norm.1, lx, ly
            )
        } else {
            format!("x={:.4} y={:.4}", state.cursor_norm.0, state.cursor_norm.1)
        };
        let rw = HudCanvas::measure_text(&readout, FontWeight::Bold, RasterHeight::Size16) + 16;
        let rh = 24;
        let tx = if cx + 16 + rw < iw {
            cx + 16
        } else {
            (cx - 16 - rw).max(8)
        };
        let ty = if cy + 16 + rh < ih {
            cy + 16
        } else {
            (cy - 16 - rh).max(40)
        };
        canvas.fill_rect(tx, ty, rw, rh, BG_PILL);
        canvas.stroke_rect(tx, ty, rw, rh, ACCENT_PICKER);
        canvas.draw_text(
            tx + 8,
            ty + 4,
            &readout,
            FontWeight::Bold,
            RasterHeight::Size16,
            TEXT_MAIN,
        );
    }

    canvas
}

fn short_from_name(name: &str) -> String {
    parse_key_name(name)
        .map(key_short_label)
        .unwrap_or_else(|| name.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus_client::encode_rgba_png;

    #[test]
    fn render_hud_draws_visible_pixels_and_encodes_png() {
        let profile = TouchProfile::default_fps_profile();
        let state = HudState {
            display_mode: DisplayMode::Normal,
            keymap_enabled: true,
            hud_visible: true,
            mouse_look_locked: false,
            picker_active: true,
            cursor_norm: (0.42, 0.63),
            last_picked: Some((0.25, 0.75)),
            profile_name: Some(profile.name.clone()),
        };

        let canvas = render_hud(640, 360, &state, Some(&profile));
        let non_transparent = canvas
            .as_argb_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 0)
            .count();
        assert!(non_transparent > 1500, "expected visible HUD pixels");

        let png = encode_rgba_png(640, 360, &canvas.to_rgba_bytes()).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn hidden_hud_and_inactive_picker_produces_empty_overlay() {
        let state = HudState {
            display_mode: DisplayMode::Normal,
            keymap_enabled: false,
            hud_visible: false,
            mouse_look_locked: false,
            picker_active: false,
            cursor_norm: (0.5, 0.5),
            last_picked: None,
            profile_name: None,
        };
        let canvas = render_hud(320, 200, &state, None);
        assert!(canvas.as_argb_bytes().iter().all(|&b| b == 0));
    }
}
