//! Interactive first-run setup wizard.
//!
//! Runs when the binary is started with `--setup`, or on a normal launch when
//! no configuration file exists yet and the process is attached to a terminal.
//! The wizard walks the user through server settings, GitHub authentication
//! (Device Flow), and model-mapping configuration, then hands a finished
//! [`Config`] back to `main` to persist and use.

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::sync::Arc;

use dialoguer::theme::ColorfulTheme;
use dialoguer::{Confirm, FuzzySelect, Input, Select};
use ghc_proxy::config::{self, AccountType, Config, ModelMappings, ProfileConfig};
use ghc_proxy::{auth, state::AppState};

/// The result of a completed wizard run.
pub struct Outcome {
    /// The configuration the user assembled.
    pub cfg: Config,
    /// Whether the user asked to also configure Claude Code.
    pub configure_claude_code: bool,
}

/// Whether an interactive wizard can run, i.e. both stdin and stdout are
/// attached to a terminal. Returns false for piped/redirected/detached
/// processes so headless and CI launches never block on a prompt.
pub fn is_interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn bar() {
    println!("{}", "=".repeat(60));
}

fn section(title: &str) {
    println!("\n{}", "-".repeat(60));
    println!("{title}");
    println!("{}", "-".repeat(60));
}

/// Runs the interactive setup wizard, returning the assembled configuration or
/// `None` if the user cancelled.
///
/// `starting` provides the default values shown at each prompt (the existing
/// configuration, or built-in defaults). `claudecode_flag` forces the Claude
/// Code step on without asking (set when `--claudecode` is passed).
pub async fn run(starting: Config, claudecode_flag: bool) -> Option<Outcome> {
    println!();
    bar();
    println!("ghc-proxy interactive setup");
    bar();
    println!(
        "This wizard configures the proxy, signs in to GitHub, and sets up\n\
         model mappings. Press Ctrl-C at any time to cancel."
    );

    // --- Step 1: server settings -----------------------------------------
    let defaults = starting.clone();
    let settings =
        match tokio::task::spawn_blocking(move || prompt_server_settings(&defaults)).await {
            Ok(Ok(s)) => s,
            _ => return cancelled(),
        };
    let mut cfg = starting;
    cfg.address = settings.address;
    cfg.port = settings.port;
    cfg.account_type = settings.account_type;

    // --- Step 2: GitHub account profiles ---------------------------------
    section("GitHub account profiles");
    let client = reqwest::Client::new();
    let mut configured_tokens: BTreeMap<String, String> = BTreeMap::new();
    let mut profiles = cfg.profiles.clone();
    let mut round = 0usize;
    loop {
        let default_name = if round == 0 {
            cfg.default_profile
                .clone()
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "default".to_string())
        } else {
            format!("account-{}", profiles.len() + 1)
        };
        let default_tier = profiles
            .get(&default_name)
            .map(|p| p.account_type)
            .unwrap_or(cfg.account_type);
        let entry = match tokio::task::spawn_blocking(move || {
            prompt_profile_entry(&default_name, default_tier)
        })
        .await
        {
            Ok(Ok(e)) => e,
            _ => return cancelled(),
        };

        let custom_path = profiles
            .get(&entry.name)
            .and_then(|p| p.token_file.clone());
        let token = match auth::resolve_profile_github_token(
            &client,
            &entry.name,
            custom_path.as_deref(),
            true,
        )
        .await
        {
            Some(t) => t,
            None => {
                eprintln!(
                    "Could not obtain a GitHub token for profile '{}'. Setup cancelled.",
                    entry.name
                );
                return None;
            }
        };
        println!("✓ GitHub token ready for profile '{}'.", entry.name);
        profiles.insert(
            entry.name.clone(),
            ProfileConfig {
                account_type: entry.account_type,
                token_file: custom_path,
            },
        );
        configured_tokens.insert(entry.name.clone(), token);
        round += 1;

        let add_another = matches!(
            tokio::task::spawn_blocking(prompt_add_another_profile).await,
            Ok(Ok(true))
        );
        if !add_another {
            break;
        }
    }

    let profile_names: Vec<String> = profiles.keys().cloned().collect();
    let default_profile = if profile_names.len() == 1 {
        profile_names[0].clone()
    } else {
        let current = cfg.default_profile.clone();
        let names_for_prompt = profile_names.clone();
        match tokio::task::spawn_blocking(move || {
            prompt_default_profile(&names_for_prompt, current.as_deref())
        })
        .await
        {
            Ok(Ok(selected)) => selected,
            _ => profile_names[0].clone(),
        }
    };

    cfg.profiles = profiles;
    cfg.default_profile = Some(default_profile.clone());
    if let Some(p) = cfg.profiles.get(&default_profile) {
        cfg.account_type = p.account_type;
    }

    let token = match configured_tokens.get(&default_profile).cloned() {
        Some(t) => t,
        None => {
            let custom_path = cfg
                .profiles
                .get(&default_profile)
                .and_then(|p| p.token_file.as_deref());
            match auth::resolve_profile_github_token(&client, &default_profile, custom_path, true)
                .await
            {
                Some(t) => t,
                None => {
                    eprintln!("Could not obtain a GitHub token. Setup cancelled.");
                    return None;
                }
            }
        }
    };

    // --- Step 3: fetch the model catalog ---------------------------------
    section("Available models");
    let model_ids = fetch_model_ids(&cfg, &token).await;
    if model_ids.is_empty() {
        println!("⚠ Could not fetch the model catalog. Default mappings will be offered.");
    } else {
        println!(
            "✓ {} models available from GitHub Copilot.",
            model_ids.len()
        );
    }

    // --- Step 4: model mappings ------------------------------------------
    match tokio::task::spawn_blocking(move || prompt_model_mappings(model_ids)).await {
        Ok(Ok(m)) => cfg.model_mappings = m,
        _ => {
            // Keep whatever mappings `starting` already had on cancel/error.
            println!("Keeping existing model mappings.");
        }
    }

    // --- Step 5: Claude Code ---------------------------------------------
    let configure_claude_code = if claudecode_flag {
        true
    } else {
        matches!(
            tokio::task::spawn_blocking(prompt_claude_code).await,
            Ok(Ok(true))
        )
    };

    Some(Outcome {
        cfg,
        configure_claude_code,
    })
}

fn cancelled() -> Option<Outcome> {
    println!("Setup cancelled.");
    None
}

struct ServerSettings {
    address: String,
    port: u16,
    account_type: AccountType,
}

fn prompt_server_settings(defaults: &Config) -> dialoguer::Result<ServerSettings> {
    let theme = ColorfulTheme::default();
    section("Server settings");

    let address: String = Input::with_theme(&theme)
        .with_prompt("Listen address")
        .default(defaults.address.clone())
        .interact_text()?;

    let port: u16 = Input::with_theme(&theme)
        .with_prompt("Listen port")
        .default(defaults.port)
        .interact_text()?;

    let types = [
        AccountType::Individual,
        AccountType::Business,
        AccountType::Enterprise,
    ];
    let current = types
        .iter()
        .position(|t| *t == defaults.account_type)
        .unwrap_or(0);
    let idx = Select::with_theme(&theme)
        .with_prompt("Copilot account type")
        .items(types)
        .default(current)
        .interact()?;

    Ok(ServerSettings {
        address,
        port,
        account_type: types[idx],
    })
}

fn prompt_model_mappings(model_ids: Vec<String>) -> dialoguer::Result<ModelMappings> {
    let theme = ColorfulTheme::default();
    section("Model mappings");

    let custom_available = !model_ids.is_empty();
    let mut options = vec!["Use recommended defaults (opus / sonnet / haiku aliases)"];
    if custom_available {
        options.push("Map aliases to specific models from your catalog");
    }
    options.push("Start with no mappings");

    let choice = Select::with_theme(&theme)
        .with_prompt("How should models be mapped?")
        .items(&options)
        .default(0)
        .interact()?;

    let selected = options[choice];
    if selected.starts_with("Use recommended") {
        return Ok(config::default_model_mappings());
    }
    if selected.starts_with("Start with no") {
        return Ok(ModelMappings::default());
    }

    // Custom: pick a target model for each common alias.
    let mut exact = BTreeMap::new();
    for alias in ["opus", "sonnet", "haiku"] {
        let default_idx = model_ids
            .iter()
            .position(|m| m.contains(alias))
            .unwrap_or(0);
        let idx = FuzzySelect::with_theme(&theme)
            .with_prompt(format!("Target model for \"{alias}\""))
            .items(&model_ids)
            .default(default_idx)
            .interact()?;
        exact.insert(alias.to_string(), model_ids[idx].clone());
    }

    let keep_prefixes = Confirm::with_theme(&theme)
        .with_prompt("Also include the built-in prefix mappings (recommended)?")
        .default(true)
        .interact()?;
    let prefix = if keep_prefixes {
        config::default_model_mappings().prefix
    } else {
        BTreeMap::new()
    };

    Ok(ModelMappings { exact, prefix })
}

struct ProfileEntry {
    name: String,
    account_type: AccountType,
}

fn prompt_profile_entry(
    default_name: &str,
    default_tier: AccountType,
) -> dialoguer::Result<ProfileEntry> {
    let theme = ColorfulTheme::default();
    let name: String = Input::with_theme(&theme)
        .with_prompt("Profile name (letters, digits, - or _)")
        .default(default_name.to_string())
        .validate_with(|input: &String| -> Result<(), &str> {
            if config::is_valid_profile_name(input.trim()) {
                Ok(())
            } else {
                Err("Use 1-64 ASCII letters, digits, '-' or '_'")
            }
        })
        .interact_text()?;
    let types = [
        AccountType::Individual,
        AccountType::Business,
        AccountType::Enterprise,
    ];
    let current = types.iter().position(|t| *t == default_tier).unwrap_or(0);
    let idx = Select::with_theme(&theme)
        .with_prompt(format!("Account type for profile '{}'", name.trim()))
        .items(types)
        .default(current)
        .interact()?;
    Ok(ProfileEntry {
        name: name.trim().to_string(),
        account_type: types[idx],
    })
}

fn prompt_add_another_profile() -> dialoguer::Result<bool> {
    let theme = ColorfulTheme::default();
    Confirm::with_theme(&theme)
        .with_prompt("Add another GitHub account profile?")
        .default(false)
        .interact()
}

fn prompt_default_profile(names: &[String], current: Option<&str>) -> dialoguer::Result<String> {
    let theme = ColorfulTheme::default();
    let default_idx = current
        .and_then(|c| names.iter().position(|n| n == c))
        .unwrap_or(0);
    let idx = Select::with_theme(&theme)
        .with_prompt("Initial default profile")
        .items(names)
        .default(default_idx)
        .interact()?;
    Ok(names[idx].clone())
}

fn prompt_claude_code() -> dialoguer::Result<bool> {
    let theme = ColorfulTheme::default();
    Confirm::with_theme(&theme)
        .with_prompt("Configure Claude Code (~/.claude/settings.json) to use this proxy?")
        .default(false)
        .interact()
}

/// Resolves a Copilot token and fetches the available model ids, returning a
/// sorted, de-duplicated list. Returns an empty vector on any failure.
async fn fetch_model_ids(cfg: &Config, token: &str) -> Vec<String> {
    let state = Arc::new(AppState::new(cfg.clone(), token.to_string()));
    if state.refresh_copilot_token().await.is_err() {
        return Vec::new();
    }
    if state.load_models().await.is_err() {
        return Vec::new();
    }
    let guard = state.models_snapshot().await;
    let mut ids: Vec<String> = guard
        .as_ref()
        .and_then(|m| m.get("data"))
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(|i| i.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids.dedup();
    ids
}
