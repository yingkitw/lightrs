//! `calculate` — safe arithmetic evaluation without spawning a shell.
//!
//! Ported from nanochat-rs' calculator tool, with whitespace handling and a
//! nesting depth cap. Arithmetic only: digits, `.`, `+`, `-`, `*`, `/`,
//! parentheses, commas as thousands separators, and whitespace.

use anyhow::{Result, bail};
use serde::Deserialize;

const MAX_EXPRESSION_CHARS: usize = 512;
const MAX_DEPTH: usize = 32;

#[derive(Debug, Deserialize)]
pub struct CalculateArgs {
    pub expression: String,
}

pub fn calculate(args: CalculateArgs) -> Result<String> {
    let expr = args.expression.trim().replace(',', "");
    if expr.is_empty() {
        bail!("empty expression");
    }
    if expr.chars().count() > MAX_EXPRESSION_CHARS {
        bail!("expression too long (max {MAX_EXPRESSION_CHARS} chars)");
    }
    if !expr.chars().all(|c| {
        c.is_ascii_digit()
            || matches!(
                c,
                '+' | '-' | '*' | '/' | '.' | '(' | ')' | ' ' | '\t' | '\n' | '\r'
            )
    }) {
        bail!("unsupported characters — arithmetic only");
    }

    let mut parser = Parser::new(&expr);
    let value = parser.parse_expression(0)?;
    parser.skip_ws();
    if !parser.done() {
        bail!("unexpected trailing input");
    }
    if !value.is_finite() {
        bail!("non-finite result");
    }
    Ok(format_number(value))
}

fn format_number(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
        return format!("{value:.0}");
    }
    value.to_string()
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn done(&self) -> bool {
        self.pos == self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn take(&mut self) -> Option<u8> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn skip_ws(&mut self) {
        while self.peek().is_some_and(|c| c.is_ascii_whitespace()) {
            self.pos += 1;
        }
    }

    fn parse_expression(&mut self, depth: usize) -> Result<f64> {
        self.check_depth(depth)?;
        let mut value = self.parse_term(depth + 1)?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some(b'+') => {
                    self.take();
                    value += self.parse_term(depth + 1)?;
                }
                Some(b'-') => {
                    self.take();
                    value -= self.parse_term(depth + 1)?;
                }
                _ => return Ok(value),
            }
        }
    }

    fn parse_term(&mut self, depth: usize) -> Result<f64> {
        self.check_depth(depth)?;
        let mut value = self.parse_factor(depth + 1)?;
        loop {
            self.skip_ws();
            match self.peek() {
                Some(b'*') => {
                    self.take();
                    value *= self.parse_factor(depth + 1)?;
                }
                Some(b'/') => {
                    self.take();
                    let divisor = self.parse_factor(depth + 1)?;
                    if divisor == 0.0 {
                        bail!("division by zero");
                    }
                    value /= divisor;
                }
                _ => return Ok(value),
            }
        }
    }

    fn parse_factor(&mut self, depth: usize) -> Result<f64> {
        self.check_depth(depth)?;
        self.skip_ws();
        match self.peek() {
            Some(b'-') => {
                self.take();
                Ok(-self.parse_factor(depth + 1)?)
            }
            Some(b'+') => {
                self.take();
                self.parse_factor(depth + 1)
            }
            Some(b'(') => {
                self.take();
                let value = self.parse_expression(depth + 1)?;
                self.skip_ws();
                if self.take() != Some(b')') {
                    bail!("missing closing parenthesis");
                }
                Ok(value)
            }
            _ => self.parse_number(),
        }
    }

    fn parse_number(&mut self) -> Result<f64> {
        self.skip_ws();
        let start = self.pos;
        let mut digits = 0;
        let mut dots = 0;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                digits += 1;
                self.pos += 1;
            } else if c == b'.' && dots == 0 {
                dots += 1;
                self.pos += 1;
            } else {
                break;
            }
        }
        if digits == 0 {
            self.pos = start;
            bail!("expected number");
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])?;
        text.parse::<f64>().map_err(Into::into)
    }

    fn check_depth(&self, depth: usize) -> Result<()> {
        if depth > MAX_DEPTH {
            bail!("expression nested too deeply");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(expr: &str) -> Result<String> {
        calculate(CalculateArgs {
            expression: expr.into(),
        })
    }

    #[test]
    fn evaluates_precedence_parentheses_unary_and_whitespace() {
        assert_eq!(eval("1 + 2 * 3").unwrap(), "7");
        assert_eq!(eval("(1 + 2) * 3").unwrap(), "9");
        assert_eq!(eval("-2 + 5").unwrap(), "3");
        assert_eq!(eval("10 / 4").unwrap(), "2.5");
    }

    #[test]
    fn rejects_unsafe_or_invalid_expressions() {
        assert!(eval("import os").is_err());
        assert!(eval("1/0").is_err());
        assert!(eval("(1+2").is_err());
        assert!(eval("1 2").is_err());
    }

    #[test]
    fn rejects_excessive_nesting() {
        let expr = format!("{}1{}", "(".repeat(40), ")".repeat(40));
        assert!(eval(&expr).is_err());
    }

    #[test]
    fn accepts_commas_and_rejects_size_or_finite_overflow() {
        assert_eq!(eval("1,000 + 2,000").unwrap(), "3000");
        assert!(eval(&"1".repeat(513)).is_err());
        assert!(eval(&format!("{} * 10", "9".repeat(400))).is_err());
    }
}
