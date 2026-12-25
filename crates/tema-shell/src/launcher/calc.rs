use std::{
    io::Write,
    process::{Command, Stdio},
};

#[derive(Clone, Debug, PartialEq)]
pub struct CalcResult {
    pub expression: String,
    pub value: f64,
    pub formatted: String,
    pub hex: Option<String>,
    pub bin: Option<String>,
}

pub fn evaluate(query: &str, forced: bool) -> Option<CalcResult> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !forced && !looks_like_math(trimmed) {
        return None;
    }

    let tokens = tokenize(trimmed).ok()?;
    if tokens.is_empty() {
        return None;
    }

    let mut parser = Parser { tokens: &tokens, pos: 0 };
    let raw_value = parser.parse_expr().ok()?;
    if parser.pos != tokens.len() || !raw_value.is_finite() {
        return None;
    }

    let value = if raw_value == 0.0 { 0.0 } else { raw_value };
    let formatted = format_number(value);
    let (hex, bin) = format_hex_bin(value);

    Some(CalcResult { expression: trimmed.to_string(), value, formatted, hex, bin })
}

pub fn copy_text_to_clipboard(text: &str) {
    let bytes = text.as_bytes().to_vec();
    if let Err(err) = std::thread::Builder::new()
        .name("tema-wl-copy-text".into())
        .spawn(move || {
            let mut child = match Command::new("wl-copy")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => child,
                Err(err) => {
                    log::debug!("wl-copy unavailable: {err}");
                    return;
                }
            };

            if let Some(mut stdin) = child.stdin.take() {
                if let Err(err) = stdin.write_all(&bytes) {
                    log::debug!("failed to write text to wl-copy stdin: {err}");
                }
                drop(stdin);
            }

            if let Err(err) = child.wait() {
                log::debug!("failed to wait on wl-copy process: {err}");
            }
        })
    {
        log::debug!("failed to spawn wl-copy helper thread: {err}");
    }
}

fn looks_like_math(trimmed: &str) -> bool {
    let has_digit = trimmed.chars().any(|c| c.is_ascii_digit());
    if !has_digit {
        return false;
    }

    if trimmed
        .chars()
        .any(|c| matches!(c, '+' | '-' | '*' | '/' | '%' | '^' | '('))
    {
        return true;
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("0x") || lower.contains("0b") {
        return true;
    }

    const FUNCS: &[&str] =
        &["sqrt(", "sin(", "cos(", "tan(", "log(", "ln(", "abs(", "round(", "floor(", "ceil("];
    FUNCS.iter().any(|f| lower.contains(f))
}

fn format_number(value: f64) -> String {
    if (value - value.round()).abs() < 1e-10 && value.abs() < 1e15 {
        let rounded = value.round();
        let n = if rounded == 0.0 { 0 } else { rounded as i64 };
        return n.to_string();
    }

    let raw = format!("{value:.6}");
    let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" || trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

fn format_hex_bin(value: f64) -> (Option<String>, Option<String>) {
    if (value - value.round()).abs() < 1e-10 && value.abs() <= ((1u64 << 53) as f64) {
        let rounded = value.round();
        let n = if rounded == 0.0 { 0i64 } else { rounded as i64 };
        let sign = if n < 0 { "-" } else { "" };
        let mag = n.unsigned_abs();
        (Some(format!("{sign}0x{mag:X}")), Some(format!("{sign}0b{mag:b}")))
    } else {
        (None, None)
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Number(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    LParen,
    RParen,
}

fn tokenize(input: &str) -> Result<Vec<Token>, ()> {
    let bytes = input.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        match b {
            b'+' => {
                tokens.push(Token::Plus);
                i += 1;
            }
            b'-' => {
                tokens.push(Token::Minus);
                i += 1;
            }
            b'*' => {
                tokens.push(Token::Star);
                i += 1;
            }
            b'/' => {
                tokens.push(Token::Slash);
                i += 1;
            }
            b'%' => {
                tokens.push(Token::Percent);
                i += 1;
            }
            b'^' => {
                tokens.push(Token::Caret);
                i += 1;
            }
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b'0' if i + 1 < bytes.len() && matches!(bytes[i + 1], b'x' | b'X') => {
                i += 2;
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                    i += 1;
                }
                if i == start {
                    return Err(());
                }
                let digits = &input[start..i];
                let parsed = u128::from_str_radix(digits, 16).map_err(|_| ())?;
                tokens.push(Token::Number(parsed as f64));
            }
            b'0' if i + 1 < bytes.len() && matches!(bytes[i + 1], b'b' | b'B') => {
                i += 2;
                let start = i;
                while i < bytes.len() && matches!(bytes[i], b'0' | b'1') {
                    i += 1;
                }
                if i == start {
                    return Err(());
                }
                let digits = &input[start..i];
                let parsed = u128::from_str_radix(digits, 2).map_err(|_| ())?;
                tokens.push(Token::Number(parsed as f64));
            }
            b'0'..=b'9' | b'.'
                if b.is_ascii_digit() || (i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit()) =>
            {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'.' {
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                    let mut exp_i = i + 1;
                    if exp_i < bytes.len() && matches!(bytes[exp_i], b'+' | b'-') {
                        exp_i += 1;
                    }
                    if exp_i < bytes.len() && bytes[exp_i].is_ascii_digit() {
                        i = exp_i;
                        while i < bytes.len() && bytes[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                }
                let num_str = &input[start..i];
                let value: f64 = num_str.parse().map_err(|_| ())?;
                if !value.is_finite() {
                    return Err(());
                }
                tokens.push(Token::Number(value));
            }
            b'a'..=b'z' | b'A'..=b'Z' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push(Token::Ident(input[start..i].to_ascii_lowercase()));
            }
            _ => return Err(()),
        }
    }

    Ok(tokens)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn expect_rparen(&mut self) -> Result<(), ()> {
        match self.next() {
            Some(Token::RParen) => Ok(()),
            _ => Err(()),
        }
    }

    fn parse_expr(&mut self) -> Result<f64, ()> {
        let mut lhs = self.parse_term()?;
        while let Some(tok) = self.peek() {
            match tok {
                Token::Plus => {
                    self.pos += 1;
                    lhs += self.parse_term()?;
                }
                Token::Minus => {
                    self.pos += 1;
                    lhs -= self.parse_term()?;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_term(&mut self) -> Result<f64, ()> {
        let mut lhs = self.parse_unary()?;
        while let Some(tok) = self.peek() {
            match tok {
                Token::Star => {
                    self.pos += 1;
                    lhs *= self.parse_unary()?;
                }
                Token::Slash => {
                    self.pos += 1;
                    lhs /= self.parse_unary()?;
                }
                Token::Percent => {
                    self.pos += 1;
                    lhs %= self.parse_unary()?;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<f64, ()> {
        match self.peek() {
            Some(Token::Plus) => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(Token::Minus) => {
                self.pos += 1;
                Ok(-self.parse_unary()?)
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> Result<f64, ()> {
        let base = self.parse_primary()?;
        if matches!(self.peek(), Some(Token::Caret)) {
            self.pos += 1;
            let exp = self.parse_unary()?;
            Ok(base.powf(exp))
        } else {
            Ok(base)
        }
    }

    fn parse_primary(&mut self) -> Result<f64, ()> {
        match self.next().cloned() {
            Some(Token::Number(n)) => Ok(n),
            Some(Token::LParen) => {
                let value = self.parse_expr()?;
                self.expect_rparen()?;
                Ok(value)
            }
            Some(Token::Ident(name)) => match name.as_str() {
                "pi" => Ok(std::f64::consts::PI),
                "e" => Ok(std::f64::consts::E),
                "sqrt" | "sin" | "cos" | "tan" | "log" | "ln" | "abs" | "round" | "floor"
                | "ceil" => {
                    if !matches!(self.next(), Some(Token::LParen)) {
                        return Err(());
                    }
                    let arg = self.parse_expr()?;
                    self.expect_rparen()?;
                    Ok(match name.as_str() {
                        "sqrt" => arg.sqrt(),
                        "sin" => arg.sin(),
                        "cos" => arg.cos(),
                        "tan" => arg.tan(),
                        "log" => arg.log10(),
                        "ln" => arg.ln(),
                        "abs" => arg.abs(),
                        "round" => arg.round(),
                        "floor" => arg.floor(),
                        "ceil" => arg.ceil(),
                        _ => unreachable!(),
                    })
                }
                _ => Err(()),
            },
            _ => Err(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_precedence_parens_power_unary_and_functions() {
        let p1 = evaluate("-2^2", false).expect("-2^2");
        assert_eq!(p1.value, -4.0);
        assert_eq!(p1.formatted, "-4");
        assert_eq!(p1.hex.as_deref(), Some("-0x4"));
        assert_eq!(p1.bin.as_deref(), Some("-0b100"));

        let p2 = evaluate("(-2)^2", false).expect("(-2)^2");
        assert_eq!(p2.value, 4.0);
        assert_eq!(p2.formatted, "4");

        let p3 = evaluate("2^-3", false).expect("2^-3");
        assert!((p3.value - 0.125).abs() < 1e-12);
        assert_eq!(p3.formatted, "0.125");
        assert_eq!(p3.hex, None);
        assert_eq!(p3.bin, None);

        let p4 = evaluate("2^3^2", false).expect("2^3^2");
        assert_eq!(p4.value, 512.0);
        assert_eq!(p4.formatted, "512");

        let arith = evaluate("1 + 2 * (3 + 4) - 10 % 3", false).expect("arith");
        assert_eq!(arith.value, 14.0);
        assert_eq!(arith.formatted, "14");

        let funcs = evaluate(
            "sqrt(16) + abs(-3) + round(2.6) + floor(2.9) + ceil(1.1) + log(100) + ln(e)",
            true,
        )
        .expect("funcs");
        assert!((funcs.value - 17.0).abs() < 1e-10);
        assert_eq!(funcs.formatted, "17");

        let trig = evaluate("sin(0) + cos(0) + tan(0)", false).expect("trig");
        assert!((trig.value - 1.0).abs() < 1e-12);
        assert_eq!(trig.formatted, "1");

        let neg_zero = evaluate("-1e-9", false).expect("-1e-9");
        assert_eq!(neg_zero.formatted, "0");

        let neg_zero_int = evaluate("-0", false).expect("-0");
        assert_eq!(neg_zero_int.formatted, "0");
        assert_eq!(neg_zero_int.hex.as_deref(), Some("0x0"));
        assert_eq!(neg_zero_int.bin.as_deref(), Some("0b0"));

        let pi_res = evaluate("PI", true).expect("forced PI");
        assert!((pi_res.value - std::f64::consts::PI).abs() < 1e-12);
    }

    #[test]
    fn evaluates_hex_and_binary_with_formatted_hex_bin_output() {
        let hex = evaluate("0xFF + 1", false).expect("0xFF + 1");
        assert_eq!(hex.value, 256.0);
        assert_eq!(hex.formatted, "256");
        assert_eq!(hex.hex.as_deref(), Some("0x100"));
        assert_eq!(hex.bin.as_deref(), Some("0b100000000"));

        let bin = evaluate("0b1010 * 3", false).expect("0b1010 * 3");
        assert_eq!(bin.value, 30.0);
        assert_eq!(bin.formatted, "30");
        assert_eq!(bin.hex.as_deref(), Some("0x1E"));
        assert_eq!(bin.bin.as_deref(), Some("0b11110"));

        let bare_hex = evaluate("0x2A", false).expect("bare hex");
        assert_eq!(bare_hex.formatted, "42");
        assert_eq!(bare_hex.hex.as_deref(), Some("0x2A"));
        assert_eq!(bare_hex.bin.as_deref(), Some("0b101010"));

        let bare_bin = evaluate("0B1101", false).expect("bare bin");
        assert_eq!(bare_bin.formatted, "13");
        assert_eq!(bare_bin.hex.as_deref(), Some("0xD"));
        assert_eq!(bare_bin.bin.as_deref(), Some("0b1101"));

        let huge = evaluate("2^60", false).expect("2^60");
        assert_eq!(huge.hex, None);
        assert_eq!(huge.bin, None);
    }

    #[test]
    fn auto_mode_ignores_plain_words_and_bare_numbers() {
        assert_eq!(evaluate("", false), None);
        assert_eq!(evaluate("   ", true), None);
        assert_eq!(evaluate("firefox", false), None);
        assert_eq!(evaluate("2048", false), None);
        assert_eq!(evaluate("1password", false), None);
        assert_eq!(evaluate("pi", false), None);

        let forced_num = evaluate("2048", true).expect("forced 2048");
        assert_eq!(forced_num.formatted, "2048");
    }

    #[test]
    fn rejects_division_by_zero_nan_and_syntax_errors() {
        assert_eq!(evaluate("1 / 0", true), None);
        assert_eq!(evaluate("10 % 0", true), None);
        assert_eq!(evaluate("sqrt(-1)", true), None);
        assert_eq!(evaluate("ln(0)", true), None);
        assert_eq!(evaluate("log(-5)", true), None);
        assert_eq!(evaluate("2 +", true), None);
        assert_eq!(evaluate("(2 + 3", true), None);
        assert_eq!(evaluate("2 + 3)", true), None);
        assert_eq!(evaluate("2 3", true), None);
        assert_eq!(evaluate("0x", true), None);
        assert_eq!(evaluate("0b", true), None);
        assert_eq!(evaluate("0b102", true), None);
        assert_eq!(evaluate("unknown(1)", true), None);
        assert_eq!(evaluate("sqrt 4", true), None);
        assert_eq!(evaluate("1.2.3", true), None);
        assert_eq!(evaluate(".", true), None);
    }
}
