# droid

Lightweight Linux/Wayland Android sandbox and BlueStacks alternative written in pure Rust.

## Overview

`droid` runs isolated x86_64 Android virtual machines on Linux/Wayland using QEMU/KVM (`virtio-gpu`, `virtio-input`, `virtio-sound-pci`, and `-display dbus`) with a zero-copy Wayland viewer, live Normal <-> Desktop Mode switching, a deterministic keyboard/mouse touch-mapper, and a structured Unix-socket + JSON CLI for human and coding-agent app development. It ships as a single pure-Rust binary (`unsafe_code = "forbid"`) with zero C/C++ compile dependencies and no bundled proprietary Android binaries.

## Features

* **Zero-copy Wayland viewer**: Presents QEMU `-display dbus` DMA-BUF scanouts directly via `zwp_linux_dmabuf_v1` with a `wl_shm` fallback for headless software compositors and a stacked `wl_shm` HUD overlay subsurface.
* **Hardware 3D acceleration**: Drives `virtio-vga-gl` with Venus Vulkan / VirGL OpenGL ES on KVM hosts, PipeWire audio via `virtio-sound-pci`, and bidirectional clipboard sync.
* **Live Normal <-> Desktop Mode**: Toggles a running Android instance in place between fullscreen Normal Mode and freeform Desktop Mode (density, freeform windows, and Bliss OS dock/taskbar) without rebooting.
* **Dual-mode input and touch-mapper**: Supports full passthrough keyboard/mouse in both modes plus Normal-mode TOML profiles (`tap`, `hold`, `swipe`, `wasd_stick`, `pinch_zoom`, and pointer-lock `mouse_look` with automatic touch-anchor recentering), read-only HUD hints, and a click-to-copy normalized `(x, y)` coordinate picker.
* **Headless attach/detach and snapshots**: Runs instances headlessly in the background with per-instance private D-Bus sockets, live viewer attach/detach, and offline QCOW2 snapshots (`save`, `restore`, `list`).
* **Agent-ready control plane**: Exposes a per-instance Unix control socket and `--json` CLI for `screenshot`, `ui-tree`, `tap`, `swipe`, `type`, `key`, `mode`, `apk install`, `launch`, and `logcat`.
* **Pure Rust single binary**: Built with `edition = "2024"`, `unsafe_code = "forbid"`, pure-Rust Wayland (`wayland-client`, `smithay-client-toolkit`), pure-Rust XKB (`kbvm`), and pure-Rust D-Bus (`zbus`).

## Installation

### Requirements

* Rust `1.100.1` or newer and GNU Make
* Linux host with `/dev/kvm`, `/dev/udmabuf`, and a Wayland compositor
* QEMU with D-Bus display, `virtio-gpu` GL (`virglrenderer`), and PipeWire audio (`qemu-base`, `qemu-ui-dbus`, `qemu-ui-opengl`, `qemu-hw-display-virtio-gpu*`, `qemu-hw-display-virtio-vga*`, `qemu-audio-pipewire`)
* `edk2-ovmf` (for BYO UEFI disk images), `android-tools` (`adb`), `bsdtar`, `mkfs.ext4`, and `dbus-daemon`

### Build

```sh
git clone https://github.com/grunclepug/droid
cd droid
make build
```

Optionally install to `/usr/local/bin`:

```sh
sudo make install
```

## Usage

Print guided instructions for downloading and verifying a BYO Bliss OS x86_64 image:

```sh
droid install --guide
```

Create an instance from a verified Bliss OS ISO (if a single `.iso` is in `$XDG_DATA_HOME/droid/images/`, `--iso` can be omitted), start it, and open the Wayland viewer:

```sh
droid install main --iso /path/to/Bliss-v16.9.7-x86_64-OFFICIAL-gapps-20241011.iso
droid
```

Running `droid` (or `make run`) with no arguments launches `main` (or the sole configured instance), lists instances if several exist, or prints setup instructions when none are configured yet.

Run headlessly for automation or coding agents, then attach a viewer later:

```sh
droid start main --headless --json
droid status main --json
droid screenshot main -o screen.png --json
droid ui-tree main --json
droid tap main 0.5 0.5 --normalized --json
droid mode main desktop --json
droid apk install main app.apk --json
droid launch main com.android.settings --json
droid attach main --keymap
droid stop main
```

Manage offline QCOW2 snapshots while an instance is stopped:

```sh
droid snapshot save main clean
droid snapshot list main
droid snapshot restore main clean
```

### Viewer Keybindings

Hotkeys avoid `Alt` so they do not conflict with `stream` window manager bindings.

| Key | Action |
|---|---|
| `Ctrl+Shift+M` | Toggle live Normal <-> Desktop Mode |
| `Ctrl+Shift+K` | Toggle touch-mapper on/off in Normal Mode |
| `Ctrl+Shift+H` | Toggle read-only HUD overlay |
| `Ctrl+Shift+P` | Toggle click-to-copy normalized `(x, y)` coordinate picker |
| `F8` | Toggle pointer-lock FPS mouse-look (profile configurable) |
| `Esc` | Exit coordinate picker or release pointer lock |

### Configuration

Instance configuration lives in `$XDG_DATA_HOME/droid/instances/<name>/instance.toml` and touch-mapper profiles in `$XDG_CONFIG_HOME/droid/profiles/<name>.toml`.

| Variable | Flag | Default | Description |
|---|---|---|---|
| `XDG_CONFIG_HOME` | — | `~/.config` | Base directory for `droid/profiles/` |
| `XDG_DATA_HOME` | — | `~/.local/share` | Base directory for `droid/instances/` and `droid/images/` |
| `XDG_STATE_HOME` | — | `~/.local/state` | Base directory for per-instance QEMU and supervisor logs |
| `XDG_RUNTIME_DIR` | — | `/tmp/droid-<uid>` | Base directory for per-instance `control.sock` and `dbus.sock` |
| `RUST_LOG` | — | `warn` | Log level filter written to stderr |
| — | `--json` | `false` | Emit structured JSON output for CLI commands |
| — | `--gpu` | `venus` | Virtual GPU mode on `install` (`venus`, `virgl`, `software`) |
| — | `--cpus` | `8` | Virtual CPU count on `install` |
| — | `--memory-mib` | `6144` | Guest RAM in MiB on `install` |
| — | `--width` / `--height` | `1920` / `1080` | Virtual display resolution on `install` |
| — | `--normal-dpi` / `--desktop-dpi` | `240` / `160` | Android density applied on live Normal <-> Desktop switching |
| — | `--adb-port` | auto (`5555+`) | Localhost TCP port forwarded to guest ADB `5555` |

## Touch-Mapper Profiles

Generate a starter TOML profile in `$XDG_CONFIG_HOME/droid/profiles/`:

```sh
droid profile-init shooter
```

Use `Ctrl+Shift+P` inside the viewer to hover over any on-screen control and left-click to copy `x = 0.xxxx, y = 0.xxxx` directly to the host clipboard. Profiles support `[[tap]]`, `[[hold]]`, `[[swipe]]`, `[[wasd_stick]]`, `[[pinch_zoom]]`, and `[mouse_look]`.

Unknown keys in a profile or in `instance.toml` are errors, so a misspelled setting is reported instead of ignored.

## Agent & Automation Control Plane

Every running instance binds `$XDG_RUNTIME_DIR/droid/<name>/control.sock` serving newline-delimited JSON requests. All automation subcommands (`status`, `screenshot`, `ui-tree`, `tap`, `swipe`, `type`, `key`, `mode`, `apk install`, `launch`, `logcat`, `stop`) communicate over this socket and accept `--json` for deterministic machine parsing.

## Development

```sh
make run ARGS="list"
make test
make fmt
make lint
make vuln    # cargo audit
make ci      # fmt-check, lint, test, vuln
make build
make clean
```

`make test` includes viewer tests in a private headless Wayland session. They need `river`, `swm` (from `stream`), `grim`, and `dbus-daemon`, and fail if one is missing. Set `DROID_SKIP_HEADLESS=1` to skip them.

## Contributing

Fork the repository and open a pull request.

## License

MIT. See [LICENSE](LICENSE).

## Author

Chad Humphries | [Website](https://grunclepug.com/) | [GitHub](https://github.com/GrunclePug) | [More projects](https://github.com/GrunclePug?tab=repositories)
