# ast-trim

AST-aware context compressor for LLM token budgets.

## Current Status: T1 Scaffolding Complete

**T1 (this milestone):** Repository walking with `.gitignore` support, token counting via `tiktoken-rs`, CLI scaffolding with clap.

**NOT YET IMPLEMENTED (T2-T4):**
- Tree-sitter parsing (Rust, Python, TypeScript/JavaScript) - *T2*
- Dependency graph construction with petgraph - *T3*
- Token-budget compression (signatures + docstrings) - *T3*
- MCP server (stdio transport) - *T4*
- Benchmarks, CI, full documentation - *T5*

## Overview (Target Architecture)

ast-trim will parse a repository with tree-sitter, build an import/symbol dependency graph with petgraph, and compress code to fit an exact LLM token budget (`--max-tokens`) by keeping target implementations intact and collapsing dependencies to signatures + docstrings.

## Installation

```bash
cargo install ast-trim
```

## Usage (T1 Scaffolding)

```bash
# Walk repository, count tokens, show summary (T1 placeholder output)
ast-trim

# Specify repository, token budget, and target files
ast-trim -r /path/to/repo -t 4000 --target src/main.rs --target src/lib.rs

# Use different output format
ast-trim --format xml -o context.xml

# Analyze repository (token counts per file)
ast-trim analyze --tokens

# List supported languages
ast-trim languages

# Start MCP server (stdio transport) - NOT YET IMPLEMENTED
ast-trim mcp
```

## Implemented Features (T1)

- **Multi-threaded repo walking** - Respects `.gitignore`, configurable glob ignores via `--ignore`
- **Fast token counting** - Uses `tiktoken-rs` (cl100k_base/GPT-4 encoding)
- **Parallel processing** - Uses `rayon` for high-throughput file processing
- **Error handling** - Typed errors with `thiserror`, no `unwrap`/`expect` in production code
- **CLI scaffolding** - Full clap-based CLI with subcommands

## Planned Features (T2-T5)

- **Multi-language parsing** - Rust, Python, TypeScript/JavaScript via tree-sitter (T2)
- **Dependency graphs** - Import/symbol resolution with petgraph (T3)
- **Token-budget compression** - Greedy/knapsack pruning to exact token limits (T3)
- **MCP server** - Stdio transport for LLM integration (T4)
- **Multiple output formats** - Markdown, XML, Raw (T4)
- **Benchmarks & CI** - Criterion benchmarks, GitHub Actions (T5)

## License

MIT OR Apache-2.0