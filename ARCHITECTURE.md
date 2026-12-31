# ast-trim Architecture & Task Board

## Core Objective
Build a fast, multi-threaded Rust CLI and stdio MCP server that parses a repository with `tree-sitter`, builds an import/symbol dependency graph with `petgraph`, and compresses code to fit an exact LLM token budget (`--max-tokens`) by keeping target implementations intact and collapsing dependencies to signatures + docstrings.

## Module Layout
- `src/main.rs` — Entry point, CLI dispatch (`clap`), and MCP server mode.
- `src/error.rs` — Centralized `AstTrimError` enum (`thiserror`).
- `src/walker.rs` — `.gitignore`-aware parallel repo walker (`ignore` + `rayon`).
- `src/tokenizer.rs` — Fast token counting (`tiktoken-rs`).
- `src/parser/mod.rs` — Language trait + `tree-sitter` dispatcher (Rust, Python, TypeScript).
- `src/parser/{rust,python,typescript}.rs` — S-expression queries for signature-only vs. full-body extraction.
- `src/graph.rs` — `petgraph` dependency/import graph and relevance scoring.
- `src/budget.rs` — Greedy/knapsack token-budget pruning engine.
- `src/mcp.rs` — Stdio Model Context Protocol server (`rmcp`).
- `benches/compress_bench.rs` — `criterion` throughput & latency benchmarks.

## Automated Task Queue (Execute Strictly in Order)
- [x] **T1 (nemotron-builder):** Initialize Cargo project, `Cargo.toml`, `src/error.rs`, `src/walker.rs`, `src/tokenizer.rs`, and `clap` CLI skeleton.
- [x] **T2 (deepseek-core):** Implement `src/parser/` with `tree-sitter` for Rust, Python, and TypeScript (full body vs. signature + docstring extraction) + unit tests.
- [x] **T3 (deepseek-core):** Implement `src/graph.rs` (`petgraph` import resolution & centrality ranking) and `src/budget.rs` (strict `--max-tokens` pruning) + `proptest` invariants.
- [x] **T4 (nemotron-builder):** Implement `src/mcp.rs` (stdio MCP server exposing `compress_repo` tool) and wire end-to-end CLI output formats (Markdown / XML).
- [ ] **T5 (nemotron-builder):** Add `benches/compress_bench.rs` (`criterion`), GitHub Actions CI (`.github/workflows/ci.yml`), and a benchmark-backed `README.md`.