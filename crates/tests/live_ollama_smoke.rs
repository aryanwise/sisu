use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rig::providers::ollama::OllamaConfig;

/// Probe whether a local Ollama daemon is reachable through the exact `rig`
/// HTTP transport used by `sisu run`, returning `(base_url, chosen_model)` if
/// reachable with at least one pulled model.
///
/// Returns `Err(reason)` when Ollama is not running, unreachable, or blocked
/// by an environment proxy/sandbox so the smoke test skips gracefully.
async fn detect_local_ollama() -> Result<(String, String), String> {
    let raw_host = std::env::var("OLLAMA_API_BASE_URL")
        .or_else(|_| std::env::var("OLLAMA_HOST"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://localhost:11434".to_owned());

    let base_url = if raw_host.starts_with("http://") || raw_host.starts_with("https://") {
        raw_host.trim_end_matches('/').to_owned()
    } else {
        format!("http://{}", raw_host.trim_end_matches('/'))
    };

    let client = OllamaConfig::new().with_base_url(&base_url).client();
    let list_res = tokio::time::timeout(Duration::from_secs(3), client.list_models())
        .await
        .map_err(|_| format!("timed out connecting to Ollama at {base_url}"))?
        .map_err(|err| format!("Ollama unreachable via rig HTTP client at {base_url}: {err}"))?;

    let models: Vec<String> = list_res.iter().map(|m| m.id.clone()).collect();

    if models.is_empty() {
        return Err(format!("Ollama at {base_url} has zero pulled models"));
    }

    if let Ok(explicit) = std::env::var("SISU_LIVE_OLLAMA_MODEL") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Ok((base_url, trimmed.to_owned()));
        }
    }

    // Prefer an installed Qwen coder model, then any Qwen model, then the first pulled model.
    let chosen = models
        .iter()
        .find(|m| {
            let l = m.to_ascii_lowercase();
            l.contains("qwen") && l.contains("coder")
        })
        .or_else(|| {
            models
                .iter()
                .find(|m| m.to_ascii_lowercase().contains("qwen"))
        })
        .or_else(|| models.first())
        .expect("non-empty models list")
        .clone();

    Ok((base_url, chosen))
}

fn temp_live_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sisu-live-ollama-smoke-{}-{}",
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

/// Optional live smoke test exercising the real `sisu run` CLI with a live local
/// Ollama/Qwen model (using `--source local --provider ollama` or `openai-compat`).
///
/// Skips gracefully when Ollama is not running, has no models pulled, or is
/// unreachable via the active environment's HTTP transport/proxy.
#[tokio::test]
async fn live_ollama_qwen_smoke_test_skips_gracefully_when_unavailable() {
    let (base_url, model_name) = match detect_local_ollama().await {
        Ok(found) => found,
        Err(reason) => {
            eprintln!("[live-ollama-smoke] SKIPPED: {reason}");
            return;
        }
    };

    eprintln!(
        "[live-ollama-smoke] Running live CLI execution against Ollama @ {base_url} with model '{model_name}'"
    );

    let root = temp_live_dir();
    let custom_home = root.join("sisu-home");
    let shards_dir = root.join("shards");
    let project_dir = root.join("live-py-app");
    std::fs::create_dir_all(project_dir.join("src")).unwrap();
    std::fs::create_dir_all(project_dir.join("tests")).unwrap();
    std::fs::create_dir_all(project_dir.join(".venv/bin")).unwrap();
    std::fs::write(project_dir.join(".venv/bin/pytest"), "#!/bin/sh\n").unwrap();
    std::fs::write(project_dir.join("src/__init__.py"), "").unwrap();

    // Locked test verifying exact symbol name & behavior (including edge case so repair triggers if missed).
    std::fs::write(
        project_dir.join("tests/test_math_ops.py"),
        concat!(
            "import sys\n",
            "sys.path.insert(0, 'src')\n",
            "from math_ops import safe_divide\n",
            "assert safe_divide(10, 2) == 5.0\n",
            "try:\n",
            "    safe_divide(10, 0)\n",
            "except ValueError:\n",
            "    pass\n",
            "else:\n",
            "    raise AssertionError('safe_divide must raise ValueError when denominator is 0')\n",
        ),
    )
    .unwrap();

    let pack_jsonl = root.join("mathkit_1_0.jsonl");
    std::fs::write(
        &pack_jsonl,
        r#"{"index_id":"mathkit:1.0:safe_divide:01","pack_id":"python_mathkit_1_0","language":"python","framework":"mathkit","version":"1.0","kind":"recipe","topic":"arithmetic","symbol":"safe_divide","description":"Divide two numbers and raise ValueError on zero denominator.","helper":"Check b == 0 and raise ValueError before returning a / b.","code":"def safe_divide(a: float, b: float) -> float:\n    if b == 0:\n        raise ValueError('division by zero')\n    return a / b\n","error_tags":["ZeroDivisionError","ValueError","AssertionError"],"related_ids":[]}"#,
    )
    .unwrap();

    let sisu_bin = Path::new(env!("CARGO_BIN_EXE_sisu"));
    let pack_status = Command::new(sisu_bin)
        .env("SISU_HOME", &custom_home)
        .args(["pack-shard", "--input"])
        .arg(&pack_jsonl)
        .arg("--output")
        .arg(shards_dir.join("python_mathkit_1_0.tar.zst"))
        .output()
        .unwrap();
    assert!(pack_status.status.success());

    let provider = std::env::var("SISU_LIVE_OLLAMA_PROVIDER")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "ollama".to_owned());
    let effective_base_url = if provider == "openai-compat" && !base_url.ends_with("/v1") {
        format!("{base_url}/v1")
    } else {
        base_url.clone()
    };

    let run_out = Command::new(sisu_bin)
        .env("SISU_HOME", &custom_home)
        .args([
            "run",
            "--project",
            project_dir.to_str().unwrap(),
            "--shards-dir",
            shards_dir.to_str().unwrap(),
            "--language",
            "python",
            "--framework",
            "mathkit@1.0",
            "--source",
            "local",
            "--provider",
            &provider,
            "--base-url",
            &effective_base_url,
            "--model",
            &model_name,
            "--temperature",
            "0.0",
            "--prompt",
            "Create a single milestone implementing function `safe_divide(a: float, b: float) -> float` in target file `src/math_ops.py` that returns `a / b` and raises `ValueError` if `b == 0`.",
            "--verify-cmd",
            "python3 tests/test_math_ops.py",
            "--max-milestones",
            "2",
            "--max-retries",
            "3",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&run_out.stdout);
    let stderr = String::from_utf8_lossy(&run_out.stderr);
    eprintln!("[live-ollama-smoke] stdout:\n{stdout}");
    if !stderr.trim().is_empty() {
        eprintln!("[live-ollama-smoke] stderr:\n{stderr}");
    }

    assert!(
        run_out.status.success(),
        "live Ollama smoke test failed (model={model_name}, provider={provider}, url={effective_base_url})"
    );
    assert!(stdout.contains("All passed    : true"));

    let _ = std::fs::remove_dir_all(&root);
}
