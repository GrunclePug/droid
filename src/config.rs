//! Instance configuration, display/GPU modes, and TOML persistence.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::paths::{validate_name, write_atomic};

/// Graphics acceleration mode for the virtual GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum GpuMode {
    /// VirtIO-GPU with Venus Vulkan + VirGL (`blob=on,hostmem=4G,venus=on`, `GRALLOC=minigbm_gbm_mesa`).
    #[default]
    Venus,
    /// VirtIO-GPU OpenGL via VirGL (`GRALLOC=minigbm_arcvm`).
    Virgl,
    /// Software framebuffer (`virtio-vga`, `-display dbus,gl=off`) for headless/no-GPU tests.
    Software,
}

impl GpuMode {
    /// Return whether QEMU should enable OpenGL/DMA-BUF on `-display dbus`.
    pub const fn uses_gl(self) -> bool {
        matches!(self, Self::Venus | Self::Virgl)
    }
}

impl fmt::Display for GpuMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Venus => f.write_str("venus"),
            Self::Virgl => f.write_str("virgl"),
            Self::Software => f.write_str("software"),
        }
    }
}

impl FromStr for GpuMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "venus" => Ok(Self::Venus),
            "virgl" => Ok(Self::Virgl),
            "software" | "sw" => Ok(Self::Software),
            other => bail!("unknown gpu mode {other:?} (expected venus, virgl, or software)"),
        }
    }
}

/// Active Android presentation & input mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DisplayMode {
    /// Standard fullscreen Android experience with optional touch-mapper overlay.
    #[default]
    Normal,
    /// Desktop Mode with taskbar/freeform windows and full passthrough KB/M.
    Desktop,
}

impl DisplayMode {
    /// Toggle between Normal and Desktop modes.
    pub const fn toggled(self) -> Self {
        match self {
            Self::Normal => Self::Desktop,
            Self::Desktop => Self::Normal,
        }
    }
}

impl fmt::Display for DisplayMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Normal => f.write_str("normal"),
            Self::Desktop => f.write_str("desktop"),
        }
    }
}

impl FromStr for DisplayMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "normal" | "mobile" | "game" => Ok(Self::Normal),
            "desktop" | "dex" => Ok(Self::Desktop),
            other => bail!("unknown display mode {other:?} (expected normal or desktop)"),
        }
    }
}

/// How the guest image is booted by QEMU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BootConfig {
    /// Direct Linux kernel + initrd boot extracted from a Bliss OS / Android-x86 ISO.
    BlissDirect {
        /// Path to the extracted kernel image.
        kernel: PathBuf,
        /// Path to the extracted `initrd.img`.
        initrd: PathBuf,
        /// Path to the read-only Bliss OS ISO containing `system.efs`/`system.sfs`.
        iso: PathBuf,
        /// Path to the persistent ext4 `data.qcow2` disk image.
        data_disk: PathBuf,
        /// Extra kernel command-line parameters appended after `droid` defaults.
        #[serde(default)]
        extra_cmdline: Vec<String>,
    },
    /// Generic UEFI OVMF boot from a BYO Android x86_64 QCOW2/raw disk image.
    UefiDisk {
        /// Primary guest disk image (QCOW2 or raw).
        disk: PathBuf,
        /// Optional installer/live ISO attached as CD-ROM.
        #[serde(default)]
        iso: Option<PathBuf>,
        /// Path to per-instance writable `OVMF_VARS.fd`.
        ovmf_vars: PathBuf,
    },
}

/// Persistent configuration stored at `<data_dir>/instances/<name>/instance.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceConfig {
    /// Unique instance name.
    pub name: String,
    /// Number of virtual CPU cores.
    pub cpus: u32,
    /// Guest RAM in MiB.
    pub memory_mib: u32,
    /// Virtual display width in pixels.
    pub width: u32,
    /// Virtual display height in pixels.
    pub height: u32,
    /// Normal-mode Android logical density (DPI).
    pub normal_dpi: u32,
    /// Desktop-mode Android logical density (DPI).
    pub desktop_dpi: u32,
    /// Host TCP port on `127.0.0.1` forwarded to guest ADB port 5555.
    pub adb_port: u16,
    /// GPU acceleration mode.
    pub gpu: GpuMode,
    /// Optional DRM render node path (default `/dev/dri/renderD128`).
    #[serde(default = "default_render_node")]
    pub render_node: PathBuf,
    /// VirtIO-GPU host memory window in MiB (used for `venus` blob buffers).
    #[serde(default = "default_hostmem_mib")]
    pub hostmem_mib: u32,
    /// Enable PipeWire audio when attached/not headless.
    #[serde(default = "default_true")]
    pub audio: bool,
    /// Default display mode on start.
    #[serde(default)]
    pub default_mode: DisplayMode,
    /// Optional default touch-mapper profile name or path.
    #[serde(default)]
    pub profile: Option<String>,
    /// Boot source configuration.
    pub boot: BootConfig,
}

fn default_render_node() -> PathBuf {
    PathBuf::from("/dev/dri/renderD128")
}

const fn default_hostmem_mib() -> u32 {
    4096
}

const fn default_true() -> bool {
    true
}

impl InstanceConfig {
    /// Validate all fields before saving or spawning a VM.
    pub fn validate(&self) -> Result<()> {
        validate_name("instance", &self.name)?;
        if self.cpus == 0 || self.cpus > 128 {
            bail!("cpus must be in 1..=128 (got {})", self.cpus);
        }
        if self.memory_mib < 1024 || self.memory_mib > 262_144 {
            bail!(
                "memory_mib must be in 1024..=262144 (got {})",
                self.memory_mib
            );
        }
        if self.width < 320 || self.height < 240 || self.width > 7680 || self.height > 4320 {
            bail!(
                "resolution {}x{} out of supported range (320x240..=7680x4320)",
                self.width,
                self.height
            );
        }
        if self.normal_dpi < 80 || self.normal_dpi > 640 {
            bail!("normal_dpi must be in 80..=640 (got {})", self.normal_dpi);
        }
        if self.desktop_dpi < 80 || self.desktop_dpi > 640 {
            bail!("desktop_dpi must be in 80..=640 (got {})", self.desktop_dpi);
        }
        if self.adb_port < 1024 {
            bail!("adb_port must be >= 1024 (got {})", self.adb_port);
        }
        if self.gpu == GpuMode::Venus && self.hostmem_mib < 512 {
            bail!(
                "hostmem_mib must be >= 512 for venus GPU mode (got {})",
                self.hostmem_mib
            );
        }
        Ok(())
    }

    /// Return the primary QCOW2 disk path used for snapshots.
    pub fn snapshot_disk(&self) -> &Path {
        match &self.boot {
            BootConfig::BlissDirect { data_disk, .. } => data_disk.as_path(),
            BootConfig::UefiDisk { disk, .. } => disk.as_path(),
        }
    }

    /// Return the `127.0.0.1:<adb_port>` serial string for ADB.
    pub fn adb_serial(&self) -> String {
        format!("127.0.0.1:{}", self.adb_port)
    }

    /// Load and validate an instance config from a TOML file.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("read instance config {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("parse instance config {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate and atomically save an instance config to a TOML file.
    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let body = toml::to_string_pretty(self).context("serialize instance config to TOML")?;
        write_atomic(path, body.as_bytes())
    }
}

/// Guided instructions for acquiring a blessed Bliss OS x86_64 image (BYO image policy).
pub const BLISS_SETUP_GUIDE: &str = "\
droid follows a BYO (Bring Your Own Image) policy and never bundles or downloads
proprietary Android, Google, or libndk_translation binaries automatically.

Recommended verified image (Bliss OS 16.9.7 x86_64):
  1. Download an official Bliss OS 16 Generic ISO from the Bliss OS SourceForge project:
       - GApps + Play Store + libndk_translation:
         Bliss-v16.9.7-x86_64-OFFICIAL-gapps-20241011.iso
       - FOSS / MicroG + libndk_translation:
         Bliss-v16.9.7-x86_64-OFFICIAL-foss-20241011.iso
  2. Verify its SHA-256 checksum against the matching .sha256 file.
  3. Create an instance:
       droid install main --iso /path/to/Bliss-v16.9.7-x86_64-OFFICIAL-gapps-*.iso
  4. Start and attach:
       droid run main
";

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_config() -> InstanceConfig {
        InstanceConfig {
            name: "main".to_string(),
            cpus: 8,
            memory_mib: 6144,
            width: 1920,
            height: 1080,
            normal_dpi: 240,
            desktop_dpi: 160,
            adb_port: 5555,
            gpu: GpuMode::Venus,
            render_node: PathBuf::from("/dev/dri/renderD128"),
            hostmem_mib: 4096,
            audio: true,
            default_mode: DisplayMode::Normal,
            profile: None,
            boot: BootConfig::BlissDirect {
                kernel: PathBuf::from("/tmp/kernel"),
                initrd: PathBuf::from("/tmp/initrd.img"),
                iso: PathBuf::from("/tmp/bliss.iso"),
                data_disk: PathBuf::from("/tmp/data.qcow2"),
                extra_cmdline: vec![],
            },
        }
    }

    #[test]
    fn roundtrip_toml_config() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("instance.toml");
        let cfg = sample_config();
        cfg.save(&path).unwrap();
        let loaded = InstanceConfig::load(&path).unwrap();
        assert_eq!(cfg, loaded);
    }

    #[test]
    fn unknown_keys_are_rejected_by_name() {
        let good = toml::to_string_pretty(&sample_config()).unwrap();
        // The tagged `[boot]` table is last, so appending lands there and prepending at the root.
        let cases = [
            ("instance", format!("memory_mb = 4096\n{good}"), "memory_mb"),
            (
                "boot",
                format!("{good}\ndata_dsk = \"/tmp/x\"\n"),
                "data_dsk",
            ),
        ];
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("instance.toml");
        for (table, raw, key) in cases {
            fs::write(&path, raw).unwrap();
            let err = format!("{:#}", InstanceConfig::load(&path).unwrap_err());
            assert!(err.contains(key), "{table}: {err}");
        }
    }

    #[test]
    fn validation_rejects_bad_values() {
        let mut cfg = sample_config();
        cfg.memory_mib = 512;
        assert!(cfg.validate().is_err());

        let mut cfg = sample_config();
        cfg.adb_port = 80;
        assert!(cfg.validate().is_err());

        let mut cfg = sample_config();
        cfg.width = 100;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn parse_modes() {
        assert_eq!("venus".parse::<GpuMode>().unwrap(), GpuMode::Venus);
        assert_eq!("virgl".parse::<GpuMode>().unwrap(), GpuMode::Virgl);
        assert_eq!("software".parse::<GpuMode>().unwrap(), GpuMode::Software);
        assert!("bogus".parse::<GpuMode>().is_err());

        assert_eq!(
            "normal".parse::<DisplayMode>().unwrap(),
            DisplayMode::Normal
        );
        assert_eq!(
            "desktop".parse::<DisplayMode>().unwrap(),
            DisplayMode::Desktop
        );
        assert_eq!(DisplayMode::Normal.toggled(), DisplayMode::Desktop);
        assert_eq!(DisplayMode::Desktop.toggled(), DisplayMode::Normal);
    }
}
