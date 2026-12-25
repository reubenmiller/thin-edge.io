//! Parser for the nats-server configuration file format
//!
//! The format is a relaxed JSON: keys and values separated by `:`, `=` or
//! whitespace, entries separated by newlines, commas or semicolons, `{}` maps,
//! `[]` lists, quoted or bare strings, and `#` or `//` comments. Includes and
//! variables are not supported, and refused: without them, the configuration
//! would not mean what it says.
//!
//! As for nats-server, `Authorization` is the key `authorization`: keys are
//! returned in lower case, but for the names of accounts.

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Value {
    /// A string, number or boolean, as written, with its line number
    Scalar(String, usize),
    /// With the line it starts on, as for a list
    Map(Vec<(String, Value)>, usize),
    List(Vec<Value>, usize),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum SyntaxError {
    #[error("Unbalanced braces in configuration")]
    UnbalancedBraces,

    #[error("Syntax error on line {line}: {message}")]
    Syntax { line: usize, message: &'static str },

    #[error(
        "{key} on line {line} is the variable {name}, but variables are not supported: \
         write its value instead, or put it in quotes if it is not a variable"
    )]
    Variable {
        key: String,
        line: usize,
        name: String,
    },

    #[error("include on line {line} is not supported: put the settings in one file")]
    Include { line: usize },
}

impl Value {
    pub fn line(&self) -> usize {
        match self {
            Value::Scalar(_, line) | Value::Map(_, line) | Value::List(_, line) => *line,
        }
    }
}

/// Parses a whole configuration file into its top-level entries
pub(crate) fn parse(text: &str) -> Result<Vec<(String, Value)>, SyntaxError> {
    let mut parser = Parser {
        chars: text.chars().collect(),
        pos: 0,
        line: 1,
        depth: 0,
    };
    parser.entries(None, false)
}

/// Deepest nesting of blocks and lists; real configurations use a handful,
/// and the parser recurses once per level
const MAX_DEPTH: usize = 64;

struct Parser {
    chars: Vec<char>,
    pos: usize,
    line: usize,
    /// Blocks and lists open at `pos`
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        if c == '\n' {
            self.line += 1;
        }
        Some(c)
    }

    fn error(&self, message: &'static str) -> SyntaxError {
        SyntaxError::Syntax {
            line: self.line,
            message,
        }
    }

    fn skip_comment(&mut self) -> bool {
        let starts =
            self.peek() == Some('#') || (self.peek() == Some('/') && self.peek_at(1) == Some('/'));
        if starts {
            while self.peek().is_some_and(|c| c != '\n') {
                self.bump();
            }
        }
        starts
    }

    /// Skips whitespace and comments; with `separators`, also newlines,
    /// commas and semicolons between entries
    fn skip(&mut self, separators: bool) {
        loop {
            match self.peek() {
                Some(' ' | '\t' | '\r') => {
                    self.bump();
                }
                Some('\n' | ',' | ';') if separators => {
                    self.bump();
                }
                Some('#' | '/') if self.skip_comment() => {}
                _ => return,
            }
        }
    }

    /// Entries up to `close` (or the end of the input at the top level), whose
    /// keys are put in lower case unless they are `names`
    fn entries(
        &mut self,
        close: Option<char>,
        names: bool,
    ) -> Result<Vec<(String, Value)>, SyntaxError> {
        let mut entries = Vec::new();
        loop {
            self.skip(true);
            match self.peek() {
                None if close.is_none() => return Ok(entries),
                None => return Err(SyntaxError::UnbalancedBraces),
                Some(c) if Some(c) == close => {
                    self.bump();
                    return Ok(entries);
                }
                Some('}' | ']') => return Err(SyntaxError::UnbalancedBraces),
                Some(_) => {
                    let line = self.line;
                    let mut key = self.key()?;
                    if key.eq_ignore_ascii_case("include") {
                        return Err(SyntaxError::Include { line });
                    }
                    if !names {
                        key.make_ascii_lowercase();
                    }
                    self.skip(false);
                    if matches!(self.peek(), Some(':' | '=')) {
                        self.bump();
                        self.skip(false);
                    }
                    let value = self.value(&key)?;
                    entries.push((key, value));
                }
            }
        }
    }

    fn key(&mut self) -> Result<String, SyntaxError> {
        if let Some(quote @ ('"' | '\'')) = self.peek() {
            self.bump();
            return self.quoted(quote);
        }
        let mut key = String::new();
        while let Some(c) = self.peek() {
            if c.is_whitespace() || matches!(c, ':' | '=' | '{' | '[' | ',' | ';' | '}') {
                break;
            }
            key.push(c);
            self.bump();
        }
        if key.is_empty() {
            return Err(self.error("expected a key"));
        }
        Ok(key)
    }

    /// The value of `key`, or an item of the list it has
    fn value(&mut self, key: &str) -> Result<Value, SyntaxError> {
        let line = self.line;
        match self.peek() {
            Some('{' | '[') if self.depth >= MAX_DEPTH => Err(self.error("nested too deeply")),
            Some('{') => {
                self.bump();
                let names = self.depth == 0 && matches!(key, "accounts" | "resolver_preload");
                self.depth += 1;
                let entries = self.entries(Some('}'), names)?;
                self.depth -= 1;
                Ok(Value::Map(entries, line))
            }
            Some('[') => {
                self.bump();
                self.depth += 1;
                let mut items = Vec::new();
                loop {
                    self.skip(true);
                    match self.peek() {
                        Some(']') => {
                            self.bump();
                            self.depth -= 1;
                            return Ok(Value::List(items, line));
                        }
                        None => return Err(SyntaxError::UnbalancedBraces),
                        Some('}') => return Err(SyntaxError::UnbalancedBraces),
                        Some(_) => items.push(self.value(key)?),
                    }
                }
            }
            Some(quote @ ('"' | '\'')) => {
                self.bump();
                Ok(Value::Scalar(self.quoted(quote)?, line))
            }
            Some('\n' | ',' | ';' | '}' | ']') | None => Err(self.error("missing value")),
            Some(_) => {
                let mut text = String::new();
                while let Some(c) = self.peek() {
                    if matches!(c, '\n' | ',' | ';' | '}' | ']') {
                        break;
                    }
                    // A comment only starts after whitespace: `nats://host`
                    // and `a#b` are values.
                    let after_space = text.ends_with([' ', '\t']);
                    if after_space && (c == '#' || (c == '/' && self.peek_at(1) == Some('/'))) {
                        break;
                    }
                    text.push(c);
                    self.bump();
                }
                let text = text.trim_end();
                // As nats-server, a bcrypt hash needs no quotes
                if text.starts_with('$') && !text.starts_with("$2") {
                    return Err(SyntaxError::Variable {
                        key: key.to_string(),
                        line,
                        name: text.to_string(),
                    });
                }
                Ok(Value::Scalar(text.to_string(), line))
            }
        }
    }

    fn quoted(&mut self, quote: char) -> Result<String, SyntaxError> {
        let mut text = String::new();
        loop {
            match self.bump() {
                None | Some('\n') => return Err(self.error("unterminated string")),
                Some('\\') if quote == '"' => match self.bump() {
                    Some('n') => text.push('\n'),
                    Some('t') => text.push('\t'),
                    Some(c) => text.push(c),
                    None => return Err(self.error("unterminated string")),
                },
                Some(c) if c == quote => return Ok(text),
                Some(c) => text.push(c),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn s(text: &str, line: usize) -> Value {
        Value::Scalar(text.to_string(), line)
    }

    #[test]
    fn parses_maps_lists_and_scalars_with_any_separator() {
        let text = r#"
            listen: 127.0.0.1:4222   # comment
            port = 4222; name "edge"
            authorization {
              users = [
                {user: alice, password: "a b#c", permissions: {publish: ["x.>", 'y']}}
                {user: bob} // another comment
              ]
            }
            url: nats://host:4222
        "#;
        let entries = parse(text).unwrap();
        assert_eq!(
            entries,
            vec![
                ("listen".into(), s("127.0.0.1:4222", 2)),
                ("port".into(), s("4222", 3)),
                ("name".into(), s("edge", 3)),
                (
                    "authorization".into(),
                    Value::Map(
                        vec![(
                            "users".into(),
                            Value::List(
                                vec![
                                    Value::Map(
                                        vec![
                                            ("user".into(), s("alice", 6)),
                                            ("password".into(), s("a b#c", 6)),
                                            (
                                                "permissions".into(),
                                                Value::Map(
                                                    vec![(
                                                        "publish".into(),
                                                        Value::List(
                                                            vec![s("x.>", 6), s("y", 6)],
                                                            6
                                                        )
                                                    )],
                                                    6
                                                )
                                            ),
                                        ],
                                        6
                                    ),
                                    Value::Map(vec![("user".into(), s("bob", 7))], 7),
                                ],
                                5
                            )
                        )],
                        4
                    )
                ),
                ("url".into(), s("nats://host:4222", 10)),
            ]
        );
    }

    #[test]
    fn refuses_variables_and_includes_rather_than_reading_them_as_text() {
        let variable = |key: &str, line, name: &str| {
            Err(SyntaxError::Variable {
                key: key.into(),
                line,
                name: name.into(),
            })
        };
        assert_eq!(
            parse("PW: s3cret\nauthorization {\n  password: $PW # from above\n}"),
            variable("password", 3, "$PW")
        );
        assert_eq!(parse("allow: [a, $X]"), variable("allow", 1, "$X"));
        assert_eq!(
            parse("a: 1\nauthorization {\n  include \"users.conf\"\n}"),
            Err(SyntaxError::Include { line: 3 })
        );
        // Neither of these is a variable to nats-server
        assert_eq!(
            parse("a: '$X', b: $2a$11$abc, c: \"$JS.API.>\""),
            Ok(vec![
                ("a".into(), s("$X", 1)),
                ("b".into(), s("$2a$11$abc", 1)),
                ("c".into(), s("$JS.API.>", 1)),
            ])
        );
    }

    #[test]
    fn refuses_blocks_nested_too_deeply_instead_of_overflowing_the_stack() {
        let deep = format!("a {}", "[".repeat(100_000));
        assert_eq!(
            parse(&deep),
            Err(SyntaxError::Syntax {
                line: 1,
                message: "nested too deeply"
            })
        );
        let ok = format!("a: {}1{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        assert!(parse(&ok).is_ok());
    }

    #[test]
    fn reports_unbalanced_braces_and_missing_values() {
        assert_eq!(parse("a {\n b: 1\n"), Err(SyntaxError::UnbalancedBraces));
        assert_eq!(parse("a: [1, 2"), Err(SyntaxError::UnbalancedBraces));
        assert_eq!(
            parse("a }"),
            Err(SyntaxError::Syntax {
                line: 1,
                message: "missing value"
            })
        );
        assert_eq!(
            parse("a: \"open\nb: 1"),
            Err(SyntaxError::Syntax {
                line: 2,
                message: "unterminated string"
            })
        );
    }
}
