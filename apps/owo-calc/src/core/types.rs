//! Shared pure domain types for `apps/owo-calc/src/core/`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::core::limits::{LimitError, MAX_TAB_LINES, TAB_LINE_BITSET_WORDS};
use crate::core::number::NumberError;

/// Pure core evaluation and validation errors (`CALC-INV-04`).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CoreError {
    #[error(transparent)]
    Limit(#[from] LimitError),

    #[error("evaluation exceeded MAX_EVAL_STEPS_PER_TAB ({max_steps})")]
    EvalStepBudgetExceeded { max_steps: usize },

    #[error("expression nesting exceeded MAX_EXPR_DEPTH ({max_depth})")]
    ExprDepthExceeded { max_depth: usize },

    #[error("invalid frontmatter: {0}")]
    InvalidFrontmatter(String),

    #[error("line {line}: {source}")]
    Number {
        line: usize,
        #[source]
        source: NumberError,
    },

    #[error("line {line}: {message}")]
    Parse { line: usize, message: String },

    #[error("line {line}: undefined variable '{name}'")]
    UndefinedVariable { line: usize, name: String },

    #[error("line {line}: 'prev' referenced before any evaluated value")]
    NoPreviousValue { line: usize },
}

/// Classification of a single line in a `mathmd/1` tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineKind {
    Frontmatter,
    Blank,
    Comment,
    Heading,
    Assignment,
    Expression,
}

/// Parsed optional `owo: mathmd/1` YAML-subset frontmatter header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabFrontmatter {
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
}

/// Evaluation outcome for one 1-indexed line in a tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalLine {
    pub line: usize,
    pub kind: LineKind,
    pub raw: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Deterministic evaluation snapshot for a single `.mmd` tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabEvalResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontmatter: Option<TabFrontmatter>,
    pub lines: Vec<EvalLine>,
    pub vars: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kpi: Option<String>,
    pub error_count: usize,
    pub steps_used: usize,
}

/// 512-bit line bitset matching `MAX_TAB_LINES = 512` (`CALC-INV-05`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct TabLineBitset {
    words: [u64; TAB_LINE_BITSET_WORDS],
}

impl TabLineBitset {
    /// Returns an empty bitset.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            words: [0u64; TAB_LINE_BITSET_WORDS],
        }
    }

    /// Marks 0-indexed `line_idx` if `< MAX_TAB_LINES`.
    pub fn set(&mut self, line_idx: usize) -> bool {
        if line_idx >= MAX_TAB_LINES {
            return false;
        }
        let word = line_idx / 64;
        let bit = line_idx % 64;
        if let Some(slot) = self.words.get_mut(word) {
            *slot |= 1u64 << bit;
            return true;
        }
        false
    }

    /// Returns `true` when 0-indexed `line_idx` is set.
    #[must_use]
    pub fn contains(&self, line_idx: usize) -> bool {
        if line_idx >= MAX_TAB_LINES {
            return false;
        }
        let word = line_idx / 64;
        let bit = line_idx % 64;
        self.words
            .get(word)
            .is_some_and(|slot| (*slot & (1u64 << bit)) != 0)
    }

    /// Returns the number of set bits.
    #[must_use]
    pub fn count_ones(&self) -> usize {
        self.words.iter().map(|w| w.count_ones() as usize).sum()
    }
}
