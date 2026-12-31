//! Rust parser backend (tree-sitter-rust).
//!
//! Collapsible bodies are `function_item` blocks; data definitions (structs,
//! enums, unions), constants, trait signatures and type aliases stay intact.
//! Doc comments (`///`, `/** ... */`) are extracted as docstrings and removed
//! in [`CompressionMode::SignatureOnly`].

use std::collections::HashMap;

use tree_sitter::Node;

use super::{
    CompressionMode, ItemKind, LanguageParser, NodeKey, ParsedFile, ParsedItem, Replacement,
    apply_replacements, collect_query_kinds, is_rust_outer_doc, kind_for_node, newlines_between,
    node_text, parse_tree, parse_with, qualify, signature_slice,
};
use crate::error::Result;
use crate::walker::Language;

/// S-expression query locating Rust declarations.
pub const QUERY: &str = r#"
(function_item) @function
(function_signature_item) @method
(struct_item) @struct
(enum_item) @enum
(union_item) @struct
(trait_item) @trait
(impl_item) @impl
(mod_item) @module
(foreign_mod_item) @module
(const_item) @const
(static_item) @static
(type_item) @type_alias
(macro_definition) @macro
(use_declaration) @import
(extern_crate_declaration) @import
"#;

/// Tree-sitter grammar for Rust.
pub fn ts_language() -> tree_sitter::Language {
    tree_sitter_rust::LANGUAGE.into()
}

/// Stateless Rust parser implementing [`LanguageParser`].
#[derive(Debug, Clone, Copy, Default)]
pub struct RustParser;

impl LanguageParser for RustParser {
    fn language(&self) -> Language {
        Language::Rust
    }

    fn ts_language(&self) -> tree_sitter::Language {
        ts_language()
    }

    fn query(&self) -> &'static str {
        QUERY
    }

    fn parse(&self, source: &str) -> Result<ParsedFile> {
        parse_with(Language::Rust, ts_language(), source, extract_items)
    }

    fn compress(&self, source: &str, mode: CompressionMode) -> Result<String> {
        compress_impl(source, mode)
    }
}

fn compress_impl(source: &str, mode: CompressionMode) -> Result<String> {
    if mode == CompressionMode::Full {
        return Ok(source.to_owned());
    }
    let ts_lang = ts_language();
    let tree = parse_tree(&ts_lang, source)?;
    let mut replacements = Vec::new();
    collect_replacements(tree.root_node(), source, mode, &mut replacements);
    Ok(apply_replacements(source, replacements))
}

fn collect_replacements(
    node: Node<'_>,
    source: &str,
    mode: CompressionMode,
    replacements: &mut Vec<Replacement>,
) {
    let kind = node.kind();

    if kind == "function_item"
        && let Some(body) = node.child_by_field_name("body")
        && body.kind() == "block"
    {
        replacements.push(Replacement::new(
            body.start_byte(),
            body.end_byte(),
            "{ /* ... */ }",
        ));
        // The body is gone; never descend into it (nested items would overlap).
        return;
    }

    if mode == CompressionMode::SignatureOnly && (kind == "line_comment" || kind == "block_comment")
    {
        let text = node_text(node, source);
        if is_doc_comment(text) {
            replacements.push(Replacement::new(node.start_byte(), node.end_byte(), ""));
            return;
        }
    }

    let mut cursor = node.walk();
    let children: Vec<_> = node.named_children(&mut cursor).collect();
    for child in children {
        collect_replacements(child, source, mode, replacements);
    }
}

fn is_doc_comment(text: &str) -> bool {
    is_rust_outer_doc(text) || text.starts_with("//!") || text.starts_with("/*!")
}

pub(crate) fn extract_items(
    source: &str,
    root: Node<'_>,
    ts_language: &tree_sitter::Language,
) -> Result<(Vec<ParsedItem>, Option<String>)> {
    let kinds = collect_query_kinds(ts_language, QUERY, root, source)?;
    let module_doc = extract_module_doc(root, source);
    let mut items = Vec::new();
    extract_children(root, source, &kinds, None, None, &mut items);
    Ok((items, module_doc))
}

fn extract_module_doc(root: Node<'_>, source: &str) -> Option<String> {
    let mut collected = Vec::new();
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        let text = node_text(child, source);
        match child.kind() {
            "line_comment" if text.starts_with("//!") => {
                let stripped = text.strip_prefix("//!").unwrap_or("").trim_end();
                let stripped = stripped.strip_prefix(' ').unwrap_or(stripped);
                collected.push(stripped.to_owned());
            }
            "block_comment" if text.starts_with("/*!") => {
                if let Some(cleaned) = clean_block_doc(text) {
                    collected.push(cleaned);
                }
            }
            "line_comment" | "block_comment" | "attribute_item" | "inner_attribute_item" => {}
            _ => break,
        }
    }
    joined_non_empty(collected)
}

fn extract_children(
    container: Node<'_>,
    source: &str,
    kinds: &HashMap<NodeKey, ItemKind>,
    parent_qual: Option<&str>,
    parent_kind: Option<ItemKind>,
    out: &mut Vec<ParsedItem>,
) {
    let mut cursor = container.walk();
    let children: Vec<_> = container.named_children(&mut cursor).collect();
    for child in children {
        let Some(base_kind) = kind_for_node(kinds, child) else {
            continue;
        };
        let kind = if base_kind == ItemKind::Function
            && matches!(parent_kind, Some(ItemKind::Impl | ItemKind::Trait))
        {
            ItemKind::Method
        } else {
            base_kind
        };
        let mut item = build_item(child, kind, source, parent_qual);
        if kind.is_container()
            && let Some(body) = child.child_by_field_name("body")
        {
            let mut nested = Vec::new();
            extract_children(
                body,
                source,
                kinds,
                Some(&item.qualified_name),
                Some(kind),
                &mut nested,
            );
            item.children = nested;
        }
        out.push(item);
    }
}

fn build_item(
    node: Node<'_>,
    kind: ItemKind,
    source: &str,
    parent_qual: Option<&str>,
) -> ParsedItem {
    let name = item_name(node, kind, source);
    let body = node.child_by_field_name("body");
    let signature = signature_slice(source, node.start_byte(), body, node.end_byte());
    let doc = extract_doc(node, source);
    let text = node_text(node, source).to_owned();
    let qualified_name = qualify(parent_qual, "::", &name);
    ParsedItem {
        name,
        qualified_name,
        kind,
        signature,
        doc,
        text,
        start_byte: node.start_byte(),
        end_byte: node.end_byte(),
        children: Vec::new(),
    }
}

fn item_name(node: Node<'_>, kind: ItemKind, source: &str) -> String {
    match kind {
        ItemKind::Impl => node
            .child_by_field_name("type")
            .map(|ty| node_text(ty, source).trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "impl".to_owned()),
        ItemKind::Import => {
            let text = node_text(node, source);
            let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if collapsed.is_empty() {
                "<import>".to_owned()
            } else {
                collapsed
            }
        }
        _ => node
            .child_by_field_name("name")
            .map(|name| node_text(name, source).trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "<anonymous>".to_owned()),
    }
}

fn extract_doc(node: Node<'_>, source: &str) -> Option<String> {
    let mut collected: Vec<String> = Vec::new();
    let mut next_start = node.start_byte();
    let mut cursor = node.prev_named_sibling();
    while let Some(prev) = cursor {
        if newlines_between(source, prev.end_byte(), next_start) > 1 {
            break;
        }
        let text = node_text(prev, source);
        match prev.kind() {
            // Attributes may sit between a doc comment and the item.
            "attribute_item" => {
                next_start = prev.start_byte();
                cursor = prev.prev_named_sibling();
            }
            "line_comment" if is_rust_outer_doc(text) => {
                let stripped = text.strip_prefix("///").unwrap_or("").trim_end();
                let stripped = stripped.strip_prefix(' ').unwrap_or(stripped);
                collected.push(stripped.to_owned());
                next_start = prev.start_byte();
                cursor = prev.prev_named_sibling();
            }
            "block_comment" if is_rust_outer_doc(text) => {
                if let Some(cleaned) = clean_block_doc(text) {
                    collected.push(cleaned);
                }
                next_start = prev.start_byte();
                cursor = prev.prev_named_sibling();
            }
            _ => break,
        }
    }
    collected.reverse();
    joined_non_empty(collected)
}

fn clean_block_doc(text: &str) -> Option<String> {
    let inner = text
        .strip_prefix("/**")
        .or_else(|| text.strip_prefix("/*!"))?;
    let inner = inner.strip_suffix("*/").unwrap_or(inner);
    let lines: Vec<String> = inner
        .lines()
        .map(|line| {
            let trimmed = line.trim();
            let stripped = trimmed.strip_prefix('*').unwrap_or(trimmed).trim();
            stripped.to_owned()
        })
        .collect();
    joined_non_empty(lines)
}

fn joined_non_empty(lines: Vec<String>) -> Option<String> {
    let joined = lines.join("\n");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::compress_source;

    const SAMPLE: &str = r#"//! Module docs

use std::fmt;

/// A documented function.
/// Second line.
#[inline]
pub fn generic<T: Clone>(x: T) -> T
where
    T: fmt::Debug,
{
    let y = x;
    y
}

/// Point type.
struct Point<T> {
    x: T,
    y: T,
}

impl<T> Point<T> {
    /// Make a point.
    pub fn new(x: T, y: T) -> Self {
        Self { x, y }
    }

    fn hidden(&self) -> T {
        self.x.clone()
    }
}

enum Color {
    Red,
    Green,
}

trait Shape {
    fn area(&self) -> f64;

    fn label(&self) -> &'static str {
        "shape"
    }
}

const MAX: usize = 10;

mod inner {
    pub fn nested() {}
}
"#;

    #[test]
    fn query_compiles() {
        let lang = ts_language();
        let query = tree_sitter::Query::new(&lang, QUERY);
        assert!(query.is_ok(), "query error: {:?}", query.err());
    }

    #[test]
    fn extracts_line_inner_module_docs_without_consuming_item_docs() {
        let source = "//! Module docs.\n//! More details.\n/// Item docs.\npub fn item() {}\n";
        let parsed = parse_source_rust(source);

        assert_eq!(
            parsed.module_doc.as_deref(),
            Some("Module docs.\nMore details.")
        );
        assert_eq!(parsed.items[0].doc.as_deref(), Some("Item docs."));
    }

    #[test]
    fn extracts_block_inner_module_docs_without_consuming_item_docs() {
        let source =
            "/*!\n * Module docs.\n * More details.\n */\n/** Item docs. */\npub fn item() {}\n";
        let parsed = parse_source_rust(source);

        assert_eq!(
            parsed.module_doc.as_deref(),
            Some("Module docs.\nMore details.")
        );
        assert_eq!(parsed.items[0].doc.as_deref(), Some("Item docs."));
    }

    #[test]
    fn extracts_items_with_qualified_names() {
        let parsed = parse_source_rust(SAMPLE);
        let names: Vec<_> = parsed
            .items
            .iter()
            .map(|item| (item.qualified_name.as_str(), item.kind))
            .collect();
        assert!(names.contains(&("generic", ItemKind::Function)));
        assert!(names.contains(&("Point", ItemKind::Struct)));
        assert!(names.contains(&("Point<T>", ItemKind::Impl)));
        assert!(names.contains(&("Color", ItemKind::Enum)));
        assert!(names.contains(&("Shape", ItemKind::Trait)));
        assert!(names.contains(&("MAX", ItemKind::Const)));
        assert!(names.contains(&("inner", ItemKind::Module)));

        let impl_item = parsed
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Impl)
            .unwrap();
        let methods: Vec<_> = impl_item
            .children
            .iter()
            .map(|child| child.qualified_name.as_str())
            .collect();
        assert_eq!(methods, vec!["Point<T>::new", "Point<T>::hidden"]);
        assert!(
            impl_item
                .children
                .iter()
                .all(|child| child.kind == ItemKind::Method)
        );

        let inner = parsed
            .items
            .iter()
            .find(|item| item.name == "inner")
            .unwrap();
        assert_eq!(inner.children.len(), 1);
        assert_eq!(inner.children[0].qualified_name, "inner::nested");
    }

    #[test]
    fn extracts_generics_and_where_clause_in_signature() {
        let parsed = parse_source_rust(SAMPLE);
        let func = parsed
            .items
            .iter()
            .find(|item| item.name == "generic")
            .unwrap();
        assert!(
            func.signature
                .contains("pub fn generic<T: Clone>(x: T) -> T")
        );
        assert!(func.signature.contains("where"));
        assert!(!func.signature.contains("let y"));
        assert_eq!(
            func.doc.as_deref(),
            Some("A documented function.\nSecond line.")
        );
        assert!(func.text.contains("let y = x;"));
    }

    #[test]
    fn signature_only_collapses_bodies_and_strips_docs() {
        let compressed =
            compress_source(Language::Rust, SAMPLE, CompressionMode::SignatureOnly).unwrap();
        assert!(compressed.contains("fn generic<T: Clone>(x: T) -> T"));
        assert!(compressed.contains("{ /* ... */ }"));
        assert!(compressed.contains("fn new(x: T, y: T) -> Self { /* ... */ }"));
        assert!(compressed.contains("fn nested() { /* ... */ }"));
        assert!(
            !compressed.contains("self.x.clone"),
            "body text should be gone"
        );
        assert!(!compressed.contains("A documented function."));
        assert!(!compressed.contains("Make a point."));
        // Data declarations and trait signatures remain.
        assert!(compressed.contains("struct Point<T>"));
        assert!(compressed.contains("fn area(&self) -> f64;"));
        assert!(compressed.contains("use std::fmt;"));
        assert!(compressed.contains("const MAX: usize = 10;"));
    }

    #[test]
    fn signature_with_docstrings_keeps_docs_but_collapses_bodies() {
        let compressed = compress_source(
            Language::Rust,
            SAMPLE,
            CompressionMode::SignatureWithDocstrings,
        )
        .unwrap();
        assert!(compressed.contains("/// A documented function."));
        assert!(compressed.contains("/// Make a point."));
        assert!(compressed.contains("fn new(x: T, y: T) -> Self { /* ... */ }"));
        assert!(!compressed.contains("self.x.clone"));
        // Trait default method bodies are collapsed too.
        assert!(compressed.contains("fn label(&self) -> &'static str { /* ... */ }"));
    }

    #[test]
    fn full_mode_is_byte_identical() {
        let compressed = compress_source(Language::Rust, SAMPLE, CompressionMode::Full).unwrap();
        assert_eq!(compressed, SAMPLE);
    }

    #[test]
    fn malformed_rust_is_handled_gracefully() {
        let source = "pub fn broken<T>(x: T -> {\n    let y = ;\n";
        let parsed = parse_source_rust(source);
        assert!(parsed.has_syntax_errors);
        for mode in [
            CompressionMode::Full,
            CompressionMode::SignatureOnly,
            CompressionMode::SignatureWithDocstrings,
        ] {
            let out = compress_source(Language::Rust, source, mode).unwrap();
            assert!(out.is_char_boundary(out.len()));
        }
    }

    #[test]
    fn empty_file() {
        let parsed = parse_source_rust("");
        assert!(parsed.items.is_empty());
        assert!(!parsed.has_syntax_errors);
        assert_eq!(
            compress_source(Language::Rust, "", CompressionMode::SignatureOnly).unwrap(),
            ""
        );
    }

    fn parse_source_rust(source: &str) -> ParsedFile {
        RustParser.parse(source).unwrap()
    }
}
