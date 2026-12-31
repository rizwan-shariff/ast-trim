//! Model Context Protocol (MCP) server implementation.
//!
//! This module provides a stdio-based MCP server that exposes the `compress_repo`
//! tool for LLM context compression. The server follows the MCP specification
//! and communicates over stdin/stdout using JSON-RPC 2.0.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use rmcp::{
    Error as McpError, ServerHandler, ServiceExt,
    handler::server::{tool::Parameters, tool::ToolRouter},
    model::{CallToolResult, Content, ServerCapabilities, ServerInfo},
    service::RunningService,
    tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::budget::{BudgetItem, prune_with_counter};
use crate::error::{AstTrimError, Result};
use crate::graph::{DependencyGraph, GraphFile, normalize_path};
use crate::parser::{CompressionMode, ParsedFile, parse_file};
use crate::tokenizer::init_tokenizer;
use crate::walker::{Language, WalkConfig, walk_repo};

/// Configuration for the MCP compress_repo tool.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct CompressRepoConfig {
    /// Repository root path (defaults to current directory).
    pub repo: Option<String>,
    /// Maximum tokens for output context.
    pub max_tokens: Option<usize>,
    /// Target files to keep fully (relative paths).
    pub target: Option<Vec<String>>,
    /// Compression strategy for dependencies.
    #[serde(default = "default_strategy")]
    pub strategy: CompressionStrategy,
    /// Output format.
    #[serde(default = "default_format")]
    pub format: OutputFormat,
    /// Additional ignore patterns.
    pub ignore: Option<Vec<String>>,
    /// Follow symbolic links.
    #[serde(default)]
    pub follow_links: bool,
    /// Maximum file size to process (bytes).
    #[serde(default = "default_max_file_size")]
    pub max_file_size: u64,
}

fn default_strategy() -> CompressionStrategy {
    CompressionStrategy::SignatureWithDocstrings
}

fn default_format() -> OutputFormat {
    OutputFormat::Markdown
}

fn default_max_file_size() -> u64 {
    10 * 1024 * 1024 // 10 MB
}

/// Compression strategy for dependencies.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum CompressionStrategy {
    /// Keep target files full, collapse dependencies to signatures.
    SignatureOnly,
    /// Keep target files full, include docstrings for dependencies.
    SignatureWithDocstrings,
    /// Aggressive: collapse everything to minimal signatures.
    Minimal,
}

/// Output format for compressed context.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    /// Markdown format with code fences.
    Markdown,
    /// XML format with structured tags.
    Xml,
    /// Raw concatenated source.
    Raw,
}

/// Result of the compress_repo tool.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CompressRepoResult {
    /// Compressed output text.
    pub output: String,
    /// Total token count of the output.
    pub token_count: usize,
    /// Number of files processed.
    pub files_processed: usize,
    /// Number of target files kept full.
    pub targets_full: usize,
    /// Number of dependencies compressed.
    pub dependencies_compressed: usize,
    /// Whether the token budget was respected (output tokens <= max_tokens).
    pub budget_respected: bool,
}

/// MCP server state.
#[derive(Debug, Clone)]
pub struct AstTrimMcpServer {
    /// Server name advertised in MCP metadata (`ServerInfo`).
    pub name: String,
    #[allow(dead_code)]
    tool_router: ToolRouter<AstTrimMcpServer>,
}

impl AstTrimMcpServer {
    /// Create a new MCP server instance with the given server name.
    pub fn new(name: String) -> Self {
        Self {
            name,
            tool_router: Self::tool_router(),
        }
    }
}

impl Default for AstTrimMcpServer {
    fn default() -> Self {
        Self::new("ast-trim".to_string())
    }
}

#[tool_router]
impl AstTrimMcpServer {
    /// Compress a repository to fit within a token budget.
    ///
    /// This tool walks the repository, parses source files with tree-sitter,
    /// builds a dependency graph, and compresses the code to fit the exact
    /// token budget while keeping target implementations intact and collapsing
    /// dependencies to signatures + docstrings.
    #[tool(
        name = "compress_repo",
        description = "Compress a repository to fit within an LLM token budget using AST-aware compression"
    )]
    async fn compress_repo(
        &self,
        Parameters(config): Parameters<CompressRepoConfig>,
    ) -> std::result::Result<CallToolResult, McpError> {
        info!("MCP compress_repo request: {:?}", config);

        // Initialize tokenizer
        init_tokenizer().map_err(|e| McpError::internal_error(e.to_string(), None))?;

        // Convert config to internal types
        let repo_path = config
            .repo
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let max_tokens = config.max_tokens.unwrap_or(8000);
        let targets: Vec<PathBuf> = config
            .target
            .unwrap_or_default()
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let extra_ignores = config.ignore.unwrap_or_default();

        let result = run_compression(
            repo_path,
            max_tokens,
            targets,
            config.strategy,
            config.format,
            extra_ignores,
            config.follow_links,
            config.max_file_size,
        )
        .map_err(|e| McpError::internal_error(format!("Compression failed: {e}"), None))?;

        // Return as JSON content - Content::json serializes automatically
        Ok(CallToolResult::success(vec![Content::json(result)?]))
    }
}

impl ServerHandler for AstTrimMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            protocol_version: Default::default(),
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            server_info: rmcp::model::Implementation {
                name: self.name.clone(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
            instructions: Some(
                "AST-aware context compressor for LLM token budgets. \
                Use the compress_repo tool to compress a repository to fit within a token budget."
                    .to_string(),
            ),
        }
    }

    fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParam>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl Future<Output = std::result::Result<rmcp::model::ListToolsResult, rmcp::Error>> + Send + '_
    {
        // Delegate to the tool router generated by #[tool_router]
        let tools = self.tool_router.list_all();
        std::future::ready(Ok(rmcp::model::ListToolsResult {
            tools,
            next_cursor: None,
        }))
    }

    fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParam,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl Future<Output = std::result::Result<rmcp::model::CallToolResult, rmcp::Error>> + Send + '_
    {
        // Delegate to the tool router generated by #[tool_router]
        let ctx = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        self.tool_router.call(ctx)
    }
}

/// Length of the longest run of consecutive backtick characters in `text`.
pub fn max_backtick_run(text: &str) -> usize {
    let mut max = 0usize;
    let mut cur = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            cur += 1;
            if cur > max {
                max = cur;
            }
        } else {
            cur = 0;
        }
    }
    max
}

/// Return a Markdown code fence (backticks) longer than any backtick run in
/// `text`, so the fence cannot be confused with or closed by the content.
/// The fence is at least 3 backticks long for readability.
pub fn markdown_fence(text: &str) -> String {
    let len = max_backtick_run(text).saturating_add(1).max(3);
    "`".repeat(len)
}

/// Returns `true` if `ch` is a valid XML 1.0 character.
///
/// XML 1.0 Char ::= #x9 | #xA | #xD | [#x20-#xD7FF] | [#xE000-#xFFFD]
/// | [#x10000-#x10FFFF]
pub fn is_xml10_valid(ch: char) -> bool {
    match ch {
        '\t' | '\n' | '\r' => true,
        // C0 control characters except TAB/LF/CR are forbidden.
        '\u{00}'..='\u{08}' | '\u{0B}'..='\u{0C}' | '\u{0E}'..='\u{1F}' => false,
        // XML 1.0 Char: [#x20-#xD7FF] includes DEL (#x7F) and C1 (#x80-#x9F).
        '\u{20}'..='\u{d7ff}' => true,
        '\u{e000}'..='\u{fffd}' => true,
        '\u{10000}'..='\u{10ffff}' => true,
        // U+FFFE, U+FFFF (and any other non-char) are forbidden.
        _ => false,
    }
}

/// Escape `text` for inclusion in XML 1.0.
///
/// The five XML metacharacters are escaped to entities. XML 1.0-forbidden
/// characters (control characters except TAB/LF/CR, and U+FFFE/U+FFFF, among
/// others) are replaced with U+FFFD so the output remains well-formed XML 1.0
/// rather than being rejected by an XML parser.
pub fn escape_xml(text: &str) -> String {
    let mut output = String::with_capacity(text.len() + 100);
    for ch in text.chars() {
        match ch {
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '&' => output.push_str("&amp;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&apos;"),
            c if is_xml10_valid(c) => output.push(c),
            _ => output.push('\u{FFFD}'), // replace forbidden XML 1.0 char
        }
    }
    format!("<compressed-context>\n{output}\n</compressed-context>")
}

/// Format the output according to the requested format.
pub fn format_output(text: &str, format: OutputFormat) -> String {
    match format {
        OutputFormat::Markdown => {
            // Choose a fence longer than any backtick run in the content so
            // embedded fences (e.g. ```) cannot prematurely close the block.
            let fence = markdown_fence(text);
            format!("{fence}\n{text}\n{fence}")
        }
        OutputFormat::Xml => escape_xml(text),
        OutputFormat::Raw => text.to_string(),
    }
}

/// Shared core compression pipeline used by both the CLI and the MCP server.
///
/// `targets` are repository-relative paths (for example `src/main.rs` or
/// `./src/main.rs`); they are normalized once here via
/// [`crate::graph::normalize_path`] before ranking, full-vs-compact mode
/// selection, target-existence checks, and budget validation. Root-escaping
/// targets are rejected as typed errors. Iteration over `ranked` preserves
/// deterministic output order.
///
/// A path-indexed map (`HashMap<PathBuf, &ParsedFile>`) replaces the previous
/// O(n²) linear scan.
#[allow(clippy::too_many_arguments)] // eight legitimate configuration parameters
pub fn run_compression(
    repo_path: PathBuf,
    max_tokens: usize,
    targets: Vec<PathBuf>,
    strategy: CompressionStrategy,
    format: OutputFormat,
    extra_ignores: Vec<String>,
    follow_links: bool,
    max_file_size: u64,
) -> Result<CompressRepoResult> {
    init_tokenizer()?;

    // Normalize targets once so `./src/main.rs` resolves to the same file as
    // `src/main.rs` everywhere downstream. Root-escaping targets are rejected.
    let targets: Vec<PathBuf> = targets
        .into_iter()
        .map(|path| normalize_path(&path))
        .collect::<Result<Vec<_>>>()?;

    // Walk repository.
    let walk_config = WalkConfig {
        root: repo_path.clone(),
        extra_ignores,
        follow_links,
        max_file_size,
    };
    let files = walk_repo(walk_config)?;

    // Parse files and build GraphFile entries for the dependency graph.
    let mut graph_files = Vec::new();
    let mut parsed_files = Vec::new();

    for file in &files {
        let language = file.language.unwrap_or_else(|| {
            file.path
                .extension()
                .and_then(|e| e.to_str())
                .and_then(Language::from_extension)
                .unwrap_or(Language::Rust)
        });

        let parsed = parse_file(&file.path, language)?;

        let imports: Vec<String> = parsed
            .all_items()
            .into_iter()
            .filter(|item| item.kind == crate::parser::ItemKind::Import)
            .map(|item| item.signature.clone())
            .collect();

        graph_files.push(GraphFile {
            path: file.relative_path.clone(),
            imports,
        });

        parsed_files.push((file.clone(), parsed));
    }

    // Build dependency graph and rank files by relevance to targets.
    let graph = DependencyGraph::from_files(graph_files)?;
    let ranked = graph.rank(&targets);

    // Path-indexed lookup of parsed files, keyed by normalized relative path,
    // so ranked nodes (which carry normalized paths) resolve in O(1).
    let parsed_by_path: HashMap<PathBuf, &ParsedFile> = parsed_files
        .iter()
        .filter_map(|(file, parsed)| {
            normalize_path(&file.relative_path)
                .ok()
                .map(|normalized| (normalized, parsed))
        })
        .collect();

    let targets_set: HashSet<PathBuf> = targets.iter().cloned().collect();
    // Parallel arrays: `collected_paths[index]` is the canonical normalized path
    // for budget item `index`. Budget item keys are stable decimal index strings,
    // so path identity is preserved exactly (no lossy `to_string_lossy`
    // round-trip) even for non-UTF-8 paths on Unix.
    let mut collected: Vec<(usize, String, String, f64)> = Vec::new(); // (path_index, budget_key, rendered, priority)
    let mut collected_paths: Vec<PathBuf> = Vec::new(); // index -> normalized path

    for ranked_node in ranked {
        let path = ranked_node.path.clone();
        let is_target = targets_set.contains(&path);

        let Some(parsed) = parsed_by_path.get(&path) else {
            continue;
        };

        // Determine mode for this file.
        let mode = if is_target {
            CompressionMode::Full
        } else {
            match strategy {
                CompressionStrategy::SignatureOnly => CompressionMode::SignatureOnly,
                CompressionStrategy::SignatureWithDocstrings => {
                    CompressionMode::SignatureWithDocstrings
                }
                CompressionStrategy::Minimal => CompressionMode::SignatureOnly,
            }
        };

        // Render file.
        let rendered = parsed.render(mode)?;

        if !rendered.trim().is_empty() {
            let path_index = collected_paths.len();
            collected_paths.push(path);
            let budget_key = path_index.to_string(); // stable UTF-8 key
            collected.push((path_index, budget_key, rendered, ranked_node.score));
        }
    }

    // Create BudgetItems from collected data.
    let mut budget_items = Vec::new();
    for (_path_index, key, rendered, priority) in &collected {
        budget_items.push(BudgetItem {
            key: key.as_str(),
            full_text: rendered.as_str(),
            signature_text: rendered.as_str(),
            priority: *priority,
        });
    }

    // Apply token budget with formatting-aware counting.
    let budget_result = prune_with_counter(&budget_items, max_tokens, |candidate| {
        let formatted = format_output(candidate, format);
        crate::tokenizer::count_tokens(&formatted)
    })?;

    // Report counts for files actually included in the output after pruning
    // (post-prune semantics), not merely considered before pruning.
    let mut targets_full = 0;
    let mut dependencies_compressed = 0;
    for key in &budget_result.selected_keys {
        let Ok(path_index) = key.parse::<usize>() else {
            continue;
        };
        if let Some(path) = collected_paths.get(path_index) {
            if targets_set.contains(path) {
                targets_full += 1;
            } else {
                dependencies_compressed += 1;
            }
        }
    }

    // Target existence: requested targets not found among parsed files.
    let found_targets: HashSet<PathBuf> = parsed_by_path.keys().cloned().collect();
    let missing_targets: Vec<PathBuf> = targets
        .iter()
        .filter(|t| !found_targets.contains(*t))
        .cloned()
        .collect();
    if !missing_targets.is_empty() {
        return Err(AstTrimError::TargetNotFound(
            missing_targets
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
                .to_string(),
        ));
    }

    // Target budget validation: requested targets omitted due to budget.
    // Reconstruct the actual selected paths via the index map rather than
    // lossy path-string round-trips, so target inclusion is validated exactly.
    let requested_targets: HashSet<PathBuf> = targets.iter().cloned().collect();
    let selected_paths: HashSet<PathBuf> = budget_result
        .selected_keys
        .iter()
        .filter_map(|key| key.parse::<usize>().ok())
        .filter_map(|path_index| collected_paths.get(path_index).cloned())
        .collect();
    let omitted_targets: Vec<PathBuf> = requested_targets
        .difference(&selected_paths)
        .cloned()
        .collect();
    if !omitted_targets.is_empty() {
        return Err(AstTrimError::TargetBudgetExceeded(format!(
            "Target files omitted due to budget: {}",
            omitted_targets
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }

    // Format output.
    let output = format_output(&budget_result.text, format);

    // Final verification.
    let token_count = crate::tokenizer::count_tokens(&output)?;
    let budget_respected = token_count <= max_tokens;

    Ok(CompressRepoResult {
        output,
        token_count,
        files_processed: parsed_files.len(),
        targets_full,
        dependencies_compressed,
        budget_respected,
    })
}

/// Run the MCP server over stdio with the given server name.
pub async fn run_mcp_server(
    name: String,
) -> Result<RunningService<rmcp::RoleServer, AstTrimMcpServer>> {
    let server = AstTrimMcpServer::new(name);
    let transport = (tokio::io::stdin(), tokio::io::stdout());
    let service = server
        .serve(transport)
        .await
        .map_err(|e| AstTrimError::Mcp(e.to_string()))?;
    Ok(service)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_output_markdown() {
        let input = "fn main() {}";
        let output = format_output(input, OutputFormat::Markdown);
        assert!(output.starts_with("```"));
        assert!(output.ends_with("```"));
        assert!(output.contains("fn main() {}"));
    }

    #[test]
    fn test_format_output_raw() {
        let input = "fn main() {}";
        let output = format_output(input, OutputFormat::Raw);
        assert_eq!(output, input);
    }

    #[test]
    fn test_format_output_xml() {
        let input = "fn main() { println!(\"<test>\"); }";
        let output = format_output(input, OutputFormat::Xml);
        assert!(output.starts_with("<compressed-context>"));
        assert!(output.ends_with("</compressed-context>"));
        assert!(output.contains("&lt;test&gt;"));
        assert!(!output.contains("<test>"));
    }

    #[test]
    fn test_escape_xml_basic() {
        assert_eq!(
            escape_xml("<test>"),
            "<compressed-context>\n&lt;test&gt;\n</compressed-context>"
        );
        assert_eq!(
            escape_xml("&"),
            "<compressed-context>\n&amp;\n</compressed-context>"
        );
        assert_eq!(
            escape_xml("\""),
            "<compressed-context>\n&quot;\n</compressed-context>"
        );
        assert_eq!(
            escape_xml("'"),
            "<compressed-context>\n&apos;\n</compressed-context>"
        );
    }

    #[test]
    fn test_markdown_fence_longer_than_content_run() {
        // Content contains a triple-backtick run, so the fence must be longer.
        let input = "code ``` here\nmore code";
        let output = format_output(input, OutputFormat::Markdown);
        let fence = markdown_fence(input);
        assert_eq!(fence, "````"); // 3 backticks in content -> fence of 4
        assert!(output.starts_with(&fence));
        assert!(output.ends_with(&fence));
        // The content's triple backticks are preserved inside the fence.
        assert!(output.contains("```"));
        // The fence itself (4 backticks) does not appear as a content run.
        assert!(!input.contains("````"));
    }

    #[test]
    fn test_markdown_fence_no_backticks_minimum_length() {
        let input = "plain code without backticks";
        let output = format_output(input, OutputFormat::Markdown);
        let fence = markdown_fence(input);
        assert_eq!(fence, "```");
        assert!(output.starts_with("```\n"));
        assert!(output.ends_with("\n```"));
        assert!(output.contains(input));
    }

    #[test]
    fn test_escape_xml_replaces_forbidden_chars() {
        // XML 1.0 forbids C0 controls except TAB/LF/CR, and U+FFFE/U+FFFF.
        // DEL (#x7F) and C1 (#x80-#x9F) fall within [#x20-#xD7FF] and are allowed.
        let input = "a\x00b\x0Bc\x1Fd\x7Fe\u{FFFE}f\u{FFFF}g";
        let output = escape_xml(input);
        // Forbidden characters must not appear verbatim in the output.
        assert!(!output.contains('\x00'));
        assert!(!output.contains('\x0B'));
        assert!(!output.contains('\x1F'));
        assert!(!output.contains('\u{FFFE}'));
        assert!(!output.contains('\u{FFFF}'));
        // DEL (#x7F) is permitted by XML 1.0 and must be preserved verbatim.
        assert!(output.contains('\x7F'));
        // They are replaced with U+FFFD, which is valid XML 1.0.
        assert!(output.contains('\u{FFFD}'));
        assert!(output.starts_with("<compressed-context>"));
        assert!(output.ends_with("</compressed-context>"));
    }

    #[test]
    fn test_escape_xml_preserves_del_and_c1_controls() {
        // DEL (#x7F) and C1 controls (#x80-#x9F) are within [#x20-#xD7FF],
        // so XML 1.0 permits them and they must be preserved verbatim.
        let input = "a\x7Fb\u{80}c\u{85}d\u{9E}e";
        let output = escape_xml(input);
        assert!(output.contains('\x7F'));
        assert!(output.contains('\u{80}'));
        assert!(output.contains('\u{85}'));
        assert!(output.contains('\u{9E}'));
        assert!(output.starts_with(
            "<compressed-context>\na\x7Fb\u{80}c\u{85}d\u{9E}e\n</compressed-context>"
        ));
    }

    #[test]
    fn test_escape_xml_preserves_whitespace_controls() {
        // TAB, LF, and CR are allowed in XML 1.0 and must be preserved.
        let input = "a\tb\nc\rd";
        let output = escape_xml(input);
        assert!(output.contains('\t'));
        assert!(output.contains('\n'));
        assert!(output.contains('\r'));
        assert!(output.starts_with("<compressed-context>\na\tb\nc\rd\n</compressed-context>"));
    }

    #[test]
    fn test_compression_strategy_serde() {
        let sig_only = CompressionStrategy::SignatureOnly;
        let json = serde_json::to_string(&sig_only).unwrap();
        assert_eq!(json, "\"signature-only\"");
        let parsed: CompressionStrategy = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, CompressionStrategy::SignatureOnly));

        let sig_docs = CompressionStrategy::SignatureWithDocstrings;
        let json = serde_json::to_string(&sig_docs).unwrap();
        assert_eq!(json, "\"signature-with-docstrings\"");
    }

    #[test]
    fn test_output_format_serde() {
        let md = OutputFormat::Markdown;
        let json = serde_json::to_string(&md).unwrap();
        assert_eq!(json, "\"markdown\"");

        let xml = OutputFormat::Xml;
        let json = serde_json::to_string(&xml).unwrap();
        assert_eq!(json, "\"xml\"");

        let raw = OutputFormat::Raw;
        let json = serde_json::to_string(&raw).unwrap();
        assert_eq!(json, "\"raw\"");
    }

    #[test]
    fn test_compress_repo_config_defaults() {
        let config = CompressRepoConfig {
            repo: None,
            max_tokens: None,
            target: None,
            strategy: CompressionStrategy::SignatureWithDocstrings,
            format: OutputFormat::Markdown,
            ignore: None,
            follow_links: false,
            max_file_size: 10_485_760,
        };
        assert_eq!(
            config.strategy,
            CompressionStrategy::SignatureWithDocstrings
        );
        assert_eq!(config.format, OutputFormat::Markdown);
        assert_eq!(config.max_file_size, 10_485_760);
    }

    #[test]
    fn test_compression_strategy_partial_eq() {
        assert_eq!(
            CompressionStrategy::SignatureOnly,
            CompressionStrategy::SignatureOnly
        );
        assert_ne!(
            CompressionStrategy::SignatureOnly,
            CompressionStrategy::SignatureWithDocstrings
        );
        assert_ne!(
            CompressionStrategy::SignatureOnly,
            CompressionStrategy::Minimal
        );
    }

    #[test]
    fn test_output_format_partial_eq() {
        assert_eq!(OutputFormat::Markdown, OutputFormat::Markdown);
        assert_ne!(OutputFormat::Markdown, OutputFormat::Xml);
        assert_ne!(OutputFormat::Markdown, OutputFormat::Raw);
    }

    #[test]
    fn test_format_output_token_count_includes_wrapper() {
        // Test that format_output adds wrapper overhead
        crate::tokenizer::init_tokenizer().unwrap();
        let raw = "fn main() {}";
        let md = format_output(raw, OutputFormat::Markdown);
        let xml = format_output(raw, OutputFormat::Xml);

        // Markdown adds ```\n and \n``` = ~4 tokens overhead
        // XML adds <compressed-context>\n and \n</compressed-context> = ~6 tokens overhead
        let raw_tokens = crate::tokenizer::count_tokens(raw).unwrap();
        let md_tokens = crate::tokenizer::count_tokens(&md).unwrap();
        let xml_tokens = crate::tokenizer::count_tokens(&xml).unwrap();

        assert!(md_tokens > raw_tokens, "Markdown wrapper should add tokens");
        assert!(xml_tokens > raw_tokens, "XML wrapper should add tokens");
        assert!(
            xml_tokens > md_tokens,
            "XML wrapper typically larger than Markdown"
        );
    }

    #[test]
    fn test_prune_with_formatting_counter_respects_budget() {
        // Test that prune_with_counter with formatting-aware counter
        // produces output that fits within budget after formatting
        crate::tokenizer::init_tokenizer().unwrap();
        use crate::budget::{BudgetItem, prune_with_counter};

        let items = vec![
            BudgetItem {
                key: "file1.rs",
                full_text: "fn main() { println!(\"hello\"); }",
                signature_text: "fn main() {}",
                priority: 1.0,
            },
            BudgetItem {
                key: "file2.rs",
                full_text: "fn foo() { return 42; }",
                signature_text: "fn foo() {}",
                priority: 0.5,
            },
        ];

        let max_tokens = 50;
        let format = OutputFormat::Markdown;

        // Use formatting-aware counter
        let result = prune_with_counter(&items, max_tokens, |candidate| {
            let formatted = format_output(candidate, format);
            crate::tokenizer::count_tokens(&formatted)
        })
        .unwrap();

        // Final formatted output should fit within budget
        let final_output = format_output(&result.text, format);
        let final_tokens = crate::tokenizer::count_tokens(&final_output).unwrap();
        assert!(
            final_tokens <= max_tokens,
            "Final output ({final_tokens} tokens) should fit within budget ({max_tokens})"
        );
    }

    #[test]
    fn test_prune_with_formatting_counter_xml_respects_budget() {
        crate::tokenizer::init_tokenizer().unwrap();
        use crate::budget::{BudgetItem, prune_with_counter};

        let items = vec![
            BudgetItem {
                key: "file1.rs",
                full_text: "fn main() { println!(\"hello\"); }",
                signature_text: "fn main() {}",
                priority: 1.0,
            },
            BudgetItem {
                key: "file2.rs",
                full_text: "fn foo() { return 42; }",
                signature_text: "fn foo() {}",
                priority: 0.5,
            },
        ];

        let max_tokens = 50;
        let format = OutputFormat::Xml;

        // Use formatting-aware counter
        let result = prune_with_counter(&items, max_tokens, |candidate| {
            let formatted = format_output(candidate, format);
            crate::tokenizer::count_tokens(&formatted)
        })
        .unwrap();

        // Final formatted output should fit within budget
        let final_output = format_output(&result.text, format);
        let final_tokens = crate::tokenizer::count_tokens(&final_output).unwrap();
        assert!(
            final_tokens <= max_tokens,
            "Final XML output ({final_tokens} tokens) should fit within budget ({max_tokens})"
        );
    }

    #[tokio::test]
    async fn test_mcp_jsonrpc_compress_repo_success() {
        // Test MCP compress_repo tool via actual JSON-RPC over in-memory transport
        use rmcp::{ServiceExt, model::CallToolRequestParam, serve_client};

        crate::tokenizer::init_tokenizer().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();

        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    println!(\"Hello from main\");\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
        )
        .unwrap();

        // Create server
        let server = AstTrimMcpServer::new("ast-trim".to_string());

        // Create in-memory duplex transport using tokio::io::duplex (implements AsyncRead + AsyncWrite)
        let (server_stream, client_stream) = tokio::io::duplex(4096);

        // Keep the server service alive until the client closes its transport.
        let server_handle = tokio::spawn(async move {
            if let Ok(service) = server.serve(server_stream).await {
                let _ = service.waiting().await;
            }
        });

        // Start client using serve_client (forces RoleClient) with the other end of the duplex
        let client_service = serve_client((), client_stream).await.unwrap();

        // List tools to verify compress_repo is exposed (initialization is done by serve_client)
        let tools_result = client_service.peer().list_tools(Default::default()).await;
        assert!(tools_result.is_ok());
        let tools = tools_result.unwrap();
        assert!(tools.tools.iter().any(|t| t.name == "compress_repo"));

        // The tool schema must advertise the kebab-case config field name.
        // `max-tokens` lives under the JSON Schema `properties` object.
        let compress_tool = tools
            .tools
            .iter()
            .find(|t| t.name == "compress_repo")
            .expect("compress_repo tool to be advertised");
        let properties = compress_tool
            .input_schema
            .get("properties")
            .and_then(|value| value.as_object())
            .expect("tool schema to have a `properties` object");
        assert!(
            properties.contains_key("max-tokens"),
            "tool schema should advertise the `max-tokens` config field"
        );

        // Call compress_repo tool
        let tool_result = client_service
            .peer()
            .call_tool(CallToolRequestParam {
                name: "compress_repo".into(),
                arguments: serde_json::json!({
                    "repo": root.to_string_lossy(),
                    "max-tokens": 500,
                    "target": ["src/main.rs"],
                    "strategy": "signature-with-docstrings",
                    "format": "markdown"
                })
                .as_object()
                .cloned(),
            })
            .await;

        assert!(
            tool_result.is_ok(),
            "Tool call failed: {:?}",
            tool_result.err()
        );

        let result = tool_result.unwrap();
        assert_eq!(result.is_error, Some(false));
        assert!(!result.content.is_empty());

        // Parse the JSON result - Content is Annotated<RawContent>, RawContent::Text holds the JSON string
        let content = &result.content[0];
        let json_text = match &content.raw {
            rmcp::model::RawContent::Text(text_content) => text_content.text.clone(),
            _ => panic!("Expected JSON text content"),
        };

        let parsed: CompressRepoResult = serde_json::from_str(&json_text).unwrap();
        assert!(parsed.budget_respected);
        assert!(parsed.token_count <= 500);
        assert!(parsed.files_processed > 0);
        assert!(parsed.targets_full > 0);
        assert!(parsed.output.contains("fn main()"));
        assert!(parsed.output.contains("Hello from main"));

        // Close the client transport and wait for both services to shut down.
        client_service.cancel().await.unwrap();
        server_handle.await.unwrap();
    }

    /// Shared helper: spin the MCP server over an in-memory duplex transport and
    /// call `compress_repo` with the given JSON arguments. Returns the raw
    /// `Result<CallToolResult, rmcp::Error>` so callers can assert success or
    /// error conditions (server errors surface as `Err`).
    async fn mcp_call_compress(
        arguments: serde_json::Value,
    ) -> std::result::Result<rmcp::model::CallToolResult, rmcp::ServiceError> {
        use rmcp::{ServiceExt, model::CallToolRequestParam, serve_client};

        crate::tokenizer::init_tokenizer().unwrap();

        let server = AstTrimMcpServer::new("ast-trim".to_string());
        let (server_stream, client_stream) = tokio::io::duplex(4096);
        let server_handle = tokio::spawn(async move {
            if let Ok(service) = server.serve(server_stream).await {
                let _ = service.waiting().await;
            }
        });
        let client_service = serve_client((), client_stream).await.unwrap();

        let result = client_service
            .peer()
            .call_tool(CallToolRequestParam {
                name: "compress_repo".into(),
                arguments: arguments.as_object().cloned(),
            })
            .await;

        // Tear down: cancel client, wait for server to finish.
        let _ = client_service.cancel().await;
        let _ = server_handle.await;
        result
    }

    #[tokio::test]
    async fn test_mcp_jsonrpc_unknown_config_field_rejected() {
        // `deny_unknown_fields` must cause a typoed/unknown budget field to be
        // rejected instead of silently defaulting.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();

        let result = mcp_call_compress(serde_json::json!({
            "repo": root.to_string_lossy(),
            "max-tokens": 500,
            "target": ["src/main.rs"],
            "not-a-real-field": true,
        }))
        .await;

        assert!(
            result.is_err(),
            "unknown config field must be rejected: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_mcp_jsonrpc_missing_target_rejected() {
        // A requested target that does not exist in the repository is rejected.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();

        let result = mcp_call_compress(serde_json::json!({
            "repo": root.to_string_lossy(),
            "max-tokens": 500,
            "target": ["src/nonexistent.rs"],
        }))
        .await;

        assert!(
            result.is_err(),
            "missing target must be rejected: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_mcp_jsonrpc_target_budget_exceeded() {
        // A target too large for the budget is rejected (target budget exceeded).
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let large_content = "fn main() {\n".repeat(500) + "}\n";
        std::fs::write(root.join("src/main.rs"), large_content).unwrap();

        let result = mcp_call_compress(serde_json::json!({
            "repo": root.to_string_lossy(),
            "max-tokens": 10,
            "target": ["src/main.rs"],
        }))
        .await;

        assert!(
            result.is_err(),
            "over-budget target must be rejected: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_mcp_jsonrpc_dot_slash_target_resolves() {
        // A target written with a leading `./` must still resolve to the file.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/main.rs"),
            "fn main() { println!(\"hi\"); }\n",
        )
        .unwrap();

        let result = mcp_call_compress(serde_json::json!({
            "repo": root.to_string_lossy(),
            "max-tokens": 500,
            "target": ["./src/main.rs"],
        }))
        .await
        .expect("./-prefixed target must resolve");

        assert_eq!(
            result.is_error,
            Some(false),
            "./-prefixed target must resolve: {:?}",
            result
        );
        let content = &result.content[0];
        let json_text = match &content.raw {
            rmcp::model::RawContent::Text(text_content) => text_content.text.clone(),
            _ => panic!("Expected JSON text content"),
        };
        let parsed: CompressRepoResult = serde_json::from_str(&json_text).unwrap();
        assert!(parsed.budget_respected);
        assert!(parsed.output.contains("fn main()"));
        assert_eq!(parsed.targets_full, 1);
    }

    #[tokio::test]
    async fn test_mcp_jsonrpc_root_escaping_target_rejected() {
        // A target escaping the repository root is rejected as a typed error.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();

        let result = mcp_call_compress(serde_json::json!({
            "repo": root.to_string_lossy(),
            "max-tokens": 500,
            "target": ["../escape.rs"],
        }))
        .await;

        assert!(
            result.is_err(),
            "root-escaping target must be rejected: {:?}",
            result
        );
    }

    #[test]
    fn test_run_compression_post_prune_counts_omit_dependencies() {
        // `targets_full`/`dependencies_compressed` must reflect files actually
        // included in the output after pruning, not those merely considered.
        crate::tokenizer::init_tokenizer().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/main.rs"),
            "fn main() { println!(\"target\"); }\n",
        )
        .unwrap();
        // Two large dependencies that a small budget will omit.
        let large_dep = "pub fn large_dep() {\n".repeat(200) + "}\n";
        std::fs::write(root.join("src/dep1.rs"), &large_dep).unwrap();
        std::fs::write(root.join("src/dep2.rs"), &large_dep).unwrap();

        let result = run_compression(
            root.to_path_buf(),
            100, // fits the small target, omits both large dependencies
            vec![PathBuf::from("src/main.rs")],
            CompressionStrategy::SignatureWithDocstrings,
            OutputFormat::Markdown,
            vec![],
            false,
            10_485_760,
        )
        .unwrap();

        assert_eq!(result.targets_full, 1, "target must be included");
        assert_eq!(
            result.dependencies_compressed, 0,
            "dependencies omitted by budget must not be counted"
        );
        assert!(result.output.contains("fn main()"));
        assert!(!result.output.contains("large_dep"));
    }

    #[test]
    fn test_run_compression_post_prune_counts_include_one_dependency() {
        crate::tokenizer::init_tokenizer().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("src/dep.rs"), "pub fn dep() {}\n").unwrap();

        // Generous budget: target and its dependency both fit.
        let result = run_compression(
            root.to_path_buf(),
            500,
            vec![PathBuf::from("src/main.rs")],
            CompressionStrategy::SignatureWithDocstrings,
            OutputFormat::Markdown,
            vec![],
            false,
            10_485_760,
        )
        .unwrap();

        assert_eq!(result.targets_full, 1);
        assert_eq!(result.dependencies_compressed, 1);
    }

    #[cfg(unix)]
    #[test]
    fn test_run_compression_non_utf8_target_round_trip() {
        // Non-UTF-8 paths (possible on Unix) must preserve path identity
        // exactly via stable index keys, not lossy to_string_lossy round-trips.
        use std::os::unix::ffi::OsStrExt;

        crate::tokenizer::init_tokenizer().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let non_utf8_rel = std::ffi::OsStr::from_bytes(b"src/\xff\xfe_main.rs");
        std::fs::write(root.join(non_utf8_rel), "fn main() {}\n").unwrap();

        let result = run_compression(
            root.to_path_buf(),
            500,
            vec![PathBuf::from(non_utf8_rel)],
            CompressionStrategy::SignatureWithDocstrings,
            OutputFormat::Markdown,
            vec![],
            false,
            10_485_760,
        );

        assert!(
            result.is_ok(),
            "non-UTF-8 target must round-trip without lossy conversion: {:?}",
            result.err()
        );
        let result = result.unwrap();
        assert_eq!(result.targets_full, 1);
        assert_eq!(result.dependencies_compressed, 0);
    }

    #[tokio::test]
    async fn test_mcp_jsonrpc_post_prune_counts_omit_dependencies() {
        // End-to-end JSON-RPC: a small budget omits dependencies, and the
        // result counters reflect post-prune inclusion.
        use rmcp::{ServiceExt, model::CallToolRequestParam, serve_client};

        crate::tokenizer::init_tokenizer().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/main.rs"),
            "fn main() { println!(\"target\"); }\n",
        )
        .unwrap();
        let large_dep = "pub fn large_dep() {\n".repeat(200) + "}\n";
        std::fs::write(root.join("src/dep1.rs"), &large_dep).unwrap();
        std::fs::write(root.join("src/dep2.rs"), &large_dep).unwrap();

        let server = AstTrimMcpServer::new("ast-trim".to_string());
        let (server_stream, client_stream) = tokio::io::duplex(4096);
        let server_handle = tokio::spawn(async move {
            if let Ok(service) = server.serve(server_stream).await {
                let _ = service.waiting().await;
            }
        });
        let client_service = serve_client((), client_stream).await.unwrap();

        let result = client_service
            .peer()
            .call_tool(CallToolRequestParam {
                name: "compress_repo".into(),
                arguments: serde_json::json!({
                    "repo": root.to_string_lossy(),
                    "max-tokens": 100,
                    "target": ["src/main.rs"],
                })
                .as_object()
                .cloned(),
            })
            .await
            .expect("compress_repo call to complete over transport");

        let _ = client_service.cancel().await;
        let _ = server_handle.await;

        assert_eq!(
            result.is_error,
            Some(false),
            "small-budget request must succeed: {:?}",
            result
        );
        let content = &result.content[0];
        let json_text = match &content.raw {
            rmcp::model::RawContent::Text(text_content) => text_content.text.clone(),
            _ => panic!("Expected JSON text content"),
        };
        let parsed: CompressRepoResult = serde_json::from_str(&json_text).unwrap();
        assert_eq!(parsed.targets_full, 1);
        assert_eq!(parsed.dependencies_compressed, 0);
        assert!(parsed.output.contains("fn main()"));
        assert!(!parsed.output.contains("large_dep"));
    }
}
