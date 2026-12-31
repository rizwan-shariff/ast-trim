//! Import dependency graph construction and deterministic relevance ranking.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Component, Path, PathBuf};

use petgraph::Direction;
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;

use crate::error::{AstTrimError, Result};

/// One repository file and the import/module specifiers found in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphFile {
    /// Path relative to the repository root.
    pub path: PathBuf,
    /// Raw import specifiers (for example `crate::parser` or `../utils`).
    pub imports: Vec<String>,
}

/// Information stored for each graph node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileNode {
    /// Normalized, repository-relative path.
    pub path: PathBuf,
}

/// A resolved file with its deterministic relevance score.
#[derive(Debug, Clone, PartialEq)]
pub struct RankedNode {
    /// Node path.
    pub path: PathBuf,
    /// Combined centrality and target-reachability score.
    pub score: f64,
}

/// Directed graph whose edges point from an importer to its dependency.
#[derive(Debug, Clone)]
pub struct DependencyGraph {
    graph: DiGraph<FileNode, ()>,
    by_path: BTreeMap<PathBuf, NodeIndex>,
}

impl DependencyGraph {
    /// Build a graph, resolving imports to known files where possible.
    ///
    /// Files are inserted in normalized path order, imports are deduplicated,
    /// unresolved/external imports are ignored, and cycles are retained safely.
    pub fn from_files(files: impl IntoIterator<Item = GraphFile>) -> Result<Self> {
        let mut normalized = BTreeMap::<PathBuf, BTreeSet<String>>::new();
        for file in files {
            let path = normalize_path(&file.path)?;
            let imports = normalized.entry(path).or_default();
            imports.extend(file.imports.into_iter().map(|spec| spec.trim().to_owned()));
        }

        let mut graph = DiGraph::new();
        let mut by_path = BTreeMap::new();
        for path in normalized.keys() {
            let node = graph.add_node(FileNode { path: path.clone() });
            by_path.insert(path.clone(), node);
        }

        let available: Vec<PathBuf> = by_path.keys().cloned().collect();
        let mut edges = BTreeSet::new();
        for (source, imports) in &normalized {
            let Some(&source_node) = by_path.get(source) else {
                return Err(AstTrimError::Graph(format!(
                    "missing graph node for {}",
                    source.display()
                )));
            };
            for specifier in imports {
                for target in resolve_import(source, specifier, &available) {
                    if let Some(&target_node) = by_path.get(&target) {
                        edges.insert((source_node.index(), target_node.index()));
                    }
                }
            }
        }
        for (source, target) in edges {
            graph.add_edge(NodeIndex::new(source), NodeIndex::new(target), ());
        }
        Ok(Self { graph, by_path })
    }

    /// Number of known repository files.
    pub fn node_count(&self) -> usize {
        self.graph.node_count()
    }

    /// Number of resolved import relationships.
    pub fn edge_count(&self) -> usize {
        self.graph.edge_count()
    }

    /// Paths in deterministic lexical order.
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.by_path.keys().map(PathBuf::as_path)
    }

    /// Return known dependencies of `path` in deterministic path order.
    pub fn dependencies(&self, path: &Path) -> Vec<&Path> {
        let Some(&node) = self.by_path.get(path) else {
            return Vec::new();
        };
        let mut paths: Vec<&Path> = self
            .graph
            .neighbors_directed(node, Direction::Outgoing)
            .filter_map(|idx| self.graph.node_weight(idx).map(|node| node.path.as_path()))
            .collect();
        paths.sort_unstable();
        paths
    }

    /// Traverse dependencies reachable from `path`, including the starting file.
    /// A visited set makes traversal safe for arbitrary import cycles.
    pub fn reachable(&self, path: &Path) -> Vec<&Path> {
        let Some(&start) = self.by_path.get(path) else {
            return Vec::new();
        };
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::from([start]);
        while let Some(node) = queue.pop_front() {
            if !visited.insert(node) {
                continue;
            }
            let mut next: Vec<NodeIndex> = self
                .graph
                .neighbors_directed(node, Direction::Outgoing)
                .collect();
            next.sort_unstable();
            queue.extend(next);
        }
        let mut paths: Vec<&Path> = visited
            .into_iter()
            .filter_map(|idx| self.graph.node_weight(idx).map(|node| node.path.as_path()))
            .collect();
        paths.sort_unstable();
        paths
    }

    /// Rank all files by PageRank centrality and relevance to requested targets.
    ///
    /// Target files and their transitive dependencies receive the strongest
    /// relevance boost; ties are resolved by normalized path, never hash order.
    pub fn rank(&self, targets: &[PathBuf]) -> Vec<RankedNode> {
        const DAMPING: f64 = 0.85;
        const ITERATIONS: usize = 32;
        let count = self.graph.node_count();
        if count == 0 {
            return Vec::new();
        }

        let initial = 1.0 / count as f64;
        let mut centrality = vec![initial; count];
        for _ in 0..ITERATIONS {
            let mut next = vec![(1.0 - DAMPING) / count as f64; count];
            let dangling: f64 = self
                .graph
                .node_indices()
                .filter(|node| {
                    self.graph
                        .neighbors_directed(*node, Direction::Outgoing)
                        .count()
                        == 0
                })
                .map(|node| centrality[node.index()])
                .sum();
            let dangling_share = DAMPING * dangling / count as f64;
            next.iter_mut().for_each(|score| *score += dangling_share);
            for source in self.graph.node_indices() {
                let degree = self
                    .graph
                    .neighbors_directed(source, Direction::Outgoing)
                    .count();
                if degree == 0 {
                    continue;
                }
                let contribution = DAMPING * centrality[source.index()] / degree as f64;
                for dependency in self.graph.neighbors_directed(source, Direction::Outgoing) {
                    next[dependency.index()] += contribution;
                }
            }
            centrality = next;
        }

        let mut relevance = vec![0.0_f64; count];
        for target in targets {
            let Ok(target) = normalize_path(target) else {
                continue;
            };
            let Some(&target_idx) = self.by_path.get(&target) else {
                continue;
            };
            let mut queue = VecDeque::from([(target_idx, 0_u32)]);
            let mut visited = BTreeSet::new();
            while let Some((node, distance)) = queue.pop_front() {
                if !visited.insert(node) {
                    continue;
                }
                relevance[node.index()] =
                    relevance[node.index()].max(1.0 / (1.0 + f64::from(distance)));
                for dependency in self.graph.neighbors_directed(node, Direction::Outgoing) {
                    queue.push_back((dependency, distance.saturating_add(1)));
                }
            }
        }

        let mut ranked: Vec<RankedNode> = self
            .by_path
            .iter()
            .map(|(path, node)| {
                let score = relevance[node.index()] * 2.0 + centrality[node.index()];
                RankedNode {
                    path: path.clone(),
                    score,
                }
            })
            .collect();
        ranked.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.path.cmp(&right.path))
        });
        ranked
    }

    /// Return resolved outgoing import edges as `(importer, dependency)` pairs.
    pub fn edges(&self) -> Vec<(&Path, &Path)> {
        let mut edges: Vec<_> = self
            .graph
            .edge_references()
            .filter_map(|edge| {
                let from = self.graph.node_weight(edge.source())?;
                let to = self.graph.node_weight(edge.target())?;
                Some((from.path.as_path(), to.path.as_path()))
            })
            .collect();
        edges.sort_unstable();
        edges
    }
}

pub(crate) fn normalize_path(path: &Path) -> Result<PathBuf> {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => result.push(part),
            Component::ParentDir => {
                if !result.pop() {
                    return Err(AstTrimError::Graph(format!(
                        "path escapes repository root: {}",
                        path.display()
                    )));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(AstTrimError::Graph(format!(
                    "expected repository-relative path: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(result)
}

fn resolve_import(source: &Path, raw: &str, available: &[PathBuf]) -> Vec<PathBuf> {
    if let Some(modules) = python_import_modules(raw) {
        return modules
            .into_iter()
            .filter_map(|module| resolve_single_import(source, module, available))
            .collect();
    }

    if let Some(paths) = rust_use_paths(raw) {
        return paths
            .iter()
            .filter_map(|path| resolve_single_import(source, path, available))
            .collect();
    }

    if let Some((module, imported_names)) = python_from_clause(raw) {
        let mut targets = resolve_specifier(source, module, available);
        for imported in imported_names {
            let child = if module.chars().all(|character| character == '.') {
                format!("{module}{imported}")
            } else {
                format!("{module}.{imported}")
            };
            targets.extend(resolve_specifier(source, &child, available));
        }
        return targets;
    }

    let specifier = extract_specifier(raw);
    if specifier.is_empty() {
        return Vec::new();
    }
    resolve_specifier(source, specifier, available)
}

fn resolve_specifier(source: &Path, specifier: &str, available: &[PathBuf]) -> Vec<PathBuf> {
    let module = specifier.replace("\\", "/");
    let source_parent = source.parent().unwrap_or_else(|| Path::new("."));
    let leading_dots = module
        .chars()
        .take_while(|character| *character == '.')
        .count();
    if leading_dots > 0 && !module[leading_dots..].starts_with('/') {
        let Some(base) = python_relative_base(source_parent, leading_dots, &module[leading_dots..])
        else {
            return Vec::new();
        };
        return find_module_candidate(&base, available)
            .into_iter()
            .collect();
    }

    resolve_single_import(source, &module, available)
        .into_iter()
        .collect()
}

fn resolve_single_import(source: &Path, module: &str, available: &[PathBuf]) -> Option<PathBuf> {
    let module = module.replace("\\", "/");
    let source_parent = source.parent().unwrap_or_else(|| Path::new("."));

    if let Some(relative) = module.strip_prefix("crate::") {
        let (_, crate_root) = rust_module_context(source, available)?;
        let segments: Vec<&str> = relative.split("::").collect();
        for end in (1..=segments.len()).rev() {
            let module_path: PathBuf = segments[..end].iter().collect();
            if let Some(target) = find_module_candidate(&crate_root.join(&module_path), available) {
                return Some(target);
            }
        }
        return None;
    }

    let mut bases = Vec::new();
    if let Some(relative) = module.strip_prefix("self::") {
        let (module_dir, _) = rust_module_context(source, available)?;
        append_rust_module_prefixes(&mut bases, &module_dir, relative);
    } else if module.starts_with("super::") {
        let (mut module_dir, crate_root) = rust_module_context(source, available)?;
        let mut relative = module.as_str();
        let mut levels = 0;
        while let Some(rest) = relative.strip_prefix("super::") {
            levels += 1;
            relative = rest;
        }
        for _ in 0..levels {
            if module_dir == crate_root || !module_dir.pop() {
                return None;
            }
        }
        append_rust_module_prefixes(&mut bases, &module_dir, relative);
    } else if source
        .extension()
        .is_some_and(|extension| extension == "rs")
    {
        let (_, crate_root) = rust_module_context(source, available)?;
        let module = module.strip_suffix("::*").unwrap_or(&module);
        let module = module.strip_suffix("::self").unwrap_or(module);
        let segments: Vec<&str> = module
            .split("::")
            .filter(|segment| !segment.is_empty())
            .collect();
        for end in (1..=segments.len()).rev() {
            let module_path: PathBuf = segments[..end].iter().collect();
            if let Some(target) = find_module_candidate(&crate_root.join(module_path), available) {
                return Some(target);
            }
        }
        return None;
    } else if module.starts_with('.') || module.starts_with('/') {
        bases.push(source_parent.join(&module));
    } else {
        let module_path = PathBuf::from(module.replace("::", "/").replace('.', "/"));
        bases.push(module_path.clone());
        bases.push(Path::new("src").join(&module_path));
        bases.push(source_parent.join(module_path));
    }

    for base in bases {
        if let Some(target) = find_module_candidate(&base, available) {
            return Some(target);
        }
    }
    None
}

fn find_module_candidate(base: &Path, available: &[PathBuf]) -> Option<PathBuf> {
    let base = normalize_path(base).ok()?;
    let mut candidates = Vec::new();
    add_path_candidates(&base, &mut candidates);
    candidates
        .into_iter()
        .find(|candidate| available.binary_search(candidate).is_ok())
}

fn rust_module_context(source: &Path, available: &[PathBuf]) -> Option<(PathBuf, PathBuf)> {
    if source.extension()? != "rs" {
        return None;
    }

    let source_parent = source.parent().unwrap_or_else(|| Path::new("."));
    let mut ancestor = source_parent.to_path_buf();
    let mut crate_root = None;
    loop {
        if ["lib.rs", "main.rs"]
            .iter()
            .any(|root_file| available.contains(&ancestor.join(root_file)))
        {
            crate_root = Some(ancestor.clone());
            break;
        }
        if !ancestor.pop() {
            break;
        }
    }

    let crate_root = crate_root.unwrap_or_else(|| {
        let mut prefix = PathBuf::new();
        for component in source.components() {
            prefix.push(component.as_os_str());
            if component.as_os_str() == "src" {
                return prefix;
            }
        }
        PathBuf::new()
    });
    let file_name = source.file_name()?;
    let module_dir = if ["lib.rs", "main.rs", "mod.rs"].contains(&file_name.to_str()?) {
        source_parent.to_path_buf()
    } else {
        source_parent.join(source.file_stem()?)
    };
    Some((module_dir, crate_root))
}

fn append_rust_module_prefixes(bases: &mut Vec<PathBuf>, module_dir: &Path, relative: &str) {
    let segments: Vec<&str> = relative.split("::").collect();
    for end in (1..=segments.len()).rev() {
        let module_path: PathBuf = segments[..end].iter().collect();
        bases.push(module_dir.join(module_path));
    }
}

fn python_relative_base(source_parent: &Path, level: usize, module: &str) -> Option<PathBuf> {
    if level > source_parent.components().count() {
        return None;
    }
    let mut package = source_parent.to_path_buf();
    for _ in 1..level {
        if !package.pop() {
            return None;
        }
    }
    if !module.is_empty() {
        package.push(module.replace('.', "/"));
    }
    normalize_path(&package).ok()
}

fn rust_use_paths(raw: &str) -> Option<Vec<String>> {
    let tree = raw
        .trim()
        .strip_prefix("pub use ")
        .or_else(|| raw.trim().strip_prefix("use "))?
        .trim()
        .trim_end_matches(';');
    let mut paths = Vec::new();
    expand_rust_use_tree("", tree, &mut paths);
    Some(paths)
}

fn expand_rust_use_tree(prefix: &str, tree: &str, output: &mut Vec<String>) {
    let tree = tree.trim();
    if tree.is_empty() {
        return;
    }
    if let Some((path, children)) = rust_use_group(tree) {
        let path = path.trim().trim_end_matches(':');
        let nested_prefix = join_rust_use_path(prefix, path);
        for child in split_top_level_commas(children) {
            expand_rust_use_tree(&nested_prefix, child, output);
        }
        return;
    }

    let path = tree
        .split_once(" as ")
        .map_or(tree, |(path, _)| path)
        .trim();
    let path = path.strip_suffix("::*").unwrap_or(path);
    if path == "self" {
        if !prefix.is_empty() {
            output.push(prefix.to_owned());
        }
    } else {
        let path = path.strip_suffix("::self").unwrap_or(path);
        let joined = join_rust_use_path(prefix, path);
        if !joined.is_empty() && joined != "*" {
            output.push(joined);
        }
    }
}

fn rust_use_group(tree: &str) -> Option<(&str, &str)> {
    let mut depth = 0_usize;
    let mut opening = None;
    for (index, byte) in tree.bytes().enumerate() {
        match byte {
            b'{' => {
                if depth == 0 {
                    opening = Some(index);
                }
                depth = depth.saturating_add(1);
            }
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    if index + 1 != tree.len() {
                        return None;
                    }
                    let opening = opening?;
                    return Some((&tree[..opening], &tree[opening + 1..index]));
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0;
    for (index, byte) in input.bytes().enumerate() {
        match byte {
            b'{' => depth = depth.saturating_add(1),
            b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                items.push(&input[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    items.push(&input[start..]);
    items
}

fn join_rust_use_path(prefix: &str, path: &str) -> String {
    match (prefix.is_empty(), path.is_empty()) {
        (true, _) => path.to_owned(),
        (_, true) => prefix.to_owned(),
        _ => format!("{prefix}::{path}"),
    }
}

fn python_import_modules(raw: &str) -> Option<Vec<&str>> {
    let imports = raw.trim().strip_prefix("import ")?;
    if imports.contains(" from ") || !imports.contains(',') {
        return None;
    }
    Some(
        imports
            .split(',')
            .filter_map(|module| {
                let module = module.trim().split(" as ").next()?.trim();
                (!module.is_empty()).then_some(module)
            })
            .collect(),
    )
}

fn python_from_clause(raw: &str) -> Option<(&str, Vec<&str>)> {
    let (module, _) = raw.trim().strip_prefix("from ")?.split_once(" import ")?;
    Some((module.trim(), python_from_import_names(raw)))
}

fn python_from_import_names(raw: &str) -> Vec<&str> {
    let Some((_, imported)) = raw
        .trim()
        .strip_prefix("from ")
        .and_then(|statement| statement.split_once(" import "))
    else {
        return Vec::new();
    };
    imported
        .trim()
        .trim_matches(['(', ')'])
        .split(',')
        .filter_map(|name| {
            let name = name.trim().split(" as ").next()?.trim();
            (!name.is_empty() && name != "*").then_some(name)
        })
        .collect()
}

fn add_path_candidates(base: &Path, candidates: &mut Vec<PathBuf>) {
    candidates.push(base.to_path_buf());
    if base.extension().is_none() {
        for extension in ["js", "jsx", "py", "rs", "ts", "tsx"] {
            candidates.push(base.with_extension(extension));
        }
        for index in [
            "__init__.py",
            "index.js",
            "index.ts",
            "index.tsx",
            "lib.rs",
            "mod.rs",
        ] {
            candidates.push(base.join(index));
        }
    }
}

fn extract_specifier(raw: &str) -> &str {
    let raw = raw.trim().trim_end_matches(';').trim();
    if let Some((_, after)) = raw.rsplit_once(" from ") {
        return after.trim().trim_matches(['\'', '"', '`']);
    }
    if let Some(rest) = raw.strip_prefix("from ") {
        return rest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches(['\'', '"', '`']);
    }
    if let Some(rest) = raw.strip_prefix("import ") {
        return rest
            .split([' ', ','])
            .next()
            .unwrap_or("")
            .trim_matches(['\'', '"', '`']);
    }
    raw.strip_prefix("pub use ")
        .or_else(|| raw.strip_prefix("use "))
        .unwrap_or(raw)
        .trim()
        .trim_end_matches(';')
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn file(path: &str, imports: &[&str]) -> GraphFile {
        GraphFile {
            path: PathBuf::from(path),
            imports: imports.iter().map(|item| (*item).to_owned()).collect(),
        }
    }

    #[test]
    fn resolves_relative_imports_and_ignores_external_imports() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file("src/main.ts", &["./util", "react"]),
            file("src/util.ts", &["./main"]),
            file("vendor/react.ts", &[]),
        ])?;
        assert_eq!(graph.node_count(), 3);
        assert_eq!(graph.edge_count(), 2);
        assert_eq!(graph.dependencies(Path::new("src/main.ts")).len(), 1);
        assert_eq!(graph.reachable(Path::new("src/main.ts")).len(), 2);
        Ok(())
    }

    #[test]
    fn resolves_rust_crate_and_module_imports() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file(
                "src/main.rs",
                &["use crate::parser;", "use crate::util::Thing;"],
            ),
            file("src/parser.rs", &[]),
            file("src/util.rs", &[]),
        ])?;
        assert_eq!(graph.edge_count(), 2);
        assert_eq!(graph.dependencies(Path::new("src/main.rs")).len(), 2);
        Ok(())
    }

    #[test]
    fn resolves_crate_imports_from_workspace_member_root() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file(
                "crates/foo/src/lib.rs",
                &["use crate::parser;", "use parser::Parser;"],
            ),
            file("crates/foo/src/parser.rs", &[]),
            file("src/parser.rs", &[]),
        ])?;
        assert_eq!(
            graph.dependencies(Path::new("crates/foo/src/lib.rs")),
            [Path::new("crates/foo/src/parser.rs")]
        );
        Ok(())
    }

    #[test]
    fn prefers_specific_rust_module_candidates_in_order() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file(
                "src/main.rs",
                &["use crate::foo::bar::Thing;", "use crate::foo::Thing;"],
            ),
            file("src/foo/bar.rs", &[]),
            file("src/foo.rs", &[]),
            file("foo.rs", &[]),
        ])?;
        let dependencies = graph.dependencies(Path::new("src/main.rs"));
        assert_eq!(dependencies.len(), 2);
        assert!(dependencies.contains(&Path::new("src/foo/bar.rs")));
        assert!(dependencies.contains(&Path::new("src/foo.rs")));
        assert!(!dependencies.contains(&Path::new("foo.rs")));
        Ok(())
    }

    #[test]
    fn resolves_multiple_python_imports() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file("pkg/module.py", &["import a, b", "from . import a, b"]),
            file("pkg/a.py", &[]),
            file("pkg/b.py", &[]),
        ])?;
        assert_eq!(graph.edge_count(), 2);
        assert_eq!(
            graph.dependencies(Path::new("pkg/module.py")),
            [Path::new("pkg/a.py"), Path::new("pkg/b.py")]
        );
        Ok(())
    }

    #[test]
    fn expands_nested_grouped_rust_use_trees() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file(
                "src/lib.rs",
                &[
                    "use crate::{foo, bar};",
                    "use crate::{foo::{self, bar as renamed, baz}, qux};",
                ],
            ),
            file("src/foo.rs", &[]),
            file("src/bar.rs", &[]),
            file("src/foo/bar.rs", &[]),
            file("src/foo/baz.rs", &[]),
            file("src/qux.rs", &[]),
        ])?;
        assert_eq!(graph.edge_count(), 5);
        let dependencies = graph.dependencies(Path::new("src/lib.rs"));
        assert_eq!(dependencies.len(), 5);
        for expected in [
            "src/bar.rs",
            "src/foo.rs",
            "src/foo/bar.rs",
            "src/foo/baz.rs",
            "src/qux.rs",
        ] {
            assert!(dependencies.contains(&Path::new(expected)));
        }
        Ok(())
    }

    #[test]
    fn resolves_unqualified_rust_item_glob_and_grouped_imports() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file(
                "src/lib.rs",
                &[
                    "use foo::Thing;",
                    "use bar::*;",
                    "use grouped::{one, two};",
                    "use serde::Serialize;",
                ],
            ),
            file("src/foo.rs", &[]),
            file("src/bar.rs", &[]),
            file("src/grouped/one.rs", &[]),
            file("src/grouped/two.rs", &[]),
        ])?;
        let dependencies = graph.dependencies(Path::new("src/lib.rs"));
        assert_eq!(dependencies.len(), 4);
        for expected in [
            "src/foo.rs",
            "src/bar.rs",
            "src/grouped/one.rs",
            "src/grouped/two.rs",
        ] {
            assert!(dependencies.contains(&Path::new(expected)));
        }
        assert!(!dependencies.contains(&Path::new("src/serde.rs")));
        Ok(())
    }

    #[test]
    fn unqualified_rust_import_prefers_deeper_module_path_when_present() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file("src/lib.rs", &["use foo::Thing;"]),
            file("src/foo.rs", &[]),
            file("src/foo/Thing.rs", &[]),
        ])?;
        assert_eq!(
            graph.dependencies(Path::new("src/lib.rs")),
            [Path::new("src/foo/Thing.rs")]
        );
        Ok(())
    }

    #[test]
    fn resolves_rust_self_and_super_imports_by_module_directory() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file("src/lib.rs", &["use self::root_child;"]),
            file("src/root_child.rs", &[]),
            file("src/bin/tool/main.rs", &["use self::root_child;"]),
            file("src/bin/tool/root_child.rs", &[]),
            file("src/foo.rs", &["use self::child;", "use super::bar;"]),
            file("src/foo/child.rs", &[]),
            file("src/bar.rs", &[]),
            file(
                "src/foo/mod.rs",
                &["use self::nested;", "use super::sibling;"],
            ),
            file("src/foo/nested.rs", &[]),
            file("src/sibling.rs", &[]),
            file(
                "src/foo/nested/bar.rs",
                &["use super::sibling;", "use super::super::common;"],
            ),
            file("src/foo/nested/sibling.rs", &[]),
            file("src/foo/common.rs", &[]),
        ])?;

        assert_eq!(graph.edge_count(), 8);
        assert_eq!(
            graph.dependencies(Path::new("src/lib.rs")),
            [Path::new("src/root_child.rs")]
        );
        assert_eq!(
            graph.dependencies(Path::new("src/bin/tool/main.rs")),
            [Path::new("src/bin/tool/root_child.rs")]
        );
        assert_eq!(
            graph.dependencies(Path::new("src/foo.rs")),
            [Path::new("src/bar.rs"), Path::new("src/foo/child.rs")]
        );
        assert_eq!(
            graph.dependencies(Path::new("src/foo/nested/bar.rs")),
            [
                Path::new("src/foo/common.rs"),
                Path::new("src/foo/nested/sibling.rs")
            ]
        );
        Ok(())
    }

    #[test]
    fn resolves_python_import_statements() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file(
                "app.py",
                &["import util as helpers", "from package.core import run"],
            ),
            file("util.py", &[]),
            file("package/core.py", &[]),
        ])?;
        assert_eq!(graph.edge_count(), 2);
        Ok(())
    }

    #[test]
    fn resolves_python_relative_imports_from_containing_package() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file(
                "app/pkg/sub/module.py",
                &["from .utils import run", "from ..shared import value"],
            ),
            file("app/pkg/sub/utils.py", &[]),
            file("app/pkg/shared.py", &[]),
        ])?;
        assert_eq!(graph.edge_count(), 2);
        assert_eq!(
            graph.dependencies(Path::new("app/pkg/sub/module.py")),
            [
                Path::new("app/pkg/shared.py"),
                Path::new("app/pkg/sub/utils.py")
            ]
        );
        Ok(())
    }

    #[test]
    fn resolves_python_from_imports_to_base_and_submodules() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file(
                "app/module.py",
                &["from package import submodule", "from package import a, b"],
            ),
            file("package/__init__.py", &[]),
            file("package/submodule.py", &[]),
            file("package/a.py", &[]),
            file("package/b.py", &[]),
        ])?;
        assert_eq!(graph.edge_count(), 4);
        assert_eq!(
            graph.dependencies(Path::new("app/module.py")),
            [
                Path::new("package/__init__.py"),
                Path::new("package/a.py"),
                Path::new("package/b.py"),
                Path::new("package/submodule.py"),
            ]
        );
        Ok(())
    }

    #[test]
    fn resolves_from_dot_import_sibling() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file("pkg/module.py", &["from . import sibling"]),
            file("pkg/sibling.py", &[]),
        ])?;
        assert_eq!(
            graph.dependencies(Path::new("pkg/module.py")),
            [Path::new("pkg/sibling.py")]
        );
        Ok(())
    }

    #[test]
    fn root_escaping_python_relative_import_is_unresolved() -> Result<()> {
        let graph = DependencyGraph::from_files([
            file(
                "pkg/module.py",
                &["from ..outside import value", "from ...outside import run"],
            ),
            file("outside.py", &[]),
        ])?;
        assert_eq!(graph.edge_count(), 0);
        Ok(())
    }

    #[test]
    fn rejects_repository_paths_that_escape_the_root() {
        let result = DependencyGraph::from_files([file("../escape.py", &[])]);
        assert!(matches!(
            result,
            Err(AstTrimError::Graph(message)) if message.contains("escapes repository root")
        ));
    }

    #[test]
    fn handles_empty_graph_and_deterministic_target_ranking() -> Result<()> {
        let empty = DependencyGraph::from_files([])?;
        assert!(empty.rank(&[]).is_empty());
        let graph = DependencyGraph::from_files([file("z.py", &[]), file("a.py", &["z"])])?;
        let first = graph.rank(&[PathBuf::from("a.py")]);
        let second = graph.rank(&[PathBuf::from("a.py")]);
        assert_eq!(first, second);
        assert_eq!(first[0].path, PathBuf::from("a.py"));
        Ok(())
    }

    proptest! {
        #[test]
        fn cyclic_graph_reachability_terminates_and_is_bounded(size in 1usize..30) {
            let files: Vec<GraphFile> = (0..size).map(|index| {
                let next = (index + 1) % size;
                file(&format!("m{index}.py"), &[&format!("m{next}")])
            }).collect();
            let graph = DependencyGraph::from_files(files).unwrap();
            prop_assert_eq!(graph.node_count(), size);
            prop_assert_eq!(graph.reachable(Path::new("m0.py")).len(), size);
            prop_assert_eq!(graph.rank(&[PathBuf::from("m0.py")]).len(), size);
        }
    }
}
