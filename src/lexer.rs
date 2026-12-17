//! Turns source text into tokens.

use std::sync::Arc;

use crate::error::{FlockError, Span};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keyword {
    Let,
    Var,
    Fn,
    Return,
    If,
    Else,
    While,
    For,
    In,
    Break,
    Continue,
    True,
    False,
    And,
    Or,
    Not,
    Struct,
    Pod,
    Await,
    Enum,
    Match,
    Import,
    Pub,
    As,
}

/// Is `word` one of Flock's keywords?
pub fn is_keyword(word: &str) -> bool {
    Keyword::from_str(word).is_some()
}

impl Keyword {
    fn from_str(s: &str) -> Option<Keyword> {
        Some(match s {
            "let" => Keyword::Let,
            "import" => Keyword::Import,
            "pub" => Keyword::Pub,
            "as" => Keyword::As,
            "var" => Keyword::Var,
            "fn" => Keyword::Fn,
            "return" => Keyword::Return,
            "if" => Keyword::If,
            "else" => Keyword::Else,
            "while" => Keyword::While,
            "for" => Keyword::For,
            "in" => Keyword::In,
            "break" => Keyword::Break,
            "continue" => Keyword::Continue,
            "true" => Keyword::True,
            "false" => Keyword::False,
            "and" => Keyword::And,
            "or" => Keyword::Or,
            "not" => Keyword::Not,
            "struct" => Keyword::Struct,
            "pod" => Keyword::Pod,
            "await" => Keyword::Await,
            "enum" => Keyword::Enum,
            "match" => Keyword::Match,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Keyword::Let => "let",
            Keyword::Var => "var",
            Keyword::Fn => "fn",
            Keyword::Return => "return",
            Keyword::If => "if",
            Keyword::Else => "else",
            Keyword::While => "while",
            Keyword::For => "for",
            Keyword::In => "in",
            Keyword::Break => "break",
            Keyword::Continue => "continue",
            Keyword::True => "true",
            Keyword::False => "false",
            Keyword::And => "and",
            Keyword::Or => "or",
            Keyword::Not => "not",
            Keyword::Struct => "struct",
            Keyword::Pod => "pod",
            Keyword::Await => "await",
            Keyword::Enum => "enum",
            Keyword::Match => "match",
            Keyword::Import => "import",
            Keyword::Pub => "pub",
            Keyword::As => "as",
        }
    }
}

/// A piece of an interpolated string.
#[derive(Debug, Clone, PartialEq)]
pub enum StrPart {
    Text(String),
    /// The code between `{` and `}`, where it starts, and the number
    /// format after a top-level `:` (`{x:.2}`), already checked.
    Code {
        source: String,
        line: usize,
        col: usize,
        format: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    Int(i64),
    Float(f64),
    Str(Arc<str>),
    /// A string with `{...}` parts: `"score: {score}"`.
    InterpStr(Vec<StrPart>),
    Ident(String),
    Kw(Keyword),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Eq,
    EqEq,
    NotEq,
    Lt,
    Le,
    Gt,
    Ge,
    Arrow,    // ->
    FatArrow, // =>
    DotDot,   // ..
    Dot,      // .
    Colon,
    Comma,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    /// `|` between alternatives in a `match` pattern.
    Pipe,
    /// `?` after a `Result`/`Option`: return early on `Err`/`None`.
    Question,
    /// End of a statement: a newline or `;`.
    Newline,
    Eof,
}

impl TokenKind {
    pub fn describe(&self) -> String {
        match self {
            TokenKind::Int(n) => format!("number `{n}`"),
            TokenKind::Float(n) => format!("number `{n}`"),
            TokenKind::Str(_) | TokenKind::InterpStr(_) => "a string".into(),
            TokenKind::Ident(s) => format!("name `{s}`"),
            TokenKind::Kw(k) => format!("keyword `{}`", k.as_str()),
            TokenKind::Newline => "end of line".into(),
            TokenKind::Eof => "end of file".into(),
            other => format!("`{}`", other.symbol()),
        }
    }

    fn symbol(&self) -> &'static str {
        match self {
            TokenKind::Plus => "+",
            TokenKind::Minus => "-",
            TokenKind::Star => "*",
            TokenKind::Slash => "/",
            TokenKind::Percent => "%",
            TokenKind::Eq => "=",
            TokenKind::EqEq => "==",
            TokenKind::NotEq => "!=",
            TokenKind::Lt => "<",
            TokenKind::Le => "<=",
            TokenKind::Gt => ">",
            TokenKind::Ge => ">=",
            TokenKind::Arrow => "->",
            TokenKind::FatArrow => "=>",
            TokenKind::DotDot => "..",
            TokenKind::Dot => ".",
            TokenKind::Colon => ":",
            TokenKind::Comma => ",",
            TokenKind::LParen => "(",
            TokenKind::RParen => ")",
            TokenKind::LBracket => "[",
            TokenKind::RBracket => "]",
            TokenKind::LBrace => "{",
            TokenKind::RBrace => "}",
            TokenKind::Pipe => "|",
            TokenKind::Question => "?",
            _ => "?",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

/// In the code of a `{...}` in a string, the character position of a `:`
/// that starts a number format (`{x:.2}`): one outside any string and any
/// brackets, since a map literal's, a struct literal's or a lambda
/// parameter's `:` is always inside brackets.
fn top_level_colon(code: &str) -> Option<usize> {
    let (mut depth, mut in_str, mut escaped) = (0usize, false, false);
    for (k, c) in code.chars().enumerate() {
        if in_str {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ':' if depth == 0 => return Some(k),
            _ => {}
        }
    }
    None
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
        let next = chars.get(i + 1).copied();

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
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
                col += 1;
            }
            continue;
        }
        // Numbers: 42, 3.14, 1_000_000. `1..5` is a range, not a float.
        if c.is_ascii_digit() {
            let start = i;
            let mut is_float = false;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                i += 1;
            }
            // Right after a `.`, a number is a tuple index: `t.0.1` is
            // `t`, `.`, `0`, `.`, `1`, not `t`, `.`, `0.1`.
            let after_dot = matches!(
                tokens.last(),
                Some(Token {
                    kind: TokenKind::Dot,
                    ..
                })
            );
            if !after_dot && i + 1 < chars.len() && chars[i] == '.' && chars[i + 1].is_ascii_digit()
            {
                is_float = true;
                i += 1;
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                    i += 1;
                }
            }
            // An exponent: `1e9`, `2.5e-3`, `6E+23`. Always a float.
            if !after_dot && matches!(chars.get(i), Some('e' | 'E')) {
                let digits_at = match chars.get(i + 1) {
                    Some('+' | '-') => i + 2,
                    _ => i + 1,
                };
                if chars.get(digits_at).is_some_and(|c| c.is_ascii_digit()) {
                    is_float = true;
                    i = digits_at;
                    while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                        i += 1;
                    }
                }
            }
            let text: String = chars[start..i].iter().filter(|&&ch| ch != '_').collect();
            let len = i - start;
            col += len;
            let span = Span::new(line, start_col, len);
            let kind = if is_float {
                let x: f64 = text
                    .parse()
                    .map_err(|_| FlockError::syntax("invalid number", span))?;
                if !x.is_finite() {
                    return Err(FlockError::syntax(
                        "number is too large for a float (the largest is about 1.8e308)",
                        span,
                    ));
                }
                // Non-zero digits that still come out as 0.0: too small.
                let mantissa = text.split(['e', 'E']).next().unwrap_or("");
                if x == 0.0 && mantissa.chars().any(|c| ('1'..='9').contains(&c)) {
                    return Err(FlockError::syntax(
                        "number is too small for a float and would become 0.0 (the smallest is about 5e-324)",
                        span,
                    ));
                }
                TokenKind::Float(x)
            } else {
                TokenKind::Int(text.parse().map_err(|_| {
                    FlockError::syntax("integer is too large (max 9223372036854775807)", span)
                })?)
            };
            tokens.push(Token { kind, span });
            continue;
        }
        // Strings: "hello\n"
        if c == '"' {
            let start_line = line;
            let mut text = String::new();
            let mut parts = Vec::new();
            i += 1;
            col += 1;
            loop {
                match chars.get(i) {
                    // `{{` and `}}` are a literal brace.
                    Some('{') if chars.get(i + 1) == Some(&'{') => {
                        text.push('{');
                        i += 2;
                        col += 2;
                    }
                    Some('}') if chars.get(i + 1) == Some(&'}') => {
                        text.push('}');
                        i += 2;
                        col += 2;
                    }
                    Some('}') => {
                        return Err(FlockError::syntax(
                            "a `}` on its own in a string: write `}}` for a brace (`{...}` puts a value in the string)",
                            Span::new(line, col, 1),
                        ))
                    }
                    Some('{') => {
                        // `{expr}`: find the matching `}`, skipping strings
                        // and nested braces inside the expression.
                        let open_col = col;
                        let mut depth = 0;
                        let mut j = i + 1;
                        let mut in_str = false;
                        loop {
                            match chars.get(j) {
                                None | Some('\n') => {
                                    return Err(FlockError::syntax(
                                        "this `{` in a string has no closing `}` (write `{{` for a brace)",
                                        Span::new(line, open_col, 1),
                                    ))
                                }
                                Some('\\') if in_str => j += 1,
                                // The code in `{...}` is ordinary code, so a
                                // string in it has plain quotes.
                                Some('\\') if chars.get(j + 1) == Some(&'"') => {
                                    return Err(FlockError::syntax(
                                        "inside `{...}` the quotes are ordinary code: write `{\"x\"}`, without `\\`",
                                        Span::new(line, col + (j - i), 2),
                                    ))
                                }
                                Some('"') => in_str = !in_str,
                                Some('{') if !in_str => depth += 1,
                                Some('}') if !in_str && depth == 0 => break,
                                Some('}') if !in_str => depth -= 1,
                                _ => {}
                            }
                            j += 1;
                        }
                        let inside: String = chars[i + 1..j].iter().collect();
                        let (source, format) = match top_level_colon(&inside) {
                            Some(at) => {
                                let spec: String = inside.chars().skip(at + 1).collect();
                                let spec_col = open_col + 1 + at;
                                crate::value::NumFormat::parse(spec.trim()).map_err(|m| {
                                    FlockError::syntax(
                                        m,
                                        Span::new(line, spec_col, spec.chars().count() + 1),
                                    )
                                })?;
                                let code: String = inside.chars().take(at).collect();
                                (code, Some(spec.trim().to_string()))
                            }
                            None => (inside, None),
                        };
                        if source.trim().is_empty() {
                            return Err(FlockError::syntax(
                                "`{}` in a string needs a value inside, like `{score}` (write `{{` for a brace)",
                                Span::new(line, open_col, j - i + 1),
                            ));
                        }
                        if !text.is_empty() {
                            parts.push(StrPart::Text(std::mem::take(&mut text)));
                        }
                        parts.push(StrPart::Code {
                            source,
                            line,
                            col: open_col + 1,
                            format,
                        });
                        col += j - i + 1;
                        i = j + 1;
                    }
                    None | Some('\n') => {
                        return Err(FlockError::syntax(
                            "unterminated string (missing closing `\"`)",
                            Span::new(start_line, start_col, 1),
                        ))
                    }
                    Some('"') => {
                        i += 1;
                        col += 1;
                        break;
                    }
                    Some('\\') => {
                        let esc = chars.get(i + 1).copied();
                        let ch = match esc {
                            Some('n') => '\n',
                            Some('r') => '\r',
                            Some('t') => '\t',
                            Some('"') => '"',
                            Some('\\') => '\\',
                            _ => {
                                return Err(FlockError::syntax(
                                    "unknown escape (use \\n, \\r, \\t, \\\" or \\\\)",
                                    Span::new(line, col, 2),
                                ))
                            }
                        };
                        text.push(ch);
                        i += 2;
                        col += 2;
                    }
                    Some(&ch) => {
                        text.push(ch);
                        i += 1;
                        col += 1;
                    }
                }
            }
            let kind = if parts.is_empty() {
                TokenKind::Str(text.into())
            } else {
                if !text.is_empty() {
                    parts.push(StrPart::Text(text));
                }
                TokenKind::InterpStr(parts)
            };
            tokens.push(Token {
                kind,
                span: Span::new(start_line, start_col, col - start_col),
            });
            continue;
        }
        // Names and keywords
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            let len = i - start;
            col += len;
            let kind = match Keyword::from_str(&text) {
                Some(k) => TokenKind::Kw(k),
                None => TokenKind::Ident(text),
            };
            tokens.push(Token {
                kind,
                span: Span::new(line, start_col, len),
            });
            continue;
        }

        // Two-character operators
        let two = match (c, next) {
            ('=', Some('=')) => Some(TokenKind::EqEq),
            ('!', Some('=')) => Some(TokenKind::NotEq),
            ('<', Some('=')) => Some(TokenKind::Le),
            ('>', Some('=')) => Some(TokenKind::Ge),
            ('-', Some('>')) => Some(TokenKind::Arrow),
            ('=', Some('>')) => Some(TokenKind::FatArrow),
            ('.', Some('.')) => Some(TokenKind::DotDot),
            _ => None,
        };
        if let Some(kind) = two {
            tokens.push(Token {
                kind,
                span: Span::new(line, col, 2),
            });
            i += 2;
            col += 2;
            continue;
        }

        let kind = match c {
            '+' => TokenKind::Plus,
            '-' => TokenKind::Minus,
            '*' => TokenKind::Star,
            '/' => TokenKind::Slash,
            '%' => TokenKind::Percent,
            '.' => TokenKind::Dot,
            '=' => TokenKind::Eq,
            '<' => TokenKind::Lt,
            '>' => TokenKind::Gt,
            ':' => TokenKind::Colon,
            ',' => TokenKind::Comma,
            '(' => TokenKind::LParen,
            ')' => TokenKind::RParen,
            '[' => TokenKind::LBracket,
            ']' => TokenKind::RBracket,
            '{' => TokenKind::LBrace,
            '}' => TokenKind::RBrace,
            ';' => TokenKind::Newline,
            '!' => {
                return Err(FlockError::syntax(
                    "unexpected `!` (Flock uses `not` for negation)",
                    Span::new(line, col, 1),
                ))
            }
            '|' if next != Some('|') => TokenKind::Pipe,
            '?' => TokenKind::Question,
            '&' | '|' => {
                return Err(FlockError::syntax(
                    format!("unexpected `{c}` (Flock uses `and` / `or`)"),
                    Span::new(line, col, 1),
                ))
            }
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

    // `t.0.1` reads two tuple indexes, not `t.` then the float `0.1`.
    #[test]
    fn tuple_index_after_dot_is_not_float() {
        assert_eq!(
            kinds("t.0.1"),
            vec![
                TokenKind::Ident("t".into()),
                TokenKind::Dot,
                TokenKind::Int(0),
                TokenKind::Dot,
                TokenKind::Int(1),
                TokenKind::Eof
            ]
        );
        assert_eq!(kinds("x = 0.5")[2], TokenKind::Float(0.5));
    }

    #[test]
    fn exponents_are_floats() {
        assert_eq!(kinds("1e9")[0], TokenKind::Float(1e9));
        assert_eq!(kinds("2.5e-3")[0], TokenKind::Float(2.5e-3));
        assert_eq!(kinds("6E+2")[0], TokenKind::Float(600.0));
        // No digits after `e`: the number ends there.
        assert_eq!(kinds("1e")[0], TokenKind::Int(1));
    }

    #[test]
    fn number_format_colon() {
        assert_eq!(top_level_colon("x:.2"), Some(1));
        assert_eq!(top_level_colon("x + 1"), None);
        assert_eq!(top_level_colon("{\"a\": 1}[\"a\"]:e"), Some(13));
        assert_eq!(top_level_colon("f((y: float) => y)"), None);
        assert_eq!(top_level_colon("\"a:b\""), None);
        assert_eq!(top_level_colon("\"a\\\":b\""), None);
        assert_eq!(
            kinds("\"{x:.2}\"")[0],
            TokenKind::InterpStr(vec![StrPart::Code {
                source: "x".into(),
                line: 1,
                col: 3,
                format: Some(".2".into()),
            }])
        );
    }

    #[test]
    fn interpolated_strings() {
        assert_eq!(
            kinds("\"a {x + 1} b {{c}}\"")[0],
            TokenKind::InterpStr(vec![
                StrPart::Text("a ".into()),
                StrPart::Code {
                    source: "x + 1".into(),
                    line: 1,
                    col: 5,
                    format: None,
                },
                StrPart::Text(" b {c}".into()),
            ])
        );
        assert_eq!(kinds("\"{{plain}}\"")[0], TokenKind::Str("{plain}".into()));
    }

    #[test]
    fn range_is_not_float() {
        assert_eq!(
            kinds("0..5"),
            vec![
                TokenKind::Int(0),
                TokenKind::DotDot,
                TokenKind::Int(5),
                TokenKind::Eof
            ]
        );
    }

    #[test]
    fn keywords_strings_arrows() {
        assert_eq!(
            kinds(r#"let s = "a\"b" => -> <= !="#),
            vec![
                TokenKind::Kw(Keyword::Let),
                TokenKind::Ident("s".into()),
                TokenKind::Eq,
                TokenKind::Str("a\"b".into()),
                TokenKind::FatArrow,
                TokenKind::Arrow,
                TokenKind::Le,
                TokenKind::NotEq,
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
    fn bad_input() {
        assert_eq!(lex("1 $ 2").unwrap_err().span.col, 3);
        assert!(lex("\"open").is_err());
        assert!(lex("a && b").is_err());
    }
}
