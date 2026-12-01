use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub root: PathBuf,
    pub rclone_path: PathBuf,
    pub rclone_config_path: PathBuf,
    pub remote: String,
    pub dropbox_app_key: String,
    pub dropbox_token_path: PathBuf,
    pub device_id: String,
    #[serde(default)]
    pub ignored_paths: Vec<String>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).with_context(|| format!("read config {}", path.display()))?;
        let value: Self = serde_json::from_slice(&bytes).context("decode config")?;
        #[cfg(windows)]
        let value = {
            let rclone_path = resolve_windows_links(&value.rclone_path)?;
            Self {
                rclone_path,
                ..value
            }
        };
        value.validate()?;
        Ok(value)
    }

    pub fn validate(&self) -> Result<()> {
        if !self.root.is_absolute() {
            bail!("root must be an absolute path");
        }
        if self.rclone_path.as_os_str().is_empty() {
            bail!("rclone_path is required");
        }
        if !self.rclone_config_path.is_absolute() {
            bail!("rclone_config_path must be an absolute path");
        }
        if !self.remote.contains(':') {
            bail!("remote must be an rclone remote path");
        }
        if self.dropbox_app_key.trim().is_empty() {
            bail!("dropbox_app_key is required");
        }
        if !self.dropbox_token_path.is_absolute() {
            bail!("dropbox_token_path must be an absolute path");
        }
        if self.device_id.is_empty() {
            bail!("device_id is required");
        }
        Ok(())
    }
}

#[cfg(windows)]
fn resolve_windows_links(path: &Path) -> Result<PathBuf> {
    let mut resolved = path.to_path_buf();
    for _ in 0..8 {
        let metadata = fs::symlink_metadata(&resolved)
            .with_context(|| format!("inspect rclone executable {}", resolved.display()))?;
        if !metadata.file_type().is_symlink() {
            return Ok(resolved);
        }
        let target = fs::read_link(&resolved)
            .with_context(|| format!("read rclone link {}", resolved.display()))?;
        resolved = if target.is_absolute() {
            target
        } else {
            resolved
                .parent()
                .context("rclone link has no parent directory")?
                .join(target)
        };
    }
    bail!("rclone executable has too many symbolic-link levels")
}

pub fn default_config_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        let value = std::env::var_os("APPDATA").context("APPDATA is not set")?;
        Ok(PathBuf::from(value).join("cloud-storage-sync"))
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        Ok(PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("cloud-storage-sync"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(value) = std::env::var_os("XDG_CONFIG_HOME") {
            return Ok(PathBuf::from(value).join("cloud-storage-sync"));
        }
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        Ok(PathBuf::from(home)
            .join(".config")
            .join("cloud-storage-sync"))
    }
}
