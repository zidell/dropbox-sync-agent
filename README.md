# dropbox-sync-agent

A lightweight, cross-platform Dropbox sync agent for people who want file sync without running the official Dropbox desktop application.

This is an independent project and is not affiliated with or endorsed by Dropbox.

## Why this exists

The official Dropbox desktop client provides a broad set of features, but its memory footprint was excessive for the machines where I only needed one thing: keep a local directory synchronized with Dropbox.

`dropbox-sync-agent` deliberately has a smaller scope. A Rust daemon waits on Dropbox longpoll and the native filesystem watcher, while rclone transfers only paths that changed. It does not periodically scan the full remote tree during normal operation and does not include a GUI, file-manager integration, Smart Sync, or sharing controls.

The installed command and service retain the existing `cloud-storage-sync` name so current installations can upgrade without breaking their configuration or service registration.

## How it works

```text
Dropbox ── list_folder/longpoll ──> Rust agent
                                         ├─ SQLite baseline and cursor
local files ── native watcher ───────────┤
                                         └─ rclone path transfers
```

- Remote changes wake the agent immediately through Dropbox longpoll.
- Local changes are detected by the operating system's filesystem watcher.
- rclone is invoked for the one-time Dropbox-to-empty-local download and later individual path transfers.
- Dropbox cursors and file revisions are stored in SQLite so interrupted work can resume safely.
- Simultaneous changes preserve the local version as `*.local-conflict-UTC-device` before applying the Dropbox version.

The common engine supports Linux, macOS, and Windows. Linux uses a systemd user service, macOS a LaunchAgent, and Windows a login scheduled task.

## Requirements

- Rust toolchain with Cargo
- [rclone](https://rclone.org/)
- `jq` on Linux and macOS
- A Dropbox scoped app created by the user

Create a **Full Dropbox** scoped app in the Dropbox App Console, enable these permissions, and register `http://localhost:53682/` as an OAuth redirect URI:

- `files.metadata.read`
- `files.metadata.write`
- `files.content.read`
- `files.content.write`
- `sharing.write`
- `account_info.read`

The setup script asks for the app key on first install. The app key is a public OAuth client identifier; an app secret is neither needed nor supported. Authorization uses OAuth Authorization Code with PKCE, and the refresh token is stored only in the user's permission-restricted configuration directory.

## Install

Clone the repository and run the setup script from its root.

Linux and macOS:

```bash
bash client/scripts/setup-unix.sh
```

Windows PowerShell:

```powershell
& .\client\scripts\setup-windows.ps1
```

On first setup, the local sync root must be empty. The installer downloads Dropbox once into a staging directory, records the matching Dropbox cursor and local metadata as the baseline, then activates that directory. Later upgrades retain this state and process only Dropbox cursor events and local metadata differences; they do not repeat a whole-tree merge or bidirectional check.

For detailed behavior and recovery procedures, see [client setup](docs/client-setup.md), [architecture](docs/architecture.md), and [conflict and recovery](docs/conflict-and-recovery.md).

## Commands

```bash
cloud-storage-sync doctor
cloud-storage-sync scan
cloud-storage-sync run
cloud-storage-sync daemon --quiet
```

## Important limitations

- This is a personal, independent client, not an official Dropbox product.
- Back up important data before first use. Synchronization propagates file changes and deletions.
- Files are transferred as whole files; block-level delta sync is not implemented.
- Symbolic links are rejected.
- Dropbox cannot represent two paths that differ only by ASCII letter case; initialization rejects that situation on case-sensitive filesystems.
- Empty directories are synchronized, but Dropbox-specific desktop features are outside the project's scope.

## License

Copyright (C) 2026 zidell

Licensed under the [GNU General Public License v3.0 only](LICENSE).
