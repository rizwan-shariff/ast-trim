//! Deterministic token-budget pruning with exact counting of rendered output.

use crate::error::Result;
use crate::tokenizer::count_tokens;

/// A candidate source fragment and its compact fallback representation.
///
/// The full form is attempted first. If it cannot fit, the signature form is
/// tried; the item is omitted if neither form fits alongside higher-ranked
/// selections. Text is borrowed until the final result is assembled.
#[derive(Debug, Clone, Copy)]
pub struct BudgetItem<'a> {
    /// Stable identifier, used to resolve equal-priority ordering.
    pub key: &'a str,
    /// Full implementation or original source text.
    pub full_text: &'a str,
    /// Compact signature/docstring form. Empty means no fallback is available.
    pub signature_text: &'a str,
    /// Higher values are considered first.
    pub priority: f64,
}

/// Result of applying a token budget to candidate fragments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetResult {
    /// Rendered selected text in original input order.
    pub text: String,
    /// Exact token count of `text` using the configured tokenizer.
    pub token_count: usize,
    /// Keys of included items, in rendered order.
    pub selected_keys: Vec<String>,
    /// Keys retained in compact signature form, in rendered order.
    pub compacted_keys: Vec<String>,
}

/// Select and render fragments without exceeding `max_tokens`.
///
/// Each tentative selection is counted as part of the complete rendered text,
/// rather than summing isolated token counts (which can be incorrect at text
/// boundaries). Items are considered by descending priority, then key and input
/// position; selected fragments are rendered in their original input order.
pub fn prune_to_budget(items: &[BudgetItem<'_>], max_tokens: usize) -> Result<BudgetResult> {
    prune_with_counter(items, max_tokens, count_tokens)
}

/// Variant of [`prune_to_budget`] accepting an exact caller-supplied counter.
///
/// This is useful for embedding applications with a model-specific tokenizer;
/// the returned count and fit guarantee are relative to the provided counter.
pub fn prune_with_counter<F>(
    items: &[BudgetItem<'_>],
    max_tokens: usize,
    mut count: F,
) -> Result<BudgetResult>
where
    F: FnMut(&str) -> Result<usize>,
{
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by(|left, right| {
        items[*right]
            .priority
            .total_cmp(&items[*left].priority)
            .then_with(|| items[*left].key.cmp(items[*right].key))
            .then_with(|| left.cmp(right))
    });

    let mut selections = vec![Selection::Omitted; items.len()];
    for index in order {
        let item = items[index];
        if try_select(
            index,
            Selection::Full,
            &mut selections,
            items,
            max_tokens,
            &mut count,
        )? {
            continue;
        }
        if !item.signature_text.is_empty() && item.signature_text != item.full_text {
            let _ = try_select(
                index,
                Selection::Compact,
                &mut selections,
                items,
                max_tokens,
                &mut count,
            )?;
        }
    }

    let mut text = String::new();
    let mut selected_keys = Vec::new();
    let mut compacted_keys = Vec::new();
    for (index, selection) in selections.iter().enumerate() {
        let fragment = match selection {
            Selection::Omitted => continue,
            Selection::Full => items[index].full_text,
            Selection::Compact => {
                compacted_keys.push(items[index].key.to_owned());
                items[index].signature_text
            }
        };
        text.push_str(fragment);
        selected_keys.push(items[index].key.to_owned());
    }
    let token_count = count(&text)?;
    if token_count > max_tokens {
        return Err(crate::error::AstTrimError::Budget(format!(
            "final output contains {token_count} tokens, exceeding budget {max_tokens}"
        )));
    }
    Ok(BudgetResult {
        text,
        token_count,
        selected_keys,
        compacted_keys,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Selection {
    Omitted,
    Full,
    Compact,
}

fn try_select<F>(
    index: usize,
    selection: Selection,
    selections: &mut [Selection],
    items: &[BudgetItem<'_>],
    max_tokens: usize,
    count: &mut F,
) -> Result<bool>
where
    F: FnMut(&str) -> Result<usize>,
{
    selections[index] = selection;
    let candidate = render(items, selections);
    if count(&candidate)? <= max_tokens {
        Ok(true)
    } else {
        selections[index] = Selection::Omitted;
        Ok(false)
    }
}

fn render(items: &[BudgetItem<'_>], selections: &[Selection]) -> String {
    let capacity = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match selections[index] {
            Selection::Omitted => None,
            Selection::Full => Some(item.full_text.len()),
            Selection::Compact => Some(item.signature_text.len()),
        })
        .sum();
    let mut output = String::with_capacity(capacity);
    for (index, item) in items.iter().enumerate() {
        match selections[index] {
            Selection::Omitted => {}
            Selection::Full => output.push_str(item.full_text),
            Selection::Compact => output.push_str(item.signature_text),
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn item(
        key: &'static str,
        full_text: &'static str,
        signature_text: &'static str,
        priority: f64,
    ) -> BudgetItem<'static> {
        BudgetItem {
            key,
            full_text,
            signature_text,
            priority,
        }
    }

    fn char_counter(text: &str) -> Result<usize> {
        Ok(text.chars().count())
    }

    #[test]
    fn prefers_full_then_compact_and_renders_original_order() -> Result<()> {
        let candidates = [
            item("second", "B-body", "B", 1.0),
            item("first", "A-body", "A", 2.0),
        ];
        let result = prune_with_counter(&candidates, 3, char_counter)?;
        assert_eq!(result.text, "BA");
        assert_eq!(result.token_count, 2);
        assert_eq!(result.selected_keys, ["second", "first"]);
        assert_eq!(result.compacted_keys, ["second", "first"]);
        Ok(())
    }

    #[test]
    fn boundary_tokenizer_count_is_measured_on_whole_output() -> Result<()> {
        let candidates = [item("a", "ab", "", 1.0), item("b", "cd", "", 1.0)];
        let result = prune_with_counter(&candidates, 2, |text| Ok(text.len().div_ceil(3)))?;
        assert_eq!(result.text, "abcd");
        assert_eq!(result.token_count, 2);
        Ok(())
    }

    #[test]
    fn token_counter_errors_propagate() {
        let candidates = [item("source", "body", "signature", 1.0)];
        let result = prune_with_counter(&candidates, 10, |_| {
            Err(crate::error::AstTrimError::TokenCount(
                "counter unavailable".to_owned(),
            ))
        });
        assert!(matches!(
            result,
            Err(crate::error::AstTrimError::TokenCount(message))
                if message == "counter unavailable"
        ));
    }

    #[test]
    fn zero_budget_and_empty_input_are_safe() -> Result<()> {
        let result = prune_with_counter(&[item("x", "nonempty", "", 1.0)], 0, char_counter)?;
        assert_eq!(result.text, "");
        assert_eq!(result.token_count, 0);
        let empty = prune_with_counter(&[], 0, char_counter)?;
        assert_eq!(
            empty,
            BudgetResult {
                text: String::new(),
                token_count: 0,
                selected_keys: Vec::new(),
                compacted_keys: Vec::new()
            }
        );
        Ok(())
    }

    proptest! {
        #[test]
        fn output_never_exceeds_budget_and_remains_valid_utf8(
            fragments in prop::collection::vec("[a-zA-Z0-9 é🦀]{0,20}", 0..20),
            budget in 0usize..100
        ) {
            let candidates: Vec<BudgetItem<'_>> = fragments.iter().enumerate().map(|(index, text)| {
                BudgetItem { key: "stable", full_text: text, signature_text: "", priority: index as f64 }
            }).collect();
            let result = prune_with_counter(&candidates, budget, |text| Ok(text.chars().count())).unwrap();
            prop_assert!(result.token_count <= budget);
            prop_assert_eq!(result.token_count, result.text.chars().count());
            prop_assert!(std::str::from_utf8(result.text.as_bytes()).is_ok());
        }

        #[test]
        fn output_is_deterministic(
            fragments in prop::collection::vec("[a-z]{0,10}", 0..12),
            budget in 0usize..40
        ) {
            let candidates: Vec<BudgetItem<'_>> = fragments.iter().enumerate().map(|(index, text)| {
                BudgetItem { key: if index % 2 == 0 { "even" } else { "odd" }, full_text: text, signature_text: "", priority: (index % 3) as f64 }
            }).collect();
            let first = prune_with_counter(&candidates, budget, |text| Ok(text.len())).unwrap();
            let second = prune_with_counter(&candidates, budget, |text| Ok(text.len())).unwrap();
            prop_assert_eq!(first, second);
        }
    }
}
