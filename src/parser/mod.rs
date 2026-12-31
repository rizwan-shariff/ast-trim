//! Tree-sitter based source parsing and AST-aware compression.
//!
//! The parser module provides a small language-agnostic model ([`ParsedFile`],
//! [`ParsedItem`]) populated by per-language tree-sitter queries. Two things are
//! supported for every language:
//!
//! 1. **Extraction** — locate declarations (functions, methods, classes, types,
//!    imports, ...) together with their signature, body and docstring. Items
//!    are returned as a tree so nested declarations (methods in classes/impls,
//!    functions in modules) keep their qualified names.
//! 2. **Compression** — collapse implementation bodies to a short placeholder
//!    while keeping signatures (and optionally docstrings). Full mode returns
//!    the original source byte-for-byte.
//!
//! Tree-sitter is error tolerant: malformed or partial source never panics and
//! never prevents extraction of the declarations that *could* be parsed. In
//! that case [`ParsedFile::has_syntax_errors`] is `true`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use tree_sitter::{Node, StreamingIterator};

use crate::error::{AstTrimError, Result};
use crate::walker::Language;

pub mod python;
pub mod rust;
pub mod typescript;

/// How much detail to emit when rendering a parsed file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompressionMode {
    /// Emit the original source unchanged.
    Full,
    /// Emit declarations without implementation bodies or docstrings.
    SignatureOnly,
    /// Emit declarations without implementation bodies, keeping docstrings.
    SignatureWithDocstrings,
}

impl CompressionMode {
    /// Whether docstrings should be kept in the rendered output.
    pub fn keeps_docstrings(self) -> bool {
        matches!(self, Self::SignatureWithDocstrings)
    }

    /// Whether implementation bodies should be collapsed.
    pub fn collapses_bodies(self) -> bool {
        !matches!(self, Self::Full)
    }
}

/// High-level category of a declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemKind {
    /// Free function or function declaration.
    Function,
    /// Method or associated function (belongs to a class, impl or trait).
    Method,
    /// Class definition (Python / TypeScript).
    Class,
    /// Struct or union definition (Rust).
    Struct,
    /// Enum definition.
    Enum,
    /// Trait definition (Rust).
    Trait,
    /// Trait or inherent impl block (Rust).
    Impl,
    /// Interface declaration (TypeScript).
    Interface,
    /// Type alias.
    TypeAlias,
    /// Constant item.
    Const,
    /// Static item (Rust).
    Static,
    /// Module, namespace or foreign module.
    Module,
    /// Macro definition (Rust).
    Macro,
    /// Import / use declaration.
    Import,
}

impl ItemKind {
    /// Whether this kind typically owns nested declarations.
    pub fn is_container(self) -> bool {
        matches!(
            self,
            Self::Class | Self::Impl | Self::Trait | Self::Interface | Self::Module
        )
    }
}

/// A declaration extracted from source code.
///
/// String fields own the retained slices of the original source. Byte offsets
/// point into the original file so callers can map nodes back to source ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedItem {
    /// Unqualified declaration name (e.g. `new`).
    pub name: String,
    /// Parent-qualified name (e.g. `Point<T>::new` or `Shape.area`).
    pub qualified_name: String,
    /// Declaration category.
    pub kind: ItemKind,
    /// Declaration header without the body or docstring.
    pub signature: String,
    /// Cleaned docstring / doc comment, if any.
    pub doc: Option<String>,
    /// Full source text of the declaration (including body).
    pub text: String,
    /// Byte offset where the declaration starts.
    pub start_byte: usize,
    /// Byte offset where the declaration ends.
    pub end_byte: usize,
    /// Nested declarations contained by this declaration.
    pub children: Vec<ParsedItem>,
}

impl ParsedItem {
    /// Flatten this item and all descendants in depth-first order.
    pub fn flatten(&self) -> Vec<&ParsedItem> {
        let mut out = Vec::new();
        self.collect_into(&mut out);
        out
    }

    fn collect_into<'a>(&'a self, out: &mut Vec<&'a ParsedItem>) {
        out.push(self);
        for child in &self.children {
            child.collect_into(out);
        }
    }
}

/// Result of parsing one source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFile {
    language: Language,
    source: String,
    /// Top-level declarations extracted from the file.
    pub items: Vec<ParsedItem>,
    /// Module-level docstring, when the language supports one.
    pub module_doc: Option<String>,
    /// `true` if tree-sitter reported `ERROR` or `MISSING` nodes.
    pub has_syntax_errors: bool,
}

impl ParsedFile {
    fn new(
        language: Language,
        source: String,
        items: Vec<ParsedItem>,
        module_doc: Option<String>,
        has_syntax_errors: bool,
    ) -> Self {
        Self {
            language,
            source,
            items,
            module_doc,
            has_syntax_errors,
        }
    }

    /// Language this file was parsed as.
    pub fn language(&self) -> Language {
        self.language
    }

    /// Original source text.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Flatten all top-level items and their descendants.
    pub fn all_items(&self) -> Vec<&ParsedItem> {
        let mut out = Vec::new();
        for item in &self.items {
            item.collect_into(&mut out);
        }
        out
    }

    /// Render the file at the requested detail level.
    ///
    /// [`CompressionMode::Full`] returns the original source unchanged. The
    /// signature modes re-parse the stored source so callers do not pay for a
    /// syntax tree they may never need.
    pub fn render(&self, mode: CompressionMode) -> Result<String> {
        if mode == CompressionMode::Full {
            return Ok(self.source.to_owned());
        }
        compress_source(self.language, &self.source, mode)
    }
}

/// A language-specific tree-sitter parser backend.
pub trait LanguageParser: Send + Sync {
    /// Language handled by this parser.
    fn language(&self) -> Language;
    /// Tree-sitter grammar used by this parser.
    fn ts_language(&self) -> tree_sitter::Language;
    /// S-expression query locating declarations.
    fn query(&self) -> &'static str;
    /// Parse `source` and extract its declarations.
    fn parse(&self, source: &str) -> Result<ParsedFile>;
    /// Compress `source` to the requested detail level.
    fn compress(&self, source: &str, mode: CompressionMode) -> Result<String>;
}

/// Parse `source` as `language` and extract declarations.
///
/// JavaScript/JSX are not handled by this module and return
/// [`AstTrimError::UnsupportedLanguage`].
pub fn parse_source(language: Language, source: &str) -> Result<ParsedFile> {
    match language {
        Language::Rust => rust::RustParser.parse(source),
        Language::Python => python::PythonParser.parse(source),
        Language::TypeScript => typescript::TypeScriptParser::typescript().parse(source),
        Language::TSX => typescript::TypeScriptParser::tsx().parse(source),
        Language::JavaScript | Language::JSX => Err(unsupported_language(language)),
    }
}

/// Parse `source` as `language` and render it at `mode`.
pub fn compress_source(language: Language, source: &str, mode: CompressionMode) -> Result<String> {
    match language {
        Language::Rust => rust::RustParser.compress(source, mode),
        Language::Python => python::PythonParser.compress(source, mode),
        Language::TypeScript => typescript::TypeScriptParser::typescript().compress(source, mode),
        Language::TSX => typescript::TypeScriptParser::tsx().compress(source, mode),
        Language::JavaScript | Language::JSX => Err(unsupported_language(language)),
    }
}

/// Read `path` and parse it as `language`.
///
/// I/O errors are returned as [`AstTrimError::Io`]; parse errors carry the
/// original path.
pub fn parse_file(path: &Path, language: Language) -> Result<ParsedFile> {
    let source = std::fs::read_to_string(path).map_err(AstTrimError::Io)?;
    parse_source(language, &source).map_err(|err| match err {
        AstTrimError::Parse { message, .. } => AstTrimError::Parse {
            path: path.to_path_buf(),
            message,
        },
        AstTrimError::UnsupportedLanguage {
            language: lang_name,
            ..
        } => AstTrimError::UnsupportedLanguage {
            path: path.to_path_buf(),
            language: lang_name,
        },
        other => other,
    })
}

// ---------------------------------------------------------------------------
// Shared helpers used by the per-language parsers
// ---------------------------------------------------------------------------

/// Build a parse error for in-memory input.
pub(crate) fn parse_error(message: impl Into<String>) -> AstTrimError {
    AstTrimError::Parse {
        path: PathBuf::from("<memory>"),
        message: message.into(),
    }
}

fn unsupported_language(language: Language) -> AstTrimError {
    AstTrimError::UnsupportedLanguage {
        path: PathBuf::from("<memory>"),
        language: language.tree_sitter_name().to_owned(),
    }
}

/// Borrow the source text covered by `node`.
pub(crate) fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source.get(node.byte_range()).unwrap_or("")
}

/// Parse `source` with the given tree-sitter grammar.
pub(crate) fn parse_tree(
    ts_language: &tree_sitter::Language,
    source: &str,
) -> Result<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(ts_language)
        .map_err(|err| parse_error(format!("failed to load tree-sitter grammar: {err}")))?;
    parser
        .parse(source, None)
        .ok_or_else(|| parse_error("tree-sitter returned no syntax tree"))
}

/// Lookup key for a syntax node: byte range plus grammar symbol id.
///
/// The kind id is required because some wrappers share an identical byte range
/// with their child (for example TypeScript `expression_statement` wrapping
/// `internal_module`).
pub(crate) type NodeKey = (usize, usize, u16);

/// Stable key for `node` within one syntax tree.
pub(crate) fn node_key(node: Node<'_>) -> NodeKey {
    (node.start_byte(), node.end_byte(), node.kind_id())
}

/// Run a declaration query and map each captured node to a kind.
pub(crate) fn collect_query_kinds(
    ts_language: &tree_sitter::Language,
    query_source: &str,
    root: Node<'_>,
    source: &str,
) -> Result<HashMap<NodeKey, ItemKind>> {
    let query = tree_sitter::Query::new(ts_language, query_source)
        .map_err(|err| parse_error(format!("invalid parser query: {err}")))?;
    let mut cursor = tree_sitter::QueryCursor::new();
    let mut matches = cursor.matches(&query, root, source.as_bytes());
    let mut kinds = HashMap::new();
    while let Some(query_match) = matches.next() {
        for capture in query_match.captures {
            let Some(name) = query.capture_names().get(capture.index as usize) else {
                continue;
            };
            if let Some(kind) = item_kind_from_capture(name) {
                kinds.insert(node_key(capture.node), kind);
            }
        }
    }
    Ok(kinds)
}

fn item_kind_from_capture(name: &str) -> Option<ItemKind> {
    match name {
        "function" => Some(ItemKind::Function),
        "method" => Some(ItemKind::Method),
        "class" => Some(ItemKind::Class),
        "struct" => Some(ItemKind::Struct),
        "enum" => Some(ItemKind::Enum),
        "trait" => Some(ItemKind::Trait),
        "impl" => Some(ItemKind::Impl),
        "interface" => Some(ItemKind::Interface),
        "type_alias" => Some(ItemKind::TypeAlias),
        "const" => Some(ItemKind::Const),
        "static" => Some(ItemKind::Static),
        "module" => Some(ItemKind::Module),
        "macro" => Some(ItemKind::Macro),
        "import" => Some(ItemKind::Import),
        _ => None,
    }
}

/// Look up a kind for a node.
pub(crate) fn kind_for_node(
    kinds: &HashMap<NodeKey, ItemKind>,
    node: Node<'_>,
) -> Option<ItemKind> {
    kinds.get(&node_key(node)).copied()
}

/// Compute the signature slice for an item given its anchor start, optional
/// body and anchor end.
pub(crate) fn signature_slice(
    source: &str,
    start_byte: usize,
    body: Option<Node<'_>>,
    end_byte: usize,
) -> String {
    let end = body
        .map(|node| node.start_byte())
        .filter(|body_start| *body_start >= start_byte && *body_start <= end_byte)
        .unwrap_or(end_byte);
    source
        .get(start_byte..end)
        .unwrap_or("")
        .trim_end()
        .to_owned()
}

/// Build the qualified name from an optional parent path, separator and name.
pub(crate) fn qualify(parent: Option<&str>, separator: &str, name: &str) -> String {
    match parent {
        Some(parent) if !parent.is_empty() => format!("{parent}{separator}{name}"),
        _ => name.to_owned(),
    }
}

/// A single byte-range replacement used to render compressed source.
pub(crate) struct Replacement {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

impl Replacement {
    pub(crate) fn new(start: usize, end: usize, text: impl Into<String>) -> Self {
        Self {
            start,
            end,
            text: text.into(),
        }
    }
}

/// Apply non-overlapping replacements to `source`.
///
/// Replacements are sorted by start offset. Out-of-bounds or overlapping
/// replacements are ignored defensively so malformed trees never panic.
pub(crate) fn apply_replacements(source: &str, mut replacements: Vec<Replacement>) -> String {
    replacements.sort_by_key(|replacement| (replacement.start, replacement.end));
    let mut output = String::with_capacity(source.len());
    let mut cursor = 0usize;
    for replacement in replacements {
        if replacement.start < cursor
            || replacement.start > replacement.end
            || replacement.end > source.len()
        {
            continue;
        }
        if let Some(segment) = source.get(cursor..replacement.start) {
            output.push_str(segment);
        }
        output.push_str(&replacement.text);
        cursor = replacement.end;
    }
    if let Some(rest) = source.get(cursor..) {
        output.push_str(rest);
    }
    output
}

/// Count newline characters in the gap between two byte offsets.
pub(crate) fn newlines_between(source: &str, from: usize, to: usize) -> usize {
    source
        .get(from..to)
        .map(|gap| gap.bytes().filter(|byte| *byte == b'\n').count())
        .unwrap_or(0)
}

/// Return `true` when `text` starts with one of the Rust outer doc markers.
pub(crate) fn is_rust_outer_doc(text: &str) -> bool {
    (text.starts_with("///") && !text.starts_with("////"))
        || (text.starts_with("/**") && !text.starts_with("/***"))
}

/// Return `true` when `text` is a TypeScript JSDoc comment.
pub(crate) fn is_jsdoc(text: &str) -> bool {
    text.starts_with("/**") && !text.starts_with("/***")
}

/// Signature of a language-specific item extraction callback.
pub(crate) type ExtractFn =
    fn(&str, Node<'_>, &tree_sitter::Language) -> Result<(Vec<ParsedItem>, Option<String>)>;

/// Parse a source file with a language-specific tree and query.
pub(crate) fn parse_with(
    language: Language,
    ts_language: tree_sitter::Language,
    source: &str,
    extract: ExtractFn,
) -> Result<ParsedFile> {
    let tree = parse_tree(&ts_language, source)?;
    let root = tree.root_node();
    let (items, module_doc) = extract(source, root, &ts_language)?;
    let has_syntax_errors = root.has_error();
    // Justification: ParsedFile owns its source so `render` can re-parse
    // without borrowing the caller's buffer.
    let owned_source = source.to_owned();
    Ok(ParsedFile::new(
        language,
        owned_source,
        items,
        module_doc,
        has_syntax_errors,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn compression_mode_helpers() {
        assert!(!CompressionMode::Full.collapses_bodies());
        assert!(CompressionMode::SignatureOnly.collapses_bodies());
        assert!(CompressionMode::SignatureWithDocstrings.collapses_bodies());
        assert!(!CompressionMode::SignatureOnly.keeps_docstrings());
        assert!(CompressionMode::SignatureWithDocstrings.keeps_docstrings());
    }

    #[test]
    fn unsupported_languages_return_typed_error() {
        for language in [Language::JavaScript, Language::JSX] {
            let err = parse_source(language, "function f() {}").unwrap_err();
            assert!(matches!(err, AstTrimError::UnsupportedLanguage { .. }));
            let err =
                compress_source(language, "function f() {}", CompressionMode::Full).unwrap_err();
            assert!(matches!(err, AstTrimError::UnsupportedLanguage { .. }));
        }
    }

    #[test]
    fn parse_file_missing_path_is_io_error() {
        let missing = std::env::temp_dir().join("ast-trim-parser-missing-file.rs");
        let err = parse_file(&missing, Language::Rust).unwrap_err();
        assert!(matches!(err, AstTrimError::Io(_)));
    }

    #[test]
    fn parse_file_reads_and_parses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.py");
        std::fs::write(&path, "def answer():\n    return 42\n").unwrap();
        let parsed = parse_file(&path, Language::Python).unwrap();
        assert_eq!(parsed.language(), Language::Python);
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].name, "answer");
        assert!(!parsed.has_syntax_errors);
    }

    #[test]
    fn parse_error_uses_memory_path() {
        let err = parse_error("boom");
        match err {
            AstTrimError::Parse { path, message } => {
                assert_eq!(path, PathBuf::from("<memory>"));
                assert_eq!(message, "boom");
            }
            other => assert!(matches!(other, AstTrimError::Parse { .. })),
        }
    }

    #[test]
    fn apply_replacements_handles_overlaps_and_invalid_ranges() {
        let source = "abcdef";
        let out = apply_replacements(
            source,
            vec![
                Replacement::new(1, 3, "X"),
                // Overlaps the first replacement and is skipped.
                Replacement::new(2, 5, "OVERLAP"),
                Replacement::new(4, 5, "Y"),
                // Out of bounds and skipped.
                Replacement::new(10, 12, "BAD"),
            ],
        );
        assert_eq!(out, "aXdYf");
    }

    #[test]
    fn apply_replacements_keeps_boundaries_valid() {
        let source = "αβγ";
        let out = apply_replacements(source, vec![Replacement::new(2, 4, "[beta]")]);
        assert_eq!(out, "α[beta]γ");
    }

    #[test]
    fn signature_slice_uses_body_start_when_present() {
        let source = "fn f() { 1 }";
        let lang = rust::ts_language();
        let tree = parse_tree(&lang, source).unwrap();
        let root = tree.root_node();
        let mut cursor = root.walk();
        let func = root.named_children(&mut cursor).next().unwrap();
        let body = func.child_by_field_name("body");
        assert_eq!(signature_slice(source, 0, body, func.end_byte()), "fn f()");
        assert_eq!(
            signature_slice(source, 0, None, func.end_byte()),
            "fn f() { 1 }"
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn full_mode_roundtrips_arbitrary_source(source in ".*") {
            for language in [
                Language::Rust,
                Language::Python,
                Language::TypeScript,
                Language::TSX,
            ] {
                let rendered = compress_source(language, &source, CompressionMode::Full)
                    .expect("full mode should never fail");
                prop_assert_eq!(&rendered, &source);
            }
        }

        #[test]
        fn parsing_arbitrary_source_never_panics(source in ".*") {
            for language in [
                Language::Rust,
                Language::Python,
                Language::TypeScript,
                Language::TSX,
            ] {
                let parsed = parse_source(language, &source)
                    .expect("tree-sitter parsing should be error tolerant");
                for item in parsed.all_items() {
                    prop_assert!(item.start_byte <= item.end_byte);
                    prop_assert!(item.end_byte <= source.len());
                    prop_assert!(source.is_char_boundary(item.start_byte));
                    prop_assert!(source.is_char_boundary(item.end_byte));
                    prop_assert_eq!(
                        source.get(item.start_byte..item.end_byte),
                        Some(item.text.as_str())
                    );
                }
                for mode in [
                    CompressionMode::SignatureOnly,
                    CompressionMode::SignatureWithDocstrings,
                ] {
                    let first = compress_source(language, &source, mode)
                        .expect("signature compression should be error tolerant");
                    let second = compress_source(language, &source, mode)
                        .expect("signature compression should be error tolerant");
                    prop_assert_eq!(first, second);
                }
            }
        }
    }
}
