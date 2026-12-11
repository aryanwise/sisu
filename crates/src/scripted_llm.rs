use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};

use crate::sisu_execution::{BoxFuture, ExecutionLlm};

/// Deterministic offline model that returns one scripted response per completion.
pub struct FileScriptedLlm {
    responses: Mutex<VecDeque<String>>,
}

impl FileScriptedLlm {
    /// Load responses in order from a JSON array of strings.
    pub fn from_json_file(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read scripted LLM file {}", path.display()))?;
        let items: Vec<String> = serde_json::from_str(&raw).with_context(|| {
            format!(
                "failed to parse scripted LLM JSON array in {}",
                path.display()
            )
        })?;
        Ok(Self {
            responses: Mutex::new(items.into_iter().collect()),
        })
    }
}

impl ExecutionLlm for FileScriptedLlm {
    fn complete<'a>(&'a self, _prompt: &'a str) -> BoxFuture<'a, Result<String>> {
        let next = self
            .responses
            .lock()
            .expect("scripted llm lock")
            .pop_front();
        Box::pin(
            async move { next.ok_or_else(|| anyhow::anyhow!("scripted LLM ran out of responses")) },
        )
    }
}
