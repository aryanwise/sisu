use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use rig::DynModel;
use rig::catalog::Catalog;
use rig::completion::{CompletionRequest, Message};
use rig::operation::Completion;
use rig::providers::ollama::extension::{KeepAlive, OllamaOptions};
use rig::providers::ollama::{Ollama, OllamaConfig};
use rig::streaming::{Item, StreamEvent};
use serde::de::DeserializeOwned;
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::timeout;

use crate::agent::prompts::{EXECUTOR_SYSTEM_PROMPT, PROJECT_SYSTEM_PROMPT, REPAIR_SYSTEM_PROMPT};
use crate::agent::{
    AgentConfig, AgentEvent, LlmError, LlmResponse, LlmRuntime, MilestonePrompt, ModelConfig,
    RepairPrompt, TokenUsage,
};
use crate::models::{GeneratedPayload, ProjectPlan, RepairPayload};

pub struct RigRuntime {
    planner_model: DynModel<Completion>,
    coder_model: DynModel<Completion>,
    config: AgentConfig,
    tx: Option<UnboundedSender<AgentEvent>>,
}

impl RigRuntime {
    pub fn new(
        config: AgentConfig,
        tx: Option<UnboundedSender<AgentEvent>>,
    ) -> Result<Self, LlmError> {
        Self::connect(config, tx, None)
    }

    /// Connects native Ollama models to the supplied daemon base URL.
    pub fn with_endpoint(
        config: AgentConfig,
        tx: Option<UnboundedSender<AgentEvent>>,
        endpoint: &str,
    ) -> Result<Self, LlmError> {
        Self::connect(config, tx, Some(endpoint))
    }

    fn connect(
        config: AgentConfig,
        tx: Option<UnboundedSender<AgentEvent>>,
        endpoint: Option<&str>,
    ) -> Result<Self, LlmError> {
        let planner_model = Self::connect_model(&config.planner.model_ref, endpoint)?;
        let coder_model = Self::connect_model(&config.coder.model_ref, endpoint)?;

        Ok(Self {
            planner_model,
            coder_model,
            config,
            tx,
        })
    }

    fn connect_model(
        model_ref: &str,
        endpoint: Option<&str>,
    ) -> Result<DynModel<Completion>, LlmError> {
        if let Some(local_id) = model_ref.strip_prefix("ollama/") {
            let client = match endpoint {
                Some(endpoint) => OllamaConfig::new().with_base_url(endpoint).client(),
                None => Ollama::new(),
            };
            Ok(client.native_completion(local_id).erase())
        } else {
            Catalog::default()
                .connect(model_ref)
                .map_err(|e| LlmError::Config(format!("Failed to connect '{model_ref}': {e}")))
        }
    }

    fn emit(&self, event: AgentEvent) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(event);
        }
    }

    fn strip_markdown_fences(raw: &str) -> String {
        crate::patcher::extract_json_block(raw)
    }

    async fn stream_and_parse<T: DeserializeOwned>(
        &self,
        model: &DynModel<Completion>,
        cfg: &ModelConfig,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<LlmResponse<T>, LlmError> {
        let mut last_error = String::new();
        let mut prompt = user_prompt.to_string();
        let request_timeout = Duration::from_secs(cfg.timeout_secs);
        let mut total_usage = TokenUsage::default();

        for attempt in 1..=(cfg.max_retries + 1) {
            let mut request = CompletionRequest::new(Message::user(prompt.clone()))
                .preamble(system_prompt.to_string());

            if let Some(temp) = cfg.temperature {
                request = request.temperature(temp as f64);
            }
            if let Some(max_tokens) = cfg.max_output_tokens {
                request = request.max_tokens(max_tokens as u64);
            }
            if cfg.model_ref.starts_with("ollama/") {
                let mut opts = OllamaOptions::default().keep_alive(KeepAlive::duration("10m"));
                if let Some(ctx) = cfg.context_window {
                    opts = opts.num_ctx(ctx as u32);
                }
                request = request.provider_option(opts);
            }

            let (raw_output, usage) = timeout(request_timeout, async {
                let mut stream = model
                    .stream(request)
                    .map_err(|e| LlmError::RequestFailed(e.to_string()))?;

                let mut buffer = String::new();

                while let Some(item) = stream.next().await {
                    if let Item::Event(StreamEvent::Text { text, .. }) =
                        item.map_err(|e| LlmError::RequestFailed(e.to_string()))?
                    {
                        buffer.push_str(&text);
                        self.emit(AgentEvent::Token(text));
                    }
                }

                let response = stream
                    .finish()
                    .await
                    .map_err(|e| LlmError::RequestFailed(e.to_string()))?;

                Ok::<(String, TokenUsage), LlmError>((
                    buffer,
                    TokenUsage {
                        prompt_tokens: response.usage.input_tokens.unwrap_or(0),
                        completion_tokens: response.usage.output_tokens.unwrap_or(0),
                    },
                ))
            })
            .await
            .map_err(|_| {
                LlmError::RequestFailed(format!("Timed out after {}s", cfg.timeout_secs))
            })??;

            total_usage.prompt_tokens += usage.prompt_tokens;
            total_usage.completion_tokens += usage.completion_tokens;

            let cleaned = Self::strip_markdown_fences(&raw_output);

            match serde_json::from_str::<T>(&cleaned) {
                Ok(data) => {
                    self.emit(AgentEvent::Usage(total_usage.clone()));
                    return Ok(LlmResponse {
                        data,
                        usage: total_usage,
                        attempts: attempt,
                    });
                }
                Err(err) => {
                    last_error = format!("Attempt {attempt} JSON parse error: {err}");

                    if attempt <= cfg.max_retries {
                        self.emit(AgentEvent::Retry {
                            attempt,
                            reason: err.to_string(),
                        });

                        prompt = format!(
                            "{user_prompt}\n\n[SYSTEM CORRECTION]: Your previous response was not valid JSON ({err}). Return ONLY valid JSON matching the required schema with no markdown fences."
                        );
                    }
                }
            }
        }

        Err(LlmError::ExtractionFailed(last_error))
    }
}

#[async_trait]
impl LlmRuntime for RigRuntime {
    async fn plan(&self, user_goal: &str) -> Result<LlmResponse<ProjectPlan>, LlmError> {
        self.emit(AgentEvent::Status("Planning project milestones...".into()));
        self.stream_and_parse(
            &self.planner_model,
            &self.config.planner,
            PROJECT_SYSTEM_PROMPT,
            user_goal,
        )
        .await
    }

    async fn generate_milestone(
        &self,
        prompt: &MilestonePrompt,
    ) -> Result<LlmResponse<GeneratedPayload>, LlmError> {
        self.emit(AgentEvent::Status("Generating code...".into()));
        let preamble = format!("{EXECUTOR_SYSTEM_PROMPT}\n\n{}", prompt.static_prefix);
        self.stream_and_parse(
            &self.coder_model,
            &self.config.coder,
            &preamble,
            &prompt.dynamic_task,
        )
        .await
    }

    async fn repair(&self, prompt: &RepairPrompt) -> Result<LlmResponse<RepairPayload>, LlmError> {
        self.emit(AgentEvent::Status("Repairing errors...".into()));
        let preamble = format!("{REPAIR_SYSTEM_PROMPT}\n\n{}", prompt.static_prefix);
        self.stream_and_parse(
            &self.coder_model,
            &self.config.coder,
            &preamble,
            &prompt.dynamic_packet,
        )
        .await
    }
}
