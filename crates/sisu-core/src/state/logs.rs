use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::StateError;

/// Outcome recorded for a single repair pipeline attempt in `.sisu/logs.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    Patched,
    PatchRejected,
    DependencyInstalled,
    VerificationFailed,
    LoopDetected,
    Resolved,
    AgentError,
}

/// One JSONL record written to `.sisu/logs.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptLog {
    pub timestamp_ms: u64,
    pub attempt: usize,
    #[serde(default)]
    pub milestone: Option<String>,
    pub command: String,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub line: Option<usize>,
    #[serde(default)]
    pub error_code: Option<String>,
    pub error_message: String,
    pub error_hash: String,
    #[serde(default)]
    pub patch_summary: Option<String>,
    #[serde(default)]
    pub added_dependencies: Vec<String>,
    pub outcome: AttemptOutcome,
}

/// Result of checking whether an incoming error hash has already repeated too often.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopStatus {
    /// Safe to continue repairing.
    Continue { prior_identical_count: usize },
    /// Identical error hash reached or exceeded `max_identical`.
    LoopDetected {
        error_hash: String,
        identical_count: usize,
        prior_attempts: Vec<AttemptLog>,
    },
}

/// Append-only store backed by `<workspace>/.sisu/logs.jsonl`.
#[derive(Debug, Clone)]
pub struct AttemptLogStore {
    path: PathBuf,
}

impl AttemptLogStore {
    /// Creates a store targeting `<workspace>/.sisu/logs.jsonl`.
    pub fn for_workspace(workspace: &Path) -> Self {
        Self {
            path: workspace.join(".sisu/logs.jsonl"),
        }
    }

    /// Returns the underlying `.sisu/logs.jsonl` file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads all logged attempts from `.sisu/logs.jsonl`. Missing file yields an empty vector.
    pub fn load_all(&self) -> Result<Vec<AttemptLog>, StateError> {
        let content = match fs::read_to_string(&self.path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(StateError::Io {
                    path: self.path.clone(),
                    source: err,
                });
            }
        };

        let mut logs = Vec::new();
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry: AttemptLog =
                serde_json::from_str(trimmed).map_err(|err| StateError::InvalidLogLine {
                    path: self.path.clone(),
                    line: idx + 1,
                    message: err.to_string(),
                })?;
            logs.push(entry);
        }
        Ok(logs)
    }

    /// Returns up to `limit` most recent failed (non-resolved) attempts, oldest to newest.
    pub fn recent_failures(&self, limit: usize) -> Result<Vec<AttemptLog>, StateError> {
        let all = self.load_all()?;
        let failed: Vec<AttemptLog> = all
            .into_iter()
            .filter(|entry| entry.outcome != AttemptOutcome::Resolved)
            .collect();
        if failed.len() <= limit {
            Ok(failed)
        } else {
            Ok(failed[failed.len() - limit..].to_vec())
        }
    }

    /// Appends a single attempt log line to `.sisu/logs.jsonl`.
    pub fn append(&self, entry: &AttemptLog) -> Result<(), StateError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|err| StateError::Io {
                path: parent.to_path_buf(),
                source: err,
            })?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|err| StateError::Io {
                path: self.path.clone(),
                source: err,
            })?;
        let line = serde_json::to_string(entry).map_err(|err| StateError::Serialization {
            context: "AttemptLog".into(),
            message: err.to_string(),
        })?;
        writeln!(file, "{line}").map_err(|err| StateError::Io {
            path: self.path.clone(),
            source: err,
        })?;
        Ok(())
    }

    /// Checks whether `error_hash` has occurred at least `max_identical` times among recent
    /// failed attempts since the last `Resolved` entry.
    pub fn detect_loop(
        &self,
        error_hash: &str,
        max_identical: usize,
    ) -> Result<LoopStatus, StateError> {
        let all = self.load_all()?;
        // Only consider attempts since the last successful resolution so old resolved sessions
        // don't falsely trigger loop detection later.
        let since_last_resolved = match all
            .iter()
            .rposition(|e| e.outcome == AttemptOutcome::Resolved)
        {
            Some(pos) => &all[pos + 1..],
            None => &all[..],
        };

        let matching: Vec<AttemptLog> = since_last_resolved
            .iter()
            .filter(|entry| {
                entry.error_hash == error_hash
                    && !matches!(
                        entry.outcome,
                        AttemptOutcome::Resolved | AttemptOutcome::DependencyInstalled
                    )
            })
            .cloned()
            .collect();

        let count = matching.len();
        if max_identical > 0 && count >= max_identical {
            Ok(LoopStatus::LoopDetected {
                error_hash: error_hash.to_string(),
                identical_count: count,
                prior_attempts: matching,
            })
        } else {
            Ok(LoopStatus::Continue {
                prior_identical_count: count,
            })
        }
    }
}

/// Computes a deterministic SHA-256 hex digest for a normalized diagnostic signature.
///
/// Normalizing whitespace and path separators ensures identical compiler/test failures hash
/// identically across repeated runs.
pub fn compute_error_hash(
    file: Option<&str>,
    line: Option<usize>,
    error_code: Option<&str>,
    error_message: &str,
) -> String {
    let norm_file = file
        .unwrap_or("")
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string();
    let norm_code = error_code.unwrap_or("").trim().to_ascii_uppercase();
    let norm_msg = error_message
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    let mut hasher = Sha256::new();
    hasher.update(norm_file.as_bytes());
    hasher.update(b"|");
    hasher.update(line.map(|l| l.to_string()).unwrap_or_default().as_bytes());
    hasher.update(b"|");
    hasher.update(norm_code.as_bytes());
    hasher.update(b"|");
    hasher.update(norm_msg.as_bytes());
    hex::encode(hasher.finalize())
}

/// Returns current UNIX epoch timestamp in milliseconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_identically_and_detects_loops_after_threshold() {
        let tmp = tempfile::tempdir().unwrap();
        let store = AttemptLogStore::for_workspace(tmp.path());

        let h1 = compute_error_hash(
            Some("./src/lib.rs"),
            Some(12),
            Some("E0308"),
            "mismatched   types",
        );
        let h2 = compute_error_hash(
            Some("src/lib.rs"),
            Some(12),
            Some("e0308"),
            "mismatched types",
        );
        assert_eq!(h1, h2);

        assert_eq!(
            store.detect_loop(&h1, 2).unwrap(),
            LoopStatus::Continue {
                prior_identical_count: 0
            }
        );

        let entry = |attempt, outcome| AttemptLog {
            timestamp_ms: now_ms(),
            attempt,
            milestone: Some("M1".into()),
            command: "cargo check".into(),
            file: Some("src/lib.rs".into()),
            line: Some(12),
            error_code: Some("E0308".into()),
            error_message: "mismatched types".into(),
            error_hash: h1.clone(),
            patch_summary: Some("tried casting".into()),
            added_dependencies: vec![],
            outcome,
        };

        store
            .append(&entry(1, AttemptOutcome::VerificationFailed))
            .unwrap();
        assert_eq!(
            store.detect_loop(&h1, 2).unwrap(),
            LoopStatus::Continue {
                prior_identical_count: 1
            }
        );

        store
            .append(&entry(2, AttemptOutcome::VerificationFailed))
            .unwrap();
        assert!(matches!(
            store.detect_loop(&h1, 2).unwrap(),
            LoopStatus::LoopDetected {
                identical_count: 2,
                ..
            }
        ));

        // A Resolved entry resets the active loop window.
        store.append(&entry(3, AttemptOutcome::Resolved)).unwrap();
        assert_eq!(
            store.detect_loop(&h1, 2).unwrap(),
            LoopStatus::Continue {
                prior_identical_count: 0
            }
        );
    }
}
