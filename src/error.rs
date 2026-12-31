use std::path::PathBuf;

/// Centralized error type for the ast-trim crate.
///
/// All fallible operations in the crate return `Result<T, AstTrimError>`.
/// This enables consistent error handling and user-facing messages.
#[derive(thiserror::Error, Debug)]
pub enum AstTrimError {
    /// I/O error while reading or writing files.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Error walking the repository (e.g., permission denied, invalid path).
    #[error("Failed to walk repository at {path}: {source}")]
    Walk {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Error initializing the tokenizer.
    #[error("Failed to initialize tokenizer: {0}")]
    TokenizerInit(String),

    /// Error counting tokens for a given input.
    #[error("Failed to count tokens: {0}")]
    TokenCount(String),

    /// Error parsing source code with tree-sitter.
    #[error("Parse error in {path}: {message}")]
    Parse { path: PathBuf, message: String },

    /// Error building or querying the dependency graph.
    #[error("Graph error: {0}")]
    Graph(String),

    /// Error during token budget pruning.
    #[error("Budget error: {0}")]
    Budget(String),

    /// Error in MCP server communication.
    #[error("MCP error: {0}")]
    Mcp(String),

    /// Error in MCP server transport/service.
    #[error("MCP transport error: {0}")]
    McpTransport(String),

    /// Requested target file(s) not found in repository.
    #[error("Target file(s) not found in repository: {0}")]
    TargetNotFound(String),

    /// Requested target file(s) could not fit within token budget.
    #[error("Target file(s) exceed token budget: {0}")]
    TargetBudgetExceeded(String),

    /// Invalid CLI argument or configuration.
    #[error("Invalid argument: {0}")]
    InvalidArgument(String),

    /// Unsupported language or file type.
    #[error("Unsupported language for file {path}: {language}")]
    UnsupportedLanguage { path: PathBuf, language: String },

    /// Generic internal error (should not occur in normal operation).
    #[error("Internal error: {0}")]
    Internal(String),
}

/// Convenience type alias for Results using `AstTrimError`.
pub type Result<T> = std::result::Result<T, AstTrimError>;
