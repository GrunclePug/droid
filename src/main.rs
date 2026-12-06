//! Thin CLI entry point for `droid`.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;

use droid::backend::StartOptions;
use droid::backend::qemu::QemuBackend;
use droid::config::{BLISS_SETUP_GUIDE, DisplayMode, GpuMode};
use droid::daemon::{run_supervisor, start_instance_daemon, stop_instance};
use droid::instance::{
    CreateInstanceArgs, create_instance, discover_isos, list_instances, live_status,
    remove_instance, snapshot_list, snapshot_restore, snapshot_save,
};
use droid::ipc::{IpcPayload, IpcRequest, send_request};
use droid::keymap::TouchProfile;
use droid::paths::{AppPaths, write_atomic};
use droid::viewer::{ViewerOptions, attach_viewer, run_demo_viewer};

#[derive(Debug, Parser)]
#[command(
    name = "droid",
    version = env!("CARGO_PKG_VERSION"),
    about = "Lightweight Linux/Wayland Android sandbox and BlueStacks alternative"
)]
struct Cli {
    /// Output structured JSON instead of human-readable text.
    #[arg(long, global = true)]
    json: bool,

    /// Override root directory for config/data/state/runtime (useful for isolated tests).
    #[arg(long, global = true, hide = true)]
    root: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Install/create a new Android VM instance from a BYO Bliss OS ISO or disk image.
    #[command(alias = "create")]
    Install(InstallArgs),

    /// Start an Android VM instance (optionally headless for agents/automation).
    Start {
        /// Instance name.
        name: String,
        /// Run headless without audio output to the host.
        #[arg(long)]
        headless: bool,
        /// Disable PipeWire audio output.
        #[arg(long)]
        no_audio: bool,
    },

    /// Attach the Wayland viewer to a running instance.
    Attach(AttachArgs),

    /// Start an instance (if not running) and immediately attach the Wayland viewer.
    Run {
        /// Instance name.
        name: String,
        /// Touch-mapper profile name or TOML file path.
        #[arg(long)]
        profile: Option<PathBuf>,
        /// Start with touch-mapper enabled immediately in Normal mode.
        #[arg(long)]
        keymap: bool,
        /// Disable PipeWire audio output.
        #[arg(long)]
        no_audio: bool,
        /// Stop the VM when the viewer window closes.
        #[arg(long)]
        stop_on_close: bool,
    },

    /// Stop a running instance cleanly.
    Stop {
        /// Instance name.
        name: String,
    },

    /// List configured instances and their runtime state.
    List,

    /// Show live status for a running instance.
    Status {
        /// Instance name.
        name: String,
    },

    /// Remove a configured instance and its disk files.
    Rm {
        /// Instance name.
        name: String,
        /// Stop the instance first if it is running.
        #[arg(long)]
        force: bool,
    },

    /// Manage QCOW2 snapshots (`save`, `restore`, `list`).
    Snapshot {
        #[command(subcommand)]
        action: SnapshotCmd,
    },

    /// Capture a PNG screenshot from a running instance's scanout (or ADB fallback).
    Screenshot {
        /// Instance name.
        name: String,
        /// Destination PNG path (defaults to `<runtime>/<name>/screenshot.png`).
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Dump Android accessibility UI hierarchy XML via `uiautomator`.
    UiTree {
        /// Instance name.
        name: String,
    },

    /// Inject a touch tap at pixel (or `--normalized`) coordinates.
    Tap {
        /// Instance name.
        name: String,
        /// Horizontal coordinate.
        x: f64,
        /// Vertical coordinate.
        y: f64,
        /// Interpret `x` and `y` as normalized `[0.0, 1.0]` coordinates.
        #[arg(long)]
        normalized: bool,
    },

    /// Inject a touch swipe from `(x1, y1)` to `(x2, y2)`.
    Swipe {
        /// Instance name.
        name: String,
        /// Start X.
        x1: f64,
        /// Start Y.
        y1: f64,
        /// End X.
        x2: f64,
        /// End Y.
        y2: f64,
        /// Duration in milliseconds.
        #[arg(long, default_value_t = 200)]
        duration_ms: u32,
        /// Interpret coordinates as normalized `[0.0, 1.0]`.
        #[arg(long)]
        normalized: bool,
    },

    /// Type text into the focused Android input field.
    Type {
        /// Instance name.
        name: String,
        /// Text string to enter.
        text: String,
    },

    /// Send an Android key event (e.g. `home`, `back`, `enter`, `KEYCODE_APP_SWITCH`).
    Key {
        /// Instance name.
        name: String,
        /// Key name or code.
        key: String,
    },

    /// Query or live-switch Normal <-> Desktop mode without rebooting.
    Mode {
        /// Instance name.
        name: String,
        /// Target mode (`normal`, `desktop`, or `toggle`). Omit to query current mode.
        target: Option<String>,
    },

    /// Manage guest APKs (`install`).
    Apk {
        #[command(subcommand)]
        action: ApkCmd,
    },

    /// Launch an installed Android app package.
    Launch {
        /// Instance name.
        name: String,
        /// Android package name (e.g. `com.android.settings`).
        package: String,
        /// Optional explicit activity name.
        #[arg(long)]
        activity: Option<String>,
        /// Launch in freeform window mode (defaults to true in Desktop Mode).
        #[arg(long)]
        freeform: Option<bool>,
    },

    /// Read recent Android `logcat` lines from a running instance.
    Logcat {
        /// Instance name.
        name: String,
        /// Maximum number of lines to fetch.
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: u32,
        /// Optional `logcat` filter spec (e.g. `SurfaceFlinger:I *:S`).
        #[arg(long)]
        filter: Option<String>,
    },

    /// Write a starter touch-mapper profile TOML file into `$XDG_CONFIG_HOME/droid/profiles/`.
    ProfileInit {
        /// Profile name (saved as `<profiles_dir>/<name>.toml`).
        #[arg(default_value = "default-fps")]
        name: String,
        /// Overwrite existing file if present.
        #[arg(long)]
        force: bool,
    },

    /// Internal detached supervisor entrypoint (invoked by `droid start`).
    #[command(name = "__supervise", hide = true)]
    Supervise {
        name: String,
        #[arg(long)]
        headless: bool,
        #[arg(long)]
        no_audio: bool,
    },

    /// Standalone SHM Wayland viewer demo (for headless `cage` + `grim` verification).
    #[command(name = "viewer-demo", hide = true)]
    ViewerDemo {
        #[arg(long, default_value_t = 960)]
        width: u32,
        #[arg(long, default_value_t = 540)]
        height: u32,
        #[arg(long, default_value = "normal")]
        mode: DisplayMode,
        #[arg(long)]
        keymap: bool,
        #[arg(long)]
        picker: bool,
        #[arg(long)]
        exit_after_ms: Option<u64>,
    },
}

#[derive(Debug, Args)]
struct InstallArgs {
    /// Instance name (omit with `--guide` to print Bliss OS image setup instructions).
    name: Option<String>,
    /// Print guided Bliss OS BYO image download & setup instructions.
    #[arg(long)]
    guide: bool,
    /// Path to a Bliss OS / Android-x86 ISO.
    #[arg(long)]
    iso: Option<PathBuf>,
    /// Path to a BYO Android x86_64 QCOW2 disk image.
    #[arg(long)]
    disk: Option<PathBuf>,
    /// Virtual data disk size in GiB.
    #[arg(long, default_value_t = 16)]
    disk_gib: u32,
    /// Virtual CPU core count.
    #[arg(long, default_value_t = 8)]
    cpus: u32,
    /// Guest memory in MiB.
    #[arg(long, default_value_t = 6144)]
    memory_mib: u32,
    /// Virtual display width in pixels.
    #[arg(long, default_value_t = 1920)]
    width: u32,
    /// Virtual display height in pixels.
    #[arg(long, default_value_t = 1080)]
    height: u32,
    /// Normal-mode Android DPI.
    #[arg(long, default_value_t = 240)]
    normal_dpi: u32,
    /// Desktop-mode Android DPI.
    #[arg(long, default_value_t = 160)]
    desktop_dpi: u32,
    /// Host localhost ADB forward port (auto-assigned if omitted).
    #[arg(long)]
    adb_port: Option<u16>,
    /// Virtual GPU mode (`venus`, `virgl`, or `software`).
    #[arg(long, default_value = "venus")]
    gpu: GpuMode,
    /// Host DRM render node path.
    #[arg(long, default_value = "/dev/dri/renderD128")]
    render_node: PathBuf,
    /// Default display mode (`normal` or `desktop`).
    #[arg(long, default_value = "normal")]
    mode: DisplayMode,
}

#[derive(Debug, Args)]
struct AttachArgs {
    /// Instance name.
    name: String,
    /// Touch-mapper profile name or TOML file path.
    #[arg(long)]
    profile: Option<PathBuf>,
    /// Start with touch-mapper enabled immediately in Normal mode.
    #[arg(long)]
    keymap: bool,
    /// Start with coordinate picker enabled.
    #[arg(long)]
    picker: bool,
    /// Auto-exit viewer after N milliseconds (useful for headless tests).
    #[arg(long, hide = true)]
    exit_after_ms: Option<u64>,
}

#[derive(Debug, Subcommand)]
enum SnapshotCmd {
    /// Save an offline QCOW2 snapshot.
    Save {
        /// Instance name.
        name: String,
        /// Snapshot tag name.
        tag: String,
    },
    /// Restore a saved QCOW2 snapshot.
    Restore {
        /// Instance name.
        name: String,
        /// Snapshot tag name.
        tag: String,
    },
    /// List snapshots on an instance's disk.
    List {
        /// Instance name.
        name: String,
    },
}

#[derive(Debug, Subcommand)]
enum ApkCmd {
    /// Install an APK into a running instance via ADB.
    Install {
        /// Instance name.
        name: String,
        /// Path to the `.apk` file.
        apk: PathBuf,
    },
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let cli = Cli::parse();
    let json_mode = cli.json;

    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if json_mode {
                let obj = serde_json::json!({
                    "ok": false,
                    "error": format!("{err:#}"),
                });
                println!("{obj}");
            } else {
                eprintln!("error: {err:#}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let paths = match &cli.root {
        Some(root) => AppPaths::from_root(root),
        None => AppPaths::from_env()?,
    };
    let json = cli.json;

    let Some(command) = cli.command else {
        return run_default(&paths, json);
    };

    match command {
        Commands::Install(args) => {
            if args.guide || (args.name.is_none() && args.iso.is_none() && args.disk.is_none()) {
                if json {
                    print_json(&serde_json::json!({ "ok": true, "guide": BLISS_SETUP_GUIDE }))?;
                } else {
                    print!("{BLISS_SETUP_GUIDE}");
                }
                return Ok(());
            }
            let name = args
                .name
                .context("instance name is required (or pass --guide)")?;
            let iso = if args.iso.is_none() && args.disk.is_none() {
                let found = discover_isos(&paths);
                if found.len() == 1 {
                    if !json {
                        println!("using detected image {}", found[0].display());
                    }
                    Some(found[0].clone())
                } else {
                    None
                }
            } else {
                args.iso
            };
            let cfg = create_instance(
                &paths,
                CreateInstanceArgs {
                    name,
                    iso,
                    disk: args.disk,
                    disk_gib: args.disk_gib,
                    cpus: args.cpus,
                    memory_mib: args.memory_mib,
                    width: args.width,
                    height: args.height,
                    normal_dpi: args.normal_dpi,
                    desktop_dpi: args.desktop_dpi,
                    adb_port: args.adb_port,
                    gpu: args.gpu,
                    render_node: args.render_node,
                    default_mode: args.mode,
                },
            )?;
            if json {
                print_json(&serde_json::json!({ "ok": true, "instance": cfg }))?;
            } else {
                println!(
                    "created instance {:?} (gpu={}, {}x{}, adb=127.0.0.1:{})",
                    cfg.name, cfg.gpu, cfg.width, cfg.height, cfg.adb_port
                );
            }
        }
        Commands::Start {
            name,
            headless,
            no_audio,
        } => {
            let status = start_instance_daemon(&paths, &name, StartOptions { headless, no_audio })?;
            if json {
                print_json(&serde_json::json!({ "ok": true, "status": status }))?;
            } else {
                println!(
                    "started {:?} (qemu_pid={}, mode={}, adb={}, headless={})",
                    status.name, status.qemu_pid, status.mode, status.adb_serial, status.headless
                );
            }
        }
        Commands::Attach(args) => {
            attach_viewer(
                &paths,
                &args.name,
                ViewerOptions {
                    profile: args.profile,
                    keymap_on: args.keymap,
                    picker_on: args.picker,
                    exit_after_ms: args.exit_after_ms,
                    scripted_events: Vec::new(),
                },
            )?;
        }
        Commands::Run {
            name,
            profile,
            keymap,
            no_audio,
            stop_on_close,
        } => {
            let _status = start_instance_daemon(
                &paths,
                &name,
                StartOptions {
                    headless: false,
                    no_audio,
                },
            )?;
            let res = attach_viewer(
                &paths,
                &name,
                ViewerOptions {
                    profile,
                    keymap_on: keymap,
                    picker_on: false,
                    exit_after_ms: None,
                    scripted_events: Vec::new(),
                },
            );
            if stop_on_close {
                let _ = stop_instance(&paths, &name);
            }
            res?;
        }
        Commands::Stop { name } => {
            let msg = stop_instance(&paths, &name)?;
            if json {
                print_json(&serde_json::json!({ "ok": true, "message": msg }))?;
            } else {
                println!("{msg}");
            }
        }
        Commands::List => {
            let items = list_instances(&paths)?;
            if json {
                print_json(&serde_json::json!({ "ok": true, "instances": items }))?;
            } else if items.is_empty() {
                println!("no instances configured (run `droid install --guide` to get started)");
            } else {
                println!(
                    "{:<16} {:<9} {:<8} {:<9} {:<11} {:<6}",
                    "NAME", "STATE", "MODE", "GPU", "RES", "ADB"
                );
                for it in items {
                    let state = if it.running { "running" } else { "stopped" };
                    println!(
                        "{:<16} {:<9} {:<8} {:<9} {:<11} {:<6}",
                        it.name, state, it.mode, it.gpu, it.resolution, it.adb_port
                    );
                }
            }
        }
        Commands::Status { name } => {
            let Some(st) = live_status(&paths, &name) else {
                bail!("instance {name:?} is not running");
            };
            if json {
                print_json(&serde_json::json!({ "ok": true, "status": st }))?;
            } else {
                println!(
                    "name={} qemu_pid={} mode={} gpu={} {}x{} adb={} dbus={} scanout={}",
                    st.name,
                    st.qemu_pid,
                    st.mode,
                    st.gpu,
                    st.width,
                    st.height,
                    st.adb_serial,
                    st.dbus_addr,
                    st.has_scanout
                );
            }
        }
        Commands::Rm { name, force } => {
            remove_instance(&paths, &name, force)?;
            if json {
                print_json(&serde_json::json!({ "ok": true, "removed": name }))?;
            } else {
                println!("removed instance {name:?}");
            }
        }
        Commands::Snapshot { action } => {
            let backend = QemuBackend::default();
            match action {
                SnapshotCmd::Save { name, tag } => {
                    snapshot_save(&paths, &backend, &name, &tag)?;
                    if json {
                        print_json(
                            &serde_json::json!({ "ok": true, "instance": name, "saved": tag }),
                        )?;
                    } else {
                        println!("saved snapshot {tag:?} for {name:?}");
                    }
                }
                SnapshotCmd::Restore { name, tag } => {
                    snapshot_restore(&paths, &backend, &name, &tag)?;
                    if json {
                        print_json(
                            &serde_json::json!({ "ok": true, "instance": name, "restored": tag }),
                        )?;
                    } else {
                        println!("restored snapshot {tag:?} for {name:?}");
                    }
                }
                SnapshotCmd::List { name } => {
                    let snaps = snapshot_list(&paths, &backend, &name)?;
                    if json {
                        print_json(
                            &serde_json::json!({ "ok": true, "instance": name, "snapshots": snaps }),
                        )?;
                    } else if snaps.is_empty() {
                        println!("no snapshots for {name:?}");
                    } else {
                        println!("{:<4} {:<20} {:<12} DATE", "ID", "NAME", "SIZE");
                        for s in snaps {
                            println!("{:<4} {:<20} {:<12} {}", s.id, s.name, s.size, s.date);
                        }
                    }
                }
            }
        }
        Commands::Screenshot { name, output } => {
            let resp = ipc_call(
                &paths,
                &name,
                IpcRequest::Screenshot {
                    output: output.map(|p| p.display().to_string()),
                },
            )?;
            print_ipc_payload(resp, json)?;
        }
        Commands::UiTree { name } => {
            let resp = ipc_call(&paths, &name, IpcRequest::UiTree)?;
            print_ipc_payload(resp, json)?;
        }
        Commands::Tap {
            name,
            x,
            y,
            normalized,
        } => {
            let resp = ipc_call(&paths, &name, IpcRequest::Tap { x, y, normalized })?;
            print_ipc_payload(resp, json)?;
        }
        Commands::Swipe {
            name,
            x1,
            y1,
            x2,
            y2,
            duration_ms,
            normalized,
        } => {
            let resp = ipc_call(
                &paths,
                &name,
                IpcRequest::Swipe {
                    x1,
                    y1,
                    x2,
                    y2,
                    duration_ms,
                    normalized,
                },
            )?;
            print_ipc_payload(resp, json)?;
        }
        Commands::Type { name, text } => {
            let resp = ipc_call(&paths, &name, IpcRequest::TypeText { text })?;
            print_ipc_payload(resp, json)?;
        }
        Commands::Key { name, key } => {
            let resp = ipc_call(&paths, &name, IpcRequest::Key { key })?;
            print_ipc_payload(resp, json)?;
        }
        Commands::Mode { name, target } => {
            let req = match target.as_deref() {
                None => IpcRequest::Mode {
                    set: None,
                    toggle: false,
                },
                Some(s) if s.eq_ignore_ascii_case("toggle") => IpcRequest::Mode {
                    set: None,
                    toggle: true,
                },
                Some(s) => IpcRequest::Mode {
                    set: Some(s.parse::<DisplayMode>()?),
                    toggle: false,
                },
            };
            let resp = ipc_call(&paths, &name, req)?;
            print_ipc_payload(resp, json)?;
        }
        Commands::Apk { action } => match action {
            ApkCmd::Install { name, apk } => {
                let abs = std::fs::canonicalize(&apk)
                    .with_context(|| format!("resolve APK path {}", apk.display()))?;
                let resp = ipc_call(
                    &paths,
                    &name,
                    IpcRequest::ApkInstall {
                        path: abs.display().to_string(),
                    },
                )?;
                print_ipc_payload(resp, json)?;
            }
        },
        Commands::Launch {
            name,
            package,
            activity,
            freeform,
        } => {
            let resp = ipc_call(
                &paths,
                &name,
                IpcRequest::Launch {
                    package,
                    activity,
                    freeform,
                },
            )?;
            print_ipc_payload(resp, json)?;
        }
        Commands::Logcat {
            name,
            lines,
            filter,
        } => {
            let resp = ipc_call(&paths, &name, IpcRequest::Logcat { lines, filter })?;
            print_ipc_payload(resp, json)?;
        }
        Commands::ProfileInit { name, force } => {
            let dest = paths.profiles_dir().join(format!("{name}.toml"));
            if dest.exists() && !force {
                bail!(
                    "profile already exists at {} (pass --force to overwrite)",
                    dest.display()
                );
            }
            let mut profile = TouchProfile::default_fps_profile();
            profile.name = name;
            let body = toml::to_string_pretty(&profile).context("serialize default profile")?;
            write_atomic(&dest, body.as_bytes())?;
            if json {
                print_json(&serde_json::json!({ "ok": true, "path": dest.display().to_string() }))?;
            } else {
                println!("wrote starter profile to {}", dest.display());
            }
        }
        Commands::Supervise {
            name,
            headless,
            no_audio,
        } => {
            run_supervisor(&paths, &name, StartOptions { headless, no_audio })?;
        }
        Commands::ViewerDemo {
            width,
            height,
            mode,
            keymap,
            picker,
            exit_after_ms,
        } => {
            run_demo_viewer(
                width,
                height,
                mode,
                ViewerOptions {
                    profile: None,
                    keymap_on: keymap,
                    picker_on: picker,
                    exit_after_ms,
                    scripted_events: Vec::new(),
                },
            )?;
        }
    }

    Ok(())
}

fn run_default(paths: &AppPaths, json: bool) -> Result<()> {
    let items = list_instances(paths)?;
    if let Some(target) = items
        .iter()
        .find(|it| it.name == "main")
        .or_else(|| (items.len() == 1).then(|| &items[0]))
    {
        let _status = start_instance_daemon(
            paths,
            &target.name,
            StartOptions {
                headless: false,
                no_audio: false,
            },
        )?;
        return attach_viewer(paths, &target.name, ViewerOptions::default());
    }

    if !items.is_empty() {
        if json {
            return print_json(&serde_json::json!({ "ok": true, "instances": items }));
        }
        println!(
            "{:<16} {:<9} {:<8} {:<9} {:<11} {:<6}",
            "NAME", "STATE", "MODE", "GPU", "RES", "ADB"
        );
        for it in items {
            let state = if it.running { "running" } else { "stopped" };
            println!(
                "{:<16} {:<9} {:<8} {:<9} {:<11} {:<6}",
                it.name, state, it.mode, it.gpu, it.resolution, it.adb_port
            );
        }
        println!("\nRun an instance with: droid run <name>");
        return Ok(());
    }

    let isos = discover_isos(paths);
    if json {
        return print_json(&serde_json::json!({
            "ok": true,
            "instances": [],
            "detected_isos": isos,
            "guide": BLISS_SETUP_GUIDE,
        }));
    }

    if let Some(iso) = isos.first() {
        println!("No droid instances configured yet.");
        println!("Detected image: {}", iso.display());
        println!("\nCreate and launch your default instance:");
        println!("  droid install main --iso {}", iso.display());
        println!("  droid run main");
        println!("\nOr via Make:");
        println!("  make run ARGS=\"install main\"");
        println!("  make run");
    } else {
        print!("{BLISS_SETUP_GUIDE}");
    }
    Ok(())
}

fn ipc_call(paths: &AppPaths, name: &str, req: IpcRequest) -> Result<IpcPayload> {
    let sock = paths.control_socket(name);
    let resp = send_request(&sock, &req)?;
    if !resp.ok {
        bail!("{}", resp.error.unwrap_or_else(|| "request failed".into()));
    }
    resp.data.context("empty response payload from supervisor")
}

fn print_ipc_payload(payload: IpcPayload, json: bool) -> Result<()> {
    if json {
        print_json(&serde_json::json!({ "ok": true, "data": payload }))?;
        return Ok(());
    }
    match payload {
        IpcPayload::Ack { message } => println!("{message}"),
        IpcPayload::Status(st) => println!("{st:#?}"),
        IpcPayload::Screenshot {
            path,
            width,
            height,
            source,
        } => println!("{path} ({width}x{height}, source={source})"),
        IpcPayload::UiTree { xml } => println!("{xml}"),
        IpcPayload::Mode { mode } => println!("{mode}"),
        IpcPayload::Text { output } => println!("{output}"),
    }
    Ok(())
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    let out = serde_json::to_string_pretty(value).context("encode JSON output")?;
    println!("{out}");
    Ok(())
}
