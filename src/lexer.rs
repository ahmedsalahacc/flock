//! Turns source text into tokens.

use crate::error::{FlockError, Span};

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    Int(i64),
    Float(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    LParen,
    RParen,
    Comma,
    /// End of a statement: a newline or `;`.
    Newline,
    Eof,
}

impl TokenKind {
    pub fn describe(&self) -> String {
        match self {
            TokenKind::Int(n) => format!("number `{n}`"),
            TokenKind::Float(n) => format!("number `{n}`"),
            TokenKind::Ident(s) => format!("name `{s}`"),
            TokenKind::Plus => "`+`".into(),
            TokenKind::Minus => "`-`".into(),
            TokenKind::Star => "`*`".into(),
            TokenKind::Slash => "`/`".into(),
            TokenKind::Percent => "`%`".into(),
            TokenKind::LParen => "`(`".into(),
            TokenKind::RParen => "`)`".into(),
            TokenKind::Comma => "`,`".into(),
            TokenKind::Newline => "end of line".into(),
            TokenKind::Eof => "end of file".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

pub fn lex(source: &str) -> Result<Vec<Token>, FlockError> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut line = 1;
    let mut col = 1;

    while i < chars.len() {
        let c = chars[i];
        let start_col = col;

        // Whitespace (\r is ignored so Windows line endings work).
        if c == ' ' || c == '\t' || c == '\r' {
            i += 1;
            col += 1;
            continue;
        }
        if c == '\n' {
            tokens.push(Token {
                kind: TokenKind::Newline,
                span: Span::new(line, col, 1),
            });
            i += 1;
            line += 1;
            col = 1;
            continue;
        }
        // Line comments: `// ...`
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
                col += 1;
            }
            continue;
        }
        // Numbers: 42, 3.14, 1_000_000
        if c.is_ascii_digit() {
            let start = i;
            let mut is_float = false;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                i += 1;
            }
            if i + 1 < chars.len() && chars[i] == '.' && chars[i + 1].is_ascii_digit() {
                is_float = true;
                i += 1;
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                    i += 1;
                }
            }
            let text: String = chars[start..i].iter().filter(|&&ch| ch != '_').collect();
            let len = i - start;
            col += len;
            let span = Span::new(line, start_col, len);
            let kind = if is_float {
                TokenKind::Float(
                    text.parse()
                        .map_err(|_| FlockError::syntax("invalid number", span))?,
                )
            } else {
                TokenKind::Int(text.parse().map_err(|_| {
                    FlockError::syntax("integer is too large (max 9223372036854775807)", span)
                })?)
            };
            tokens.push(Token { kind, span });
            continue;
        }
        // Names: show, x, my_var
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            let len = i - start;
            col += len;
            tokens.push(Token {
                kind: TokenKind::Ident(text),
                span: Span::new(line, start_col, len),
            });
            continue;
        }

        let kind = match c {
            '+' => TokenKind::Plus,
            '-' => TokenKind::Minus,
            '*' => TokenKind::Star,
            '/' => TokenKind::Slash,
            '%' => TokenKind::Percent,
            '(' => TokenKind::LParen,
            ')' => TokenKind::RParen,
            ',' => TokenKind::Comma,
            ';' => TokenKind::Newline,
            other => {
                return Err(FlockError::syntax(
                    format!("unexpected character `{other}`"),
                    Span::new(line, col, 1),
                ))
            }
        };
        tokens.push(Token {
            kind,
            span: Span::new(line, col, 1),
        });
        i += 1;
        col += 1;
    }

    tokens.push(Token {
        kind: TokenKind::Eof,
        span: Span::new(line, col, 1),
    });
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(src: &str) -> Vec<TokenKind> {
        lex(src).unwrap().into_iter().map(|t| t.kind).collect()
    }

    #[test]
    fn numbers_and_ops() {
        assert_eq!(
            kinds("1 + 2.5 * 1_000"),
            vec![
                TokenKind::Int(1),
                TokenKind::Plus,
                TokenKind::Float(2.5),
                TokenKind::Star,
                TokenKind::Int(1000),
                TokenKind::Eof
            ]
        );
    }

    #[test]
    fn comments_and_crlf() {
        assert_eq!(
            kinds("1 // hi\r\n2"),
            vec![
                TokenKind::Int(1),
                TokenKind::Newline,
                TokenKind::Int(2),
                TokenKind::Eof
            ]
        );
    }

    #[test]
    fn bad_char() {
        let err = lex("1 $ 2").unwrap_err();
        assert_eq!(err.span.col, 3);
    }
}
