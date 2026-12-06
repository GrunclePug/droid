//! Virtual machine backend trait and shared lifecycle types.

pub mod qemu;

use std::path::Path;
use std::process::Child;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::InstanceConfig;
use crate::paths::AppPaths;

/// Runtime options passed when booting a VM instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StartOptions {
    /// Run headlessly without audio output to the host.
    pub headless: bool,
    /// Disable host audio even when attached.
    pub no_audio: bool,
}

/// Metadata for a single VM disk snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotInfo {
    /// Snapshot ID reported by the disk image tool.
    pub id: String,
    /// User-assigned snapshot tag name.
    pub name: String,
    /// Size string reported by the backend (e.g. `128 MiB`).
    pub size: String,
    /// Creation timestamp string.
    pub date: String,
}

/// Handle owning a running VM process and any backend helper processes (e.g. private `dbus-daemon`).
pub struct RunningVm {
    /// Primary hypervisor child process.
    pub vm_child: Child,
    /// Optional helper process (such as per-instance `dbus-daemon`).
    pub dbus_child: Option<Child>,
    /// D-Bus connection address (`unix:path=...`).
    pub dbus_addr: String,
    /// QEMU process ID.
    pub qemu_pid: u32,
}

impl RunningVm {
    /// Return whether the hypervisor child is still running.
    pub fn is_running(&mut self) -> bool {
        matches!(self.vm_child.try_wait(), Ok(None))
    }

    /// Terminate the VM and helper processes cleanly.
    pub fn stop(&mut self) {
        let _ = self.vm_child.kill();
        let _ = self.vm_child.wait();
        if let Some(dbus) = self.dbus_child.as_mut() {
            let _ = dbus.kill();
            let _ = dbus.wait();
        }
    }
}

impl Drop for RunningVm {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Abstraction over the Android VM hypervisor backend.
///
/// Primary implementation is [`qemu::QemuBackend`]; keeping this trait small preserves
/// `crosvm` + `gfxstream` or headless Android Emulator as a drop-in escape hatch.
pub trait Backend {
    /// Human-readable backend identifier (e.g. `"qemu"`).
    fn name(&self) -> &'static str;

    /// Spawn the VM for `config` with the given runtime `options`.
    fn spawn(
        &self,
        paths: &AppPaths,
        config: &InstanceConfig,
        options: StartOptions,
    ) -> Result<RunningVm>;

    /// Create a named snapshot of `disk_path`.
    fn snapshot_save(&self, disk_path: &Path, tag: &str) -> Result<()>;

    /// Restore a named snapshot on `disk_path` (VM must be stopped).
    fn snapshot_restore(&self, disk_path: &Path, tag: &str) -> Result<()>;

    /// List snapshots present on `disk_path`.
    fn snapshot_list(&self, disk_path: &Path) -> Result<Vec<SnapshotInfo>>;
}
