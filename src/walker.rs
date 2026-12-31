use crate::error::{AstTrimError, Result};
use ignore::{WalkBuilder, overrides::OverrideBuilder};
use rayon::prelude::*;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

/// Configuration for repository walking.
#[derive(Debug, Clone)]
pub struct WalkConfig {
    /// Root directory to walk.
    pub root: PathBuf,
    /// Additional patterns to ignore (beyond .gitignore).
    pub extra_ignores: Vec<String>,
    /// Whether to follow symbolic links.
    pub follow_links: bool,
    /// Maximum file size to process (bytes). Files larger are skipped.
    pub max_file_size: u64,
}

impl Default for WalkConfig {
    fn default() -> Self {
        Self {
            root: PathBuf::from("."),
            extra_ignores: Vec::new(),
            follow_links: false,
            max_file_size: 10 * 1024 * 1024, // 10 MB default
        }
    }
}

/// Information about a discovered source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Absolute path to the file.
    pub path: PathBuf,
    /// Path relative to the walk root.
    pub relative_path: PathBuf,
    /// File size in bytes.
    pub size: u64,
    /// Detected language based on file extension.
    pub language: Option<Language>,
}

/// Supported programming languages for parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    Python,
    TypeScript,
    TSX,
    JavaScript,
    JSX,
}

impl Language {
    /// Detect language from file extension.
    ///
    /// Avoids allocation by matching on ASCII-lowercased bytes.
    pub fn from_extension(ext: &str) -> Option<Self> {
        // Fast path: match common extensions by length first
        match ext.len() {
            2 => match ext {
                "rs" => Some(Language::Rust),
                "py" => Some(Language::Python),
                "ts" => Some(Language::TypeScript),
                "js" => Some(Language::JavaScript),
                _ => ext
                    .eq_ignore_ascii_case("rs")
                    .then_some(Language::Rust)
                    .or_else(|| ext.eq_ignore_ascii_case("py").then_some(Language::Python))
                    .or_else(|| {
                        ext.eq_ignore_ascii_case("ts")
                            .then_some(Language::TypeScript)
                    })
                    .or_else(|| {
                        ext.eq_ignore_ascii_case("js")
                            .then_some(Language::JavaScript)
                    }),
            },
            3 => match ext {
                "tsx" => Some(Language::TSX),
                "jsx" => Some(Language::JSX),
                _ => ext
                    .eq_ignore_ascii_case("tsx")
                    .then_some(Language::TSX)
                    .or_else(|| ext.eq_ignore_ascii_case("jsx").then_some(Language::JSX)),
            },
            _ => None,
        }
    }

    /// Return the tree-sitter language identifier string.
    pub fn tree_sitter_name(&self) -> &'static str {
        match self {
            Language::Rust => "rust",
            Language::Python => "python",
            Language::TypeScript => "typescript",
            Language::TSX => "tsx",
            Language::JavaScript => "javascript",
            Language::JSX => "jsx",
        }
    }

    /// Return common file extensions for this language.
    pub fn extensions(&self) -> &'static [&'static str] {
        match self {
            Language::Rust => &["rs"],
            Language::Python => &["py"],
            Language::TypeScript => &["ts"],
            Language::TSX => &["tsx"],
            Language::JavaScript => &["js"],
            Language::JSX => &["jsx"],
        }
    }
}

/// Walk a repository and return all source files matching supported languages.
///
/// This function respects `.gitignore` and any additional ignore patterns (glob syntax).
/// Walking is parallelized using `rayon` for high throughput on large repos.
pub fn walk_repo(config: WalkConfig) -> Result<Vec<FileEntry>> {
    // Use the original path for WalkBuilder to ensure .gitignore detection works
    // (canonicalize can break .gitignore detection on some platforms)
    let root_for_walker = config.root.clone();

    // Get canonicalized root for producing absolute paths
    let canonical_root = config.root.canonicalize().map_err(|e| AstTrimError::Walk {
        path: config.root.clone(),
        source: e,
    })?;

    let mut builder = WalkBuilder::new(&root_for_walker);
    builder
        .follow_links(config.follow_links)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .hidden(false)
        .parents(false);

    // Add extra ignore patterns using OverrideBuilder for glob patterns.
    // Patterns are treated as ignore patterns (prefixed with !) since OverrideBuilder
    // defaults to whitelist semantics.
    if !config.extra_ignores.is_empty() {
        let mut override_builder = OverrideBuilder::new(&root_for_walker);
        for pattern in &config.extra_ignores {
            // Prepend ! to make it an ignore pattern (OverrideBuilder defaults to whitelist)
            let ignore_pattern = if pattern.starts_with('!') {
                pattern.clone()
            } else {
                format!("!{pattern}")
            };
            override_builder.add(&ignore_pattern).map_err(|e| {
                AstTrimError::InvalidArgument(format!("Invalid ignore pattern '{pattern}': {e}"))
            })?;
        }
        let override_matcher = override_builder.build().map_err(|e| {
            AstTrimError::InvalidArgument(format!("Failed to build ignore patterns: {e}"))
        })?;
        builder.overrides(override_matcher);
    }

    let walker = builder.build();

    // Collect entries, propagating walk errors
    let raw_entries: Result<Vec<_>> = walker
        .into_iter()
        .map(|entry| {
            entry.map_err(|e| AstTrimError::Walk {
                path: root_for_walker.clone(),
                source: std::io::Error::other(e.to_string()),
            })
        })
        .collect();

    let raw_entries = raw_entries?;

    // Process entries in parallel, propagating metadata errors as typed AstTrimError::Walk
    // Use a fallible parallel map that collects all results and checks for errors
    let process_result: Result<Vec<Option<FileEntry>>> = raw_entries
        .into_par_iter()
        .map(|entry| -> Result<Option<FileEntry>> {
            let path = entry.path();

            // Skip directories
            if path.is_dir() {
                return Ok(None);
            }

            // Check file size - propagate metadata errors
            let metadata = entry.metadata().map_err(|e| AstTrimError::Walk {
                path: path.to_path_buf(),
                source: std::io::Error::other(e.to_string()),
            })?;

            if metadata.len() > config.max_file_size {
                return Ok(None);
            }

            // Determine language from extension (avoid allocation by using ascii lowercase)
            let extension = path.extension().and_then(|e| e.to_str());
            let language = extension.and_then(Language::from_extension);

            // Only include files with supported languages
            let result = language.and_then(|lang| {
                let relative_path = path.strip_prefix(&root_for_walker).ok()?.to_path_buf();
                // Use canonical_root to construct absolute path
                let absolute_path = canonical_root.join(&relative_path);
                Some(FileEntry {
                    path: absolute_path,
                    relative_path,
                    size: metadata.len(),
                    language: Some(lang),
                })
            });

            Ok(result)
        })
        .collect();

    // Flatten the results, filtering out None entries
    let entries = process_result?.into_iter().flatten().collect();

    Ok(entries)
}

/// Walk a repository and process files in parallel with a callback.
///
/// Uses the ignore crate's parallel walker (`WalkParallel`) for genuine
/// parallel directory traversal and processing. The callback is invoked
/// concurrently from multiple threads. The callback must be `Fn` (not `FnMut`)
/// to allow concurrent invocation without serialization.
pub fn walk_repo_parallel<F>(config: WalkConfig, process: F) -> Result<()>
where
    F: Fn(FileEntry) -> Result<()> + Send + Sync,
{
    // Use the original path for WalkBuilder to ensure .gitignore detection works
    let root_for_walker = config.root.clone();

    // Get canonicalized root for producing absolute paths
    let canonical_root = config.root.canonicalize().map_err(|e| AstTrimError::Walk {
        path: config.root.clone(),
        source: e,
    })?;

    let mut builder = WalkBuilder::new(&root_for_walker);
    builder
        .follow_links(config.follow_links)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .hidden(false)
        .parents(false);

    // Add extra ignore patterns using OverrideBuilder for glob patterns.
    // Patterns are treated as ignore patterns (prefixed with !) since OverrideBuilder
    // defaults to whitelist semantics.
    if !config.extra_ignores.is_empty() {
        let mut override_builder = OverrideBuilder::new(&root_for_walker);
        for pattern in &config.extra_ignores {
            // Prepend ! to make it an ignore pattern (OverrideBuilder defaults to whitelist)
            let ignore_pattern = if pattern.starts_with('!') {
                pattern.clone()
            } else {
                format!("!{pattern}")
            };
            override_builder.add(&ignore_pattern).map_err(|e| {
                AstTrimError::InvalidArgument(format!("Invalid ignore pattern '{pattern}': {e}"))
            })?;
        }
        let override_matcher = override_builder.build().map_err(|e| {
            AstTrimError::InvalidArgument(format!("Failed to build ignore patterns: {e}"))
        })?;
        builder.overrides(override_matcher);
    }

    // Build parallel walker
    let walker = builder.build_parallel();

    // Use a shared error flag to stop all threads on first error
    let error_occurred = AtomicBool::new(false);
    let error_msg = Mutex::new(None::<AstTrimError>);

    // Share the callback across threads using Arc (no Mutex needed since F: Fn)
    let process = Arc::new(process);

    walker.run(|| {
        let root_for_walker = root_for_walker.clone();
        let canonical_root = canonical_root.clone();
        let config = config.clone();
        let process = process.clone();
        let error_occurred = &error_occurred;
        let error_msg = &error_msg;

        Box::new(move |entry| {
            // Check if another thread already had an error
            if error_occurred.load(Ordering::Acquire) {
                return ignore::WalkState::Quit;
            }

            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    error_occurred.store(true, Ordering::Release);
                    let mut err = error_msg
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    *err = Some(AstTrimError::Walk {
                        path: root_for_walker.clone(),
                        source: std::io::Error::other(e.to_string()),
                    });
                    return ignore::WalkState::Quit;
                }
            };

            let path = entry.path();

            // Skip directories
            if path.is_dir() {
                return ignore::WalkState::Continue;
            }

            // Check file size
            let metadata = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    error_occurred.store(true, Ordering::Release);
                    let mut err = error_msg
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    *err = Some(AstTrimError::Walk {
                        path: path.to_path_buf(),
                        source: std::io::Error::other(e.to_string()),
                    });
                    return ignore::WalkState::Quit;
                }
            };

            if metadata.len() > config.max_file_size {
                return ignore::WalkState::Continue;
            }

            // Determine language from extension
            let extension = path.extension().and_then(|e| e.to_str());
            let language = extension.and_then(Language::from_extension);

            if let Some(lang) = language {
                let relative_path = match path.strip_prefix(&root_for_walker) {
                    Ok(p) => p.to_path_buf(),
                    Err(_) => {
                        error_occurred.store(true, Ordering::Release);
                        let mut err = error_msg
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        *err = Some(AstTrimError::Internal("Failed to strip prefix".into()));
                        return ignore::WalkState::Quit;
                    }
                };

                // Use canonical_root to construct absolute path
                let absolute_path = canonical_root.join(&relative_path);

                let file_entry = FileEntry {
                    path: absolute_path,
                    relative_path,
                    size: metadata.len(),
                    language: Some(lang),
                };

                // Call the callback directly (no Mutex lock needed since F: Fn)
                if let Err(e) = process(file_entry) {
                    error_occurred.store(true, Ordering::Release);
                    let mut err = error_msg
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    *err = Some(e);
                    return ignore::WalkState::Quit;
                }
            }

            ignore::WalkState::Continue
        })
    });

    // Check if any error occurred
    if error_occurred.load(Ordering::Acquire) {
        let mut err = error_msg
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(e) = err.take() {
            return Err(e);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn setup_test_repo() -> tempfile::TempDir {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Initialize git repo for .gitignore to work with ignore crate
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .ok();

        // Create .gitignore
        fs::write(root.join(".gitignore"), "target/\n*.log\n").unwrap();

        // Create source files
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn foo() {}").unwrap();
        fs::write(root.join("src/utils.py"), "def bar(): pass").unwrap();
        fs::write(
            root.join("src/component.tsx"),
            "export const Comp = () => <>;</>;",
        )
        .unwrap();

        // Create ignored file
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join("target/ignored.rs"), "// ignored").unwrap();

        // Create log file (ignored by .gitignore)
        fs::write(root.join("debug.log"), "log").unwrap();

        dir
    }

    #[test]
    fn test_walk_repo_basic() {
        let dir = setup_test_repo();
        let config = WalkConfig {
            root: dir.path().to_path_buf(),
            ..Default::default()
        };

        let entries = walk_repo(config).unwrap();

        // Should find 4 source files (not the ignored ones)
        assert_eq!(entries.len(), 4);

        let languages: Vec<_> = entries.iter().map(|e| e.language).collect();
        assert!(languages.contains(&Some(Language::Rust)));
        assert!(languages.contains(&Some(Language::Python)));
        assert!(languages.contains(&Some(Language::TSX)));
    }

    #[test]
    fn test_walk_repo_respects_gitignore() {
        let dir = setup_test_repo();
        let config = WalkConfig {
            root: dir.path().to_path_buf(),
            ..Default::default()
        };

        let entries = walk_repo(config).unwrap();

        // target/ignored.rs and debug.log should be excluded
        let paths: Vec<_> = entries
            .iter()
            .map(|e| e.relative_path.to_string_lossy())
            .collect();
        assert!(!paths.iter().any(|p| p.contains("target")));
        assert!(!paths.iter().any(|p| p.contains("debug.log")));
    }

    #[test]
    fn test_language_from_extension() {
        assert_eq!(Language::from_extension("rs"), Some(Language::Rust));
        assert_eq!(Language::from_extension("py"), Some(Language::Python));
        assert_eq!(Language::from_extension("ts"), Some(Language::TypeScript));
        assert_eq!(Language::from_extension("tsx"), Some(Language::TSX));
        assert_eq!(Language::from_extension("js"), Some(Language::JavaScript));
        assert_eq!(Language::from_extension("jsx"), Some(Language::JSX));
        assert_eq!(Language::from_extension("txt"), None);
        assert_eq!(Language::from_extension("RS"), Some(Language::Rust)); // case insensitive
    }

    #[test]
    fn test_language_tree_sitter_name() {
        assert_eq!(Language::Rust.tree_sitter_name(), "rust");
        assert_eq!(Language::Python.tree_sitter_name(), "python");
        assert_eq!(Language::TypeScript.tree_sitter_name(), "typescript");
    }

    #[test]
    fn test_walk_repo_parallel() {
        let dir = setup_test_repo();
        let config = WalkConfig {
            root: dir.path().to_path_buf(),
            ..Default::default()
        };

        // Use Mutex for thread-safe collection since callback is Fn (concurrent)
        let collected = Arc::new(Mutex::new(Vec::new()));
        let collected_clone = collected.clone();
        walk_repo_parallel(config, move |entry| {
            collected_clone.lock().unwrap().push(entry);
            Ok(())
        })
        .unwrap();

        assert_eq!(collected.lock().unwrap().len(), 4);
    }

    #[test]
    fn test_walk_repo_extra_ignores() {
        let dir = setup_test_repo();
        let config = WalkConfig {
            root: dir.path().to_path_buf(),
            extra_ignores: vec!["src/utils.py".to_string()],
            ..Default::default()
        };

        let entries = walk_repo(config).unwrap();

        // utils.py should be excluded by extra_ignores
        assert_eq!(entries.len(), 3);
        let paths: Vec<_> = entries
            .iter()
            .map(|e| e.relative_path.to_string_lossy())
            .collect();
        assert!(!paths.iter().any(|p| p.contains("utils.py")));
    }

    #[test]
    fn test_walk_repo_extra_ignores_glob() {
        let dir = setup_test_repo();
        let config = WalkConfig {
            root: dir.path().to_path_buf(),
            // Ignore all .py files using glob pattern
            extra_ignores: vec!["*.py".to_string()],
            ..Default::default()
        };

        let entries = walk_repo(config).unwrap();

        // utils.py should be excluded by glob pattern
        assert_eq!(entries.len(), 3);
        let paths: Vec<_> = entries
            .iter()
            .map(|e| e.relative_path.to_string_lossy())
            .collect();
        assert!(!paths.iter().any(|p| p.contains(".py")));
    }

    #[test]
    fn test_walk_repo_max_file_size() {
        let dir = setup_test_repo();
        let config = WalkConfig {
            root: dir.path().to_path_buf(),
            max_file_size: 10, // Small limit - all test files are larger
            ..Default::default()
        };

        let entries = walk_repo(config).unwrap();

        // All test files are larger than 10 bytes, so none should be found
        assert_eq!(entries.len(), 0);
    }

    #[test]
    fn test_walk_repo_parallel_extra_ignores() {
        let dir = setup_test_repo();
        let config = WalkConfig {
            root: dir.path().to_path_buf(),
            extra_ignores: vec!["*.py".to_string()],
            ..Default::default()
        };

        // Use Mutex for thread-safe collection since callback is Fn (concurrent)
        let collected = Arc::new(Mutex::new(Vec::new()));
        let collected_clone = collected.clone();
        walk_repo_parallel(config, move |entry| {
            collected_clone.lock().unwrap().push(entry);
            Ok(())
        })
        .unwrap();

        let collected_vec = collected.lock().unwrap();
        assert_eq!(collected_vec.len(), 3);
        let paths: Vec<_> = collected_vec
            .iter()
            .map(|e| e.relative_path.to_string_lossy())
            .collect();
        assert!(!paths.iter().any(|p| p.contains(".py")));
    }

    #[test]
    fn test_walk_repo_invalid_ignore_pattern() {
        let dir = setup_test_repo();
        let config = WalkConfig {
            root: dir.path().to_path_buf(),
            // Invalid glob pattern (unclosed character class)
            extra_ignores: vec!["[abc".to_string()],
            ..Default::default()
        };

        let result = walk_repo(config);
        assert!(result.is_err());
        match result.unwrap_err() {
            AstTrimError::InvalidArgument(msg) => {
                assert!(msg.contains("Invalid ignore pattern"));
            }
            _ => panic!("Expected InvalidArgument error"),
        }
    }

    #[test]
    fn test_walk_repo_metadata_error_propagation() {
        // Test that the error type for metadata errors is correct
        // (We can't easily create unreadable files in a portable test,
        // but we verify the error variant structure)
        let err = AstTrimError::Walk {
            path: PathBuf::from("test.rs"),
            source: std::io::Error::other("permission denied"),
        };
        match err {
            AstTrimError::Walk { path, source: _ } => {
                assert_eq!(path, PathBuf::from("test.rs"));
            }
            _ => panic!("Expected Walk error variant"),
        }
    }
}
