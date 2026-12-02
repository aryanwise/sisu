use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::time::timeout;

use super::RunnerError;
use super::diagnostics::PackageEcosystem;

/// Result of attempting an allowlisted dependency installation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyInstallResult {
    pub ecosystem: PackageEcosystem,
    pub package_name: String,
    pub command_display: String,
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Safe, strictly allowlisted dependency installer (`cargo add`, `uv add`, `npm install`).
#[derive(Debug, Clone, Default)]
pub struct DependencyInstaller {
    /// Optional binary overrides for deterministic offline tests (e.g. `"uv" -> "/tmp/test-uv"`).
    pub binary_overrides: HashMap<String, String>,
    /// Additional environment variables injected into the installer subprocess.
    pub extra_env: HashMap<String, String>,
    /// Optional list of explicitly blocked package names.
    pub blocked_packages: Vec<String>,
}

impl DependencyInstaller {
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates that `package_name` is a bare, safe registry package name for `ecosystem`.
    pub fn validate_package_name(
        ecosystem: PackageEcosystem,
        package_name: &str,
    ) -> Result<(), RunnerError> {
        let trimmed = package_name.trim();
        if trimmed.is_empty() || trimmed != package_name {
            return Err(RunnerError::DisallowedDependency {
                package: package_name.to_string(),
                reason: "package name must be non-empty without surrounding whitespace".into(),
            });
        }
        if trimmed.starts_with('-')
            || trimmed.contains("://")
            || trimmed.contains("..")
            || trimmed.contains(' ')
            || trimmed.contains(';')
            || trimmed.contains('&')
            || trimmed.contains('|')
            || trimmed.contains('$')
            || trimmed.contains('`')
            || trimmed.contains('\n')
            || trimmed.contains('\r')
        {
            return Err(RunnerError::DisallowedDependency {
                package: package_name.to_string(),
                reason: "contains forbidden flag, path, URL, or shell metacharacters".into(),
            });
        }

        static CARGO_RE: OnceLock<Regex> = OnceLock::new();
        static PYTHON_RE: OnceLock<Regex> = OnceLock::new();
        static NPM_RE: OnceLock<Regex> = OnceLock::new();

        let valid = match ecosystem {
            PackageEcosystem::Cargo => CARGO_RE
                .get_or_init(|| {
                    Regex::new(r"^[A-Za-z][A-Za-z0-9_-]{0,63}$").expect("valid cargo regex")
                })
                .is_match(trimmed),
            PackageEcosystem::PythonUv => PYTHON_RE
                .get_or_init(|| {
                    Regex::new(r"^[A-Za-z0-9](?:[A-Za-z0-9._-]{0,62}[A-Za-z0-9])?$")
                        .expect("valid python pkg regex")
                })
                .is_match(trimmed),
            PackageEcosystem::Npm => NPM_RE
                .get_or_init(|| {
                    Regex::new(r"^(?:@[a-z0-9][a-z0-9._-]*/)?[a-z0-9][a-z0-9._-]{0,127}$")
                        .expect("valid npm pkg regex")
                })
                .is_match(trimmed),
        };

        if !valid {
            return Err(RunnerError::DisallowedDependency {
                package: package_name.to_string(),
                reason: format!("does not match bare {ecosystem:?} registry naming rules"),
            });
        }

        Ok(())
    }

    /// Returns the exact allowlisted `(binary, args)` pair for the given ecosystem and package.
    pub fn allowlisted_command(
        &self,
        ecosystem: PackageEcosystem,
        package_name: &str,
    ) -> Result<(String, Vec<String>), RunnerError> {
        Self::validate_package_name(ecosystem, package_name)?;
        if self.blocked_packages.iter().any(|b| b == package_name) {
            return Err(RunnerError::DisallowedDependency {
                package: package_name.to_string(),
                reason: "explicitly blocked by workspace dependency policy".into(),
            });
        }

        let (logical_bin, subcmd) = match ecosystem {
            PackageEcosystem::Cargo => ("cargo", "add"),
            PackageEcosystem::PythonUv => ("uv", "add"),
            PackageEcosystem::Npm => ("npm", "install"),
        };

        let resolved_bin = self
            .binary_overrides
            .get(logical_bin)
            .cloned()
            .unwrap_or_else(|| logical_bin.to_string());

        Ok((
            resolved_bin,
            vec![subcmd.to_string(), package_name.to_string()],
        ))
    }

    /// Executes the allowlisted package installation command directly (no shell) with a timeout.
    pub async fn install(
        &self,
        workspace: &Path,
        ecosystem: PackageEcosystem,
        package_name: &str,
        command_timeout: Duration,
    ) -> Result<DependencyInstallResult, RunnerError> {
        let (bin, args) = self.allowlisted_command(ecosystem, package_name)?;
        let display = format!(
            "{} {}",
            match ecosystem {
                PackageEcosystem::Cargo => "cargo",
                PackageEcosystem::PythonUv => "uv",
                PackageEcosystem::Npm => "npm",
            },
            args.join(" ")
        );

        let mut cmd = Command::new(&bin);
        cmd.args(&args).current_dir(workspace);
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }

        let output = timeout(command_timeout, cmd.output())
            .await
            .map_err(|_| RunnerError::Timeout {
                command: display.clone(),
                timeout_secs: command_timeout.as_secs(),
            })?
            .map_err(|source| RunnerError::SpawnFailed {
                command: display.clone(),
                source,
            })?;

        Ok(DependencyInstallResult {
            ecosystem,
            package_name: package_name.to_string(),
            command_display: display,
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_clean_registry_names_and_rejects_injections() {
        let installer = DependencyInstaller::new();
        assert_eq!(
            installer
                .allowlisted_command(PackageEcosystem::Cargo, "serde_json")
                .unwrap(),
            ("cargo".into(), vec!["add".into(), "serde_json".into()])
        );
        assert_eq!(
            installer
                .allowlisted_command(PackageEcosystem::PythonUv, "pydantic")
                .unwrap(),
            ("uv".into(), vec!["add".into(), "pydantic".into()])
        );
        assert_eq!(
            installer
                .allowlisted_command(PackageEcosystem::Npm, "@types/node")
                .unwrap(),
            ("npm".into(), vec!["install".into(), "@types/node".into()])
        );

        for bad in [
            "",
            "--offline",
            "serde; rm -rf /",
            "serde && touch pwn",
            "../local-pkg",
            "https://evil.example/pkg.tar.gz",
            "serde==1.0",
            "pkg`whoami`",
            "pkg$(id)",
        ] {
            assert!(
                installer
                    .allowlisted_command(PackageEcosystem::Cargo, bad)
                    .is_err(),
                "should reject `{bad}`"
            );
            assert!(
                installer
                    .allowlisted_command(PackageEcosystem::PythonUv, bad)
                    .is_err(),
                "should reject `{bad}`"
            );
            assert!(
                installer
                    .allowlisted_command(PackageEcosystem::Npm, bad)
                    .is_err(),
                "should reject `{bad}`"
            );
        }
    }
}
