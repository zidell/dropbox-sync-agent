use crate::config::Config;
use crate::model::LocalEntry;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path};
use std::time::UNIX_EPOCH;
use walkdir::WalkDir;

pub fn normalize_relative(path: &Path) -> Result<String> {
    if path.is_absolute() {
        bail!("relative path must not be absolute");
    }
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => parts.push(value.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => bail!("path escapes sync root"),
        }
    }
    if parts.is_empty() {
        bail!("relative path must not be empty");
    }
    Ok(parts.join("/"))
}

pub fn safe_local_path(root: &Path, relative: &str) -> Result<std::path::PathBuf> {
    let normalized = normalize_relative(Path::new(relative))?;
    Ok(normalized
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part)))
}

pub fn is_ignored(path: &str, ignored: &[String]) -> bool {
    path.ends_with(".cloud-storage-sync.tmp")
        || path.ends_with(".cloud-storage-sync.recovery")
        || ignored
            .iter()
            .any(|prefix| path == prefix || path.starts_with(&format!("{prefix}/")))
}

pub fn entry_from_path(root: &Path, path: &Path) -> Result<Option<LocalEntry>> {
    let relative = path
        .strip_prefix(root)
        .with_context(|| format!("{} is outside {}", path.display(), root.display()))?;
    if relative.as_os_str().is_empty() {
        return Ok(None);
    }
    let relative = normalize_relative(relative)?;
    let metadata = match fs::symlink_metadata(path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
    };
    if metadata.file_type().is_symlink() {
        bail!("symbolic links are not supported: {relative}");
    }
    let entry_type = if metadata.is_dir() {
        "directory"
    } else if metadata.is_file() {
        "file"
    } else {
        bail!("unsupported filesystem entry: {relative}");
    };
    let modified = metadata
        .modified()
        .with_context(|| format!("read modified time for {relative}"))?
        .duration_since(UNIX_EPOCH)
        .context("modified time precedes Unix epoch")?;
    let modified_unix_ns = i64::try_from(modified.as_nanos()).context("modified time overflow")?;
    Ok(Some(LocalEntry {
        path: relative,
        entry_type: entry_type.to_owned(),
        size: i64::try_from(metadata.len()).context("file size overflow")?,
        modified_unix_ns,
    }))
}

pub fn scan(config: &Config) -> Result<BTreeMap<String, LocalEntry>> {
    let root_metadata = fs::symlink_metadata(&config.root)
        .with_context(|| format!("inspect sync root {}", config.root.display()))?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        bail!("root must be a real directory, not a symlink");
    }
    let mut entries = BTreeMap::new();
    let walker = WalkDir::new(&config.root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.path() == config.root {
                return true;
            }
            entry
                .path()
                .strip_prefix(&config.root)
                .ok()
                .and_then(|path| normalize_relative(path).ok())
                .is_none_or(|path| !is_ignored(&path, &config.ignored_paths))
        });
    for item in walker {
        let item = item.context("walk sync root")?;
        if item.path() == config.root {
            continue;
        }
        let relative = normalize_relative(item.path().strip_prefix(&config.root)?)?;
        if is_ignored(&relative, &config.ignored_paths) {
            continue;
        }
        if let Some(entry) = entry_from_path(&config.root, item.path())? {
            entries.insert(relative, entry);
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn scan_returns_metadata_without_reading_contents() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("folder")).unwrap();
        fs::write(root.path().join("folder").join("item.txt"), b"data").unwrap();
        let config = Config {
            root: root.path().to_path_buf(),
            rclone_path: "rclone".into(),
            rclone_config_path: root.path().join("rclone.conf"),
            remote: "remote:".into(),
            dropbox_app_key: "key".into(),
            dropbox_token_path: root.path().join("token.json"),
            device_id: "device".into(),
            ignored_paths: vec![],
        };
        let entries = scan(&config).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries["folder/item.txt"].size, 4);
    }

    #[test]
    fn internal_transfer_files_are_always_ignored() {
        assert!(is_ignored("photos/large.jpg.cloud-storage-sync.tmp", &[]));
        assert!(is_ignored(
            "apps/script.ahk.cloud-storage-sync.recovery",
            &[]
        ));
    }
}
