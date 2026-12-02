# Token-Budgeted Packer (`crates/sisu-core/src/packer/`)

The `packer` module assembles compact, XML-tagged `RepairPacket` payloads (`<milestone>`, `<error>`, `<broken_code>`, `<knowledge>`, `<previous_attempts>`) with strict deterministic token-budget priority trimming. Keeping repair prompts small and high-signal prevents context rot on local 7B coding models such as `qwen2.5-coder:7b`.

This module is **intentionally decoupled** from `SisuEngine` and `LlmRuntime`: it accepts plain `PackerInput` structs so future components like `sisu-mcp` can call `PacketBuilder::new(budget).build(&input)` directly.

## Architecture & Data Flow

```text
state::ActiveMilestone    ─┐
runner::Diagnostic        ─┤
knowledge::ExtractedKnowledge ──► PackerInput ──► PacketBuilder::build(&input)
state::AttemptLog (recent) ─┘                         │
(or direct JSON input from sisu-mcp)                  ▼
                                         Strict Priority Trimming Loop
                                         (drop order when over max_tokens):
                                           5. <previous_attempts> (oldest dropped first)
                                           4. <knowledge> (docs dropped before signatures, tail dropped first)
                                           3. <milestone> (sub-bullets dropped before headline)
                                           2. <broken_code> (imports dropped before code slice)
                                           1. <error> (verbose excerpt trimmed before error headline)
                                                      │
                                                      ▼
                                         RepairPacket { xml, estimated_tokens, section_tokens, trimmed_sections }
                                                      │
                                                      ▼
                                         agent::LlmRuntime::repair(&RepairPrompt)
```

> **XML Note**: Code inside `<broken_code>` is preserved verbatim (no `&lt;`/`&gt;` HTML escaping of generics or JSX) so small coding models can emit exact `original_snippet` strings; only accidental literal closing tags (`</broken_code>`) are neutralized.

## File Breakdown & Public API

| File | Public Structs / Enums | Public Functions | Responsibility |
| --- | --- | --- | --- |
| `mod.rs` | `PacketBuilder`, `PacketBudget`, `PackerInput`, `RepairPacket`, `SectionTokens`, `KnowledgeEntry`, `AttemptSummary` | `PacketBuilder::new`, `PacketBuilder::build`, `PackerInput::from_pipeline`, `estimate_tokens` | Pure, stateless XML repair-packet builder with token estimation and deterministic priority trimming. |
