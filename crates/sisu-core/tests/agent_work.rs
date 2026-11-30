use std::io::{self, Write};

use sisu_core::agent::{AgentConfig, AgentEvent, LlmRuntime, ModelConfig, RigRuntime};
use tokio::sync::mpsc;

#[test]
fn runtime_initializes_with_ollama_models() {
    let config = AgentConfig {
        planner: ModelConfig::for_planner("ollama/qwen2.5-coder:7b"),
        coder: ModelConfig::for_coder("ollama/qwen2.5-coder:7b"),
    };

    let (tx, _rx) = mpsc::unbounded_channel();
    let runtime = RigRuntime::new(config, Some(tx));
    assert!(
        runtime.is_ok(),
        "RigRuntime failed to initialize: {:?}",
        runtime.err()
    );
}

#[tokio::test]
#[ignore = "requires local Ollama running with qwen2.5-coder:7b"]
async fn live_plan_streams_and_parses_with_ollama() {
    let mut planner_cfg = ModelConfig::for_planner("ollama/qwen2.5-coder:7b");
    planner_cfg.context_window = Some(8192);
    planner_cfg.timeout_secs = 120;

    let config = AgentConfig {
        planner: planner_cfg,
        coder: ModelConfig::for_coder("ollama/qwen2.5-coder:7b"),
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let runtime = RigRuntime::new(config, Some(tx)).expect("failed to build RigRuntime");

    // Print live tokens and status events as they stream from Ollama
    let printer = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            match event {
                AgentEvent::Status(msg) => println!("\n[STATUS] {msg}"),
                AgentEvent::Token(tok) => {
                    print!("{tok}");
                    let _ = io::stdout().flush();
                }
                AgentEvent::Retry { attempt, reason } => {
                    println!("\n[RETRY {attempt}] {reason}");
                }
                AgentEvent::Usage(u) => {
                    println!(
                        "\n[USAGE] prompt_tokens={}, completion_tokens={}",
                        u.prompt_tokens, u.completion_tokens
                    );
                }
            }
        }
    });

    let res = runtime
        .plan("Build a minimal Rust CLI todo app using clap and serde_json")
        .await
        .expect("plan() failed");

    drop(runtime); // Closes tx so the printer task exits cleanly
    let _ = printer.await;

    println!("\nParsed Plan: {:#?}", res.data);
    assert!(
        !res.data.milestones.is_empty(),
        "expected at least one milestone"
    );
    assert!(res.attempts >= 1);
}
