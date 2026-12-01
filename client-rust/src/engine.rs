use crate::config::Config;
use crate::dropbox::{Changes, DropboxApi, LongpollClient, remote_name};
use crate::model::{Event, LocalChange, LocalChangeKind, LocalEntry, PendingLocal, RemoteEntry};
use crate::scanner::{entry_from_path, is_ignored, normalize_relative, safe_local_path, scan};
use crate::store::Store;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use time::OffsetDateTime;
use time::format_description;
use walkdir::WalkDir;

#[derive(Debug, Serialize)]
pub struct RunResult {
    pub initialized: bool,
    pub remote_events: usize,
    pub local_changes: usize,
    pub cursor: String,
}

pub struct Engine {
    pub config: Config,
    pub store: Store,
    dropbox: DropboxApi,
    app_key: String,
}

impl Engine {
    pub fn new(config: Config, store: Store) -> Result<Self> {
        let dropbox = DropboxApi::new(&config)?;
        let app_key = config.dropbox_app_key.clone();
        Ok(Self {
            config,
            store,
            dropbox,
            app_key,
        })
    }

    pub fn full_cycle(&mut self) -> Result<RunResult> {
        if !self.store.initialized()? {
            let current = scan(&self.config)?;
            let mut snapshot = self.dropbox.snapshot()?;
            canonicalize_remote_entries(&mut snapshot.entries, current.keys())?;
            validate_initial_alignment(&current, &snapshot.entries)?;
            self.store.replace_local(&current)?;
            self.store.replace_remote(&snapshot.entries)?;
            self.store.set_cursor(&snapshot.cursor)?;
            return Ok(RunResult {
                initialized: true,
                remote_events: 0,
                local_changes: 0,
                cursor: snapshot.cursor,
            });
        }
        self.finish_pending()?;
        let remote_events = self.poll_remote()?;
        let local_changes = self.poll_local()?;
        Ok(RunResult {
            initialized: false,
            remote_events,
            local_changes,
            cursor: self.cursor()?,
        })
    }

    pub fn poll_local(&mut self) -> Result<usize> {
        self.finish_pending()?;
        let current = scan(&self.config)?;
        let baseline = self.store.local_all()?;
        let changes = diff_local(&baseline, &current);
        let local_changes = changes.len();
        self.apply_local_changes(changes)?;
        Ok(local_changes)
    }

    pub fn cursor(&self) -> Result<String> {
        self.store
            .cursor()?
            .context("Dropbox cursor is not initialized")
    }

    pub fn longpoll_client(&self) -> Result<LongpollClient> {
        self.dropbox.longpoll_client()
    }

    pub fn poll_remote(&mut self) -> Result<usize> {
        self.finish_pending()?;
        let cursor = self.cursor()?;
        match self.dropbox.changes(&cursor)? {
            Changes::Reset => {
                self.reconcile_snapshot()?;
                Ok(0)
            }
            Changes::Entries { mut events, cursor } => {
                let known = self.store.local_all()?;
                let case_map = canonical_case_map(known.keys())?;
                for event in &mut events {
                    canonicalize_remote_event(event, &case_map);
                }
                for event in &events {
                    self.apply_remote_event(event)?;
                }
                self.store.set_cursor(&cursor)?;
                Ok(events.len())
            }
        }
    }

    pub fn process_paths(&mut self, paths: &BTreeSet<PathBuf>) -> Result<usize> {
        self.finish_pending()?;
        let mut current = BTreeMap::new();
        let mut candidate_paths = BTreeSet::new();
        for absolute in paths {
            let relative_path = match absolute.strip_prefix(&self.config.root) {
                Ok(path) if !path.as_os_str().is_empty() => path,
                _ => continue,
            };
            let relative = normalize_relative(relative_path)?;
            if is_ignored(&relative, &self.config.ignored_paths) {
                continue;
            }
            for entry in self.store.local_with_prefix(&relative)? {
                candidate_paths.insert(entry.path);
            }
            match fs::symlink_metadata(absolute) {
                Ok(metadata) if metadata.is_dir() => {
                    for item in WalkDir::new(absolute).follow_links(false) {
                        let item = item.context("walk changed directory")?;
                        if let Some(entry) = entry_from_path(&self.config.root, item.path())?
                            && !is_ignored(&entry.path, &self.config.ignored_paths)
                        {
                            candidate_paths.insert(entry.path.clone());
                            current.insert(entry.path.clone(), entry);
                        }
                    }
                }
                Ok(_) => {
                    if let Some(entry) = entry_from_path(&self.config.root, absolute)? {
                        candidate_paths.insert(entry.path.clone());
                        current.insert(entry.path.clone(), entry);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    candidate_paths.insert(relative);
                }
                Err(error) => return Err(error).context("inspect changed path"),
            }
        }
        let mut before = BTreeMap::new();
        for path in &candidate_paths {
            if let Some(entry) = self.store.local(path)? {
                before.insert(path.clone(), entry);
            }
        }
        let changes = diff_local(&before, &current);
        let count = changes.len();
        self.apply_local_changes(changes)?;
        Ok(count)
    }

    fn finish_pending(&mut self) -> Result<()> {
        if let Some(pending) = self.store.pending_remote()? {
            let live = self.dropbox.metadata(&pending.path)?;
            let old_remote = self.store.remote(&pending.path)?;
            let event = remote_event(&pending.path, live, old_remote.as_ref());
            if event != pending {
                self.store.set_pending_remote(&event)?;
            }
            if !remote_event_applied(&self.config.root, &event)? {
                self.preserve_local_change(&event)?;
                self.apply_remote_transport(&event)?;
            }
            self.update_local_baseline_from_disk(&event.path)?;
            self.update_remote_baseline(&event.path, event.entry.as_ref())?;
            if event.kind == "rmdir" {
                self.clear_directory_baselines(&event.path)?;
            }
            self.store.clear_pending_remote()?;
        }
        if let Some(pending) = self.store.pending_local()? {
            let kind = match pending.kind.as_str() {
                "upsert" => LocalChangeKind::Upsert,
                "mkdir" => LocalChangeKind::Mkdir,
                "delete" => LocalChangeKind::Delete,
                "rmdir" => LocalChangeKind::Rmdir,
                value => bail!("unsupported pending local kind {value:?}"),
            };
            let change = LocalChange {
                kind,
                path: pending.path.clone(),
                before: pending.before.clone(),
                entry: pending.entry.clone(),
            };
            let live = self.dropbox.metadata(&pending.path)?;
            let baseline = self.store.remote(&pending.path)?;
            let completed = self.pending_matches_remote(&pending, live.as_ref())?;
            if !remote_equal(baseline.as_ref(), live.as_ref()) && !completed {
                self.store.clear_pending_local()?;
                let kind = match live.as_ref().map(|entry| entry.entry_type.as_str()) {
                    Some("directory") => "mkdir",
                    Some(_) => "upsert",
                    None => "delete",
                };
                self.apply_remote_event(&Event {
                    kind: kind.to_owned(),
                    path: pending.path,
                    entry: live,
                })?;
                return Ok(());
            }
            if !completed {
                self.apply_local_transport(&change)?;
            }
            let entry = self.dropbox.metadata(&pending.path)?;
            self.update_remote_baseline(&pending.path, entry.as_ref())?;
            match &pending.entry {
                Some(value) => self.store.put_local(value)?,
                None => self.store.delete_local(&pending.path)?,
            }
            self.store.clear_pending_local()?;
        }
        Ok(())
    }

    fn apply_local_changes(&mut self, changes: Vec<LocalChange>) -> Result<()> {
        for change in changes {
            let baseline = self.store.remote(&change.path)?;
            let live = self.dropbox.metadata(&change.path)?;
            if !remote_equal(baseline.as_ref(), live.as_ref()) {
                let kind = match live.as_ref().map(|entry| entry.entry_type.as_str()) {
                    Some("directory") => "mkdir",
                    Some(_) => "upsert",
                    None => "delete",
                };
                self.apply_remote_event(&Event {
                    kind: kind.to_owned(),
                    path: change.path,
                    entry: live,
                })?;
                continue;
            }
            let pending = PendingLocal {
                kind: change.kind.as_str().to_owned(),
                path: change.path.clone(),
                before: change.before.clone(),
                entry: change.entry.clone(),
            };
            self.store.set_pending_local(&pending)?;
            self.apply_local_transport(&change)?;
            let remote = self.dropbox.metadata(&change.path)?;
            self.update_remote_baseline(&change.path, remote.as_ref())?;
            match &change.entry {
                Some(entry) => self.store.put_local(entry)?,
                None => self.store.delete_local(&change.path)?,
            }
            self.store.clear_pending_local()?;
        }
        Ok(())
    }

    fn apply_remote_event(&mut self, event: &Event) -> Result<()> {
        let old_remote = self.store.remote(&event.path)?;
        if remote_equal(old_remote.as_ref(), event.entry.as_ref()) {
            return Ok(());
        }
        let event = remote_event(&event.path, event.entry.clone(), old_remote.as_ref());
        self.preserve_local_change(&event)?;
        self.store.set_pending_remote(&event)?;
        self.apply_remote_transport(&event)?;
        self.update_local_baseline_from_disk(&event.path)?;
        self.update_remote_baseline(&event.path, event.entry.as_ref())?;
        if event.kind == "rmdir" {
            self.clear_directory_baselines(&event.path)?;
        }
        self.store.clear_pending_remote()?;
        Ok(())
    }

    fn preserve_local_change(&self, event: &Event) -> Result<()> {
        if event.kind == "rmdir" {
            return self.preserve_changed_directory(&event.path);
        }
        let current = entry_from_path(
            &self.config.root,
            &safe_local_path(&self.config.root, &event.path)?,
        )?;
        let baseline = self.store.local(&event.path)?;
        if local_changed(current.as_ref(), baseline.as_ref()) {
            self.preserve_conflict(&event.path)?;
        }
        Ok(())
    }

    fn reconcile_snapshot(&mut self) -> Result<()> {
        let mut snapshot = self.dropbox.snapshot()?;
        let known = self.store.local_all()?;
        canonicalize_remote_entries(&mut snapshot.entries, known.keys())?;
        let old_remote = self.store.remote_all()?;
        let new_remote = snapshot
            .entries
            .iter()
            .cloned()
            .map(|entry| (entry.path.clone(), entry))
            .collect::<BTreeMap<_, _>>();
        let paths = old_remote
            .keys()
            .chain(new_remote.keys())
            .cloned()
            .collect::<BTreeSet<_>>();
        let mut events = Vec::new();
        for path in paths {
            if remote_equal(old_remote.get(&path), new_remote.get(&path)) {
                continue;
            }
            let entry = new_remote.get(&path).cloned();
            let kind = match entry.as_ref().map(|value| value.entry_type.as_str()) {
                Some("directory") => "mkdir",
                Some(_) => "upsert",
                None if old_remote.get(&path).is_some_and(RemoteEntry::is_directory) => "rmdir",
                None => "delete",
            };
            events.push(Event {
                kind: kind.to_owned(),
                path,
                entry,
            });
        }
        events.sort_by(|left, right| event_order(left).cmp(&event_order(right)));
        for event in &events {
            self.apply_remote_event(event)?;
        }
        self.store.replace_remote(&snapshot.entries)?;
        self.store.set_cursor(&snapshot.cursor)?;
        Ok(())
    }

    fn apply_local_transport(&self, change: &LocalChange) -> Result<()> {
        let local = safe_local_path(&self.config.root, &change.path)?;
        let remote = self.remote_path(&change.path);
        if let (Some(before), Some(after)) = (&change.before, &change.entry)
            && before.entry_type != after.entry_type
        {
            let remove = if before.is_directory() {
                "purge"
            } else {
                "deletefile"
            };
            let _ = self.rclone(&[remove, &remote]);
        }
        match change.kind {
            LocalChangeKind::Upsert => self.rclone(&["copyto", &local.to_string_lossy(), &remote]),
            LocalChangeKind::Mkdir => self.rclone(&["mkdir", &remote]),
            LocalChangeKind::Delete => self.rclone(&["deletefile", &remote]),
            LocalChangeKind::Rmdir => self.rclone(&["purge", &remote]),
        }
    }

    fn apply_remote_transport(&self, event: &Event) -> Result<()> {
        let local = safe_local_path(&self.config.root, &event.path)?;
        let remote = self.remote_path(&event.path);
        match event.kind.as_str() {
            "upsert" => {
                let entry = event
                    .entry
                    .as_ref()
                    .context("remote upsert is missing file metadata")?;
                if let Some(parent) = local.parent() {
                    fs::create_dir_all(parent)?;
                }
                remove_incompatible(&local, false)?;
                let temporary =
                    PathBuf::from(format!("{}.cloud-storage-sync.tmp", local.display()));
                if !download_matches(&temporary, entry)? {
                    let _ = fs::remove_file(&temporary);
                    self.rclone(&["copyto", &remote, &temporary.to_string_lossy()])?;
                }
                if !download_matches(&temporary, entry)? {
                    bail!(
                        "downloaded file does not match Dropbox metadata for {}",
                        event.path
                    );
                }
                replace_downloaded_file(&temporary, &local, entry)?;
                Ok(())
            }
            "mkdir" => {
                remove_incompatible(&local, true)?;
                fs::create_dir_all(local)?;
                Ok(())
            }
            "delete" => remove_if_exists(&local, false),
            "rmdir" => remove_tree_if_exists(&local),
            kind => bail!("unsupported event kind {kind:?}"),
        }
    }

    fn preserve_changed_directory(&self, path: &str) -> Result<()> {
        let local = safe_local_path(&self.config.root, path)?;
        if !local.is_dir() {
            return Ok(());
        }
        let baseline = self
            .store
            .local_with_prefix(path)?
            .into_iter()
            .map(|entry| (entry.path.clone(), entry))
            .collect::<BTreeMap<_, _>>();
        let mut current = BTreeMap::new();
        for item in WalkDir::new(&local).follow_links(false) {
            let item = item?;
            if let Some(entry) = entry_from_path(&self.config.root, item.path())? {
                current.insert(entry.path.clone(), entry);
            }
        }
        if diff_local(&baseline, &current).is_empty() {
            return Ok(());
        }
        fs::rename(&local, conflict_path(&local, &self.config.device_id, true)?)?;
        Ok(())
    }

    fn preserve_conflict(&self, path: &str) -> Result<()> {
        let local = safe_local_path(&self.config.root, path)?;
        let metadata = match fs::metadata(&local) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if metadata.is_dir() {
            return Ok(());
        }
        fs::rename(
            &local,
            conflict_path(&local, &self.config.device_id, false)?,
        )?;
        Ok(())
    }

    fn update_local_baseline_from_disk(&self, path: &str) -> Result<()> {
        let local = safe_local_path(&self.config.root, path)?;
        match entry_from_path(&self.config.root, &local)? {
            Some(entry) => self.store.put_local(&entry),
            None => self.store.delete_local(path),
        }
    }

    fn update_remote_baseline(&self, path: &str, entry: Option<&RemoteEntry>) -> Result<()> {
        match entry {
            Some(value) => self.store.put_remote(path, value),
            None => self.store.delete_remote(path),
        }
    }

    fn clear_directory_baselines(&self, path: &str) -> Result<()> {
        for entry in self.store.local_with_prefix(path)? {
            self.store.delete_local(&entry.path)?;
            self.store.delete_remote(&entry.path)?;
        }
        Ok(())
    }

    fn pending_matches_remote(
        &self,
        pending: &PendingLocal,
        remote: Option<&RemoteEntry>,
    ) -> Result<bool> {
        match (pending.entry.as_ref(), remote) {
            (None, None) => Ok(true),
            (Some(local), Some(remote)) if local.is_directory() => Ok(remote.is_directory()),
            (Some(local), Some(remote)) if !remote.is_directory() && local.size == remote.size => {
                let Some(hash) = remote.hash.as_ref() else {
                    return Ok(false);
                };
                if hash.algorithm != "dropbox-content-hash" {
                    return Ok(false);
                }
                let path = safe_local_path(&self.config.root, &pending.path)?;
                Ok(dropbox_content_hash(&path)? == hash.value)
            }
            _ => Ok(false),
        }
    }

    fn remote_path(&self, path: &str) -> String {
        if self.config.remote.ends_with(':') || self.config.remote.ends_with('/') {
            format!("{}{path}", self.config.remote)
        } else {
            format!("{}/{path}", self.config.remote)
        }
    }

    fn rclone(&self, arguments: &[&str]) -> Result<()> {
        let remote = remote_name(&self.config.remote)?;
        let prefix = remote
            .chars()
            .map(|value| {
                if value.is_ascii_alphanumeric() {
                    value.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect::<String>();
        let mut command = Command::new(&self.config.rclone_path);
        let token = read_private_value(&self.config.dropbox_token_path, "Dropbox OAuth token")?;
        command
            .arg("--config")
            .arg(&self.config.rclone_config_path)
            .args(arguments)
            .env(format!("RCLONE_CONFIG_{prefix}_CLIENT_ID"), &self.app_key)
            .env(format!("RCLONE_CONFIG_{prefix}_TOKEN"), token);
        hide_child_window(&mut command);
        let output = command.output().context("start rclone")?;
        if !output.status.success() {
            bail!(
                "rclone {}: {}",
                arguments.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }
}

fn read_private_value(path: &Path, label: &str) -> Result<String> {
    let value = fs::read_to_string(path)
        .with_context(|| format!("read {label} {}", path.display()))?
        .trim()
        .to_owned();
    if value.is_empty() {
        bail!("{label} is empty");
    }
    Ok(value)
}

fn canonical_case_map<'a>(
    paths: impl Iterator<Item = &'a String>,
) -> Result<BTreeMap<String, String>> {
    let mut result = BTreeMap::new();
    for path in paths {
        let folded = path.to_ascii_lowercase();
        if let Some(existing) = result.insert(folded, path.clone())
            && existing != *path
        {
            bail!(
                "local paths differ only by ASCII case and cannot both sync to Dropbox: {existing}, {path}"
            );
        }
    }
    Ok(result)
}

fn canonicalize_path(path: &str, case_map: &BTreeMap<String, String>) -> String {
    if let Some(canonical) = case_map.get(&path.to_ascii_lowercase()) {
        return canonical.clone();
    }
    let mut prefix = path;
    while let Some(index) = prefix.rfind('/') {
        prefix = &prefix[..index];
        if let Some(canonical) = case_map.get(&prefix.to_ascii_lowercase()) {
            return format!("{canonical}{}", &path[index..]);
        }
    }
    path.to_owned()
}

fn canonicalize_remote_event(event: &mut Event, case_map: &BTreeMap<String, String>) {
    let path = canonicalize_path(&event.path, case_map);
    event.path = path.clone();
    if let Some(entry) = &mut event.entry {
        entry.path = path;
    }
}

fn canonicalize_remote_entries<'a>(
    entries: &mut [RemoteEntry],
    known_paths: impl Iterator<Item = &'a String>,
) -> Result<()> {
    let case_map = canonical_case_map(known_paths)?;
    let mut seen = BTreeMap::new();
    for entry in entries {
        entry.path = canonicalize_path(&entry.path, &case_map);
        let folded = entry.path.to_ascii_lowercase();
        if let Some(existing) = seen.insert(folded, entry.path.clone())
            && existing != entry.path
        {
            bail!(
                "Dropbox paths differ only by ASCII case after canonicalization: {existing}, {}",
                entry.path
            );
        }
    }
    Ok(())
}

fn validate_initial_alignment(
    local: &BTreeMap<String, LocalEntry>,
    remote: &[RemoteEntry],
) -> Result<()> {
    let remote = remote
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect::<BTreeMap<_, _>>();
    let paths = local
        .keys()
        .map(String::as_str)
        .chain(remote.keys().copied())
        .collect::<BTreeSet<_>>();
    let mut mismatches = Vec::new();
    for path in paths {
        let aligned = match (local.get(path), remote.get(path)) {
            (Some(left), Some(right)) => {
                left.entry_type == right.entry_type
                    && (left.is_directory() || left.size == right.size)
            }
            (None, None) => true,
            _ => false,
        };
        if !aligned {
            mismatches.push(path);
            if mismatches.len() == 10 {
                break;
            }
        }
    }
    if !mismatches.is_empty() {
        bail!(
            "the initial Dropbox download and local tree are not aligned (first mismatches: {})",
            mismatches.join(", ")
        );
    }
    Ok(())
}

pub fn diff_local(
    before: &BTreeMap<String, LocalEntry>,
    after: &BTreeMap<String, LocalEntry>,
) -> Vec<LocalChange> {
    let paths = before
        .keys()
        .chain(after.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut changes = Vec::new();
    for path in paths {
        let old = before.get(&path);
        let new = after.get(&path);
        if matches!((old, new), (Some(left), Some(right)) if left.content_equal(right)) {
            continue;
        }
        let kind = match new {
            Some(entry) if entry.is_directory() => LocalChangeKind::Mkdir,
            Some(_) => LocalChangeKind::Upsert,
            None if old.is_some_and(LocalEntry::is_directory) => LocalChangeKind::Rmdir,
            None => LocalChangeKind::Delete,
        };
        changes.push(LocalChange {
            kind,
            path,
            before: old.cloned(),
            entry: new.cloned(),
        });
    }
    changes.sort_by(|left, right| {
        left.kind.rank().cmp(&right.kind.rank()).then_with(|| {
            if left.kind == LocalChangeKind::Rmdir {
                right
                    .path
                    .matches('/')
                    .count()
                    .cmp(&left.path.matches('/').count())
            } else {
                left.path.cmp(&right.path)
            }
        })
    });
    changes
}

fn local_changed(current: Option<&LocalEntry>, baseline: Option<&LocalEntry>) -> bool {
    match (current, baseline) {
        (None, None) => false,
        (Some(left), Some(right)) => !left.content_equal(right),
        _ => true,
    }
}

fn remote_equal(left: Option<&RemoteEntry>, right: Option<&RemoteEntry>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => left.content_equal(right),
        _ => false,
    }
}

fn remote_event(path: &str, entry: Option<RemoteEntry>, old_remote: Option<&RemoteEntry>) -> Event {
    let kind = match entry.as_ref() {
        Some(value) if value.is_directory() => "mkdir",
        Some(_) => "upsert",
        None if old_remote.is_some_and(RemoteEntry::is_directory) => "rmdir",
        None => "delete",
    };
    Event {
        kind: kind.to_owned(),
        path: path.to_owned(),
        entry,
    }
}

fn download_matches(path: &Path, entry: &RemoteEntry) -> Result<bool> {
    let metadata = match fs::metadata(path) {
        Ok(value) => value,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() || metadata.len() != entry.size as u64 {
        return Ok(false);
    }
    let Some(hash) = &entry.hash else {
        return Ok(true);
    };
    if hash.algorithm != "dropbox-content-hash" {
        return Ok(false);
    }
    Ok(dropbox_content_hash(path)? == hash.value)
}

fn remote_event_applied(root: &Path, event: &Event) -> Result<bool> {
    let local = safe_local_path(root, &event.path)?;
    match event.kind.as_str() {
        "upsert" => event
            .entry
            .as_ref()
            .context("remote upsert is missing file metadata")
            .and_then(|entry| download_matches(&local, entry)),
        "mkdir" => Ok(local.is_dir()),
        "delete" | "rmdir" => match fs::symlink_metadata(local) {
            Ok(_) => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error.into()),
        },
        kind => bail!("unsupported event kind {kind:?}"),
    }
}

fn replace_downloaded_file(
    temporary: &Path,
    destination: &Path,
    entry: &RemoteEntry,
) -> Result<()> {
    if !destination.is_file() {
        fs::rename(temporary, destination)?;
        return Ok(());
    }
    match fs::remove_file(destination) {
        Ok(()) => {
            fs::rename(temporary, destination)?;
            remove_recovery_file(destination)?;
            Ok(())
        }
        Err(error) if is_windows_replace_blocked(&error) => {
            replace_file_contents(temporary, destination, entry)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
fn is_windows_replace_blocked(error: &io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    matches!(
        error.raw_os_error(),
        Some(ERROR_ACCESS_DENIED) | Some(ERROR_SHARING_VIOLATION)
    )
}

#[cfg(not(windows))]
fn is_windows_replace_blocked(_error: &io::Error) -> bool {
    false
}

fn recovery_path(destination: &Path) -> PathBuf {
    PathBuf::from(format!(
        "{}.cloud-storage-sync.recovery",
        destination.display()
    ))
}

fn remove_recovery_file(destination: &Path) -> Result<()> {
    match fs::remove_file(recovery_path(destination)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn replace_file_contents(temporary: &Path, destination: &Path, entry: &RemoteEntry) -> Result<()> {
    let recovery = recovery_path(destination);
    if !recovery.exists() {
        fs::copy(destination, &recovery)
            .with_context(|| format!("preserve locked file {}", destination.display()))?;
        fs::OpenOptions::new()
            .write(true)
            .open(&recovery)?
            .sync_all()?;
    }
    let result = (|| -> Result<()> {
        let mut source = fs::File::open(temporary)?;
        let mut target = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(destination)
            .with_context(|| format!("overwrite locked file {}", destination.display()))?;
        io::copy(&mut source, &mut target)?;
        target.sync_all()?;
        if !download_matches(destination, entry)? {
            bail!(
                "overwritten file does not match Dropbox metadata: {}",
                destination.display()
            );
        }
        Ok(())
    })();
    if let Err(error) = result {
        let restore = restore_recovery_file(&recovery, destination);
        return match restore {
            Ok(()) => Err(error),
            Err(restore_error) => Err(error.context(format!(
                "also failed to restore {}: {restore_error:#}",
                destination.display()
            ))),
        };
    }
    fs::remove_file(temporary)?;
    fs::remove_file(recovery)?;
    Ok(())
}

fn restore_recovery_file(recovery: &Path, destination: &Path) -> Result<()> {
    let mut source = fs::File::open(recovery)?;
    let mut target = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(destination)?;
    io::copy(&mut source, &mut target)?;
    target.sync_all()?;
    Ok(())
}

fn event_order(event: &Event) -> (u8, usize, &str) {
    match event.kind.as_str() {
        "delete" => (0, usize::MAX - event.path.matches('/').count(), &event.path),
        "rmdir" => (1, usize::MAX - event.path.matches('/').count(), &event.path),
        "mkdir" => (2, event.path.matches('/').count(), &event.path),
        _ => (3, event.path.matches('/').count(), &event.path),
    }
}

fn conflict_path(path: &Path, device_id: &str, directory: bool) -> Result<PathBuf> {
    let format =
        format_description::parse_borrowed::<2>("[year][month][day]T[hour][minute][second]Z")?;
    let timestamp = OffsetDateTime::now_utc().format(&format)?;
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("conflict");
    if directory {
        return Ok(path.with_file_name(format!("{name}.local-conflict-{timestamp}-{device_id}")));
    }
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("conflict");
    let mut name = format!("{stem}.local-conflict-{timestamp}-{device_id}");
    if !extension.is_empty() {
        name.push('.');
        name.push_str(extension);
    }
    Ok(path.with_file_name(name))
}

fn dropbox_content_hash(path: &Path) -> Result<String> {
    const BLOCK_SIZE: usize = 4 * 1024 * 1024;
    let mut file = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut aggregate = Sha256::new();
    let mut block = vec![0u8; BLOCK_SIZE];
    loop {
        let mut length = 0;
        while length < BLOCK_SIZE {
            let read = file.read(&mut block[length..])?;
            if read == 0 {
                break;
            }
            length += read;
        }
        if length == 0 {
            break;
        }
        aggregate.update(Sha256::digest(&block[..length]));
    }
    Ok(format!("{:x}", aggregate.finalize()))
}

fn remove_incompatible(path: &Path, want_directory: bool) -> Result<()> {
    let metadata = match fs::metadata(path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.is_dir() == want_directory {
        return Ok(());
    }
    if metadata.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn remove_if_exists(path: &Path, directory: bool) -> Result<()> {
    let result = if directory {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    };
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn remove_tree_if_exists(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
pub(crate) fn hide_child_window(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub(crate) fn hide_child_window(_command: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, size: i64) -> LocalEntry {
        LocalEntry {
            path: path.to_owned(),
            entry_type: "file".to_owned(),
            size,
            modified_unix_ns: size,
        }
    }

    fn remote_file(path: &str, size: i64) -> RemoteEntry {
        RemoteEntry {
            path: path.to_owned(),
            entry_type: "file".to_owned(),
            size,
            modified_ms: 1,
            hash: None,
            revision: "r1".to_owned(),
        }
    }

    #[test]
    fn diff_returns_only_changed_paths() {
        let before = BTreeMap::from([
            ("same".into(), file("same", 1)),
            ("changed".into(), file("changed", 1)),
            ("gone".into(), file("gone", 1)),
        ]);
        let after = BTreeMap::from([
            ("same".into(), file("same", 1)),
            ("changed".into(), file("changed", 2)),
            ("new".into(), file("new", 1)),
        ]);
        let changes = diff_local(&before, &after);
        assert_eq!(changes.len(), 3);
        assert!(
            changes
                .iter()
                .any(|value| value.path == "gone" && value.kind == LocalChangeKind::Delete)
        );
        assert!(
            changes
                .iter()
                .any(|value| value.path == "changed" && value.kind == LocalChangeKind::Upsert)
        );
        assert!(
            changes
                .iter()
                .any(|value| value.path == "new" && value.kind == LocalChangeKind::Upsert)
        );
    }

    #[test]
    fn first_start_refuses_to_baseline_mismatched_trees() {
        let local = BTreeMap::from([("a.txt".to_owned(), file("a.txt", 1))]);
        assert!(validate_initial_alignment(&local, &[remote_file("a.txt", 2)]).is_err());
    }

    #[test]
    fn first_start_accepts_matching_paths_types_and_sizes() {
        let local = BTreeMap::from([("a.txt".to_owned(), file("a.txt", 1))]);
        validate_initial_alignment(&local, &[remote_file("a.txt", 1)]).unwrap();
    }

    #[test]
    fn dropbox_display_case_is_mapped_to_existing_local_paths() {
        let local = BTreeMap::from([
            (
                "apps".to_owned(),
                LocalEntry {
                    path: "apps".to_owned(),
                    entry_type: "directory".to_owned(),
                    size: 0,
                    modified_unix_ns: 0,
                },
            ),
            (
                "apps/codex/SKILL.md".to_owned(),
                file("apps/codex/SKILL.md", 1),
            ),
        ]);
        let mut remote = vec![
            remote_file("Apps/codex/SKILL.md", 1),
            remote_file("Apps/new/Photo.JPG", 2),
        ];
        canonicalize_remote_entries(&mut remote, local.keys()).unwrap();
        assert_eq!(remote[0].path, "apps/codex/SKILL.md");
        assert_eq!(remote[1].path, "apps/new/Photo.JPG");
    }

    #[test]
    fn local_case_collisions_are_rejected_for_dropbox() {
        let paths = BTreeMap::from([
            ("Photos".to_owned(), file("Photos", 1)),
            ("photos".to_owned(), file("photos", 1)),
        ]);
        assert!(canonical_case_map(paths.keys()).is_err());
    }

    #[test]
    fn dropbox_hash_uses_four_megabyte_block_hashes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sample");
        fs::write(&path, b"hello").unwrap();
        let block_hash = Sha256::digest(b"hello");
        let expected = format!("{:x}", Sha256::digest(block_hash));
        assert_eq!(dropbox_content_hash(&path).unwrap(), expected);
    }

    #[test]
    fn pending_remote_event_uses_latest_metadata() {
        let entry = remote_file("script.ahk", 7);
        let event = remote_event("script.ahk", Some(entry.clone()), None);
        assert_eq!(event.kind, "upsert");
        assert_eq!(event.entry, Some(entry));
    }

    #[test]
    fn downloaded_file_must_match_remote_size_and_hash() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("download");
        fs::write(&path, b"hello").unwrap();
        let entry = RemoteEntry {
            path: "download".to_owned(),
            entry_type: "file".to_owned(),
            size: 5,
            modified_ms: 1,
            hash: Some(crate::model::Hash {
                algorithm: "dropbox-content-hash".to_owned(),
                value: dropbox_content_hash(&path).unwrap(),
            }),
            revision: "r1".to_owned(),
        };
        assert!(download_matches(&path, &entry).unwrap());
        fs::write(&path, b"other").unwrap();
        assert!(!download_matches(&path, &entry).unwrap());
    }

    #[test]
    fn downloaded_file_replaces_existing_file() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("script.ahk");
        let temporary = directory.path().join("script.ahk.cloud-storage-sync.tmp");
        fs::write(&destination, b"old").unwrap();
        fs::write(&temporary, b"new text").unwrap();
        let entry = remote_file("script.ahk", 8);
        replace_downloaded_file(&temporary, &destination, &entry).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"new text");
        assert!(!temporary.exists());
        assert!(!recovery_path(&destination).exists());
    }

    #[test]
    fn completed_pending_download_is_detected_before_conflict_handling() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("script.ahk");
        fs::write(&destination, b"current").unwrap();
        let event = Event {
            kind: "upsert".to_owned(),
            path: "script.ahk".to_owned(),
            entry: Some(remote_file("script.ahk", 7)),
        };
        assert!(remote_event_applied(directory.path(), &event).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn locked_windows_file_is_overwritten_and_recovery_is_cleaned() {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 0x1;
        const FILE_SHARE_WRITE: u32 = 0x2;
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("script.ahk");
        let temporary = directory.path().join("script.ahk.cloud-storage-sync.tmp");
        fs::write(&destination, b"old").unwrap();
        fs::write(&temporary, b"new text").unwrap();
        let _locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&destination)
            .unwrap();
        let entry = remote_file("script.ahk", 8);
        replace_downloaded_file(&temporary, &destination, &entry).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"new text");
        assert!(!temporary.exists());
        assert!(!recovery_path(&destination).exists());
    }
}
