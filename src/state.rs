//! Shared application state: HTTP client, configuration, token cache, model
//! list cache, and the in-memory request store. Also provides helpers for
//! token refresh and building upstream request headers.

use crate::auth;
use crate::config::{self, Config, ModelMappings};
use crate::store::RequestStore;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::RwLock as StdRwLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, RwLock};

/// Mutable token state guarded by a mutex.
#[derive(Default)]
pub struct TokenState {
    pub github_token: String,
    pub copilot_token: Option<String>,
    /// Absolute unix expiry timestamp (seconds) of the Copilot token.
    pub expires_at: u64,
}

/// Seed data for one account profile passed into [`AppState::new_with_profiles`].
#[derive(Debug, Clone)]
pub struct ProfileInput {
    pub name: String,
    pub account_type: config::AccountType,
    pub github_token: String,
    pub login: Option<String>,
}

/// Isolated runtime state for a single GitHub Copilot account profile.
pub struct ProfileRuntime {
    pub name: String,
    pub account_type: config::AccountType,
    pub login: StdRwLock<Option<String>>,
    pub tokens: Mutex<TokenState>,
    pub models: RwLock<Option<serde_json::Value>>,
    pub models_loaded_at: Mutex<Option<Instant>>,
    /// Per-profile session id (`vscode-sessionid` header).
    pub session_id: String,
    /// Latest per-SKU quota reported by the upstream, keyed by SKU name.
    pub quotas: StdRwLock<BTreeMap<String, QuotaSnapshot>>,
    /// When upstream token counting may be attempted again after a rate limit.
    pub counting_paused_until: StdRwLock<Option<Instant>>,
}

impl ProfileRuntime {
    fn new(input: ProfileInput) -> Self {
        Self {
            name: input.name,
            account_type: input.account_type,
            login: StdRwLock::new(input.login),
            tokens: Mutex::new(TokenState {
                github_token: input.github_token,
                copilot_token: None,
                expires_at: 0,
            }),
            models: RwLock::new(None),
            models_loaded_at: Mutex::new(None),
            session_id: format!("{}{}", uuid::Uuid::new_v4(), now_millis()),
            quotas: StdRwLock::new(BTreeMap::new()),
            counting_paused_until: StdRwLock::new(None),
        }
    }
}

/// Public summary of a configured profile, returned by `/api/profiles` and `/health`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProfileSummary {
    pub name: String,
    pub account_type: config::AccountType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    pub active: bool,
    pub token_present: bool,
    pub token_expires_in_seconds: u64,
    pub models_loaded: usize,
    pub quota: BTreeMap<String, QuotaSnapshot>,
}

/// Status of a dashboard-initiated GitHub Device Flow enrollment.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum DeviceFlowStatus {
    Pending,
    Completed { profile: ProfileSummary },
    Failed { error: String },
}

/// Tracked metadata for one dashboard-initiated Device Flow.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DeviceFlowState {
    pub flow_id: String,
    pub name: String,
    pub account_type: config::AccountType,
    pub reauth: bool,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
    #[serde(flatten)]
    pub outcome: DeviceFlowStatus,
}

/// Maximum number of sticky session-to-profile pins retained in memory.
const MAX_SESSION_PINS: usize = 4096;
/// Age after which an idle session pin is eligible for eviction.
const SESSION_PIN_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Application-wide shared state.
pub struct AppState {
    pub http: reqwest::Client,
    pub config: StdRwLock<Config>,
    /// Loaded account profiles keyed by profile name. Always contains at least
    /// one entry (legacy single-account mode uses `"default"`).
    pub profiles: StdRwLock<BTreeMap<String, Arc<ProfileRuntime>>>,
    /// Name of the currently active default profile.
    pub active_profile: StdRwLock<String>,
    /// Sticky conversation bindings (`key -> (profile_name, last_seen)`).
    /// Keeps in-flight Claude Code / Codex sessions on the profile that
    /// started them when the operator switches the default profile.
    pub session_pins: StdRwLock<HashMap<String, (String, Instant)>>,
    /// Active and recently finished dashboard Device Flow enrollments.
    pub device_flows: StdRwLock<HashMap<String, DeviceFlowState>>,
    pub store: RequestStore,
    /// Timestamp of the last forwarded request, used for rate limiting.
    pub last_request: Mutex<Option<Instant>>,
    /// Stable 64-hex machine id (`vscode-machineid` header), persisted to disk.
    pub machine_id: String,
    /// Instant the process started serving, used to report uptime on `/health`.
    pub started_at: Instant,
}

pub type SharedState = Arc<AppState>;

/// Prefix of the per-SKU quota headers Copilot attaches to every response.
const QUOTA_HEADER_PREFIX: &str = "x-quota-snapshot-";

/// A quota snapshot for one billing SKU, as reported by the upstream on every
/// response.
///
/// Copilot returns these on each request (`x-quota-snapshot-chat`,
/// `-completions`, `-premium_interactions`), so live quota costs nothing —
/// unlike `/copilot_internal/user`, which is a separate API call.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct QuotaSnapshot {
    /// Allowance for the period. Negative means unlimited.
    pub entitlement: f64,
    /// Amount consumed beyond the entitlement.
    pub overage: f64,
    /// Whether going past the entitlement is allowed at all.
    pub overage_permitted: bool,
    /// Percentage of the entitlement still available.
    pub percent_remaining: f64,
    /// True when the SKU has no cap.
    pub unlimited: bool,
    /// When the allowance resets, if the upstream reported it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_date: Option<String>,
}

/// Decodes the `%XX` escapes used in the header's date field.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses a quota header value such as
/// `ent=-1&ov=0.0&ovPerm=true&rem=100.0&rst=2026-08-01T00%3A00%3A00Z`.
///
/// Returns `None` when nothing recognizable is present, so an upstream that
/// stops sending these (they are undocumented) simply leaves the cache empty
/// rather than reporting zeroed quota.
pub fn parse_quota_snapshot(value: &str) -> Option<QuotaSnapshot> {
    let mut snapshot = QuotaSnapshot::default();
    let mut saw_field = false;
    for pair in value.split('&') {
        let Some((key, raw)) = pair.split_once('=') else {
            continue;
        };
        match key.trim() {
            "ent" => {
                if let Ok(v) = raw.parse::<f64>() {
                    snapshot.entitlement = v;
                    snapshot.unlimited = v < 0.0;
                    saw_field = true;
                }
            }
            "ov" => {
                if let Ok(v) = raw.parse::<f64>() {
                    snapshot.overage = v;
                    saw_field = true;
                }
            }
            "ovPerm" => {
                snapshot.overage_permitted = raw.eq_ignore_ascii_case("true");
                saw_field = true;
            }
            "rem" => {
                if let Ok(v) = raw.parse::<f64>() {
                    snapshot.percent_remaining = v;
                    saw_field = true;
                }
            }
            "rst" => {
                let decoded = percent_decode(raw);
                if !decoded.is_empty() {
                    snapshot.reset_date = Some(decoded);
                    saw_field = true;
                }
            }
            _ => {}
        }
    }
    saw_field.then_some(snapshot)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// How often the upstream connection is probed while a stream is silent. Well
/// under the ~60s idle cutoff typical of load balancers and NAT tables.
const UPSTREAM_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);

/// Credentialed requests only target entries in this closed set. No request
/// field, API key or config string is used to serialize any part of the URL.
pub(crate) enum CopilotEndpoint {
    Models,
    ChatCompletions,
    Responses,
    Messages,
    CountTokens,
    Embeddings,
}

pub struct CopilotUrl(&'static str);

impl CopilotUrl {
    fn new(tier: config::AccountType, endpoint: CopilotEndpoint) -> Self {
        macro_rules! urls {
            ($path:literal) => {
                [
                    concat!("https://api.githubcopilot.com", $path),
                    concat!("https://api.business.githubcopilot.com", $path),
                    concat!("https://api.enterprise.githubcopilot.com", $path),
                ]
            };
        }
        let urls = match endpoint {
            CopilotEndpoint::Models => urls!("/models"),
            CopilotEndpoint::ChatCompletions => urls!("/chat/completions"),
            CopilotEndpoint::Responses => urls!("/responses"),
            CopilotEndpoint::Messages => urls!("/v1/messages"),
            CopilotEndpoint::CountTokens => urls!("/v1/messages/count_tokens"),
            CopilotEndpoint::Embeddings => urls!("/embeddings"),
        };
        let index = match tier {
            config::AccountType::Individual => 0,
            config::AccountType::Business => 1,
            config::AccountType::Enterprise => 2,
        };
        Self(urls[index])
    }

    pub(crate) fn post(&self, client: &reqwest::Client) -> reqwest::RequestBuilder {
        client.post(self.0)
    }
}

/// How long to serve local token estimates after the upstream counting endpoint
/// reports a rate limit.
const COUNTING_COOLDOWN: Duration = Duration::from_secs(60);

/// Current unix time in milliseconds (13 digits), used for the session id.
fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn with_read_timeout(builder: reqwest::ClientBuilder, seconds: u64) -> reqwest::ClientBuilder {
    if seconds == 0 {
        builder
    } else {
        builder.read_timeout(Duration::from_secs(seconds))
    }
}

impl AppState {
    /// Creates an [`AppState`] with a single `"default"` profile (legacy
    /// single-account mode).
    pub fn new(config: Config, github_token: String) -> Self {
        let account_type = config.effective_account_type();
        let name = config
            .default_profile
            .clone()
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "default".to_string());
        let profile = ProfileInput {
            name: name.clone(),
            account_type,
            github_token,
            login: None,
        };
        Self::new_with_profiles(config, vec![profile], name)
    }

    /// Creates an [`AppState`] with one or more pre-authorized named profiles
    /// and selects `active_profile` as the initial default.
    pub fn new_with_profiles(
        mut config: Config,
        profile_inputs: Vec<ProfileInput>,
        active_profile: String,
    ) -> Self {
        let builder = reqwest::Client::builder()
            .https_only(true)
            // A credentialed request must not be replayed at a redirected origin.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(UPSTREAM_KEEPALIVE_INTERVAL)
            .http2_keep_alive_interval(UPSTREAM_KEEPALIVE_INTERVAL)
            .http2_keep_alive_timeout(Duration::from_secs(20))
            .http2_keep_alive_while_idle(true);
        let http = with_read_timeout(builder, config.upstream_read_timeout_seconds)
            .build()
            .expect("failed to build HTTP client");

        let mut profiles = BTreeMap::new();
        for input in profile_inputs {
            let name = input.name.clone();
            profiles.insert(name, Arc::new(ProfileRuntime::new(input)));
        }
        assert!(
            !profiles.is_empty(),
            "AppState requires at least one account profile"
        );
        let resolved_active = if profiles.contains_key(&active_profile) {
            active_profile
        } else {
            profiles.keys().next().unwrap().clone()
        };
        if let Some(p) = profiles.get(&resolved_active) {
            config.account_type = p.account_type;
            if !config.profiles.is_empty() {
                config.default_profile = Some(resolved_active.clone());
            }
        }

        AppState {
            http,
            config: StdRwLock::new(config),
            profiles: StdRwLock::new(profiles),
            active_profile: StdRwLock::new(resolved_active),
            session_pins: StdRwLock::new(HashMap::new()),
            device_flows: StdRwLock::new(HashMap::new()),
            store: RequestStore::new(1000),
            last_request: Mutex::new(None),
            machine_id: auth::load_or_create_machine_id(),
            started_at: Instant::now(),
        }
    }

    /// Resolves the profile for an incoming conversation using any sticky keys
    /// extracted from the unmodified client request (such as Claude Code's
    /// `session_id` or Codex's `previous_response_id` / `prompt_cache_key`).
    ///
    /// If any key is already pinned to a loaded profile, that profile is reused
    /// and all supplied keys are associated with it. Otherwise the current
    /// default profile is selected and pinned for these keys.
    pub fn resolve_profile_for_keys(&self, keys: &[String]) -> Arc<ProfileRuntime> {
        if keys.is_empty() {
            return self.active_profile_runtime();
        }
        let now = Instant::now();
        let existing_profile_name = {
            let pins = self.session_pins.read().unwrap();
            keys.iter()
                .find_map(|k| pins.get(k).map(|(name, _)| name.clone()))
        };
        let resolved = existing_profile_name
            .and_then(|name| self.profiles.read().unwrap().get(&name).cloned())
            .unwrap_or_else(|| self.active_profile_runtime());

        self.pin_keys_to_profile_at(keys, &resolved.name, now);
        resolved
    }

    /// Associates one or more sticky keys (e.g. a newly minted `response.id`
    /// from `/v1/responses`) with `profile_name`.
    pub fn pin_keys_to_profile(&self, keys: &[String], profile_name: &str) {
        if keys.is_empty() {
            return;
        }
        self.pin_keys_to_profile_at(keys, profile_name, Instant::now());
    }

    fn pin_keys_to_profile_at(&self, keys: &[String], profile_name: &str, now: Instant) {
        let mut pins = self.session_pins.write().unwrap();
        if pins.len() >= MAX_SESSION_PINS {
            pins.retain(|_, (_, seen)| now.duration_since(*seen) < SESSION_PIN_TTL);
            if pins.len() >= MAX_SESSION_PINS {
                // Evict oldest quarter to stay bounded.
                let mut entries: Vec<(String, Instant)> =
                    pins.iter().map(|(k, (_, t))| (k.clone(), *t)).collect();
                entries.sort_by_key(|(_, t)| *t);
                for (k, _) in entries.into_iter().take(MAX_SESSION_PINS / 4) {
                    pins.remove(&k);
                }
            }
        }
        for key in keys {
            pins.insert(key.clone(), (profile_name.to_string(), now));
        }
    }

    /// Number of active sticky session/response pins currently held.
    pub fn pinned_session_count(&self) -> usize {
        self.session_pins.read().unwrap().len()
    }

    /// Clears all sticky session pins so subsequent turns use the active
    /// default profile. Returns how many pins were cleared.
    pub fn clear_session_pins(&self) -> usize {
        let mut pins = self.session_pins.write().unwrap();
        let count = pins.len();
        pins.clear();
        count
    }

    /// Returns the name of the currently active default profile.
    pub fn active_profile_name(&self) -> String {
        self.active_profile.read().unwrap().clone()
    }

    /// Returns a handle to the currently active default profile's runtime.
    pub fn active_profile_runtime(&self) -> Arc<ProfileRuntime> {
        let name = self.active_profile.read().unwrap().clone();
        let profiles = self.profiles.read().unwrap();
        profiles
            .get(&name)
            .cloned()
            .or_else(|| profiles.values().next().cloned())
            .expect("AppState always holds at least one profile")
    }

    /// Returns a snapshot of the active profile's cached model catalog.
    pub async fn models_snapshot(&self) -> Option<serde_json::Value> {
        self.active_profile_runtime().models.read().await.clone()
    }

    /// Summarizes all loaded profiles for the admin console and `/health`.
    pub async fn profile_summaries(&self) -> Vec<ProfileSummary> {
        let active_name = self.active_profile_name();
        let runtimes: Vec<Arc<ProfileRuntime>> =
            { self.profiles.read().unwrap().values().cloned().collect() };
        let mut out = Vec::with_capacity(runtimes.len());
        for rt in runtimes {
            out.push(self.summarize_profile(&rt, rt.name == active_name).await);
        }
        out
    }

    async fn summarize_profile(&self, rt: &ProfileRuntime, active: bool) -> ProfileSummary {
        let (token_present, token_expires_in_seconds) = {
            let tokens = rt.tokens.lock().await;
            let present = tokens.copilot_token.is_some();
            let remaining = tokens.expires_at.saturating_sub(now_secs());
            (present, if present { remaining } else { 0 })
        };
        let models_loaded = rt
            .models
            .read()
            .await
            .as_ref()
            .and_then(|m| m.get("data"))
            .and_then(|d| d.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let login = rt.login.read().unwrap().clone();
        let quota = rt.quotas.read().map(|q| q.clone()).unwrap_or_default();
        ProfileSummary {
            name: rt.name.clone(),
            account_type: rt.account_type,
            login,
            active,
            token_present,
            token_expires_in_seconds,
            models_loaded,
            quota,
        }
    }

    /// Switches the active default profile at runtime without requiring
    /// downstream clients to reconnect or reconfigure.
    ///
    /// Validates and ensures the target profile's Copilot token *before*
    /// flipping the default, so a broken profile leaves the current active
    /// profile untouched. When `clear_pins` is false, existing pinned sessions
    /// remain on their original profile and only new sessions use `name`.
    pub async fn switch_default_profile(
        &self,
        name: &str,
        persist: bool,
        clear_pins: bool,
    ) -> Result<ProfileSummary, String> {
        let target = {
            let profiles = self.profiles.read().unwrap();
            profiles.get(name).cloned()
        }
        .ok_or_else(|| format!("Unknown profile '{name}'"))?;

        // Ensure the target profile has a valid Copilot token before making it
        // the default so we never break live traffic on a bad credential.
        self.ensure_copilot_token_for(&target).await?;

        // Best-effort model catalog prime for the target profile if empty.
        if target.models.read().await.is_none() {
            if let Err(e) = self.load_models_for(&target).await {
                tracing::warn!("Could not load models for profile '{name}': {e}");
            }
        }

        // Flip active profile atomically.
        *self.active_profile.write().unwrap() = target.name.clone();
        if clear_pins {
            let cleared = self.clear_session_pins();
            if cleared > 0 {
                tracing::info!("Cleared {cleared} sticky session pin(s) on profile switch");
            }
        }
        let cfg_to_persist = {
            let mut cfg = self.config.write().unwrap();
            cfg.account_type = target.account_type;
            if !cfg.profiles.is_empty() {
                cfg.default_profile = Some(target.name.clone());
            }
            if persist && !cfg.profiles.is_empty() {
                Some(cfg.clone())
            } else {
                None
            }
        };

        if let Some(cfg) = cfg_to_persist {
            if let Err(e) = config::write_config(&cfg) {
                tracing::warn!("Switched profile to '{name}', but failed to persist config: {e}");
            }
        }

        tracing::info!(
            "✓ Switched default profile to '{}' ({})",
            target.name,
            target.account_type
        );
        Ok(self.summarize_profile(&target, true).await)
    }

    /// Returns the names of loaded profiles whose Copilot token is missing or
    /// within `lead_secs` seconds of expiry.
    pub async fn profiles_needing_token_refresh(&self, lead_secs: u64) -> Vec<Arc<ProfileRuntime>> {
        let runtimes: Vec<Arc<ProfileRuntime>> =
            self.profiles.read().unwrap().values().cloned().collect();
        let now = now_secs();
        let mut due = Vec::new();
        for rt in runtimes {
            let needs = {
                let tokens = rt.tokens.lock().await;
                tokens.copilot_token.is_none() || now >= tokens.expires_at.saturating_sub(lead_secs)
            };
            if needs {
                due.push(rt);
            }
        }
        due
    }

    /// Proactively refreshes Copilot tokens for every loaded profile whose
    /// token is missing or within `lead_secs` seconds of expiry.
    ///
    /// Called periodically from a background task so both the active default
    /// profile and any standby/pinned profiles stay warm without stalling live
    /// client requests.
    pub async fn refresh_expiring_tokens(&self, lead_secs: u64) {
        let due = self.profiles_needing_token_refresh(lead_secs).await;
        for rt in due {
            if let Err(e) = self.refresh_copilot_token_for(&rt).await {
                tracing::warn!(
                    "Background Copilot token refresh failed for profile '{}': {e}",
                    rt.name
                );
            }
        }
    }

    /// Best-effort priming of Copilot tokens and model catalogs for all
    /// non-active profiles at startup (the active profile is primed separately
    /// as a hard startup requirement).
    pub async fn prime_standby_profiles(&self) {
        let active = self.active_profile_name();
        let runtimes: Vec<Arc<ProfileRuntime>> = self
            .profiles
            .read()
            .unwrap()
            .values()
            .filter(|rt| rt.name != active)
            .cloned()
            .collect();
        for rt in runtimes {
            if let Err(e) = self.refresh_copilot_token_for(&rt).await {
                tracing::warn!(
                    "Could not prime Copilot token for standby profile '{}': {e}",
                    rt.name
                );
                continue;
            }
            if let Err(e) = self.load_models_for(&rt).await {
                tracing::warn!(
                    "Could not load models for standby profile '{}': {e}",
                    rt.name
                );
            }
        }
    }

    /// Forces an immediate Copilot token refresh (and best-effort model catalog
    /// refresh) for the named profile, or the active default when `name` is
    /// `None`.
    pub async fn refresh_profile_token(
        &self,
        name: Option<&str>,
    ) -> Result<ProfileSummary, String> {
        let rt = match name {
            Some(n) => self
                .profiles
                .read()
                .unwrap()
                .get(n)
                .cloned()
                .ok_or_else(|| format!("Unknown profile '{n}'"))?,
            None => self.active_profile_runtime(),
        };
        self.refresh_copilot_token_for(&rt).await?;
        if let Err(e) = self.load_models_for(&rt).await {
            tracing::warn!("Could not refresh models for profile '{}': {e}", rt.name);
        }
        let is_active = rt.name == self.active_profile_name();
        Ok(self.summarize_profile(&rt, is_active).await)
    }

    /// Validates a profile enrollment or re-auth request and returns the
    /// non-conflicting token file path to write on completion.
    pub fn validate_profile_token_target(
        &self,
        name: &str,
        reauth: bool,
    ) -> Result<std::path::PathBuf, String> {
        if !config::is_valid_profile_name(name) {
            return Err(
                "Invalid profile name: use 1-64 ASCII letters, digits, '-' or '_'".to_string(),
            );
        }

        // Prevent concurrent Device Flows targeting the same profile name
        // (case-insensitively so Windows/macOS directories cannot collide).
        {
            let flows = self.device_flows.read().unwrap();
            if flows.values().any(|f| {
                matches!(f.outcome, DeviceFlowStatus::Pending) && f.name.eq_ignore_ascii_case(name)
            }) {
                return Err(format!(
                    "A login flow is already in progress for profile '{name}'"
                ));
            }
        }

        let cfg = self.config_snapshot();
        if reauth {
            let exists = self.profiles.read().unwrap().contains_key(name);
            if !exists {
                return Err(format!("Unknown profile '{name}'"));
            }
            let path = if cfg.profiles.is_empty() && name == "default" {
                auth::token_file_path()
            } else {
                let custom = cfg.profiles.get(name).and_then(|p| p.token_file.as_deref());
                auth::profile_token_file_path(name, custom)
            };
            return Ok(path);
        }

        // Adding a new profile: reject case-insensitive name collisions with
        // any loaded or configured profile.
        if self
            .profiles
            .read()
            .unwrap()
            .keys()
            .any(|k| k.eq_ignore_ascii_case(name))
            || cfg.profiles.keys().any(|k| k.eq_ignore_ascii_case(name))
        {
            return Err(format!(
                "Profile '{name}' already exists (names are matched case-insensitively to prevent token file conflicts)"
            ));
        }

        let target = auth::profile_token_file_path(name, None);
        if target.exists() {
            return Err(format!(
                "Token file already exists at {} — choose a different profile name or remove the stale file first",
                target.display()
            ));
        }
        // Also ensure no existing profile's custom `token_file` points to the
        // same path.
        let target_norm = target.to_string_lossy().to_ascii_lowercase();
        for (existing_name, p) in &cfg.profiles {
            let existing_path =
                auth::profile_token_file_path(existing_name, p.token_file.as_deref());
            if existing_path.to_string_lossy().to_ascii_lowercase() == target_norm {
                return Err(format!(
                    "Token file path conflicts with existing profile '{existing_name}'"
                ));
            }
        }
        Ok(target)
    }

    /// Registers a newly authorized profile (or updates an existing profile's
    /// GitHub token on re-auth), persists its token file and `config.yaml`,
    /// and immediately refreshes its Copilot token and model catalog.
    #[allow(clippy::too_many_arguments)]
    pub async fn complete_profile_enrollment(
        &self,
        name: String,
        account_type: config::AccountType,
        github_token: String,
        login: Option<String>,
        token_path: &std::path::Path,
        reauth: bool,
        persist_config: bool,
    ) -> Result<ProfileSummary, String> {
        auth::save_token_to_path(token_path, &github_token);

        let rt = if reauth {
            let existing = self
                .profiles
                .read()
                .unwrap()
                .get(&name)
                .cloned()
                .ok_or_else(|| format!("Unknown profile '{name}'"))?;
            {
                let mut tokens = existing.tokens.lock().await;
                tokens.github_token = github_token;
                tokens.copilot_token = None;
                tokens.expires_at = 0;
            }
            if login.is_some() {
                *existing.login.write().unwrap() = login;
            }
            existing
        } else {
            let new_rt = Arc::new(ProfileRuntime::new(ProfileInput {
                name: name.clone(),
                account_type,
                github_token,
                login,
            }));
            self.profiles
                .write()
                .unwrap()
                .insert(name.clone(), new_rt.clone());
            new_rt
        };

        // Prime Copilot token & model catalog immediately so the profile is
        // ready to serve traffic as soon as the operator switches to it.
        if let Err(e) = self.refresh_copilot_token_for(&rt).await {
            tracing::warn!(
                "Enrolled profile '{}', but Copilot token refresh failed: {e}",
                rt.name
            );
        } else if let Err(e) = self.load_models_for(&rt).await {
            tracing::warn!("Enrolled profile '{}', but model load failed: {e}", rt.name);
        }

        if persist_config && !reauth {
            let cfg_to_write = {
                let mut cfg = self.config.write().unwrap();
                // If upgrading from legacy single-account mode, preserve the
                // existing active profile pointing to the legacy github_token.txt
                // so its token file stays completely separate from the new one.
                if cfg.profiles.is_empty() {
                    let active_rt = self.active_profile_runtime();
                    let legacy_path = auth::token_file_path().display().to_string();
                    cfg.profiles.insert(
                        active_rt.name.clone(),
                        config::ProfileConfig {
                            account_type: active_rt.account_type,
                            token_file: Some(legacy_path),
                        },
                    );
                    cfg.default_profile = Some(active_rt.name.clone());
                }
                cfg.profiles.insert(
                    name.clone(),
                    config::ProfileConfig {
                        account_type,
                        token_file: None,
                    },
                );
                cfg.clone()
            };
            if let Err(e) = config::write_config(&cfg_to_write) {
                tracing::warn!("Enrolled profile '{name}', but failed to persist config.yaml: {e}");
            }
        }

        let is_active = rt.name == self.active_profile_name();
        Ok(self.summarize_profile(&rt, is_active).await)
    }

    /// Records the per-SKU quota headers attached to an upstream response for
    /// the active default profile.
    pub fn record_quota_headers(&self, headers: &HeaderMap) {
        let rt = self.active_profile_runtime();
        self.record_quota_headers_for(&rt, headers);
    }

    /// Records the per-SKU quota headers attached to an upstream response for
    /// a specific profile runtime.
    pub fn record_quota_headers_for(&self, rt: &ProfileRuntime, headers: &HeaderMap) {
        let mut parsed: Vec<(String, QuotaSnapshot)> = Vec::new();
        for (name, value) in headers {
            let Some(sku) = name.as_str().strip_prefix(QUOTA_HEADER_PREFIX) else {
                continue;
            };
            let Ok(value) = value.to_str() else { continue };
            if let Some(snapshot) = parse_quota_snapshot(value) {
                parsed.push((sku.to_string(), snapshot));
            }
        }
        if parsed.is_empty() {
            return;
        }
        if let Ok(mut quotas) = rt.quotas.write() {
            for (sku, snapshot) in parsed {
                quotas.insert(sku, snapshot);
            }
        };
    }

    /// The most recent per-SKU quota reported by the upstream for the active profile.
    pub fn quota_snapshot(&self) -> BTreeMap<String, QuotaSnapshot> {
        let rt = self.active_profile_runtime();
        rt.quotas.read().map(|q| q.clone()).unwrap_or_default()
    }

    /// Seconds this process has been running.
    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    /// Copilot token status as `(present, seconds_until_expiry)` for the active profile.
    /// The remaining lifetime is zero when the token is missing or already expired.
    pub async fn copilot_token_status(&self) -> (bool, u64) {
        let rt = self.active_profile_runtime();
        let tokens = rt.tokens.lock().await;
        let present = tokens.copilot_token.is_some();
        let remaining = tokens.expires_at.saturating_sub(now_secs());
        (present, if present { remaining } else { 0 })
    }

    /// Number of models currently held in the active profile's catalog cache.
    pub async fn model_count(&self) -> usize {
        self.active_profile_runtime()
            .models
            .read()
            .await
            .as_ref()
            .and_then(|m| m.get("data"))
            .and_then(|d| d.as_array())
            .map(|a| a.len())
            .unwrap_or(0)
    }

    /// Looks up a single entry from the active profile's cached model catalog by id.
    pub async fn find_model(&self, id: &str) -> Option<serde_json::Value> {
        self.active_profile_runtime()
            .models
            .read()
            .await
            .as_ref()
            .and_then(|m| m.get("data"))
            .and_then(|d| d.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|m| m.get("id").and_then(|i| i.as_str()) == Some(id))
                    .cloned()
            })
    }

    pub fn config_snapshot(&self) -> Config {
        self.config.read().unwrap().clone()
    }

    pub fn is_debug(&self) -> bool {
        self.config.read().unwrap().debug
    }

    /// Turns body capture on or off for the running process. Debug is read
    /// live on every request, so this takes effect immediately and without a
    /// restart — but it is deliberately not written back to `config.yaml`, so
    /// a proxy that is restarted returns to its configured default rather than
    /// silently keeping capture on forever.
    pub fn set_debug(&self, debug: bool) {
        self.config.write().unwrap().debug = debug;
    }

    pub fn max_connection_retries(&self) -> u32 {
        self.config.read().unwrap().max_connection_retries
    }

    /// Whether upstream token counting is currently rate limited.
    ///
    /// Clients call `/v1/messages/count_tokens` before every turn, so once the
    /// upstream starts refusing there is nothing to gain from asking again on
    /// each one: the local estimate is the answer either way.
    pub fn upstream_counting_paused(&self) -> bool {
        let rt = self.active_profile_runtime();
        let until = *rt.counting_paused_until.read().unwrap();
        match until {
            Some(until) => Instant::now() < until,
            None => false,
        }
    }

    /// Stops attempting upstream token counting for [`COUNTING_COOLDOWN`].
    pub fn pause_upstream_counting(&self) {
        let rt = self.active_profile_runtime();
        *rt.counting_paused_until.write().unwrap() = Some(Instant::now() + COUNTING_COOLDOWN);
    }

    pub fn model_mappings(&self) -> ModelMappings {
        self.config.read().unwrap().model_mappings.clone()
    }

    /// The configured endpoint API key, if authentication is enabled.
    pub fn api_key(&self) -> Option<String> {
        self.config
            .read()
            .unwrap()
            .api_key
            .as_ref()
            .filter(|k| !k.is_empty())
            .cloned()
    }

    pub fn copilot_base_url(&self) -> &'static str {
        self.copilot_base_url_for(&self.active_profile_runtime())
    }

    pub fn copilot_base_url_for(&self, rt: &ProfileRuntime) -> &'static str {
        match rt.account_type {
            config::AccountType::Individual => "https://api.githubcopilot.com",
            config::AccountType::Business => "https://api.business.githubcopilot.com",
            config::AccountType::Enterprise => "https://api.enterprise.githubcopilot.com",
        }
    }

    pub(crate) fn copilot_url(&self, endpoint: CopilotEndpoint) -> CopilotUrl {
        self.copilot_url_for(&self.active_profile_runtime(), endpoint)
    }

    pub(crate) fn copilot_url_for(
        &self,
        rt: &ProfileRuntime,
        endpoint: CopilotEndpoint,
    ) -> CopilotUrl {
        CopilotUrl::new(rt.account_type, endpoint)
    }

    pub fn config_path(&self) -> String {
        config::config_path().display().to_string()
    }

    pub fn reload_config(&self) -> Result<Config, String> {
        let cfg = config::load_config()?;
        *self.config.write().unwrap() = cfg.clone();
        Ok(cfg)
    }

    /// Headers used when talking to the GitHub REST API (token exchange).
    fn github_headers(&self, github_token: &str) -> HeaderMap {
        let cfg = self.config_snapshot();
        let mut h = HeaderMap::new();
        h.insert("Content-Type", HeaderValue::from_static("application/json"));
        h.insert("Accept", HeaderValue::from_static("application/json"));
        insert(&mut h, "Authorization", &format!("token {github_token}"));
        insert(
            &mut h,
            "Editor-Version",
            &format!("vscode/{}", cfg.vscode_version),
        );
        insert(
            &mut h,
            "Editor-Plugin-Version",
            &cfg.editor_plugin_version(),
        );
        insert(&mut h, "User-Agent", &cfg.user_agent());
        insert(&mut h, "X-GitHub-Api-Version", &cfg.api_version);
        h.insert(
            "X-VSCode-User-Agent-Library-Version",
            HeaderValue::from_static("electron-fetch"),
        );
        h
    }

    /// Headers used when talking to the upstream Copilot API for the active profile.
    ///
    /// `vision` adds the `Copilot-Vision-Request` header. A fresh
    /// `X-Request-Id` is generated for every call.
    pub async fn copilot_headers(&self, vision: bool) -> HeaderMap {
        let rt = self.active_profile_runtime();
        self.copilot_headers_for(&rt, vision).await
    }

    pub async fn copilot_headers_for(&self, rt: &ProfileRuntime, vision: bool) -> HeaderMap {
        let cfg = self.config_snapshot();
        let copilot_token = {
            let tokens = rt.tokens.lock().await;
            tokens.copilot_token.clone().unwrap_or_default()
        };
        let mut h = HeaderMap::new();
        let auth_value = format!("Bearer {}", copilot_token);
        insert(&mut h, "Authorization", &auth_value);
        h.insert("Content-Type", HeaderValue::from_static("application/json"));
        h.insert(
            "Copilot-Integration-Id",
            HeaderValue::from_static("vscode-chat"),
        );
        insert(
            &mut h,
            "Editor-Version",
            &format!("vscode/{}", cfg.vscode_version),
        );
        insert(
            &mut h,
            "Editor-Plugin-Version",
            &cfg.editor_plugin_version(),
        );
        insert(&mut h, "User-Agent", &cfg.user_agent());
        h.insert(
            "OpenAI-Intent",
            HeaderValue::from_static("conversation-panel"),
        );
        // The real Copilot client identifies its organization and installation,
        // which helps requests look like genuine editor traffic.
        h.insert(
            "openai-organization",
            HeaderValue::from_static("github-copilot"),
        );
        insert(&mut h, "vscode-machineid", &self.machine_id);
        insert(&mut h, "vscode-sessionid", &rt.session_id);
        insert(&mut h, "X-GitHub-Api-Version", &cfg.api_version);
        // The latest Copilot client mirrors the request intent in the
        // `X-Interaction-Type` header for non-subagent/background requests.
        h.insert(
            "X-Interaction-Type",
            HeaderValue::from_static("conversation-panel"),
        );
        // A single request id is shared between `X-Request-Id` and
        // `X-Agent-Task-Id`, matching the latest Copilot client behavior.
        let request_id = uuid::Uuid::new_v4().to_string();
        insert(&mut h, "X-Request-Id", &request_id);
        insert(&mut h, "X-Agent-Task-Id", &request_id);
        h.insert(
            "X-VSCode-User-Agent-Library-Version",
            HeaderValue::from_static("electron-fetch"),
        );
        if vision {
            h.insert("Copilot-Vision-Request", HeaderValue::from_static("true"));
        }
        h
    }

    /// Resolves the Copilot chat-completions URL and headers.
    pub async fn chat_upstream(&self, vision: bool) -> (CopilotUrl, HeaderMap) {
        let url = self.copilot_url(CopilotEndpoint::ChatCompletions);
        (url, self.copilot_headers(vision).await)
    }

    /// Upstream URL and headers for the catalog's `ws:/responses` surface.
    ///
    /// The WebSocket lives on the same host as the HTTP API and authenticates
    /// identically — the token response carries no separate websocket endpoint,
    /// and `endpoints.api` is the only host involved. Discovered by probing;
    /// GitHub publishes no documentation for the inference API.
    pub async fn ws_responses_upstream(&self) -> (String, HeaderMap) {
        let rt = self.active_profile_runtime();
        self.ws_responses_upstream_for(&rt).await
    }

    pub async fn ws_responses_upstream_for(&self, rt: &ProfileRuntime) -> (String, HeaderMap) {
        let host = self
            .copilot_base_url_for(rt)
            .strip_prefix("https://")
            .expect("Copilot endpoints are fixed HTTPS origins");
        (
            format!("wss://{host}/responses"),
            self.copilot_headers_for(rt, false).await,
        )
    }

    /// Refreshes the active profile's Copilot token if it is missing or within
    /// 60 seconds of expiry.
    pub async fn ensure_copilot_token(&self) -> Result<(), String> {
        let rt = self.active_profile_runtime();
        self.ensure_copilot_token_for(&rt).await
    }

    pub async fn ensure_copilot_token_for(&self, rt: &ProfileRuntime) -> Result<(), String> {
        {
            let tokens = rt.tokens.lock().await;
            if tokens.copilot_token.is_some() && now_secs() < tokens.expires_at.saturating_sub(60) {
                return Ok(());
            }
        }
        self.refresh_copilot_token_for(rt).await
    }

    /// Forces a Copilot token refresh for the active profile.
    pub async fn refresh_copilot_token(&self) -> Result<(), String> {
        let rt = self.active_profile_runtime();
        self.refresh_copilot_token_for(&rt).await
    }

    async fn refresh_copilot_token_for(&self, rt: &ProfileRuntime) -> Result<(), String> {
        let github_token = {
            let tokens = rt.tokens.lock().await;
            tokens.github_token.clone()
        };
        tracing::info!("Refreshing Copilot token for profile '{}'...", rt.name);
        let headers = self.github_headers(&github_token);
        let (token, expires_at) = auth::fetch_copilot_token(&self.http, headers).await?;
        if self.config_snapshot().show_token {
            tracing::info!("GitHub token ({}): {github_token}", rt.name);
            tracing::info!("Copilot token ({}): {token}", rt.name);
        }
        let mut tokens = rt.tokens.lock().await;
        tokens.copilot_token = Some(token);
        tokens.expires_at = expires_at;
        tracing::info!(
            "Copilot token refreshed successfully for profile '{}'",
            rt.name
        );
        Ok(())
    }

    /// Fetches the list of available models from upstream for the active
    /// profile and caches it.
    pub async fn load_models(&self) -> Result<(), String> {
        let rt = self.active_profile_runtime();
        self.load_models_for(&rt).await
    }

    async fn load_models_for(&self, rt: &ProfileRuntime) -> Result<(), String> {
        self.ensure_copilot_token_for(rt).await?;
        let url = CopilotUrl::new(rt.account_type, CopilotEndpoint::Models);
        let headers = self.copilot_headers_for(rt, false).await;
        let resp = self
            .http
            .get(url.0)
            .headers(headers)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("Failed to fetch models: {}", resp.status()));
        }
        let json: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
        let count = json
            .get("data")
            .and_then(|d| d.as_array())
            .map(|a| a.len())
            .unwrap_or(0);

        *rt.models.write().await = Some(json);
        *rt.models_loaded_at.lock().await = Some(Instant::now());
        tracing::info!("Loaded {count} models for profile '{}'", rt.name);
        Ok(())
    }

    pub async fn ensure_models_fresh(&self, max_age: Duration) -> Result<(), String> {
        let rt = self.active_profile_runtime();
        let needs_refresh = {
            if rt.models.read().await.is_none() {
                true
            } else {
                let loaded_at = rt.models_loaded_at.lock().await;
                match *loaded_at {
                    Some(t) => t.elapsed() >= max_age,
                    None => true,
                }
            }
        };
        if needs_refresh {
            self.load_models_for(&rt).await?;
        }
        Ok(())
    }

    /// Returns true if the named model advertises support for a given
    /// upstream endpoint (e.g. `/v1/messages` or `/responses`).
    pub async fn model_supports_endpoint(&self, model: &str, endpoint: &str) -> bool {
        let rt = self.active_profile_runtime();
        self.model_supports_endpoint_for(&rt, model, endpoint).await
    }

    pub async fn model_supports_endpoint_for(
        &self,
        rt: &ProfileRuntime,
        model: &str,
        endpoint: &str,
    ) -> bool {
        let models = rt.models.read().await;
        let Some(models) = models.as_ref() else {
            return false;
        };
        models
            .get("data")
            .and_then(|d| d.as_array())
            .map(|arr| {
                arr.iter().any(|m| {
                    m.get("id").and_then(|i| i.as_str()) == Some(model)
                        && m.get("supported_endpoints")
                            .and_then(|e| e.as_array())
                            .map(|eps| eps.iter().any(|e| e.as_str() == Some(endpoint)))
                            .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    }

    /// Whether the model should use the direct Anthropic upstream path.
    pub async fn use_direct_anthropic(&self, model: &str) -> bool {
        let rt = self.active_profile_runtime();
        self.use_direct_anthropic_for(&rt, model).await
    }

    pub async fn use_direct_anthropic_for(&self, rt: &ProfileRuntime, model: &str) -> bool {
        if self.config_snapshot().redirect_anthropic {
            return false;
        }
        self.model_supports_endpoint_for(rt, model, "/v1/messages")
            .await
    }

    /// Copilot premium-request cost for a model, from the catalog's
    /// `billing.multiplier`. `None` when the catalog does not price the model.
    pub async fn model_premium_multiplier(&self, model: &str) -> Option<f64> {
        let rt = self.active_profile_runtime();
        self.model_premium_multiplier_for(&rt, model).await
    }

    pub async fn model_premium_multiplier_for(
        &self,
        rt: &ProfileRuntime,
        model: &str,
    ) -> Option<f64> {
        rt.models
            .read()
            .await
            .as_ref()
            .and_then(|catalog| premium_multiplier_from_catalog(catalog, model))
    }

    /// Maximum output tokens advertised for a model
    /// (`capabilities.limits.max_output_tokens`). Used to fill in a missing
    /// `max_tokens`, which some Copilot models reject the request without.
    pub async fn model_max_output_tokens(&self, model: &str) -> Option<u64> {
        self.active_profile_runtime()
            .models
            .read()
            .await
            .as_ref()
            .and_then(|m| m.get("data"))
            .and_then(|d| d.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|m| m.get("id").and_then(|i| i.as_str()) == Some(model))
                    .and_then(|m| m.get("capabilities"))
                    .and_then(|c| c.get("limits"))
                    .and_then(|l| l.get("max_output_tokens"))
                    .and_then(|t| t.as_u64())
            })
    }

    /// Returns the tokenizer name advertised by the model's catalog entry
    /// (`capabilities.tokenizer`), used to pick a tiktoken encoder for local
    /// token estimation. Falls back to `cl100k_base` when unknown.
    pub async fn model_tokenizer(&self, model: &str) -> String {
        let rt = self.active_profile_runtime();
        let models = rt.models.read().await;
        models
            .as_ref()
            .and_then(|m| m.get("data"))
            .and_then(|d| d.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|m| m.get("id").and_then(|i| i.as_str()) == Some(model))
                    .and_then(|m| m.get("capabilities"))
                    .and_then(|c| c.get("tokenizer"))
                    .and_then(|t| t.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| "cl100k_base".to_string())
    }

    /// Whether the named model advertises an extended (>200K) context window,
    /// i.e. the 1M-token tier unlocked by the `context-1m-2025-08-07` beta on
    /// the Anthropic-native endpoint. Reads `max_context_window_tokens` from the
    /// cached model catalog; returns false when the catalog is unavailable.
    pub async fn model_supports_1m(&self, model: &str) -> bool {
        let rt = self.active_profile_runtime();
        self.model_supports_1m_for(&rt, model).await
    }

    pub async fn model_supports_1m_for(&self, rt: &ProfileRuntime, model: &str) -> bool {
        let models = rt.models.read().await;
        let Some(models) = models.as_ref() else {
            return false;
        };
        models
            .get("data")
            .and_then(|d| d.as_array())
            .map(|arr| {
                arr.iter().any(|m| {
                    m.get("id").and_then(|i| i.as_str()) == Some(model)
                        && m.get("capabilities")
                            .and_then(|c| c.get("limits"))
                            .and_then(|l| l.get("max_context_window_tokens"))
                            .and_then(|t| t.as_u64())
                            .map(|t| t > 200_000)
                            .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    }

    /// Returns the list of `reasoning_effort` levels advertised by the model in
    /// the cached Copilot catalog (`capabilities.supports.reasoning_effort`).
    /// Returns an empty vector when the catalog is unavailable or the model
    /// does not advertise reasoning effort levels.
    pub async fn model_reasoning_efforts_for(
        &self,
        rt: &ProfileRuntime,
        model: &str,
    ) -> Vec<String> {
        let models = rt.models.read().await;
        models
            .as_ref()
            .and_then(|m| m.get("data"))
            .and_then(|d| d.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|m| m.get("id").and_then(|i| i.as_str()) == Some(model))
                    .and_then(|m| m.get("capabilities"))
                    .and_then(|c| c.get("supports"))
                    .and_then(|s| s.get("reasoning_effort"))
                    .and_then(|e| e.as_array())
                    .map(|efforts| {
                        efforts
                            .iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
            })
            .unwrap_or_default()
    }

    /// Fetches the Copilot quota/usage summary for the active profile's
    /// GitHub account via `GET /copilot_internal/user`.
    pub async fn fetch_usage(&self) -> Result<serde_json::Value, String> {
        let rt = self.active_profile_runtime();
        let github_token = {
            let tokens = rt.tokens.lock().await;
            tokens.github_token.clone()
        };
        let url = format!("{}/copilot_internal/user", crate::config::GITHUB_API);
        let headers = self.github_headers(&github_token);
        let resp = self
            .http
            .get(&url)
            .headers(headers)
            .send()
            .await
            .map_err(|e| format!("Failed to fetch usage: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("Failed to fetch usage: {status} {body}"));
        }
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse usage: {e}"))?;
        if let Some(login) = v
            .get("login")
            .and_then(|l| l.as_str())
            .filter(|s| !s.is_empty())
        {
            *rt.login.write().unwrap() = Some(login.to_string());
        }
        Ok(v)
    }

    /// Applies manual approval and rate limiting before a request is forwarded.
    ///
    /// Returns `Err(message)` when the request should be rejected (HTTP 429
    /// because rate limiting is active and `rate_limit_wait` is disabled);
    /// otherwise returns `Ok(())`, possibly after sleeping or waiting for
    /// interactive approval.
    pub async fn apply_request_gate(&self, endpoint: &str) -> Result<(), String> {
        let cfg = self.config_snapshot();
        if cfg.manual_approve {
            println!("\n[manual] Approve request to {endpoint}? Press Enter to continue...");
            let mut line = String::new();
            // Read a line from stdin without blocking the async runtime.
            let _ =
                tokio::task::spawn_blocking(move || std::io::stdin().read_line(&mut line)).await;
        }

        if let Some(limit) = cfg.rate_limit_seconds {
            if limit > 0 {
                let limit = Duration::from_secs(limit);
                let mut last = self.last_request.lock().await;
                if let Some(prev) = *last {
                    let elapsed = prev.elapsed();
                    if elapsed < limit {
                        let remaining = limit - elapsed;
                        if cfg.rate_limit_wait {
                            tracing::info!(
                                "[rate-limit] waiting {:.1}s before forwarding {endpoint}",
                                remaining.as_secs_f64()
                            );
                            tokio::time::sleep(remaining).await;
                        } else {
                            return Err(format!(
                                "Rate limit exceeded; retry in {:.1}s",
                                remaining.as_secs_f64()
                            ));
                        }
                    }
                }
                *last = Some(Instant::now());
            }
        }
        Ok(())
    }
}

fn insert(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let (Ok(n), Ok(v)) = (
        HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(value),
    ) {
        headers.insert(n, v);
    }
}

/// Reshapes the raw `/copilot_internal/user` response into a compact usage
/// summary: the account and plan it belongs to, the quota reset date, and a
/// per-category breakdown (entitlement / remaining / percent remaining /
/// unlimited) for each entry in `quota_snapshots`. The original payload is
/// preserved under `raw` so callers never lose information the upstream may add.
pub fn summarize_usage(raw: &serde_json::Value) -> serde_json::Value {
    use serde_json::json;

    let mut quotas = serde_json::Map::new();
    if let Some(snapshots) = raw.get("quota_snapshots").and_then(|s| s.as_object()) {
        for (name, snap) in snapshots {
            let unlimited = snap
                .get("unlimited")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let entitlement = snap.get("entitlement").and_then(|v| v.as_f64());
            let remaining = snap.get("remaining").and_then(|v| v.as_f64());
            let percent_remaining = snap.get("percent_remaining").and_then(|v| v.as_f64());
            // The upstream's own consumption figure. Reported rather than
            // derived because `entitlement - remaining` does not reproduce it:
            // measured on a live enterprise seat, that subtraction gave 43,774
            // against a reported 44,553.
            let credits_used = snap.get("credits_used").and_then(|v| v.as_f64());
            quotas.insert(
                name.clone(),
                json!({
                    "unlimited": unlimited,
                    "entitlement": entitlement,
                    "remaining": remaining,
                    "percent_remaining": percent_remaining,
                    "credits_used": credits_used,
                }),
            );
        }
    }

    let plan = raw
        .get("copilot_plan")
        .and_then(|p| p.as_str())
        .map(|s| s.to_string());
    let reset_date = raw
        .get("quota_reset_date")
        .and_then(|d| d.as_str())
        .map(|s| s.to_string());
    // Which account the quota is being spent from. Without it a figure on a
    // dashboard says nothing the moment more than one token is in play.
    let login = raw
        .get("login")
        .and_then(|l| l.as_str())
        .map(|s| s.to_string());
    // Decides what the entitlement is denominated in: AI units, not interactions.
    let token_based_billing = raw.get("token_based_billing").and_then(|t| t.as_bool());
    // Every SKU carries the same snapshot time; lifting it lets a caller say how
    // stale these figures are, which a cached or slowly-polled copy cannot.
    let as_of = raw
        .get("quota_snapshots")
        .and_then(|s| s.as_object())
        .and_then(|m| {
            m.values()
                .find_map(|snap| snap.get("timestamp_utc").and_then(|t| t.as_str()))
        })
        .map(|s| s.to_string());

    json!({
        "plan": plan,
        "login": login,
        "token_based_billing": token_based_billing,
        "as_of": as_of,
        "quota_reset_date": reset_date,
        "quotas": quotas,
        "raw": raw,
    })
}

/// Extracts a model's Copilot premium-request cost from a `/models` catalog
/// payload.
///
/// Returns `None` when the model is absent from the catalog or carries no
/// `billing.multiplier`, so a model the catalog never priced is not silently
/// counted as a full premium request.
fn premium_multiplier_from_catalog(catalog: &serde_json::Value, model: &str) -> Option<f64> {
    catalog
        .get("data")?
        .as_array()?
        .iter()
        .find(|m| m.get("id").and_then(|i| i.as_str()) == Some(model))?
        .get("billing")?
        .get("multiplier")?
        .as_f64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use serde_json::json;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn parses_a_real_quota_header() {
        // Captured verbatim from a live Copilot response.
        let q = parse_quota_snapshot(
            "ent=-1&ov=0.0&ovPerm=true&rem=100.0&rst=2026-08-01T00%3A00%3A00Z",
        )
        .expect("header should parse");
        assert_eq!(q.entitlement, -1.0);
        assert!(q.unlimited, "a negative entitlement means unlimited");
        assert_eq!(q.overage, 0.0);
        assert!(q.overage_permitted);
        assert_eq!(q.percent_remaining, 100.0);
        // The date arrives percent-encoded and must be decoded.
        assert_eq!(q.reset_date.as_deref(), Some("2026-08-01T00:00:00Z"));
    }

    #[test]
    fn parses_a_capped_sku() {
        let q = parse_quota_snapshot("ent=300&ov=12.5&ovPerm=false&rem=42.5").unwrap();
        assert_eq!(q.entitlement, 300.0);
        assert!(!q.unlimited);
        assert_eq!(q.overage, 12.5);
        assert!(!q.overage_permitted);
        assert_eq!(q.percent_remaining, 42.5);
        assert!(q.reset_date.is_none());
    }

    #[test]
    fn unrecognized_quota_headers_are_ignored() {
        // These headers are undocumented; if the shape changes we must report
        // nothing rather than a confident zero.
        assert!(parse_quota_snapshot("").is_none());
        assert!(parse_quota_snapshot("garbage").is_none());
        assert!(parse_quota_snapshot("unknown=1&other=2").is_none());
        // A partially recognizable value still yields what it does contain.
        assert_eq!(
            parse_quota_snapshot("rem=7.5&junk=x")
                .unwrap()
                .percent_remaining,
            7.5
        );
    }

    #[test]
    fn counting_cooldown_expires_on_its_own() {
        let state = AppState::new(Config::default(), "t".into());
        assert!(!state.upstream_counting_paused());

        state.pause_upstream_counting();
        assert!(state.upstream_counting_paused());

        // An elapsed deadline lifts the pause without anyone clearing it.
        *state
            .active_profile_runtime()
            .counting_paused_until
            .write()
            .unwrap() = Some(Instant::now() - Duration::from_secs(1));
        assert!(!state.upstream_counting_paused());
    }

    #[test]
    fn quota_headers_are_recorded_per_sku() {
        let state = AppState::new(Config::default(), "t".into());
        assert!(state.quota_snapshot().is_empty());

        let mut h = HeaderMap::new();
        h.insert(
            "x-quota-snapshot-chat",
            HeaderValue::from_static("ent=-1&ov=0.0&ovPerm=false&rem=100.0"),
        );
        h.insert(
            "x-quota-snapshot-premium_interactions",
            HeaderValue::from_static("ent=300&ov=0.0&ovPerm=true&rem=88.0"),
        );
        h.insert(
            "content-type",
            HeaderValue::from_static("text/event-stream"),
        );
        state.record_quota_headers(&h);

        let q = state.quota_snapshot();
        assert_eq!(q.len(), 2, "only the quota headers are captured: {q:?}");
        assert_eq!(q["chat"].percent_remaining, 100.0);
        assert_eq!(q["premium_interactions"].percent_remaining, 88.0);
        assert_eq!(q["premium_interactions"].entitlement, 300.0);

        // A later response updates in place.
        let mut h2 = HeaderMap::new();
        h2.insert(
            "x-quota-snapshot-premium_interactions",
            HeaderValue::from_static("ent=300&ov=0.0&ovPerm=true&rem=87.0"),
        );
        state.record_quota_headers(&h2);
        let q = state.quota_snapshot();
        assert_eq!(q["premium_interactions"].percent_remaining, 87.0);
        // Untouched SKUs keep their previous value.
        assert_eq!(q["chat"].percent_remaining, 100.0);
    }

    #[test]
    fn responses_without_quota_headers_leave_the_cache_alone() {
        let state = AppState::new(Config::default(), "t".into());
        let mut h = HeaderMap::new();
        h.insert(
            "x-quota-snapshot-chat",
            HeaderValue::from_static("ent=-1&rem=55.0"),
        );
        state.record_quota_headers(&h);

        // An upstream that stops sending them must not wipe what we know.
        state.record_quota_headers(&HeaderMap::new());
        assert_eq!(state.quota_snapshot()["chat"].percent_remaining, 55.0);
    }

    /// Serves one request: SSE headers plus half an event, then stalls forever
    /// without ever closing the socket. Returns the bound address.
    async fn stalling_upstream() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\n\
                          Content-Type: text/event-stream\r\n\
                          Transfer-Encoding: chunked\r\n\r\n",
                    )
                    .await;
                // A chunk that stops in the middle of a `data:` line.
                let partial: &[u8] = b"data: {\"partial\":";
                let _ = sock
                    .write_all(format!("{:X}\r\n", partial.len()).as_bytes())
                    .await;
                let _ = sock.write_all(partial).await;
                let _ = sock.write_all(b"\r\n").await;
                let _ = sock.flush().await;
                std::future::pending::<()>().await;
            }
        });
        format!("http://{addr}/")
    }

    /// The streaming paths only notice a dead upstream when the body stream
    /// yields an error. Without a read timeout a half-open connection yields
    /// neither data nor error nor end-of-stream, so the request hangs forever
    /// and none of the stream-interrupted handling ever runs.
    #[tokio::test]
    async fn read_timeout_surfaces_a_stalled_upstream_as_an_error() {
        let url = stalling_upstream().await;
        let client = with_read_timeout(reqwest::Client::builder(), 1)
            .build()
            .unwrap();
        let resp = client.get(&url).send().await.expect("headers arrive");
        assert!(resp.status().is_success());

        let mut stream = resp.bytes_stream();
        let first = stream.next().await.expect("first chunk").expect("is data");
        assert_eq!(&first[..], b"data: {\"partial\":");

        let outcome = tokio::time::timeout(Duration::from_secs(15), stream.next()).await;
        let item = outcome.expect("must not hang past the read timeout");
        let err = item.expect("stream must yield an item").unwrap_err();
        assert!(
            err.is_timeout(),
            "expected a timeout error, got: {err:?} ({err})"
        );
    }

    /// Setting the timeout to zero disables it, for operators who would rather
    /// let a stream run indefinitely.
    #[tokio::test]
    async fn read_timeout_can_be_disabled() {
        let url = stalling_upstream().await;
        let client = with_read_timeout(reqwest::Client::builder(), 0)
            .build()
            .unwrap();
        let resp = client.get(&url).send().await.expect("headers arrive");
        let mut stream = resp.bytes_stream();
        let _ = stream.next().await;
        let outcome = tokio::time::timeout(Duration::from_secs(3), stream.next()).await;
        assert!(outcome.is_err(), "expected the stream to still be hanging");
    }

    #[tokio::test]
    async fn upstream_transport_rejects_plain_http_before_connecting() {
        let state = AppState::new(Config::default(), "test-only".into());
        let err = state
            .http
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .unwrap_err();
        assert!(err.is_builder());
    }

    #[test]
    fn credentialed_requests_only_use_the_public_origin_and_route() {
        use config::AccountType::{Business, Enterprise, Individual};
        for tier in [Individual, Business, Enterprise] {
            let cfg = Config {
                account_type: tier,
                api_key: Some("local-test-key".into()),
                ..Config::default()
            };
            let state = AppState::new(cfg, "github-test-key".into());
            for (endpoint, path) in [
                (CopilotEndpoint::Models, "/models"),
                (CopilotEndpoint::ChatCompletions, "/chat/completions"),
                (CopilotEndpoint::Responses, "/responses"),
                (CopilotEndpoint::Messages, "/v1/messages"),
                (CopilotEndpoint::CountTokens, "/v1/messages/count_tokens"),
                (CopilotEndpoint::Embeddings, "/embeddings"),
            ] {
                let request = state
                    .copilot_url(endpoint)
                    .post(&state.http)
                    .bearer_auth("copilot-test-key")
                    .build()
                    .unwrap();
                assert_eq!(
                    request.url().as_str(),
                    format!("{}{path}", state.copilot_base_url())
                );
            }
        }
    }

    #[test]
    fn premium_multiplier_reads_billing_from_the_catalog() {
        // Shape taken from a real `GET /models` response.
        let catalog = json!({"data": [
            {"id": "claude-opus-5", "billing": {"is_premium": true, "multiplier": 1.0}},
            {"id": "gpt-4.1", "billing": {"is_premium": false, "multiplier": 0.0}},
            {"id": "discounted", "billing": {"is_premium": true, "multiplier": 0.33}},
            {"id": "no-billing-block"}
        ]});
        assert_eq!(
            premium_multiplier_from_catalog(&catalog, "claude-opus-5"),
            Some(1.0)
        );
        assert_eq!(
            premium_multiplier_from_catalog(&catalog, "gpt-4.1"),
            Some(0.0)
        );
        assert_eq!(
            premium_multiplier_from_catalog(&catalog, "discounted"),
            Some(0.33)
        );
        // A model without billing metadata, or one that is not in the catalog
        // at all, must stay unknown rather than defaulting to a full request.
        assert_eq!(
            premium_multiplier_from_catalog(&catalog, "no-billing-block"),
            None
        );
        assert_eq!(
            premium_multiplier_from_catalog(&catalog, "nonexistent"),
            None
        );
    }

    #[test]
    fn premium_multiplier_survives_a_malformed_catalog() {
        assert_eq!(
            premium_multiplier_from_catalog(&json!({}), "claude-opus-5"),
            None
        );
        assert_eq!(
            premium_multiplier_from_catalog(&json!({"data": "not-an-array"}), "x"),
            None
        );
    }

    #[tokio::test]
    async fn profiles_isolate_state_and_switch_default_transparently() {
        let mut cfg = Config::default();
        cfg.profiles.insert(
            "personal".into(),
            config::ProfileConfig {
                account_type: config::AccountType::Individual,
                token_file: None,
            },
        );
        cfg.profiles.insert(
            "work".into(),
            config::ProfileConfig {
                account_type: config::AccountType::Enterprise,
                token_file: None,
            },
        );
        cfg.default_profile = Some("personal".into());

        let state = AppState::new_with_profiles(
            cfg,
            vec![
                ProfileInput {
                    name: "personal".into(),
                    account_type: config::AccountType::Individual,
                    github_token: "gho_personal".into(),
                    login: Some("alice".into()),
                },
                ProfileInput {
                    name: "work".into(),
                    account_type: config::AccountType::Enterprise,
                    github_token: "gho_work".into(),
                    login: Some("alice-corp".into()),
                },
            ],
            "personal".into(),
        );

        // Pre-seed valid Copilot tokens and models for both profiles so switch
        // does not hit the live network.
        for (name, tok, model_id) in [
            ("personal", "cop_personal", "model-personal"),
            ("work", "cop_work", "model-work"),
        ] {
            let rt = state.profiles.read().unwrap().get(name).unwrap().clone();
            {
                let mut t = rt.tokens.lock().await;
                t.copilot_token = Some(tok.into());
                t.expires_at = u64::MAX;
            }
            *rt.models.write().await = Some(json!({"data": [{"id": model_id}]}));
        }

        // Record quota on personal only.
        let mut h = HeaderMap::new();
        h.insert(
            "x-quota-snapshot-chat",
            HeaderValue::from_static("ent=-1&rem=42.0"),
        );
        state.record_quota_headers(&h);

        assert_eq!(state.active_profile_name(), "personal");
        assert_eq!(state.copilot_base_url(), "https://api.githubcopilot.com");
        assert_eq!(
            state
                .copilot_headers(false)
                .await
                .get("Authorization")
                .unwrap(),
            "Bearer cop_personal"
        );
        assert_eq!(state.quota_snapshot()["chat"].percent_remaining, 42.0);
        assert!(state.find_model("model-personal").await.is_some());
        assert!(state.find_model("model-work").await.is_none());

        // Switching to an unknown profile fails and keeps personal active.
        assert!(state
            .switch_default_profile("nope", false, false)
            .await
            .is_err());
        assert_eq!(state.active_profile_name(), "personal");

        // Pin an active conversation to personal before switching.
        let pinned_key = vec!["session:conv-1".to_string()];
        assert_eq!(state.resolve_profile_for_keys(&pinned_key).name, "personal");

        // Switching to work (clear_pins = false) updates default for new sessions
        // while keeping conv-1 pinned to personal.
        let summary = state
            .switch_default_profile("work", false, false)
            .await
            .unwrap();
        assert_eq!(summary.name, "work");
        assert!(summary.active);
        assert_eq!(summary.login.as_deref(), Some("alice-corp"));
        assert_eq!(state.active_profile_name(), "work");
        assert_eq!(state.resolve_profile_for_keys(&pinned_key).name, "personal");
        assert_eq!(
            state
                .resolve_profile_for_keys(&["session:conv-2".to_string()])
                .name,
            "work"
        );

        // Switching with clear_pins = true moves existing sessions on next turn.
        let _ = state
            .switch_default_profile("work", false, true)
            .await
            .unwrap();
        assert_eq!(state.pinned_session_count(), 0);
        assert_eq!(state.resolve_profile_for_keys(&pinned_key).name, "work");
        assert_eq!(
            state.copilot_base_url(),
            "https://api.enterprise.githubcopilot.com"
        );
        assert_eq!(
            state
                .copilot_headers(false)
                .await
                .get("Authorization")
                .unwrap(),
            "Bearer cop_work"
        );
        assert_eq!(state.quota_snapshot().len(), 0);
        assert!(state.find_model("model-work").await.is_some());
    }

    #[test]
    fn profile_token_target_prevents_case_and_file_conflicts() {
        let mut cfg = Config::default();
        cfg.profiles.insert(
            "work".into(),
            config::ProfileConfig {
                account_type: config::AccountType::Enterprise,
                token_file: None,
            },
        );
        let state = AppState::new_with_profiles(
            cfg,
            vec![ProfileInput {
                name: "work".into(),
                account_type: config::AccountType::Enterprise,
                github_token: "gho_w".into(),
                login: None,
            }],
            "work".into(),
        );

        // Case-insensitive collision with existing profile is rejected.
        let err = state
            .validate_profile_token_target("WORK", false)
            .unwrap_err();
        assert!(err.contains("already exists"), "got: {err}");

        // Invalid name is rejected.
        assert!(state
            .validate_profile_token_target("../bad", false)
            .is_err());

        // Re-auth requires an existing profile and resolves its own path.
        assert!(state
            .validate_profile_token_target("missing", true)
            .is_err());
        let reauth_path = state.validate_profile_token_target("work", true).unwrap();
        assert!(reauth_path.ends_with("github_token.txt"));

        // Distinct non-existing profile gets its own isolated directory.
        let fresh = format!("fresh-{}", uuid::Uuid::new_v4().simple());
        let fresh_path = state.validate_profile_token_target(&fresh, false).unwrap();
        assert!(fresh_path.to_string_lossy().contains(&fresh));
        assert_ne!(fresh_path, reauth_path);
    }

    #[tokio::test]
    async fn profiles_needing_token_refresh_selects_missing_and_soon_expiring() {
        let state = AppState::new_with_profiles(
            Config::default(),
            vec![
                ProfileInput {
                    name: "fresh".into(),
                    account_type: config::AccountType::Individual,
                    github_token: "gho_1".into(),
                    login: None,
                },
                ProfileInput {
                    name: "expiring".into(),
                    account_type: config::AccountType::Business,
                    github_token: "gho_2".into(),
                    login: None,
                },
                ProfileInput {
                    name: "missing".into(),
                    account_type: config::AccountType::Enterprise,
                    github_token: "gho_3".into(),
                    login: None,
                },
            ],
            "fresh".into(),
        );

        let now = now_secs();
        {
            let rt = state.profiles.read().unwrap().get("fresh").unwrap().clone();
            let mut t = rt.tokens.lock().await;
            t.copilot_token = Some("ok".into());
            t.expires_at = now + 900;
        }
        {
            let rt = state
                .profiles
                .read()
                .unwrap()
                .get("expiring")
                .unwrap()
                .clone();
            let mut t = rt.tokens.lock().await;
            t.copilot_token = Some("soon".into());
            t.expires_at = now + 60;
        }

        let due: Vec<String> = state
            .profiles_needing_token_refresh(180)
            .await
            .into_iter()
            .map(|rt| rt.name.clone())
            .collect();
        assert_eq!(due, vec!["expiring", "missing"]);
    }
}
