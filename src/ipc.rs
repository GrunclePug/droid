//! Per-instance Unix control socket JSON-line IPC protocol.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{DisplayMode, GpuMode};

/// Request sent from the `droid` CLI or viewer to a running instance supervisor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcRequest {
    /// Query live instance status.
    Status,
    /// Stop the running VM and supervisor cleanly.
    Stop,
    /// Capture a PNG screenshot (returned as file path written to `output` or inline base64).
    Screenshot {
        /// Destination file path on host (if omitted, supervisor writes to a temp path and returns it).
        output: Option<String>,
    },
    /// Dump Android accessibility UI hierarchy XML via ADB `uiautomator`.
    UiTree,
    /// Tap at pixel coordinates `(x, y)` (or normalized `0.0..=1.0` when `normalized = true`).
    Tap {
        /// Horizontal coordinate.
        x: f64,
        /// Vertical coordinate.
        y: f64,
        /// Treat coordinates as normalized `[0.0, 1.0]` relative to display dimensions.
        #[serde(default)]
        normalized: bool,
    },
    /// Swipe from `(x1, y1)` to `(x2, y2)` over `duration_ms`.
    Swipe {
        /// Start X coordinate.
        x1: f64,
        /// Start Y coordinate.
        y1: f64,
        /// End X coordinate.
        x2: f64,
        /// End Y coordinate.
        y2: f64,
        /// Duration in milliseconds.
        duration_ms: u32,
        /// Treat coordinates as normalized `[0.0, 1.0]`.
        #[serde(default)]
        normalized: bool,
    },
    /// Type UTF-8 text into the guest.
    TypeText {
        /// Text string to enter.
        text: String,
    },
    /// Send a named or numeric key to the guest.
    Key {
        /// Key name (e.g. `KEYCODE_HOME`, `back`, `enter`, or evdev/Android key name).
        key: String,
    },
    /// Query or switch live Normal <-> Desktop mode.
    Mode {
        /// Target mode (`None` queries current mode, `Some` switches live).
        set: Option<DisplayMode>,
        /// Toggle between Normal and Desktop when `true`.
        #[serde(default)]
        toggle: bool,
    },
    /// Install an APK into the guest via ADB.
    ApkInstall {
        /// Host path to `.apk` file.
        path: String,
    },
    /// Launch an installed Android app package.
    Launch {
        /// Android package name.
        package: String,
        /// Optional explicit activity name.
        activity: Option<String>,
        /// Force freeform window mode (defaults to true in Desktop Mode).
        freeform: Option<bool>,
    },
    /// Fetch recent `logcat` lines from the guest.
    Logcat {
        /// Maximum number of lines to return.
        lines: u32,
        /// Optional `logcat` filter spec.
        filter: Option<String>,
    },
}

/// Live instance status payload returned by `IpcRequest::Status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveStatus {
    /// Instance name.
    pub name: String,
    /// Supervisor PID.
    pub supervisor_pid: u32,
    /// QEMU PID.
    pub qemu_pid: u32,
    /// Whether the instance was started headless.
    pub headless: bool,
    /// Active display mode.
    pub mode: DisplayMode,
    /// Active GPU mode.
    pub gpu: GpuMode,
    /// Display width in pixels.
    pub width: u32,
    /// Display height in pixels.
    pub height: u32,
    /// Private D-Bus socket address (`unix:path=...`).
    pub dbus_addr: String,
    /// ADB target serial (`127.0.0.1:<port>`).
    pub adb_serial: String,
    /// Whether a scanout frame has been received by the supervisor listener.
    pub has_scanout: bool,
}

/// Structured response payload from the instance supervisor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcPayload {
    /// Simple acknowledgement message.
    Ack {
        /// Human-readable status message.
        message: String,
    },
    /// Instance status snapshot.
    Status(LiveStatus),
    /// Screenshot saved to disk.
    Screenshot {
        /// Output PNG path.
        path: String,
        /// Image width in pixels.
        width: u32,
        /// Image height in pixels.
        height: u32,
        /// Source of screenshot (`scanout` or `adb`).
        source: String,
    },
    /// Android UI hierarchy XML.
    UiTree {
        /// Raw XML output from `uiautomator`.
        xml: String,
    },
    /// Active display mode.
    Mode {
        /// Current mode after request.
        mode: DisplayMode,
    },
    /// Text output from an ADB operation (`apk install`, `launch`, `logcat`).
    Text {
        /// Command output text.
        output: String,
    },
}

/// Envelope returned over the Unix control socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcResponse {
    /// `true` on success, `false` on error.
    pub ok: bool,
    /// Structured result on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<IpcPayload>,
    /// Error message when `ok == false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl IpcResponse {
    /// Construct a successful response.
    pub const fn ok(data: IpcPayload) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    /// Construct an error response.
    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(msg.into()),
        }
    }
}

/// Send one request over the Unix control socket and decode the response.
pub fn send_request(socket_path: &Path, request: &IpcRequest) -> Result<IpcResponse> {
    let mut stream = UnixStream::connect(socket_path).with_context(|| {
        format!(
            "connect to instance control socket {} (is the instance running?)",
            socket_path.display()
        )
    })?;
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .context("set IPC read timeout")?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .context("set IPC write timeout")?;

    let mut line = serde_json::to_string(request).context("encode IPC request")?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .context("write IPC request")?;
    stream.flush().context("flush IPC request")?;

    let mut reader = BufReader::new(stream);
    let mut reply_line = String::new();
    let n = reader
        .read_line(&mut reply_line)
        .context("read IPC response")?;
    if n == 0 {
        bail!("instance control socket closed without a response");
    }
    let resp: IpcResponse =
        serde_json::from_str(&reply_line).context("decode IPC JSON response")?;
    Ok(resp)
}

/// Read one newline-delimited `IpcRequest` from a connected client stream.
pub fn read_request(stream: &UnixStream) -> Result<IpcRequest> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .context("read client IPC request")?;
    if n == 0 {
        bail!("client disconnected before sending request");
    }
    serde_json::from_str(&line).context("parse client IPC request JSON")
}

/// Write one newline-delimited `IpcResponse` to a connected client stream.
pub fn write_response(stream: &mut UnixStream, resp: &IpcResponse) -> Result<()> {
    let mut line = serde_json::to_string(resp).context("serialize IPC response")?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .context("write IPC response")?;
    stream.flush().context("flush IPC response")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::thread;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn roundtrip_ipc_requests() {
        let requests = [
            IpcRequest::Status,
            IpcRequest::Stop,
            IpcRequest::Tap {
                x: 0.5,
                y: 0.25,
                normalized: true,
            },
            IpcRequest::Swipe {
                x1: 100.0,
                y1: 200.0,
                x2: 500.0,
                y2: 200.0,
                duration_ms: 250,
                normalized: false,
            },
            IpcRequest::Mode {
                set: Some(DisplayMode::Desktop),
                toggle: false,
            },
            IpcRequest::Launch {
                package: "com.android.settings".to_string(),
                activity: None,
                freeform: Some(true),
            },
        ];
        for req in requests {
            let json = serde_json::to_string(&req).unwrap();
            let decoded: IpcRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(req, decoded);
        }
    }

    #[test]
    fn unix_socket_client_server_roundtrip() {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("control.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let req = read_request(&stream).unwrap();
            assert_eq!(
                req,
                IpcRequest::Mode {
                    set: Some(DisplayMode::Desktop),
                    toggle: false,
                }
            );
            write_response(
                &mut stream,
                &IpcResponse::ok(IpcPayload::Mode {
                    mode: DisplayMode::Desktop,
                }),
            )
            .unwrap();
        });

        let resp = send_request(
            &sock,
            &IpcRequest::Mode {
                set: Some(DisplayMode::Desktop),
                toggle: false,
            },
        )
        .unwrap();
        assert!(resp.ok);
        assert_eq!(
            resp.data,
            Some(IpcPayload::Mode {
                mode: DisplayMode::Desktop
            })
        );
        server.join().unwrap();
    }
}
