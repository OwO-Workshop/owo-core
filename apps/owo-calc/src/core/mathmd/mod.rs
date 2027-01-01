//! Pure `owo: mathmd/1` frontmatter and line-by-line exact arithmetic evaluator (`CALC-INV-01`..`CALC-INV-07`).

use std::collections::BTreeMap;

use crate::core::limits::{
    MAX_EVAL_STEPS_PER_TAB, MAX_EXPR_DEPTH, MAX_IDENT_LEN, validate_tab_source,
};
use crate::core::number::Dec128;
use crate::core::types::{CoreError, EvalLine, LineKind, TabEvalResult, TabFrontmatter};

/// Exact 28-decimal approximation of `π` for the built-in `π` constant.
const PI_DECIMAL_LITERAL: &str = "3.1415926535897932384626433833";

/// Evaluates a single `mathmd/1` tab deterministically with bounded caps and exact decimal math.
///
/// Only hard resource-budget violations (`LimitError`, `EvalStepBudgetExceeded`) abort evaluation
/// with `Err(...)`; syntax, frontmatter, domain, and depth errors are recorded per line so drafts
/// remain editable and readable.
pub fn evaluate_tab(source: &str) -> Result<TabEvalResult, CoreError> {
    let _line_count = validate_tab_source(source)?;
    let raw_lines: Vec<&str> = source.lines().collect();

    let (frontmatter, body_start_idx, mut eval_lines, mut error_count) =
        parse_frontmatter(&raw_lines);

    let mut vars: BTreeMap<String, Dec128> = BTreeMap::new();
    let mut prev: Option<Dec128> = None;
    let mut kpi: Option<String> = None;
    let mut steps_used: usize = 0;

    for (idx, raw) in raw_lines.iter().enumerate().skip(body_start_idx) {
        let line_no = idx + 1;
        let trimmed = raw.trim();

        if trimmed.is_empty() {
            eval_lines.push(EvalLine {
                line: line_no,
                kind: LineKind::Blank,
                raw: (*raw).to_owned(),
                binding: None,
                value: None,
                error: None,
            });
            continue;
        }
        if trimmed.starts_with('#') {
            eval_lines.push(EvalLine {
                line: line_no,
                kind: LineKind::Heading,
                raw: (*raw).to_owned(),
                binding: None,
                value: None,
                error: None,
            });
            continue;
        }
        if trimmed.starts_with("//") || trimmed.starts_with('>') {
            eval_lines.push(EvalLine {
                line: line_no,
                kind: LineKind::Comment,
                raw: (*raw).to_owned(),
                binding: None,
                value: None,
                error: None,
            });
            continue;
        }

        let code = strip_inline_comment(trimmed);
        if code.is_empty() {
            eval_lines.push(EvalLine {
                line: line_no,
                kind: LineKind::Comment,
                raw: (*raw).to_owned(),
                binding: None,
                value: None,
                error: None,
            });
            continue;
        }

        let (kind, binding, expr_src) = match split_assignment(code) {
            Some((name, rhs)) => (LineKind::Assignment, Some(name), rhs),
            None => (LineKind::Expression, None, code),
        };

        if let Some(ref name) = binding {
            if name == "prev" {
                error_count += 1;
                eval_lines.push(EvalLine {
                    line: line_no,
                    kind,
                    raw: (*raw).to_owned(),
                    binding,
                    value: None,
                    error: Some(format!(
                        "line {line_no}: cannot assign to reserved identifier 'prev'"
                    )),
                });
                continue;
            }
        }

        match evaluate_expression(expr_src, line_no, &vars, prev, &mut steps_used) {
            Ok(val) => {
                let formatted = val.to_string();
                prev = Some(val);
                kpi = Some(formatted.clone());
                if let Some(ref name) = binding {
                    vars.insert(name.clone(), val);
                }
                eval_lines.push(EvalLine {
                    line: line_no,
                    kind,
                    raw: (*raw).to_owned(),
                    binding,
                    value: Some(formatted),
                    error: None,
                });
            }
            Err(err @ CoreError::EvalStepBudgetExceeded { .. }) => return Err(err),
            Err(err) => {
                error_count += 1;
                eval_lines.push(EvalLine {
                    line: line_no,
                    kind,
                    raw: (*raw).to_owned(),
                    binding,
                    value: None,
                    error: Some(err.to_string()),
                });
            }
        }
    }

    let formatted_vars: BTreeMap<String, String> = vars
        .into_iter()
        .map(|(k, v)| (k, v.to_string()))
        .collect();

    Ok(TabEvalResult {
        frontmatter,
        lines: eval_lines,
        vars: formatted_vars,
        kpi,
        error_count,
        steps_used,
    })
}

fn parse_frontmatter(
    raw_lines: &[&str],
) -> (Option<TabFrontmatter>, usize, Vec<EvalLine>, usize) {
    let mut eval_lines = Vec::with_capacity(raw_lines.len());
    if raw_lines.first().map(|l| l.trim()) != Some("---") {
        return (None, 0, eval_lines, 0);
    }
    let Some(close_rel) = raw_lines.iter().skip(1).position(|l| l.trim() == "---") else {
        eval_lines.push(EvalLine {
            line: 1,
            kind: LineKind::Frontmatter,
            raw: raw_lines[0].to_owned(),
            binding: None,
            value: None,
            error: Some("line 1: unterminated '---' frontmatter block".to_owned()),
        });
        return (None, 1, eval_lines, 1);
    };

    let close_idx = close_rel + 1;
    let mut format: Option<String> = None;
    let mut title: Option<String> = None;
    let mut currency: Option<String> = None;
    let mut error_count: usize = 0;

    eval_lines.push(EvalLine {
        line: 1,
        kind: LineKind::Frontmatter,
        raw: raw_lines[0].to_owned(),
        binding: None,
        value: None,
        error: None,
    });

    for (offset, raw) in raw_lines[1..close_idx].iter().enumerate() {
        let line_no = offset + 2;
        let trimmed = raw.trim();
        let mut line_error: Option<String> = None;

        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim();
                let val = v.trim().trim_matches('"').trim_matches('\'').to_owned();
                match key {
                    "owo" => {
                        if val != "mathmd/1" {
                            line_error = Some(format!(
                                "line {line_no}: unsupported frontmatter format (expected 'mathmd/1')"
                            ));
                        } else {
                            format = Some(val);
                        }
                    }
                    "title" if !val.is_empty() => {
                        title = Some(val);
                    }
                    "currency" if !val.is_empty() => {
                        currency = Some(val);
                    }
                    _ => {}
                }
            } else {
                line_error = Some(format!(
                    "line {line_no}: expected 'key: value' entry in frontmatter"
                ));
            }
        }

        if line_error.is_some() {
            error_count += 1;
        }
        eval_lines.push(EvalLine {
            line: line_no,
            kind: LineKind::Frontmatter,
            raw: (*raw).to_owned(),
            binding: None,
            value: None,
            error: line_error,
        });
    }

    eval_lines.push(EvalLine {
        line: close_idx + 1,
        kind: LineKind::Frontmatter,
        raw: raw_lines[close_idx].to_owned(),
        binding: None,
        value: None,
        error: None,
    });

    let fm = TabFrontmatter {
        format: format.unwrap_or_else(|| "mathmd/1".to_owned()),
        title,
        currency,
    };
    (Some(fm), close_idx + 1, eval_lines, error_count)
}

fn strip_inline_comment(line: &str) -> &str {
    match line.find("//") {
        Some(pos) => line[..pos].trim(),
        None => line.trim(),
    }
}

fn split_assignment(code: &str) -> Option<(String, &str)> {
    let eq_pos = code.find('=')?;
    // Ignore `==` so future comparison operators are never misread as assignments.
    if code.as_bytes().get(eq_pos + 1) == Some(&b'=') {
        return None;
    }
    let lhs = code[..eq_pos].trim();
    let rhs = code[eq_pos + 1..].trim();
    if is_valid_ident(lhs) {
        Some((lhs.to_owned(), rhs))
    } else {
        None
    }
}

fn is_valid_ident(s: &str) -> bool {
    if s.is_empty() || s.len() > MAX_IDENT_LEN {
        return false;
    }
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Number(Dec128),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    LParen,
    RParen,
    Eof,
}

fn consume_step(steps_used: &mut usize) -> Result<(), CoreError> {
    *steps_used = steps_used.saturating_add(1);
    if *steps_used > MAX_EVAL_STEPS_PER_TAB {
        return Err(CoreError::EvalStepBudgetExceeded {
            max_steps: MAX_EVAL_STEPS_PER_TAB,
        });
    }
    Ok(())
}

fn tokenize(input: &str, line: usize, steps_used: &mut usize) -> Result<Vec<Token>, CoreError> {
    let mut tokens = Vec::new();
    let mut chars = input.char_indices().peekable();

    while let Some(&(idx, ch)) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        consume_step(steps_used)?;
        match ch {
            '+' => {
                chars.next();
                tokens.push(Token::Plus);
            }
            '-' | '\u{2212}' => {
                chars.next();
                tokens.push(Token::Minus);
            }
            '*' | '\u{00D7}' => {
                chars.next();
                tokens.push(Token::Star);
            }
            '/' | '\u{00F7}' => {
                chars.next();
                tokens.push(Token::Slash);
            }
            '(' => {
                chars.next();
                tokens.push(Token::LParen);
            }
            ')' => {
                chars.next();
                tokens.push(Token::RParen);
            }
            '0'..='9' | '.' => {
                let start = idx;
                let mut end = idx;
                while let Some(&(pos, c)) = chars.peek() {
                    if c.is_ascii_digit() || c == '.' || c == '_' {
                        end = pos + c.len_utf8();
                        chars.next();
                    } else {
                        break;
                    }
                }
                let literal = &input[start..end];
                let num = Dec128::parse(literal)
                    .map_err(|source| CoreError::Number { line, source })?;
                tokens.push(Token::Number(num));
            }
            'a'..='z' | 'A'..='Z' | '_' => {
                let start = idx;
                let mut end = idx;
                while let Some(&(pos, c)) = chars.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' {
                        end = pos + c.len_utf8();
                        chars.next();
                    } else {
                        break;
                    }
                }
                let ident = &input[start..end];
                if ident.len() > MAX_IDENT_LEN {
                    return Err(CoreError::Parse {
                        line,
                        message: format!("identifier exceeds MAX_IDENT_LEN ({MAX_IDENT_LEN})"),
                    });
                }
                tokens.push(Token::Ident(ident.to_owned()));
            }
            '\u{03C0}' => {
                chars.next();
                tokens.push(Token::Ident("\u{03C0}".to_owned()));
            }
            other => {
                return Err(CoreError::Parse {
                    line,
                    message: format!("unexpected character U+{:04X}", other as u32),
                });
            }
        }
    }

    tokens.push(Token::Eof);
    Ok(tokens)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    line: usize,
    vars: &'a BTreeMap<String, Dec128>,
    prev: Option<Dec128>,
    steps_used: &'a mut usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::Eof)
    }

    fn advance(&mut self) -> Token {
        let tok = self.peek().clone();
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn parse_expr(&mut self, depth: usize) -> Result<Dec128, CoreError> {
        let mut left = self.parse_term(depth)?;
        loop {
            match self.peek() {
                Token::Plus => {
                    self.advance();
                    consume_step(self.steps_used)?;
                    let right = self.parse_term(depth)?;
                    left = left.checked_add(right).map_err(|source| CoreError::Number {
                        line: self.line,
                        source,
                    })?;
                }
                Token::Minus => {
                    self.advance();
                    consume_step(self.steps_used)?;
                    let right = self.parse_term(depth)?;
                    left = left.checked_sub(right).map_err(|source| CoreError::Number {
                        line: self.line,
                        source,
                    })?;
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_term(&mut self, depth: usize) -> Result<Dec128, CoreError> {
        let mut left = self.parse_unary(depth)?;
        loop {
            match self.peek() {
                Token::Star => {
                    self.advance();
                    consume_step(self.steps_used)?;
                    let right = self.parse_unary(depth)?;
                    left = left.checked_mul(right).map_err(|source| CoreError::Number {
                        line: self.line,
                        source,
                    })?;
                }
                Token::Slash => {
                    self.advance();
                    consume_step(self.steps_used)?;
                    let right = self.parse_unary(depth)?;
                    left = left.checked_div(right).map_err(|source| CoreError::Number {
                        line: self.line,
                        source,
                    })?;
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_unary(&mut self, depth: usize) -> Result<Dec128, CoreError> {
        match self.peek() {
            Token::Plus => {
                if depth >= MAX_EXPR_DEPTH {
                    return Err(CoreError::ExprDepthExceeded {
                        max_depth: MAX_EXPR_DEPTH,
                    });
                }
                self.advance();
                consume_step(self.steps_used)?;
                self.parse_unary(depth + 1)
            }
            Token::Minus => {
                if depth >= MAX_EXPR_DEPTH {
                    return Err(CoreError::ExprDepthExceeded {
                        max_depth: MAX_EXPR_DEPTH,
                    });
                }
                self.advance();
                consume_step(self.steps_used)?;
                let v = self.parse_unary(depth + 1)?;
                v.checked_neg().map_err(|source| CoreError::Number {
                    line: self.line,
                    source,
                })
            }
            _ => self.parse_primary(depth),
        }
    }

    fn parse_primary(&mut self, depth: usize) -> Result<Dec128, CoreError> {
        consume_step(self.steps_used)?;
        match self.advance() {
            Token::Number(n) => Ok(n),
            Token::Ident(name) => {
                if name == "prev" {
                    return self
                        .prev
                        .ok_or(CoreError::NoPreviousValue { line: self.line });
                }
                if let Some(&val) = self.vars.get(&name) {
                    return Ok(val);
                }
                if name == "\u{03C0}" {
                    return Dec128::parse(PI_DECIMAL_LITERAL)
                        .map_err(|source| CoreError::Number {
                            line: self.line,
                            source,
                        });
                }
                Err(CoreError::UndefinedVariable {
                    line: self.line,
                    name,
                })
            }
            Token::LParen => {
                if depth >= MAX_EXPR_DEPTH {
                    return Err(CoreError::ExprDepthExceeded {
                        max_depth: MAX_EXPR_DEPTH,
                    });
                }
                let inner = self.parse_expr(depth + 1)?;
                if self.advance() != Token::RParen {
                    return Err(CoreError::Parse {
                        line: self.line,
                        message: "expected closing ')'".to_owned(),
                    });
                }
                Ok(inner)
            }
            Token::Eof => Err(CoreError::Parse {
                line: self.line,
                message: "unexpected end of expression".to_owned(),
            }),
            _ => Err(CoreError::Parse {
                line: self.line,
                message: "unexpected token in expression".to_owned(),
            }),
        }
    }
}

fn evaluate_expression(
    expr_src: &str,
    line: usize,
    vars: &BTreeMap<String, Dec128>,
    prev: Option<Dec128>,
    steps_used: &mut usize,
) -> Result<Dec128, CoreError> {
    if expr_src.trim().is_empty() {
        return Err(CoreError::Parse {
            line,
            message: "empty expression".to_owned(),
        });
    }
    let tokens = tokenize(expr_src, line, steps_used)?;
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        line,
        vars,
        prev,
        steps_used,
    };
    let val = parser.parse_expr(0)?;
    if parser.peek() != &Token::Eof {
        return Err(CoreError::Parse {
            line,
            message: "unexpected trailing token".to_owned(),
        });
    }
    Ok(val)
}
