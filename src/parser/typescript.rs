//! TypeScript / TSX parser backend (tree-sitter-typescript).
//!
//! Function and method bodies (`statement_block`) are collapsed to
//! `{ /* ... */ }`; expression-bodied arrow functions become block bodies.
//! Interfaces, type aliases, enums, classes and namespaces keep their
//! structure. JSDoc comments are extracted as docstrings and removed in
//! [`CompressionMode::SignatureOnly`].

use std::collections::HashMap;

use tree_sitter::Node;

use super::{
    CompressionMode, ItemKind, LanguageParser, NodeKey, ParsedFile, ParsedItem, Replacement,
    apply_replacements, collect_query_kinds, is_jsdoc, kind_for_node, newlines_between, node_text,
    parse_tree, parse_with, qualify, signature_slice,
};
use crate::error::Result;
use crate::walker::Language;

/// S-expression query locating TypeScript / TSX declarations.
pub const QUERY: &str = r#"
(function_declaration) @function
(generator_function_declaration) @function
(function_signature) @function
(class_declaration) @class
(abstract_class_declaration) @class
(interface_declaration) @interface
(type_alias_declaration) @type_alias
(enum_declaration) @enum
(internal_module) @module
(module) @module
(method_definition) @method
(method_signature) @method
(abstract_method_signature) @method
(import_statement) @import
(variable_declarator name: (identifier) value: (arrow_function)) @function
(public_field_definition name: (property_identifier) value: (arrow_function)) @method
"#;

/// Tree-sitter grammar for TypeScript.
pub fn ts_language() -> tree_sitter::Language {
    tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
}

/// Tree-sitter grammar for TSX.
pub fn tsx_language() -> tree_sitter::Language {
    tree_sitter_typescript::LANGUAGE_TSX.into()
}

/// TypeScript or TSX parser implementing [`LanguageParser`].
#[derive(Debug, Clone, Copy)]
pub struct TypeScriptParser {
    language: Language,
}

impl TypeScriptParser {
    /// Parser using the TypeScript grammar.
    pub fn typescript() -> Self {
        Self {
            language: Language::TypeScript,
        }
    }

    /// Parser using the TSX grammar.
    pub fn tsx() -> Self {
        Self {
            language: Language::TSX,
        }
    }

    fn grammar(&self) -> tree_sitter::Language {
        match self.language {
            Language::TSX => tsx_language(),
            _ => ts_language(),
        }
    }
}

impl Default for TypeScriptParser {
    fn default() -> Self {
        Self::typescript()
    }
}

impl LanguageParser for TypeScriptParser {
    fn language(&self) -> Language {
        self.language
    }

    fn ts_language(&self) -> tree_sitter::Language {
        self.grammar()
    }

    fn query(&self) -> &'static str {
        QUERY
    }

    fn parse(&self, source: &str) -> Result<ParsedFile> {
        parse_with(self.language, self.grammar(), source, extract_items)
    }

    fn compress(&self, source: &str, mode: CompressionMode) -> Result<String> {
        compress_impl(source, &self.grammar(), mode)
    }
}

fn compress_impl(
    source: &str,
    ts_language: &tree_sitter::Language,
    mode: CompressionMode,
) -> Result<String> {
    if mode == CompressionMode::Full {
        return Ok(source.to_owned());
    }
    let tree = parse_tree(ts_language, source)?;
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

    if matches!(
        kind,
        "function_declaration"
            | "generator_function_declaration"
            | "function_expression"
            | "generator_function"
            | "method_definition"
    ) && let Some(body) = node.child_by_field_name("body")
        && body.kind() == "statement_block"
    {
        replacements.push(Replacement::new(
            body.start_byte(),
            body.end_byte(),
            "{ /* ... */ }",
        ));
        // Body replaced wholesale; skip nested declarations inside it.
        return;
    }

    if kind == "arrow_function"
        && let Some(body) = node.child_by_field_name("body")
    {
        replacements.push(Replacement::new(
            body.start_byte(),
            body.end_byte(),
            "{ /* ... */ }",
        ));
        return;
    }

    if mode == CompressionMode::SignatureOnly
        && kind == "comment"
        && is_jsdoc(node_text(node, source))
    {
        replacements.push(Replacement::new(node.start_byte(), node.end_byte(), ""));
        return;
    }

    let mut cursor = node.walk();
    let children: Vec<_> = node.named_children(&mut cursor).collect();
    for child in children {
        collect_replacements(child, source, mode, replacements);
    }
}

pub(crate) fn extract_items(
    source: &str,
    root: Node<'_>,
    ts_language: &tree_sitter::Language,
) -> Result<(Vec<ParsedItem>, Option<String>)> {
    let kinds = collect_query_kinds(ts_language, QUERY, root, source)?;
    let mut items = Vec::new();
    extract_children(root, source, &kinds, None, None, &mut items);
    Ok((items, None))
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
            let kind = if base_kind == ItemKind::Function
                && matches!(parent_kind, Some(ItemKind::Class | ItemKind::Interface))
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
        } else if child.kind() != "comment" {
            // Descend through `export_statement`, `ambient_declaration`,
            // `lexical_declaration`, `expression_statement` and similar
            // wrappers that contain declarations.
            extract_children(child, source, kinds, parent_qual, parent_kind, out);
        }
    }
}

fn item_anchor(node: Node<'_>) -> Node<'_> {
    let mut anchor = node;
    if node.kind() == "variable_declarator"
        && let Some(parent) = node.parent()
        && matches!(
            parent.kind(),
            "lexical_declaration" | "variable_declaration"
        )
    {
        let mut cursor = parent.walk();
        let declarator_count = parent
            .named_children(&mut cursor)
            .filter(|child| child.kind() == "variable_declarator")
            .count();
        // Preserve the declaration prefix for a single declarator, but keep
        // siblings independent so their ranges and signatures cannot overlap.
        if declarator_count == 1 {
            anchor = parent;
        }
    }
    if let Some(parent) = anchor.parent()
        && matches!(parent.kind(), "export_statement" | "ambient_declaration")
    {
        anchor = parent;
    }
    anchor
}

fn body_node(node: Node<'_>) -> Option<Node<'_>> {
    match node.kind() {
        "variable_declarator" | "public_field_definition" => {
            let value = node.child_by_field_name("value")?;
            if value.kind() == "arrow_function" {
                value.child_by_field_name("body")
            } else {
                None
            }
        }
        _ => node.child_by_field_name("body"),
    }
}

fn build_item(
    node: Node<'_>,
    kind: ItemKind,
    source: &str,
    parent_qual: Option<&str>,
) -> ParsedItem {
    let anchor = item_anchor(node);
    let name = item_name(node, anchor, kind, source);
    let body = body_node(node);
    let signature = signature_slice(source, anchor.start_byte(), body, anchor.end_byte());
    let doc = if kind == ItemKind::Import {
        None
    } else {
        extract_jsdoc(anchor, source)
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

fn item_name(node: Node<'_>, anchor: Node<'_>, kind: ItemKind, source: &str) -> String {
    if kind == ItemKind::Import {
        let text = node_text(node, source);
        let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
        return if collapsed.is_empty() {
            "<import>".to_owned()
        } else {
            collapsed
        };
    }
    if let Some(name_node) = node.child_by_field_name("name") {
        let name = node_text(name_node, source).trim();
        if !name.is_empty() {
            return name.to_owned();
        }
    }
    if anchor.kind() == "export_statement" || anchor.kind() == "ambient_declaration" {
        "default".to_owned()
    } else {
        "<anonymous>".to_owned()
    }
}

fn extract_jsdoc(node: Node<'_>, source: &str) -> Option<String> {
    let mut collected: Vec<String> = Vec::new();
    let mut next_start = node.start_byte();
    let mut cursor = node.prev_named_sibling();
    while let Some(prev) = cursor {
        if prev.kind() != "comment" {
            break;
        }
        if newlines_between(source, prev.end_byte(), next_start) > 1 {
            break;
        }
        let text = node_text(prev, source);
        if !is_jsdoc(text) {
            break;
        }
        if let Some(cleaned) = clean_jsdoc(text) {
            collected.push(cleaned);
        }
        next_start = prev.start_byte();
        cursor = prev.prev_named_sibling();
    }
    collected.reverse();
    let joined = collected.join("\n");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn clean_jsdoc(text: &str) -> Option<String> {
    let inner = text.strip_prefix("/**")?;
    let inner = inner.strip_suffix("*/").unwrap_or(inner);
    let lines: Vec<String> = inner
        .lines()
        .map(|line| {
            let trimmed = line.trim();
            match trimmed.strip_prefix('*') {
                Some(rest) => rest.strip_prefix(' ').unwrap_or(rest).trim_end().to_owned(),
                None => trimmed.to_owned(),
            }
        })
        .collect();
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

    const SAMPLE: &str = r#"/** Module doc */
import { Foo } from "./foo";

/** A point. */
export interface Point<T> {
  x: T;
  y: T;
}

/** A generic box. */
export class Box<T> implements Iterable<T> {
  /** Build box. */
  constructor(private value: T) {}

  /** Get value. */
  get(): T {
    return this.value;
  }

  arrowField = (x: number): number => x + 1;
}

/** Adds numbers. */
export function add(a: number, b: number): number {
  const result = a + b;
  return result;
}

export const arrow = <T,>(x: T): T => x;

export type Maybe<T> = T | null;

export enum Color {
  Red,
  Green,
}

namespace NS {
  export function inner(): void {
    console.log("inner");
  }
}

export default class DefaultThing {
  method() {
    return 1;
  }
}
"#;

    #[test]
    fn query_compiles_for_ts_and_tsx() {
        for lang in [ts_language(), tsx_language()] {
            let query = tree_sitter::Query::new(&lang, QUERY);
            assert!(query.is_ok(), "query error: {:?}", query.err());
        }
    }

    #[test]
    fn extracts_top_level_and_nested_items() {
        let parsed = TypeScriptParser::typescript().parse(SAMPLE).unwrap();
        let names: Vec<_> = parsed
            .items
            .iter()
            .map(|item| (item.qualified_name.as_str(), item.kind))
            .collect();
        assert!(names.contains(&("Point", ItemKind::Interface)));
        assert!(names.contains(&("Box", ItemKind::Class)));
        assert!(names.contains(&("add", ItemKind::Function)));
        assert!(names.contains(&("arrow", ItemKind::Function)));
        assert!(names.contains(&("Maybe", ItemKind::TypeAlias)));
        assert!(names.contains(&("Color", ItemKind::Enum)));
        assert!(names.contains(&("NS", ItemKind::Module)));
        assert!(names.contains(&("DefaultThing", ItemKind::Class)));
        assert!(names.contains(&("import { Foo } from \"./foo\";", ItemKind::Import)));

        let box_item = parsed.items.iter().find(|item| item.name == "Box").unwrap();
        assert_eq!(box_item.doc.as_deref(), Some("A generic box."));
        assert!(
            box_item
                .signature
                .starts_with("export class Box<T> implements Iterable<T>")
        );
        let methods: Vec<_> = box_item
            .children
            .iter()
            .map(|child| child.qualified_name.as_str())
            .collect();
        assert!(methods.contains(&"Box.constructor"));
        assert!(methods.contains(&"Box.get"));
        assert!(methods.contains(&"Box.arrowField"));
        let get = box_item.children.iter().find(|c| c.name == "get").unwrap();
        assert_eq!(get.kind, ItemKind::Method);
        assert_eq!(get.signature, "get(): T");
        assert_eq!(get.doc.as_deref(), Some("Get value."));

        let ns = parsed.items.iter().find(|item| item.name == "NS").unwrap();
        assert_eq!(ns.children.len(), 1);
        assert_eq!(ns.children[0].qualified_name, "NS.inner");
        assert_eq!(ns.children[0].kind, ItemKind::Function);

        let arrow = parsed
            .items
            .iter()
            .find(|item| item.name == "arrow")
            .unwrap();
        assert_eq!(arrow.signature, "export const arrow = <T,>(x: T): T =>");
        assert!(arrow.text.contains("x"));
    }

    #[test]
    fn multiple_arrow_declarators_have_distinct_ranges_and_signatures() {
        let source = "const a = () => work(), b = () => moreWork();";
        let parsed = TypeScriptParser::typescript().parse(source).unwrap();
        assert_eq!(parsed.items.len(), 2);

        let first = &parsed.items[0];
        let second = &parsed.items[1];
        assert_eq!(first.name, "a");
        assert_eq!(second.name, "b");
        assert!(first.end_byte <= second.start_byte);
        assert_eq!(
            source.get(first.start_byte..first.end_byte),
            Some("a = () => work()")
        );
        assert_eq!(
            source.get(second.start_byte..second.end_byte),
            Some("b = () => moreWork()")
        );
        assert_eq!(first.text, "a = () => work()");
        assert_eq!(second.text, "b = () => moreWork()");
        assert_eq!(first.signature, "a = () =>");
        assert_eq!(second.signature, "b = () =>");
        assert!(!first.signature.contains("moreWork"));
        assert!(!second.signature.contains("work()"));
        assert!(!first.text.contains("moreWork"));
        assert!(!second.text.contains("work()"));
    }

    #[test]
    fn signature_only_collapses_bodies_and_strips_jsdoc() {
        let compressed =
            compress_source(Language::TypeScript, SAMPLE, CompressionMode::SignatureOnly).unwrap();
        assert!(
            compressed.contains("export function add(a: number, b: number): number { /* ... */ }")
        );
        assert!(compressed.contains("constructor(private value: T) { /* ... */ }"));
        assert!(compressed.contains("get(): T { /* ... */ }"));
        assert!(compressed.contains("arrowField = (x: number): number => { /* ... */ }"));
        assert!(compressed.contains("export const arrow = <T,>(x: T): T => { /* ... */ };"));
        assert!(compressed.contains("export function inner(): void { /* ... */ }"));
        assert!(compressed.contains("export interface Point<T>"));
        assert!(compressed.contains("export type Maybe<T> = T | null;"));
        assert!(!compressed.contains("return this.value;"));
        assert!(!compressed.contains("console.log"));
        assert!(!compressed.contains("A generic box."));
        assert!(!compressed.contains("/** Get value. */"));
    }

    #[test]
    fn signature_with_docstrings_keeps_jsdoc() {
        let compressed = compress_source(
            Language::TypeScript,
            SAMPLE,
            CompressionMode::SignatureWithDocstrings,
        )
        .unwrap();
        assert!(compressed.contains("/** A generic box. */"));
        assert!(compressed.contains("/** Get value. */"));
        assert!(compressed.contains("/** Adds numbers. */"));
        assert!(compressed.contains("get(): T { /* ... */ }"));
        assert!(!compressed.contains("return this.value;"));
    }

    #[test]
    fn full_mode_is_byte_identical() {
        let compressed =
            compress_source(Language::TypeScript, SAMPLE, CompressionMode::Full).unwrap();
        assert_eq!(compressed, SAMPLE);
    }

    #[test]
    fn tsx_components_are_supported() {
        let source = r#"/** Button props. */
export interface Props {
  label: string;
}

/** A button component. */
export function Button({ label }: Props) {
  return <button>{label}</button>;
}

export const Icon = () => <span>icon</span>;
"#;
        let parsed = TypeScriptParser::tsx().parse(source).unwrap();
        assert!(!parsed.has_syntax_errors);
        let button = parsed.items.iter().find(|i| i.name == "Button").unwrap();
        assert_eq!(button.doc.as_deref(), Some("A button component."));
        assert_eq!(button.signature, "export function Button({ label }: Props)");
        let compressed =
            compress_source(Language::TSX, source, CompressionMode::SignatureOnly).unwrap();
        assert!(compressed.contains("export function Button({ label }: Props) { /* ... */ }"));
        assert!(compressed.contains("export const Icon = () => { /* ... */ };"));
        assert!(compressed.contains("export interface Props"));
        assert!(!compressed.contains("<button>"));
    }

    #[test]
    fn malformed_typescript_is_handled_gracefully() {
        let source = "export function broken(: number {\n  const x = ;\n";
        let parsed = TypeScriptParser::typescript().parse(source).unwrap();
        assert!(parsed.has_syntax_errors);
        for mode in [
            CompressionMode::Full,
            CompressionMode::SignatureOnly,
            CompressionMode::SignatureWithDocstrings,
        ] {
            let out = compress_source(Language::TypeScript, source, mode).unwrap();
            assert!(out.is_char_boundary(out.len()));
        }
    }

    #[test]
    fn empty_file() {
        let parsed = TypeScriptParser::typescript().parse("").unwrap();
        assert!(parsed.items.is_empty());
        assert!(!parsed.has_syntax_errors);
        assert_eq!(
            compress_source(Language::TypeScript, "", CompressionMode::SignatureOnly).unwrap(),
            ""
        );
    }
}
