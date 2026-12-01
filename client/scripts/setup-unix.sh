#!/usr/bin/env bash
set -euo pipefail

script_dir=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
client_dir=$(CDPATH= cd -- "$script_dir/.." && pwd)
repo_dir=$(CDPATH= cd -- "$client_dir/.." && pwd)
rust_client_dir="$repo_dir/client-rust"
defaults_file="$client_dir/setup.defaults.json"
reconfigure=no
if [[ "${1:-}" == --reconfigure ]]; then
  reconfigure=yes
  shift
fi
if (( $# )); then
  echo "usage: setup-unix.sh [--reconfigure]" >&2
  exit 2
fi

for command in cargo jq rclone; do
  command -v "$command" >/dev/null 2>&1 || {
    echo "$command is required" >&2
    exit 1
  }
done

remote_name=$(jq -er '.remote_name' "$defaults_file")
remote_root=$(jq -er '.remote_root' "$defaults_file")
remote="${remote_name}:${remote_root}"
rclone_path=$(command -v rclone)
root="$HOME/cloud-storage"
device_id=$(hostname -s | tr '[:upper:]' '[:lower:]' | sed -E 's/[^a-z0-9._-]+/-/g')
case "$(uname -s)" in
  Darwin) config_dir="$HOME/Library/Application Support/cloud-storage-sync" ;;
  Linux) config_dir="${XDG_CONFIG_HOME:-$HOME/.config}/cloud-storage-sync" ;;
  *) echo "Unsupported Unix platform" >&2; exit 1 ;;
esac
mkdir -p "$root" "$config_dir" "$client_dir/bin"
chmod 700 "$config_dir"

config_path="$config_dir/config.json"
dropbox_app_key=${DROPBOX_APP_KEY:-}
if [[ -z "$dropbox_app_key" && -s "$config_path" ]]; then
  dropbox_app_key=$(jq -er '.dropbox_app_key // empty' "$config_path" 2>/dev/null || true)
fi
if [[ -z "$dropbox_app_key" ]]; then
  if [[ ! -t 0 ]]; then
    echo "Set DROPBOX_APP_KEY or run setup interactively to enter a Dropbox app key." >&2
    exit 1
  fi
  read -r -p "Dropbox app key: " dropbox_app_key
fi
if [[ -z "$dropbox_app_key" ]]; then
  echo "Dropbox app key is required." >&2
  exit 1
fi

legacy_app_key_path="$config_dir/dropbox-app-key"
legacy_app_secret_path="$config_dir/dropbox-app-secret"
token_path="$config_dir/dropbox-token.json"
pkce_marker="$config_dir/pkce-authorized"
legacy_credentials=no
if [[ -e "$legacy_app_key_path" || -e "$legacy_app_secret_path" ]]; then
  legacy_credentials=yes
fi
if [[ "$reconfigure" == yes || ! -s "$token_path" || ( "$legacy_credentials" == yes && ! -e "$pkce_marker" ) ]]; then
  echo "Dropbox OAuth browser approval will open once for this computer."
  (cd "$rust_client_dir" && cargo run --locked --quiet -- authorize \
    --app-key "$dropbox_app_key" --token "$token_path")
  : > "$pkce_marker"
  chmod 600 "$pkce_marker"
fi
chmod 600 "$token_path"

rclone_config_path="$config_dir/rclone.conf"
if [[ ! -s "$rclone_config_path" ]]; then
  rclone --config "$rclone_config_path" config create \
    "$remote_name" dropbox --non-interactive --no-output
fi
env_prefix=$(printf '%s' "$remote_name" | tr '[:lower:]-.' '[:upper:]__')
export "RCLONE_CONFIG_${env_prefix}_CLIENT_ID=$dropbox_app_key"
export "RCLONE_CONFIG_${env_prefix}_TOKEN=$(tr -d '\r\n' < "$token_path")"
rclone --config "$rclone_config_path" lsf "$remote" --max-depth 1 >/dev/null

umask 077
config_next="$config_dir/config.next.json"
jq -n \
  --arg root "$root" \
  --arg rclone_path "$rclone_path" \
  --arg rclone_config_path "$rclone_config_path" \
  --arg remote "$remote" \
  --arg dropbox_app_key "$dropbox_app_key" \
  --arg token_path "$token_path" \
  --arg device_id "$device_id" \
  '{
    root: $root,
    rclone_path: $rclone_path,
    rclone_config_path: $rclone_config_path,
    remote: $remote,
    dropbox_app_key: $dropbox_app_key,
    dropbox_token_path: $token_path,
    device_id: $device_id,
    ignored_paths: [".dropbox", ".dropbox.attr"]
  }' > "$config_next"

cd "$rust_client_dir"
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
install -m 755 target/release/cloud-storage-sync "$client_dir/bin/cloud-storage-sync.next"

old_runtime_stopped=no
new_runtime_started=no
bootstrap_root=
restore_old_runtime() {
  if [[ -n "$bootstrap_root" && -d "$bootstrap_root" ]]; then
    rm -rf -- "$bootstrap_root"
  fi
  if [[ "$old_runtime_stopped" == yes && "$new_runtime_started" == no ]]; then
    if [[ "$(uname -s)" == Linux ]]; then
      systemctl --user start cloud-storage-sync.service >/dev/null 2>&1 || true
    else
      launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.zidell.cloud-storage-sync.plist" >/dev/null 2>&1 || true
    fi
  fi
}
trap restore_old_runtime EXIT

state_path="$config_dir/dropbox-state.sqlite"
state_next="$config_dir/dropbox-state.next.sqlite"
first_install=no
if [[ ! -s "$state_path" ]]; then
  first_install=yes
fi

if [[ "$first_install" == yes ]]; then
  if find "$root" -mindepth 1 -print -quit | grep -q .; then
    echo "First install requires an empty $root; Dropbox is the initial source of truth." >&2
    exit 1
  fi
  bootstrap_root=$(mktemp -d "$config_dir/initial-download.XXXXXX")
  config_bootstrap="$config_dir/config.bootstrap.json"
  jq --arg root "$bootstrap_root" '.root = $root' "$config_next" > "$config_bootstrap"
  guard=(--fast-list --checkers 4 --transfers 1 --tpslimit 4 --tpslimit-burst 4)
  echo "Downloading the initial Dropbox tree once."
  rclone --config "$rclone_config_path" copy "$remote" "$bootstrap_root" \
    --create-empty-src-dirs "${guard[@]}"
  rm -f -- "$state_next" "$state_next-wal" "$state_next-shm"
  "$client_dir/bin/cloud-storage-sync.next" doctor --config "$config_bootstrap"
  "$client_dir/bin/cloud-storage-sync.next" run --config "$config_bootstrap" --state "$state_next"
  rm -f -- "$config_bootstrap"
else
  "$client_dir/bin/cloud-storage-sync.next" doctor --config "$config_next"
fi

if [[ "$(uname -s)" == Linux ]]; then
  if systemctl --user is-active --quiet cloud-storage-sync.service; then
    systemctl --user stop cloud-storage-sync.service
    old_runtime_stopped=yes
  fi
else
  label=com.zidell.cloud-storage-sync
  if launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1; then
    launchctl bootout "gui/$(id -u)/$label"
    old_runtime_stopped=yes
  fi
fi

if [[ "$first_install" == yes ]]; then
  if find "$root" -mindepth 1 -print -quit | grep -q .; then
    echo "Sync root changed during initial setup; refusing to overwrite it." >&2
    exit 1
  fi
  rmdir "$root"
  mv "$bootstrap_root" "$root"
  bootstrap_root=
fi

stamp=$(date -u +%Y%m%dT%H%M%SZ)
[[ ! -e "$config_path" ]] || cp -p "$config_path" "$config_dir/config.before-setup-$stamp.json"
[[ ! -e "$state_path" ]] || cp -p "$state_path" "$config_dir/dropbox-state.before-setup-$stamp.sqlite"
[[ ! -e "$client_dir/bin/cloud-storage-sync" ]] || \
  cp -p "$client_dir/bin/cloud-storage-sync" "$client_dir/bin/cloud-storage-sync.before-setup-$stamp"
mv "$config_next" "$config_path"
if [[ "$first_install" == yes ]]; then
  mv "$state_next" "$state_path"
  for suffix in -wal -shm; do
    if [[ -e "$state_next$suffix" ]]; then
      mv "$state_next$suffix" "$state_path$suffix"
    else
      rm -f -- "$state_path$suffix"
    fi
  done
fi
mv "$client_dir/bin/cloud-storage-sync.next" "$client_dir/bin/cloud-storage-sync"

if [[ "$(uname -s)" == Linux ]]; then
  mkdir -p "$HOME/.local/bin" "$HOME/.config/systemd/user"
  ln -sfn "$client_dir/bin/cloud-storage-sync" "$HOME/.local/bin/cloud-storage-sync"
  install -m 644 "$client_dir/systemd/cloud-storage-sync.service" \
    "$HOME/.config/systemd/user/cloud-storage-sync.service"
  systemctl --user disable --now cloud-storage-sync.timer >/dev/null 2>&1 || true
  systemctl --user daemon-reload
  systemctl --user enable --now cloud-storage-sync.service
  systemctl --user is-active --quiet cloud-storage-sync.service
else
  label=com.zidell.cloud-storage-sync
  plist="$HOME/Library/LaunchAgents/$label.plist"
  log="$HOME/Library/Logs/cloud-storage-sync/launchd.log"
  mkdir -p "$(dirname "$plist")" "$(dirname "$log")"
  sed \
    -e "s|__BINARY__|$client_dir/bin/cloud-storage-sync|g" \
    -e "s|__WORKDIR__|$client_dir|g" \
    -e "s|__LOG__|$log|g" \
    "$client_dir/launchd/com.zidell.cloud-storage-sync.plist.template" > "$plist"
  plutil -lint "$plist" >/dev/null
  launchctl bootout "gui/$(id -u)/$label" >/dev/null 2>&1 || true
  launchctl bootstrap "gui/$(id -u)" "$plist"
  launchctl kickstart -k "gui/$(id -u)/$label"
  launchctl print "gui/$(id -u)/$label" | grep -q 'state = running'
fi
new_runtime_started=yes
trap - EXIT
if [[ "$legacy_credentials" == yes ]]; then
  remote_type=$(rclone config dump | jq -r --arg name "$remote_name" '.[$name].type // empty')
  if [[ "$remote_type" == dropbox ]]; then
    rclone config delete "$remote_name"
  fi
  rm -f -- "$legacy_app_key_path" "$legacy_app_secret_path" "$pkce_marker"
fi
echo "Dropbox direct longpoll synchronization is running."
