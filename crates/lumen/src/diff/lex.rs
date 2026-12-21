//! The small lexical core shared by rendered ActionScript comparisons.
//!
//! This is not a parser: strings, comments and identifiers need to remain opaque to textual
//! rewrites, while punctuation and nesting are still visible to declaration scanners.

/// The leading identifier of `text`: every alphanumeric, `_`, or `$` character up to the first
/// other character.
pub(super) fn identifier_prefix(text: &str) -> &str {
    text.find(|c: char| !is_identifier_char(c))
        .map_or(text, |index| &text[..index])
}

pub(super) fn is_identifier_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$')
}

pub(super) fn is_identifier_start(c: char) -> bool {
    c.is_alphabetic() || matches!(c, '_' | '$')
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Token<'a> {
    /// Text from the beginning of a line comment through the end of the line.
    LineComment(&'a str),
    /// A complete comment, or its unterminated remainder.
    BlockComment(&'a str),
    /// A quoted string or escaped identifier, including its delimiters. Unterminated literals
    /// consume the rest of the line.
    Quoted(&'a str),
    /// A same-line regular-expression literal `/pattern/flags`, including its delimiters and any
    /// trailing ASCII flag letters.
    Regex(&'a str),
    Identifier(&'a str),
    Open(char),
    /// A `{` following the complete parameter list of a function literal. A `{` in a parameter
    /// default remains `Open('{')`, so a scoped text rewrite cannot mistake it for the body.
    FunctionBody,
    Close(char),
    Comma,
    DotDotDot,
    Symbol(char),
    Whitespace(&'a str),
}

impl Token<'_> {
    pub(super) fn char(self) -> Option<char> {
        match self {
            Self::Open(c) | Self::Close(c) | Self::Symbol(c) => Some(c),
            Self::FunctionBody => Some('{'),
            Self::Comma => Some(','),
            _ => None,
        }
    }
}

/// Lexical state that survives a line break. Every field except comment state was previously
/// reset at each line by the individual scanners, which misread a leading `/ x / 2` as a regex
/// and split a function header whose parameter list wrapped.
#[derive(Clone, Debug, Default)]
pub(super) struct CursorState {
    pub block_comment: bool,
    pub previous: Option<char>,
    pub regex_allowed: bool,
    pub function_paren_depth: Option<usize>,
    pub paren_stack: Vec<bool>,
    pub pending_control: bool,
    pub brace_stack: Vec<bool>,
    pub object_brace_allowed: bool,
    pub case_label: bool,
}

impl CursorState {
    /// The lexical state at the start of a fresh view: an expression may begin here.
    pub fn line_start() -> Self {
        Self {
            regex_allowed: true,
            ..Self::default()
        }
    }
}

/// A cursor over one rendered line. Callers pass the lexical state across lines via
/// [`CursorState`]. The cursor owns its `&str`, so a token does not borrow the cursor itself
/// and can be freely pattern matched while another cursor is advanced.
#[derive(Clone)]
pub(super) struct Cursor<'a> {
    rest: &'a str,
    previous: Option<char>,
    regex_allowed: bool,
    block_comment: bool,
    pub(super) function_paren_depth: Option<usize>,
    /// Whether a `{` at the current position can open an object literal rather than a
    /// statement or function block.
    object_brace_allowed: bool,
    /// One entry per open `{`: `true` for an object literal, `false` for a block. The `}` that
    /// closes an object literal ends a value, so a following `/` is division, while a block `}`
    /// ends a statement, so a following `/` starts a regex literal.
    brace_stack: Vec<bool>,
    /// Whether a `case` keyword is awaiting its label `:`, whose `{` opens a statement block.
    case_label: bool,
    /// One entry per open `(`: `true` when it opens a control-flow header (`if`, `while`,
    /// `for`, `with`, `switch`, `catch`), so its matching `)` ends a statement head and a
    /// following `/` may start a regex literal. Ordinary calls and grouping push `false`.
    paren_stack: Vec<bool>,
    /// Whether a control-flow keyword was just seen and its `(` is still expected.
    pending_control: bool,
}

impl<'a> Cursor<'a> {
    #[cfg(test)]
    pub(super) fn new(text: &'a str) -> Self {
        Self::continuing(text, false)
    }

    /// Reconstructs a cursor for the next line, retaining only the block-comment state. The
    /// previous significant character is line-local, as it was in the individual scanners.
    #[cfg(test)]
    pub(super) fn continuing(text: &'a str, block_comment: bool) -> Self {
        Self::continuing_with_state(
            text,
            CursorState {
                block_comment,
                ..CursorState::line_start()
            },
        )
    }

    /// Reconstructs a cursor retaining the lexical state a caller carries across lines.
    pub(super) fn continuing_with_state(text: &'a str, state: CursorState) -> Self {
        Self {
            rest: text,
            previous: state.previous,
            regex_allowed: state.regex_allowed,
            block_comment: state.block_comment,
            function_paren_depth: state.function_paren_depth,
            object_brace_allowed: state.object_brace_allowed,
            brace_stack: state.brace_stack,
            case_label: state.case_label,
            paren_stack: state.paren_stack,
            pending_control: state.pending_control,
        }
    }

    /// Captures the lexical state to continue on the next line.
    pub(super) fn state(&self) -> CursorState {
        CursorState {
            block_comment: self.block_comment,
            previous: self.previous,
            regex_allowed: self.regex_allowed,
            function_paren_depth: self.function_paren_depth,
            paren_stack: self.paren_stack.clone(),
            pending_control: self.pending_control,
            brace_stack: self.brace_stack.clone(),
            object_brace_allowed: self.object_brace_allowed,
            case_label: self.case_label,
        }
    }

    pub(super) fn rest(&self) -> &'a str {
        self.rest
    }

    pub(super) fn previous(&self) -> Option<char> {
        self.previous
    }

    #[cfg(test)]
    pub(super) fn block_comment(&self) -> bool {
        self.block_comment
    }

    pub(super) fn brace_stack(&self) -> &[bool] {
        &self.brace_stack
    }

    /// Advances past an identifier whose text a caller already emitted (the implicit-receiver
    /// fold). Only the line-local position changes: the open block-comment state and the brace
    /// nesting survive, so a `}` on a later line still knows what it closes.
    pub(super) fn advance_after_identifier(&mut self, len: usize, last: Option<char>) {
        self.rest = &self.rest[len..];
        self.previous = last;
        self.regex_allowed = false;
        self.object_brace_allowed = false;
    }

    /// Returns the next lexical token and advances past it. `None` means the entire line has
    /// been consumed, not that an unterminated block comment has ended: `block_comment()` keeps
    /// that state for the next line.
    pub(super) fn next(&mut self) -> Option<Token<'a>> {
        if self.rest.is_empty() {
            return None;
        }
        if self.block_comment || self.rest.starts_with("/*") {
            let start = if self.block_comment { 0 } else { 2 };
            let end = self.rest[start..].find("*/");
            self.block_comment = end.is_none();
            let len = end.map_or(self.rest.len(), |index| start + index + 2);
            return Some(Token::BlockComment(self.take(len)));
        }
        if self.rest.starts_with("//") {
            let len = self.rest.len();
            return Some(Token::LineComment(self.take(len)));
        }

        let ch = self.rest.chars().next()?;
        let previous = self.previous;
        if is_identifier_char(ch) {
            let len = identifier_prefix(self.rest).len();
            let text = self.rest;
            let (word, rest) = text.split_at(len);
            self.rest = rest;
            self.previous = word.chars().last().or(Some(ch));
            self.regex_allowed = previous != Some('.') && is_regex_prefix_keyword(word);
            self.object_brace_allowed =
                previous != Some('.') && is_object_prefix_keyword(word);
            if matches!(word, "case" | "default") && previous != Some('.') {
                self.case_label = true;
            }
            if word == "function" && previous != Some('.') {
                self.function_paren_depth = Some(0);
            }
            if previous != Some('.') {
                if is_control_keyword(word) {
                    self.pending_control = true;
                } else if !(word == "each" && self.pending_control) {
                    self.pending_control = false;
                }
            } else {
                self.pending_control = false;
            }
            return Some(Token::Identifier(word));
        }
        if let Some(after) = self.rest.strip_prefix("\u{a7}\u{a7}") {
            let tail = if after.starts_with("self")
                && !after[4..].chars().next().is_some_and(is_identifier_char)
            {
                Some(4)
            } else if let Some(rest) = after.strip_prefix("outer#") {
                let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
                (digits > 0).then_some(6 + digits)
            } else if let Some(rest) = after.strip_prefix("method#") {
                let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
                (digits > 0).then_some(7 + digits)
            } else if let Some(rest) = after.strip_prefix("method(") {
                let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
                (digits > 0 && rest.as_bytes().get(digits) == Some(&b')')).then_some(7 + digits + 1)
            } else {
                None
            };
            if let Some(tail_len) = tail {
                let len = "\u{a7}\u{a7}".len() + tail_len;
                self.previous = self.rest[..len].chars().last();
                self.regex_allowed = false;
                self.object_brace_allowed = false;
                self.pending_control = false;
                return Some(Token::Quoted(self.take(len)));
            }
        }
        if matches!(ch, '\'' | '"' | '§') {
            let mut escaped = false;
            let len = self
                .rest
                .char_indices()
                .skip(1)
                .find_map(|(index, c)| {
                    let end = !escaped && c == ch;
                    escaped = !escaped && c == '\\';
                    end.then_some(index + c.len_utf8())
                })
                .unwrap_or(self.rest.len());
            self.previous = Some(ch);
            self.regex_allowed = false;
            self.object_brace_allowed = false;
            self.pending_control = false;
            return Some(Token::Quoted(self.take(len)));
        }
        if ch.is_whitespace() {
            let len = self
                .rest
                .find(|c: char| !c.is_whitespace())
                .unwrap_or(self.rest.len());
            return Some(Token::Whitespace(self.take(len)));
        }
        if self.rest.starts_with("...") {
            self.previous = Some('…');
            self.regex_allowed = true;
            self.object_brace_allowed = true;
            self.pending_control = false;
            self.rest = &self.rest[3..];
            return Some(Token::DotDotDot);
        }
        if ch == '/' && self.regex_allowed {
            if let Some(len) = scan_regex_literal(self.rest) {
                self.previous = Some('/');
                self.regex_allowed = false;
                self.object_brace_allowed = false;
                self.pending_control = false;
                return Some(Token::Regex(self.take(len)));
            }
        }
        self.rest = &self.rest[ch.len_utf8()..];
        self.previous = Some(ch);
        let function_body = ch == '{' && self.function_paren_depth == Some(0);
        if ch == '{' {
            // Only a `{` in expression position opens an object literal. A statement or
            // function block ends a statement, so its `}` may be followed by a regex literal.
            let is_object = !function_body && self.object_brace_allowed;
            self.brace_stack.push(is_object);
            self.regex_allowed = true;
            self.object_brace_allowed = false;
        } else if ch == '}' {
            let closed_object = self.brace_stack.pop().unwrap_or(false);
            self.regex_allowed = !closed_object;
            self.object_brace_allowed = false;
            self.pending_control = false;
        } else {
            self.regex_allowed = !matches!(ch, ')' | ']' | '.')
                && !(matches!(ch, '+' | '-') && previous == Some(ch));
            self.object_brace_allowed = matches!(
                ch,
                '(' | '['
                    | ','
                    | '='
                    | ':'
                    | '?'
                    | '+'
                    | '-'
                    | '*'
                    | '/'
                    | '%'
                    | '&'
                    | '|'
                    | '^'
                    | '!'
                    | '~'
                    | '<'
                    | '>'
            ) && !(matches!(ch, '+' | '-') && previous == Some(ch));
            if ch == '(' {
                let control = self.pending_control;
                self.pending_control = false;
                self.paren_stack.push(control);
            } else if ch == ')' {
                let control = self.paren_stack.pop().unwrap_or(false);
                self.regex_allowed = control;
                self.pending_control = false;
            } else {
                self.pending_control = false;
            }
            if ch == ':' && self.case_label {
                // `case 1: { ... }` opens a statement block, not an object literal.
                self.object_brace_allowed = false;
                self.case_label = false;
            } else if ch == ';' {
                self.case_label = false;
            }
        }
        match ch {
            '(' if self.function_paren_depth.is_some() => {
                self.function_paren_depth = self.function_paren_depth.map(|depth| depth + 1);
            }
            ')' if self.function_paren_depth.is_some() => {
                self.function_paren_depth = self
                    .function_paren_depth
                    .map(|depth| depth.saturating_sub(1));
            }
            '{' if function_body => self.function_paren_depth = None,
            ';' => self.function_paren_depth = None,
            _ => {}
        }
        if function_body {
            return Some(Token::FunctionBody);
        }
        Some(match ch {
            '(' | '[' | '{' => Token::Open(ch),
            ')' | ']' | '}' => Token::Close(ch),
            ',' => Token::Comma,
            _ => Token::Symbol(ch),
        })
    }

    fn take(&mut self, len: usize) -> &'a str {
        let text = self.rest;
        let (token, rest) = text.split_at(len);
        self.rest = rest;
        token
    }

    /// Advances past ordinary leading whitespace and block comments without consuming the first
    /// code token. An unterminated block comment consumes the rest of the line.
    pub(super) fn skip_trivia(&mut self) {
        loop {
            let mut lookahead = self.clone();
            match lookahead.next() {
                Some(Token::Whitespace(_) | Token::BlockComment(_)) => *self = lookahead,
                _ => return,
            }
        }
    }
}

/// Scans the quoted parameter declarations of a rendered method header. The closing quote is
/// recognized through backslash escapes; embedded QName strings therefore cannot turn an
/// escaped quote into a spurious declaration.
pub(super) fn quoted_parameter_names(signature: &str) -> impl Iterator<Item = &str> {
    let mut rest = signature;
    std::iter::from_fn(move || {
        while let Some(open) = rest.find('"') {
            let after_open = &rest[open + 1..];
            let mut escaped = false;
            let mut close = None;
            for (index, ch) in after_open.char_indices() {
                let end = !escaped && ch == '"';
                escaped = !escaped && ch == '\\';
                if end {
                    close = Some(index);
                    break;
                }
            }
            let end = close?;
            let name = &after_open[..end];
            let after_close = &after_open[end + 1..];
            rest = after_close;
            if after_close.trim_start().starts_with(':') && is_plain_identifier(name) {
                return Some(name);
            }
        }
        None
    })
}

fn is_plain_identifier(text: &str) -> bool {
    !text.is_empty() && text.chars().all(is_identifier_char)
}

fn is_control_keyword(word: &str) -> bool {
    matches!(word, "if" | "while" | "for" | "with" | "switch" | "catch")
}

fn is_regex_prefix_keyword(word: &str) -> bool {
    matches!(
        word,
        "return"
            | "throw"
            | "case"
            | "typeof"
            | "void"
            | "delete"
            | "in"
            | "instanceof"
            | "new"
            | "else"
            | "do"
    )
}

/// The subset of [`is_regex_prefix_keyword`] after which an expression starts, so a `{` opens an
/// object literal. `else` and `do` are excluded: their `{` opens a statement block.
fn is_object_prefix_keyword(word: &str) -> bool {
    matches!(
        word,
        "return" | "throw" | "case" | "typeof" | "void" | "delete" | "in" | "instanceof" | "new"
    )
}

fn scan_regex_literal(text: &str) -> Option<usize> {
    debug_assert!(text.starts_with('/'));
    let mut in_class = false;
    let mut escaped = false;
    let mut close_end = None;
    for (index, ch) in text.char_indices().skip(1) {
        if matches!(ch, '\n' | '\r') {
            return None;
        }
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '[' if !in_class => in_class = true,
            ']' if in_class => in_class = false,
            '/' if !in_class => {
                close_end = Some(index + 1);
                break;
            }
            _ => {}
        }
    }
    let end = close_end?;
    let flags_len = text[end..]
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(text.len() - end);
    Some(end + flags_len)
}

#[cfg(test)]
mod tests {
    use super::{quoted_parameter_names, Cursor, Token};

    #[test]
    fn escaped_quotes_do_not_start_or_end_signature_parameters() {
        let signature =
            r#"("a": String, "not\\\"a\\\"param: \"fake\": String, \"fake2\": int", "real": int)"#;
        assert_eq!(
            quoted_parameter_names(signature).collect::<Vec<_>>(),
            ["a", "real"]
        );
        let signature = r#"("ok": String, "unterminated\\": int"#;
        assert_eq!(
            quoted_parameter_names(signature).collect::<Vec<_>>(),
            ["ok"]
        );
    }

    #[test]
    fn cursor_preserves_literal_escapes_comments_and_punctuation() {
        let text = r#"var quote = "a\\\"//b/*c", obj = {x: [1, 2]}; // var no:int"#;
        let mut cursor = Cursor::new(text);
        let mut tokens = Vec::new();
        while let Some(token) = cursor.next() {
            tokens.push(token);
        }
        assert!(tokens.contains(&Token::Quoted(r#""a\\\"//b/*c""#)));
        assert!(tokens.contains(&Token::Open('{')));
        assert!(tokens.contains(&Token::Open('[')));
        assert_eq!(tokens.last(), Some(&Token::LineComment("// var no:int")));
        assert!(!cursor.block_comment());

        let mut cursor = Cursor::new("/* open");
        assert_eq!(cursor.next(), Some(Token::BlockComment("/* open")));
        assert!(cursor.block_comment());
        cursor = Cursor::continuing("closed */ value", cursor.block_comment());
        assert_eq!(cursor.next(), Some(Token::BlockComment("closed */")));
        assert_eq!(cursor.next(), Some(Token::Whitespace(" ")));
        assert_eq!(cursor.next(), Some(Token::Identifier("value")));
    }

    #[test]
    fn default_object_braces_are_not_function_bodies() {
        let text = "var f = function(a:Object = {value: g(1)}):void { return a; };";
        let tokens: Vec<_> = std::iter::from_fn({
            let mut cursor = Cursor::new(text);
            move || cursor.next()
        })
        .collect();
        assert_eq!(
            tokens
                .iter()
                .filter(|token| **token == Token::FunctionBody)
                .count(),
            1
        );
        assert!(tokens.contains(&Token::Open('{')));

        let mut cursor = Cursor::new("var f = function():void {");
        while !matches!(cursor.next(), Some(Token::FunctionBody) | None) {}
        assert_eq!(cursor.next(), None);
    }

    #[test]
    fn regex_literals_keep_escapes_classes_quotes_braces_and_comment_markers_opaque() {
        fn tokenize(text: &str) -> (Vec<Token<'_>>, bool) {
            let mut cursor = Cursor::new(text);
            let mut tokens = Vec::new();
            while let Some(token) = cursor.next() {
                tokens.push(token);
            }
            (tokens, cursor.block_comment())
        }

        let (tokens, in_comment) =
            tokenize(r#"var r = /a\/\*b\/\/c"d'e[a/b][/*][//][\]/]{1,2}\\/gi; var x = 1;"#);
        assert!(!in_comment);
        assert!(
            tokens.contains(&Token::Regex(
                r#"/a\/\*b\/\/c"d'e[a/b][/*][//][\]/]{1,2}\\/gi"#
            )),
            "{tokens:?}"
        );
        assert!(!tokens.iter().any(|t| matches!(
            t,
            Token::BlockComment(_) | Token::LineComment(_) | Token::Quoted(_) | Token::Open('{') | Token::Close('}')
        )));
        assert!(tokens.contains(&Token::Identifier("x")));

        for kw in [
            "return",
            "throw",
            "case",
            "typeof",
            "void",
            "delete",
            "in",
            "instanceof",
            "new",
            "else",
            "do",
        ] {
            let line = format!("{kw} /[a/b]{{1}}/*/.test(s);");
            let (tokens, in_comment) = tokenize(&line);
            assert!(!in_comment, "{kw}: {tokens:?}");
            assert!(
                tokens.contains(&Token::Regex("/[a/b]{1}/")),
                "{kw}: {tokens:?}"
            );
            let line_with_flags = format!("{kw} /a\\/b/ms;");
            let (tokens, _) = tokenize(&line_with_flags);
            assert!(
                tokens.contains(&Token::Regex(r"/a\/b/ms")),
                "{kw}: {tokens:?}"
            );
        }

        // Member named like a keyword is a property access, so `/` after it is division.
        let (tokens, _) = tokenize("obj.return / 2 / 3;");
        assert!(
            !tokens.iter().any(|t| matches!(t, Token::Regex(_))),
            "{tokens:?}"
        );
        assert_eq!(
            tokens.iter().filter(|t| **t == Token::Symbol('/')).count(),
            2
        );
    }

    #[test]
    fn division_keeps_symbol_slash_and_following_block_comments() {
        for (line, expected_slashes, expect_comment) in [
            ("a / b", 1, false),
            ("x / 2 /* c */", 1, true),
            ("(a + b) / c / d", 2, false),
            ("arr[0] / 2 / 3", 2, false),
            (r#""s" / 2 / 3"#, 2, false),
            ("§id§ / 2 / 3", 2, false),
            ("a++ / b / c", 2, false),
        ] {
            let mut cursor = Cursor::new(line);
            let mut tokens = Vec::new();
            while let Some(token) = cursor.next() {
                tokens.push(token);
            }
            assert!(
                !tokens.iter().any(|t| matches!(t, Token::Regex(_))),
                "{line}: {tokens:?}"
            );
            assert_eq!(
                tokens.iter().filter(|t| **t == Token::Symbol('/')).count(),
                expected_slashes,
                "{line}: {tokens:?}"
            );
            assert_eq!(
                tokens.iter().any(|t| matches!(t, Token::BlockComment("/* c */"))),
                expect_comment,
                "{line}: {tokens:?}"
            );
        }
    }

    #[test]
    fn brace_after_an_object_literal_starts_division_not_a_regex() {
        fn tokenize(text: &str) -> Vec<Token<'_>> {
            let mut cursor = Cursor::new(text);
            let mut tokens = Vec::new();
            while let Some(token) = cursor.next() {
                tokens.push(token);
            }
            tokens
        }

        // The `}` closes an object literal, so `/ x,"/ this.y"` is a division followed by a
        // quoted string, not a regex literal that swallows the string's opening quote.
        let tokens = tokenize(r#"return [{} / x,"/ this.y"];"#);
        assert!(
            !tokens.iter().any(|t| matches!(t, Token::Regex(_))),
            "{tokens:?}"
        );
        assert!(tokens.contains(&Token::Symbol('/')), "{tokens:?}");
        assert!(
            tokens.contains(&Token::Quoted("\"/ this.y\"")),
            "{tokens:?}"
        );

        // A `}` that closes a statement block still starts a regex literal.
        let tokens = tokenize("if (a) {} /x/.test(s);");
        assert!(
            tokens.contains(&Token::Regex("/x/")),
            "{tokens:?}"
        );

        // `case 1: {` opens a statement block, not an object literal, so the `}` that closes
        // it still starts a regex literal.
        let tokens = tokenize("case 1: { break; } /x/.test(s);");
        assert!(
            tokens.contains(&Token::Regex("/x/")),
            "{tokens:?}"
        );

        // A nested object literal keeps its own depth: the inner `}` is a value end.
        let tokens = tokenize("f({a: {b: 1} / 2});");
        assert!(
            tokens.contains(&Token::Symbol('/')),
            "{tokens:?}"
        );

        // `default:` labels a statement block exactly as `case ...:` does, so its `}` must
        // still start a regex literal.
        let tokens = tokenize("default: { break; } /x/.test(s);");
        assert!(
            tokens.contains(&Token::Regex("/x/")),
            "{tokens:?}"
        );

        // Both slashes after an object literal are divisions, so neither can swallow the
        // operand that follows.
        let tokens = tokenize("return [{} / x / y];");
        assert!(
            !tokens.iter().any(|t| matches!(t, Token::Regex(_))),
            "{tokens:?}"
        );
        assert_eq!(
            tokens.iter().filter(|t| **t == Token::Symbol('/')).count(),
            2,
            "{tokens:?}"
        );
    }

    #[test]
    fn dot_dot_dot_does_not_mark_following_identifier_as_member_access() {
        let mut cursor = Cursor::new("... local0");
        assert_eq!(cursor.next(), Some(Token::DotDotDot));
        assert_ne!(cursor.previous(), Some('.'));
        assert_eq!(cursor.next(), Some(Token::Whitespace(" ")));
        assert_ne!(cursor.previous(), Some('.'));
        assert_eq!(cursor.next(), Some(Token::Identifier("local0")));

        let mut cursor = Cursor::new("f(... this.x)");
        while let Some(token) = cursor.next() {
            if token == Token::DotDotDot {
                assert_ne!(cursor.previous(), Some('.'));
                break;
            }
        }
        assert_eq!(cursor.next(), Some(Token::Whitespace(" ")));
        assert_ne!(cursor.previous(), Some('.'));
        assert_eq!(cursor.next(), Some(Token::Identifier("this")));
    }

    #[test]
    fn control_header_close_parenthesis_allows_regex_but_calls_and_groups_do_not() {
        fn tokenize(text: &str) -> Vec<Token<'_>> {
            let mut cursor = Cursor::new(text);
            let mut tokens = Vec::new();
            while let Some(token) = cursor.next() {
                tokens.push(token);
            }
            tokens
        }
        for line in [
            "if (a) /re/.test(s);",
            "if ((a || b)) /re/.test(s);",
            "while (a && f(b)) /re/.test(s);",
            "for (i = 0; i < n; i++) /re/.test(s);",
            "with (obj) /re/.test(s);",
            "switch (x) /re/.test(s);",
            "try {} catch (e) /re/.test(s);",
        ] {
            let tokens = tokenize(line);
            assert!(
                tokens.contains(&Token::Regex("/re/")),
                "{line}: {tokens:?}"
            );
        }
        for line in [
            "f(a) / x / 2;",
            "(a + b) / c / d;",
            "obj.f(a) / 2 / 3;",
            "if (f(a) / x / 2) y();",
            "x = (a) / b / c;",
        ] {
            let tokens = tokenize(line);
            assert!(
                !tokens.iter().any(|t| matches!(t, Token::Regex(_))),
                "{line}: {tokens:?}"
            );
            let mut cursor = Cursor::new(line);
            let slashes = std::iter::from_fn(|| cursor.next())
                .filter(|t| *t == Token::Symbol('/'))
                .count();
            assert!(slashes >= 2, "{line}: {tokens:?}");
        }
    }

    #[test]
    fn recursive_placeholders_lex_as_atomic_quoted_tokens() {
        for placeholder in ["§§self", "§§outer#1", "§§outer#12", "§§method#0", "§§method(3)"] {
            let line = format!("return {placeholder}(x) / 2;");
            let mut cursor = Cursor::new(&line);
            let mut tokens = Vec::new();
            while let Some(token) = cursor.next() {
                tokens.push(token);
            }
            assert!(
                tokens.contains(&Token::Quoted(placeholder)),
                "{placeholder}: {tokens:?}"
            );
            assert!(
                !tokens
                    .iter()
                    .any(|t| matches!(t, Token::Identifier("self" | "outer" | "method"))),
                "placeholder was split into an identifier: {tokens:?}"
            );
            assert!(
                !tokens.iter().any(|t| matches!(t, Token::Regex(_))),
                "slash after placeholder should stay division: {tokens:?}"
            );
        }
    }
}
