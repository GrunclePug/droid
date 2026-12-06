//! Instance creation, listing, removal, and snapshot management.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::backend::qemu::QemuBackend;
use crate::backend::{Backend, SnapshotInfo};
use crate::config::{BootConfig, DisplayMode, GpuMode, InstanceConfig};
use crate::ipc::{IpcPayload, IpcRequest, LiveStatus, send_request};
use crate::paths::{AppPaths, validate_name};

/// Parameters for installing/creating a new Android VM instance.
#[derive(Debug, Clone)]
pub struct CreateInstanceArgs {
    /// Instance name.
    pub name: String,
    /// Path to a Bliss OS / Android-x86 ISO (extracts kernel + initrd and builds sparse ext4 `data.qcow2`).
    pub iso: Option<PathBuf>,
    /// Path to a BYO existing Android x86_64 QCOW2 disk image (UEFI boot).
    pub disk: Option<PathBuf>,
    /// Virtual data disk size in GiB when creating a fresh disk (default 16).
    pub disk_gib: u32,
    /// CPU count.
    pub cpus: u32,
    /// Guest RAM in MiB.
    pub memory_mib: u32,
    /// Display width in pixels.
    pub width: u32,
    /// Display height in pixels.
    pub height: u32,
    /// Normal-mode DPI.
    pub normal_dpi: u32,
    /// Desktop-mode DPI.
    pub desktop_dpi: u32,
    /// Host localhost ADB forward port (if omitted, picks an unused port >= 5555).
    pub adb_port: Option<u16>,
    /// GPU acceleration mode.
    pub gpu: GpuMode,
    /// Render node path.
    pub render_node: PathBuf,
    /// Default display mode.
    pub default_mode: DisplayMode,
}

impl Default for CreateInstanceArgs {
    fn default() -> Self {
        Self {
            name: String::from("main"),
            iso: None,
            disk: None,
            disk_gib: 16,
            cpus: 8,
            memory_mib: 6144,
            width: 1920,
            height: 1080,
            normal_dpi: 240,
            desktop_dpi: 160,
            adb_port: None,
            gpu: GpuMode::Venus,
            render_node: PathBuf::from("/dev/dri/renderD128"),
            default_mode: DisplayMode::Normal,
        }
    }
}

/// Summary row returned by `droid list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceSummary {
    /// Instance name.
    pub name: String,
    /// Whether the instance is currently running.
    pub running: bool,
    /// Active display mode (or default mode when stopped).
    pub mode: DisplayMode,
    /// Configured GPU mode.
    pub gpu: GpuMode,
    /// Resolution `WxH`.
    pub resolution: String,
    /// Host ADB forward port.
    pub adb_port: u16,
    /// Running QEMU PID if live.
    pub qemu_pid: Option<u32>,
}

/// Create and persist a new Android VM instance.
pub fn create_instance(paths: &AppPaths, args: CreateInstanceArgs) -> Result<InstanceConfig> {
    validate_name("instance", &args.name)?;
    let dir = paths.instance_dir(&args.name);
    if dir.exists() {
        bail!(
            "instance {:?} already exists at {}",
            args.name,
            dir.display()
        );
    }

    let adb_port = match args.adb_port {
        Some(port) => port,
        None => allocate_adb_port(paths)?,
    };

    fs::create_dir_all(&dir)
        .with_context(|| format!("create instance directory {}", dir.display()))?;

    let boot = match (&args.iso, &args.disk) {
        (Some(iso_path), None) => {
            let iso_abs = fs::canonicalize(iso_path)
                .with_context(|| format!("resolve ISO path {}", iso_path.display()))?;
            setup_bliss_direct_boot(&dir, &iso_abs, args.disk_gib)?
        }
        (None, Some(disk_path)) => {
            let disk_abs = fs::canonicalize(disk_path)
                .with_context(|| format!("resolve disk path {}", disk_path.display()))?;
            setup_uefi_disk_boot(&dir, Some(&disk_abs), None, args.disk_gib)?
        }
        (Some(iso_path), Some(disk_path)) => {
            let iso_abs = fs::canonicalize(iso_path)
                .with_context(|| format!("resolve ISO path {}", iso_path.display()))?;
            let disk_abs = fs::canonicalize(disk_path)
                .with_context(|| format!("resolve disk path {}", disk_path.display()))?;
            setup_uefi_disk_boot(&dir, Some(&disk_abs), Some(&iso_abs), args.disk_gib)?
        }
        (None, None) => {
            let _ = fs::remove_dir_all(&dir);
            bail!(
                "pass --iso <bliss.iso> or --disk <android.qcow2> (run `droid install --guide` for Bliss OS setup steps)"
            );
        }
    };

    let cfg = InstanceConfig {
        name: args.name.clone(),
        cpus: args.cpus,
        memory_mib: args.memory_mib,
        width: args.width,
        height: args.height,
        normal_dpi: args.normal_dpi,
        desktop_dpi: args.desktop_dpi,
        adb_port,
        gpu: args.gpu,
        render_node: args.render_node,
        hostmem_mib: 4096,
        audio: true,
        default_mode: args.default_mode,
        profile: None,
        boot,
    };

    if let Err(err) = cfg.save(&paths.instance_config_path(&args.name)) {
        let _ = fs::remove_dir_all(&dir);
        return Err(err);
    }

    Ok(cfg)
}

fn setup_bliss_direct_boot(dir: &Path, iso_abs: &Path, disk_gib: u32) -> Result<BootConfig> {
    let kernel_path = dir.join("kernel");
    let initrd_path = dir.join("initrd.img");
    extract_iso_file(iso_abs, "kernel", &kernel_path)?;
    extract_iso_file(iso_abs, "initrd.img", &initrd_path)?;

    let data_disk = dir.join("data.qcow2");
    create_ext4_qcow2(&data_disk, disk_gib)?;

    Ok(BootConfig::BlissDirect {
        kernel: kernel_path,
        initrd: initrd_path,
        iso: iso_abs.to_path_buf(),
        data_disk,
        extra_cmdline: vec![],
    })
}

fn setup_uefi_disk_boot(
    dir: &Path,
    existing_disk: Option<&Path>,
    iso: Option<&Path>,
    disk_gib: u32,
) -> Result<BootConfig> {
    let vars_template = QemuBackend::find_ovmf_vars_template()?;
    let ovmf_vars = dir.join("OVMF_VARS.fd");
    fs::copy(&vars_template, &ovmf_vars).with_context(|| {
        format!(
            "copy OVMF_VARS template {} to {}",
            vars_template.display(),
            ovmf_vars.display()
        )
    })?;

    let disk = dir.join("disk.qcow2");
    if let Some(src) = existing_disk {
        fs::copy(src, &disk)
            .with_context(|| format!("copy disk {} to {}", src.display(), disk.display()))?;
    } else {
        let size = format!("{disk_gib}G");
        let out = Command::new("qemu-img")
            .args(["create", "-f", "qcow2"])
            .arg(&disk)
            .arg(&size)
            .output()
            .context("run qemu-img create")?;
        if !out.status.success() {
            bail!(
                "qemu-img create failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }

    Ok(BootConfig::UefiDisk {
        disk,
        iso: iso.map(Path::to_path_buf),
        ovmf_vars,
    })
}

fn extract_iso_file(iso_path: &Path, entry: &str, dest: &Path) -> Result<()> {
    let out_file =
        File::create(dest).with_context(|| format!("create extracted file {}", dest.display()))?;
    let status = Command::new("bsdtar")
        .arg("-xOf")
        .arg(iso_path)
        .arg(entry)
        .stdout(out_file)
        .status()
        .with_context(|| format!("extract {entry} from {} with bsdtar", iso_path.display()))?;
    if !status.success() {
        let _ = fs::remove_file(dest);
        bail!(
            "failed to extract {entry} from {} (bsdtar exited with {status})",
            iso_path.display()
        );
    }
    let meta = fs::metadata(dest)?;
    if meta.len() == 0 {
        let _ = fs::remove_file(dest);
        bail!(
            "extracted {entry} from {} is empty (is this a Bliss OS / Android-x86 ISO?)",
            iso_path.display()
        );
    }
    Ok(())
}

/// Create a sparse ext4-formatted QCOW2 data partition without requiring root privileges.
pub fn create_ext4_qcow2(dest_qcow2: &Path, size_gib: u32) -> Result<()> {
    if size_gib == 0 || size_gib > 1024 {
        bail!("disk size must be in 1..=1024 GiB (got {size_gib})");
    }
    let raw_tmp = dest_qcow2.with_extension("raw.tmp");
    let size_bytes = u64::from(size_gib)
        .checked_mul(1024 * 1024 * 1024)
        .context("disk size overflow")?;
    let f = File::create(&raw_tmp)
        .with_context(|| format!("create sparse raw image {}", raw_tmp.display()))?;
    f.set_len(size_bytes)
        .with_context(|| format!("truncate sparse image {}", raw_tmp.display()))?;
    drop(f);

    let mkfs_bin = if Path::new("/sbin/mkfs.ext4").is_file() {
        "/sbin/mkfs.ext4"
    } else {
        "mkfs.ext4"
    };
    let mkfs = Command::new(mkfs_bin)
        .args(["-q", "-F", "-L", "data"])
        .arg(&raw_tmp)
        .output()
        .with_context(|| format!("format ext4 data image via {mkfs_bin}"))?;
    if !mkfs.status.success() {
        let _ = fs::remove_file(&raw_tmp);
        bail!(
            "mkfs.ext4 failed: {}",
            String::from_utf8_lossy(&mkfs.stderr).trim()
        );
    }

    let convert = Command::new("qemu-img")
        .args(["convert", "-f", "raw", "-O", "qcow2"])
        .arg(&raw_tmp)
        .arg(dest_qcow2)
        .output()
        .context("convert ext4 image to qcow2")?;
    let _ = fs::remove_file(&raw_tmp);
    if !convert.status.success() {
        bail!(
            "qemu-img convert failed: {}",
            String::from_utf8_lossy(&convert.stderr).trim()
        );
    }
    Ok(())
}

/// Load configuration for a named instance.
pub fn load_instance(paths: &AppPaths, name: &str) -> Result<InstanceConfig> {
    validate_name("instance", name)?;
    let cfg_path = paths.instance_config_path(name);
    if !cfg_path.is_file() {
        bail!(
            "instance {name:?} does not exist (expected {})",
            cfg_path.display()
        );
    }
    InstanceConfig::load(&cfg_path)
}

/// Query live supervisor status if the instance is running.
pub fn live_status(paths: &AppPaths, name: &str) -> Option<LiveStatus> {
    let sock = paths.control_socket(name);
    if !sock.exists() {
        return None;
    }
    let resp = send_request(&sock, &IpcRequest::Status).ok()?;
    match (resp.ok, resp.data) {
        (true, Some(IpcPayload::Status(st))) => Some(st),
        _ => None,
    }
}

/// Discover `.iso` files present in `$XDG_DATA_HOME/droid/images/`, sorted by path.
pub fn discover_isos(paths: &AppPaths) -> Vec<PathBuf> {
    let dir = paths.images_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut isos: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("iso"))
        })
        .collect();
    isos.sort();
    isos
}

/// List all configured instances with live runtime state.
pub fn list_instances(paths: &AppPaths) -> Result<Vec<InstanceSummary>> {
    let dir = paths.instances_dir();
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let cfg_path = entry.path().join("instance.toml");
        if !cfg_path.is_file() {
            continue;
        }
        let cfg = InstanceConfig::load(&cfg_path)?;
        let live = live_status(paths, &cfg.name);
        out.push(InstanceSummary {
            name: cfg.name.clone(),
            running: live.is_some(),
            mode: live.as_ref().map_or(cfg.default_mode, |st| st.mode),
            gpu: cfg.gpu,
            resolution: format!("{}x{}", cfg.width, cfg.height),
            adb_port: cfg.adb_port,
            qemu_pid: live.map(|st| st.qemu_pid),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Remove a stopped instance and its persistent files.
pub fn remove_instance(paths: &AppPaths, name: &str, force: bool) -> Result<()> {
    let _cfg = load_instance(paths, name)?;
    if live_status(paths, name).is_some() {
        if !force {
            bail!("instance {name:?} is running; stop it first or pass --force");
        }
        let sock = paths.control_socket(name);
        let _ = send_request(&sock, &IpcRequest::Stop);
    }
    let dir = paths.instance_dir(name);
    fs::remove_dir_all(&dir).with_context(|| format!("remove instance dir {}", dir.display()))?;
    let run_dir = paths.instance_runtime_dir(name);
    if run_dir.exists() {
        let _ = fs::remove_dir_all(&run_dir);
    }
    Ok(())
}

/// Save a QCOW2 snapshot for an instance (must be stopped to avoid QCOW2 corruption).
pub fn snapshot_save(paths: &AppPaths, backend: &dyn Backend, name: &str, tag: &str) -> Result<()> {
    let cfg = load_instance(paths, name)?;
    if live_status(paths, name).is_some() {
        bail!("stop instance {name:?} before saving an offline disk snapshot");
    }
    backend.snapshot_save(cfg.snapshot_disk(), tag)
}

/// Restore a QCOW2 snapshot for an instance (must be stopped).
pub fn snapshot_restore(
    paths: &AppPaths,
    backend: &dyn Backend,
    name: &str,
    tag: &str,
) -> Result<()> {
    let cfg = load_instance(paths, name)?;
    if live_status(paths, name).is_some() {
        bail!("stop instance {name:?} before restoring a disk snapshot");
    }
    backend.snapshot_restore(cfg.snapshot_disk(), tag)
}

/// List snapshots for an instance.
pub fn snapshot_list(
    paths: &AppPaths,
    backend: &dyn Backend,
    name: &str,
) -> Result<Vec<SnapshotInfo>> {
    let cfg = load_instance(paths, name)?;
    backend.snapshot_list(cfg.snapshot_disk())
}

fn allocate_adb_port(paths: &AppPaths) -> Result<u16> {
    let existing = list_instances(paths)?;
    let mut port: u16 = 5555;
    while existing.iter().any(|inst| inst.adb_port == port) {
        port = port
            .checked_add(2)
            .context("exhausted localhost ADB ports")?;
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn allocate_adb_port_skips_used_ports() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths::from_root(tmp.path());
        assert_eq!(allocate_adb_port(&paths).unwrap(), 5555);

        let cfg = InstanceConfig {
            name: "one".into(),
            cpus: 4,
            memory_mib: 4096,
            width: 1280,
            height: 720,
            normal_dpi: 240,
            desktop_dpi: 160,
            adb_port: 5555,
            gpu: GpuMode::Software,
            render_node: PathBuf::from("/dev/dri/renderD128"),
            hostmem_mib: 1024,
            audio: false,
            default_mode: DisplayMode::Normal,
            profile: None,
            boot: BootConfig::BlissDirect {
                kernel: PathBuf::from("/k"),
                initrd: PathBuf::from("/i"),
                iso: PathBuf::from("/iso"),
                data_disk: PathBuf::from("/d"),
                extra_cmdline: vec![],
            },
        };
        cfg.save(&paths.instance_config_path("one")).unwrap();
        assert_eq!(allocate_adb_port(&paths).unwrap(), 5557);
    }
}
