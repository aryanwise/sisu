use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

// State Types
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, JsonSchema)]
pub enum TaskStatus {
    #[default]
    Pending,
    InProgress,
    /// Model output exists, but it has not been applied or verified.
    Generated,
    Completed,
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Milestone {
    pub id: String,
    pub title: String,
    pub description: String,
    pub depends_on: Vec<String>,
    pub done_when: Vec<String>,
    #[serde(default)]
    pub status: TaskStatus,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProjectPlan {
    pub goal: String,
    pub language: String,
    pub check_command: String,
    #[serde(default)]
    pub dependencies: Vec<String>,
    pub milestones: Vec<Milestone>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GeneratedPayload {
    pub files: Vec<FileWrite>,
    #[serde(default)]
    pub add_dependencies: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileWrite {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FilePatch {
    pub file: String,
    pub original_snippet: String,
    pub replacement_snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepairPayload {
    pub patches: Vec<FilePatch>,
    #[serde(default)]
    pub add_dependencies: Vec<String>,
}
