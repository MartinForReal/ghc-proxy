//! Authentication: GitHub token acquisition (environment variable, token file,
//! or Device Flow) and Copilot token exchange / refresh.

use crate::config::{config_dir, GITHUB_API, GITHUB_CLIENT_ID};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Path to the persisted GitHub token file inside the config directory.
pub fn token_file_path() -> PathBuf {
    config_dir().join("github_token.txt")
}

/// Path to a named profile's persisted GitHub token file.
///
/// Uses `custom_path` when provided and non-empty; otherwise stores under
/// `<config-dir>/profiles/<profile_name>/github_token.txt`.
pub fn profile_token_file_path(profile_name: &str, custom_path: Option<&str>) -> PathBuf {
    if let Some(p) = custom_path.map(str::trim).filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    config_dir()
        .join("profiles")
        .join(profile_name)
        .join("github_token.txt")
}

/// Returns the profile-specific environment variable name for a profile, e.g.
/// `work-corp` -> `GHC_PROXY_PROFILE_WORK_CORP_TOKEN`.
pub fn profile_token_env_var(profile_name: &str) -> String {
    let normalized: String = profile_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("GHC_PROXY_PROFILE_{normalized}_TOKEN")
}

/// Path to the persisted machine-id file inside the config directory.
fn machine_id_path() -> PathBuf {
    config_dir().join("machine_id.txt")
}

/// Returns a stable 64-hex-character machine id, persisted across runs to mimic
/// the `vscode-machineid` header sent by the real Copilot client. The value is
/// created on first use and reused thereafter.
pub fn load_or_create_machine_id() -> String {
    let path = machine_id_path();
    if let Ok(contents) = std::fs::read_to_string(&path) {
        let trimmed = contents.trim().to_string();
        if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
            return trimmed;
        }
    }
    // 64 hex chars = two simple (dashless) UUIDs concatenated.
    let id = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    if let Err(e) = std::fs::create_dir_all(config_dir()) {
        tracing::warn!("Failed to create config dir: {e}");
    } else if let Err(e) = std::fs::write(&path, &id) {
        tracing::warn!("Failed to save machine id file: {e}");
    } else {
        restrict_token_permissions(&path);
    }
    id
}

/// Reads a previously saved GitHub token from a specific path, if present.
pub fn load_token_from_path(path: &Path) -> Option<String> {
    let contents = std::fs::read_to_string(path).ok()?;
    let trimmed = contents.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        tracing::info!("Loaded GitHub token from {}", path.display());
        Some(trimmed)
    }
}

/// Reads a previously saved GitHub token from disk, if present.
pub fn load_saved_token() -> Option<String> {
    load_token_from_path(&token_file_path())
}

/// Persists a GitHub token to a specific path for reuse across runs.
pub fn save_token_to_path(path: &Path, token: &str) {
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!("Failed to create token dir {}: {e}", parent.display());
            return;
        }
    }
    match std::fs::write(path, token) {
        Ok(_) => {
            restrict_token_permissions(path);
            tracing::info!("Saved GitHub token to {}", path.display());
        }
        Err(e) => tracing::warn!("Failed to save token file {}: {e}", path.display()),
    }
}

/// Persists the GitHub token to disk for reuse across runs.
pub fn save_token(token: &str) {
    save_token_to_path(&token_file_path(), token);
}

/// Restricts the saved token file to owner read/write (`0600`) on Unix.
/// No-op on other platforms.
#[cfg(unix)]
fn restrict_token_permissions(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        tracing::warn!("Failed to set token file permissions: {e}");
    }
}

#[cfg(not(unix))]
fn restrict_token_permissions(_path: &std::path::Path) {}

/// Parameters returned by GitHub's Device Flow initiation endpoint.
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceFlowChallenge {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default = "default_expires")]
    pub expires_in: u64,
    #[serde(default = "default_interval")]
    pub interval: u64,
}

fn default_expires() -> u64 {
    900
}
fn default_interval() -> u64 {
    5
}

#[derive(Debug, Deserialize)]
struct AccessTokenResponse {
    access_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// Outcome of a single Device Flow token poll attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceFlowPoll {
    Pending,
    SlowDown,
    Authorized(String),
    Failed(String),
}

/// Initiates GitHub OAuth Device Flow and returns the verification URL and
/// user code for the operator to complete in a browser.
pub async fn start_device_flow(client: &reqwest::Client) -> Result<DeviceFlowChallenge, String> {
    let resp = client
        .post("https://github.com/login/device/code")
        .header("Accept", "application/json")
        .form(&[
            ("client_id", GITHUB_CLIENT_ID),
            ("scope", "read:user copilot"),
        ])
        .send()
        .await
        .map_err(|e| format!("Failed to get device code: {e}"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("Failed to get device code: {status} {body}"));
    }

    resp.json::<DeviceFlowChallenge>()
        .await
        .map_err(|e| format!("Failed to parse device code response: {e}"))
}

/// Polls GitHub's OAuth token endpoint once for a pending Device Flow.
pub async fn poll_device_flow_once(client: &reqwest::Client, device_code: &str) -> DeviceFlowPoll {
    let resp = match client
        .post("https://github.com/login/oauth/access_token")
        .header("Accept", "application/json")
        .form(&[
            ("client_id", GITHUB_CLIENT_ID),
            ("device_code", device_code),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ])
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => return DeviceFlowPoll::Pending,
    };

    let body: AccessTokenResponse = match resp.json().await {
        Ok(b) => b,
        Err(_) => return DeviceFlowPoll::Pending,
    };

    match body.error.as_deref() {
        Some("authorization_pending") => DeviceFlowPoll::Pending,
        Some("slow_down") => DeviceFlowPoll::SlowDown,
        Some("expired_token") => {
            DeviceFlowPoll::Failed("Authorization expired. Please try again.".to_string())
        }
        Some("access_denied") => {
            DeviceFlowPoll::Failed("Authorization denied by user.".to_string())
        }
        Some(other) => {
            DeviceFlowPoll::Failed(body.error_description.unwrap_or_else(|| other.to_string()))
        }
        None => match body.access_token {
            Some(token) => DeviceFlowPoll::Authorized(token),
            None => DeviceFlowPoll::Pending,
        },
    }
}

/// Runs the GitHub Device Flow, printing instructions to stdout and polling
/// until the user authorizes (or the request times out). Returns the access
/// token on success.
pub async fn device_flow(client: &reqwest::Client) -> Option<String> {
    device_flow_labeled(client, None).await
}

/// Runs the GitHub Device Flow with an optional profile label printed in the
/// banner so the operator knows which account is being authorized.
pub async fn device_flow_for_profile(
    client: &reqwest::Client,
    profile_name: &str,
) -> Option<String> {
    device_flow_labeled(client, Some(profile_name)).await
}

async fn device_flow_labeled(
    client: &reqwest::Client,
    profile_name: Option<&str>,
) -> Option<String> {
    println!("\n{}", "=".repeat(60));
    match profile_name {
        Some(name) => println!("GitHub Device Flow Authentication (profile: {name})"),
        None => println!("GitHub Device Flow Authentication"),
    }
    println!("{}", "=".repeat(60));

    let dc = match start_device_flow(client).await {
        Ok(d) => d,
        Err(e) => {
            println!("{e}");
            return None;
        }
    };

    println!("\nPlease visit: {}", dc.verification_uri);
    println!("And enter the code: {}", dc.user_code);
    println!(
        "\nWaiting for authorization (expires in {} seconds)...",
        dc.expires_in
    );

    let mut interval = dc.interval;
    let deadline = std::time::Instant::now() + Duration::from_secs(dc.expires_in);
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        match poll_device_flow_once(client, &dc.device_code).await {
            DeviceFlowPoll::Pending => continue,
            DeviceFlowPoll::SlowDown => {
                interval += 5;
                continue;
            }
            DeviceFlowPoll::Authorized(token) => {
                println!("\n\nAuthorization successful!");
                return Some(token);
            }
            DeviceFlowPoll::Failed(msg) => {
                println!("\n{msg}");
                return None;
            }
        }
    }
    println!("\nAuthorization timed out. Please try again.");
    None
}

/// Resolves a GitHub token from an environment variable, the saved token file,
/// or by running the Device Flow (saving the result).
///
/// Environment variables are checked in the same priority order used by the
/// GitHub Copilot SDK: `COPILOT_GITHUB_TOKEN`, then `GH_TOKEN`, then
/// `GITHUB_TOKEN`.
pub async fn resolve_github_token(client: &reqwest::Client) -> Option<String> {
    for name in ["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(token) = std::env::var(name) {
            let token = token.trim().to_string();
            if !token.is_empty() {
                tracing::info!("Using GitHub token from {name} environment variable");
                return Some(token);
            }
        }
    }
    if let Some(token) = load_saved_token() {
        return Some(token);
    }
    println!("\nNo GitHub token found. Starting GitHub Device Flow authentication...");
    let token = device_flow(client).await?;
    save_token(&token);
    Some(token)
}

/// Resolves a GitHub token for a named profile.
///
/// Precedence:
/// 1. `GHC_PROXY_PROFILE_<NAME>_TOKEN` environment variable.
/// 2. Saved token file at `custom_path` or `<config-dir>/profiles/<name>/github_token.txt`.
/// 3. Interactive GitHub Device Flow (only when `interactive_device_flow` is true),
///    saving the resulting token to the profile's token file.
pub async fn resolve_profile_github_token(
    client: &reqwest::Client,
    profile_name: &str,
    custom_path: Option<&str>,
    interactive_device_flow: bool,
) -> Option<String> {
    let env_name = profile_token_env_var(profile_name);
    if let Ok(token) = std::env::var(&env_name) {
        let token = token.trim().to_string();
        if !token.is_empty() {
            tracing::info!(
                "Using GitHub token for profile '{profile_name}' from {env_name} environment variable"
            );
            return Some(token);
        }
    }
    let path = profile_token_file_path(profile_name, custom_path);
    if let Some(token) = load_token_from_path(&path) {
        return Some(token);
    }
    if !interactive_device_flow {
        return None;
    }
    println!(
        "\nNo GitHub token found for profile '{profile_name}'. Starting GitHub Device Flow authentication..."
    );
    let token = device_flow_for_profile(client, profile_name).await?;
    save_token_to_path(&path, &token);
    Some(token)
}

#[derive(Debug, Deserialize)]
struct GitHubUserResponse {
    login: String,
}

/// Best-effort lookup of the authenticated GitHub login (`GET /user`) so
/// profile switchers can display which GitHub account each profile owns.
pub async fn fetch_github_login(client: &reqwest::Client, github_token: &str) -> Option<String> {
    let url = format!("{GITHUB_API}/user");
    let resp = client
        .get(&url)
        .header("Accept", "application/json")
        .header("Authorization", format!("token {github_token}"))
        .header("User-Agent", "ghc-proxy")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<GitHubUserResponse>()
        .await
        .ok()
        .map(|u| u.login)
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Deserialize)]
struct CopilotTokenResponse {
    token: String,
    #[serde(default)]
    refresh_in: Option<u64>,
}

/// Exchanges a GitHub token for a short-lived Copilot token via the
/// `copilot_internal/v2/token` endpoint. Returns the token and the absolute
/// unix expiry timestamp (seconds).
pub async fn fetch_copilot_token(
    client: &reqwest::Client,
    headers: reqwest::header::HeaderMap,
) -> Result<(String, u64), String> {
    let url = format!("{GITHUB_API}/copilot_internal/v2/token");
    let resp = client
        .get(&url)
        .headers(headers)
        .send()
        .await
        .map_err(|e| format!("Failed to get Copilot token: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("Failed to get Copilot token: {status} {body}"));
    }
    let parsed: CopilotTokenResponse = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse Copilot token: {e}"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let expires_at = now + parsed.refresh_in.unwrap_or(1800);
    Ok((parsed.token, expires_at))
}
