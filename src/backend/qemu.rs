//! QEMU/KVM backend with `-display dbus`, `virtio-gpu` (Venus/VirGL), `virtio-multitouch`, and PipeWire audio.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::backend::{Backend, RunningVm, SnapshotInfo, StartOptions};
use crate::config::{BootConfig, GpuMode, InstanceConfig};
use crate::paths::{AppPaths, validate_name, write_atomic};

const OVMF_CODE_CANDIDATES: &[&str] = &[
    "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
    "/usr/share/OVMF/x64/OVMF_CODE.4m.fd",
    "/usr/share/edk2-ovmf/x64/OVMF_CODE.fd",
];

const OVMF_VARS_CANDIDATES: &[&str] = &[
    "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
    "/usr/share/OVMF/x64/OVMF_VARS.4m.fd",
    "/usr/share/edk2-ovmf/x64/OVMF_VARS.fd",
];

/// Primary QEMU/KVM backend.
#[derive(Debug, Clone)]
pub struct QemuBackend {
    /// Path or binary name for `qemu-system-x86_64`.
    pub qemu_bin: String,
    /// Path or binary name for `qemu-img`.
    pub qemu_img_bin: String,
    /// Path or binary name for `dbus-daemon`.
    pub dbus_daemon_bin: String,
}

impl Default for QemuBackend {
    fn default() -> Self {
        Self {
            qemu_bin: String::from("qemu-system-x86_64"),
            qemu_img_bin: String::from("qemu-img"),
            dbus_daemon_bin: String::from("dbus-daemon"),
        }
    }
}

impl QemuBackend {
    /// Locate the host's read-only `OVMF_CODE` firmware image.
    pub fn find_ovmf_code() -> Result<PathBuf> {
        OVMF_CODE_CANDIDATES
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
            .context("OVMF_CODE firmware not found (install edk2-ovmf)")
    }

    /// Locate the host's template `OVMF_VARS` firmware image.
    pub fn find_ovmf_vars_template() -> Result<PathBuf> {
        OVMF_VARS_CANDIDATES
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
            .context("OVMF_VARS template firmware not found (install edk2-ovmf)")
    }

    /// Build the exact `qemu-system-x86_64` argument list (pure function for easy unit testing).
    pub fn build_qemu_args(
        &self,
        config: &InstanceConfig,
        dbus_addr: &str,
        serial_log: &Path,
        options: StartOptions,
    ) -> Result<Vec<String>> {
        config.validate()?;
        let mut args: Vec<String> = Vec::new();

        args.extend(["-name".into(), format!("droid-{}", config.name)]);

        // Memory and machine configuration: Venus blob resources require memfd-backed guest RAM.
        let mem_arg = format!("{}M", config.memory_mib);
        if config.gpu == GpuMode::Venus {
            args.extend([
                "-object".into(),
                format!("memory-backend-memfd,id=mem1,size={mem_arg}"),
                "-machine".into(),
                "q35,accel=kvm,memory-backend=mem1".into(),
            ]);
        } else {
            args.extend(["-machine".into(), "q35,accel=kvm".into()]);
        }

        args.extend([
            "-cpu".into(),
            "host".into(),
            "-smp".into(),
            config.cpus.to_string(),
            "-m".into(),
            mem_arg,
        ]);

        // Boot source: Bliss OS direct kernel boot or BYO UEFI disk.
        match &config.boot {
            BootConfig::BlissDirect {
                kernel,
                initrd,
                iso,
                data_disk,
                extra_cmdline,
            } => {
                let cmdline = build_bliss_cmdline(config.gpu, extra_cmdline);
                args.extend([
                    "-kernel".into(),
                    kernel.display().to_string(),
                    "-initrd".into(),
                    initrd.display().to_string(),
                    "-append".into(),
                    cmdline,
                    "-drive".into(),
                    format!("file={},format=qcow2,if=virtio", data_disk.display()),
                    "-drive".into(),
                    format!("file={},media=cdrom,readonly=on", iso.display()),
                ]);
            }
            BootConfig::UefiDisk {
                disk,
                iso,
                ovmf_vars,
            } => {
                let ovmf_code = Self::find_ovmf_code()?;
                args.extend([
                    "-drive".into(),
                    format!(
                        "if=pflash,format=raw,readonly=on,file={}",
                        ovmf_code.display()
                    ),
                    "-drive".into(),
                    format!("if=pflash,format=raw,file={}", ovmf_vars.display()),
                    "-drive".into(),
                    format!("file={},format=qcow2,if=virtio", disk.display()),
                ]);
                if let Some(iso_path) = iso {
                    args.extend([
                        "-drive".into(),
                        format!("file={},media=cdrom,readonly=on", iso_path.display()),
                    ]);
                }
            }
        }

        // Virtual GPU device.
        let gpu_dev = match config.gpu {
            GpuMode::Venus => format!(
                "virtio-vga-gl,id=gpu0,blob=on,hostmem={}M,venus=on,max_outputs=2,xres={},yres={}",
                config.hostmem_mib, config.width, config.height
            ),
            GpuMode::Virgl => format!(
                "virtio-vga-gl,id=gpu0,max_outputs=2,xres={},yres={}",
                config.width, config.height
            ),
            GpuMode::Software => format!(
                "virtio-vga,id=gpu0,max_outputs=2,xres={},yres={}",
                config.width, config.height
            ),
        };
        args.extend(["-device".into(), gpu_dev]);

        // Entropy + input devices (keyboard, absolute tablet pointer, 10-finger multi-touch).
        args.extend([
            "-device".into(),
            "virtio-rng-pci".into(),
            "-device".into(),
            "virtio-keyboard-pci".into(),
            "-device".into(),
            "virtio-tablet-pci".into(),
            "-device".into(),
            "virtio-multitouch-pci,display=gpu0,head=0".into(),
        ]);

        // Audio: PipeWire when interactive audio is enabled, silent `none` when headless/muted.
        let use_pipewire = config.audio && !options.headless && !options.no_audio;
        let audiodev = if use_pipewire {
            "pipewire,id=snd0"
        } else {
            "none,id=snd0"
        };
        args.extend([
            "-audiodev".into(),
            audiodev.into(),
            "-device".into(),
            "virtio-sound-pci,audiodev=snd0".into(),
        ]);

        // User-mode networking with localhost-only ADB port forward.
        args.extend([
            "-netdev".into(),
            format!(
                "user,id=net0,hostfwd=tcp:127.0.0.1:{}-:5555",
                config.adb_port
            ),
            "-device".into(),
            "virtio-net-pci,netdev=net0".into(),
        ]);

        // D-Bus display backend on private per-instance bus.
        let display_arg = if config.gpu.uses_gl() {
            format!(
                "dbus,addr={dbus_addr},gl=on,rendernode={}",
                config.render_node.display()
            )
        } else {
            format!("dbus,addr={dbus_addr},gl=off")
        };
        args.extend([
            "-display".into(),
            display_arg,
            "-serial".into(),
            format!("file:{}", serial_log.display()),
            "-monitor".into(),
            "none".into(),
        ]);

        Ok(args)
    }

    fn spawn_private_dbus(&self, runtime_dir: &Path, socket_path: &Path) -> Result<Child> {
        fs::create_dir_all(runtime_dir)
            .with_context(|| format!("create runtime dir {}", runtime_dir.display()))?;
        if socket_path.exists() {
            let _ = fs::remove_file(socket_path);
        }

        let conf_path = runtime_dir.join("dbus.conf");
        let conf = format!(
            "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN\"\n\
             \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n\
             <busconfig>\n\
               <type>session</type>\n\
               <listen>unix:path={}</listen>\n\
               <auth>EXTERNAL</auth>\n\
               <policy context=\"default\">\n\
                 <allow send_destination=\"*\" eavesdrop=\"true\"/>\n\
                 <allow eavesdrop=\"true\"/>\n\
                 <allow own=\"*\"/>\n\
               </policy>\n\
             </busconfig>\n",
            socket_path.display()
        );
        write_atomic(&conf_path, conf.as_bytes())?;

        let child = Command::new(&self.dbus_daemon_bin)
            .arg(format!("--config-file={}", conf_path.display()))
            .arg("--nofork")
            .arg("--nopidfile")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("spawn {}", self.dbus_daemon_bin))?;

        let deadline = Instant::now() + Duration::from_secs(5);
        while !socket_path.exists() {
            if Instant::now() >= deadline {
                bail!(
                    "private dbus-daemon did not create socket {}",
                    socket_path.display()
                );
            }
            thread::sleep(Duration::from_millis(25));
        }

        Ok(child)
    }
}

impl Backend for QemuBackend {
    fn name(&self) -> &'static str {
        "qemu"
    }

    fn spawn(
        &self,
        paths: &AppPaths,
        config: &InstanceConfig,
        options: StartOptions,
    ) -> Result<RunningVm> {
        let runtime_dir = paths.instance_runtime_dir(&config.name);
        let dbus_sock = paths.dbus_socket(&config.name);
        let dbus_addr = format!("unix:path={}", dbus_sock.display());

        let log_dir = paths.instance_log_dir(&config.name);
        fs::create_dir_all(&log_dir)
            .with_context(|| format!("create log dir {}", log_dir.display()))?;
        let serial_log = log_dir.join("serial.log");
        let qemu_log_path = log_dir.join("qemu.log");

        let mut dbus_child = self.spawn_private_dbus(&runtime_dir, &dbus_sock)?;

        let args = self.build_qemu_args(config, &dbus_addr, &serial_log, options)?;
        let qemu_log = File::create(&qemu_log_path)
            .with_context(|| format!("create QEMU log {}", qemu_log_path.display()))?;
        let qemu_log_err = qemu_log
            .try_clone()
            .context("clone QEMU log handle for stderr")?;

        let mut cmd = Command::new(&self.qemu_bin);
        cmd.args(&args)
            .env("DBUS_SESSION_BUS_ADDRESS", &dbus_addr)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::from(qemu_log))
            .stderr(Stdio::from(qemu_log_err));

        let vm_child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let _ = dbus_child.kill();
                let _ = dbus_child.wait();
                return Err(err).with_context(|| format!("spawn {}", self.qemu_bin));
            }
        };

        let qemu_pid = vm_child.id();
        Ok(RunningVm {
            vm_child,
            dbus_child: Some(dbus_child),
            dbus_addr,
            qemu_pid,
        })
    }

    fn snapshot_save(&self, disk_path: &Path, tag: &str) -> Result<()> {
        validate_name("snapshot", tag)?;
        run_qemu_img(&self.qemu_img_bin, &["snapshot", "-c", tag], disk_path)
    }

    fn snapshot_restore(&self, disk_path: &Path, tag: &str) -> Result<()> {
        validate_name("snapshot", tag)?;
        run_qemu_img(&self.qemu_img_bin, &["snapshot", "-a", tag], disk_path)
    }

    fn snapshot_list(&self, disk_path: &Path) -> Result<Vec<SnapshotInfo>> {
        let out = Command::new(&self.qemu_img_bin)
            .args(["snapshot", "-l"])
            .arg(disk_path)
            .output()
            .with_context(|| format!("run {} snapshot -l", self.qemu_img_bin))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!(
                "qemu-img snapshot -l failed ({}): {}",
                out.status,
                stderr.trim()
            );
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        Ok(parse_qemu_img_snapshots(&stdout))
    }
}

/// Build the Linux kernel command line for Bliss OS direct boot.
pub fn build_bliss_cmdline(gpu: GpuMode, extra: &[String]) -> String {
    let mut parts: Vec<String> = vec![
        "root=/dev/ram0".into(),
        "androidboot.selinux=permissive".into(),
        "SETUPWIZARD=0".into(),
        "DATA=/dev/vda".into(),
        "console=ttyS0".into(),
    ];

    match gpu {
        GpuMode::Venus => {
            parts.push("HWC=drm_minigbm".into());
            parts.push("GRALLOC=minigbm_gbm_mesa".into());
        }
        GpuMode::Virgl => {
            parts.push("HWC=drm_minigbm".into());
            parts.push("GRALLOC=minigbm_arcvm".into());
        }
        GpuMode::Software => {
            parts.push("nomodeset".into());
            parts.push("HWACCEL=0".into());
        }
    }

    parts.extend(extra.iter().cloned());
    parts.join(" ")
}

fn run_qemu_img(bin: &str, args: &[&str], disk_path: &Path) -> Result<()> {
    let out = Command::new(bin)
        .args(args)
        .arg(disk_path)
        .output()
        .with_context(|| format!("execute {bin} {}", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "{bin} {} failed ({}): {}",
            args.join(" "),
            out.status,
            stderr.trim()
        );
    }
    Ok(())
}

/// Parse `qemu-img snapshot -l` tabular output into structured [`SnapshotInfo`] records.
pub fn parse_qemu_img_snapshots(output: &str) -> Vec<SnapshotInfo> {
    let mut snapshots = Vec::new();
    let mut in_table = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("ID ") || trimmed.starts_with("ID\t") {
            in_table = true;
            continue;
        }
        if !in_table {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        // Format: ID TAG VM_SIZE UNIT DATE TIME VM_CLOCK ...
        if cols.len() >= 6 {
            snapshots.push(SnapshotInfo {
                id: cols[0].to_string(),
                name: cols[1].to_string(),
                size: format!("{} {}", cols[2], cols[3]),
                date: format!("{} {}", cols[4], cols[5]),
            });
        }
    }
    snapshots
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_bliss_config(gpu: GpuMode) -> InstanceConfig {
        InstanceConfig {
            name: "main".into(),
            cpus: 8,
            memory_mib: 6144,
            width: 1920,
            height: 1080,
            normal_dpi: 240,
            desktop_dpi: 160,
            adb_port: 5555,
            gpu,
            render_node: PathBuf::from("/dev/dri/renderD128"),
            hostmem_mib: 4096,
            audio: true,
            default_mode: crate::config::DisplayMode::Normal,
            profile: None,
            boot: BootConfig::BlissDirect {
                kernel: PathBuf::from("/data/kernel"),
                initrd: PathBuf::from("/data/initrd.img"),
                iso: PathBuf::from("/data/bliss.iso"),
                data_disk: PathBuf::from("/data/data.qcow2"),
                extra_cmdline: vec![],
            },
        }
    }

    #[test]
    fn qemu_args_for_venus_include_memfd_and_blob_and_gl() {
        let backend = QemuBackend::default();
        let cfg = sample_bliss_config(GpuMode::Venus);
        let args = backend
            .build_qemu_args(
                &cfg,
                "unix:path=/tmp/bus.sock",
                Path::new("/tmp/serial.log"),
                StartOptions::default(),
            )
            .unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("memory-backend-memfd,id=mem1,size=6144M"));
        assert!(joined.contains("virtio-vga-gl,id=gpu0,blob=on,hostmem=4096M,venus=on"));
        assert!(joined.contains("GRALLOC=minigbm_gbm_mesa"));
        assert!(joined.contains("virtio-multitouch-pci,display=gpu0,head=0"));
        assert!(joined.contains("pipewire,id=snd0"));
        assert!(joined.contains("dbus,addr=unix:path=/tmp/bus.sock,gl=on"));
    }

    #[test]
    fn qemu_args_for_headless_software_disable_audio_and_gl() {
        let backend = QemuBackend::default();
        let cfg = sample_bliss_config(GpuMode::Software);
        let args = backend
            .build_qemu_args(
                &cfg,
                "unix:path=/tmp/bus.sock",
                Path::new("/tmp/serial.log"),
                StartOptions {
                    headless: true,
                    no_audio: false,
                },
            )
            .unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("none,id=snd0"));
        assert!(joined.contains("dbus,addr=unix:path=/tmp/bus.sock,gl=off"));
        assert!(joined.contains("HWACCEL=0"));
        assert!(!joined.contains("memory-backend-memfd"));
    }

    #[test]
    fn parse_qemu_img_snapshot_table() {
        let sample = "\
Snapshot list:
ID        TAG               VM_SIZE                DATE     VM_CLOCK     ICOUNT
1         clean             0 B     2026-12-05 20:30:00  00:00:00.000          0
2         post-setup      128 MiB   2026-12-05 20:45:12  00:00:00.000          0
";
        let list = parse_qemu_img_snapshots(sample);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "clean");
        assert_eq!(list[0].size, "0 B");
        assert_eq!(list[1].name, "post-setup");
        assert_eq!(list[1].size, "128 MiB");
        assert_eq!(list[1].date, "2026-12-05 20:45:12");
    }
}
