//! Criterion benchmarks for the ast-trim compression pipeline.
//!
//! Benchmarks cover the walker, tokenizer, tree-sitter parser, dependency
//! graph, token-budget pruner, and the full end-to-end compression pipeline.
//! Throughput is reported where a meaningful input size exists (files walked,
//! bytes tokenized, graph nodes, budget items).
//!
//! Run with: `cargo bench`
//!
//! Numbers are environment-dependent. See README.md for the measurement
//! methodology and results.

use ast_trim::budget::{BudgetItem, prune_to_budget};
use ast_trim::graph::{DependencyGraph, GraphFile};
use ast_trim::mcp::{CompressionStrategy, OutputFormat, run_compression};
use ast_trim::parser::{CompressionMode, parse_source};
use ast_trim::tokenizer::{count_tokens, count_tokens_batch, estimate_tokens, init_tokenizer};
use ast_trim::walker::{Language, WalkConfig, walk_repo};
use criterion::{BatchSize, Criterion, Throughput, black_box, criterion_group, criterion_main};
use std::path::Path;
use std::path::PathBuf;
use tempfile::tempdir;

/// Multi-language fixture source used by the parser and end-to-end benches.
const FIXTURE_RS: &str = r#"mod utils;
mod lib;

use crate::utils::helper;

fn main() {
    let x = helper(21, 21);
    println!("{x}");
    lib::add(1, 2);
}
"#;

const FIXTURE_LIB_RS: &str = r#"pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

pub fn mul(a: i32, b: i32) -> i32 {
    a * b
}
"#;

const FIXUTILS_RS: &str = r#"pub fn helper(a: i32, b: i32) -> i32 {
    let mut total = 0;
    for i in a..=b {
        total += i;
    }
    total
}
"#;

const FIXTURE_PY: &str = r#"from package.core import run
import utils as helpers


def main() -> None:
    value = helpers.compute(21, 21)
    print(value)
    run()


if __name__ == "__main__":
    main()
"#;

const FIXTURE_PY_CORE: &str = r#"def run() -> None:
    """Execute the core routine."""
    print("core running")
"#;

const FIXTURE_TS: &str = r#"import { Component } from "./component";

export function greet(name: string): string {
    return `Hello, ${name}`;
}

const app = new Component();
app.mount();
"#;

const FIXTURE_TSX: &str = r#"import * as React from "react";

export interface Props {
    title: string;
}

export class Component extends React.Component<Props> {
    render(): React.ReactNode {
        return <h1>{this.props.title}</h1>;
    }
}
"#;

/// Build a temporary multi-language repository and return its root path.
///
/// The temp directory is kept alive for the lifetime of the returned
/// `TempDir`, which the caller must hold across the benchmark run.
fn fixture_repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().expect("failed to create benchmark fixture directory");
    let root = dir.path().to_path_buf();

    // Initialize git so the ignore crate honors `.gitignore`; harmless if git
    // is unavailable — the walker still reads `.gitignore` files directly.
    let _ = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .output();

    std::fs::write(root.join(".gitignore"), "target/\n*.log\n")
        .expect("failed to write fixture .gitignore");

    std::fs::create_dir_all(root.join("src")).expect("failed to create fixture src dir");
    std::fs::create_dir_all(root.join("package")).expect("failed to create fixture package dir");

    std::fs::write(root.join("src/main.rs"), FIXTURE_RS).expect("write fixture");
    std::fs::write(root.join("src/lib.rs"), FIXTURE_LIB_RS).expect("write fixture");
    std::fs::write(root.join("src/utils.rs"), FIXUTILS_RS).expect("write fixture");
    std::fs::write(root.join("app.py"), FIXTURE_PY).expect("write fixture");
    std::fs::write(root.join("package/core.py"), FIXTURE_PY_CORE).expect("write fixture");
    std::fs::write(root.join("src/index.ts"), FIXTURE_TS).expect("write fixture");
    std::fs::write(root.join("src/component.tsx"), FIXTURE_TSX).expect("write fixture");

    (dir, root)
}

/// Benchmark the `.gitignore`-aware parallel repository walker.
fn bench_walker(c: &mut Criterion) {
    let (_dir, root) = fixture_repo();
    let config = WalkConfig {
        root: root.clone(),
        ..Default::default()
    };

    // Prime the count once (also validates the fixture) outside the measured loop.
    let file_count = walk_repo(config.clone())
        .expect("fixture walk should succeed")
        .len() as u64;

    let mut group = c.benchmark_group("walker");
    group.throughput(Throughput::Elements(file_count));
    group.bench_function("walk_repo", |b| {
        b.iter(|| {
            let result = walk_repo(config.clone());
            black_box(result.expect("walk should succeed").len())
        })
    });
    group.finish();
}

/// Benchmark the cl100k_base tokenizer (single, batched, and heuristic paths).
fn bench_tokenizer(c: &mut Criterion) {
    init_tokenizer().expect("tokenizer should initialize");

    let texts: Vec<String> = vec![
        FIXTURE_RS.to_owned(),
        FIXTURE_LIB_RS.to_owned(),
        FIXUTILS_RS.to_owned(),
        FIXTURE_PY.to_owned(),
        FIXTURE_PY_CORE.to_owned(),
        FIXTURE_TS.to_owned(),
        FIXTURE_TSX.to_owned(),
    ];
    let slices: Vec<&str> = texts.iter().map(String::as_str).collect();
    let total_bytes: u64 = texts.iter().map(|t| t.len() as u64).sum();

    let mut group = c.benchmark_group("tokenizer");

    group.throughput(Throughput::Bytes(total_bytes));
    group.bench_function("count_tokens_batch", |b| {
        b.iter(|| {
            let counts = count_tokens_batch(&slices).expect("batch tokenize should succeed");
            black_box(counts.len())
        })
    });

    let single_bytes: u64 = FIXTURE_RS.len() as u64;
    group.throughput(Throughput::Bytes(single_bytes));
    group.bench_function("count_tokens_single", |b| {
        b.iter(|| {
            let count = count_tokens(FIXTURE_RS).expect("single tokenize should succeed");
            black_box(count)
        })
    });

    group.throughput(Throughput::Bytes(total_bytes));
    group.bench_function("estimate_tokens", |b| {
        b.iter(|| {
            let total: usize = slices.iter().map(|t| estimate_tokens(t)).sum();
            black_box(total)
        })
    });

    group.finish();
}

/// Benchmark tree-sitter parsing and AST-aware rendering per language.
fn bench_parser(c: &mut Criterion) {
    let cases = [
        ("rust", Language::Rust, FIXTURE_RS),
        ("python", Language::Python, FIXTURE_PY),
        ("typescript", Language::TypeScript, FIXTURE_TS),
        ("tsx", Language::TSX, FIXTURE_TSX),
    ];

    for (name, language, source) in cases {
        let bytes = source.len() as u64;
        let mut group = c.benchmark_group(format!("parser/{name}"));

        group.throughput(Throughput::Bytes(bytes));
        group.bench_function("parse_source", |b| {
            b.iter(|| {
                let parsed = parse_source(language, source).expect("parse should succeed");
                black_box(parsed.items.len())
            })
        });

        // Parse once so render operates on a warmed fixture; rendering is the
        // measured portion here (re-parse happens inside `render` for
        // signature modes per the `ParsedFile` contract).
        let parsed = parse_source(language, source).expect("parse should succeed");

        group.throughput(Throughput::Bytes(bytes));
        group.bench_function("render_full", |b| {
            b.iter(|| {
                let rendered = parsed.render(CompressionMode::Full).expect("full render");
                black_box(rendered.len())
            })
        });

        group.throughput(Throughput::Bytes(bytes));
        group.bench_function("render_signature_with_docstrings", |b| {
            b.iter(|| {
                let rendered = parsed
                    .render(CompressionMode::SignatureWithDocstrings)
                    .expect("signature render");
                black_box(rendered.len())
            })
        });

        group.throughput(Throughput::Bytes(bytes));
        group.bench_function("render_signature_only", |b| {
            b.iter(|| {
                let rendered = parsed
                    .render(CompressionMode::SignatureOnly)
                    .expect("signature render");
                black_box(rendered.len())
            })
        });

        group.finish();
    }
}

/// Benchmark petgraph dependency-graph construction and PageRank ranking.
fn bench_graph(c: &mut Criterion) {
    for size in [50usize, 200usize, 1000usize] {
        // Cyclic import chain: m0 -> m1 -> ... -> mN-1 -> m0.
        let files: Vec<GraphFile> = (0..size)
            .map(|index| {
                let next = (index + 1) % size;
                GraphFile {
                    path: PathBuf::from(format!("m{index}.py")),
                    imports: vec![format!("m{next}")],
                }
            })
            .collect();

        let graph =
            DependencyGraph::from_files(files.clone()).expect("synthetic graph should build");

        let mut group = c.benchmark_group(format!("graph/{size}"));
        group.throughput(Throughput::Elements(size as u64));

        group.bench_function("from_files", |b| {
            b.iter_batched(
                || files.clone(),
                |files| {
                    let graph = DependencyGraph::from_files(files).expect("graph should build");
                    black_box(graph.node_count())
                },
                BatchSize::SmallInput,
            );
        });

        group.bench_function("rank", |b| {
            b.iter(|| {
                let ranked = graph.rank(&[PathBuf::from("m0.py")]);
                black_box(ranked.len())
            })
        });

        group.bench_function("reachable", |b| {
            b.iter(|| {
                let reachable = graph.reachable(Path::new("m0.py"));
                black_box(reachable.len())
            })
        });

        group.finish();
    }
}

/// Benchmark the token-budget pruner (`prune_to_budget`).
fn bench_budget(c: &mut Criterion) {
    for size in [50usize, 500usize] {
        // Owned strings live for the whole scope so `BudgetItem` can borrow them
        // without leaking memory (no `Box::leak`).
        let keys: Vec<String> = (0..size).map(|index| format!("file{index}.rs")).collect();
        let full_texts: Vec<String> = (0..size)
            .map(|index| {
                format!("pub fn item_{index}() {{\n    // implementation body\n    42\n}}\n")
            })
            .collect();
        let signature_texts: Vec<String> = (0..size)
            .map(|index| format!("pub fn item_{index}();"))
            .collect();

        let items: Vec<BudgetItem> = (0..size)
            .map(|index| BudgetItem {
                key: &keys[index],
                full_text: &full_texts[index],
                signature_text: &signature_texts[index],
                priority: index as f64,
            })
            .collect();

        let mut group = c.benchmark_group(format!("budget/{size}"));
        group.throughput(Throughput::Elements(size as u64));

        group.bench_function("prune_to_budget", |b| {
            b.iter(|| {
                let result = prune_to_budget(&items, 4096).expect("budget prune should succeed");
                black_box(result.token_count)
            })
        });

        group.finish();
    }
}

/// Benchmark the full end-to-end compression pipeline (walk, parse, graph,
/// budget, render) on the fixture repository.
fn bench_compress(c: &mut Criterion) {
    init_tokenizer().expect("tokenizer should initialize");

    let (_dir, root) = fixture_repo();
    let targets = vec![PathBuf::from("src/main.rs")];

    let file_count = walk_repo(WalkConfig {
        root: root.clone(),
        ..Default::default()
    })
    .expect("fixture walk should succeed")
    .len() as u64;

    let mut group = c.benchmark_group("compress");
    group.throughput(Throughput::Elements(file_count));

    for (format, strategy) in [
        (
            OutputFormat::Markdown,
            CompressionStrategy::SignatureWithDocstrings,
        ),
        (OutputFormat::Xml, CompressionStrategy::SignatureOnly),
        (OutputFormat::Raw, CompressionStrategy::Minimal),
    ] {
        let label = format!("run_compression_{:?}_{:?}", format, strategy).to_lowercase();

        group.bench_function(&label, |b| {
            b.iter(|| {
                let result = run_compression(
                    root.clone(),
                    8000,
                    targets.clone(),
                    strategy,
                    format,
                    vec![],
                    false,
                    10_485_760,
                );
                let result = result.expect("end-to-end compression should succeed");
                black_box((result.token_count, result.files_processed))
            })
        });
    }

    group.finish();
}

criterion_group!(
    benches,
    bench_walker,
    bench_tokenizer,
    bench_parser,
    bench_graph,
    bench_budget,
    bench_compress
);
criterion_main!(benches);
