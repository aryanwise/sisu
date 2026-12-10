use std::fmt;
use std::str::FromStr;

use anyhow::{Result, bail};
use clap::ValueEnum;
use rig::operation::Completion;
use rig::providers::anthropic::AnthropicConfig;
use rig::providers::gemini::GeminiConfig;
use rig::providers::ollama::OllamaConfig;
use rig::providers::openai::wire::{LLAMACPP, OPENROUTER};
use rig::providers::openai::OpenAIConfig;
use rig::{Agent, AgentBuilder, DynModel};
use serde::{Deserialize, Serialize};

use crate::sisu_specs::sisu_home::{CredentialSource, SisuHome};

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
}

impl ApiProvider {
    pub const ALL: [Self; 4] = [
        Self::OpenAI,
        Self::Anthropic,
        Self::Gemini,
        Self::OpenRouter,
    ];

    /// Lowercase provider key used in `~/.sisu/credentials.toml` (`[providers.<key>]`).
    pub fn key_name(self) -> &'static str {
        match self {
            Self::OpenAI => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::OpenRouter => "openrouter",
        }
    }

    pub fn api_key_env(self) -> &'static str {
        match self {
            Self::OpenAI => "OPENAI_API_KEY",
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::Gemini => "GEMINI_API_KEY",
            Self::OpenRouter => "OPENROUTER_API_KEY",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::OpenAI => "gpt-4o-mini",
            Self::Anthropic => "claude-sonnet-4-6",
            Self::Gemini => "gemini-2.5-flash",
            Self::OpenRouter => "qwen/qwen-2.5-coder-32b-instruct",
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
            other => bail!(
                "unsupported API provider '{other}' (supported: openai, anthropic, gemini, openrouter)"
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
                    cfg = cfg.with_base_url(url);
                }
                Ok(cfg.client().completion(&self.model_name).erase())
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
                let cfg = OpenAIConfig::with_key(&LLAMACPP, "local").with_base_url(url);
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
        let model = cfg.build_completion_model().unwrap();
        assert_eq!(model.name(), "ollama");
        assert_eq!(model.id(), Some("qwen2.5-coder:7b"));

        let _agent = cfg.build_agent("You are sisu.").unwrap();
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
}
