use std::fmt;
use std::str::FromStr;

use anyhow::{Result, bail};
use clap::ValueEnum;
use rig::operation::Completion;
use rig::providers::anthropic::AnthropicConfig;
use rig::providers::gemini::GeminiConfig;
use rig::providers::ollama::extension::OllamaOptions;
use rig::providers::ollama::OllamaConfig;
use rig::providers::openai::wire::{GROQ, LLAMACPP, OPENAI, OPENROUTER};
use rig::providers::openai::OpenAIConfig;
use rig::{Agent, AgentBuilder, DynModel};
use serde::{Deserialize, Serialize};

use crate::sisu_specs::sisu_home::{CredentialSource, SisuHome};

/// Default Ollama context window (`options.num_ctx`) applied when unset so
/// multi-line code generation and shard prompt context have comfortable headroom.
pub const DEFAULT_OLLAMA_NUM_CTX: u32 = 8192;

/// Supported local model runtimes (backed by `rig` providers).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum LocalProvider {
    #[default]
    Ollama,
    #[value(name = "llamacpp", alias = "llama.cpp")]
    LlamaCpp,
    #[value(name = "openai-compat", alias = "openai_compat", alias = "vllm", alias = "lmstudio")]
    OpenAiCompat,
}

impl LocalProvider {
    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::Ollama => "http://localhost:11434",
            Self::LlamaCpp => "http://localhost:8080/v1",
            Self::OpenAiCompat => "http://localhost:11434/v1",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            //TODO: make choosing model dynamic
            Self::Ollama => "qwen2.5-coder:7b",
            Self::LlamaCpp => "local-model",
            Self::OpenAiCompat => "qwen2.5-coder:7b",
        }
    }
}

impl fmt::Display for LocalProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ollama => write!(f, "ollama"),
            Self::LlamaCpp => write!(f, "llamacpp"),
            Self::OpenAiCompat => write!(f, "openai-compat"),
        }
    }
}

impl FromStr for LocalProvider {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "ollama" => Ok(Self::Ollama),
            "llamacpp" | "llama.cpp" | "llama_cpp" => Ok(Self::LlamaCpp),
            "openai-compat" | "openai_compat" | "openai-compatible" | "vllm" | "lmstudio" => {
                Ok(Self::OpenAiCompat)
            }
            other => bail!(
                "unsupported local provider '{other}' (supported: ollama, llamacpp, openai-compat)"
            ),
        }
    }
}

/// Supported cloud API providers (backed by `rig` providers).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ApiProvider {
    #[default]
    OpenAI,
    Anthropic,
    Gemini,
    OpenRouter,
    Groq,
    #[value(name = "openai-compat", alias = "openai_compat", alias = "custom")]
    #[serde(rename = "openai-compat", alias = "openai_compat")]
    OpenAiCompat,
}

impl ApiProvider {
    pub const ALL: [Self; 6] = [
        Self::OpenAI,
        Self::Anthropic,
        Self::Gemini,
        Self::OpenRouter,
        Self::Groq,
        Self::OpenAiCompat,
    ];

    /// Lowercase provider key used in `~/.sisu/credentials.toml` (`[providers.<key>]`).
    pub fn key_name(self) -> &'static str {
        match self {
            Self::OpenAI => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::OpenRouter => "openrouter",
            Self::Groq => "groq",
            Self::OpenAiCompat => "openai-compat",
        }
    }

    /// Optional alternate table/field key tolerated in hand-edited `credentials.toml`.
    pub fn alternate_key_name(self) -> Option<&'static str> {
        match self {
            Self::OpenAiCompat => Some("openai_compat"),
            _ => None,
        }
    }

    pub fn api_key_env(self) -> &'static str {
        match self {
            Self::OpenAI => "OPENAI_API_KEY",
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::Gemini => "GEMINI_API_KEY",
            Self::OpenRouter => "OPENROUTER_API_KEY",
            Self::Groq => "GROQ_API_KEY",
            Self::OpenAiCompat => "OPENAI_COMPAT_API_KEY",
        }
    }

    /// Optional environment variable specifying a custom base URL for this provider.
    pub fn base_url_env(self) -> Option<&'static str> {
        match self {
            Self::Groq => Some("GROQ_API_BASE_URL"),
            Self::OpenAiCompat => Some("OPENAI_COMPAT_BASE_URL"),
            _ => None,
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::OpenAI => "gpt-4o-mini",
            Self::Anthropic => "claude-sonnet-4-6",
            Self::Gemini => "gemini-2.5-flash",
            Self::OpenRouter => "qwen/qwen-2.5-coder-32b-instruct",
            Self::Groq => "llama-3.3-70b-versatile",
            Self::OpenAiCompat => "gpt-4o-mini",
        }
    }
}

impl fmt::Display for ApiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenAI => write!(f, "openai"),
            Self::Anthropic => write!(f, "anthropic"),
            Self::Gemini => write!(f, "gemini"),
            Self::OpenRouter => write!(f, "openrouter"),
            Self::Groq => write!(f, "groq"),
            Self::OpenAiCompat => write!(f, "openai-compat"),
        }
    }
}

impl FromStr for ApiProvider {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "openai" => Ok(Self::OpenAI),
            "anthropic" | "claude" => Ok(Self::Anthropic),
            "gemini" | "google" => Ok(Self::Gemini),
            "openrouter" => Ok(Self::OpenRouter),
            "groq" => Ok(Self::Groq),
            "openai-compat" | "openai_compat" | "openai-compatible" | "custom" => {
                Ok(Self::OpenAiCompat)
            }
            other => bail!(
                "unsupported API provider '{other}' (supported: openai, anthropic, gemini, openrouter, groq, openai-compat)"
            ),
        }
    }
}

/// Whether the LLM runs locally or through a remote API.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ModelSource {
    Local {
        provider: LocalProvider,
        base_url: Option<String>,
    },
    Api {
        provider: ApiProvider,
        #[serde(skip_serializing)]
        api_key: Option<String>,
        base_url: Option<String>,
    },
}

impl ModelSource {
    /// Non-sensitive source label safe to persist in `.sisu/spec.toml`.
    /// Never includes API keys.
    pub fn spec_label(&self) -> String {
        match self {
            Self::Local { provider, base_url } => {
                let url = base_url
                    .as_deref()
                    .unwrap_or_else(|| provider.default_base_url());
                format!("local:{provider} ({url})")
            }
            Self::Api {
                provider, base_url, ..
            } => match base_url {
                Some(url) => format!("api:{provider} ({url})"),
                None => format!("api:{provider}"),
            },
        }
    }

    /// Reconstruct a `ModelSource` from a `.sisu/spec.toml` `model_source` value.
    /// API keys are never persisted, so API sources load with `api_key: None`.
    pub fn from_spec_label(label: &str) -> Result<Self> {
        let trimmed = label.trim();
        let (kind_and_provider, parsed_url) = match trimmed.split_once(" (") {
            Some((head, rest)) => {
                let url = rest
                    .strip_suffix(')')
                    .ok_or_else(|| anyhow::anyhow!("malformed model_source '{label}'"))?
                    .trim();
                (
                    head.trim(),
                    if url.is_empty() {
                        None
                    } else {
                        Some(url.to_owned())
                    },
                )
            }
            None => (trimmed, None),
        };

        let (kind, provider_str) = kind_and_provider.split_once(':').ok_or_else(|| {
            anyhow::anyhow!(
                "invalid model_source '{label}' (expected 'local:<provider>' or 'api:<provider>')"
            )
        })?;

        match kind.trim().to_ascii_lowercase().as_str() {
            "local" => {
                let provider: LocalProvider = provider_str.parse()?;
                let base_url = parsed_url.filter(|u| u != provider.default_base_url());
                Ok(Self::Local { provider, base_url })
            }
            "api" => {
                let provider: ApiProvider = provider_str.parse()?;
                Ok(Self::Api {
                    provider,
                    api_key: None,
                    base_url: parsed_url,
                })
            }
            other => bail!("unsupported model_source kind '{other}' in '{label}'"),
        }
    }
}

impl fmt::Debug for ModelSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local { provider, base_url } => f
                .debug_struct("Local")
                .field("provider", provider)
                .field("base_url", base_url)
                .finish(),
            Self::Api {
                provider,
                api_key,
                base_url,
            } => f
                .debug_struct("Api")
                .field("provider", provider)
                .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
                .field("base_url", base_url)
                .finish(),
        }
    }
}

impl fmt::Display for ModelSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local { provider, base_url } => {
                let url = base_url
                    .as_deref()
                    .unwrap_or_else(|| provider.default_base_url());
                write!(f, "Local ({provider} @ {url})")
            }
            Self::Api {
                provider,
                api_key,
                base_url,
            } => {
                let auth = if api_key.is_some() {
                    "inline api_key".to_owned()
                } else {
                    format!("env:{} or ~/.sisu/credentials.toml", provider.api_key_env())
                };
                match base_url {
                    Some(url) => write!(f, "API ({provider}, {auth}, base_url: {url})"),
                    None => write!(f, "API ({provider}, {auth})"),
                }
            }
        }
    }
}

/// Complete LLM configuration used to instantiate a `rig` model or agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelConfig {
    pub source: ModelSource,
    pub model_name: String,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    /// Optional context window size (`options.num_ctx`) for local Ollama models.
    /// When `None` on Ollama, defaults to `SISU_OLLAMA_NUM_CTX` or [`DEFAULT_OLLAMA_NUM_CTX`] (`8192`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_ctx: Option<u32>,
}

impl ModelConfig {
    pub fn new(source: ModelSource, model_name: impl Into<String>) -> Result<Self> {
        let model_name = model_name.into().trim().to_owned();
        if model_name.is_empty() {
            bail!("model name cannot be empty");
        }
        Ok(Self {
            source,
            model_name,
            temperature: None,
            max_tokens: None,
            num_ctx: None,
        })
    }

    pub fn with_temperature(mut self, temperature: Option<f64>) -> Self {
        self.temperature = temperature;
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: Option<u64>) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    pub fn with_num_ctx(mut self, num_ctx: Option<u32>) -> Self {
        self.num_ctx = num_ctx.filter(|&v| v > 0);
        self
    }

    /// Resolve effective Ollama `options.num_ctx` headroom for local Ollama models
    /// (`self.num_ctx` -> `SISU_OLLAMA_NUM_CTX` env var -> [`DEFAULT_OLLAMA_NUM_CTX`] `8192`).
    /// Returns `None` for non-Ollama providers.
    pub fn effective_ollama_num_ctx(&self) -> Option<u32> {
        if !matches!(
            self.source,
            ModelSource::Local {
                provider: LocalProvider::Ollama,
                ..
            }
        ) {
            return None;
        }
        if let Some(explicit) = self.num_ctx.filter(|&v| v > 0) {
            return Some(explicit);
        }
        if let Ok(raw) = std::env::var("SISU_OLLAMA_NUM_CTX") {
            if let Ok(parsed) = raw.trim().parse::<u32>() {
                if parsed > 0 {
                    return Some(parsed);
                }
            }
        }
        Some(DEFAULT_OLLAMA_NUM_CTX)
    }

    /// Inspect where API credentials will be loaded from without returning the secret.
    /// Returns `Ok(None)` for local models.
    pub fn resolve_credential_source(&self, home: &SisuHome) -> Result<Option<CredentialSource>> {
        match &self.source {
            ModelSource::Local { .. } => Ok(None),
            ModelSource::Api {
                provider,
                api_key,
                base_url,
            } => {
                let resolved = home.resolve_api_key(
                    *provider,
                    api_key.as_deref(),
                    base_url.as_deref(),
                )?;
                Ok(Some(resolved.source))
            }
        }
    }

    /// Build a type-erased `rig::DynModel<Completion>` for the configured local
    /// or API provider using the default global `SisuHome` (`$SISU_HOME` or `~/.sisu`).
    #[allow(dead_code)]
    pub fn build_completion_model(&self) -> Result<DynModel<Completion>> {
        match &self.source {
            ModelSource::Local { .. } => self.build_local_completion_model(),
            ModelSource::Api { .. } => {
                let home = SisuHome::resolve()?;
                self.build_completion_model_with_home(&home)
            }
        }
    }

    /// Build a type-erased `rig::DynModel<Completion>` resolving API keys from
    /// inline override -> env var -> `<home>/credentials.toml`.
    pub fn build_completion_model_with_home(&self, home: &SisuHome) -> Result<DynModel<Completion>> {
        match &self.source {
            ModelSource::Local { .. } => self.build_local_completion_model(),
            ModelSource::Api {
                provider,
                api_key,
                base_url,
            } => {
                let resolved = home.resolve_api_key(
                    *provider,
                    api_key.as_deref(),
                    base_url.as_deref(),
                )?;
                let effective_url = resolved.base_url.as_deref();

                match provider {
                    ApiProvider::OpenAI => {
                        let mut cfg = OpenAIConfig::new(resolved.api_key.as_str());
                        if let Some(url) = effective_url {
                            cfg = cfg.with_base_url(url);
                        }
                        Ok(cfg.client().completion(&self.model_name).erase())
                    }
                    ApiProvider::Anthropic => {
                        let mut cfg = AnthropicConfig::new(resolved.api_key.as_str());
                        if let Some(url) = effective_url {
                            cfg = cfg.with_base_url(url);
                        }
                        Ok(cfg.client().completion(&self.model_name).erase())
                    }
                    ApiProvider::Gemini => {
                        let mut cfg = GeminiConfig::new(resolved.api_key.as_str());
                        if let Some(url) = effective_url {
                            cfg = cfg.with_base_url(url);
                        }
                        Ok(cfg.client().completion(&self.model_name).erase())
                    }
                    ApiProvider::OpenRouter => {
                        let mut cfg =
                            OpenAIConfig::with_key(&OPENROUTER, resolved.api_key.as_str());
                        if let Some(url) = effective_url {
                            cfg = cfg.with_base_url(url);
                        }
                        Ok(cfg.client().chat(&self.model_name).erase())
                    }
                    ApiProvider::Groq => {
                        let mut cfg = OpenAIConfig::with_key(&GROQ, resolved.api_key.as_str());
                        if let Some(url) = effective_url {
                            cfg = cfg.with_base_url(url);
                        }
                        Ok(cfg.client().chat(&self.model_name).erase())
                    }
                    ApiProvider::OpenAiCompat => {
                        let url = effective_url.ok_or_else(|| {
                            anyhow::anyhow!(
                                "openai-compat API provider requires a base URL: pass --base-url <URL>, set OPENAI_COMPAT_BASE_URL, or configure [providers.openai-compat].base_url in {}",
                                home.credentials_path().display()
                            )
                        })?;
                        let cfg = OpenAIConfig::with_key(&OPENAI, resolved.api_key.as_str())
                            .with_base_url(url);
                        Ok(cfg.client().chat(&self.model_name).erase())
                    }
                }
            }
        }
    }

    fn build_local_completion_model(&self) -> Result<DynModel<Completion>> {
        let ModelSource::Local { provider, base_url } = &self.source else {
            unreachable!()
        };
        match provider {
            LocalProvider::Ollama => {
                let mut cfg = OllamaConfig::from_env().unwrap_or_else(|_| OllamaConfig::new());
                if let Some(url) = base_url {
                    let clean = url.trim().trim_end_matches('/');
                    let normalized = clean.strip_suffix("/v1").unwrap_or(clean);
                    cfg = cfg.with_base_url(normalized);
                }
                // Use native Ollama `/api/chat` so `options.num_ctx` (context headroom)
                // and native structured `format` (on Plan/Judge) are sent directly.
                Ok(cfg.client().native_completion(&self.model_name).erase())
            }
            LocalProvider::LlamaCpp => {
                let mut cfg = OpenAIConfig::from_env_with(&LLAMACPP)
                    .unwrap_or_else(|_| OpenAIConfig::with_key(&LLAMACPP, ""));
                if let Some(url) = base_url {
                    cfg = cfg.with_base_url(url);
                }
                Ok(cfg.client().chat(&self.model_name).erase())
            }
            LocalProvider::OpenAiCompat => {
                let url = base_url
                    .as_deref()
                    .unwrap_or_else(|| LocalProvider::OpenAiCompat.default_base_url());
                let key = std::env::var("OPENAI_COMPAT_API_KEY")
                    .ok()
                    .map(|k| k.trim().to_owned())
                    .filter(|k| !k.is_empty())
                    .unwrap_or_else(|| "local".to_owned());
                let cfg = OpenAIConfig::with_key(&LLAMACPP, key).with_base_url(url);
                Ok(cfg.client().chat(&self.model_name).erase())
            }
        }
    }

    /// Build a configured `rig::Agent` with the given system prompt preamble.
    #[allow(dead_code)]
    pub fn build_agent(&self, system_prompt: &str) -> Result<Agent> {
        let model = self.build_completion_model()?;
        Ok(self.finish_agent_builder(model, system_prompt))
    }

    /// Build a configured `rig::Agent` resolving API credentials via `home`.
    pub fn build_agent_with_home(&self, system_prompt: &str, home: &SisuHome) -> Result<Agent> {
        let model = self.build_completion_model_with_home(home)?;
        Ok(self.finish_agent_builder(model, system_prompt))
    }

    fn finish_agent_builder(&self, model: DynModel<Completion>, system_prompt: &str) -> Agent {
        let mut builder = AgentBuilder::new(model).preamble(system_prompt);

        if let Some(temp) = self.temperature {
            builder = builder.temperature(temp);
        }
        if let Some(max_tokens) = self.max_tokens {
            builder = builder.max_tokens(max_tokens);
        }
        if let Some(num_ctx) = self.effective_ollama_num_ctx() {
            builder = builder.provider_option(OllamaOptions::default().num_ctx(num_ctx));
        }

        builder.build()
    }
}

impl fmt::Display for ModelConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} | model: {}", self.source, self.model_name)?;
        if let Some(temp) = self.temperature {
            write!(f, " | temp: {temp}")?;
        }
        if let Some(tokens) = self.max_tokens {
            write!(f, " | max_tokens: {tokens}")?;
        }
        if let Some(num_ctx) = self.effective_ollama_num_ctx() {
            write!(f, " | num_ctx: {num_ctx}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_local_ollama_rig_model_and_agent() {
        let cfg = ModelConfig::new(
            ModelSource::Local {
                provider: LocalProvider::Ollama,
                base_url: None,
            },
            "qwen2.5-coder:7b",
        )
        .unwrap();
        assert_eq!(cfg.effective_ollama_num_ctx(), Some(DEFAULT_OLLAMA_NUM_CTX));
        assert_eq!(DEFAULT_OLLAMA_NUM_CTX, 8192);
        assert!(cfg.to_string().contains("num_ctx: 8192"));

        let custom = cfg.clone().with_num_ctx(Some(16384));
        assert_eq!(custom.effective_ollama_num_ctx(), Some(16384));

        let model = cfg.build_completion_model().unwrap();
        assert_eq!(model.name(), "ollama");
        assert_eq!(model.id(), Some("qwen2.5-coder:7b"));

        let _agent = cfg.build_agent("You are sisu.").unwrap();

        // Verify the native Ollama `/api/chat` wire encodes `options.num_ctx = 8192` offline.
        use rig::completion::CompletionRequest;
        use rig::wire::{Mode, Operation, Wire};

        let wire = OllamaConfig::new()
            .client()
            .native_completion("qwen2.5-coder:7b")
            .wire;
        let req = CompletionRequest::new("hello")
            .provider_option(OllamaOptions::default().num_ctx(DEFAULT_OLLAMA_NUM_CTX));
        let prepared = Completion::prepare(req, &wire.describe()).unwrap();
        let encoded = wire.encode(prepared, Mode::Unary).unwrap();
        let rig::wire::Body::Bytes(ref bytes) = *encoded.request.body() else {
            panic!("expected JSON bytes body for Ollama /api/chat");
        };
        let body: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(body["options"]["num_ctx"], serde_json::json!(8192));
        assert_eq!(encoded.request.uri().path(), "/api/chat");
    }

    #[test]
    fn builds_api_model_with_inline_key_and_redacts_debug() {
        let cfg = ModelConfig::new(
            ModelSource::Api {
                provider: ApiProvider::OpenAI,
                api_key: Some("sk-secret-test".to_owned()),
                base_url: None,
            },
            "gpt-4o-mini",
        )
        .unwrap();

        let debug_str = format!("{cfg:?}");
        assert!(!debug_str.contains("sk-secret-test"));
        assert!(debug_str.contains("<redacted>"));

        let model = cfg.build_completion_model().unwrap();
        assert_eq!(model.name(), "openai");
        assert_eq!(model.id(), Some("gpt-4o-mini"));
    }

    #[test]
    fn round_trips_model_source_spec_labels() {
        let local_default = ModelSource::Local {
            provider: LocalProvider::Ollama,
            base_url: None,
        };
        assert_eq!(
            ModelSource::from_spec_label(&local_default.spec_label()).unwrap(),
            local_default
        );

        let local_custom = ModelSource::Local {
            provider: LocalProvider::LlamaCpp,
            base_url: Some("http://127.0.0.1:9999/v1".to_owned()),
        };
        assert_eq!(
            ModelSource::from_spec_label(&local_custom.spec_label()).unwrap(),
            local_custom
        );

        let api_with_key = ModelSource::Api {
            provider: ApiProvider::Anthropic,
            api_key: Some("sk-should-drop".to_owned()),
            base_url: Some("https://proxy.example/v1".to_owned()),
        };
        let label = api_with_key.spec_label();
        assert!(!label.contains("sk-should-drop"));
        assert_eq!(
            ModelSource::from_spec_label(&label).unwrap(),
            ModelSource::Api {
                provider: ApiProvider::Anthropic,
                api_key: None,
                base_url: Some("https://proxy.example/v1".to_owned()),
            }
        );
    }

    #[test]
    fn builds_api_model_and_agent_from_global_credentials_toml() {
        let dir = std::env::temp_dir().join(format!(
            "sisu-model-global-creds-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let home = SisuHome::from_dir(&dir).unwrap();
        home.set_api_key(ApiProvider::OpenRouter, "sk-or-test-from-home", None)
            .unwrap();

        let cfg = ModelConfig::new(
            ModelSource::Api {
                provider: ApiProvider::OpenRouter,
                api_key: None,
                base_url: None,
            },
            "qwen/qwen-2.5-coder-32b-instruct",
        )
        .unwrap();

        let source = cfg.resolve_credential_source(&home).unwrap().unwrap();
        if std::env::var(ApiProvider::OpenRouter.api_key_env()).is_err() {
            assert_eq!(
                source,
                CredentialSource::GlobalCredentialsFile(home.credentials_path())
            );
        }

        let model = cfg.build_completion_model_with_home(&home).unwrap();
        assert_eq!(model.id(), Some("qwen/qwen-2.5-coder-32b-instruct"));
        let _agent = cfg.build_agent_with_home("You are sisu.", &home).unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builds_groq_and_authenticated_openai_compat_api_models_with_wire_auth_and_base_url() {
        use rig::completion::CompletionRequest;
        use rig::wire::{Mode, Operation, Wire};

        let dir = std::env::temp_dir().join(format!(
            "sisu-groq-compat-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let home = SisuHome::from_dir(&dir).unwrap();

        // 1. Native Groq provider via SisuHome credentials + spec-label round-trip.
        home.set_api_key(ApiProvider::Groq, "gsk-test-secret-1234", None)
            .unwrap();
        let groq_source = ModelSource::Api {
            provider: ApiProvider::Groq,
            api_key: None,
            base_url: None,
        };
        assert_eq!(groq_source.spec_label(), "api:groq");
        assert_eq!(
            ModelSource::from_spec_label("api:groq").unwrap(),
            groq_source
        );

        let groq_cfg = ModelConfig::new(groq_source, "llama-3.3-70b-versatile").unwrap();
        let groq_model = groq_cfg.build_completion_model_with_home(&home).unwrap();
        assert_eq!(groq_model.name(), "groq");
        assert_eq!(groq_model.id(), Some("llama-3.3-70b-versatile"));
        let _groq_agent = groq_cfg
            .build_agent_with_home("You are sisu.", &home)
            .unwrap();

        // Verify Groq chat wire encodes the native Groq URL + Bearer auth header offline.
        let groq_wire = OpenAIConfig::with_key(&GROQ, "gsk-test-secret-1234")
            .client()
            .chat("llama-3.3-70b-versatile")
            .wire;
        let prepared =
            Completion::prepare(CompletionRequest::new("hi"), &groq_wire.describe()).unwrap();
        let encoded = groq_wire.encode(prepared, Mode::Unary).unwrap();
        assert_eq!(
            encoded.request.uri().to_string(),
            "https://api.groq.com/openai/v1/chat/completions"
        );
        assert_eq!(
            encoded
                .request
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some("Bearer gsk-test-secret-1234")
        );

        // 2. Authenticated remote `openai-compat` API provider requires a base URL and sends
        //    Chat Completions + Bearer token directly without any local loopback relay.
        let compat_missing_url = ModelConfig::new(
            ModelSource::Api {
                provider: ApiProvider::OpenAiCompat,
                api_key: Some("sk-compat-key-9999".to_owned()),
                base_url: None,
            },
            "custom-coder-32b",
        )
        .unwrap();
        if std::env::var("OPENAI_COMPAT_BASE_URL").is_err() {
            let err = compat_missing_url
                .build_completion_model_with_home(&home)
                .unwrap_err();
            assert!(err.to_string().contains("requires a base URL"));
        }

        home.set_api_key(
            ApiProvider::OpenAiCompat,
            "sk-compat-stored-5678",
            Some("https://gateway.example.test/v1".to_owned()),
        )
        .unwrap();
        let compat_source = ModelSource::Api {
            provider: ApiProvider::OpenAiCompat,
            api_key: None,
            base_url: Some("https://gateway.example.test/v1".to_owned()),
        };
        let label = compat_source.spec_label();
        assert_eq!(label, "api:openai-compat (https://gateway.example.test/v1)");
        assert_eq!(ModelSource::from_spec_label(&label).unwrap(), compat_source);

        let compat_cfg = ModelConfig::new(compat_source, "custom-coder-32b").unwrap();
        let compat_model = compat_cfg.build_completion_model_with_home(&home).unwrap();
        assert_eq!(compat_model.id(), Some("custom-coder-32b"));
        let _compat_agent = compat_cfg
            .build_agent_with_home("You are sisu.", &home)
            .unwrap();

        let compat_wire = OpenAIConfig::with_key(&OPENAI, "sk-compat-stored-5678")
            .with_base_url("https://gateway.example.test/v1")
            .client()
            .chat("custom-coder-32b")
            .wire;
        let prepared2 =
            Completion::prepare(CompletionRequest::new("hi"), &compat_wire.describe()).unwrap();
        let encoded2 = compat_wire.encode(prepared2, Mode::Unary).unwrap();
        assert_eq!(
            encoded2.request.uri().to_string(),
            "https://gateway.example.test/v1/chat/completions"
        );
        assert_eq!(
            encoded2
                .request
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some("Bearer sk-compat-stored-5678")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
