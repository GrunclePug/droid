//! ADB integration for Android guest automation, app management, and Desktop Mode switching.

use std::path::Path;
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::DisplayMode;

/// Thin wrapper around the host `adb` binary targeting one VM instance (`127.0.0.1:<port>`).
#[derive(Debug, Clone)]
pub struct AdbClient {
    serial: String,
    adb_bin: String,
}

impl AdbClient {
    /// Create a client targeting `127.0.0.1:<port>`.
    pub fn new(adb_port: u16) -> Self {
        Self {
            serial: format!("127.0.0.1:{adb_port}"),
            adb_bin: String::from("adb"),
        }
    }

    /// Return the ADB device serial (`127.0.0.1:<port>`).
    pub fn serial(&self) -> &str {
        &self.serial
    }

    /// Attempt `adb connect <serial>`.
    pub fn connect(&self) -> Result<()> {
        let _ = Command::new(&self.adb_bin)
            .args(["connect", &self.serial])
            .output()
            .context("run adb connect")?;
        Ok(())
    }

    /// Disconnect `<serial>` from the ADB server (best-effort).
    pub fn disconnect(&self) {
        let _ = Command::new(&self.adb_bin)
            .args(["disconnect", &self.serial])
            .output();
    }

    /// Wait until `sys.boot_completed` reports `1`, up to `timeout`.
    pub fn wait_boot_completed(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let _ = self.connect();
            if let Ok(out) = self.shell(&["getprop", "sys.boot_completed"])
                && out.trim() == "1"
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out waiting for Android guest {} to reach sys.boot_completed=1",
                    self.serial
                );
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    /// Run an `adb -s <serial> shell ...` command and return stdout as UTF-8.
    pub fn shell(&self, args: &[&str]) -> Result<String> {
        let _ = self.connect();
        let mut cmd = Command::new(&self.adb_bin);
        cmd.args(["-s", &self.serial, "shell"]);
        cmd.args(args);
        let out = run_checked(cmd, "adb shell")?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Capture a PNG screenshot directly from Android via `adb exec-out screencap -p`.
    pub fn screencap_png(&self) -> Result<Vec<u8>> {
        let _ = self.connect();
        let mut cmd = Command::new(&self.adb_bin);
        cmd.args(["-s", &self.serial, "exec-out", "screencap", "-p"]);
        let out = run_checked(cmd, "adb exec-out screencap -p")?;
        if !out.stdout.starts_with(b"\x89PNG\r\n\x1a\n") {
            bail!(
                "adb screencap did not return valid PNG data ({} bytes)",
                out.stdout.len()
            );
        }
        Ok(out.stdout)
    }

    /// Dump the current Android UI accessibility hierarchy XML via `uiautomator`.
    pub fn ui_tree_xml(&self) -> Result<String> {
        let raw = self.shell(&["uiautomator", "dump", "/dev/tty"])?;
        if let Some(start) = raw.find("<?xml") {
            let trimmed = &raw[start..];
            if let Some(end) = trimmed.rfind("</hierarchy>") {
                return Ok(trimmed[..end + "</hierarchy>".len()].to_string());
            }
            return Ok(trimmed.trim().to_string());
        }
        // Fallback path when /dev/tty fails on older builds.
        let _ = self.shell(&["uiautomator", "dump", "/data/local/tmp/droid-ui.xml"])?;
        let xml = self.shell(&["cat", "/data/local/tmp/droid-ui.xml"])?;
        Ok(xml)
    }

    /// Install an APK onto the guest (`adb install -r <apk>`).
    pub fn apk_install(&self, apk_path: &Path) -> Result<String> {
        if !apk_path.is_file() {
            bail!("APK file does not exist: {}", apk_path.display());
        }
        let _ = self.connect();
        let mut cmd = Command::new(&self.adb_bin);
        cmd.args(["-s", &self.serial, "install", "-r"]);
        cmd.arg(apk_path);
        let out = run_checked(cmd, "adb install")?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Launch a package (optionally a specific activity and/or freeform window mode).
    pub fn launch(&self, package: &str, activity: Option<&str>, freeform: bool) -> Result<String> {
        if let Some(act) = activity {
            let component = if act.contains('/') {
                act.to_string()
            } else {
                format!("{package}/{act}")
            };
            let mut args = vec!["am", "start", "-n", &component];
            if freeform {
                args.extend(["--windowingMode", "5"]);
            }
            return self.shell(&args);
        }
        if freeform {
            let resolved = self.shell(&[
                "cmd",
                "package",
                "resolve-activity",
                "--brief",
                "-c",
                "android.intent.category.LAUNCHER",
                package,
            ])?;
            if let Some(component) = resolved
                .lines()
                .map(str::trim)
                .rev()
                .find(|line| line.contains('/'))
            {
                return self.shell(&["am", "start", "-n", component, "--windowingMode", "5"]);
            }
        }
        self.shell(&[
            "monkey",
            "-p",
            package,
            "-c",
            "android.intent.category.LAUNCHER",
            "1",
        ])
    }

    /// Fetch recent Android `logcat` lines.
    pub fn logcat(&self, lines: u32, filter: Option<&str>) -> Result<String> {
        let count = lines.to_string();
        let mut args = vec!["logcat", "-d", "-t", &count];
        if let Some(spec) = filter {
            args.push(spec);
        }
        self.shell(&args)
    }

    /// Inject a tap via ADB input (fallback when D-Bus console is unavailable).
    pub fn input_tap(&self, x: i32, y: i32) -> Result<()> {
        let xs = x.to_string();
        let ys = y.to_string();
        let _ = self.shell(&["input", "tap", &xs, &ys])?;
        Ok(())
    }

    /// Inject a swipe via ADB input.
    pub fn input_swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: u32) -> Result<()> {
        let a = x1.to_string();
        let b = y1.to_string();
        let c = x2.to_string();
        let d = y2.to_string();
        let e = duration_ms.to_string();
        let _ = self.shell(&["input", "swipe", &a, &b, &c, &d, &e])?;
        Ok(())
    }

    /// Type text into the focused Android field.
    pub fn input_text(&self, text: &str) -> Result<()> {
        let escaped = escape_adb_input_text(text);
        let _ = self.shell(&["input", "text", &escaped])?;
        Ok(())
    }

    /// Send an Android keyevent (name like `KEYCODE_HOME` / `HOME` or numeric code).
    pub fn input_keyevent(&self, key: &str) -> Result<()> {
        let _ = self.shell(&["input", "keyevent", key])?;
        Ok(())
    }

    /// Apply live Normal <-> Desktop Mode settings inside the running Android VM without rebooting.
    ///
    /// Validated in Phase 0: toggles Android freeform multi-window flags, density (`normal_dpi` vs
    /// `desktop_dpi`), and Bliss OS desktop dock/taskbar (`cu.axel.smartdock` / `com.farmerbb.taskbar`)
    /// in place on `Display 0`.
    pub fn apply_display_mode(
        &self,
        mode: DisplayMode,
        normal_dpi: u32,
        desktop_dpi: u32,
    ) -> Result<()> {
        let script = build_mode_switch_script(mode, normal_dpi, desktop_dpi);
        let _ = self.shell(&[&script])?;
        Ok(())
    }
}

/// Build the guest shell script for live Normal <-> Desktop switching.
pub fn build_mode_switch_script(mode: DisplayMode, normal_dpi: u32, desktop_dpi: u32) -> String {
    match mode {
        DisplayMode::Desktop => format!(
            "settings put global enable_freeform_support 1; \
             settings put global force_resizable_activities 1; \
             settings put global enable_non_resizable_multi_window 1; \
             wm density {desktop_dpi}; \
             if pm list packages | grep -q '^package:cu.axel.smartdock$'; then \
               monkey -p cu.axel.smartdock -c android.intent.category.LAUNCHER 1 >/dev/null 2>&1 || true; \
             elif pm list packages | grep -q '^package:com.farmerbb.taskbar$'; then \
               monkey -p com.farmerbb.taskbar -c android.intent.category.LAUNCHER 1 >/dev/null 2>&1 || true; \
             fi"
        ),
        DisplayMode::Normal => format!(
            "settings put global enable_freeform_support 0; \
             wm density {normal_dpi}; \
             am force-stop cu.axel.smartdock >/dev/null 2>&1 || true; \
             am force-stop com.farmerbb.taskbar >/dev/null 2>&1 || true"
        ),
    }
}

/// Escape ASCII text for `adb shell input text`.
pub fn escape_adb_input_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            ' ' => out.push_str("%s"),
            '\\' | '"' | '\'' | '`' | '$' | '&' | '|' | ';' | '(' | ')' | '<' | '>' | '*' | '?'
            | '[' | ']' | '{' | '}' | '~' | '#' | '!' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn run_checked(mut cmd: Command, label: &str) -> Result<Output> {
    let out = cmd.output().with_context(|| format!("execute {label}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        bail!(
            "{label} failed (status {}): {} {}",
            out.status,
            stderr.trim(),
            stdout.trim()
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_adb_shell_text() {
        assert_eq!(escape_adb_input_text("hello world"), "hello%sworld");
        assert_eq!(escape_adb_input_text("a&b$c"), "a\\&b\\$c");
    }

    #[test]
    fn mode_switch_scripts_set_expected_dpi_and_flags() {
        let desktop = build_mode_switch_script(DisplayMode::Desktop, 240, 160);
        assert!(desktop.contains("enable_freeform_support 1"));
        assert!(desktop.contains("wm density 160"));
        assert!(desktop.contains("cu.axel.smartdock"));

        let normal = build_mode_switch_script(DisplayMode::Normal, 240, 160);
        assert!(normal.contains("enable_freeform_support 0"));
        assert!(normal.contains("wm density 240"));
    }
}
