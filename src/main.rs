//! ast-trim: AST-aware context compressor for LLM token budgets.
//!
//! This CLI tool parses a repository with tree-sitter, builds an import/symbol
//! dependency graph with petgraph, and compresses code to fit an exact LLM
//! token budget by keeping target implementations intact and collapsing
//! dependencies to signatures + docstrings.

use clap::{Parser, Subcommand, ValueEnum};
use std::path::{Path, PathBuf};

use ast_trim::tokenizer::{count_file_tokens, init_tokenizer};
use ast_trim::{AstTrimError, Language, Result, WalkConfig, walk_repo};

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
    about = "AST-aware context compressor for LLM token budgets (T1: scaffolding only)",
    long_about = "T1 Scaffolding: walks repository with .gitignore support, counts tokens.\n\
                  Compression, MCP server, and dependency graph are NOT YET IMPLEMENTED (T2-T4).\n\
                  \n\
                  Future: Parse a repository with tree-sitter, build a dependency graph, \
                  and compress code to fit an exact token budget (--max-tokens). \
                  Target implementations are kept intact; dependencies are \
                  collapsed to signatures + docstrings."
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
    /// Compress repository to fit token budget (NOT YET IMPLEMENTED - placeholder only).
    Compress {
        /// Same options as root command.
        #[command(flatten)]
        options: CompressOptions,
    },
    /// Start MCP server mode (stdio transport) - NOT YET IMPLEMENTED (T4).
    Mcp {
        /// Server name for identification.
        #[arg(long, default_value = "ast-trim")]
        name: String,
    },
    /// Analyze repository structure without compression.
    Analyze {
        /// Show dependency graph as DOT format (NOT YET IMPLEMENTED - placeholder only).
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

/// Run the compress operation (T1 placeholder - walks repo, counts tokens, outputs summary).
///
/// Actual AST-aware compression with tree-sitter parsing, dependency graph building,
/// and token-budget pruning will be implemented in T2-T4.
fn run_compress(options: CompressOptions) -> Result<()> {
    tracing::info!(
        "Starting compression of {:?} (T1 placeholder)",
        options.repo
    );
    tracing::info!("Max tokens: {}", options.max_tokens);
    tracing::info!("Strategy: {:?}", options.strategy);
    tracing::info!("Format: {:?}", options.format);

    // Walk repository
    let walk_config = WalkConfig {
        root: options.repo.clone(),
        extra_ignores: options.ignore,
        follow_links: options.follow_links,
        max_file_size: options.max_file_size,
    };

    let files = walk_repo(walk_config)?;

    tracing::info!("Found {} source files", files.len());

    // Group by language
    let mut by_language: std::collections::HashMap<Language, Vec<_>> =
        std::collections::HashMap::new();
    for file in &files {
        if let Some(lang) = file.language {
            by_language.entry(lang).or_default().push(file);
        }
    }

    for (lang, lang_files) in &by_language {
        tracing::debug!("{:?}: {} files", lang, lang_files.len());
    }

    // Placeholder output (T1 scaffolding only)
    let output = format!(
        "# Compressed Context (T1 PLACEHOLDER - NOT ACTUAL COMPRESSION)\n\n\
        Repository: {}\n\
        Max tokens: {}\n\
        Files found: {}\n\
        Target files: {}\n\
        Strategy: {:?}\n\
        Format: {:?}\n\
        \n\
        NOTE: Actual compression (tree-sitter parsing, dependency graph, \
        token-budget pruning) will be implemented in T2-T4.\n",
        options.repo.display(),
        options.max_tokens,
        files.len(),
        options.target.len(),
        options.strategy,
        options.format
    );

    write_output(&output, options.output.as_deref())?;

    Ok(())
}

/// Run MCP server mode (NOT YET IMPLEMENTED - T4).
fn run_mcp(name: String) -> Result<()> {
    tracing::info!("MCP server requested: {} (NOT YET IMPLEMENTED - T4)", name);
    Err(AstTrimError::Internal(
        "MCP server not yet implemented (scheduled for T4)".into(),
    ))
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
}
