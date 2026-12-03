use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::StateError;

/// Workspace-level Sisu pipeline configuration stored in `.sisu/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SisuConfig {
    /// Model reference used for surgical repairs (e.g. `"ollama/qwen2.5-coder:7b"`).
    pub model: String,
    /// Model reference used for project planning.
    pub planner_model: String,
    /// Optional explicit check/test command (auto-detected from project files if `None`).
    pub check_command: Option<String>,
    /// Maximum total repair loop attempts before halting.
    pub max_repair_attempts: usize,
    /// Number of automatic retries per failing Build milestone after its first failed check.
    #[serde(default = "default_build_repair_attempts")]
    pub max_build_repair_attempts: usize,
    /// Identical error-hash threshold before aborting with `LoopDetected`.
    pub max_identical_errors: usize,
    /// Token budget enforced by `packer::PacketBuilder`.
    pub token_budget: usize,
    /// Whether allowlisted dependency installation (`cargo add`, `uv add`, `npm install`) is enabled.
    pub allow_dependency_install: bool,
    /// Whether to create a Git checkpoint before writing patches.
    pub create_git_checkpoints: bool,
    /// Timeout in seconds for each check/test or package install subprocess.
    pub command_timeout_secs: u64,
}

impl Default for SisuConfig {
    fn default() -> Self {
        Self {
            model: "ollama/qwen2.5-coder:7b".into(),
            planner_model: "ollama/qwen2.5-coder:7b".into(),
            check_command: None,
            max_repair_attempts: 5,
            max_build_repair_attempts: default_build_repair_attempts(),
            max_identical_errors: 2,
            token_budget: 3200,
            allow_dependency_install: true,
            create_git_checkpoints: true,
            command_timeout_secs: 120,
        }
    }
}

impl SisuConfig {
    /// Loads `.sisu/config.toml` from the workspace, falling back to `Default` if missing.
    pub fn load(workspace: &Path) -> Result<Self, StateError> {
        let path = workspace.join(".sisu/config.toml");
        match fs::read_to_string(&path) {
            Ok(content) => Self::from_toml_str(&content),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(StateError::Io { path, source: err }),
        }
    }

    /// Resolves the check command from explicit configuration or workspace project files.
    pub fn resolve_check_command(&self, workspace: &Path) -> Option<String> {
        self.check_command
            .clone()
            .filter(|c| !c.trim().is_empty())
            .or_else(|| detect_default_check_command(workspace))
    }

    /// Renders this configuration as a readable `.sisu/config.toml` document.
    pub fn to_toml_string(&self) -> String {
        let check_line = match &self.check_command {
            Some(cmd) => format!("check_command = \"{}\"", escape_toml(cmd)),
            None => "# check_command = \"cargo check\"".to_string(),
        };
        format!(
            "# Sisu deterministic repair pipeline configuration\n\
             \n\
             [model]\n\
             coder = \"{}\"\n\
             planner = \"{}\"\n\
             \n\
             [runner]\n\
             {check_line}\n\
             allow_dependency_install = {}\n\
             create_git_checkpoints = {}\n\
             command_timeout_secs = {}\n\
             \n\
             [repair]\n\
             max_repair_attempts = {}\n\
             max_identical_errors = {}\n\
             token_budget = {}\n\
             \n\
             [build]\n\
             max_repair_attempts = {}\n",
            escape_toml(&self.model),
            escape_toml(&self.planner_model),
            self.allow_dependency_install,
            self.create_git_checkpoints,
            self.command_timeout_secs,
            self.max_repair_attempts,
            self.max_identical_errors,
            self.token_budget,
            self.max_build_repair_attempts,
        )
    }

    /// Parses `.sisu/config.toml` content into `SisuConfig`.
    /// Supports `[model]`, `[runner]`, `[repair]`, and `[build]` sections.
    pub fn from_toml_str(input: &str) -> Result<Self, StateError> {
        let mut cfg = Self::default();
        let mut section = String::new();

        for (idx, raw_line) in input.lines().enumerate() {
            let line_no = idx + 1;
            let stripped = strip_toml_comment(raw_line).trim();
            if stripped.is_empty() {
                continue;
            }
            if stripped.starts_with('[') && stripped.ends_with(']') {
                section = stripped[1..stripped.len() - 1].trim().to_ascii_lowercase();
                continue;
            }
            let Some((raw_key, raw_val)) = stripped.split_once('=') else {
                return Err(StateError::InvalidConfig {
                    line: line_no,
                    message: format!("expected key = value, found `{stripped}`"),
                });
            };
            let key = raw_key.trim();
            let val = raw_val.trim();

            match (section.as_str(), key) {
                ("" | "model", "model" | "coder") => cfg.model = parse_toml_string(val, line_no)?,
                ("" | "model", "planner" | "planner_model") => {
                    cfg.planner_model = parse_toml_string(val, line_no)?;
                }
                ("" | "runner", "check_command") => {
                    let parsed = parse_toml_string(val, line_no)?;
                    cfg.check_command = (!parsed.trim().is_empty()).then_some(parsed);
                }
                ("" | "runner", "allow_dependency_install") => {
                    cfg.allow_dependency_install = parse_toml_bool(val, line_no)?;
                }
                ("" | "runner", "create_git_checkpoints") => {
                    cfg.create_git_checkpoints = parse_toml_bool(val, line_no)?;
                }
                ("" | "runner", "command_timeout_secs") => {
                    cfg.command_timeout_secs = parse_toml_u64(val, line_no)?;
                }
                ("" | "repair", "max_repair_attempts") => {
                    cfg.max_repair_attempts = parse_toml_usize(val, line_no)?;
                }
                ("build", "max_repair_attempts") => {
                    cfg.max_build_repair_attempts = parse_toml_usize(val, line_no)?;
                }
                ("" | "repair", "max_identical_errors") => {
                    cfg.max_identical_errors = parse_toml_usize(val, line_no)?;
                }
                ("" | "repair", "token_budget") => {
                    cfg.token_budget = parse_toml_usize(val, line_no)?;
                }
                _ => {
                    // Ignore unknown keys gracefully for forward compatibility with future versions.
                }
            }
        }

        if cfg.token_budget == 0 {
            return Err(StateError::InvalidConfig {
                line: 0,
                message: "token_budget must be greater than 0".into(),
            });
        }
        if cfg.max_repair_attempts == 0 {
            return Err(StateError::InvalidConfig {
                line: 0,
                message: "max_repair_attempts must be greater than 0".into(),
            });
        }
        if cfg.command_timeout_secs == 0 {
            return Err(StateError::InvalidConfig {
                line: 0,
                message: "command_timeout_secs must be greater than 0".into(),
            });
        }

        Ok(cfg)
    }
}

fn default_build_repair_attempts() -> usize {
    2
}

/// Auto-detects a sensible default check command from standard manifest files in `workspace`.
pub fn detect_default_check_command(workspace: &Path) -> Option<String> {
    if workspace.join("Cargo.toml").exists() {
        return Some("cargo check".into());
    }
    if workspace.join("tsconfig.json").exists() {
        return Some("tsc --noEmit".into());
    }
    if workspace.join("pyproject.toml").exists()
        || workspace.join("pytest.ini").exists()
        || workspace.join("setup.py").exists()
    {
        return Some("pytest".into());
    }
    if workspace.join("package.json").exists() {
        return Some("tsc --noEmit".into());
    }
    None
}

fn escape_toml(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_toml_string(val: &str, line: usize) -> Result<String, StateError> {
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        let inner = &val[1..val.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        Ok(out)
    } else if val.len() >= 2 && val.starts_with('\'') && val.ends_with('\'') {
        Ok(val[1..val.len() - 1].to_string())
    } else {
        Err(StateError::InvalidConfig {
            line,
            message: format!("expected quoted string, found `{val}`"),
        })
    }
}

fn parse_toml_bool(val: &str, line: usize) -> Result<bool, StateError> {
    match val {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(StateError::InvalidConfig {
            line,
            message: format!("expected boolean, found `{val}`"),
        }),
    }
}

fn parse_toml_u64(val: &str, line: usize) -> Result<u64, StateError> {
    val.replace('_', "")
        .parse::<u64>()
        .map_err(|_| StateError::InvalidConfig {
            line,
            message: format!("expected positive integer, found `{val}`"),
        })
}

fn parse_toml_usize(val: &str, line: usize) -> Result<usize, StateError> {
    val.replace('_', "")
        .parse::<usize>()
        .map_err(|_| StateError::InvalidConfig {
            line,
            message: format!("expected positive integer, found `{val}`"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_roundtrip_preserves_all_fields() {
        let cfg = SisuConfig {
            model: "ollama/qwen2.5-coder:7b".into(),
            planner_model: "ollama/qwen2.5-coder:14b".into(),
            check_command: Some("cargo check --workspace".into()),
            max_repair_attempts: 4,
            max_build_repair_attempts: 0,
            max_identical_errors: 2,
            token_budget: 2800,
            allow_dependency_install: false,
            create_git_checkpoints: true,
            command_timeout_secs: 90,
        };
        let rendered = cfg.to_toml_string();
        let parsed = SisuConfig::from_toml_str(&rendered).unwrap();
        assert_eq!(cfg, parsed);
    }
}
