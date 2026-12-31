# ast-trim

AST-aware context compressor for LLM token budgets.

ast-trim parses a repository with `tree-sitter`, builds an import/symbol
dependency graph with `petgraph`, and compresses code to fit an exact LLM
token budget (`--max-tokens`) by keeping target implementations intact and
collapsing dependencies to signatures + docstrings. It ships both a CLI and a
stdio Model Context Protocol (MCP) server.

## Status

Milestones T1–T5 are implemented:

- T1: Cargo project, `src/error.rs`, `src/walker.rs`, `src/tokenizer.rs`, `clap` CLI skeleton.
- T2: `src/parser/` with `tree-sitter` for Rust, Python, TypeScript, TSX (full body vs. signature + docstring extraction).
- T3: `src/graph.rs` (`petgraph` import resolution & centrality ranking) and `src/budget.rs` (strict `--max-tokens` pruning) + `proptest` invariants.
- T4: `src/mcp.rs` (stdio MCP server exposing `compress_repo`) + CLI output formats (Markdown / XML / Raw).
- T5: `benches/compress_bench.rs` (`criterion`), `.github/workflows/ci.yml`, and this benchmark-backed README.

## Features

- **Multi-threaded `.gitignore`-aware repo walking** (`ignore` + `rayon`), configurable extra glob ignores (`--ignore`), follow-symlinks and max-file-size controls.
- **Fast token counting** via `tiktoken-rs` (`cl100k_base`, GPT-4 class encoding), single and batched.
- **Tree-sitter parsing** for Rust (`.rs`), Python (`.py`), TypeScript (`.ts`) and TSX (`.tsx`), extracting declarations with signatures, bodies, and docstrings. Full mode returns source byte-for-byte; signature modes collapse bodies.
- **Dependency graph** (`petgraph`) with import resolution and deterministic PageRank-style relevance ranking to targets.
- **Token-budget compression** (`prune_to_budget` / `prune_with_counter`) — greedy selection by priority with exact whole-output counting, so the rendered result never exceeds `--max-tokens`.
- **Output formats**: Markdown (fence longer than any content backtick run), XML 1.0 (escaped), Raw.
- **CLI**: `compress`, `mcp`, `analyze`, `languages` subcommands (clap).
- **MCP server** (stdio transport): exposes the `compress_repo` tool via JSON-RPC 2.0; `deny_unknown_fields` rejects typos in config.
- **Zero `unwrap`/`expect` in production code** (`src/`); typed errors via `thiserror` (`AstTrimError`).

> Supported languages: the walker detects Rust, Python, TypeScript, TSX, JavaScript and JSX. The parser currently handles Rust, Python, TypeScript and TSX; JavaScript/JSX are detected but return `UnsupportedLanguage` when parsed.

## Installation

From source (Rust 1.88+, edition 2024):

```bash
git clone https://github.com/rizwan-shariff/ast-trim.git
cd ast-trim
cargo build --release
```

The binary is `target/release/ast-trim.exe` (Windows) or `target/release/ast-trim` (Unix). Add `target/release` to `PATH`, or `cargo install --path .`.

## CLI usage

```bash
# Compress the current repo to an 8000-token Markdown context (default)
ast-trim

# Custom repo, budget, targets, strategy, output
ast-trim -r /path/to/repo -t 4000 -T src/main.rs -T src/lib.rs \
  --strategy signature-with-docstrings --format markdown -o context.md

# XML output
ast-trim --format xml -o context.xml

# Per-file token counts
ast-trim analyze --tokens

# Dependency graph (DOT) — placeholder output until graph rendering is wired
ast-trim analyze --dot

# List supported languages
ast-trim languages

# Start the stdio MCP server
ast-trim mcp
```

Common flags:

| Flag | Default | Meaning |
|------|---------|---------|
| `-r, --repo` | `.` | Repository root |
| `-t, --max-tokens` | `8000` | Output token budget |
| `-T, --target` | (none) | Files kept fully (repeatable) |
| `-s, --strategy` | `signature-with-docstrings` | `signature-only`, `signature-with-docstrings`, `minimal` |
| `-f, --format` | `markdown` | `markdown`, `xml`, `raw` |
| `-o, --output` | stdout | Write output file |
| `--ignore` | (none) | Extra glob ignore pattern (repeatable) |
| `--follow-links` | false | Follow symlinks |
| `--max-file-size` | `10485760` (10 MiB) | Skip files larger than this |
| `-v, --verbose` | false | Debug logging |

## MCP server usage

Start the server on stdio:

```bash
ast-trim mcp           # server name "ast-trim"
ast-trim mcp --name my-server
```

It exposes one tool, `compress_repo`, over JSON-RPC 2.0. Config fields use kebab-case in JSON and unknown fields are rejected:

```json
{
  "repo": "/path/to/repo",
  "max-tokens": 4000,
  "target": ["src/main.rs"],
  "strategy": "signature-with-docstrings",
  "format": "markdown",
  "ignore": ["*.test.rs"],
  "follow-links": false,
  "max-file-size": 10485760
}
```

The tool returns a `CompressRepoResult`:

```json
{
  "output": "...compressed context...",
  "token_count": 3840,
  "files_processed": 7,
  "targets_full": 1,
  "dependencies_compressed": 2,
  "budget_respected": true
}
```

`targets_full` and `dependencies_compressed` reflect files **actually included after pruning**, not merely considered.

## Verification

Run the full CI-equivalent checks locally:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo check --all-targets
cargo test --all-targets
cargo bench --no-run      # benchmark compile gate
```

CI (`.github/workflows/ci.yml`) runs the same gates using the stable toolchain with `clippy` and `rustfmt` components, plus a cargo cache keyed on `Cargo.lock`:

- **Pushes** run on `main` and `feat/*`, `fix/*`, `chore/*` branches.
- **Pull requests** run only when targeting `main`.

## Benchmarks

`benches/compress_bench.rs` uses `criterion` to benchmark the walker, tokenizer, tree-sitter parser, dependency graph, budget pruner, and the full end-to-end compression pipeline on a small synthetic multi-language fixture (7 files: Rust, Python, TypeScript, TSX). Throughput is reported where a meaningful input size exists (files walked, bytes tokenized, graph nodes, budget items).

### Methodology

- Toolchain: `stable-x86_64-pc-windows-gnu`, Rust 1.101.0, Cargo `bench` profile (`lto`, `codegen-units = 1`, `opt-level = 3`; same release-like settings).
- Harness: criterion 0.5 with `harness = false` (criterion provides its own `main`).
- Defaults: 3 s warm-up, 5 s measurement, 100 samples, 95% confidence, 100_000 resamples; each timing reports a criterion point estimate (center) with lower/upper confidence bounds — do not treat the center as a median unless criterion reports it as such.
- Fixture: a temporary 7-file repository (990 bytes of source total, 81–220 bytes per file; `.gitignore` excluded) walked once per `compress` bench; numbers are **microbenchmarks on a small synthetic fixture**, not measurements of large real repositories. Do not extrapolate to production repo sizes.
- Each criterion invocation recompiles nothing; results below come from a single `cargo bench` run on this machine. Your results will vary by CPU, background load, and disk.

### Results

**Repository walker** (7 files, `.gitignore`-aware, parallel)

| Bench | Estimate | Throughput |
|-------|----------|------------|
| `walker/walk_repo` | 4.30 ms | 1.63 K elem/s |

**Tokenizer** (`cl100k_base`, 990 bytes batched across 7 fixture files / 131 bytes single for `FIXTURE_RS`)

| Bench | Estimate | Throughput |
|-------|--------|------------|
| `tokenizer/count_tokens_batch` | 178.6 µs | 5.29 MiB/s |
| `tokenizer/count_tokens_single` | 35.8 µs | 3.49 MiB/s |
| `tokenizer/estimate_tokens` | 4.0 ns | 230 GiB/s (heuristic) |

**Tree-sitter parser & rendering** (fixture files 81–220 bytes source each; `.gitignore` excluded)

| Bench | Estimate parse | render full | render sig+doc | render sig-only |
|-------|-------------|-------------|----------------|-----------------|
| `parser/rust` | 3.11 ms | 1.13 µs | 40.5 µs | 48.4 µs |
| `parser/python` | 1.91 ms | 59.2 ns | 69.5 µs | 67.9 µs |
| `parser/typescript` | 7.53 ms | 60.7 ns | 46.7 µs | 46.5 µs |
| `parser/tsx` | 7.76 ms | 58.9 ns | 139.1 µs | 147.3 µs |

**Dependency graph** (`petgraph`, cyclic import chain `m0 → … → mN → m0`)

| Bench | `from_files` | `rank` | `reachable` |
|-------|-------------|--------|-------------|
| `graph/50` | 677 µs | 16.6 µs | 7.20 µs |
| `graph/200` | 1.98 ms | 66.3 µs | 30.9 µs |
| `graph/1000` | 11.4 ms | 249 µs | 183 µs |

**Token-budget pruner** (`prune_to_budget`, 4096-token budget)

| Bench | Estimate | Throughput |
|-------|--------|------------|
| `budget/50/prune_to_budget` | 19.2 ms | 2.61 K elem/s |
| `budget/500/prune_to_budget` | 2.25 s | 222 elem/s |

Note: `budget/500` is slow because `prune_with_counter` re-renders the whole candidate output for every tentative selection (O(n²) in item count). This is an inherent characteristic of the current whole-output counting design, not a benchmark artifact; timing scales with candidate-set size at a fixed 4096-token budget — 50 items take ~19 ms (tens of ms), while 500 items take ~2.25 s.

**End-to-end compression** (walk → parse → graph → budget → render, 7-file fixture, 8000-token budget, target `src/main.rs`)

Criterion IDs: `compress/run_compression_markdown_signaturewithdocstrings`, `compress/run_compression_xml_signatureonly`, `compress/run_compression_raw_minimal`.

| Bench | Estimate | Throughput |
|-------|----------|------------|
| `compress/run_compression_markdown_signaturewithdocstrings` | 40.5 ms | 173 elem/s |
| `compress/run_compression_xml_signatureonly` | 36.9 ms | 190 elem/s |
| `compress/run_compression_raw_minimal` | 36.0 ms | 194 elem/s |

All three formats respect the token budget (`budget_respected = true`). XML/Raw are slightly faster than Markdown because Markdown computes a content-aware backtick fence.

## License

MIT OR Apache-2.0
