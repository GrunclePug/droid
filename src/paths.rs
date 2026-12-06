//! XDG directory layout and atomic filesystem helpers.

use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Resolved XDG directories for `droid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    /// Optional explicit `--root` override (forwarded to detached supervisor subprocesses).
    pub root_override: Option<PathBuf>,
    /// Configuration root (`$XDG_CONFIG_HOME/droid` or `~/.config/droid`).
    pub config_dir: PathBuf,
    /// Persistent data root (`$XDG_DATA_HOME/droid` or `~/.local/share/droid`).
    pub data_dir: PathBuf,
    /// State and log root (`$XDG_STATE_HOME/droid` or `~/.local/state/droid`).
    pub state_dir: PathBuf,
    /// Runtime sockets root (`$XDG_RUNTIME_DIR/droid` or `/tmp/droid-<uid>`).
    pub runtime_dir: PathBuf,
}

impl AppPaths {
    /// Resolve paths from environment variables with standard XDG fallbacks.
    pub fn from_env() -> Result<Self> {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME environment variable is not set")?;

        let config_dir = xdg_dir("XDG_CONFIG_HOME", home.join(".config")).join("droid");
        let data_dir = xdg_dir("XDG_DATA_HOME", home.join(".local/share")).join("droid");
        let state_dir = xdg_dir("XDG_STATE_HOME", home.join(".local/state")).join("droid");
        let runtime_dir = match env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            Some(base) => PathBuf::from(base).join("droid"),
            None => PathBuf::from(format!("/tmp/droid-{}", current_uid_tag())),
        };

        Ok(Self {
            root_override: None,
            config_dir,
            data_dir,
            state_dir,
            runtime_dir,
        })
    }

    /// Construct isolated paths rooted at `root` (for tests and custom roots).
    pub fn from_root(root: &Path) -> Self {
        Self {
            root_override: Some(root.to_path_buf()),
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            runtime_dir: root.join("run"),
        }
    }

    /// Directory holding all instances (`<data_dir>/instances`).
    pub fn instances_dir(&self) -> PathBuf {
        self.data_dir.join("instances")
    }

    /// Directory holding a single named instance.
    pub fn instance_dir(&self, name: &str) -> PathBuf {
        self.instances_dir().join(name)
    }

    /// Config TOML file path for a named instance.
    pub fn instance_config_path(&self, name: &str) -> PathBuf {
        self.instance_dir(name).join("instance.toml")
    }

    /// Directory holding downloaded or imported base images (`<data_dir>/images`).
    pub fn images_dir(&self) -> PathBuf {
        self.data_dir.join("images")
    }

    /// Directory holding touch-mapper profiles (`<config_dir>/profiles`).
    pub fn profiles_dir(&self) -> PathBuf {
        self.config_dir.join("profiles")
    }

    /// Runtime directory for a running instance (`<runtime_dir>/<name>`).
    pub fn instance_runtime_dir(&self, name: &str) -> PathBuf {
        self.runtime_dir.join(name)
    }

    /// Unix control socket path for a running instance.
    pub fn control_socket(&self, name: &str) -> PathBuf {
        self.instance_runtime_dir(name).join("control.sock")
    }

    /// Private D-Bus socket path for a running instance's QEMU `-display dbus`.
    pub fn dbus_socket(&self, name: &str) -> PathBuf {
        self.instance_runtime_dir(name).join("dbus.sock")
    }

    /// Runtime metadata JSON file for a running instance.
    pub fn runtime_state_file(&self, name: &str) -> PathBuf {
        self.instance_runtime_dir(name).join("runtime.json")
    }

    /// Log directory for a named instance (`<state_dir>/logs/<name>`).
    pub fn instance_log_dir(&self, name: &str) -> PathBuf {
        self.state_dir.join("logs").join(name)
    }
}

fn xdg_dir(var: &str, fallback: PathBuf) -> PathBuf {
    match env::var_os(var) {
        Some(val) if !val.is_empty() => PathBuf::from(val),
        _ => fallback,
    }
}

fn current_uid_tag() -> String {
    env::var("UID")
        .or_else(|_| env::var("USER"))
        .unwrap_or_else(|_| String::from("user"))
}

/// Validate an instance or snapshot name (lowercase ASCII letters, digits, `-`, `_`).
pub fn validate_name(kind: &str, name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 48 {
        bail!("{kind} name {name:?} must be 1..=48 characters");
    }
    let mut chars = name.chars();
    let first = chars.next().expect("non-empty name verified above");
    if !first.is_ascii_alphanumeric() {
        bail!("{kind} name {name:?} must start with an ASCII letter or digit");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("{kind} name {name:?} may only contain ASCII letters, digits, '-' and '_'");
    }
    Ok(())
}

/// Write `bytes` to `dest` atomically via a temporary sibling file and rename.
pub fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dest
        .parent()
        .with_context(|| format!("path {} has no parent directory", dest.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("create directory {}", parent.display()))?;

    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("invalid file name in {}", dest.display()))?;
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));

    let mut file = File::create(&tmp_path)
        .with_context(|| format!("create temp file {}", tmp_path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("write temp file {}", tmp_path.display()))?;
    file.sync_all()
        .with_context(|| format!("sync temp file {}", tmp_path.display()))?;
    drop(file);

    fs::rename(&tmp_path, dest).with_context(|| {
        format!(
            "rename temp file {} to {}",
            tmp_path.display(),
            dest.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn validate_names() {
        let cases = [
            ("default", true),
            ("bliss-16_9", true),
            ("vm1", true),
            ("", false),
            ("-bad", false),
            ("../escape", false),
            ("a/b", false),
            ("with space", false),
        ];
        for (name, ok) in cases {
            assert_eq!(validate_name("instance", name).is_ok(), ok, "case {name:?}");
        }
    }

    #[test]
    fn atomic_write_replaces_existing_file() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("nested/config.toml");
        write_atomic(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        write_atomic(&target, b"second").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");
    }

    #[test]
    fn from_root_builds_expected_subpaths() {
        let paths = AppPaths::from_root(Path::new("/tmp/droid-test"));
        assert_eq!(
            paths.control_socket("game"),
            PathBuf::from("/tmp/droid-test/run/game/control.sock")
        );
        assert_eq!(
            paths.instance_config_path("game"),
            PathBuf::from("/tmp/droid-test/data/instances/game/instance.toml")
        );
    }
}
