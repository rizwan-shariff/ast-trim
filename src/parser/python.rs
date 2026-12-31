//! Python parser backend (tree-sitter-python).
//!
//! Function bodies (including docstrings) live in the `block` node, so
//! signature rendering replaces the whole block with `...`, optionally keeping
//! the original docstring literal above it. Class bodies are kept so methods,
//! fields and nested classes remain visible, while methods inside them are
//! collapsed. `SignatureOnly` also removes module and class docstrings.

use std::collections::HashMap;

use tree_sitter::Node;

use super::{
    CompressionMode, ItemKind, LanguageParser, NodeKey, ParsedFile, ParsedItem, Replacement,
    apply_replacements, collect_query_kinds, kind_for_node, node_text, parse_tree, parse_with,
    qualify, signature_slice,
};
use crate::error::Result;
use crate::walker::Language;

/// S-expression query locating Python declarations.
pub const QUERY: &str = r#"
(function_definition) @function
(class_definition) @class
(import_statement) @import
(import_from_statement) @import
"#;

/// Tree-sitter grammar for Python.
pub fn ts_language() -> tree_sitter::Language {
    tree_sitter_python::LANGUAGE.into()
}

/// Stateless Python parser implementing [`LanguageParser`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PythonParser;

impl LanguageParser for PythonParser {
    fn language(&self) -> Language {
        Language::Python
    }

    fn ts_language(&self) -> tree_sitter::Language {
        ts_language()
    }

    fn query(&self) -> &'static str {
        QUERY
    }

    fn parse(&self, source: &str) -> Result<ParsedFile> {
        parse_with(Language::Python, ts_language(), source, extract_items)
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
    match node.kind() {
        "function_definition" => {
            if let Some(body) = node.child_by_field_name("body")
                && body.kind() == "block"
            {
                let replacement = function_body_replacement(body, source, mode);
                replacements.push(Replacement::new(
                    body.start_byte(),
                    body.end_byte(),
                    replacement,
                ));
                // Everything inside the body is collapsed together.
                return;
            }
        }
        "expression_statement"
            if mode == CompressionMode::SignatureOnly
                && is_string_expression(node)
                && is_module_or_class_docstring(node) =>
        {
            replacements.push(Replacement::new(node.start_byte(), node.end_byte(), ""));
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    let children: Vec<_> = node.named_children(&mut cursor).collect();
    for child in children {
        collect_replacements(child, source, mode, replacements);
    }
}

fn function_body_replacement(body: Node<'_>, source: &str, mode: CompressionMode) -> String {
    let (comment_range, first_statement) = leading_comments_and_first_statement(body);
    let docstring = first_statement
        .filter(|statement| statement.kind() == "expression_statement")
        .and_then(first_string_expression);

    if let Some(docstring) = docstring {
        let comment_prefix = comment_range
            .and_then(|(start, _)| source.get(start..docstring.start_byte()))
            .unwrap_or("");
        if mode == CompressionMode::SignatureWithDocstrings {
            let doc = node_text(docstring, source);
            let line_start = source
                .get(..docstring.start_byte())
                .and_then(|prefix| prefix.rfind('\n'))
                .map(|index| index + 1)
                .unwrap_or(0);
            let line_prefix = source.get(line_start..docstring.start_byte()).unwrap_or("");
            let is_multiline_suite = line_prefix.chars().all(|ch| ch == ' ' || ch == '\t');
            if is_multiline_suite {
                return format!("{comment_prefix}{doc}\n{line_prefix}...");
            }
            return format!("{comment_prefix}{doc}; ...");
        }
        if mode == CompressionMode::SignatureOnly && !comment_prefix.is_empty() {
            return format!("{comment_prefix}...");
        }
    }
    "...".to_owned()
}

fn first_string_expression(statement: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = statement.walk();
    let expression = statement.named_children(&mut cursor).next()?;
    (expression.kind() == "string").then_some(expression)
}

fn leading_comments_and_first_statement(
    container: Node<'_>,
) -> (Option<(usize, usize)>, Option<Node<'_>>) {
    let mut comment_start = None;
    let mut comment_end = None;
    let mut cursor = container.walk();
    for child in container.named_children(&mut cursor) {
        if child.kind() == "comment" {
            comment_start.get_or_insert(child.start_byte());
            comment_end = Some(child.end_byte());
        } else {
            return (comment_start.zip(comment_end), Some(child));
        }
    }
    (comment_start.zip(comment_end), None)
}

fn is_string_expression(node: Node<'_>) -> bool {
    let mut cursor = node.walk();
    let Some(first) = node.named_children(&mut cursor).next() else {
        return false;
    };
    first.kind() == "string"
}

fn is_module_or_class_docstring(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    let container = match parent.kind() {
        "module" => true,
        "block" => parent
            .parent()
            .is_some_and(|owner| owner.kind() == "class_definition"),
        _ => false,
    };
    if !container {
        return false;
    }
    let (_, first_statement) = leading_comments_and_first_statement(parent);
    first_statement.is_some_and(|first| first.id() == node.id())
}

pub(crate) fn extract_items(
    source: &str,
    root: Node<'_>,
    ts_language: &tree_sitter::Language,
) -> Result<(Vec<ParsedItem>, Option<String>)> {
    let kinds = collect_query_kinds(ts_language, QUERY, root, source)?;
    let module_doc = docstring_from_container(root, source);
    let mut items = Vec::new();
    extract_children(root, source, &kinds, None, None, &mut items);
    Ok((items, module_doc))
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
        if let Some(base_kind) = kind_for_node(kinds, child) {
            let kind = if base_kind == ItemKind::Function && parent_kind == Some(ItemKind::Class) {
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
        } else if !is_blocked_node(child.kind()) {
            // Descend through transparent wrappers: `decorated_definition`
            // and compound statements that may contain nested classes/functions.
            extract_children(child, source, kinds, parent_qual, parent_kind, out);
        }
    }
}

fn is_blocked_node(kind: &str) -> bool {
    matches!(kind, "comment" | "string")
}

fn build_item(
    node: Node<'_>,
    kind: ItemKind,
    source: &str,
    parent_qual: Option<&str>,
) -> ParsedItem {
    let anchor = if node
        .parent()
        .is_some_and(|parent| parent.kind() == "decorated_definition")
    {
        node.parent().unwrap_or(node)
    } else {
        node
    };
    let name = item_name(node, kind, source);
    let body = node.child_by_field_name("body");
    let signature = signature_slice(source, anchor.start_byte(), body, anchor.end_byte());
    let doc = if kind == ItemKind::Import {
        None
    } else {
        body.and_then(|body_node| docstring_from_container(body_node, source))
    };
    let text = node_text(anchor, source).to_owned();
    let qualified_name = qualify(parent_qual, ".", &name);
    ParsedItem {
        name,
        qualified_name,
        kind,
        signature,
        doc,
        text,
        start_byte: anchor.start_byte(),
        end_byte: anchor.end_byte(),
        children: Vec::new(),
    }
}

fn item_name(node: Node<'_>, kind: ItemKind, source: &str) -> String {
    if kind == ItemKind::Import {
        let text = node_text(node, source);
        let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
        return if collapsed.is_empty() {
            "<import>".to_owned()
        } else {
            collapsed
        };
    }
    node.child_by_field_name("name")
        .map(|name| node_text(name, source).trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "<anonymous>".to_owned())
}

fn docstring_from_container(container: Node<'_>, source: &str) -> Option<String> {
    let (_, first_statement) = leading_comments_and_first_statement(container);
    let expression = first_statement?;
    if expression.kind() != "expression_statement" {
        return None;
    }
    let docstring = first_string_expression(expression)?;
    clean_python_string(node_text(docstring, source))
}

fn clean_python_string(raw: &str) -> Option<String> {
    let mut text = raw.trim();
    // Strip string prefixes (r, u, b, f and combinations).
    while let Some(first) = text.chars().next() {
        if first.is_ascii_alphabetic() {
            text = &text[first.len_utf8()..];
        } else {
            break;
        }
    }
    let (delimiter, is_triple) = if text.starts_with("\"\"\"") {
        ("\"\"\"", true)
    } else if text.starts_with("'''") {
        ("'''", true)
    } else if text.starts_with('"') {
        ("\"", false)
    } else if text.starts_with('\'') {
        ("'", false)
    } else {
        return None;
    };
    let inner = text.get(delimiter.len()..)?;
    let inner = inner.strip_suffix(delimiter).unwrap_or(inner);
    if !is_triple {
        let trimmed = inner.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    let cleaned = clean_multiline_doc(inner);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn clean_multiline_doc(inner: &str) -> String {
    let lines: Vec<&str> = inner.split('\n').collect();
    let first = lines.first().copied().unwrap_or("").trim();
    let rest = lines.get(1..).unwrap_or(&[]);
    let indent = rest
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);

    let mut output: Vec<String> = Vec::new();
    if !first.is_empty() {
        output.push(first.to_owned());
    }
    for line in rest {
        let line_trimmed_end = line.trim_end();
        if line_trimmed_end.trim().is_empty() {
            output.push(String::new());
            continue;
        }
        let dedented = if line_trimmed_end.len() >= indent {
            line_trimmed_end.get(indent..).unwrap_or(line_trimmed_end)
        } else {
            line_trimmed_end.trim_start()
        };
        output.push(dedented.trim_end().to_owned());
    }
    while output.first().is_some_and(|line| line.is_empty()) {
        output.remove(0);
    }
    while output.last().is_some_and(|line| line.is_empty()) {
        output.pop();
    }
    output.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::compress_source;

    const SAMPLE: &str = r#""""Module docstring."""

import os
from typing import Generic, TypeVar

T = TypeVar("T")


class Point(Generic[T]):
    """A point class."""

    def __init__(self, x: T, y: T):
        """Init point."""
        self.x = x

    @property
    def norm(self) -> float:
        return 0.0

    class Inner:
        """Nested class."""

        def method(self):
            return 1


def top_level(a: int, b: int = 2) -> int:
    """Add values.

    More detail.
    """
    return a + b


async def fetch(url: str) -> str:
    return url
"#;

    #[test]
    fn query_compiles() {
        let lang = ts_language();
        let query = tree_sitter::Query::new(&lang, QUERY);
        assert!(query.is_ok(), "query error: {:?}", query.err());
    }

    #[test]
    fn extracts_nested_classes_and_methods() {
        let parsed = PythonParser.parse(SAMPLE).unwrap();
        assert_eq!(parsed.module_doc.as_deref(), Some("Module docstring."));
        let point = parsed
            .items
            .iter()
            .find(|item| item.name == "Point")
            .unwrap();
        assert_eq!(point.kind, ItemKind::Class);
        assert_eq!(point.doc.as_deref(), Some("A point class."));
        assert_eq!(point.signature, "class Point(Generic[T]):");

        let init = point
            .children
            .iter()
            .find(|item| item.name == "__init__")
            .unwrap();
        assert_eq!(init.kind, ItemKind::Method);
        assert_eq!(init.qualified_name, "Point.__init__");
        assert_eq!(init.doc.as_deref(), Some("Init point."));
        assert_eq!(init.signature, "def __init__(self, x: T, y: T):");

        let norm = point
            .children
            .iter()
            .find(|item| item.name == "norm")
            .unwrap();
        assert!(norm.signature.starts_with("@property"));
        assert!(norm.signature.ends_with("def norm(self) -> float:"));
        assert_eq!(norm.qualified_name, "Point.norm");

        let inner = point
            .children
            .iter()
            .find(|item| item.name == "Inner")
            .unwrap();
        assert_eq!(inner.kind, ItemKind::Class);
        assert_eq!(inner.doc.as_deref(), Some("Nested class."));
        assert_eq!(inner.children[0].qualified_name, "Point.Inner.method");
    }

    #[test]
    fn comments_before_docstrings_are_preserved_in_signature_only_mode() {
        let source = "# module comment\n\"\"\"Module docs.\"\"\"\nclass Example:\n    # class comment\n    \"\"\"Class docs.\"\"\"\n    def method(self):\n        # function comment\n        \"\"\"Function docs.\"\"\"\n        return 42\n";
        let parsed = PythonParser.parse(source).unwrap();
        assert_eq!(parsed.module_doc.as_deref(), Some("Module docs."));

        let class = parsed
            .items
            .iter()
            .find(|item| item.name == "Example")
            .unwrap();
        assert_eq!(class.doc.as_deref(), Some("Class docs."));
        let method = class
            .children
            .iter()
            .find(|item| item.name == "method")
            .unwrap();
        assert_eq!(method.doc.as_deref(), Some("Function docs."));

        let compressed =
            compress_source(Language::Python, source, CompressionMode::SignatureOnly).unwrap();
        for comment in ["# module comment", "# class comment", "# function comment"] {
            assert!(compressed.contains(comment));
        }
        for docstring in ["Module docs.", "Class docs.", "Function docs."] {
            assert!(!compressed.contains(docstring));
        }
        assert!(!compressed.contains("return 42"));
    }

    #[test]
    fn extracts_multiline_docstring_dedented() {
        let parsed = PythonParser.parse(SAMPLE).unwrap();
        let top = parsed
            .items
            .iter()
            .find(|item| item.name == "top_level")
            .unwrap();
        assert_eq!(top.doc.as_deref(), Some("Add values.\n\nMore detail."));
        let fetch = parsed
            .items
            .iter()
            .find(|item| item.name == "fetch")
            .unwrap();
        assert!(
            fetch
                .signature
                .starts_with("async def fetch(url: str) -> str:")
        );
    }

    #[test]
    fn extracts_imports() {
        let parsed = PythonParser.parse(SAMPLE).unwrap();
        let imports: Vec<_> = parsed
            .items
            .iter()
            .filter(|item| item.kind == ItemKind::Import)
            .map(|item| item.name.as_str())
            .collect();
        assert_eq!(
            imports,
            vec!["import os", "from typing import Generic, TypeVar"]
        );
    }

    #[test]
    fn signature_only_collapses_functions_and_keeps_structure() {
        let compressed =
            compress_source(Language::Python, SAMPLE, CompressionMode::SignatureOnly).unwrap();
        assert!(compressed.contains("class Point(Generic[T]):"));
        assert!(compressed.contains("def __init__(self, x: T, y: T):\n        ..."));
        assert!(compressed.contains("def norm(self) -> float:\n        ..."));
        assert!(compressed.contains("async def fetch(url: str) -> str:\n    ..."));
        assert!(compressed.contains("def top_level(a: int, b: int = 2) -> int:\n    ..."));
        assert!(compressed.contains("import os"));
        assert!(!compressed.contains("return a + b"));
        assert!(!compressed.contains("self.x = x"));
        assert!(!compressed.contains("Add values."));
        assert!(!compressed.contains("Module docstring."));
        assert!(!compressed.contains("A point class."));
        assert!(!compressed.contains("Nested class."));
    }

    #[test]
    fn signature_with_docstrings_keeps_docstrings_in_bodies() {
        let compressed = compress_source(
            Language::Python,
            SAMPLE,
            CompressionMode::SignatureWithDocstrings,
        )
        .unwrap();
        assert!(compressed.contains("class Point(Generic[T]):"));
        assert!(compressed.contains("\"\"\"A point class.\"\"\"\n\n    def __init__"));
        assert!(compressed.contains(
            "def __init__(self, x: T, y: T):\n        \"\"\"Init point.\"\"\"\n        ..."
        ));
        assert!(compressed.contains(
            "def top_level(a: int, b: int = 2) -> int:\n    \"\"\"Add values.\n\n    More detail.\n    \"\"\"\n    ..."
        ));
        assert!(compressed.contains("\"\"\"Module docstring.\"\"\""));
        assert!(!compressed.contains("return a + b"));
        assert!(!compressed.contains("self.x = x"));
    }

    #[test]
    fn full_mode_is_byte_identical() {
        let compressed = compress_source(Language::Python, SAMPLE, CompressionMode::Full).unwrap();
        assert_eq!(compressed, SAMPLE);
    }

    #[test]
    fn malformed_python_is_handled_gracefully() {
        let source = "def broken(:\n    pass\nclass :\n";
        let parsed = PythonParser.parse(source).unwrap();
        assert!(parsed.has_syntax_errors);
        for mode in [
            CompressionMode::Full,
            CompressionMode::SignatureOnly,
            CompressionMode::SignatureWithDocstrings,
        ] {
            let out = compress_source(Language::Python, source, mode).unwrap();
            assert!(out.is_char_boundary(out.len()));
        }
    }

    #[test]
    fn one_line_docstring_body() {
        let source = "def f(): \"one line\"\n";
        let parsed = PythonParser.parse(source).unwrap();
        assert_eq!(parsed.items[0].doc.as_deref(), Some("one line"));
        let with_docs = compress_source(
            Language::Python,
            source,
            CompressionMode::SignatureWithDocstrings,
        )
        .unwrap();
        assert_eq!(with_docs, "def f(): \"one line\"; ...\n");
        let sig_only =
            compress_source(Language::Python, source, CompressionMode::SignatureOnly).unwrap();
        assert_eq!(sig_only, "def f(): ...\n");
    }

    #[test]
    fn empty_file() {
        let parsed = PythonParser.parse("").unwrap();
        assert!(parsed.items.is_empty());
        assert!(parsed.module_doc.is_none());
        assert!(!parsed.has_syntax_errors);
    }
}
