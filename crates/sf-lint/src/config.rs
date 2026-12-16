use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Config {
    pub(crate) no_comments_exempt: Vec<String>,
}

impl Config {
    pub(crate) fn load(root: &Path) -> Result<Self> {
        let path = root.join("sf-lint.toml");
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        parse(&text).with_context(|| format!("failed to parse {}", path.display()))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    LBracket,
    RBracket,
    Eq,
    Comma,
    Str(String),
    Ident(String),
}

fn tokenize(text: &str) -> Result<Vec<Token>> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        match ch {
            '[' => {
                tokens.push(Token::LBracket);
                i += 1;
            }
            ']' => {
                tokens.push(Token::RBracket);
                i += 1;
            }
            '=' => {
                tokens.push(Token::Eq);
                i += 1;
            }
            ',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            '"' => {
                i += 1;
                let mut value = String::new();
                let mut closed = false;
                while i < chars.len() {
                    let c = chars[i];
                    i += 1;
                    match c {
                        '"' => {
                            closed = true;
                            break;
                        }
                        '\\' => {
                            if let Some(&escaped) = chars.get(i) {
                                i += 1;
                                match escaped {
                                    'n' => value.push('\n'),
                                    't' => value.push('\t'),
                                    'r' => value.push('\r'),
                                    other => value.push(other),
                                }
                            } else {
                                bail!("unterminated escape in config string");
                            }
                        }
                        other => value.push(other),
                    }
                }
                if !closed {
                    bail!("unterminated string in config");
                }
                tokens.push(Token::Str(value));
            }
            '\'' => {
                i += 1;
                let mut value = String::new();
                let mut closed = false;
                while i < chars.len() {
                    let c = chars[i];
                    i += 1;
                    if c == '\'' {
                        closed = true;
                        break;
                    }
                    value.push(c);
                }
                if !closed {
                    bail!("unterminated string in config");
                }
                tokens.push(Token::Str(value));
            }
            _ => {
                let mut value = String::new();
                while i < chars.len() {
                    let c = chars[i];
                    if c.is_whitespace() || matches!(c, '[' | ']' | '=' | ',' | '#' | '"' | '\'') {
                        break;
                    }
                    value.push(c);
                    i += 1;
                }
                if value.is_empty() {
                    bail!("unexpected character {ch:?} in config");
                }
                tokens.push(Token::Ident(value));
            }
        }
    }
    Ok(tokens)
}

fn parse(text: &str) -> Result<Config> {
    let tokens = tokenize(text)?;
    let mut config = Config::default();
    let mut section = String::new();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Token::LBracket => {
                i += 1;
                let mut name = String::new();
                while let Some(token) = tokens.get(i) {
                    match token {
                        Token::RBracket => {
                            i += 1;
                            break;
                        }
                        Token::Ident(part) => {
                            name.push_str(part);
                            i += 1;
                        }
                        other => bail!("unexpected token {other:?} in section header"),
                    }
                }
                if name.is_empty() {
                    bail!("empty section header in config");
                }
                section = name;
            }
            Token::Ident(key) => {
                let key = key.clone();
                i += 1;
                match tokens.get(i) {
                    Some(Token::Eq) => i += 1,
                    _ => bail!("expected '=' after {key} in config"),
                }
                if section == "no-comments" && key == "exempt" {
                    match tokens.get(i) {
                        Some(Token::LBracket) => i += 1,
                        _ => bail!("expected '[' for exempt in config"),
                    }
                    let mut closed = false;
                    while let Some(token) = tokens.get(i) {
                        match token {
                            Token::Str(value) => {
                                config.no_comments_exempt.push(value.clone());
                                i += 1;
                            }
                            Token::Comma => i += 1,
                            Token::RBracket => {
                                i += 1;
                                closed = true;
                                break;
                            }
                            other => bail!("unexpected token {other:?} in exempt array"),
                        }
                    }
                    if !closed {
                        bail!("unterminated exempt array in config");
                    }
                } else {
                    bail!("unsupported config key {key} in section {section}");
                }
            }
            other => bail!("unexpected token {other:?} in config"),
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exempt_list_from_no_comments_section() {
        let config = parse(
            "[no-comments]\nexempt = [\n  \"crates/sf-db/migrations/0001_init.sql\",\n  'a.sql',\n]\n",
        )
        .expect("config parses");
        assert_eq!(
            config.no_comments_exempt,
            vec![
                "crates/sf-db/migrations/0001_init.sql".to_string(),
                "a.sql".to_string(),
            ]
        );
    }

    #[test]
    fn rejects_unterminated_exempt_array() {
        assert!(parse("[no-comments]\nexempt = [\"a.sql\"\n").is_err());
    }
}
