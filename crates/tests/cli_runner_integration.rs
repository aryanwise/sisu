use std::path::{Path, PathBuf};
use std::process::Command;

use sisu::sisu_search::SisuSearchEngine;
use sisu::sisu_specs::shadow_git::ShadowGit;
use sisu::sisu_specs::workspace_state::{
    MilestoneStatus, load_workspace_spec, load_workspace_state,
};

fn temp_test_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sisu-cli-test-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sisu_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_sisu"))
}

#[test]
fn cli_pack_shard_and_run_pipeline_end_to_end_with_custom_sisu_home_and_verify_cmd() {
    let root = temp_test_dir("run-e2e");
    let custom_home = root.join("custom-sisu-home");
    let extra_shards = root.join("extra-shards");
    let project_dir = root.join("py-project");
    std::fs::create_dir_all(project_dir.join("src")).unwrap();
    std::fs::create_dir_all(project_dir.join("tests")).unwrap();
    std::fs::create_dir_all(project_dir.join(".venv/bin")).unwrap();
    std::fs::write(project_dir.join(".venv/bin/pytest"), "#!/bin/sh\n").unwrap();
    std::fs::write(project_dir.join("src/__init__.py"), "").unwrap();

    // 1. Create a generic JSONL pack and pack it into `.tar.zst` via `sisu pack-shard`.
    let pack_jsonl = root.join("demolib_1_0.jsonl");
    std::fs::write(
        &pack_jsonl,
        concat!(
            r#"{"index_id":"demolib:1.0:base_calc:01","pack_id":"python:demolib:1.0","language":"python","framework":"demolib","version":"1.0","kind":"symbol","topic":"math","symbol":"scale_value","description":"Scale integer values safely.","helper":"Multiply x by factor.","code":"def scale_value(x: int, factor: int) -> int:\n    return x * factor\n","error_tags":["ValueError"],"related_ids":[]}"#,
            "\n",
            r#"{"index_id":"demolib:1.0:clamp_rule:01","pack_id":"python:demolib:1.0","language":"python","framework":"demolib","version":"1.0","kind":"recipe","topic":"math","symbol":"clamp_positive","description":"Clamp negative inputs and enforce positive bounds.","helper":"Raise ValueError if n <= 0.","code":"def clamp_positive(n: int) -> int:\n    if n <= 0:\n        raise ValueError('must be positive')\n    return n\n","error_tags":["ValueError","AssertionError"],"related_ids":["demolib:1.0:base_calc:01"]}"#,
            "\n",
            r#"{"index_id":"demolib:1.0:legacy_calc_gotcha:01","pack_id":"python:demolib:1.0","language":"python","framework":"demolib","version":"1.0","kind":"gotcha","topic":"migration","symbol":"clamp_positive","description":"Legacy helper returned 0 on non-positive values; v1.0 must raise ValueError.","helper":"Raise ValueError when n <= 0 instead of returning 0.","code":"def clamp_positive(n: int) -> int:\n    if n <= 0:\n        raise ValueError('must be positive')\n    return n\n","error_tags":["AssertionError","expected_value_error"],"related_ids":["demolib:1.0:clamp_rule:01"]}"#,
            "\n"
        ),
    )
    .unwrap();

    let packed_archive = extra_shards.join("python_demolib_1_0.tar.zst");
    let pack_out = Command::new(sisu_bin())
        .env("SISU_HOME", &custom_home)
        .args(["pack-shard", "--input"])
        .arg(&pack_jsonl)
        .arg("--output")
        .arg(&packed_archive)
        .output()
        .unwrap();
    assert!(
        pack_out.status.success(),
        "sisu pack-shard failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&pack_out.stdout),
        String::from_utf8_lossy(&pack_out.stderr)
    );
    assert!(packed_archive.is_file());

    // 2. Write a real locked test file that verifies clamp_positive raises ValueError on <= 0.
    std::fs::write(
        project_dir.join("tests/test_clamp.py"),
        concat!(
            "import sys\n",
            "sys.path.insert(0, 'src')\n",
            "import clamp\n",
            "assert clamp.clamp_positive(5) == 5\n",
            "try:\n",
            "    clamp.clamp_positive(0)\n",
            "except ValueError:\n",
            "    pass\n",
            "else:\n",
            "    raise AssertionError('expected_value_error: clamp_positive(0) must raise ValueError')\n"
        ),
    )
    .unwrap();

    // 3. Scripted LLM responses exercising full plan -> build (buggy) -> checker (fail) -> repair (fix) -> judge (approve).
    let plan_resp = r#"{
      "milestones": [
        {
          "id": "m1",
          "title": "Implement clamp_positive",
          "description": "Implement clamp_positive in src/clamp.py",
          "target_files": ["src/clamp.py"],
          "expected_symbols": ["clamp_positive"],
          "shard_index_ids": ["demolib:1.0:clamp_rule:01"]
        }
      ]
    }"#;
    let buggy_build = r#"{"edits":[{"path":"src/clamp.py","content":"def clamp_positive(n: int) -> int:\n    if n <= 0:\n        return 0\n    return n\n"}]}"#;
    let repair_fix = r#"{"edits":[{"path":"src/clamp.py","content":"def clamp_positive(n: int) -> int:\n    if n <= 0:\n        raise ValueError('must be positive')\n    return n\n"}]}"#;
    let judge_approve = r#"{"approved":true,"issues":[],"revision_instructions":null}"#;

    let scripted_llm_path = root.join("scripted_llm.json");
    std::fs::write(
        &scripted_llm_path,
        serde_json::to_string_pretty(&vec![plan_resp, buggy_build, repair_fix]).unwrap(),
    )
    .unwrap();

    let scripted_judge_path = root.join("scripted_judge.json");
    std::fs::write(
        &scripted_judge_path,
        serde_json::to_string_pretty(&vec![judge_approve]).unwrap(),
    )
    .unwrap();

    // 4. Execute `sisu run` against temporary project & custom SISU_HOME (via env var).
    let run_out = Command::new(sisu_bin())
        .env("SISU_HOME", &custom_home)
        .args([
            "run",
            "--project",
            project_dir.to_str().unwrap(),
            "--shards-dir",
            extra_shards.to_str().unwrap(),
            "--language",
            "python",
            "--framework",
            "demolib@1.0",
            "--prompt",
            "implement clamp_positive in src/clamp.py",
            "--verify-cmd",
            "python3 tests/test_clamp.py",
            "--max-retries",
            "2",
            "--judge",
            "--scripted-llm",
            scripted_llm_path.to_str().unwrap(),
            "--scripted-judge-llm",
            scripted_judge_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&run_out.stdout);
    let stderr = String::from_utf8_lossy(&run_out.stderr);
    assert!(
        run_out.status.success(),
        "sisu run failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("python_demolib_1_0"));
    assert!(stdout.contains("All passed    : true"));
    assert!(stdout.contains("repairs: 1"));
    assert!(stdout.contains("judge: approved"));

    // 5. Verify on-disk workspace artifacts, hydrated SQLite DB, state.toml, and shadow.git.
    assert!(custom_home.join("config.toml").is_file());
    let ws_spec = load_workspace_spec(&project_dir).unwrap();
    assert_eq!(ws_spec.shard_id.as_deref(), Some("python_demolib_1_0"));
    assert_eq!(ws_spec.effective_verify_cmds(), vec!["python3 tests/test_clamp.py"]);

    let ws_state = load_workspace_state(&project_dir).unwrap();
    assert_eq!(
        ws_state.milestone("m1").unwrap().status,
        MilestoneStatus::Completed
    );

    let shadow_git = ShadowGit::new(&project_dir);
    assert!(shadow_git.is_clean().unwrap());

    let search = SisuSearchEngine::open_workspace(&project_dir).unwrap();
    assert_eq!(
        search
            .db()
            .get_pack("python_demolib_1_0")
            .unwrap()
            .unwrap()
            .record_count,
        3
    );
    let logs = search
        .db()
        .list_rerank_logs(Some("python_demolib_1_0"), 20)
        .unwrap();
    assert!(logs.iter().any(|l| l.checker_passed == Some(true)));

    // 6. Also verify real local OpenAI-compatible & Ollama provider configuration via CLI flags.
    let compat_out = Command::new(sisu_bin())
        .args([
            "--sisu-home",
            custom_home.to_str().unwrap(),
            "--load",
            project_dir.to_str().unwrap(),
            "--source",
            "local",
            "--provider",
            "openai-compat",
            "--base-url",
            "http://127.0.0.1:11434/v1",
            "--model",
            "qwen2.5-coder:7b",
        ])
        .output()
        .unwrap();
    let compat_stdout = String::from_utf8_lossy(&compat_out.stdout);
    assert!(
        compat_out.status.success(),
        "cli openai-compat config failed:\n{compat_stdout}\n{}",
        String::from_utf8_lossy(&compat_out.stderr)
    );
    assert!(compat_stdout.contains("[rig] Agent initialized and ready for sisu_execution."));

    // 7. Also verify native Groq and authenticated remote OpenAI-compat API config via env vars.
    let groq_out = Command::new(sisu_bin())
        .env("GROQ_API_KEY", "gsk-cli-smoke-1234")
        .args([
            "--sisu-home",
            custom_home.to_str().unwrap(),
            "--load",
            project_dir.to_str().unwrap(),
            "--source",
            "api",
            "--provider",
            "groq",
            "--model",
            "llama-3.3-70b-versatile",
        ])
        .output()
        .unwrap();
    let groq_stdout = String::from_utf8_lossy(&groq_out.stdout);
    assert!(
        groq_out.status.success(),
        "cli groq config failed:\n{groq_stdout}\n{}",
        String::from_utf8_lossy(&groq_out.stderr)
    );
    assert!(groq_stdout.contains("Resolved API key from env:GROQ_API_KEY"));
    assert!(groq_stdout.contains("[rig] Agent initialized and ready for sisu_execution."));

    let remote_compat_out = Command::new(sisu_bin())
        .env("OPENAI_COMPAT_API_KEY", "sk-remote-compat-9999")
        .env("OPENAI_COMPAT_BASE_URL", "https://api.example.test/v1")
        .args([
            "--sisu-home",
            custom_home.to_str().unwrap(),
            "--load",
            project_dir.to_str().unwrap(),
            "--source",
            "api",
            "--provider",
            "openai-compat",
            "--model",
            "custom-coder-32b",
        ])
        .output()
        .unwrap();
    let remote_compat_stdout = String::from_utf8_lossy(&remote_compat_out.stdout);
    assert!(
        remote_compat_out.status.success(),
        "cli remote openai-compat config failed:\n{remote_compat_stdout}\n{}",
        String::from_utf8_lossy(&remote_compat_out.stderr)
    );
    assert!(remote_compat_stdout.contains("Resolved API key from env:OPENAI_COMPAT_API_KEY"));
    assert!(remote_compat_stdout.contains("[rig] Agent initialized and ready for sisu_execution."));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn multi_clause_plan_lookup_on_pydantic_2_14_fixture_surfaces_all_three_requirements() {
    use sisu::sisu_execution::plan::multi_clause_plan_lookup;
    use sisu::sisu_search::SearchFilter;

    let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../data/packs/python/pydantic_2_14.jsonl");
    assert!(
        fixture_path.is_file(),
        "expected fixture at {}",
        fixture_path.display()
    );

    let mut engine = SisuSearchEngine::open_in_memory().unwrap();
    engine.ingest_jsonl_file(&fixture_path).unwrap();

    // Exact 3-clause Scenario A goal from doc/LIVE_QWEN_FEEDBACK.md.
    let goal = concat!(
        "Implement OrderPatch in src/order_patch.py using Pydantic v2.14: ",
        "(1) order_id: int must use wire alias \"orderId\", accept input by either Python field name or wire alias (with wire alias taking precedence if both are provided), and emit \"orderId\" in validation JSON schema when by_alias=True is requested. ",
        "(2) nickname must distinguish an omitted field from an explicit None value: when omitted, it defaults to Pydantic's public missing sentinel (imported directly from pydantic, not experimental modules) and is omitted from model_dump(), whereas nickname=None serializes as {\"nickname\": None}. ",
        "(3) poll_interval: timedelta (default 5 seconds) must enforce that durations are exact multiples of 5 seconds via Pydantic field validation rather than custom validators. ",
        "Do not modify tests/test_patch_api.py."
    );

    let filter = SearchFilter::for_pack("python_pydantic_2_14");
    let (hits, log_ids) = multi_clause_plan_lookup(goal, &filter, &engine, 6).unwrap();
    assert_eq!(hits.len(), 6);
    assert_eq!(log_ids.len(), 4);

    let ids: Vec<&str> = hits.iter().map(|h| h.index_id.as_str()).collect();
    assert!(
        ids.contains(&"pydantic:2.14:timedelta_multiple_of:01"),
        "duration recipe must surface in top-6 hits; got: {ids:?}"
    );
    assert!(
        ids.contains(&"pydantic:2.14:missing_sentinel:01"),
        "MISSING sentinel record must surface in top-6 hits; got: {ids:?}"
    );
    assert!(
        ids.contains(&"pydantic:2.14:validate_by_name_and_alias:01"),
        "alias precedence recipe must surface in top-6 hits; got: {ids:?}"
    );
    assert!(
        ids.contains(&"pydantic:2.14:validation_schema_by_alias:01"),
        "validation JSON schema by_alias recipe must surface in top-6 hits; got: {ids:?}"
    );
}
