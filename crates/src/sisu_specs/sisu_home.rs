use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::sisu_specs::language_config::Language;
use crate::sisu_specs::location::expand_tilde;
use crate::sisu_specs::models_config::ApiProvider;

pub const SISU_HOME_ENV: &str = "SISU_HOME";
pub const GLOBAL_SISU_DIR_NAME: &str = ".sisu";
pub const CREDENTIALS_FILE_NAME: &str = "credentials.toml";
pub const GLOBAL_CONFIG_FILE_NAME: &str = "config.toml";
pub const GLOBAL_SHARDS_DIR_NAME: &str = "shards";
pub const GLOBAL_CONFIG_SCHEMA_VERSION: u32 = 1;
const DESKTOP_HOME_FILE_NAME: &str = "desktop-home.toml";

const CREDENTIALS_TEMPLATE: &str = "\
# Global Sisu API credentials — NEVER copy or commit into project folders.
# Shared by sisu CLI, sisu_execution, and sisu-ui.
#
# Example:
# [providers.openai]
# api_key = \"sk-...\"
#
# [providers.anthropic]
# api_key = \"sk-ant-...\"
#
# [providers.gemini]
# api_key = \"AIza...\"
#
# [providers.openrouter]
# api_key = \"sk-or-...\"
";

/// Global Sisu installation/home directory (defaults to `~/.sisu`, overridable
/// via `SISU_HOME` or an explicit directory path).
///
/// Stores global API credentials (`credentials.toml`), shared non-secret settings
/// & app metadata (`config.toml` for CLI and `sisu-ui`), and compressed framework
/// shard archives (`shards/`). Secrets are never written into individual projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SisuHome {
    root: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct DesktopHomeSelection {
    home: PathBuf,
}

/// Summary of global Sisu home initialization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SisuHomeInitReport {
    pub root: PathBuf,
    pub config_path: PathBuf,
    pub credentials_path: PathBuf,
    pub shards_dir: PathBuf,
    pub created_config: bool,
    pub created_credentials: bool,
}

/// Non-secret global settings & installation metadata stored at
/// `<sisu_home>/config.toml` so both the CLI and `sisu-ui` share the same home.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// Optional path where the core Sisu package/app is installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_dir: Option<PathBuf>,
    /// Optional extra directories searched for compressed `.tar.zst` framework shards.
    #[serde(default)]
    pub shard_search_paths: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_language: Option<Language>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model_name: Option<String>,
}

fn default_schema_version() -> u32 {
    GLOBAL_CONFIG_SCHEMA_VERSION
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            schema_version: GLOBAL_CONFIG_SCHEMA_VERSION,
            install_dir: detect_install_dir(),
            shard_search_paths: Vec::new(),
            default_language: None,
            default_model_source: None,
            default_model_name: None,
        }
    }
}

/// Per-provider credential entry persisted in `<sisu_home>/credentials.toml`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCredential {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

impl fmt::Debug for ProviderCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderCredential")
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("base_url", &self.base_url)
            .finish()
    }
}

/// Global credentials loaded from `<sisu_home>/credentials.toml`.
///
/// Canonical TOML layout uses `[providers.<name>]` tables, while hand-edited
/// `[api_keys]` tables or top-level `<provider>` / `<ENV_VAR>` entries are also
/// accepted when loading.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CredentialsStore {
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderCredential>,
    /// Optional legacy/flat `[api_keys]` table accepted on read; omitted when empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub api_keys: BTreeMap<String, String>,
    /// Accepts flat top-level keys like `OPENAI_API_KEY = "..."` when hand-edited.
    #[serde(flatten)]
    extra: BTreeMap<String, toml::Value>,
}

impl fmt::Debug for CredentialsStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let masked_api_keys: BTreeMap<&String, &str> =
            self.api_keys.keys().map(|k| (k, "<redacted>")).collect();
        let masked_extra: Vec<&String> = self.extra.keys().collect();
        f.debug_struct("CredentialsStore")
            .field("providers", &self.providers)
            .field("api_keys", &masked_api_keys)
            .field("extra_keys", &masked_extra)
            .finish()
    }
}

impl CredentialsStore {
    /// Look up the configured API key for `provider`, checking:
    /// 1. `[providers.<provider>].api_key`
    /// 2. `[api_keys].<provider>` (or env var name)
    /// 3. Top-level `<ENV_VAR>`, `<provider>`, or `<provider>_api_key`
    pub fn api_key_for(&self, provider: ApiProvider) -> Option<String> {
        let key_name = provider.key_name();
        let alt_key = provider.alternate_key_name();
        let env_name = provider.api_key_env();

        if let Some(entry) = self
            .providers
            .get(key_name)
            .or_else(|| alt_key.and_then(|alt| self.providers.get(alt)))
        {
            if let Some(key) = non_empty_trimmed(entry.api_key.as_deref()) {
                return Some(key);
            }
        }

        if let Some(val) = self
            .api_keys
            .get(key_name)
            .or_else(|| alt_key.and_then(|alt| self.api_keys.get(alt)))
            .or_else(|| self.api_keys.get(env_name))
        {
            if let Some(key) = non_empty_trimmed(Some(val.as_str())) {
                return Some(key);
            }
        }

        let mut flat_candidates = vec![
            env_name.to_owned(),
            key_name.to_owned(),
            format!("{key_name}_api_key"),
        ];
        if let Some(alt) = alt_key {
            flat_candidates.push(alt.to_owned());
            flat_candidates.push(format!("{alt}_api_key"));
        }
        for candidate in &flat_candidates {
            if let Some(val) = self.extra.get(candidate).and_then(toml::Value::as_str) {
                if let Some(key) = non_empty_trimmed(Some(val)) {
                    return Some(key);
                }
            }
        }

        None
    }

    /// Look up an optional per-provider `base_url` stored in `credentials.toml`.
    pub fn base_url_for(&self, provider: ApiProvider) -> Option<String> {
        self.providers
            .get(provider.key_name())
            .or_else(|| {
                provider
                    .alternate_key_name()
                    .and_then(|alt| self.providers.get(alt))
            })
            .and_then(|entry| non_empty_trimmed(entry.base_url.as_deref()))
    }

    /// Insert or update a provider's API key (and optional base URL).
    pub fn set_provider_key(
        &mut self,
        provider: ApiProvider,
        api_key: impl Into<String>,
        base_url: Option<String>,
    ) -> Result<()> {
        let cleaned_key = non_empty_trimmed(Some(&api_key.into()))
            .ok_or_else(|| anyhow::anyhow!("API key for {provider} cannot be empty"))?;
        let cleaned_url = non_empty_trimmed(base_url.as_deref());

        let base_url = cleaned_url.or_else(|| self.base_url_for(provider));
        self.remove_provider_key(provider);
        self.providers.insert(
            provider.key_name().to_owned(),
            ProviderCredential {
                api_key: Some(cleaned_key),
                base_url,
            },
        );
        Ok(())
    }

    /// Remove any stored credential for `provider`. Returns `true` if a key was removed.
    #[allow(dead_code)]
    pub fn remove_provider_key(&mut self, provider: ApiProvider) -> bool {
        let env_name = provider.api_key_env();
        let mut removed = self.api_keys.remove(env_name).is_some();
        removed |= self.extra.remove(env_name).is_some();
        for name in [Some(provider.key_name()), provider.alternate_key_name()]
            .into_iter()
            .flatten()
        {
            removed |= self.providers.remove(name).is_some();
            removed |= self.api_keys.remove(name).is_some();
            removed |= self.extra.remove(name).is_some();
            removed |= self.extra.remove(&format!("{name}_api_key")).is_some();
        }
        removed
    }
}

/// Where an API key was resolved from (safe to log or show in `sisu-ui`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    Inline,
    EnvVar(&'static str),
    GlobalCredentialsFile(PathBuf),
}

impl fmt::Display for CredentialSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inline => write!(f, "inline --api-key"),
            Self::EnvVar(var) => write!(f, "env:{var}"),
            Self::GlobalCredentialsFile(path) => write!(f, "{}", path.display()),
        }
    }
}

/// Resolved API credential ready to initialize a `rig` client (redacted in `Debug`).
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedCredential {
    pub api_key: String,
    pub base_url: Option<String>,
    pub source: CredentialSource,
}

impl fmt::Debug for ResolvedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedCredential")
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("source", &self.source)
            .finish()
    }
}

/// Safe, non-secret provider credential summary suitable for CLI display and `sisu-ui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderAuthStatus {
    pub provider: ApiProvider,
    pub env_var: &'static str,
    pub configured: bool,
    pub source: Option<CredentialSource>,
    pub key_hint: Option<String>,
    pub has_custom_base_url: bool,
}

impl SisuHome {
    /// Resolve the active global Sisu home directory:
    /// 1. `SISU_HOME` environment variable if set and non-empty
    /// 2. Otherwise `~/.sisu`
    pub fn resolve() -> Result<Self> {
        let env_override = std::env::var(SISU_HOME_ENV).ok();
        let home_dir = dirs::home_dir();
        Self::resolve_from_env_and_home(env_override.as_deref(), home_dir)
    }

    pub(crate) fn resolve_from_env_and_home(
        env_override: Option<&str>,
        home_dir: Option<PathBuf>,
    ) -> Result<Self> {
        if let Some(raw) = non_empty_trimmed(env_override) {
            return Self::from_dir(raw);
        }
        let home = home_dir.ok_or_else(|| {
            anyhow::anyhow!(
                "could not resolve user home directory (set {SISU_HOME_ENV} to configure global Sisu storage)"
            )
        })?;
        Ok(Self {
            root: home.join(GLOBAL_SISU_DIR_NAME),
        })
    }

    /// Construct a `SisuHome` rooted at an explicit directory (expanding leading `~`).
    pub fn from_dir(root: impl Into<PathBuf>) -> Result<Self> {
        let raw = root.into();
        if raw.as_os_str().is_empty() {
            bail!("Sisu home directory path cannot be empty");
        }
        let expanded = expand_tilde(&raw)?;
        Ok(Self { root: expanded })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn credentials_path(&self) -> PathBuf {
        self.root.join(CREDENTIALS_FILE_NAME)
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join(GLOBAL_CONFIG_FILE_NAME)
    }

    pub fn shards_dir(&self) -> PathBuf {
        self.root.join(GLOBAL_SHARDS_DIR_NAME)
    }

    /// Resolve a desktop-only home choice stored under the environment-resolved home.
    /// The CLI's home resolution is unaffected by this file.
    pub fn load_desktop_home(&self) -> Result<Option<Self>> {
        let path = self.root.join(DESKTOP_HOME_FILE_NAME);
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let selection: DesktopHomeSelection =
            toml::from_str(&raw).context("parse desktop Sisu home selection")?;
        let home = Self::from_dir(selection.home)?;
        if !home.root().is_absolute() || !home.root().is_dir() {
            bail!("The saved desktop Sisu home is not an available directory");
        }
        Ok(Some(home))
    }

    /// Save a desktop-only home choice without initializing the unused default store.
    pub fn save_desktop_home(&self, selected: Option<&Self>) -> Result<()> {
        let path = self.root.join(DESKTOP_HOME_FILE_NAME);
        let Some(selected) = selected else {
            return match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
            };
        };
        let root_existed = self.root.exists();
        std::fs::create_dir_all(&self.root)?;
        if !root_existed {
            set_private_dir_permissions(&self.root)?;
        }
        let selection = DesktopHomeSelection {
            home: selected.root.clone(),
        };
        let raw = toml::to_string(&selection).context("serialize desktop Sisu home selection")?;
        crate::atomic_file::write_atomic(&path, raw.as_bytes(), true)
    }

    /// Idempotently bootstrap the global Sisu home folder (`~/.sisu/` or `$SISU_HOME/`):
    /// - Creates `<root>/` (mode `0700` on Unix if newly created)
    /// - Creates `<root>/shards/`
    /// - Writes default `<root>/config.toml` if missing
    /// - Writes empty commented `<root>/credentials.toml` (mode `0600` on Unix) if missing
    ///
    /// Existing user credentials and config files are never overwritten.
    pub fn ensure_initialized(&self) -> Result<SisuHomeInitReport> {
        let root_existed = self.root.exists();
        std::fs::create_dir_all(&self.root).with_context(|| {
            format!(
                "failed to create global Sisu home directory {}",
                self.root.display()
            )
        })?;
        if !root_existed {
            set_private_dir_permissions(&self.root)?;
        }

        let shards_dir = self.shards_dir();
        std::fs::create_dir_all(&shards_dir).with_context(|| {
            format!(
                "failed to create global shards directory {}",
                shards_dir.display()
            )
        })?;

        let config_path = self.config_path();
        let created_config = if !config_path.exists() {
            self.save_global_config(&GlobalConfig::default())?;
            true
        } else {
            false
        };

        let credentials_path = self.credentials_path();
        let created_credentials = if !credentials_path.exists() {
            crate::atomic_file::write_atomic(
                &credentials_path,
                CREDENTIALS_TEMPLATE.as_bytes(),
                true,
            )?;
            true
        } else {
            false
        };

        Ok(SisuHomeInitReport {
            root: self.root.clone(),
            config_path,
            credentials_path,
            shards_dir,
            created_config,
            created_credentials,
        })
    }

    /// Load `<sisu_home>/config.toml`, or return defaults if it does not exist yet.
    pub fn load_global_config(&self) -> Result<GlobalConfig> {
        let path = self.config_path();
        if !path.exists() {
            return Ok(GlobalConfig::default());
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()))
    }

    /// Write `<sisu_home>/config.toml`.
    pub fn save_global_config(&self, config: &GlobalConfig) -> Result<PathBuf> {
        std::fs::create_dir_all(&self.root).with_context(|| {
            format!(
                "failed to create global Sisu home directory {}",
                self.root.display()
            )
        })?;
        let path = self.config_path();
        let serialized = toml::to_string_pretty(config)
            .context("failed to serialize global Sisu config.toml")?;
        crate::atomic_file::write_atomic(&path, serialized.as_bytes(), false)?;
        Ok(path)
    }

    /// Load `<sisu_home>/credentials.toml`, returning an empty store if missing.
    pub fn load_credentials(&self) -> Result<CredentialsStore> {
        let path = self.credentials_path();
        if !path.exists() {
            return Ok(CredentialsStore::default());
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if raw.trim().is_empty() {
            return Ok(CredentialsStore::default());
        }
        toml::from_str(&raw).map_err(|_| anyhow::anyhow!("failed to parse {}", path.display()))
    }

    /// Persist `store` to `<sisu_home>/credentials.toml` with owner-only (`0600`)
    /// permissions on Unix.
    pub fn save_credentials(&self, store: &CredentialsStore) -> Result<PathBuf> {
        let root_existed = self.root.exists();
        std::fs::create_dir_all(&self.root).with_context(|| {
            format!(
                "failed to create global Sisu home directory {}",
                self.root.display()
            )
        })?;
        if !root_existed {
            set_private_dir_permissions(&self.root)?;
        }

        let path = self.credentials_path();
        let serialized = toml::to_string_pretty(store)
            .context("failed to serialize global Sisu credentials.toml")?;
        let content = format!(
            "# Global Sisu API credentials — NEVER copy or commit into project folders.\n\n{serialized}"
        );
        crate::atomic_file::write_atomic(&path, content.as_bytes(), true)?;
        Ok(path)
    }

    /// Store or update an API key for `provider` in `<sisu_home>/credentials.toml`,
    /// preserving all other stored providers.
    pub fn set_api_key(
        &self,
        provider: ApiProvider,
        api_key: impl Into<String>,
        base_url: Option<String>,
    ) -> Result<PathBuf> {
        let mut store = self.load_credentials()?;
        store.set_provider_key(provider, api_key, base_url)?;
        self.save_credentials(&store)
    }

    /// Remove a stored API key for `provider` from `<sisu_home>/credentials.toml`.
    #[allow(dead_code)]
    pub fn remove_api_key(&self, provider: ApiProvider) -> Result<bool> {
        let path = self.credentials_path();
        if !path.exists() {
            return Ok(false);
        }
        let mut store = self.load_credentials()?;
        let removed = store.remove_provider_key(provider);
        if removed {
            self.save_credentials(&store)?;
        }
        Ok(removed)
    }

    /// Safely resolve an API key for `provider` using strict precedence:
    /// 1. Explicit inline override (`--api-key`)
    /// 2. Provider environment variable (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, etc.)
    /// 3. Global `<sisu_home>/credentials.toml`
    ///
    /// Never reads secrets from or writes secrets to project directories.
    pub fn resolve_api_key(
        &self,
        provider: ApiProvider,
        inline_key: Option<&str>,
        inline_base_url: Option<&str>,
    ) -> Result<ResolvedCredential> {
        self.resolve_api_key_with_env(provider, inline_key, inline_base_url, |var| {
            std::env::var(var).ok()
        })
    }

    /// Testable variant of [`Self::resolve_api_key`] accepting a custom env lookup.
    pub fn resolve_api_key_with_env<F>(
        &self,
        provider: ApiProvider,
        inline_key: Option<&str>,
        inline_base_url: Option<&str>,
        env_lookup: F,
    ) -> Result<ResolvedCredential>
    where
        F: Fn(&str) -> Option<String>,
    {
        let explicit_base_url = non_empty_trimmed(inline_base_url).or_else(|| {
            provider
                .base_url_env()
                .and_then(|var| env_lookup(var))
                .and_then(|v| non_empty_trimmed(Some(&v)))
        });

        // Lazy loader for credentials.toml so inline/env callers don't fail on absent files.
        let load_optional_base_url = || -> Option<String> {
            self.load_credentials()
                .ok()
                .and_then(|store| store.base_url_for(provider))
        };

        if let Some(key) = non_empty_trimmed(inline_key) {
            return Ok(ResolvedCredential {
                api_key: key,
                base_url: explicit_base_url.or_else(load_optional_base_url),
                source: CredentialSource::Inline,
            });
        }

        let env_var = provider.api_key_env();
        if let Some(env_val) = env_lookup(env_var).and_then(|v| non_empty_trimmed(Some(&v))) {
            return Ok(ResolvedCredential {
                api_key: env_val,
                base_url: explicit_base_url.or_else(load_optional_base_url),
                source: CredentialSource::EnvVar(env_var),
            });
        }

        let store = self.load_credentials()?;
        if let Some(file_key) = store.api_key_for(provider) {
            return Ok(ResolvedCredential {
                api_key: file_key,
                base_url: explicit_base_url.or_else(|| store.base_url_for(provider)),
                source: CredentialSource::GlobalCredentialsFile(self.credentials_path()),
            });
        }

        bail!(
            "missing API key for {provider}: set {env_var}, add [providers.{}] to {}, or pass --api-key",
            provider.key_name(),
            self.credentials_path().display()
        )
    }

    /// Return non-secret configuration status for every supported API provider.
    /// Designed for `sisu-ui` settings panels and CLI diagnostics.
    pub fn provider_statuses(&self) -> Result<Vec<ProviderAuthStatus>> {
        self.provider_statuses_with_env(|var| std::env::var(var).ok())
    }

    /// Testable variant of [`Self::provider_statuses`] accepting a custom env lookup.
    pub fn provider_statuses_with_env<F>(&self, env_lookup: F) -> Result<Vec<ProviderAuthStatus>>
    where
        F: Fn(&str) -> Option<String>,
    {
        let store = self.load_credentials()?;
        let mut statuses = Vec::with_capacity(ApiProvider::ALL.len());

        for provider in ApiProvider::ALL {
            let env_var = provider.api_key_env();
            let env_key = env_lookup(env_var).and_then(|v| non_empty_trimmed(Some(&v)));
            let file_key = store.api_key_for(provider);
            let has_custom_base_url = store.base_url_for(provider).is_some()
                || provider
                    .base_url_env()
                    .and_then(|var| env_lookup(var))
                    .and_then(|v| non_empty_trimmed(Some(&v)))
                    .is_some();

            let (configured, source, key_hint) = if let Some(key) = env_key {
                (
                    true,
                    Some(CredentialSource::EnvVar(env_var)),
                    Some(mask_key_hint(&key)),
                )
            } else if let Some(key) = file_key {
                (
                    true,
                    Some(CredentialSource::GlobalCredentialsFile(
                        self.credentials_path(),
                    )),
                    Some(mask_key_hint(&key)),
                )
            } else {
                (false, None, None)
            };

            statuses.push(ProviderAuthStatus {
                provider,
                env_var,
                configured,
                source,
                key_hint,
                has_custom_base_url,
            });
        }

        Ok(statuses)
    }

    /// Ordered, deduplicated directories searched for compressed `.tar.zst`
    /// framework shards:
    /// 1. Explicit `extra_dir` (e.g. CLI `--shards-dir`)
    /// 2. `<sisu_home>/shards`
    /// 3. `shard_search_paths` from `<sisu_home>/config.toml`
    /// 4. `<install_dir>/shards` if `install_dir` is set in `config.toml`
    pub fn shard_search_dirs(&self, extra_dir: Option<&Path>) -> Vec<PathBuf> {
        let mut dirs_out = Vec::new();
        let mut push_unique = |p: PathBuf| {
            if !p.as_os_str().is_empty() && !dirs_out.contains(&p) {
                dirs_out.push(p);
            }
        };

        if let Some(extra) = extra_dir {
            push_unique(expand_tilde(extra).unwrap_or_else(|_| extra.to_path_buf()));
        }

        push_unique(self.shards_dir());

        if let Ok(cfg) = self.load_global_config() {
            for path in cfg.shard_search_paths {
                push_unique(expand_tilde(&path).unwrap_or(path));
            }
            if let Some(install_dir) = cfg.install_dir {
                let expanded = expand_tilde(&install_dir).unwrap_or(install_dir);
                push_unique(expanded.join(GLOBAL_SHARDS_DIR_NAME));
            }
        }

        dirs_out
    }
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn mask_key_hint(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        "****".to_owned()
    } else {
        let prefix: String = chars[..4].iter().collect();
        let suffix: String = chars[chars.len() - 4..].iter().collect();
        format!("{prefix}...{suffix}")
    }
}

fn detect_install_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

#[cfg(unix)]
fn set_private_dir_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to set 0700 permissions on {}", path.display()))
}

#[cfg(not(unix))]
fn set_private_dir_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(label: &str) -> (PathBuf, SisuHome) {
        let dir = std::env::temp_dir().join(format!(
            "sisu-home-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let home = SisuHome::from_dir(&dir).unwrap();
        (dir, home)
    }

    #[test]
    fn resolves_default_home_and_env_override() {
        let default_home =
            SisuHome::resolve_from_env_and_home(None, Some(PathBuf::from("/Users/alice"))).unwrap();
        assert_eq!(default_home.root(), Path::new("/Users/alice/.sisu"));
        assert_eq!(
            default_home.credentials_path(),
            Path::new("/Users/alice/.sisu/credentials.toml")
        );

        let override_home = SisuHome::resolve_from_env_and_home(
            Some("/opt/sisu-app/home"),
            Some(PathBuf::from("/Users/alice")),
        )
        .unwrap();
        assert_eq!(override_home.root(), Path::new("/opt/sisu-app/home"));
        assert_eq!(
            override_home.credentials_path(),
            Path::new("/opt/sisu-app/home/credentials.toml")
        );
    }

    #[test]
    fn desktop_home_selection_preserves_the_env_resolved_store() {
        let (dir, default) = temp_home("desktop-default");
        let (selected_dir, selected) = temp_home("desktop-selected");
        selected.ensure_initialized().unwrap();

        assert_eq!(default.load_desktop_home().unwrap(), None);
        default.save_desktop_home(Some(&selected)).unwrap();
        assert_eq!(default.load_desktop_home().unwrap(), Some(selected.clone()));
        assert!(!default.credentials_path().exists());
        assert!(!default.config_path().exists());

        default.save_desktop_home(None).unwrap();
        assert_eq!(default.load_desktop_home().unwrap(), None);
        assert!(selected.credentials_path().is_file());
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(selected_dir).unwrap();
    }

    #[test]
    fn initializes_global_home_with_private_permissions_and_is_idempotent() {
        let (dir, home) = temp_home("init");

        let first = home.ensure_initialized().unwrap();
        assert!(first.created_config);
        assert!(first.created_credentials);
        assert!(first.config_path.is_file());
        assert!(first.credentials_path.is_file());
        assert!(first.shards_dir.is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            let cred_mode = std::fs::metadata(&first.credentials_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(cred_mode, 0o600);
        }

        // Write a real key, then re-run ensure_initialized and confirm nothing is overwritten.
        home.set_api_key(ApiProvider::OpenAI, "sk-keep-me-1234", None)
            .unwrap();
        let second = home.ensure_initialized().unwrap();
        assert!(!second.created_config);
        assert!(!second.created_credentials);
        assert_eq!(
            home.load_credentials()
                .unwrap()
                .api_key_for(ApiProvider::OpenAI)
                .as_deref(),
            Some("sk-keep-me-1234")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_api_keys_with_strict_precedence_and_redacts_debug() {
        let (dir, home) = temp_home("precedence");
        home.set_api_key(
            ApiProvider::Anthropic,
            "sk-ant-from-global-file",
            Some("https://global-proxy.example/v1".to_owned()),
        )
        .unwrap();

        // 1. Falls back to global credentials.toml when neither inline nor env is set.
        let from_file = home
            .resolve_api_key_with_env(ApiProvider::Anthropic, None, None, |_| None)
            .unwrap();
        assert_eq!(from_file.api_key, "sk-ant-from-global-file");
        assert_eq!(
            from_file.base_url.as_deref(),
            Some("https://global-proxy.example/v1")
        );
        assert_eq!(
            from_file.source,
            CredentialSource::GlobalCredentialsFile(home.credentials_path())
        );

        // Debug output must redact the secret.
        let debug_cred = format!("{from_file:?}");
        assert!(!debug_cred.contains("sk-ant-from-global-file"));
        assert!(debug_cred.contains("<redacted>"));

        // 2. Env var overrides global credentials.toml.
        let from_env = home
            .resolve_api_key_with_env(ApiProvider::Anthropic, None, None, |var| {
                (var == "ANTHROPIC_API_KEY").then(|| "sk-ant-from-env".to_owned())
            })
            .unwrap();
        assert_eq!(from_env.api_key, "sk-ant-from-env");
        assert_eq!(
            from_env.source,
            CredentialSource::EnvVar("ANTHROPIC_API_KEY")
        );

        // 3. Inline key overrides both env var and global credentials.toml.
        let from_inline = home
            .resolve_api_key_with_env(
                ApiProvider::Anthropic,
                Some("sk-ant-inline"),
                Some("https://inline-proxy.example/v1"),
                |_| Some("sk-ant-from-env".to_owned()),
            )
            .unwrap();
        assert_eq!(from_inline.api_key, "sk-ant-inline");
        assert_eq!(
            from_inline.base_url.as_deref(),
            Some("https://inline-proxy.example/v1")
        );
        assert_eq!(from_inline.source, CredentialSource::Inline);

        // 4. Empty env var falls back cleanly to global credentials.toml.
        let empty_env = home
            .resolve_api_key_with_env(ApiProvider::Anthropic, None, None, |_| {
                Some("   ".to_owned())
            })
            .unwrap();
        assert_eq!(empty_env.api_key, "sk-ant-from-global-file");

        // 5. Missing provider key produces actionable error.
        let err = home
            .resolve_api_key_with_env(ApiProvider::Gemini, None, None, |_| None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("GEMINI_API_KEY"));
        assert!(err.contains("credentials.toml"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_hand_edited_credentials_formats_and_exposes_safe_ui_statuses() {
        let (dir, home) = temp_home("formats");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            home.credentials_path(),
            r#"
OPENAI_API_KEY = "sk-top-level-123456"

[api_keys]
gemini = "AIza-flat-table-9999"

[providers.openrouter]
api_key = "sk-or-canonical-7777"
base_url = "https://openrouter.ai/api/v1"
"#,
        )
        .unwrap();

        let store = home.load_credentials().unwrap();
        let store_debug = format!("{store:?}");
        assert!(!store_debug.contains("sk-top-level-123456"));
        assert!(!store_debug.contains("AIza-flat-table-9999"));
        assert!(!store_debug.contains("sk-or-canonical-7777"));

        assert_eq!(
            store.api_key_for(ApiProvider::OpenAI).as_deref(),
            Some("sk-top-level-123456")
        );
        assert_eq!(
            store.api_key_for(ApiProvider::Gemini).as_deref(),
            Some("AIza-flat-table-9999")
        );
        assert_eq!(
            store.api_key_for(ApiProvider::OpenRouter).as_deref(),
            Some("sk-or-canonical-7777")
        );

        let statuses = home
            .provider_statuses_with_env(|var| {
                (var == "ANTHROPIC_API_KEY").then(|| "sk-ant-env-8888".to_owned())
            })
            .unwrap();
        assert_eq!(statuses.len(), ApiProvider::ALL.len());

        let anthropic = statuses
            .iter()
            .find(|s| s.provider == ApiProvider::Anthropic)
            .unwrap();
        assert!(anthropic.configured);
        assert_eq!(
            anthropic.source,
            Some(CredentialSource::EnvVar("ANTHROPIC_API_KEY"))
        );
        assert_eq!(anthropic.key_hint.as_deref(), Some("sk-a...8888"));

        let openrouter = statuses
            .iter()
            .find(|s| s.provider == ApiProvider::OpenRouter)
            .unwrap();
        assert!(openrouter.configured);
        assert!(openrouter.has_custom_base_url);
        assert_eq!(openrouter.key_hint.as_deref(), Some("sk-o...7777"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collects_global_and_install_shard_search_dirs_in_priority_order() {
        let (dir, home) = temp_home("search-dirs");
        let extra = dir.join("extra-shards");
        let custom_store = dir.join("custom-store");
        let install_dir = dir.join("sisu-app");

        let cfg = GlobalConfig {
            install_dir: Some(install_dir.clone()),
            shard_search_paths: vec![custom_store.clone()],
            ..Default::default()
        };
        home.save_global_config(&cfg).unwrap();

        let dirs_found = home.shard_search_dirs(Some(&extra));
        assert_eq!(
            dirs_found,
            vec![
                extra,
                home.shards_dir(),
                custom_store,
                install_dir.join("shards"),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_and_remove_api_key_preserves_other_providers() {
        let (dir, home) = temp_home("remove-key");
        assert!(!home.remove_api_key(ApiProvider::OpenAI).unwrap());

        home.set_api_key(ApiProvider::OpenAI, "sk-openai-1111", None)
            .unwrap();
        home.set_api_key(ApiProvider::Gemini, "AIza-gemini-2222", None)
            .unwrap();

        assert!(home.remove_api_key(ApiProvider::OpenAI).unwrap());
        assert!(!home.remove_api_key(ApiProvider::OpenAI).unwrap());

        let store = home.load_credentials().unwrap();
        assert_eq!(store.api_key_for(ApiProvider::OpenAI), None);
        assert_eq!(
            store.api_key_for(ApiProvider::Gemini).as_deref(),
            Some("AIza-gemini-2222")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_groq_and_openai_compat_env_keys_base_urls_and_hand_edited_tables() {
        let (dir, home) = temp_home("groq-compat-env");

        // 1. Groq resolves GROQ_API_KEY and optional GROQ_API_BASE_URL from env cleanly.
        let groq_res = home
            .resolve_api_key_with_env(ApiProvider::Groq, None, None, |var| match var {
                "GROQ_API_KEY" => Some("gsk-from-env-4242".to_owned()),
                "GROQ_API_BASE_URL" => Some("https://api.groq.com/openai/v1".to_owned()),
                _ => None,
            })
            .unwrap();
        assert_eq!(groq_res.api_key, "gsk-from-env-4242");
        assert_eq!(
            groq_res.base_url.as_deref(),
            Some("https://api.groq.com/openai/v1")
        );
        assert_eq!(groq_res.source, CredentialSource::EnvVar("GROQ_API_KEY"));

        // 2. OpenAiCompat resolves OPENAI_COMPAT_API_KEY + OPENAI_COMPAT_BASE_URL from env,
        //    and also accepts hand-edited `[providers.openai_compat]` in credentials.toml.
        let compat_env = home
            .resolve_api_key_with_env(ApiProvider::OpenAiCompat, None, None, |var| match var {
                "OPENAI_COMPAT_API_KEY" => Some("sk-compat-env-1111".to_owned()),
                "OPENAI_COMPAT_BASE_URL" => Some("https://remote.example/v1".to_owned()),
                _ => None,
            })
            .unwrap();
        assert_eq!(compat_env.api_key, "sk-compat-env-1111");
        assert_eq!(
            compat_env.base_url.as_deref(),
            Some("https://remote.example/v1")
        );
        assert_eq!(
            compat_env.source,
            CredentialSource::EnvVar("OPENAI_COMPAT_API_KEY")
        );

        home.ensure_initialized().unwrap();
        std::fs::write(
            home.credentials_path(),
            "[providers.openai_compat]\napi_key = \"sk-compat-file-9999\"\nbase_url = \"https://file.example/v1\"\n",
        )
        .unwrap();
        let compat_file = home
            .resolve_api_key_with_env(ApiProvider::OpenAiCompat, None, None, |_| None)
            .unwrap();
        assert_eq!(compat_file.api_key, "sk-compat-file-9999");
        assert_eq!(
            compat_file.base_url.as_deref(),
            Some("https://file.example/v1")
        );
        assert_eq!(
            compat_file.source,
            CredentialSource::GlobalCredentialsFile(home.credentials_path())
        );

        let statuses = home
            .provider_statuses_with_env(|var| match var {
                "GROQ_API_KEY" => Some("gsk-from-env-4242".to_owned()),
                _ => None,
            })
            .unwrap();
        let groq_status = statuses
            .iter()
            .find(|s| s.provider == ApiProvider::Groq)
            .unwrap();
        assert!(groq_status.configured);
        assert_eq!(groq_status.env_var, "GROQ_API_KEY");
        let compat_status = statuses
            .iter()
            .find(|s| s.provider == ApiProvider::OpenAiCompat)
            .unwrap();
        assert!(compat_status.configured);
        assert!(compat_status.has_custom_base_url);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
