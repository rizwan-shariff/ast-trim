//! ast-trim: AST-aware context compressor for LLM token budgets.
//!
//! This CLI tool parses a repository with tree-sitter, builds an import/symbol
//! dependency graph with petgraph, and compresses code to fit an exact LLM
//! token budget by keeping target implementations intact and collapsing
//! dependencies to signatures + docstrings.

use clap::{Parser, Subcommand, ValueEnum};
use std::path::{Path, PathBuf};

use ast_trim::tokenizer::{count_file_tokens, init_tokenizer};
use ast_trim::walker::{Language, WalkConfig, walk_repo};
use ast_trim::{AstTrimError, Result};

/// Output format for compressed context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Markdown format with code fences.
    Markdown,
    /// XML format with structured tags.
    Xml,
    /// Raw concatenated source.
    Raw,
}

/// Compression strategy for dependency handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CompressionStrategy {
    /// Keep target files full, collapse dependencies to signatures.
    SignatureOnly,
    /// Keep target files full, include docstrings for dependencies.
    SignatureWithDocstrings,
    /// Aggressive: collapse everything to minimal signatures.
    Minimal,
}

/// Main CLI entry point.
#[derive(Parser, Debug)]
#[command(
    name = "ast-trim",
    version,
    about = "AST-aware context compressor for LLM token budgets",
    long_about = "Parse a repository with tree-sitter, build a dependency graph, \
                  and compress code to fit an exact token budget (--max-tokens). \
                  Target implementations are kept intact; dependencies are \
                  collapsed to signatures + docstrings.\n\
                  \n\
                  Also provides an MCP server (stdio transport) for LLM integration."
)]
struct Cli {
    /// Repository root path (defaults to current directory).
    #[arg(short, long, default_value = ".")]
    repo: PathBuf,

    /// Maximum tokens for output context.
    #[arg(short = 't', long, default_value = "8000")]
    max_tokens: usize,

    /// Target files to keep fully (relative paths). Can be specified multiple times.
    #[arg(short = 'T', long, value_name = "FILE")]
    target: Vec<PathBuf>,

    /// Compression strategy for dependencies.
    #[arg(short, long, default_value = "signature-with-docstrings")]
    strategy: CompressionStrategy,

    /// Output format.
    #[arg(short, long, default_value = "markdown")]
    format: OutputFormat,

    /// Output file (stdout if not specified).
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Additional ignore patterns (beyond .gitignore).
    #[arg(long, value_name = "PATTERN")]
    ignore: Vec<String>,

    /// Follow symbolic links.
    #[arg(long)]
    follow_links: bool,

    /// Maximum file size to process (bytes).
    #[arg(long, default_value = "10485760")] // 10 MB
    max_file_size: u64,

    /// Enable verbose logging.
    #[arg(short, long)]
    verbose: bool,

    /// Subcommand to execute.
    #[command(subcommand)]
    command: Option<Command>,
}

/// Available subcommands.
#[derive(Subcommand, Debug)]
enum Command {
    /// Compress repository to fit token budget.
    Compress {
        /// Same options as root command.
        #[command(flatten)]
        options: CompressOptions,
    },
    /// Start MCP server mode (stdio transport).
    Mcp {
        /// Server name for identification.
        #[arg(long, default_value = "ast-trim")]
        name: String,
    },
    /// Analyze repository structure without compression.
    Analyze {
        /// Show dependency graph as DOT format.
        #[arg(long)]
        dot: bool,
        /// Show token counts per file.
        #[arg(long)]
        tokens: bool,
    },
    /// List supported languages and extensions.
    Languages,
}

/// Options for the compress command (shared with root).
#[derive(Parser, Debug)]
struct CompressOptions {
    #[arg(short, long, default_value = ".")]
    repo: PathBuf,
    #[arg(short = 't', long, default_value = "8000")]
    max_tokens: usize,
    #[arg(short = 'T', long, value_name = "FILE")]
    target: Vec<PathBuf>,
    #[arg(short, long, default_value = "signature-with-docstrings")]
    strategy: CompressionStrategy,
    #[arg(short, long, default_value = "markdown")]
    format: OutputFormat,
    #[arg(short, long)]
    output: Option<PathBuf>,
    #[arg(long, value_name = "PATTERN")]
    ignore: Vec<String>,
    #[arg(long)]
    follow_links: bool,
    #[arg(long, default_value = "10485760")]
    max_file_size: u64,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    // Initialize logging
    init_logging(cli.verbose);

    // Initialize tokenizer
    init_tokenizer()?;

    // Dispatch to subcommand or default compress behavior
    match cli.command {
        Some(Command::Compress { options }) => run_compress(options),
        Some(Command::Mcp { name }) => run_mcp(name),
        Some(Command::Analyze { dot, tokens }) => run_analyze(&cli, dot, tokens),
        Some(Command::Languages) => run_languages(),
        None => {
            // Default behavior: compress
            let options = CompressOptions {
                repo: cli.repo,
                max_tokens: cli.max_tokens,
                target: cli.target,
                strategy: cli.strategy,
                format: cli.format,
                output: cli.output,
                ignore: cli.ignore,
                follow_links: cli.follow_links,
                max_file_size: cli.max_file_size,
            };
            run_compress(options)
        }
    }
}

/// Initialize logging based on verbosity.
fn init_logging(verbose: bool) {
    use tracing_subscriber::{EnvFilter, FmtSubscriber};

    let filter = if verbose {
        EnvFilter::new("debug")
    } else {
        EnvFilter::new("info")
    };

    let _ = FmtSubscriber::builder().with_env_filter(filter).try_init();
}

/// Run the compress operation: walk repo, parse files, build dependency graph,
/// and compress to fit token budget.
fn run_compress(options: CompressOptions) -> Result<()> {
    tracing::info!("Starting compression of {:?}", options.repo);
    tracing::info!("Max tokens: {}", options.max_tokens);
    tracing::info!("Strategy: {:?}", options.strategy);
    tracing::info!("Format: {:?}", options.format);

    // Shared compression pipeline (also used by the MCP server). Targets are
    // normalized inside `run_compression` (so `./src/main.rs` == `src/main.rs`);
    // root-escaping targets are rejected as typed errors.

    // CLI enums and the shared pipeline enums are distinct nominal types; convert
    // at the boundary.
    let strategy = match options.strategy {
        CompressionStrategy::SignatureOnly => ast_trim::mcp::CompressionStrategy::SignatureOnly,
        CompressionStrategy::SignatureWithDocstrings => {
            ast_trim::mcp::CompressionStrategy::SignatureWithDocstrings
        }
        CompressionStrategy::Minimal => ast_trim::mcp::CompressionStrategy::Minimal,
    };
    let format = match options.format {
        OutputFormat::Markdown => ast_trim::mcp::OutputFormat::Markdown,
        OutputFormat::Xml => ast_trim::mcp::OutputFormat::Xml,
        OutputFormat::Raw => ast_trim::mcp::OutputFormat::Raw,
    };

    // Shared compression pipeline (also used by the MCP server).
    let result = ast_trim::mcp::run_compression(
        options.repo,
        options.max_tokens,
        options.target,
        strategy,
        format,
        options.ignore,
        options.follow_links,
        options.max_file_size,
    )?;

    // `run_compression` already applies the output format (Markdown fence longer
    // than any backtick run, or XML 1.0-safe escaping).
    let output = result.output;

    // Final verification (should always pass due to the pipeline's custom counter).
    let token_count = ast_trim::tokenizer::count_tokens(&output)?;
    if token_count > options.max_tokens {
        return Err(AstTrimError::Budget(format!(
            "Final output contains {token_count} tokens, exceeding budget {}",
            options.max_tokens
        )));
    }

    tracing::info!(
        "Compression complete: {} files processed, {} targets full, {} dependencies compressed, {} tokens (budget: {})",
        result.files_processed,
        result.targets_full,
        result.dependencies_compressed,
        token_count,
        options.max_tokens
    );

    write_output(&output, options.output.as_deref())?;

    Ok(())
}

/// Run MCP server mode (stdio transport).
fn run_mcp(name: String) -> Result<()> {
    tracing::info!("Starting MCP server: {}", name);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| AstTrimError::Internal(format!("Failed to create tokio runtime: {e}")))?;

    rt.block_on(async {
        let service = ast_trim::mcp::run_mcp_server(name).await?;
        let ct = service.cancellation_token();

        // Handle Ctrl-C by requesting graceful service cancellation. The
        // cancellation token is independent of `service`, so it can be moved
        // into the spawned task while `service.waiting()` is awaited below.
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("MCP server received Ctrl-C");
            ct.cancel();
        });

        // Wait for the service to finish (transport close/EOF, or cancellation
        // requested by the Ctrl-C handler above), then await full shutdown.
        match service.waiting().await {
            Ok(_) => Ok(()),
            Err(e) => Err(AstTrimError::McpTransport(format!(
                "MCP service terminated with error: {e}"
            ))),
        }
    })?;

    Ok(())
}

/// Run analysis mode (T1: walks repo, counts tokens; DOT output is placeholder).
fn run_analyze(cli: &Cli, dot: bool, tokens: bool) -> Result<()> {
    tracing::info!("Analyzing repository: {:?}", cli.repo);

    let walk_config = WalkConfig {
        root: cli.repo.clone(),
        extra_ignores: cli.ignore.clone(),
        follow_links: cli.follow_links,
        max_file_size: cli.max_file_size,
    };

    let files = walk_repo(walk_config)?;

    if tokens {
        for file in &files {
            let count = count_file_tokens(&file.path)?;
            println!("{}: {} tokens", file.relative_path.display(), count.total);
        }
    }

    if dot {
        println!("digraph dependencies {{");
        println!("  // PLACEHOLDER (T3): Dependency graph generation not yet implemented");
        println!("}}");
    }

    if !dot && !tokens {
        println!("Repository: {}", cli.repo.display());
        println!("Files: {}", files.len());
        let mut by_lang: std::collections::HashMap<Language, usize> =
            std::collections::HashMap::new();
        for file in &files {
            if let Some(lang) = file.language {
                *by_lang.entry(lang).or_default() += 1;
            }
        }
        for (lang, count) in by_lang {
            println!("  {:?}: {}", lang, count);
        }
    }

    Ok(())
}

/// Run languages listing.
fn run_languages() -> Result<()> {
    println!("Supported languages:");
    for lang in [
        Language::Rust,
        Language::Python,
        Language::TypeScript,
        Language::TSX,
        Language::JavaScript,
        Language::JSX,
    ] {
        println!(
            "  {:?} ({}): {}",
            lang,
            lang.tree_sitter_name(),
            lang.extensions().join(", ")
        );
    }
    Ok(())
}

/// Write output to file or stdout.
fn write_output(content: &str, path: Option<&Path>) -> Result<()> {
    match path {
        Some(p) => {
            std::fs::write(p, content).map_err(AstTrimError::Io)?;
            tracing::info!("Output written to {}", p.display());
        }
        None => {
            print!("{}", content);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn test_cli_parsing_default() {
        let cli = Cli::try_parse_from(["ast-trim"]).unwrap();
        assert_eq!(cli.repo, PathBuf::from("."));
        assert_eq!(cli.max_tokens, 8000);
        assert_eq!(cli.strategy, CompressionStrategy::SignatureWithDocstrings);
        assert_eq!(cli.format, OutputFormat::Markdown);
    }

    #[test]
    fn test_cli_parsing_custom() {
        let cli = Cli::try_parse_from([
            "ast-trim",
            "-r",
            "/path/to/repo",
            "-t",
            "4000",
            "--target",
            "src/main.rs",
            "--target",
            "src/lib.rs",
            "--strategy",
            "minimal",
            "--format",
            "xml",
            "-o",
            "output.md",
            "--ignore",
            "*.test.rs",
            "--follow-links",
            "--max-file-size",
            "5242880",
            "-v",
        ])
        .unwrap();

        assert_eq!(cli.repo, PathBuf::from("/path/to/repo"));
        assert_eq!(cli.max_tokens, 4000);
        assert_eq!(cli.target.len(), 2);
        assert_eq!(cli.target[0], PathBuf::from("src/main.rs"));
        assert_eq!(cli.strategy, CompressionStrategy::Minimal);
        assert_eq!(cli.format, OutputFormat::Xml);
        assert_eq!(cli.output, Some(PathBuf::from("output.md")));
        assert_eq!(cli.ignore, vec!["*.test.rs"]);
        assert!(cli.follow_links);
        assert_eq!(cli.max_file_size, 5242880);
        assert!(cli.verbose);
    }

    #[test]
    fn test_cli_subcommand_compress() {
        let cli =
            Cli::try_parse_from(["ast-trim", "compress", "-r", "/repo", "-t", "2000"]).unwrap();

        assert!(matches!(cli.command, Some(Command::Compress { .. })));
    }

    #[test]
    fn test_cli_subcommand_mcp() {
        let cli = Cli::try_parse_from(["ast-trim", "mcp", "--name", "my-server"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Mcp { .. })));
    }

    #[test]
    fn test_cli_subcommand_analyze() {
        let cli = Cli::try_parse_from(["ast-trim", "analyze", "--dot", "--tokens"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Analyze {
                dot: true,
                tokens: true
            })
        ));
    }

    #[test]
    fn test_cli_subcommand_languages() {
        let cli = Cli::try_parse_from(["ast-trim", "languages"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Languages)));
    }

    #[test]
    fn test_output_format_enum() {
        assert_eq!(
            OutputFormat::Markdown
                .to_possible_value()
                .unwrap()
                .get_name(),
            "markdown"
        );
        assert_eq!(
            OutputFormat::Xml.to_possible_value().unwrap().get_name(),
            "xml"
        );
        assert_eq!(
            OutputFormat::Raw.to_possible_value().unwrap().get_name(),
            "raw"
        );
    }

    #[test]
    fn test_compression_strategy_enum() {
        assert_eq!(
            CompressionStrategy::SignatureOnly
                .to_possible_value()
                .unwrap()
                .get_name(),
            "signature-only"
        );
        assert_eq!(
            CompressionStrategy::SignatureWithDocstrings
                .to_possible_value()
                .unwrap()
                .get_name(),
            "signature-with-docstrings"
        );
        assert_eq!(
            CompressionStrategy::Minimal
                .to_possible_value()
                .unwrap()
                .get_name(),
            "minimal"
        );
    }

    #[test]
    fn test_cli_help() {
        // Just ensure help doesn't panic
        let mut cmd = Cli::command();
        let mut buf = Vec::new();
        cmd.write_help(&mut buf).unwrap();
        let help = String::from_utf8(buf).unwrap();
        assert!(help.contains("ast-trim"));
        assert!(help.contains("--max-tokens"));
    }

    #[test]
    fn test_run_compress_e2e_markdown_output() {
        // End-to-end test: compress a temp repo with Markdown output
        ast_trim::tokenizer::init_tokenizer().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Initialize git repo for .gitignore support
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();

        // Create .gitignore
        std::fs::write(root.join(".gitignore"), "target/\n*.log\n").unwrap();

        // Create source files
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    println!(\"Hello, world!\");\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/utils.rs"),
            "pub fn helper() -> String {\n    \"helper\".to_string()\n}\n",
        )
        .unwrap();

        // Run compression with main.rs as target
        let options = CompressOptions {
            repo: root.to_path_buf(),
            max_tokens: 500,
            target: vec![PathBuf::from("src/main.rs")],
            strategy: CompressionStrategy::SignatureWithDocstrings,
            format: OutputFormat::Markdown,
            output: None,
            ignore: vec![],
            follow_links: false,
            max_file_size: 10_485_760,
        };

        let result = run_compress(options);
        assert!(result.is_ok(), "Compression failed: {:?}", result.err());

        // Capture stdout by running again with output
        let output_path = root.join("output.md");
        let options_with_output = CompressOptions {
            repo: root.to_path_buf(),
            max_tokens: 500,
            target: vec![PathBuf::from("src/main.rs")],
            strategy: CompressionStrategy::SignatureWithDocstrings,
            format: OutputFormat::Markdown,
            output: Some(output_path.clone()),
            ignore: vec![],
            follow_links: false,
            max_file_size: 10_485_760,
        };

        run_compress(options_with_output).unwrap();

        // Verify output file exists and has correct format
        let output_content = std::fs::read_to_string(&output_path).unwrap();
        assert!(output_content.starts_with("```"));
        assert!(output_content.ends_with("```"));
        assert!(output_content.contains("fn main()"));
        assert!(output_content.contains("Hello, world!"));

        // Verify token count is within budget
        let token_count = ast_trim::tokenizer::count_tokens(&output_content).unwrap();
        assert!(
            token_count <= 500,
            "Output token count {} exceeds budget 500",
            token_count
        );
    }

    #[test]
    fn test_run_compress_e2e_markdown_fence_longer_than_content() {
        // Markdown fence must be longer than any backtick run in the content,
        // even when the content contains embedded triple-backtick lines.
        ast_trim::tokenizer::init_tokenizer().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        // Content contains an embedded triple-backtick run.
        std::fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    println!(\"``\");\n    let x = \"```triple```\";\n}\n",
        )
        .unwrap();

        let options = CompressOptions {
            repo: root.to_path_buf(),
            max_tokens: 500,
            target: vec![PathBuf::from("src/main.rs")],
            strategy: CompressionStrategy::SignatureWithDocstrings,
            format: OutputFormat::Markdown,
            output: None,
            ignore: vec![],
            follow_links: false,
            max_file_size: 10_485_760,
        };

        let result = run_compress(options);
        assert!(result.is_ok(), "Compression failed: {:?}", result.err());

        let output_path = root.join("output.md");
        let options_with_output = CompressOptions {
            repo: root.to_path_buf(),
            max_tokens: 500,
            target: vec![PathBuf::from("src/main.rs")],
            strategy: CompressionStrategy::SignatureWithDocstrings,
            format: OutputFormat::Markdown,
            output: Some(output_path.clone()),
            ignore: vec![],
            follow_links: false,
            max_file_size: 10_485_760,
        };

        run_compress(options_with_output).unwrap();

        let output_content = std::fs::read_to_string(&output_path).unwrap();
        // The rendered content's longest backtick run is 3 (from ```triple```),
        // so the fence must be 4 backticks, longer than any content run.
        assert!(output_content.starts_with("````"));
        assert!(output_content.ends_with("````"));
        let fence = ast_trim::mcp::markdown_fence(
            "fn main() {\n    println!(\"``\");\n    let x = \"```triple```\";\n}\n",
        );
        assert_eq!(fence, "````");
        assert!(output_content.starts_with(&fence));
        assert!(output_content.ends_with(&fence));
        // Embedded triple backticks are preserved, not treated as a closing fence.
        assert!(output_content.contains("```triple```"));
    }

    #[test]
    fn test_run_compress_e2e_xml_output() {
        // End-to-end test: compress a temp repo with XML output
        ast_trim::tokenizer::init_tokenizer().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();

        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    println!(\"Hello\");\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn foo() -> i32 { 42 }\n").unwrap();

        let options = CompressOptions {
            repo: root.to_path_buf(),
            max_tokens: 300,
            target: vec![PathBuf::from("src/main.rs")],
            strategy: CompressionStrategy::SignatureOnly,
            format: OutputFormat::Xml,
            output: None,
            ignore: vec![],
            follow_links: false,
            max_file_size: 10_485_760,
        };

        let result = run_compress(options);
        assert!(result.is_ok(), "Compression failed: {:?}", result.err());

        // Run with output file to capture
        let output_path = root.join("output.xml");
        let options_with_output = CompressOptions {
            repo: root.to_path_buf(),
            max_tokens: 300,
            target: vec![PathBuf::from("src/main.rs")],
            strategy: CompressionStrategy::SignatureOnly,
            format: OutputFormat::Xml,
            output: Some(output_path.clone()),
            ignore: vec![],
            follow_links: false,
            max_file_size: 10_485_760,
        };

        run_compress(options_with_output).unwrap();

        let output_content = std::fs::read_to_string(&output_path).unwrap();
        assert!(output_content.starts_with("<compressed-context>"));
        assert!(output_content.ends_with("</compressed-context>"));
        assert!(output_content.contains("fn main()"));
        assert!(output_content.contains("&lt;") || output_content.contains("Hello"));

        let token_count = ast_trim::tokenizer::count_tokens(&output_content).unwrap();
        assert!(
            token_count <= 300,
            "XML output token count {} exceeds budget 300",
            token_count
        );
    }

    #[test]
    fn test_run_compress_missing_target_error() {
        // Test that requesting a non-existent target returns TargetNotFound error
        ast_trim::tokenizer::init_tokenizer().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();

        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();

        let options = CompressOptions {
            repo: root.to_path_buf(),
            max_tokens: 500,
            target: vec![PathBuf::from("src/nonexistent.rs")],
            strategy: CompressionStrategy::SignatureWithDocstrings,
            format: OutputFormat::Markdown,
            output: None,
            ignore: vec![],
            follow_links: false,
            max_file_size: 10_485_760,
        };

        let result = run_compress(options);
        assert!(result.is_err());
        match result.unwrap_err() {
            AstTrimError::TargetNotFound(msg) => {
                assert!(msg.contains("nonexistent.rs"));
            }
            other => panic!("Expected TargetNotFound, got {:?}", other),
        }
    }

    #[test]
    fn test_run_compress_target_budget_exceeded_error() {
        // Test that target files too large for budget return TargetBudgetExceeded
        ast_trim::tokenizer::init_tokenizer().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();

        std::fs::create_dir_all(root.join("src")).unwrap();
        // Create a large target file
        let large_content = "fn main() {\n".repeat(500) + "}\n";
        std::fs::write(root.join("src/main.rs"), large_content).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn foo() {}\n").unwrap();

        let options = CompressOptions {
            repo: root.to_path_buf(),
            max_tokens: 50, // Very small budget
            target: vec![PathBuf::from("src/main.rs")],
            strategy: CompressionStrategy::SignatureWithDocstrings,
            format: OutputFormat::Markdown,
            output: None,
            ignore: vec![],
            follow_links: false,
            max_file_size: 10_485_760,
        };

        let result = run_compress(options);
        assert!(result.is_err());
        match result.unwrap_err() {
            AstTrimError::TargetBudgetExceeded(msg) => {
                assert!(msg.contains("main.rs"));
            }
            other => panic!("Expected TargetBudgetExceeded, got {:?}", other),
        }
    }
}
