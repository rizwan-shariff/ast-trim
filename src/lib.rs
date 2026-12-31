//! ast-trim: AST-aware context compressor for LLM token budgets.
//!
//! This crate provides a CLI and library for compressing source code repositories
//! to fit within LLM token budgets while preserving semantic structure.
//!
//! # Features
//! - Multi-threaded repository walking with `.gitignore` support
//! - Fast token counting via `tiktoken-rs` (cl100k_base encoding)
//! - Tree-sitter based parsing for Rust, Python, TypeScript, and TSX
//! - Dependency graph construction with `petgraph`
//! - Token-budget aware compression (signatures + docstrings)
//! - Model Context Protocol (MCP) server for LLM integration
//!
//! # Example
//! ```no_run
//! use ast_trim::{WalkConfig, walk_repo, tokenizer::init_tokenizer};
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     init_tokenizer()?;
//!
//!     let config = WalkConfig {
//!         root: std::path::PathBuf::from("."),
//!         ..Default::default()
//!     };
//!
//!     let files = walk_repo(config)?;
//!     println!("Found {} source files", files.len());
//!     Ok(())
//! }
//! ```

pub mod budget;
pub mod error;
pub mod graph;
pub mod mcp;
pub mod parser;
pub mod tokenizer;
pub mod walker;

// Re-export commonly used types
pub use budget::{BudgetItem, BudgetResult, prune_to_budget, prune_with_counter};
pub use error::{AstTrimError, Result};
pub use graph::{DependencyGraph, FileNode, GraphFile, RankedNode};
pub use mcp::{
    CompressRepoConfig, CompressRepoResult, CompressionStrategy, OutputFormat, run_mcp_server,
};
pub use parser::{
    CompressionMode, ItemKind, LanguageParser, ParsedFile, ParsedItem, compress_source, parse_file,
    parse_source,
};
pub use tokenizer::{
    DEFAULT_ENCODING, TokenCount, TokenizerConfig, count_tokens, count_tokens_batch,
    estimate_tokens, init_tokenizer,
};
pub use walker::{FileEntry, Language, WalkConfig, walk_repo, walk_repo_parallel};
