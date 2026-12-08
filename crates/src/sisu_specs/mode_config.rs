use std::fmt;
use std::str::FromStr;

use anyhow::{bail, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// Execution mode for sisu (`Build` is default; `Plan` will be expanded later).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionMode {
    #[default]
    Build,
    Plan,
}

impl fmt::Display for ExecutionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Build => write!(f, "Build"),
            Self::Plan => write!(f, "Plan (planned for later)"),
        }
    }
}

impl FromStr for ExecutionMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "build" => Ok(Self::Build),
            "plan" => Ok(Self::Plan),
            other => bail!("unsupported mode '{other}' (supported: build, plan)"),
        }
    }
}

/// Mode + user task prompt configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeConfig {
    pub mode: ExecutionMode,
    /// Task description provided by the user for the model to execute.
    pub user_prompt: String,
}

impl ModeConfig {
    pub fn new(mode: ExecutionMode, user_prompt: impl Into<String>) -> Result<Self> {
        let user_prompt = user_prompt.into().trim().to_owned();
        if user_prompt.is_empty() {
            bail!("user prompt cannot be empty");
        }
        Ok(Self { mode, user_prompt })
    }
}

impl fmt::Display for ModeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "mode: {} | prompt: \"{}\"", self.mode, self.user_prompt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_mode_is_build() {
        assert_eq!(ExecutionMode::default(), ExecutionMode::Build);
    }

    #[test]
    fn rejects_empty_user_prompt() {
        assert!(ModeConfig::new(ExecutionMode::Build, "").is_err());
        assert!(ModeConfig::new(ExecutionMode::Build, "   ").is_err());
        let cfg = ModeConfig::new(ExecutionMode::Build, "create a cli calculator").unwrap();
        assert_eq!(cfg.mode, ExecutionMode::Build);
        assert_eq!(cfg.user_prompt, "create a cli calculator");
    }
}
