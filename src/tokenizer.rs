use crate::error::{AstTrimError, Result};
use once_cell::sync::Lazy;
use rayon::prelude::*;
use std::sync::Mutex;
use tiktoken_rs::{CoreBPE, cl100k_base};

/// Default encoding model used for token counting (GPT-4 / cl100k_base).
pub const DEFAULT_ENCODING: &str = "cl100k_base";

/// Global tokenizer instance (lazy-initialized).
static TOKENIZER: Lazy<Mutex<Option<CoreBPE>>> = Lazy::new(|| Mutex::new(None));

/// Initialize the global tokenizer with the default encoding.
///
/// This must be called before any token counting operations.
/// Safe to call multiple times; subsequent calls are no-ops.
pub fn init_tokenizer() -> Result<()> {
    let mut guard = TOKENIZER
        .lock()
        .map_err(|_| AstTrimError::Internal("Tokenizer mutex poisoned".into()))?;

    if guard.is_none() {
        let bpe = cl100k_base().map_err(|e| {
            AstTrimError::TokenizerInit(format!("Failed to load cl100k_base encoding: {e}"))
        })?;
        *guard = Some(bpe);
    }
    Ok(())
}

/// Count tokens in a string using the global tokenizer.
///
/// Returns the number of tokens.
/// Returns an error if the tokenizer is not initialized.
pub fn count_tokens(text: &str) -> Result<usize> {
    let guard = TOKENIZER
        .lock()
        .map_err(|_| AstTrimError::Internal("Tokenizer mutex poisoned".into()))?;

    let bpe = guard.as_ref().ok_or_else(|| {
        AstTrimError::TokenizerInit(
            "Tokenizer not initialized. Call init_tokenizer() first.".into(),
        )
    })?;

    let tokens = bpe.encode_with_special_tokens(text);
    Ok(tokens.len())
}

/// Count tokens in a byte slice using the global tokenizer.
///
/// Returns the number of tokens.
/// Returns an error if the tokenizer is not initialized.
pub fn count_tokens_bytes(bytes: &[u8]) -> Result<usize> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| AstTrimError::TokenCount(format!("Invalid UTF-8: {e}")))?;
    count_tokens(text)
}

/// Token count result with breakdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenCount {
    /// Total token count.
    pub total: usize,
    /// Token count for the "signature" portion (if applicable).
    pub signature: Option<usize>,
    /// Token count for the "body" portion (if applicable).
    pub body: Option<usize>,
}

impl TokenCount {
    /// Create a simple total count.
    pub fn new(total: usize) -> Self {
        Self {
            total,
            signature: None,
            body: None,
        }
    }

    /// Create a count with signature/body breakdown.
    pub fn with_breakdown(total: usize, signature: usize, body: usize) -> Self {
        Self {
            total,
            signature: Some(signature),
            body: Some(body),
        }
    }
}

/// Count tokens for a file entry, reading the file content.
pub fn count_file_tokens(path: &std::path::Path) -> Result<TokenCount> {
    let content = std::fs::read_to_string(path).map_err(AstTrimError::Io)?;
    let total = count_tokens(&content)?;
    Ok(TokenCount::new(total))
}

/// Estimate tokens for a string without initializing the full tokenizer.
///
/// Uses a rough heuristic: ~4 characters per token for English code.
/// Useful for quick estimates before full tokenization.
pub fn estimate_tokens(text: &str) -> usize {
    // Rough heuristic: 1 token ≈ 4 characters for code
    text.len().div_ceil(4)
}

/// Batch count tokens for multiple strings in parallel.
///
/// More efficient than calling `count_tokens` repeatedly for many small strings.
pub fn count_tokens_batch(texts: &[&str]) -> Result<Vec<usize>> {
    let guard = TOKENIZER
        .lock()
        .map_err(|_| AstTrimError::Internal("Tokenizer mutex poisoned".into()))?;

    let bpe = guard.as_ref().ok_or_else(|| {
        AstTrimError::TokenizerInit(
            "Tokenizer not initialized. Call init_tokenizer() first.".into(),
        )
    })?;

    let counts: Vec<usize> = texts
        .par_iter()
        .map(|text| bpe.encode_with_special_tokens(text).len())
        .collect();

    Ok(counts)
}

/// Configuration for token counting behavior.
#[derive(Debug, Clone)]
pub struct TokenizerConfig {
    /// Whether to include special tokens in count (BOS, EOS, etc.)
    pub include_special_tokens: bool,
    /// Maximum tokens to return (caps the result, does not early-terminate counting).
    pub max_tokens: Option<usize>,
}

impl Default for TokenizerConfig {
    fn default() -> Self {
        Self {
            include_special_tokens: true,
            max_tokens: None,
        }
    }
}

/// Count tokens with custom configuration.
pub fn count_tokens_with_config(text: &str, config: &TokenizerConfig) -> Result<usize> {
    let guard = TOKENIZER
        .lock()
        .map_err(|_| AstTrimError::Internal("Tokenizer mutex poisoned".into()))?;

    let bpe = guard.as_ref().ok_or_else(|| {
        AstTrimError::TokenizerInit(
            "Tokenizer not initialized. Call init_tokenizer() first.".into(),
        )
    })?;

    let tokens = if config.include_special_tokens {
        bpe.encode_with_special_tokens(text)
    } else {
        bpe.encode_ordinary(text)
    };

    let count = tokens.len();

    if let Some(max) = config.max_tokens {
        Ok(count.min(max))
    } else {
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_tokenizer_init() {
        init_tokenizer().unwrap();
        // Second call should be no-op
        init_tokenizer().unwrap();
    }

    #[test]
    fn test_count_tokens_simple() {
        init_tokenizer().unwrap();

        let count = count_tokens("fn main() {}").unwrap();
        assert!(count > 0);

        let count2 = count_tokens("fn main() { println!(\"hello\"); }").unwrap();
        assert!(count2 > count);
    }

    #[test]
    fn test_count_tokens_empty() {
        init_tokenizer().unwrap();
        let count = count_tokens("").unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn test_count_tokens_unicode() {
        init_tokenizer().unwrap();

        let count = count_tokens("fn hello() { // 你好 }").unwrap();
        assert!(count > 0);
    }

    #[test]
    fn test_count_file_tokens() {
        init_tokenizer().unwrap();

        let dir = tempdir().unwrap();
        let file = dir.path().join("test.rs");
        fs::write(&file, "fn main() { println!(\"hello world\"); }").unwrap();

        let count = count_file_tokens(&file).unwrap();
        assert!(count.total > 0);
    }

    #[test]
    fn test_estimate_tokens() {
        init_tokenizer().unwrap();
        let text = "fn main() {}";
        let estimated = estimate_tokens(text);
        let actual = count_tokens(text).unwrap();

        // Estimate should be in the same ballpark (within 2x)
        assert!(estimated <= actual * 2);
        assert!(estimated * 2 >= actual);
    }

    #[test]
    fn test_count_tokens_batch() {
        init_tokenizer().unwrap();

        let texts = vec!["fn a() {}", "fn b() {}", "fn c() {}"];
        let counts = count_tokens_batch(&texts).unwrap();

        assert_eq!(counts.len(), 3);
        assert!(counts.iter().all(|&c| c > 0));
    }

    #[test]
    fn test_token_count_struct() {
        let simple = TokenCount::new(100);
        assert_eq!(simple.total, 100);
        assert_eq!(simple.signature, None);
        assert_eq!(simple.body, None);

        let breakdown = TokenCount::with_breakdown(100, 20, 80);
        assert_eq!(breakdown.total, 100);
        assert_eq!(breakdown.signature, Some(20));
        assert_eq!(breakdown.body, Some(80));
    }

    #[test]
    fn test_count_tokens_with_config() {
        init_tokenizer().unwrap();

        let text = "fn main() {}";
        let config = TokenizerConfig::default();
        let count = count_tokens_with_config(text, &config).unwrap();
        assert!(count > 0);

        let config_no_special = TokenizerConfig {
            include_special_tokens: false,
            ..Default::default()
        };
        let count_no_special = count_tokens_with_config(text, &config_no_special).unwrap();
        // Without special tokens should be <= with special tokens
        assert!(count_no_special <= count);
    }

    #[test]
    fn test_language_extensions() {
        use crate::walker::Language;

        assert_eq!(Language::Rust.extensions(), &["rs"]);
        assert_eq!(Language::Python.extensions(), &["py"]);
        assert_eq!(Language::TypeScript.extensions(), &["ts"]);
    }
}
