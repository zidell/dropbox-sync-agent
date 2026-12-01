use crate::config::Config;
use crate::model::{Event, Hash, RemoteEntry};
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use reqwest::StatusCode;
use reqwest::blocking::{Client, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const API_URL: &str = "https://api.dropboxapi.com/2";
const NOTIFY_URL: &str = "https://notify.dropboxapi.com/2";
const TOKEN_URL: &str = "https://api.dropboxapi.com/oauth2/token";
const AUTHORIZE_URL: &str = "https://www.dropbox.com/oauth2/authorize";
const REDIRECT_URL: &str = "http://localhost:53682/";
const OAUTH_SCOPES: &str = "account_info.read files.metadata.read files.metadata.write files.content.read files.content.write sharing.write";
pub const LONGPOLL_TIMEOUT_SECONDS: u64 = 60;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct OAuthToken {
    pub access_token: String,
    #[serde(default = "bearer")]
    pub token_type: String,
    pub refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry: Option<String>,
}

fn bearer() -> String {
    "bearer".to_owned()
}

#[derive(Debug)]
pub struct Snapshot {
    pub entries: Vec<RemoteEntry>,
    pub cursor: String,
}

#[derive(Debug)]
pub enum Changes {
    Entries { events: Vec<Event>, cursor: String },
    Reset,
}

#[derive(Clone, Debug)]
pub struct LongpollClient {
    client: Client,
    notify_url: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LongpollResult {
    pub changes: bool,
    pub backoff_seconds: u64,
}

pub struct DropboxApi {
    client: Client,
    api_url: String,
    token_url: String,
    remote_root: String,
    app_key: String,
    token_path: PathBuf,
    token: OAuthToken,
}

impl DropboxApi {
    pub fn new(config: &Config) -> Result<Self> {
        let app_key = config.dropbox_app_key.clone();
        let bytes = fs::read(&config.dropbox_token_path).with_context(|| {
            format!(
                "read Dropbox OAuth token {}",
                config.dropbox_token_path.display()
            )
        })?;
        let token: OAuthToken =
            serde_json::from_slice(&bytes).context("decode Dropbox OAuth token")?;
        if token.access_token.is_empty() || token.refresh_token.is_empty() {
            bail!("Dropbox OAuth token is missing an access or refresh token");
        }
        let remote_root = remote_root(&config.remote)?;
        Ok(Self {
            client: Client::builder().timeout(Duration::from_secs(60)).build()?,
            api_url: API_URL.to_owned(),
            token_url: TOKEN_URL.to_owned(),
            remote_root,
            app_key,
            token_path: config.dropbox_token_path.clone(),
            token,
        })
    }

    #[cfg(test)]
    fn with_endpoints(
        remote_root: &str,
        token_path: PathBuf,
        api_url: String,
        token_url: String,
    ) -> Self {
        Self {
            client: Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            api_url,
            token_url,
            remote_root: remote_root.to_owned(),
            app_key: "key".to_owned(),
            token_path,
            token: OAuthToken {
                access_token: "expired".to_owned(),
                token_type: "bearer".to_owned(),
                refresh_token: "refresh".to_owned(),
                expiry: None,
            },
        }
    }

    pub fn snapshot(&mut self) -> Result<Snapshot> {
        let mut page = self.api_page(
            "/files/list_folder",
            json!({
                "path": self.api_root(),
                "recursive": true,
                "include_deleted": false,
                "include_non_downloadable_files": false
            }),
        )?;
        let mut entries = BTreeMap::new();
        loop {
            for raw in page.entries {
                if let Some((path, Some(entry))) = self.convert_entry(raw)? {
                    entries.insert(path, entry);
                }
            }
            if !page.has_more {
                return Ok(Snapshot {
                    entries: entries.into_values().collect(),
                    cursor: page.cursor,
                });
            }
            page = self.api_page(
                "/files/list_folder/continue",
                json!({"cursor": page.cursor}),
            )?;
        }
    }

    pub fn changes(&mut self, cursor: &str) -> Result<Changes> {
        let mut page = match self.continue_page(cursor)? {
            Some(page) => page,
            None => return Ok(Changes::Reset),
        };
        let mut events = Vec::new();
        loop {
            for raw in page.entries {
                if let Some((path, entry)) = self.convert_entry(raw)? {
                    let kind = match entry.as_ref().map(|value| value.entry_type.as_str()) {
                        Some("directory") => "mkdir",
                        Some(_) => "upsert",
                        None => "delete",
                    };
                    events.push(Event {
                        kind: kind.to_owned(),
                        path,
                        entry,
                    });
                }
            }
            if !page.has_more {
                return Ok(Changes::Entries {
                    events,
                    cursor: page.cursor,
                });
            }
            page = match self.continue_page(&page.cursor)? {
                Some(page) => page,
                None => return Ok(Changes::Reset),
            };
        }
    }

    pub fn metadata(&mut self, relative_path: &str) -> Result<Option<RemoteEntry>> {
        let response = self.api_post(
            "/files/get_metadata",
            json!({
                "path": self.api_path(relative_path),
                "include_deleted": true,
                "include_media_info": false
            }),
        )?;
        if response.status() == StatusCode::CONFLICT {
            let value: Value = response.json().context("decode Dropbox metadata error")?;
            if value.pointer("/error/.tag").and_then(Value::as_str) == Some("path")
                && value.pointer("/error/path/.tag").and_then(Value::as_str) == Some("not_found")
            {
                return Ok(None);
            }
            bail!("Dropbox rejected get_metadata: {value}");
        }
        let raw: RawEntry = decode(response, "Dropbox get_metadata")?;
        Ok(self.convert_entry(raw)?.and_then(|(_, entry)| entry))
    }

    pub fn refresh_access_token(&mut self) -> Result<()> {
        let response = loop {
            let response = self
                .client
                .post(&self.token_url)
                .form(&[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", self.token.refresh_token.as_str()),
                    ("client_id", self.app_key.as_str()),
                ])
                .send()
                .context("refresh Dropbox OAuth token")?;
            if response.status() != StatusCode::TOO_MANY_REQUESTS {
                break response;
            }
            wait_for_rate_limit(response, "Dropbox OAuth refresh");
        };
        let refreshed: RefreshResponse = decode(response, "Dropbox OAuth refresh")?;
        self.token.access_token = refreshed.access_token;
        self.token.token_type = refreshed.token_type;
        self.token.expiry = Some(
            (OffsetDateTime::now_utc() + time::Duration::seconds(refreshed.expires_in))
                .format(&Rfc3339)?,
        );
        write_private_json(&self.token_path, &self.token)
    }

    pub fn longpoll_client(&self) -> Result<LongpollClient> {
        LongpollClient::new(NOTIFY_URL)
    }

    fn continue_page(&mut self, cursor: &str) -> Result<Option<ListFolderResponse>> {
        let response = self.api_post("/files/list_folder/continue", json!({"cursor": cursor}))?;
        if response.status() == StatusCode::CONFLICT {
            let value: Value = response.json().context("decode Dropbox cursor error")?;
            if value.pointer("/error/.tag").and_then(Value::as_str) == Some("reset") {
                return Ok(None);
            }
            bail!("Dropbox rejected the cursor: {value}");
        }
        Ok(Some(decode(response, "Dropbox list_folder/continue")?))
    }

    fn api_page(&mut self, path: &str, body: Value) -> Result<ListFolderResponse> {
        let response = self.api_post(path, body)?;
        decode(response, "Dropbox list_folder")
    }

    fn api_post(&mut self, path: &str, body: Value) -> Result<Response> {
        let mut refreshed = false;
        loop {
            let response = self
                .client
                .post(format!("{}{}", self.api_url, path))
                .bearer_auth(&self.token.access_token)
                .json(&body)
                .send()
                .with_context(|| format!("call Dropbox {path}"))?;
            if response.status() == StatusCode::TOO_MANY_REQUESTS {
                wait_for_rate_limit(response, &format!("Dropbox {path}"));
                continue;
            }
            if response.status() == StatusCode::UNAUTHORIZED && !refreshed {
                self.refresh_access_token()?;
                refreshed = true;
                continue;
            }
            return Ok(response);
        }
    }

    fn api_root(&self) -> String {
        if self.remote_root.is_empty() {
            String::new()
        } else {
            format!("/{}", self.remote_root)
        }
    }

    fn api_path(&self, relative: &str) -> String {
        if self.remote_root.is_empty() {
            format!("/{relative}")
        } else {
            format!("/{}/{}", self.remote_root, relative)
        }
    }

    fn convert_entry(&self, raw: RawEntry) -> Result<Option<(String, Option<RemoteEntry>)>> {
        let display = raw.path_display.or(raw.path_lower).unwrap_or_default();
        let Some(path) = relative_path(&self.remote_root, &display) else {
            return Ok(None);
        };
        if path.is_empty() {
            return Ok(None);
        }
        let entry = match raw.tag.as_str() {
            "deleted" => None,
            "folder" => Some(RemoteEntry {
                path: path.clone(),
                entry_type: "directory".to_owned(),
                size: 0,
                modified_ms: 0,
                hash: None,
                revision: raw.id.unwrap_or_default(),
            }),
            "file" => {
                let modified = raw
                    .server_modified
                    .as_deref()
                    .map(|value| OffsetDateTime::parse(value, &Rfc3339))
                    .transpose()
                    .context("parse Dropbox server_modified")?
                    .map_or(0, |value| value.unix_timestamp_nanos() as i64 / 1_000_000);
                Some(RemoteEntry {
                    path: path.clone(),
                    entry_type: "file".to_owned(),
                    size: raw.size.unwrap_or_default(),
                    modified_ms: modified,
                    hash: raw.content_hash.map(|value| Hash {
                        algorithm: "dropbox-content-hash".to_owned(),
                        value,
                    }),
                    revision: raw.rev.unwrap_or_default(),
                })
            }
            tag => bail!("unsupported Dropbox metadata tag {tag:?}"),
        };
        Ok(Some((path, entry)))
    }
}

impl LongpollClient {
    fn new(notify_url: &str) -> Result<Self> {
        Ok(Self {
            client: Client::builder()
                .timeout(Duration::from_secs(LONGPOLL_TIMEOUT_SECONDS + 105))
                .build()?,
            notify_url: notify_url.to_owned(),
        })
    }

    #[cfg(test)]
    fn with_endpoint(notify_url: String) -> Self {
        Self {
            client: Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            notify_url,
        }
    }

    pub fn wait(&self, cursor: &str) -> Result<LongpollResult> {
        let response = loop {
            let response = self
                .client
                .post(format!("{}/files/list_folder/longpoll", self.notify_url))
                .json(&json!({
                    "cursor": cursor,
                    "timeout": LONGPOLL_TIMEOUT_SECONDS
                }))
                .send()
                .context("wait for Dropbox changes")?;
            if response.status() != StatusCode::TOO_MANY_REQUESTS {
                break response;
            }
            wait_for_rate_limit(response, "Dropbox longpoll");
        };
        if response.status() == StatusCode::CONFLICT {
            let value: Value = response.json().context("decode Dropbox longpoll error")?;
            if value.pointer("/error/.tag").and_then(Value::as_str) == Some("reset") {
                return Ok(LongpollResult {
                    changes: true,
                    backoff_seconds: 0,
                });
            }
            bail!("Dropbox rejected longpoll: {value}");
        }
        let result: LongpollResponse = decode(response, "Dropbox longpoll")?;
        Ok(LongpollResult {
            changes: result.changes,
            backoff_seconds: result.backoff.unwrap_or_default(),
        })
    }
}

#[derive(Debug, Deserialize)]
struct RawEntry {
    #[serde(rename = ".tag")]
    tag: String,
    path_display: Option<String>,
    path_lower: Option<String>,
    id: Option<String>,
    size: Option<i64>,
    server_modified: Option<String>,
    rev: Option<String>,
    content_hash: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ListFolderResponse {
    entries: Vec<RawEntry>,
    cursor: String,
    has_more: bool,
}

#[derive(Debug, Deserialize)]
struct LongpollResponse {
    changes: bool,
    backoff: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RefreshResponse {
    access_token: String,
    token_type: String,
    expires_in: i64,
}

fn decode<T: serde::de::DeserializeOwned>(response: Response, context: &str) -> Result<T> {
    let status = response.status();
    if !status.is_success() {
        let message = response.text().unwrap_or_default();
        bail!(
            "{context} returned {status}: {}",
            message.chars().take(2048).collect::<String>()
        );
    }
    response.json().with_context(|| format!("decode {context}"))
}

fn wait_for_rate_limit(response: Response, context: &str) {
    let header_seconds = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let body_seconds = response
        .json::<Value>()
        .ok()
        .and_then(|value| value.pointer("/error/retry_after").and_then(Value::as_u64));
    let seconds = body_seconds.or(header_seconds).unwrap_or(60);
    eprintln!("{context} rate limited; retrying in {seconds} seconds");
    thread::sleep(Duration::from_secs(seconds));
}

fn write_private_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path.parent().context("Dropbox token path has no parent")?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".dropbox-token-{}.tmp", std::process::id()));
    fs::write(&temporary, serde_json::to_vec(value)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(temporary, path)?;
    Ok(())
}

pub fn authorize_pkce(app_key: &str, token_path: &Path) -> Result<()> {
    if app_key.trim().is_empty() {
        bail!("Dropbox app key is empty");
    }
    let listener = TcpListener::bind("127.0.0.1:53682")
        .context("listen for the Dropbox OAuth redirect on port 53682")?;
    listener.set_nonblocking(true)?;

    let verifier = random_urlsafe(64);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = random_urlsafe(32);
    let authorize_url = authorization_url(app_key, &challenge, &state)?;
    open_browser(authorize_url.as_str()).with_context(|| {
        format!("open the Dropbox OAuth browser; open this URL manually: {authorize_url}")
    })?;
    println!("Dropbox OAuth browser approval is waiting on this computer.");

    let deadline = std::time::Instant::now() + Duration::from_secs(300);
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let mut request = vec![0u8; 16 * 1024];
                let length = stream.read(&mut request).context("read OAuth redirect")?;
                let first_line = String::from_utf8_lossy(&request[..length])
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                let target = first_line.split_whitespace().nth(1).unwrap_or_default();
                let callback = url::Url::parse(&format!("http://localhost{target}"))
                    .context("parse Dropbox OAuth redirect")?;
                let values = callback.query_pairs().collect::<BTreeMap<_, _>>();
                if values.get("state").map(|value| value.as_ref()) != Some(state.as_str()) {
                    write_browser_response(&mut stream, false)?;
                    bail!("Dropbox OAuth state did not match");
                }
                if let Some(error) = values.get("error") {
                    write_browser_response(&mut stream, false)?;
                    bail!("Dropbox OAuth was rejected: {error}");
                }
                let code = values
                    .get("code")
                    .context("Dropbox OAuth redirect did not contain a code")?;
                let result = exchange_pkce_code(app_key, code, &verifier, token_path);
                write_browser_response(&mut stream, result.is_ok())?;
                return result;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    bail!("Dropbox OAuth approval timed out");
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(error) => return Err(error).context("accept Dropbox OAuth redirect"),
        }
    }
}

fn random_urlsafe(bytes: usize) -> String {
    let mut value = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut value);
    URL_SAFE_NO_PAD.encode(value)
}

fn authorization_url(app_key: &str, challenge: &str, state: &str) -> Result<url::Url> {
    let mut url = url::Url::parse(AUTHORIZE_URL)?;
    url.query_pairs_mut()
        .append_pair("client_id", app_key)
        .append_pair("response_type", "code")
        .append_pair("token_access_type", "offline")
        .append_pair("redirect_uri", REDIRECT_URL)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("scope", OAUTH_SCOPES)
        .append_pair("state", state);
    Ok(url)
}

fn exchange_pkce_code(app_key: &str, code: &str, verifier: &str, token_path: &Path) -> Result<()> {
    let response = Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?
        .post(TOKEN_URL)
        .form(&[
            ("code", code),
            ("grant_type", "authorization_code"),
            ("client_id", app_key),
            ("redirect_uri", REDIRECT_URL),
            ("code_verifier", verifier),
        ])
        .send()
        .context("exchange Dropbox PKCE authorization code")?;
    let authorized: AuthorizeResponse = decode(response, "Dropbox PKCE authorization")?;
    let token = OAuthToken {
        access_token: authorized.access_token,
        token_type: authorized.token_type,
        refresh_token: authorized.refresh_token,
        expiry: Some(
            (OffsetDateTime::now_utc() + time::Duration::seconds(authorized.expires_in))
                .format(&Rfc3339)?,
        ),
    };
    write_private_json(token_path, &token)
}

fn open_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    let status = Command::new("open").arg(url).status()?;
    #[cfg(all(unix, not(target_os = "macos")))]
    let status = Command::new("xdg-open").arg(url).status()?;
    #[cfg(windows)]
    let status = {
        let mut command = Command::new("rundll32.exe");
        command.args(["url.dll,FileProtocolHandler", url]);
        crate::engine::hide_child_window(&mut command);
        command.status()?
    };
    if !status.success() {
        bail!("browser opener exited unsuccessfully");
    }
    Ok(())
}

fn write_browser_response(stream: &mut impl Write, success: bool) -> Result<()> {
    let (status, body) = if success {
        (
            "200 OK",
            "Dropbox authorization complete. You can close this tab.",
        )
    } else {
        (
            "400 Bad Request",
            "Dropbox authorization failed. Return to the installer.",
        )
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()?;
    Ok(())
}

#[derive(Debug, Deserialize)]
struct AuthorizeResponse {
    access_token: String,
    token_type: String,
    refresh_token: String,
    expires_in: i64,
}

pub fn remote_name(remote: &str) -> Result<&str> {
    let (name, _) = remote
        .split_once(':')
        .context("remote must contain a colon")?;
    if name.is_empty() {
        bail!("remote name is empty");
    }
    Ok(name)
}

fn remote_root(remote: &str) -> Result<String> {
    let (_, path) = remote
        .split_once(':')
        .context("remote must contain a colon")?;
    Ok(path.trim_matches('/').to_owned())
}

fn relative_path(root: &str, display: &str) -> Option<String> {
    let display = display.trim_matches('/');
    if root.is_empty() {
        return Some(display.to_owned());
    }
    if display.eq_ignore_ascii_case(root) {
        return Some(String::new());
    }
    let prefix = format!("{}/", root.trim_matches('/'));
    if display.len() >= prefix.len() && display[..prefix.len()].eq_ignore_ascii_case(&prefix) {
        return Some(display[prefix.len()..].to_owned());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn maps_dropbox_paths_under_configured_root() {
        assert_eq!(
            relative_path("cloud-storage", "/Cloud-Storage/photos/a.jpg"),
            Some("photos/a.jpg".to_owned())
        );
        assert_eq!(relative_path("cloud-storage", "/other/a"), None);
        assert_eq!(
            relative_path("", "/Camera Uploads/a.jpg"),
            Some("Camera Uploads/a.jpg".into())
        );
    }

    #[test]
    fn pkce_authorization_uses_public_client_parameters_only() {
        let url = authorization_url("public-key", "challenge", "state").unwrap();
        let values = url.query_pairs().collect::<BTreeMap<_, _>>();
        assert_eq!(values.get("client_id").unwrap(), "public-key");
        assert_eq!(values.get("code_challenge").unwrap(), "challenge");
        assert_eq!(values.get("code_challenge_method").unwrap(), "S256");
        assert_eq!(values.get("token_access_type").unwrap(), "offline");
        assert!(!values.contains_key("client_secret"));
    }

    #[test]
    fn longpoll_sends_cursor_without_authorization() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = vec![0u8; 4096];
            let length = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..length]);
            assert!(request.contains("\"cursor\":\"cursor-1\""));
            assert!(!request.to_ascii_lowercase().contains("authorization:"));
            let body = r#"{"changes":true,"backoff":3}"#;
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        });
        let client = LongpollClient::with_endpoint(format!("http://{address}"));
        assert_eq!(
            client.wait("cursor-1").unwrap(),
            LongpollResult {
                changes: true,
                backoff_seconds: 3
            }
        );
        server.join().unwrap();
    }

    #[test]
    fn longpoll_reset_wakes_cursor_recovery() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = vec![0u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            let body = r#"{"error_summary":"reset/..","error":{".tag":"reset"}}"#;
            write!(stream, "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        });
        let client = LongpollClient::with_endpoint(format!("http://{address}"));
        assert!(client.wait("expired").unwrap().changes);
        server.join().unwrap();
    }

    #[test]
    fn longpoll_honors_rate_limit_before_retrying() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = vec![0u8; 4096];
                let _ = stream.read(&mut request).unwrap();
                let (status, body) = if index == 0 {
                    (
                        "429 Too Many Requests",
                        r#"{"error":{"reason":{".tag":"too_many_requests"},"retry_after":0}}"#,
                    )
                } else {
                    ("200 OK", r#"{"changes":false}"#)
                };
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
            }
        });
        let client = LongpollClient::with_endpoint(format!("http://{address}"));
        assert_eq!(
            client.wait("cursor-1").unwrap(),
            LongpollResult {
                changes: false,
                backoff_seconds: 0
            }
        );
        server.join().unwrap();
    }

    #[test]
    fn continue_reset_requests_full_snapshot_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = vec![0u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            let body = r#"{"error_summary":"reset/..","error":{".tag":"reset"}}"#;
            write!(stream, "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        });
        let mut api = DropboxApi::with_endpoints(
            "",
            directory.path().join("token.json"),
            format!("http://{address}"),
            format!("http://{address}/token"),
        );
        assert!(matches!(api.changes("expired").unwrap(), Changes::Reset));
        server.join().unwrap();
    }

    #[test]
    fn api_honors_rate_limit_before_retrying() {
        let directory = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = vec![0u8; 4096];
                let _ = stream.read(&mut request).unwrap();
                let (status, body) = if index == 0 {
                    (
                        "429 Too Many Requests",
                        r#"{"error":{"reason":{".tag":"too_many_requests"},"retry_after":0}}"#,
                    )
                } else {
                    (
                        "200 OK",
                        r#"{".tag":"file","path_display":"/root/a.txt","path_lower":"/root/a.txt","size":1,"server_modified":"2026-01-01T00:00:00Z","rev":"r1","content_hash":"h"}"#,
                    )
                };
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
            }
        });
        let mut api = DropboxApi::with_endpoints(
            "root",
            directory.path().join("token.json"),
            format!("http://{address}"),
            format!("http://{address}/token"),
        );
        assert_eq!(api.metadata("a.txt").unwrap().unwrap().revision, "r1");
        server.join().unwrap();
    }

    #[test]
    fn expired_access_token_is_refreshed_and_persisted() {
        let directory = tempfile::tempdir().unwrap();
        let token_path = directory.path().join("token.json");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for index in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = vec![0u8; 8192];
                let length = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..length]);
                let (status, body) = match index {
                    0 => ("401 Unauthorized", r#"{"error":"expired_access_token"}"#),
                    1 => {
                        assert!(request.contains("grant_type=refresh_token"));
                        assert!(request.contains("client_id=key"));
                        assert!(!request.contains("client_secret"));
                        (
                            "200 OK",
                            r#"{"access_token":"fresh","token_type":"bearer","expires_in":14400}"#,
                        )
                    }
                    _ => {
                        assert!(
                            request
                                .to_ascii_lowercase()
                                .contains("authorization: bearer fresh")
                        );
                        (
                            "200 OK",
                            r#"{".tag":"file","path_display":"/root/a.txt","path_lower":"/root/a.txt","size":1,"server_modified":"2026-01-01T00:00:00Z","rev":"r1","content_hash":"h"}"#,
                        )
                    }
                };
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
            }
        });
        let mut api = DropboxApi::with_endpoints(
            "root",
            token_path.clone(),
            format!("http://{address}"),
            format!("http://{address}/token"),
        );
        let entry = api.metadata("a.txt").unwrap().unwrap();
        assert_eq!(entry.revision, "r1");
        let saved: OAuthToken = serde_json::from_slice(&fs::read(token_path).unwrap()).unwrap();
        assert_eq!(saved.access_token, "fresh");
        assert_eq!(saved.refresh_token, "refresh");
        server.join().unwrap();
    }
}
