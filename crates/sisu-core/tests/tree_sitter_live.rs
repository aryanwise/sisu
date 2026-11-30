use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};
use sisu_core::agent::{
    AgentConfig, AgentEvent, LlmRuntime, ModelConfig, RepairPrompt, RigRuntime,
};
use sisu_core::repair::tree_sitter::{SliceKind, apply_patch, slice_at_line};
use tokio::sync::mpsc;

const MODEL: &str = "ollama/qwen2.5-coder:7b";
const FIXTURE_FILE: &str = "fixture.rs";
const SOURCE: &str = r#"pub fn healthy_before() -> i32 {
    7
}

pub const fn double(value: i32) -> i32 {
    let doubled = value * 2;
    "doubled"
}

pub fn healthy_after() -> i32 {
    11
}

const _: () = {
    assert!(double(21) == 42);
    assert!(double(-2) == -4);
};
"#;

fn compile(path: &Path, output_dir: &Path) -> Output {
    Command::new("rustc")
        .args([
            "--edition=2024",
            "--crate-type=lib",
            "--emit=metadata",
            "--error-format=json",
        ])
        .arg("--out-dir")
        .arg(output_dir)
        .arg(path)
        .output()
        .expect("[FAIL] could not run rustc on the fixture")
}

#[tokio::test]
#[ignore = "requires local Ollama running with qwen2.5-coder:7b and rustc on PATH"]
async fn live_qwen_repairs_only_the_broken_scope() {
    let temp = tempfile::tempdir().expect("[FAIL] could not create fixture directory");
    let path = temp.path().join(FIXTURE_FILE);
    fs::write(&path, SOURCE).expect("[FAIL] could not write broken fixture");

    let before = compile(&path, temp.path());
    assert!(!before.status.success(), "[FAIL] broken fixture compiled");
    let stderr = String::from_utf8_lossy(&before.stderr);
    let diagnostic = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|diag| diag["code"]["code"] == "E0308")
        .unwrap_or_else(|| panic!("[FAIL] expected rustc error E0308\n{stderr}"));
    let primary_span = diagnostic["spans"]
        .as_array()
        .and_then(|spans| spans.iter().find(|span| span["is_primary"] == true))
        .expect("[FAIL] compiler diagnostic lacked a primary span");
    let error_line = primary_span["line_start"]
        .as_u64()
        .expect("[FAIL] primary span lacked a line number") as usize;
    assert_eq!(error_line, 7, "[FAIL] expected E0308 on line 7");

    let slice = slice_at_line(&path, SOURCE, error_line).expect("[FAIL] could not slice fixture");
    assert_eq!(slice.kind, SliceKind::EnclosingScope, "[FAIL] scope kind");
    assert_eq!(
        (slice.start_line, slice.end_line),
        (5, 8),
        "[FAIL] scope bounds"
    );
    println!("[PASS] Tree-sitter selected the enclosing function on lines 5–8");
    for (index, text) in SOURCE.lines().enumerate() {
        let line = index + 1;
        let status = if line == error_line {
            "FAIL rustc E0308 (expected)"
        } else if (slice.start_line..=slice.end_line).contains(&line) {
            "SLICED"
        } else {
            "KEEP"
        };
        println!("[{status}] line {line:>2} | {text}");
    }

    let mut coder = ModelConfig::for_coder(MODEL);
    coder.temperature = Some(0.0);
    coder.context_window = Some(4096);
    coder.max_output_tokens = Some(512);
    coder.timeout_secs = 180;
    let config = AgentConfig {
        planner: ModelConfig::for_planner(MODEL),
        coder,
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let runtime =
        RigRuntime::new(config, Some(tx)).expect("[FAIL] could not initialize RigRuntime");
    let printer = tokio::spawn(async move {
        let mut chunks = 0;
        while let Some(event) = rx.recv().await {
            match event {
                AgentEvent::Status(message) => println!("[OLLAMA] {message}"),
                AgentEvent::Token(token) => {
                    chunks += 1;
                    print!("{token}");
                    io::stdout()
                        .flush()
                        .expect("could not flush streamed token");
                }
                AgentEvent::Retry { attempt, reason } => println!("\n[RETRY {attempt}] {reason}"),
                AgentEvent::Usage(usage) => println!(
                    "\n[USAGE] {} prompt tokens, {} completion tokens",
                    usage.prompt_tokens, usage.completion_tokens,
                ),
            }
        }
        chunks
    });

    let response = runtime
        .repair(&RepairPrompt {
            static_prefix: "Return one patch for the given file. Copy the supplied original_snippet JSON string verbatim and replace the complete function. Keep the signature and make the function return twice its input.".into(),
            dynamic_packet: json!({
                "file": FIXTURE_FILE,
                "error_line": error_line,
                "compiler_error": diagnostic["message"],
                "compiler_label": primary_span["label"],
                "original_snippet": slice.text,
            }).to_string(),
        })
        .await;
    drop(runtime);
    let chunks = printer.await.expect("[FAIL] stream printer task failed");
    let response = response.unwrap_or_else(|err| {
        panic!("[FAIL] {MODEL} repair request failed. Check that local Ollama is serving the model.\n{err}")
    });
    assert!(chunks > 0, "[FAIL] Ollama emitted no streamed text");
    assert_eq!(response.data.patches.len(), 1, "[FAIL] expected one patch");
    assert!(
        response.data.add_dependencies.is_empty(),
        "[FAIL] unexpected dependencies"
    );
    let patch = &response.data.patches[0];
    assert_eq!(
        patch.file, FIXTURE_FILE,
        "[FAIL] patch targeted a different file"
    );
    assert_eq!(
        patch.original_snippet, slice.text,
        "[FAIL] patch source differs from slice"
    );
    assert_ne!(
        patch.replacement_snippet, slice.text,
        "[FAIL] patch made no changes"
    );
    println!("[PASS] Ollama streamed {chunks} chunks and returned a patch for the exact slice");

    apply_patch(&path, SOURCE, &slice, &patch.replacement_snippet)
        .expect("[FAIL] could not apply the model patch");
    let repaired = fs::read_to_string(&path).expect("[FAIL] could not read the patched fixture");
    let before_scope = &SOURCE[..slice.byte_range.start];
    let after_scope = &SOURCE[slice.byte_range.end..];
    assert_eq!(
        repaired,
        format!("{before_scope}{}{after_scope}", patch.replacement_snippet),
        "[FAIL] file differs from the expected scoped replacement",
    );
    println!("[PASS] Patch preserved every byte outside the selected scope");

    let after = compile(&path, temp.path());
    for (index, line) in repaired.lines().enumerate() {
        println!("[REPAIRED] line {:>2} | {line}", index + 1);
    }
    assert!(
        after.status.success(),
        "[FAIL] rustc rejected the patched fixture\n{}",
        String::from_utf8_lossy(&after.stderr),
    );
    println!("[PASS] rustc accepted the repaired file and its compile-time behavior assertions");
}
