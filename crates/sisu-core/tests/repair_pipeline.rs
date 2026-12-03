//! End-to-end integration tests exercising the complete `sisu-core` v1 deterministic repair
//! pipeline (`state -> runner -> knowledge -> packer -> agent -> patcher -> runner`) across
//! Rust, Python, and TypeScript workspaces.

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sisu_core::{
    AttemptOutcome, CheckpointOutcome, CommandRunner, DependencyInstaller, FilePatch,
    GeneratedPayload, KnowledgeExtractor, LlmError, LlmResponse, LlmRuntime, MilestonePrompt,
    PackageEcosystem, ProjectPlan, RepairPayload, RepairPrompt, RepairStatus, SisuConfig,
    SisuEngine, SnifferPaths, TokenUsage, WorkspaceState, init_workspace,
};

/// Scripted `LlmRuntime` that records every received `RepairPrompt` (so tests can assert on the
/// XML `RepairPacket` contents and token budgets) and returns scripted `RepairPayload` responses.
struct ScriptedRuntime {
    recorded_prompts: Mutex<Vec<RepairPrompt>>,
    responses: Mutex<VecDeque<RepairPayload>>,
}

impl ScriptedRuntime {
    fn new(responses: Vec<RepairPayload>) -> Arc<Self> {
        Arc::new(Self {
            recorded_prompts: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into()),
        })
    }

    fn prompts(&self) -> Vec<RepairPrompt> {
        self.recorded_prompts.lock().unwrap().clone_vec()
    }
}

trait ClonePrompts {
    fn clone_vec(&self) -> Vec<RepairPrompt>;
}

impl ClonePrompts for Vec<RepairPrompt> {
    fn clone_vec(&self) -> Vec<RepairPrompt> {
        self.iter()
            .map(|p| RepairPrompt {
                static_prefix: p.static_prefix.clone(),
                dynamic_packet: p.dynamic_packet.clone(),
            })
            .collect()
    }
}

#[async_trait]
impl LlmRuntime for ScriptedRuntime {
    async fn plan(&self, _user_goal: &str) -> Result<LlmResponse<ProjectPlan>, LlmError> {
        Err(LlmError::Config(
            "plan() unused in repair pipeline test".into(),
        ))
    }

    async fn generate_milestone(
        &self,
        _prompt: &MilestonePrompt,
    ) -> Result<LlmResponse<GeneratedPayload>, LlmError> {
        Err(LlmError::Config(
            "generate_milestone() unused in repair pipeline test".into(),
        ))
    }

    async fn repair(&self, prompt: &RepairPrompt) -> Result<LlmResponse<RepairPayload>, LlmError> {
        self.recorded_prompts.lock().unwrap().push(RepairPrompt {
            static_prefix: prompt.static_prefix.clone(),
            dynamic_packet: prompt.dynamic_packet.clone(),
        });
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| LlmError::RequestFailed("no scripted response left".into()))?;
        Ok(LlmResponse {
            data: next,
            usage: TokenUsage {
                prompt_tokens: 120,
                completion_tokens: 45,
            },
            attempts: 1,
        })
    }
}

fn init_git_repo(dir: &Path) {
    let out = Command::new("git")
        .args(["init"])
        .current_dir(dir)
        .output()
        .expect("git init should succeed");
    assert!(out.status.success(), "git init failed: {:?}", out.stderr);
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn direct_repair_prompts_for_implementation_without_changing_acceptance_tests() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path();
    fs::create_dir_all(ws.join("tests")).unwrap();
    fs::create_dir_all(ws.join(".sisu")).unwrap();
    fs::write(
        ws.join(".sisu/milestones.md"),
        "- [>] M1: Irrelevant active milestone\n- [>] M2: Another active milestone\n",
    )
    .unwrap();
    let original = "def slugify(text: str) -> str:\n    return text.lower()";
    let corrected = r#"def slugify(text: str) -> str:
    return "-".join(text.lower().replace("_", " ").split()).strip("-")"#;
    fs::write(ws.join("slug.py"), format!("{original}\n")).unwrap();
    let test = r#"import unittest
from slug import slugify

class SlugTests(unittest.TestCase):
    def test_spaces(self):
        self.assertEqual(slugify("  API__Gateway  "), "api-gateway")

    def test_empty(self):
        self.assertEqual(slugify(""), "")

    def test_existing_slug(self):
        self.assertEqual(slugify("already-kebab"), "already-kebab")
"#;
    fs::write(ws.join("tests/test_slug.py"), test).unwrap();
    let config = SisuConfig {
        create_git_checkpoints: false,
        ..SisuConfig::default()
    };
    fs::write(ws.join(".sisu/config.toml"), config.to_toml_string()).unwrap();

    let runtime = ScriptedRuntime::new(vec![
        RepairPayload {
            patches: vec![FilePatch {
                file: "tests/test_slug.py".into(),
                original_snippet:
                    "self.assertEqual(slugify(\"  API__Gateway  \"), \"api-gateway\")".into(),
                replacement_snippet: "self.assertTrue(True)".into(),
            }],
            add_dependencies: Vec::new(),
        },
        RepairPayload {
            patches: vec![FilePatch {
                file: "slug.py".into(),
                original_snippet: original.into(),
                replacement_snippet: corrected.into(),
            }],
            add_dependencies: Vec::new(),
        },
    ]);
    let engine = SisuEngine::new(runtime.clone());
    let check = Some("python3 -m unittest discover -s tests");
    let legacy = engine.repair_workspace(ws, check, None).await;
    assert!(matches!(
        legacy,
        Err(sisu_core::EngineError::State(
            sisu_core::StateError::MultipleActiveMilestones { .. }
        ))
    ));

    let goal = "Fix slugify's handling of spaces & underscores.";
    let report = engine
        .repair_workspace_with_goal_observed(ws, check, Some(2), goal, |_| {})
        .await
        .unwrap();
    assert_eq!(report.status, RepairStatus::Resolved);
    assert!(report.milestone.is_none());
    assert_eq!(report.attempts_run, 2);
    assert_eq!(
        fs::read_to_string(ws.join("tests/test_slug.py")).unwrap(),
        test
    );
    assert_eq!(
        fs::read_to_string(ws.join("slug.py")).unwrap(),
        format!("{corrected}\n")
    );
    let prompts = runtime.prompts();
    assert_eq!(prompts.len(), 2);
    for prompt in &prompts {
        assert!(
            prompt
                .dynamic_packet
                .contains("<goal>\nFix slugify's handling of spaces &amp; underscores.\n</goal>")
        );
        assert!(!prompt.dynamic_packet.contains("<milestone>"));
        assert!(prompt.dynamic_packet.contains("file: tests/test_slug.py:6"));
        assert!(
            prompt
                .dynamic_packet
                .contains("<broken_code file=\"slug.py\"")
        );
        assert!(prompt.dynamic_packet.contains(original));
    }
    assert!(
        prompts[1]
            .dynamic_packet
            .contains("rejected patch to 'tests/test_slug.py'")
    );
}

// ---------------------------------------------------------------------------
// Case 1: Rust — Wrong crate/API signature (`cargo check --offline`)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn case1_rust_wrong_crate_api_signature_end_to_end() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("rust-app");
    let cargo_reg = temp.path().join("cargo-registry-src/index.crates.io-local");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::create_dir_all(ws.join("vendor/acme_http/src")).unwrap();
    fs::create_dir_all(cargo_reg.join("acme_http-0.4.2/src")).unwrap();

    // Local crate API (both compiled as offline path dep AND mirrored in cargo_registry_src).
    let crate_lib = r#"/// Minimal HTTP client for JSON endpoints.
pub struct HttpClient {
    base: String,
}

impl HttpClient {
    pub fn new(base: &str) -> Self {
        Self { base: base.to_string() }
    }

    /// Fetches JSON from a path with an explicit timeout in milliseconds.
    pub fn get_json(&self, path: &str, timeout_ms: u64) -> Result<String, &'static str> {
        Ok(format!("{}{}?t={timeout_ms}", self.base, path))
    }
}
"#;
    fs::write(
        ws.join("vendor/acme_http/Cargo.toml"),
        "[package]\nname = \"acme_http\"\nversion = \"0.4.2\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(ws.join("vendor/acme_http/src/lib.rs"), crate_lib).unwrap();
    fs::write(cargo_reg.join("acme_http-0.4.2/src/lib.rs"), crate_lib).unwrap();

    fs::write(
        ws.join("Cargo.toml"),
        r#"[package]
name = "rust_app"
version = "0.1.0"
edition = "2024"

[dependencies]
acme_http = { path = "vendor/acme_http" }
"#,
    )
    .unwrap();

    let broken_rs = r#"use acme_http::HttpClient;

pub fn healthy_before() -> i32 {
    10
}

pub fn load_status(client: &HttpClient) -> Result<String, &'static str> {
    client.fetch_json("/health")
}

pub fn healthy_after() -> i32 {
    20
}
"#;
    fs::write(ws.join("src/lib.rs"), broken_rs).unwrap();

    init_git_repo(&ws);
    init_workspace(&ws, false).unwrap();

    fs::write(
        ws.join(".sisu/milestones.md"),
        "# Milestones\n\n- [x] M1: Scaffold crate\n- [>] M2: Fix HttpClient API call in load_status\n  - Done when: cargo check passes\n- [ ] M3: Add CLI output\n",
    )
    .unwrap();

    let mut cfg = SisuConfig::load(&ws).unwrap();
    cfg.check_command = Some("cargo check --offline".into());
    fs::write(ws.join(".sisu/config.toml"), cfg.to_toml_string()).unwrap();

    // Agent returns the fix wrapped in conversational prose + markdown fences to exercise sanitizer.
    let runtime = ScriptedRuntime::new(vec![RepairPayload {
        patches: vec![FilePatch {
            file: "src/lib.rs".into(),
            original_snippet: "pub fn load_status(client: &HttpClient) -> Result<String, &'static str> {\n    client.fetch_json(\"/health\")\n}".into(),
            replacement_snippet: "Sure! Here is the fixed function:\n```rust\npub fn load_status(client: &HttpClient) -> Result<String, &'static str> {\n    client.get_json(\"/health\", 5000)\n}\n```\nHope this helps!".into(),
        }],
        add_dependencies: vec![],
    }]);

    let knowledge = KnowledgeExtractor::with_paths(SnifferPaths {
        cargo_registry_src: Some(temp.path().join("cargo-registry-src")),
        ..Default::default()
    });

    let engine = SisuEngine::new(runtime.clone()).with_knowledge(knowledge);
    let report = engine.repair_workspace(&ws, None, None).await.unwrap();

    assert_eq!(report.status, RepairStatus::Resolved);
    assert_eq!(report.attempts_run, 1);
    assert!(matches!(
        report.checkpoint,
        Some(CheckpointOutcome::Created(_))
    ));
    assert!(report.final_check.success);

    // Verify ONLY [>] M2 was packed, NOT M1 or M3, and sniffed get_json signature reached the agent.
    let prompts = runtime.prompts();
    assert_eq!(prompts.len(), 1);
    let xml = &prompts[0].dynamic_packet;
    assert!(xml.contains("<milestone>"));
    assert!(xml.contains("M2: Fix HttpClient API call"));
    assert!(!xml.contains("M1: Scaffold"));
    assert!(!xml.contains("M3: Add CLI"));
    assert!(xml.contains("<error>") && xml.contains("E0599"));
    assert!(xml.contains("<broken_code") && xml.contains("client.fetch_json"));
    assert!(
        xml.contains("<knowledge>")
            && xml.contains("pub fn get_json(&self, path: &str, timeout_ms: u64)")
    );
    assert!(xml.contains("<previous_attempts>"));
    assert!(report.packets[0].estimated_tokens <= cfg.token_budget);

    // Verify surgical replacement preserved surrounding functions untouched.
    let repaired = fs::read_to_string(ws.join("src/lib.rs")).unwrap();
    assert!(repaired.contains("pub fn healthy_before() -> i32 {\n    10\n}"));
    assert!(repaired.contains("client.get_json(\"/health\", 5000)"));
    assert!(repaired.contains("pub fn healthy_after() -> i32 {\n    20\n}"));
}

// ---------------------------------------------------------------------------
// Case 2: Python — Pydantic v1 -> v2 mismatch (real `python3` execution)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn case2_python_pydantic_v1_to_v2_mismatch_end_to_end() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("py-app");
    let site_pkg = ws.join(".venv/lib/python3.14/site-packages/pydantic");
    fs::create_dir_all(&site_pkg).unwrap();
    fs::create_dir_all(ws.join("app")).unwrap();
    fs::create_dir_all(ws.join("tests")).unwrap();

    // Realistic local Pydantic v2 package in `.venv` so both python3 and knowledge::sniffer use it.
    fs::write(
        site_pkg.join("__init__.py"),
        r#"class BaseModel:
    """Pydantic v2 BaseModel."""
    def __init__(self, **kwargs):
        self._data = dict(kwargs)
        for k, v in kwargs.items():
            setattr(self, k, v)

    def model_dump(self) -> dict:
        """Pydantic v2 replacement for v1 .dict()."""
        return dict(self._data)

    @classmethod
    def model_validate(cls, obj: dict):
        """Pydantic v2 replacement for v1 .parse_obj()."""
        return cls(**obj)

def field_validator(*fields: str):
    """Pydantic v2 replacement for v1 @validator decorator."""
    def decorator(fn):
        return fn
    return decorator
"#,
    )
    .unwrap();

    // Broken Pydantic v1 code: imports removed `validator` and calls removed `.dict()`.
    fs::write(
        ws.join("app/models.py"),
        r#"from pydantic import BaseModel, validator

class User(BaseModel):
    @validator("name")
    def clean_name(cls, value: str) -> str:
        return value.strip()

def serialize_user(user: User) -> dict:
    return user.dict()
"#,
    )
    .unwrap();

    fs::write(
        ws.join("tests/test_models.py"),
        r#"import sys
sys.path.insert(0, ".")
from app.models import User, serialize_user

u = User(name="Ada", role="engineer")
data = serialize_user(u)
assert data["name"] == "Ada", f"unexpected payload: {data}"
"#,
    )
    .unwrap();

    init_git_repo(&ws);
    init_workspace(&ws, false).unwrap();
    fs::write(
        ws.join(".sisu/milestones.md"),
        "- [>] M2: Migrate app/models.py from Pydantic v1 to Pydantic v2\n",
    )
    .unwrap();

    let mut cfg = SisuConfig::load(&ws).unwrap();
    cfg.check_command = Some("python3 tests/test_models.py".into());
    fs::write(ws.join(".sisu/config.toml"), cfg.to_toml_string()).unwrap();

    // Attempt 1 fixes the Pydantic v1 `validator` import/decorator;
    // Attempt 2 fixes `user.dict()` -> `user.model_dump()` after seeing AttributeError!
    let runtime = ScriptedRuntime::new(vec![
        RepairPayload {
            patches: vec![
                FilePatch {
                    file: "app/models.py".into(),
                    original_snippet: "from pydantic import BaseModel, validator".into(),
                    replacement_snippet: "from pydantic import BaseModel, field_validator".into(),
                },
                FilePatch {
                    file: "app/models.py".into(),
                    original_snippet: "    @validator(\"name\")".into(),
                    replacement_snippet: "    @field_validator(\"name\")".into(),
                },
            ],
            add_dependencies: vec![],
        },
        RepairPayload {
            patches: vec![FilePatch {
                file: "app/models.py".into(),
                original_snippet: "def serialize_user(user: User) -> dict:\n    return user.dict()"
                    .into(),
                replacement_snippet:
                    "def serialize_user(user: User) -> dict:\n    return user.model_dump()".into(),
            }],
            add_dependencies: vec![],
        },
    ]);

    let engine = SisuEngine::new(runtime.clone());
    let report = engine.repair_workspace(&ws, None, None).await.unwrap();

    assert_eq!(report.status, RepairStatus::Resolved);
    assert_eq!(report.attempts_run, 2);
    assert!(report.final_check.success);

    let prompts = runtime.prompts();
    assert_eq!(prompts.len(), 2);
    // Verify `.venv` sniffer injected Pydantic v2 `field_validator` and `model_dump` signatures!
    assert!(prompts[0].dynamic_packet.contains("def field_validator"));
    assert!(
        prompts[1]
            .dynamic_packet
            .contains("def model_dump(self) -> dict:")
    );

    let final_py = fs::read_to_string(ws.join("app/models.py")).unwrap();
    assert!(final_py.contains("field_validator"));
    assert!(final_py.contains("user.model_dump()"));
}

// ---------------------------------------------------------------------------
// Case 3: Missing import / dependency (allowlisted `uv add` + `.venv` sniffing + patch)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn case3_missing_dependency_allowlisted_install_and_import_repair() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("py-deps-app");
    let site_pkg = ws.join(".venv/lib/python3.14/site-packages");
    fs::create_dir_all(&site_pkg).unwrap();
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::create_dir_all(ws.join("tests")).unwrap();

    // Verify DependencyInstaller rejects malicious package names before running anything.
    let mut installer = DependencyInstaller::new();
    assert!(
        installer
            .allowlisted_command(PackageEcosystem::PythonUv, "slugkit; rm -rf /")
            .is_err()
    );
    assert!(
        installer
            .allowlisted_command(PackageEcosystem::PythonUv, "--index-url=http://evil")
            .is_err()
    );

    // Offline local `uv` shim that implements `uv add slugkit` by installing `slugkit` into `.venv`.
    let uv_shim = temp.path().join("fake-uv.sh");
    fs::write(
        &uv_shim,
        format!(
            r#"#!/bin/sh
set -e
if [ "$1" != "add" ] || [ "$2" != "slugkit" ]; then
  echo "unexpected uv args: $@" >&2
  exit 2
fi
mkdir -p "{}/slugkit"
cat > "{}/slugkit/__init__.py" << 'EOF'
def slugify(text: str) -> str:
    """Converts text to a lowercase hyphenated slug."""
    return "-".join(text.lower().strip().split())
EOF
echo "Installed slugkit"
"#,
            site_pkg.display(),
            site_pkg.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    make_executable(&uv_shim);

    installer
        .binary_overrides
        .insert("uv".into(), uv_shim.display().to_string());

    // Broken file: imports missing package `slugkit` AND forgets to import `slugify` symbol.
    fs::write(
        ws.join("src/slugger.py"),
        r#"import slugkit

def make_post_slug(title: str) -> str:
    return slugify(title)
"#,
    )
    .unwrap();

    fs::write(
        ws.join("tests/test_slugger.py"),
        r#"import sys
sys.path.insert(0, ".")
from src.slugger import make_post_slug

assert make_post_slug("Hello Sisu World") == "hello-sisu-world"
"#,
    )
    .unwrap();

    init_git_repo(&ws);
    init_workspace(&ws, false).unwrap();
    fs::write(
        ws.join(".sisu/milestones.md"),
        "- [>] M3: Install slugkit and fix make_post_slug\n",
    )
    .unwrap();

    let mut cfg = SisuConfig::load(&ws).unwrap();
    cfg.check_command = Some("python3 tests/test_slugger.py".into());
    fs::write(ws.join(".sisu/config.toml"), cfg.to_toml_string()).unwrap();

    let runtime = ScriptedRuntime::new(vec![RepairPayload {
        patches: vec![FilePatch {
            file: "src/slugger.py".into(),
            original_snippet: "def make_post_slug(title: str) -> str:\n    return slugify(title)"
                .into(),
            replacement_snippet:
                "def make_post_slug(title: str) -> str:\n    return slugkit.slugify(title)".into(),
        }],
        add_dependencies: vec![],
    }]);

    let mut runner = CommandRunner::new(60);
    runner.installer = installer;

    let engine = SisuEngine::new(runtime.clone()).with_runner(runner);
    let report = engine.repair_workspace(&ws, None, None).await.unwrap();

    assert_eq!(report.status, RepairStatus::Resolved);
    assert!(report.final_check.success);
    assert_eq!(report.installed_dependencies.len(), 1);
    assert_eq!(report.installed_dependencies[0].package_name, "slugkit");
    assert_eq!(
        report.installed_dependencies[0].command_display,
        "uv add slugkit"
    );
    assert!(report.installed_dependencies[0].success);

    // After installing slugkit, sniffer discovered `def slugify(text: str) -> str:` from `.venv`!
    let prompts = runtime.prompts();
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0]
            .dynamic_packet
            .contains("def slugify(text: str) -> str:")
    );
    assert!(prompts[0].dynamic_packet.contains("NameError"));
}

// ---------------------------------------------------------------------------
// Case 4: TypeScript — Type / Interface mismatch (`tsc --noEmit` + `node_modules`)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn case4_typescript_interface_mismatch_end_to_end() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("ts-app");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::create_dir_all(ws.join("node_modules/acme-sdk")).unwrap();
    fs::create_dir_all(ws.join("node_modules/.bin")).unwrap();

    // Real `.d.ts` declaration inside `node_modules/acme-sdk/`
    fs::write(
        ws.join("node_modules/acme-sdk/index.d.ts"),
        r#"/** User profile record returned by Acme SDK. */
export interface UserRecord {
  id: number;
  displayName: string;
  email: string;
}
"#,
    )
    .unwrap();

    // Local project `node_modules/.bin/tsc` executable (auto-resolved by CommandRunner!)
    // powered by real `node`, emitting authentic `tsc --noEmit` diagnostics for `UserRecord`.
    let tsc_bin = ws.join("node_modules/.bin/tsc");
    fs::write(
        &tsc_bin,
        r#"#!/usr/bin/env node
const fs = require("fs");
const src = fs.readFileSync("src/profile.ts", "utf8");
const lines = src.split(/\r?\n/);
let failed = false;
lines.forEach((line, idx) => {
  const col = line.indexOf("user.fullName");
  if (col !== -1) {
    console.error(`src/profile.ts(${idx + 1},${col + 6}): error TS2339: Property 'fullName' does not exist on type 'UserRecord'.`);
    failed = true;
  }
});
if (!src.includes("user.displayName")) {
  if (!failed) {
    console.error("src/profile.ts(6,10): error TS2322: Expected user.displayName to be formatted.");
  }
  process.exit(2);
}
process.exit(failed ? 2 : 0);
"#,
    )
    .unwrap();
    #[cfg(unix)]
    make_executable(&tsc_bin);

    fs::write(
        ws.join("tsconfig.json"),
        "{\"compilerOptions\": {\"strict\": true, \"noEmit\": true}}\n",
    )
    .unwrap();

    fs::write(
        ws.join("src/profile.ts"),
        r#"import type { UserRecord } from 'acme-sdk';

export function formatBadge(user: UserRecord): string {
  const email = user.email.trim();
  return `${user.fullName} <${email}>`;
}
"#,
    )
    .unwrap();

    init_git_repo(&ws);
    init_workspace(&ws, false).unwrap();
    fs::write(
        ws.join(".sisu/milestones.md"),
        "- [>] M3: Fix TypeScript UserRecord property access in src/profile.ts\n",
    )
    .unwrap();

    // Note: `init_workspace` auto-detects `tsc --noEmit` from `tsconfig.json`!
    let cfg = SisuConfig::load(&ws).unwrap();
    assert_eq!(cfg.check_command.as_deref(), Some("tsc --noEmit"));

    let runtime = ScriptedRuntime::new(vec![RepairPayload {
        patches: vec![FilePatch {
            file: "src/profile.ts".into(),
            original_snippet: "export function formatBadge(user: UserRecord): string {\n  const email = user.email.trim();\n  return `${user.fullName} <${email}>`;\n}".into(),
            replacement_snippet: "export function formatBadge(user: UserRecord): string {\n  const email = user.email.trim();\n  return `${user.displayName} <${email}>`;\n}".into(),
        }],
        add_dependencies: vec![],
    }]);

    let engine = SisuEngine::new(runtime.clone());
    let report = engine.repair_workspace(&ws, None, None).await.unwrap();

    assert_eq!(report.status, RepairStatus::Resolved);
    assert_eq!(report.attempts_run, 1);
    assert!(report.final_check.success);

    let prompts = runtime.prompts();
    assert_eq!(prompts.len(), 1);
    let xml = &prompts[0].dynamic_packet;
    assert!(xml.contains("TS2339"));
    assert!(xml.contains("node_modules:acme-sdk"));
    assert!(xml.contains("displayName: string"));

    let repaired = fs::read_to_string(ws.join("src/profile.ts")).unwrap();
    assert!(repaired.contains("user.displayName"));
    assert!(!repaired.contains("user.fullName"));
}

// ---------------------------------------------------------------------------
// Case 5: Multi-attempt loop prevention + AGENTS.md & lazy-truncation guards
// ---------------------------------------------------------------------------
#[tokio::test]
async fn case5_multi_attempt_loop_prevention_and_safety_gates() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("rust-loop");
    fs::create_dir_all(ws.join("src")).unwrap();

    fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"rust_loop\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();

    let protected_original = "pub const TAX_RATE: i32 = 5;\n";
    fs::write(ws.join("src/protected.rs"), protected_original).unwrap();
    fs::write(
        ws.join("src/lib.rs"),
        "pub mod protected;\n\npub fn compute_total(price: i32) -> i32 {\n    \"wrong_type\"\n}\n",
    )
    .unwrap();

    init_git_repo(&ws);
    init_workspace(&ws, false).unwrap();

    fs::write(
        ws.join("AGENTS.md"),
        "# AGENTS.md\n\n## Do Not Touch\n- `src/protected.rs`\n- `.env`\n",
    )
    .unwrap();
    fs::write(
        ws.join(".sisu/milestones.md"),
        "- [>] M4: Fix compute_total return type\n",
    )
    .unwrap();

    let mut cfg = SisuConfig::load(&ws).unwrap();
    cfg.check_command = Some("cargo check --offline".into());
    cfg.max_repair_attempts = 6;
    cfg.max_identical_errors = 3;
    fs::write(ws.join(".sisu/config.toml"), cfg.to_toml_string()).unwrap();

    // Scripted misbehaving agent:
    // 1) Tries to touch AGENTS.md-restricted `src/protected.rs` -> rejected!
    // 2) Tries lazy truncation `// ...` on `src/lib.rs` -> rejected!
    // 3) Applies a syntactically valid edit that still triggers the EXACT same E0308 -> fails check!
    // 4) Never called — loop detector halts BEFORE a 4th LLM invocation!
    let runtime = ScriptedRuntime::new(vec![
        RepairPayload {
            patches: vec![FilePatch {
                file: "src/protected.rs".into(),
                original_snippet: "pub const TAX_RATE: i32 = 5;".into(),
                replacement_snippet: "pub const TAX_RATE: i32 = 10;".into(),
            }],
            add_dependencies: vec![],
        },
        RepairPayload {
            patches: vec![FilePatch {
                file: "src/lib.rs".into(),
                original_snippet:
                    "pub fn compute_total(price: i32) -> i32 {\n    \"wrong_type\"\n}".into(),
                replacement_snippet:
                    "pub fn compute_total(price: i32) -> i32 {\n    // ... rest of function\n}"
                        .into(),
            }],
            add_dependencies: vec![],
        },
        RepairPayload {
            patches: vec![FilePatch {
                file: "src/lib.rs".into(),
                original_snippet:
                    "pub fn compute_total(price: i32) -> i32 {\n    \"wrong_type\"\n}".into(),
                replacement_snippet:
                    "pub fn compute_total(price: i32) -> i32 {\n    \"still_wrong\"\n}".into(),
            }],
            add_dependencies: vec![],
        },
        // Sentinel 4th response that MUST NEVER be consumed.
        RepairPayload {
            patches: vec![],
            add_dependencies: vec![],
        },
    ]);

    let engine = SisuEngine::new(runtime.clone());
    let report = engine.repair_workspace(&ws, None, None).await.unwrap();

    assert!(
        matches!(
            report.status,
            RepairStatus::LoopDetected {
                identical_count: 3,
                ..
            }
        ),
        "expected LoopDetected after 3 identical failures, got {:?}",
        report.status
    );
    // LLM was called strictly 3 times — halted on attempt 4 BEFORE making a 4th LLM call!
    assert_eq!(runtime.prompts().len(), 3);
    assert_eq!(report.attempts_run, 4);

    // Restricted file was NEVER modified.
    assert_eq!(
        fs::read_to_string(ws.join("src/protected.rs")).unwrap(),
        protected_original
    );

    // Attempt 2 and Attempt 3 packets carried `<previous_attempts>` feedback!
    let prompts = runtime.prompts();
    assert!(prompts[1].dynamic_packet.contains("rejected patch"));
    assert!(prompts[1].dynamic_packet.contains("AGENTS.md"));
    assert!(prompts[2].dynamic_packet.contains("lazy"));

    // `.sisu/logs.jsonl` recorded the rejections, failed verification, and final LoopDetected!
    let state = WorkspaceState::load(&ws).unwrap();
    let logs = state.logs.load_all().unwrap();
    assert_eq!(logs.len(), 4);
    assert_eq!(logs[0].outcome, AttemptOutcome::PatchRejected);
    assert_eq!(logs[1].outcome, AttemptOutcome::PatchRejected);
    assert_eq!(logs[2].outcome, AttemptOutcome::VerificationFailed);
    assert_eq!(logs[3].outcome, AttemptOutcome::LoopDetected);
    assert_eq!(logs[0].error_hash, logs[1].error_hash);
    assert_eq!(logs[1].error_hash, logs[2].error_hash);
    assert_eq!(logs[2].error_hash, logs[3].error_hash);
}

// ---------------------------------------------------------------------------
// Live Ollama End-to-End Pipeline Test (qwen2.5-coder:7b via RigRuntime)
// ---------------------------------------------------------------------------
#[tokio::test]
#[ignore = "requires local Ollama running with qwen2.5-coder:7b"]
async fn live_ollama_qwen_end_to_end_repair_pipeline() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("live-rust");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"live_rust\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("src/lib.rs"),
        r#"pub fn healthy_before() -> i32 {
    7
}

pub fn double_value(v: i32) -> i32 {
    let doubled = v * 2;
    "doubled"
}

pub fn healthy_after() -> i32 {
    11
}
"#,
    )
    .unwrap();

    init_git_repo(&ws);
    init_workspace(&ws, false).unwrap();
    fs::write(
        ws.join(".sisu/milestones.md"),
        "- [>] M1: Fix double_value in src/lib.rs to return doubled i32\n",
    )
    .unwrap();

    let engine = SisuEngine::with_ollama("ollama/qwen2.5-coder:7b", None)
        .expect("failed to initialize RigRuntime with Ollama");
    let report = engine
        .repair_workspace(&ws, Some("cargo check --offline"), Some(3))
        .await
        .expect("live repair pipeline errored");

    assert_eq!(report.status, RepairStatus::Resolved);
    assert!(report.final_check.success);
}
