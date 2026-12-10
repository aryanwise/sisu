use crate::sisu_specs::language_config::Language;
use crate::sisu_specs::mode_config::ExecutionMode;
use crate::sisu_specs::shards::FrameworkSpec;

/// Base system prompt shared across all sisu tasks.
pub const BASE_SYSTEM_PROMPT: &str = "\
You are sisu, a tool-augmented execution engine.
Rely on real files, tools, compiler/interpreter diagnostics, and test output in the workspace—never guess APIs or fabricate results.";

/// Mode prompt for `ExecutionMode::Build`.
pub const BUILD_MODE_PROMPT: &str = "\
Mode: BUILD.
Implement the user's request directly in the target project directory.
Run package installation, builds, and tests inside the project's isolated environment, inspect any errors, and fix them until checks pass.";

/// Mode prompt for `ExecutionMode::Plan` (reserved for future planning mode).
pub const PLAN_MODE_PROMPT: &str = "\
Mode: PLAN.
Analyze the requirements and target environment, then produce a concrete step-by-step execution plan without modifying project files.";

/// Returns language-specific environment guidance for the system prompt.
pub fn language_prompt(language: Language) -> &'static str {
    match language {
        Language::Python => {
            "Language: Python. Use the project's isolated .venv for pip installs, script runs, and pytest verification."
        }
        Language::TypeScript => {
            "Language: TypeScript. Use the project's local npm / node_modules toolchain (npx tsc --noEmit, npm test) for package installs and checks."
        }
        Language::Rust => {
            "Language: Rust. Use cargo (cargo check, cargo test) scoped to the project's Cargo.toml and local target directory."
        }
    }
}

/// Returns the mode-specific system instruction block.
pub fn mode_prompt(mode: ExecutionMode) -> &'static str {
    match mode {
        ExecutionMode::Build => BUILD_MODE_PROMPT,
        ExecutionMode::Plan => PLAN_MODE_PROMPT,
    }
}

/// Builds the full system prompt (preamble) passed to the `rig` agent.
pub fn build_system_prompt(mode: ExecutionMode, language: Language) -> String {
    format!(
        "{BASE_SYSTEM_PROMPT}\n\n{}\n\n{}",
        mode_prompt(mode),
        language_prompt(language)
    )
}

/// Builds the full system prompt including the selected framework/version and its
/// local shard identifier when a framework is configured.
pub fn build_system_prompt_with_framework(
    mode: ExecutionMode,
    language: Language,
    framework: Option<&FrameworkSpec>,
) -> String {
    let base = build_system_prompt(mode, language);
    match framework {
        Some(fw) => format!(
            "{base}\n\nFramework: {} {} (shard: {}). Rely on verified APIs and local shard knowledge for this framework version rather than guessing.",
            fw.name,
            fw.version,
            fw.shard_id(language)
        ),
        None => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_prompt_combines_base_mode_and_language() {
        let prompt = build_system_prompt(ExecutionMode::Build, Language::Python);
        assert!(prompt.contains("sisu"));
        assert!(prompt.contains("Mode: BUILD."));
        assert!(prompt.contains(".venv"));
        assert!(prompt.contains("pytest"));
    }

    #[test]
    fn system_prompt_includes_framework_and_shard_id_when_selected() {
        let fw = FrameworkSpec::new("pydantic", "2.14.4").unwrap();
        let prompt =
            build_system_prompt_with_framework(ExecutionMode::Build, Language::Python, Some(&fw));
        assert!(prompt.contains("Framework: pydantic 2.14"));
        assert!(prompt.contains("python_pydantic_2_14"));
    }
}
