//! Integration tests for `droid` touch-mapper replay, HUD rendering, IPC, and CLI.

use std::process::Command;

use droid::config::DisplayMode;
use droid::dbus_client::encode_rgba_png;
use droid::hud::render_hud;
use droid::input::{GuestAction, HostEvent, InputEngine, TouchKind};
use droid::keymap::{MouseButton, TouchProfile};
use tempfile::TempDir;

#[test]
fn multi_finger_gaming_replay_is_deterministic_and_releases_all_slots() {
    let profile = TouchProfile::default_fps_profile();
    let run_once = || {
        let mut engine = InputEngine::new(1920, 1080, DisplayMode::Normal);
        let _ = engine.load_profile(&profile);
        let _ = engine.set_keymap_enabled(true);

        let events = [
            // Hold W + D (diagonal movement on slot 0)
            HostEvent::Key {
                evdev: 17,
                pressed: true,
            },
            HostEvent::Key {
                evdev: 32,
                pressed: true,
            },
            // Tap Space (jump on slot 1) while moving
            HostEvent::Key {
                evdev: 57,
                pressed: true,
            },
            // Hold E (interact on slot 2)
            HostEvent::Key {
                evdev: 18,
                pressed: true,
            },
            // Lock mouse-look (F8 = evdev 66)
            HostEvent::Key {
                evdev: 66,
                pressed: true,
            },
            HostEvent::Key {
                evdev: 66,
                pressed: false,
            },
            // Pan camera smoothly and trigger automatic recenter
            HostEvent::PointerRel {
                dx: 120.0,
                dy: -20.0,
            },
            HostEvent::PointerRel {
                dx: 260.0,
                dy: 10.0,
            },
            // Fire button while locked (LMB -> fire_pos touch)
            HostEvent::PointerButton {
                button: MouseButton::Left,
                pressed: true,
            },
            // Advance 50ms -> finishes Space tap
            HostEvent::Tick { dt_ms: 50 },
            // Release fire + lose focus -> must release every remaining finger cleanly
            HostEvent::PointerButton {
                button: MouseButton::Left,
                pressed: false,
            },
            HostEvent::FocusLost,
        ];

        let mut log = Vec::new();
        for ev in events {
            log.extend(engine.handle_event(ev));
        }
        log
    };

    let first = run_once();
    let second = run_once();
    assert_eq!(first, second, "input state machine must be deterministic");

    // Verify every Begin has a matching End by the time FocusLost finishes.
    let begins = first
        .iter()
        .filter(|a| {
            matches!(
                a,
                GuestAction::Touch {
                    kind: TouchKind::Begin,
                    ..
                }
            )
        })
        .count();
    let ends = first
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
    assert!(
        begins >= 5,
        "expected multi-finger + recenter begins, got {begins}"
    );
    assert_eq!(
        begins, ends,
        "no touch slots may remain stuck after FocusLost"
    );
}

#[test]
fn hud_overlay_renders_distinct_normal_and_desktop_banners() {
    let profile = TouchProfile::default_fps_profile();
    let mut engine = InputEngine::new(960, 540, DisplayMode::Normal);
    let _ = engine.load_profile(&profile);
    let _ = engine.set_keymap_enabled(true);

    let normal_canvas = render_hud(960, 540, &engine.hud_state(), Some(&profile));
    let normal_png = encode_rgba_png(960, 540, &normal_canvas.to_rgba_bytes()).unwrap();
    assert!(normal_png.starts_with(b"\x89PNG\r\n\x1a\n"));

    let _ = engine.handle_event(HostEvent::SetDisplayMode(DisplayMode::Desktop));
    let desktop_canvas = render_hud(960, 540, &engine.hud_state(), Some(&profile));
    assert_ne!(
        normal_canvas.as_argb_bytes(),
        desktop_canvas.as_argb_bytes(),
        "Desktop mode HUD must differ visually from Normal mode keymap HUD"
    );
}

#[test]
fn cli_smoke_version_guide_list_and_profile_init() {
    let bin = env!("CARGO_BIN_EXE_droid");
    let tmp = TempDir::new().unwrap();

    let ver = Command::new(bin).arg("--version").output().unwrap();
    assert!(ver.status.success());
    let ver_str = String::from_utf8_lossy(&ver.stdout);
    assert!(
        ver_str.contains(env!("CARGO_PKG_VERSION")),
        "unexpected version: {ver_str}"
    );

    // Bare `droid` with no configured instances exits 0 cleanly with quickstart/guide output.
    let bare = Command::new(bin)
        .args(["--root", tmp.path().to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(bare.status.success());
    let bare_json: serde_json::Value = serde_json::from_slice(&bare.stdout).unwrap();
    assert_eq!(bare_json["ok"], true);
    assert_eq!(bare_json["instances"].as_array().unwrap().len(), 0);

    let guide = Command::new(bin)
        .args([
            "--root",
            tmp.path().to_str().unwrap(),
            "install",
            "--guide",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(guide.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&guide.stdout).unwrap();
    assert_eq!(parsed["ok"], true);
    assert!(parsed["guide"].as_str().unwrap().contains("Bliss-v16.9.7"));

    let list = Command::new(bin)
        .args(["--root", tmp.path().to_str().unwrap(), "list", "--json"])
        .output()
        .unwrap();
    assert!(list.status.success());
    let list_json: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list_json["ok"], true);
    assert_eq!(list_json["instances"].as_array().unwrap().len(), 0);

    let prof = Command::new(bin)
        .args([
            "--root",
            tmp.path().to_str().unwrap(),
            "profile-init",
            "arena",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(prof.status.success());
    let prof_json: serde_json::Value = serde_json::from_slice(&prof.stdout).unwrap();
    let prof_path = std::path::PathBuf::from(prof_json["path"].as_str().unwrap());
    let loaded = TouchProfile::load(&prof_path).unwrap();
    assert_eq!(loaded.name, "arena");
}
