pub mod prompts;
pub mod provider;

pub use provider::RigRuntime;

use crate::models::{GeneratedPayload, ProjectPlan, RepairPayload};
use async_trait::async_trait;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("Provider configuration error: {0}")]
    Config(String),
    #[error("LLM request failed: {0}")]
    RequestFailed(String),
    #[error("Structured output parse failed: {0}")]
    ExtractionFailed(String),
}

#[derive(Debug, Clone)]
pub struct ModelConfig {
    pub model_ref: String,
    pub temperature: Option<f32>,
    pub context_window: Option<usize>,
    pub max_output_tokens: Option<u32>,
    pub max_retries: usize,
    pub timeout_secs: u64,
}

impl ModelConfig {
    pub fn for_planner(model_ref: impl Into<String>) -> Self {
        Self {
            model_ref: model_ref.into(),
            temperature: Some(0.3),
            context_window: None,
            max_output_tokens: None,
            max_retries: 2,
            timeout_secs: 60,
        }
    }

    pub fn for_coder(model_ref: impl Into<String>) -> Self {
        Self {
            model_ref: model_ref.into(),
            temperature: Some(0.05),
            context_window: None,
            max_output_tokens: None,
            max_retries: 2,
            timeout_secs: 60,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub planner: ModelConfig,
    pub coder: ModelConfig,
}

#[derive(Debug, Clone, Default)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

pub struct LlmResponse<T> {
    pub data: T,
    pub usage: TokenUsage,
    pub attempts: usize,
}

pub struct MilestonePrompt {
    pub static_prefix: String,
    pub dynamic_task: String,
}

pub struct RepairPrompt {
    pub static_prefix: String,
    pub dynamic_packet: String,
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    Status(String),
    Token(String),
    Retry { attempt: usize, reason: String },
    Usage(TokenUsage),
}

#[async_trait]
pub trait LlmRuntime: Send + Sync {
    async fn plan(&self, user_goal: &str) -> Result<LlmResponse<ProjectPlan>, LlmError>;
    async fn generate_milestone(
        &self,
        prompt: &MilestonePrompt,
    ) -> Result<LlmResponse<GeneratedPayload>, LlmError>;
    async fn repair(&self, prompt: &RepairPrompt) -> Result<LlmResponse<RepairPayload>, LlmError>;
}
