use crate::config::Config;
use crate::rules::{Finding, Rule, SourceFile};

const MESSAGE: &str = "ordinary comment; make the code explain itself or use a doc comment";

pub(crate) struct NoComments;

impl Rule for NoComments {
    fn id(&self) -> &'static str {
        "no-comments"
    }

    fn description(&self) -> &'static str {
        "ordinary comments are not allowed"
    }

    fn check(&self, file: &SourceFile<'_>, config: &Config) -> Vec<Finding> {
        let path = normalize_path(file.path);
        if config
            .no_comments_exempt
            .iter()
            .any(|exempt| normalize_path(exempt) == path)
        {
            return Vec::new();
        }
        if is_generated(path, file.text) {
            return Vec::new();
        }
        match language(path, file.text) {
            Some(Language::Rust) => lex_rust(file.text),
            Some(Language::JavaScript) => JsLexer::new(file.text).run(),
            Some(Language::Sql) => lex_sql(file.text),
            Some(Language::Shell) => lex_shell(file.text),
            Some(Language::Nix) => lex_hash_nix(file.text),
            Some(Language::Toml) => lex_toml(file.text),
            Some(Language::Yaml) => lex_yaml(file.text),
            Some(Language::Python) => lex_python(file.text),
            Some(Language::Css) => lex_css(file.text),
            None => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Language {
    Rust,
    JavaScript,
    Sql,
    Shell,
    Nix,
    Toml,
    Yaml,
    Python,
    Css,
}

fn normalize_path(path: &str) -> &str {
    path.strip_prefix("./").unwrap_or(path)
}

fn is_generated(path: &str, text: &str) -> bool {
    if path.split('/').any(|part| part == "generated") {
        return true;
    }
    let base = path.rsplit('/').next().unwrap_or(path);
    if matches!(base, "Cargo.lock" | "pnpm-lock.yaml" | "flake.lock") {
        return true;
    }
    text.lines()
        .take(5)
        .any(|line| line.contains("@generated") || line.contains("DO NOT EDIT"))
}

fn language(path: &str, text: &str) -> Option<Language> {
    let base = path.rsplit('/').next().unwrap_or(path);
    let ext = base
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    if let Some(ext) = ext.as_deref() {
        match ext {
            "rs" => return Some(Language::Rust),
            "ts" | "tsx" | "js" | "mjs" | "cjs" => return Some(Language::JavaScript),
            "sql" => return Some(Language::Sql),
            "sh" => return Some(Language::Shell),
            "nix" => return Some(Language::Nix),
            "toml" => return Some(Language::Toml),
            "yaml" | "yml" => return Some(Language::Yaml),
            "py" => return Some(Language::Python),
            "css" => return Some(Language::Css),
            "md" | "mdx" | "markdown" | "txt" | "rst" => return None,
            _ => {}
        }
    }
    if has_shell_shebang(text) {
        Some(Language::Shell)
    } else {
        None
    }
}

fn has_shell_shebang(text: &str) -> bool {
    let first = text.lines().next().unwrap_or("");
    let Some(rest) = first.strip_prefix("#!") else {
        return false;
    };
    let mut parts = rest.split_whitespace();
    let Some(program) = parts.next() else {
        return false;
    };
    if base_name(program) == "env" {
        for part in parts {
            if part.starts_with('-') || part.contains('=') {
                continue;
            }
            return is_shell_name(base_name(part));
        }
        false
    } else {
        is_shell_name(base_name(program))
    }
}

fn base_name(part: &str) -> &str {
    part.rsplit('/').next().unwrap_or(part)
}

fn is_shell_name(name: &str) -> bool {
    matches!(
        name,
        "sh" | "bash" | "dash" | "zsh" | "ksh" | "ash" | "mksh"
    )
}

fn report(out: &mut Vec<Finding>, line: usize, col: usize, text: &str) {
    if text.contains("SPDX-License-Identifier") {
        return;
    }
    out.push(Finding {
        line,
        col,
        message: MESSAGE.to_string(),
    });
}

struct Cursor {
    chars: Vec<char>,
    pos: usize,
    line: usize,
    col: usize,
}

impl Cursor {
    fn new(text: &str) -> Self {
        Self {
            chars: text.chars().collect(),
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn prev_char(&self) -> Option<char> {
        if self.pos == 0 {
            None
        } else {
            self.chars.get(self.pos - 1).copied()
        }
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        if ch == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(ch)
    }

    fn starts_with(&self, text: &str) -> bool {
        self.starts_with_at(0, text)
    }

    fn starts_with_at(&self, offset: usize, text: &str) -> bool {
        for (index, expected) in text.chars().enumerate() {
            if self.chars.get(self.pos + offset + index).copied() != Some(expected) {
                return false;
            }
        }
        true
    }

    fn slice(&self, start: usize, end: usize) -> String {
        self.chars[start..end].iter().collect()
    }

    fn skip_to_newline(&mut self) {
        while let Some(ch) = self.peek() {
            if ch == '\n' {
                break;
            }
            self.bump();
        }
    }

    fn consume_line(&mut self) {
        while let Some(ch) = self.peek() {
            self.bump();
            if ch == '\n' {
                break;
            }
        }
    }
}

fn scan_block_comment(c: &mut Cursor, nested: bool) {
    c.bump();
    c.bump();
    let mut depth = 1usize;
    while depth > 0 {
        match (c.peek(), c.peek_at(1)) {
            (Some('/'), Some('*')) if nested => {
                c.bump();
                c.bump();
                depth += 1;
            }
            (Some('*'), Some('/')) => {
                c.bump();
                c.bump();
                depth -= 1;
            }
            (Some(_), _) => {
                c.bump();
            }
            (None, _) => break,
        }
    }
}

fn scan_quoted(c: &mut Cursor, quote: char, escapes: bool) {
    c.bump();
    while let Some(ch) = c.peek() {
        if escapes && ch == '\\' {
            c.bump();
            c.bump();
        } else if ch == quote {
            c.bump();
            break;
        } else {
            c.bump();
        }
    }
}

fn lex_rust(text: &str) -> Vec<Finding> {
    let mut c = Cursor::new(text);
    let mut out = Vec::new();
    while let Some(ch) = c.peek() {
        match ch {
            '/' if c.peek_at(1) == Some('/') => {
                let start = c.pos;
                let (line, col) = (c.line, c.col);
                let is_doc =
                    c.starts_with("//!") || (c.starts_with("///") && !c.starts_with("////"));
                c.skip_to_newline();
                if !is_doc {
                    let text = c.slice(start, c.pos);
                    report(&mut out, line, col, &text);
                }
            }
            '/' if c.peek_at(1) == Some('*') => {
                let start = c.pos;
                let (line, col) = (c.line, c.col);
                let is_doc = c.starts_with("/*!")
                    || (c.starts_with("/**") && !c.starts_with("/***") && !c.starts_with("/**/"));
                scan_block_comment(&mut c, true);
                if !is_doc {
                    let text = c.slice(start, c.pos);
                    report(&mut out, line, col, &text);
                }
            }
            '"' => scan_quoted(&mut c, '"', true),
            '\'' => {
                if !scan_rust_char(&mut c) {
                    c.bump();
                }
            }
            'r' if rust_raw_hashes(&c).is_some() => scan_rust_raw(&mut c),
            _ => {
                c.bump();
            }
        }
    }
    out
}

fn rust_raw_hashes(c: &Cursor) -> Option<usize> {
    if c.peek() != Some('r') {
        return None;
    }
    let mut offset = 1;
    while c.peek_at(offset) == Some('#') {
        offset += 1;
    }
    if c.peek_at(offset) == Some('"') {
        Some(offset - 1)
    } else {
        None
    }
}

fn scan_rust_raw(c: &mut Cursor) {
    let Some(hashes) = rust_raw_hashes(c) else {
        c.bump();
        return;
    };
    c.bump();
    for _ in 0..hashes {
        c.bump();
    }
    c.bump();
    loop {
        if c.peek().is_none() {
            break;
        }
        if c.peek() == Some('"') {
            let mut closes = true;
            for offset in 0..hashes {
                if c.peek_at(1 + offset) != Some('#') {
                    closes = false;
                    break;
                }
            }
            if closes {
                c.bump();
                for _ in 0..hashes {
                    c.bump();
                }
                break;
            }
        }
        c.bump();
    }
}

fn scan_rust_char(c: &mut Cursor) -> bool {
    if c.peek() != Some('\'') {
        return false;
    }
    match c.peek_at(1) {
        Some('\\') => {
            c.bump();
            c.bump();
            if c.peek() == Some('u') && c.peek_at(1) == Some('{') {
                c.bump();
                c.bump();
                while let Some(ch) = c.peek() {
                    c.bump();
                    if ch == '}' {
                        break;
                    }
                }
            } else if c.peek() == Some('x') {
                c.bump();
                for _ in 0..2 {
                    if c.peek().is_some() {
                        c.bump();
                    }
                }
            } else if c.peek().is_some() {
                c.bump();
            }
            if c.peek() == Some('\'') {
                c.bump();
            }
            true
        }
        Some(ch) if ch != '\'' && ch != '\n' && ch != '\r' && c.peek_at(2) == Some('\'') => {
            c.bump();
            c.bump();
            c.bump();
            true
        }
        _ => false,
    }
}

fn lex_sql(text: &str) -> Vec<Finding> {
    let mut c = Cursor::new(text);
    let mut out = Vec::new();
    while let Some(ch) = c.peek() {
        match ch {
            '\'' => scan_sql_single(&mut c),
            '"' => scan_sql_double(&mut c),
            '$' => {
                if !scan_sql_dollar(&mut c) {
                    c.bump();
                }
            }
            '-' if c.peek_at(1) == Some('-') => {
                let start = c.pos;
                let (line, col) = (c.line, c.col);
                c.skip_to_newline();
                let comment = c.slice(start, c.pos);
                report(&mut out, line, col, &comment);
            }
            '/' if c.peek_at(1) == Some('*') => {
                let start = c.pos;
                let (line, col) = (c.line, c.col);
                scan_block_comment(&mut c, true);
                let comment = c.slice(start, c.pos);
                report(&mut out, line, col, &comment);
            }
            _ => {
                c.bump();
            }
        }
    }
    out
}

fn scan_sql_single(c: &mut Cursor) {
    let backslash_escapes = matches!(c.prev_char(), Some('e' | 'E'))
        && !(c.pos >= 2
            && c.chars
                .get(c.pos - 2)
                .is_some_and(|ch| ch.is_alphanumeric() || *ch == '_'));
    c.bump();
    while let Some(ch) = c.peek() {
        if backslash_escapes && ch == '\\' {
            c.bump();
            c.bump();
        } else if ch == '\'' {
            c.bump();
            if c.peek() == Some('\'') {
                c.bump();
            } else {
                break;
            }
        } else {
            c.bump();
        }
    }
}

fn scan_sql_double(c: &mut Cursor) {
    c.bump();
    while let Some(ch) = c.peek() {
        if ch == '"' {
            c.bump();
            if c.peek() == Some('"') {
                c.bump();
            } else {
                break;
            }
        } else {
            c.bump();
        }
    }
}

fn scan_sql_dollar(c: &mut Cursor) -> bool {
    if c.peek() != Some('$') {
        return false;
    }
    let mut offset = 1;
    if let Some(first) = c.peek_at(offset) {
        if first == '$' {
            let open_len = 2;
            let delim = c.slice(c.pos, c.pos + open_len);
            for _ in 0..open_len {
                c.bump();
            }
            consume_until_delimiter(c, &delim, open_len);
            return true;
        }
        if first.is_ascii_alphabetic() || first == '_' {
            offset += 1;
            while c
                .peek_at(offset)
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            {
                offset += 1;
            }
            if c.peek_at(offset) == Some('$') {
                let open_len = offset + 1;
                let delim = c.slice(c.pos, c.pos + open_len);
                for _ in 0..open_len {
                    c.bump();
                }
                consume_until_delimiter(c, &delim, open_len);
                return true;
            }
        }
    }
    false
}

fn consume_until_delimiter(c: &mut Cursor, delim: &str, open_len: usize) {
    while c.peek().is_some() {
        if c.starts_with(delim) {
            for _ in 0..open_len {
                c.bump();
            }
            return;
        }
        c.bump();
    }
}

struct Heredoc {
    delimiter: String,
    strip_tabs: bool,
}

fn lex_shell(text: &str) -> Vec<Finding> {
    let mut c = Cursor::new(text);
    let mut out = Vec::new();
    let mut pending: Vec<Heredoc> = Vec::new();
    if c.starts_with("#!") {
        c.consume_line();
    }
    while let Some(ch) = c.peek() {
        match ch {
            '\n' => {
                c.bump();
                if !pending.is_empty() {
                    let docs = std::mem::take(&mut pending);
                    for doc in &docs {
                        consume_heredoc_body(&mut c, doc);
                    }
                }
            }
            '#' if shell_comment_start(&c) => {
                let start = c.pos;
                let (line, col) = (c.line, c.col);
                c.skip_to_newline();
                let comment = c.slice(start, c.pos);
                report(&mut out, line, col, &comment);
            }
            '\'' => scan_single_quoted(&mut c),
            '"' => scan_quoted(&mut c, '"', true),
            '`' => scan_quoted(&mut c, '`', true),
            '\\' => {
                c.bump();
                if c.peek().is_some() {
                    c.bump();
                }
            }
            '$' if c.peek_at(1) == Some('\'') => {
                c.bump();
                scan_ansi_c_quote(&mut c);
            }
            '<' if c.peek_at(1) == Some('<') => {
                if c.peek_at(2) == Some('<') {
                    c.bump();
                    c.bump();
                    c.bump();
                } else if let Some(doc) = parse_heredoc(&mut c) {
                    pending.push(doc);
                }
            }
            _ => {
                c.bump();
            }
        }
    }
    out
}

fn shell_comment_start(c: &Cursor) -> bool {
    match c.prev_char() {
        None | Some('\n') => true,
        Some(ch) if ch.is_whitespace() => true,
        Some(';' | '&' | '|' | '(' | ')' | '<' | '>') => true,
        _ => false,
    }
}

fn scan_single_quoted(c: &mut Cursor) {
    c.bump();
    while let Some(ch) = c.peek() {
        c.bump();
        if ch == '\'' {
            break;
        }
    }
}

fn scan_ansi_c_quote(c: &mut Cursor) {
    c.bump();
    while let Some(ch) = c.peek() {
        if ch == '\\' {
            c.bump();
            if c.peek().is_some() {
                c.bump();
            }
        } else if ch == '\'' {
            c.bump();
            break;
        } else {
            c.bump();
        }
    }
}

fn parse_heredoc(c: &mut Cursor) -> Option<Heredoc> {
    c.bump();
    c.bump();
    let strip_tabs = if c.peek() == Some('-') {
        c.bump();
        true
    } else {
        false
    };
    while matches!(c.peek(), Some(' ' | '\t')) {
        c.bump();
    }
    let mut delimiter = String::new();
    match c.peek() {
        Some('\'') => {
            c.bump();
            while let Some(ch) = c.peek() {
                c.bump();
                if ch == '\'' {
                    break;
                }
                delimiter.push(ch);
            }
        }
        Some('"') => {
            c.bump();
            while let Some(ch) = c.peek() {
                c.bump();
                if ch == '"' {
                    break;
                }
                if ch == '\\' {
                    if let Some(next) = c.peek() {
                        c.bump();
                        delimiter.push(next);
                    }
                } else {
                    delimiter.push(ch);
                }
            }
        }
        _ => {
            while let Some(ch) = c.peek() {
                if ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '(' | ')' | '<' | '>') {
                    break;
                }
                c.bump();
                if ch == '\\' {
                    if let Some(next) = c.peek() {
                        c.bump();
                        delimiter.push(next);
                    }
                } else {
                    delimiter.push(ch);
                }
            }
        }
    }
    if delimiter.is_empty() {
        None
    } else {
        Some(Heredoc {
            delimiter,
            strip_tabs,
        })
    }
}

fn consume_heredoc_body(c: &mut Cursor, doc: &Heredoc) {
    loop {
        let mut line = String::new();
        while let Some(ch) = c.peek() {
            if ch == '\n' {
                break;
            }
            line.push(ch);
            c.bump();
        }
        let at_eof = c.peek().is_none();
        if c.peek() == Some('\n') {
            c.bump();
        }
        let trimmed = line.strip_suffix('\r').unwrap_or(line.as_str());
        let candidate = if doc.strip_tabs {
            trimmed.trim_start_matches('\t')
        } else {
            trimmed
        };
        if candidate == doc.delimiter || at_eof {
            break;
        }
    }
}

fn lex_hash_nix(text: &str) -> Vec<Finding> {
    let mut c = Cursor::new(text);
    let mut out = Vec::new();
    if c.starts_with("#!") {
        c.consume_line();
    }
    while let Some(ch) = c.peek() {
        match ch {
            '#' => {
                let start = c.pos;
                let (line, col) = (c.line, c.col);
                c.skip_to_newline();
                let comment = c.slice(start, c.pos);
                report(&mut out, line, col, &comment);
            }
            '"' => scan_quoted(&mut c, '"', true),
            '\'' if c.peek_at(1) == Some('\'') => scan_nix_indented(&mut c),
            _ => {
                c.bump();
            }
        }
    }
    out
}

fn scan_nix_indented(c: &mut Cursor) {
    c.bump();
    c.bump();
    while let Some(ch) = c.peek() {
        if ch == '\'' && c.peek_at(1) == Some('\'') {
            match c.peek_at(2) {
                Some('\'' | '$' | '\\') => {
                    c.bump();
                    c.bump();
                    c.bump();
                }
                _ => {
                    c.bump();
                    c.bump();
                    break;
                }
            }
        } else {
            c.bump();
        }
    }
}

fn lex_toml(text: &str) -> Vec<Finding> {
    let mut c = Cursor::new(text);
    let mut out = Vec::new();
    if c.starts_with("#!") {
        c.consume_line();
    }
    while let Some(ch) = c.peek() {
        match ch {
            '#' => {
                let start = c.pos;
                let (line, col) = (c.line, c.col);
                c.skip_to_newline();
                let comment = c.slice(start, c.pos);
                report(&mut out, line, col, &comment);
            }
            '"' if c.starts_with("\"\"\"") => {
                c.bump();
                c.bump();
                c.bump();
                while let Some(ch) = c.peek() {
                    if ch == '\\' {
                        c.bump();
                        if c.peek().is_some() {
                            c.bump();
                        }
                    } else if c.starts_with("\"\"\"") {
                        c.bump();
                        c.bump();
                        c.bump();
                        break;
                    } else {
                        c.bump();
                    }
                }
            }
            '"' => scan_quoted(&mut c, '"', true),
            '\'' if c.starts_with("'''") => {
                c.bump();
                c.bump();
                c.bump();
                while c.peek().is_some() {
                    if c.starts_with("'''") {
                        c.bump();
                        c.bump();
                        c.bump();
                        break;
                    }
                    c.bump();
                }
            }
            '\'' => scan_quoted(&mut c, '\'', false),
            _ => {
                c.bump();
            }
        }
    }
    out
}

fn lex_yaml(text: &str) -> Vec<Finding> {
    let mut c = Cursor::new(text);
    let mut out = Vec::new();
    let mut at_line_start = true;
    let mut block_parent: Option<usize> = None;
    if c.starts_with("#!") {
        c.consume_line();
    }
    while c.peek().is_some() {
        if at_line_start {
            at_line_start = false;
            if let Some(parent) = block_parent {
                let indent = yaml_line_indent(&c);
                if yaml_line_is_blank(&c) || indent > parent {
                    c.consume_line();
                    at_line_start = true;
                    continue;
                }
                block_parent = None;
            }
        }
        let Some(ch) = c.peek() else {
            break;
        };
        match ch {
            '\n' => {
                c.bump();
                at_line_start = true;
            }
            '#' if yaml_comment_start(&c) => {
                let start = c.pos;
                let (line, col) = (c.line, c.col);
                c.skip_to_newline();
                let comment = c.slice(start, c.pos);
                report(&mut out, line, col, &comment);
            }
            '\'' => scan_yaml_single(&mut c),
            '"' => scan_yaml_double(&mut c),
            '|' | '>' if yaml_block_scalar_indicator(&c) => {
                block_parent = Some(yaml_line_indent(&c));
                c.bump();
            }
            _ => {
                c.bump();
            }
        }
    }
    out
}

fn yaml_comment_start(c: &Cursor) -> bool {
    matches!(c.prev_char(), None | Some('\n') | Some(' ') | Some('\t'))
}

fn yaml_line_indent(c: &Cursor) -> usize {
    let mut start = c.pos;
    while start > 0 && c.chars.get(start - 1).copied() != Some('\n') {
        start -= 1;
    }
    let mut indent = 0;
    let mut index = start;
    while let Some(ch) = c.chars.get(index).copied() {
        if ch == ' ' || ch == '\t' {
            indent += 1;
            index += 1;
        } else {
            break;
        }
    }
    indent
}

fn yaml_line_is_blank(c: &Cursor) -> bool {
    let mut index = c.pos;
    while let Some(ch) = c.chars.get(index).copied() {
        if ch == '\n' {
            return true;
        }
        if ch != ' ' && ch != '\t' && ch != '\r' {
            return false;
        }
        index += 1;
    }
    true
}

fn yaml_prev_nonspace_on_line(c: &Cursor) -> Option<char> {
    let mut index = c.pos;
    while index > 0 {
        index -= 1;
        let ch = c.chars.get(index).copied()?;
        if ch == '\n' {
            break;
        }
        if ch == ' ' || ch == '\t' || ch == '\r' {
            continue;
        }
        return Some(ch);
    }
    None
}

fn yaml_block_scalar_indicator(c: &Cursor) -> bool {
    let Some(ch) = c.peek() else {
        return false;
    };
    if ch != '|' && ch != '>' {
        return false;
    }
    if !matches!(
        yaml_prev_nonspace_on_line(c),
        None | Some(':') | Some('-') | Some('?')
    ) {
        return false;
    }
    let mut offset = 1;
    if matches!(c.peek_at(offset), Some('+' | '-')) {
        offset += 1;
    }
    if c.peek_at(offset)
        .is_some_and(|digit| digit.is_ascii_digit() && digit != '0')
    {
        offset += 1;
    }
    matches!(
        c.peek_at(offset),
        None | Some('\n' | '\r' | ' ' | '\t' | '#')
    )
}

fn scan_yaml_single(c: &mut Cursor) {
    c.bump();
    while let Some(ch) = c.peek() {
        if ch == '\'' {
            c.bump();
            if c.peek() == Some('\'') {
                c.bump();
            } else {
                break;
            }
        } else {
            c.bump();
        }
    }
}

fn scan_yaml_double(c: &mut Cursor) {
    c.bump();
    while let Some(ch) = c.peek() {
        if ch == '\\' {
            c.bump();
            if c.peek().is_some() {
                c.bump();
            }
        } else if ch == '"' {
            c.bump();
            break;
        } else {
            c.bump();
        }
    }
}

fn lex_python(text: &str) -> Vec<Finding> {
    let mut c = Cursor::new(text);
    let mut out = Vec::new();
    if c.starts_with("#!") {
        c.consume_line();
    }
    while let Some(ch) = c.peek() {
        match ch {
            '#' => {
                let start = c.pos;
                let (line, col) = (c.line, c.col);
                c.skip_to_newline();
                let comment = c.slice(start, c.pos);
                report(&mut out, line, col, &comment);
            }
            '\'' | '"' => scan_python_string(&mut c),
            _ => {
                c.bump();
            }
        }
    }
    out
}

fn scan_python_string(c: &mut Cursor) {
    let Some(quote) = c.peek() else {
        return;
    };
    let triple = c.peek_at(1) == Some(quote) && c.peek_at(2) == Some(quote);
    if triple {
        c.bump();
        c.bump();
        c.bump();
        while let Some(ch) = c.peek() {
            if ch == '\\' {
                c.bump();
                if c.peek().is_some() {
                    c.bump();
                }
            } else if ch == quote && c.peek_at(1) == Some(quote) && c.peek_at(2) == Some(quote) {
                c.bump();
                c.bump();
                c.bump();
                break;
            } else {
                c.bump();
            }
        }
    } else {
        c.bump();
        while let Some(ch) = c.peek() {
            if ch == '\\' {
                c.bump();
                if c.peek().is_some() {
                    c.bump();
                }
            } else if ch == quote {
                c.bump();
                break;
            } else if ch == '\n' || ch == '\r' {
                break;
            } else {
                c.bump();
            }
        }
    }
}

fn lex_css(text: &str) -> Vec<Finding> {
    let mut c = Cursor::new(text);
    let mut out = Vec::new();
    while let Some(ch) = c.peek() {
        match ch {
            '/' if c.peek_at(1) == Some('*') => {
                let start = c.pos;
                let (line, col) = (c.line, c.col);
                c.bump();
                c.bump();
                while let Some(inner) = c.peek() {
                    if inner == '*' && c.peek_at(1) == Some('/') {
                        c.bump();
                        c.bump();
                        break;
                    }
                    c.bump();
                }
                let comment = c.slice(start, c.pos);
                report(&mut out, line, col, &comment);
            }
            '\'' => scan_css_string(&mut c, '\''),
            '"' => scan_css_string(&mut c, '"'),
            _ => {
                c.bump();
            }
        }
    }
    out
}

fn scan_css_string(c: &mut Cursor, quote: char) {
    c.bump();
    while let Some(ch) = c.peek() {
        if ch == '\\' {
            c.bump();
            if c.peek().is_some() {
                c.bump();
            }
        } else if ch == quote {
            c.bump();
            break;
        } else if ch == '\n' {
            break;
        } else {
            c.bump();
        }
    }
}

struct JsLexer {
    c: Cursor,
    out: Vec<Finding>,
    regex_allowed: bool,
}

impl JsLexer {
    fn new(text: &str) -> Self {
        Self {
            c: Cursor::new(text),
            out: Vec::new(),
            regex_allowed: true,
        }
    }

    fn run(mut self) -> Vec<Finding> {
        self.scan_code(false);
        self.out
    }

    fn scan_code(&mut self, until_close_brace: bool) {
        let mut brace_depth = 0usize;
        while let Some(ch) = self.c.peek() {
            match ch {
                '/' if self.c.peek_at(1) == Some('/') => self.line_comment(),
                '/' if self.c.peek_at(1) == Some('*') => self.block_comment(),
                '/' => {
                    if self.regex_allowed && self.c.prev_char() != Some('<') && self.try_regex() {
                        self.regex_allowed = false;
                    } else {
                        self.c.bump();
                        self.regex_allowed = true;
                    }
                }
                '`' => {
                    self.scan_template();
                    self.regex_allowed = false;
                }
                '\'' | '"' => {
                    self.scan_js_string(ch);
                    self.regex_allowed = false;
                }
                '{' => {
                    brace_depth += 1;
                    self.c.bump();
                    self.regex_allowed = true;
                }
                '}' => {
                    if until_close_brace && brace_depth == 0 {
                        self.c.bump();
                        return;
                    }
                    brace_depth = brace_depth.saturating_sub(1);
                    self.c.bump();
                    self.regex_allowed = false;
                }
                ')' | ']' => {
                    self.c.bump();
                    self.regex_allowed = false;
                }
                '(' | '[' | ',' | ';' | ':' | '?' | '=' | '!' | '&' | '|' | '*' | '%' | '<'
                | '>' | '~' | '^' => {
                    self.c.bump();
                    self.regex_allowed = true;
                }
                '+' | '-' => {
                    let sign = ch;
                    self.c.bump();
                    if self.c.peek() == Some(sign) {
                        self.c.bump();
                        self.regex_allowed = false;
                    } else {
                        self.regex_allowed = true;
                    }
                }
                '.' => {
                    if self.c.starts_with("...") {
                        self.c.bump();
                        self.c.bump();
                        self.c.bump();
                        self.regex_allowed = true;
                    } else if self.c.peek_at(1).is_some_and(|next| next.is_ascii_digit()) {
                        self.scan_number();
                        self.regex_allowed = false;
                    } else {
                        self.c.bump();
                        self.regex_allowed = false;
                    }
                }
                other if other.is_ascii_digit() => {
                    self.scan_number();
                    self.regex_allowed = false;
                }
                other if is_js_ident_start(other) => {
                    let word = self.scan_ident();
                    self.regex_allowed = js_word_allows_regex(&word);
                }
                other => {
                    self.c.bump();
                    if !other.is_whitespace() {
                        self.regex_allowed = true;
                    }
                }
            }
        }
    }

    fn scan_number(&mut self) {
        while let Some(ch) = self.c.peek() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
                self.c.bump();
            } else {
                break;
            }
        }
    }

    fn scan_ident(&mut self) -> String {
        let start = self.c.pos;
        while let Some(ch) = self.c.peek() {
            if is_js_ident_continue(ch) {
                self.c.bump();
            } else {
                break;
            }
        }
        self.c.slice(start, self.c.pos)
    }

    fn scan_js_string(&mut self, quote: char) {
        self.c.bump();
        while let Some(ch) = self.c.peek() {
            if ch == '\\' {
                self.c.bump();
                if self.c.peek().is_some() {
                    self.c.bump();
                }
            } else if ch == quote {
                self.c.bump();
                break;
            } else if ch == '\n' || ch == '\r' {
                break;
            } else {
                self.c.bump();
            }
        }
    }

    fn scan_template(&mut self) {
        self.c.bump();
        while let Some(ch) = self.c.peek() {
            if ch == '\\' {
                self.c.bump();
                if self.c.peek().is_some() {
                    self.c.bump();
                }
            } else if ch == '`' {
                self.c.bump();
                break;
            } else if ch == '$' && self.c.peek_at(1) == Some('{') {
                self.c.bump();
                self.c.bump();
                let saved = self.regex_allowed;
                self.regex_allowed = true;
                self.scan_code(true);
                self.regex_allowed = saved;
            } else {
                self.c.bump();
            }
        }
    }

    fn try_regex(&mut self) -> bool {
        let Some(end) = find_regex_end(&self.c.chars, self.c.pos) else {
            return false;
        };
        while self.c.pos <= end {
            self.c.bump();
        }
        while let Some(flag) = self.c.peek() {
            if flag.is_ascii_alphabetic() {
                self.c.bump();
            } else {
                break;
            }
        }
        true
    }

    fn line_comment(&mut self) {
        let start = self.c.pos;
        let (line, col) = (self.c.line, self.c.col);
        self.c.skip_to_newline();
        let text = self.c.slice(start, self.c.pos);
        if !is_allowed_js_line_comment(&text) {
            report(&mut self.out, line, col, &text);
        }
    }

    fn block_comment(&mut self) {
        let start = self.c.pos;
        let (line, col) = (self.c.line, self.c.col);
        self.c.bump();
        self.c.bump();
        while let Some(ch) = self.c.peek() {
            if ch == '*' && self.c.peek_at(1) == Some('/') {
                self.c.bump();
                self.c.bump();
                break;
            }
            self.c.bump();
        }
        let text = self.c.slice(start, self.c.pos);
        let allowed = text.contains("SPDX-License-Identifier")
            || is_vite_ignore(&text)
            || (is_jsdoc(&text) && next_nonspace_is_export(&self.c));
        if !allowed {
            report(&mut self.out, line, col, &text);
        }
    }
}

fn is_js_ident_start(ch: char) -> bool {
    ch.is_alphabetic() || ch == '_' || ch == '$'
}

fn is_js_ident_continue(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

fn js_word_allows_regex(word: &str) -> bool {
    matches!(
        word,
        "return"
            | "throw"
            | "case"
            | "delete"
            | "void"
            | "typeof"
            | "new"
            | "in"
            | "of"
            | "instanceof"
            | "yield"
            | "await"
            | "else"
            | "do"
            | "extends"
            | "default"
    )
}

fn find_regex_end(chars: &[char], start: usize) -> Option<usize> {
    let mut index = start + 1;
    let mut in_class = false;
    while let Some(ch) = chars.get(index).copied() {
        if ch == '\n' || ch == '\r' {
            return None;
        }
        if ch == '\\' {
            index += 2;
            continue;
        }
        if in_class {
            if ch == ']' {
                in_class = false;
            }
            index += 1;
            continue;
        }
        if ch == '[' {
            in_class = true;
            index += 1;
            continue;
        }
        if ch == '/' {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn is_allowed_js_line_comment(text: &str) -> bool {
    if text.contains("SPDX-License-Identifier") {
        return true;
    }
    if text.starts_with("/// <reference") && text.trim_end().ends_with("/>") {
        return true;
    }
    if let Some(rest) = text.strip_prefix("//") {
        let body = rest.trim_start();
        if body.starts_with("eslint-disable")
            || body.starts_with("eslint-enable")
            || body.starts_with("@ts-expect-error")
            || body.starts_with("@ts-ignore")
            || body.starts_with("@vitest-environment")
        {
            return true;
        }
    }
    false
}

fn is_jsdoc(text: &str) -> bool {
    if !text.starts_with("/**") {
        return false;
    }
    !matches!(text.chars().nth(3), Some('*' | '/') | None)
}

fn is_vite_ignore(text: &str) -> bool {
    text.strip_prefix("/*")
        .and_then(|rest| rest.strip_suffix("*/"))
        .map(str::trim)
        == Some("@vite-ignore")
}

fn next_nonspace_is_export(c: &Cursor) -> bool {
    let mut index = c.pos;
    while let Some(ch) = c.chars.get(index).copied() {
        if ch.is_whitespace() {
            index += 1;
        } else {
            break;
        }
    }
    for (offset, expected) in "export".chars().enumerate() {
        if c.chars.get(index + offset).copied() != Some(expected) {
            return false;
        }
    }
    !c.chars
        .get(index + "export".len())
        .copied()
        .is_some_and(is_js_ident_continue)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn findings(path: &str, text: &str) -> Vec<(usize, usize)> {
        let config = Config::default();
        NoComments
            .check(&SourceFile { path, text }, &config)
            .into_iter()
            .map(|finding| (finding.line, finding.col))
            .collect()
    }

    fn findings_with_config(path: &str, text: &str, config: &Config) -> Vec<(usize, usize)> {
        NoComments
            .check(&SourceFile { path, text }, config)
            .into_iter()
            .map(|finding| (finding.line, finding.col))
            .collect()
    }

    #[test]
    fn rust_reports_line_and_block_comments() {
        let source = "let a = 1; // first\nlet b = 2; /* second */\n";
        assert_eq!(findings("src/a.rs", source), vec![(1, 12), (2, 12)]);
    }

    #[test]
    fn rust_handles_nested_block_comments() {
        let source = "/* outer\n   /* inner */\n   still outer */\nlet y = 2; // after\n";
        assert_eq!(findings("src/a.rs", source), vec![(1, 1), (4, 12)]);
    }

    #[test]
    fn rust_ignores_comment_markers_in_strings_raw_strings_and_chars() {
        let source = r###"let a = "// not";
let b = "/* not */";
let c = r#"// raw"#;
let d = r##"/* raw */"##;
let e = '/';
let f = '"';
let g = '\'';
let h = "\" // still";
"###;
        assert!(findings("src/a.rs", source).is_empty());
    }

    #[test]
    fn rust_allows_doc_comments() {
        let source =
            "/// line docs\n//! inner docs\n/** block docs */\n/*! block inner */\nfn x() {}\n";
        assert!(findings("src/a.rs", source).is_empty());
    }

    #[test]
    fn rust_treats_four_slashes_as_an_ordinary_comment() {
        assert_eq!(findings("src/a.rs", "//// ordinary\n"), vec![(1, 1)]);
    }

    #[test]
    fn rust_exempts_spdx_comments() {
        assert!(findings("src/a.rs", "// SPDX-License-Identifier: Apache-2.0\n").is_empty());
    }

    #[test]
    fn typescript_reports_line_and_block_comments() {
        let source = "const a = 1; // one\nconst b = 2; /* two */\n";
        assert_eq!(findings("web/a.ts", source), vec![(1, 14), (2, 14)]);
    }

    #[test]
    fn javascript_ignores_comment_markers_in_strings_templates_and_regexes() {
        let source = r###"const a = "// not";
const b = '/* not */';
const c = `http://example.test/#not`;
const d = /https?:\/\/example\.test\/a/;
const e = /[/]/;
const f = /a\/\/b/g; // real
const g = 10 / 2; // division
const h = /a\/\*b/; // real2
"###;
        assert_eq!(
            findings("web/a.js", source),
            vec![(6, 22), (7, 19), (8, 21)]
        );
    }

    #[test]
    fn javascript_reports_comments_inside_template_expressions() {
        let source = "const t = `x ${a /* inner */} y`;\n";
        assert_eq!(findings("web/a.mjs", source), vec![(1, 18)]);
    }

    #[test]
    fn javascript_allows_directives_and_jsdoc_above_exports() {
        let source = r###"/** docs */
export function f() {}
/** docs */
export const g = 1;
// eslint-disable-next-line no-console
// eslint-enable
// @ts-expect-error
// @ts-ignore
// @vitest-environment node
/// <reference types="vite/client" />
/* @vite-ignore */
"###;
        assert!(findings("web/a.ts", source).is_empty());
    }

    #[test]
    fn javascript_reports_jsdoc_not_directly_above_an_export() {
        let source = "/** docs */\nconst x = 1;\n/** docs */\nfunction g() {}\n";
        assert_eq!(findings("web/a.tsx", source), vec![(1, 1), (3, 1)]);
    }

    #[test]
    fn javascript_exempts_spdx_comments() {
        assert!(findings("web/a.cjs", "/* SPDX-License-Identifier: MIT */\n").is_empty());
    }

    #[test]
    fn sql_reports_line_and_block_comments() {
        let source = "SELECT '-- not';\nSELECT $$/* not */-- not$$;\nSELECT \"a--b\" FROM t; -- real\n/* block */\n/* outer /* inner */ still */\n";
        assert_eq!(findings("db/a.sql", source), vec![(3, 23), (4, 1), (5, 1)]);
    }

    #[test]
    fn sql_handles_tagged_dollar_quotes() {
        let source = "SELECT $tag$ -- not a comment /* nor this */ $tag$;\n";
        assert!(findings("db/a.sql", source).is_empty());
    }

    #[test]
    fn shell_reports_comments_and_allows_shebang_and_heredocs() {
        let source = r###"#!/usr/bin/env bash
echo "a # not"
echo 'b # not'
echo c#not
echo \#not
echo ${#var}
# real
cat <<'EOF'
# heredoc not
EOF
echo ok # inline
"###;
        assert_eq!(findings("scripts/a.sh", source), vec![(7, 1), (11, 9)]);
    }

    #[test]
    fn shell_uses_shebang_to_check_extensionless_files() {
        let source = "#!/bin/sh\n# real\necho ok\n";
        assert_eq!(findings("scripts/check", source), vec![(2, 1)]);
    }

    #[test]
    fn nix_reports_comments_and_ignores_strings() {
        let source = r###"let
  a = "# not";
  b = '' # not ${x} '';
  # real
in a
"###;
        assert_eq!(findings("flake.nix", source), vec![(4, 3)]);
    }

    #[test]
    fn toml_reports_comments_and_ignores_all_string_forms() {
        let source = r###"# real
a = "# not"
b = 'literal # not'
c = """
# not
"""
d = '''
# not
'''
"###;
        assert_eq!(findings("Cargo.toml", source), vec![(1, 1)]);
    }

    #[test]
    fn yaml_reports_comments_and_ignores_strings_and_block_scalars() {
        let source = r###"key: value # real
plain: foo#not
quoted: "a # not"
single: 'b # not'
block: |
  # not a comment
  text
after: ok # real2
"###;
        assert_eq!(findings("config.yaml", source), vec![(1, 12), (8, 11)]);
    }

    #[test]
    fn python_reports_comments_and_allows_shebang_and_strings() {
        let source = r###"#!/usr/bin/env python3
# real
a = "# not"
b = '# not'
c = """
# not
"""
d = r"# not"
e = f"x # not"
g = r'''# not'''
"###;
        assert_eq!(findings("tool.py", source), vec![(2, 1)]);
    }

    #[test]
    fn css_reports_block_comments_and_ignores_strings_and_double_slash() {
        let source = r###"/* real */
.a { content: "/* not */"; }
.b { background: url(http://example.test/a); }
.c { content: 'x'; } /* real2 */
// not
"###;
        assert_eq!(findings("web/a.css", source), vec![(1, 1), (4, 22)]);
    }

    #[test]
    fn generated_lock_and_exempt_files_are_skipped() {
        assert!(findings("src/generated/a.rs", "// hidden\n").is_empty());
        assert!(findings("a.rs", "// @generated\n// visible but generated\n").is_empty());
        assert!(findings("Cargo.lock", "// lock\n").is_empty());
        assert!(findings("web/pnpm-lock.yaml", "# lock\n").is_empty());
        assert!(findings("flake.lock", "# lock\n").is_empty());
        let config = Config {
            no_comments_exempt: vec!["crates/sf-db/migrations/0001_init.sql".to_string()],
        };
        assert!(
            findings_with_config("crates/sf-db/migrations/0001_init.sql", "-- old\n", &config)
                .is_empty()
        );
        assert_eq!(
            findings_with_config("crates/sf-db/migrations/0004_new.sql", "-- new\n", &config),
            vec![(1, 1)]
        );
    }

    #[test]
    fn generated_marker_in_first_five_lines_only() {
        let source = "line1\nline2\nline3\nline4\nline5\n// @generated\n// real\n";
        assert_eq!(findings("a.rs", source), vec![(6, 1), (7, 1)]);
    }

    #[test]
    fn prose_and_unknown_files_are_not_checked() {
        assert!(findings("README.md", "// not checked\n").is_empty());
        assert!(findings("notes.unknown", "// not checked\n").is_empty());
    }

    #[test]
    fn spdx_is_exempt_in_every_language() {
        assert!(findings("a.sql", "-- SPDX-License-Identifier: MIT\n").is_empty());
        assert!(findings("a.py", "# SPDX-License-Identifier: MIT\n").is_empty());
        assert!(findings("a.css", "/* SPDX-License-Identifier: MIT */\n").is_empty());
        assert!(findings("a.sh", "# SPDX-License-Identifier: MIT\n").is_empty());
    }

    #[test]
    fn hash_languages_allow_a_shebang_line() {
        assert!(findings("flake.nix", "#!/usr/bin/env nix-shell\nlet x = 1; in x\n").is_empty());
        assert!(findings("a.toml", "#!/usr/bin/env toml\nkey = 1\n").is_empty());
        assert!(findings("a.yaml", "#!/usr/bin/env yaml\nkey: 1\n").is_empty());
    }

    #[test]
    fn javascript_hash_character_is_not_a_comment_or_hang() {
        let source = "class A { #field = 1 }\nconst x = 2;\n";
        assert!(findings("web/a.ts", source).is_empty());
    }
}
