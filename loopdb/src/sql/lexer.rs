//! Lexer: SQL text → tokens.
//!
//! Unquoted identifiers and keywords are folded to lower case (PostgreSQL
//! folds to lower case; the SQL standard says upper). Quoted identifiers
//! (`"Order"`) keep their case and are never keywords.

use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    /// Identifier or keyword, already lower-cased unless `quoted`.
    Ident {
        name: String,
        quoted: bool,
    },
    Int(i64),
    Str(String),
    Param(usize),
    Sym(&'static str),
    Eof,
}

pub fn tokenize(sql: &str) -> Result<Vec<Token>> {
    let b = sql.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        let c = b[i];
        // Whitespace and comments.
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let end = sql[i + 2..]
                .find("*/")
                .ok_or_else(|| syntax("unterminated /* comment"))?;
            i += 2 + end + 2;
            continue;
        }
        // Identifiers and keywords.
        if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 0x80) {
                i += 1;
            }
            out.push(Token::Ident {
                name: sql[start..i].to_lowercase(),
                quoted: false,
            });
            continue;
        }
        if c == b'"' {
            let (s, next) = quoted(sql, i, b'"')?;
            out.push(Token::Ident {
                name: s,
                quoted: true,
            });
            i = next;
            continue;
        }
        if c == b'\'' {
            let (s, next) = quoted(sql, i, b'\'')?;
            out.push(Token::Str(s));
            i = next;
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'.' || b[i] == b'e' || b[i] == b'E') {
                return Err(Error::sql(
                    "0A000",
                    "decimal and floating-point numbers are not supported; store money as integer minor units",
                ));
            }
            let n: i64 = sql[start..i].parse().map_err(|_| {
                Error::sql("22003", format!("integer out of range: {}", &sql[start..i]))
            })?;
            out.push(Token::Int(n));
            continue;
        }
        if c == b'$' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
            let start = i + 1;
            i += 1;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            let n: usize = sql[start..i]
                .parse()
                .map_err(|_| syntax("bad parameter number"))?;
            if n == 0 {
                return Err(syntax("parameter numbers start at $1"));
            }
            out.push(Token::Param(n));
            continue;
        }
        // Symbols: longest match first.
        const SYMS: [&str; 19] = [
            "<>", "!=", "<=", ">=", "||", "::", "(", ")", ",", ";", ".", "*", "+", "-", "/", "%",
            "=", "<", ">",
        ];
        match SYMS.iter().find(|s| sql[i..].starts_with(**s)) {
            Some(s) => {
                out.push(Token::Sym(if *s == "!=" { "<>" } else { s }));
                i += s.len();
            }
            None => {
                let ch = sql[i..].chars().next().unwrap();
                return Err(syntax(&format!("unexpected character '{ch}'")));
            }
        }
    }
    out.push(Token::Eof);
    Ok(out)
}

/// Read a quoted string starting at `start`; a doubled quote is an escaped
/// quote (`'it''s'`). Returns the content and the index after the closing quote.
fn quoted(sql: &str, start: usize, q: u8) -> Result<(String, usize)> {
    let b = sql.as_bytes();
    let mut i = start + 1;
    let mut s = Vec::new();
    loop {
        match b.get(i) {
            None => return Err(syntax("unterminated quoted string")),
            Some(&c) if c == q => {
                if b.get(i + 1) == Some(&q) {
                    s.push(q);
                    i += 2;
                } else {
                    return Ok((String::from_utf8(s).unwrap(), i + 1));
                }
            }
            Some(&c) => {
                s.push(c);
                i += 1;
            }
        }
    }
}

pub fn syntax(msg: &str) -> Error {
    Error::sql("42601", format!("syntax error: {msg}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens() {
        let t = tokenize("SELECT \"Mixed\", 'it''s', $2 FROM t -- c\n WHERE a<>1 /* x */").unwrap();
        assert_eq!(
            t,
            vec![
                Token::Ident {
                    name: "select".into(),
                    quoted: false
                },
                Token::Ident {
                    name: "Mixed".into(),
                    quoted: true
                },
                Token::Sym(","),
                Token::Str("it's".into()),
                Token::Sym(","),
                Token::Param(2),
                Token::Ident {
                    name: "from".into(),
                    quoted: false
                },
                Token::Ident {
                    name: "t".into(),
                    quoted: false
                },
                Token::Ident {
                    name: "where".into(),
                    quoted: false
                },
                Token::Ident {
                    name: "a".into(),
                    quoted: false
                },
                Token::Sym("<>"),
                Token::Int(1),
                Token::Eof,
            ]
        );
    }
}
