//! Display and structure normalization: which rendered differences do not change program
//! behaviour.
//!
//! Every heuristic here answers one question for a single rendered line or declaration:
//! would this difference survive a re-compile of the same source? The implicit `this`
//! receiver, standalone `++`/`--` spellings, exact numeric default equivalence, instance slot
//! renumbering, and compiler position metadata are all rebuild noise; everything else is
//! semantic. The predicates and the canonical forms are pure and symmetric, so a swapped pair
//! normalizes the same way. This is the AS3 counterpart of `pcode_norm`, which normalizes the
//! p-code views.

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::diff::lex::{
    identifier_prefix, is_identifier_start, quoted_parameter_names, Cursor, CursorState, Token,
};

/// Whether a one-sided-matched structure pair is layout noise: compiler position metadata
/// drift, an instance slot id that merely moved with the declaration order, or the same
/// exact integer default spelled in another number domain.
pub(super) fn is_non_semantic_structure_change(
    key: &str,
    old: &str,
    new: &str,
    a: Option<&PackEntry>,
    b: Option<&PackEntry>,
) -> bool {
    if key.ends_with(" metadata") {
        let semantic = |pack: Option<&PackEntry>| {
            pack.and_then(|pack| pack.structure_drift_key.get(key))
                .cloned()
                .unwrap_or_default()
        };
        // A one-sided entry never reaches here (`old.zip(new)` is required), so both packs
        // carry the same field. Equal semantic halves mean only position markers moved.
        if semantic(a) == semantic(b) {
            return true;
        }
    }
    let is_instance_slot = a.is_some_and(|pack| pack.instance_slot_keys.contains(key))
        && b.is_some_and(|pack| pack.instance_slot_keys.contains(key));
    if is_instance_slot && is_slot_renumber_only(old, new) {
        return true;
    }
    is_numeric_default_equiv(old, new, is_instance_slot)
}

/// Two rendered slot/const diagnostics whose initializer is the same integer value written
/// in two number domains (`double(<bits>)` vs `Integer(...)`/`UInteger(...)`), with an
/// identical declared type. A non-integral, negative zero, NaN, or inexact `double` never
/// matches, so a real default change still surfaces. `allow_slot_renumber` lets an instance
/// field whose automatic id moved in the same edit still fold; a missing id on either side,
/// or a static/script slot (where the id is part of the layout contract), never does.
pub(super) fn is_numeric_default_equiv(old: &str, new: &str, allow_slot_renumber: bool) -> bool {
    let (Some((old_prefix, old_value)), Some((new_prefix, new_value))) =
        (old.rsplit_once(" = "), new.rsplit_once(" = "))
    else {
        return false;
    };
    if old_prefix != new_prefix {
        return false;
    }
    let (old_token, old_slot) = split_slot_suffix(old_value);
    let (new_token, new_slot) = split_slot_suffix(new_value);
    if old_slot != new_slot {
        let both_carry_ids = old_slot.is_some() && new_slot.is_some();
        if !(allow_slot_renumber && both_carry_ids) {
            return false;
        }
    }
    match (integer_value(old_token), integer_value(new_token)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

pub(super) fn split_slot_suffix(value: &str) -> (&str, Option<&str>) {
    match value.rsplit_once(" [slot ") {
        Some((head, tail))
            if tail.strip_suffix(']').is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            }) =>
        {
            (head, Some(tail))
        }
        _ => (value, None),
    }
}

/// The exact integer a rendered default token denotes, when it denotes one: integer-pool
/// literals directly, and finite integral `double` bit patterns that round-trip through f64.
pub(super) fn integer_value(token: &str) -> Option<i128> {
    if let Some(inner) = token
        .strip_prefix("Integer(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        return inner.parse::<i64>().ok().map(i128::from);
    }
    if let Some(inner) = token
        .strip_prefix("UInteger(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        return inner.parse::<u64>().ok().map(i128::from);
    }
    let inner = token.strip_prefix("double(")?.strip_suffix(')')?;
    let bits = u64::from_str_radix(inner, 16).ok()?;
    let value = f64::from_bits(bits);
    if !value.is_finite() || value.fract() != 0.0 || (value == 0.0 && value.is_sign_negative()) {
        return None;
    }
    if value < i64::MIN as f64 || value > i64::MAX as f64 {
        return None;
    }
    let exact = value as i128;
    ((exact as f64) == value).then_some(exact)
}

/// Two rendered slot diagnostics that differ only by their trailing ` [slot N]` id: the
/// surrounding type/default text is identical and both sides carry an id, but the ids
/// differ. A missing id (one side has no `[slot ...]` suffix) is a real layout difference.
pub(super) fn is_slot_renumber_only(old: &str, new: &str) -> bool {
    let (old_prefix, Some(old_id)) = split_slot_suffix(old) else {
        return false;
    };
    let (new_prefix, Some(new_id)) = split_slot_suffix(new) else {
        return false;
    };
    old_prefix == new_prefix && old_id != new_id
}

pub(super) fn equivalent(
    a: &Unit<'_>,
    b: &Unit<'_>,
    ast_healthy: bool,
    normalized: Option<bool>,
) -> bool {
    if normalized == Some(false) || (normalized.is_none() && a.code.normalized == b.code.normalized)
    {
        return true;
    }
    if !ast_healthy {
        return false;
    }
    let a_cmp = a.compare_source();
    let b_cmp = b.compare_source();
    if a_cmp != b_cmp
        && !as_lines_eq_with_options(
            a.signature,
            b.signature,
            a_cmp,
            b_cmp,
            a.implicit_shadowed(),
            b.implicit_shadowed(),
            a.allow_this_fold && b.allow_this_fold,
        )
    {
        return false;
    }
    structural_eq(&a.code.normalized, &b.code.normalized)
}

/// Parses the trailing `[flags XX]` hex byte from a rendered method signature, if present.
fn signature_method_flags(signature: &str) -> u8 {
    let Some(rest) = signature.rsplit_once("[flags ").map(|(_, tail)| tail) else {
        return 0;
    };
    let Some(hex) = rest.strip_suffix(']') else {
        return 0;
    };
    u8::from_str_radix(hex.trim(), 16).unwrap_or(0)
}

/// The scope marker for an implicit binding that shadows only inside one function body: the
/// root method is scope 0, and nested function literals receive consecutive scopes in printed
/// `Token::FunctionBody` order. The set passed around through `AstBody::implicit_shadowed` is
/// a flat `BTreeSet<String>`, so scoped entries carry their scope id behind control characters
/// that cannot occur in an ActionScript identifier.
const SCOPED_SHADOW_MARKER: char = '\u{3}';
const SCOPED_SHADOW_SEPARATOR: char = '\u{4}';

pub(in crate::diff) fn scoped_shadow_entry(scope: usize, name: &str) -> String {
    format!("{SCOPED_SHADOW_MARKER}{scope}{SCOPED_SHADOW_SEPARATOR}{name}")
}

fn split_scoped_shadow_entry(entry: &str) -> Option<(usize, &str)> {
    let rest = entry.strip_prefix(SCOPED_SHADOW_MARKER)?;
    let (scope, name) = rest.split_once(SCOPED_SHADOW_SEPARATOR)?;
    Some((scope.parse().ok()?, name))
}

/// Identifiers a method body declares locally: every quoted parameter name of the rendered
/// signature (`("a": QName(...), "state": QName(...))`), implicit `arguments`/`rest` bindings
/// implied by method flags, `var`/`const` bindings (including the second and later declarators
/// of `var a, b`), typed and untyped `catch` bindings, and the parameters of nested `function`
/// literals.
pub(super) fn declared_identifiers(signature: &str, lines: &[String]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    // Parameter names are every `"<ident>":` in the signature (after the first one, the
    // following parameters are preceded by `, ` rather than `(`, so the scan is quote-based).
    names.extend(quoted_parameter_names(signature).map(str::to_owned));
    let flags = signature_method_flags(signature);
    if flags & crate::abc::method_flags::NEED_ARGUMENTS != 0 {
        names.insert(scoped_shadow_entry(0, "arguments"));
    }
    if flags & crate::abc::method_flags::NEED_REST != 0 {
        names.insert(scoped_shadow_entry(0, "rest"));
    }
    let mut state = CursorState::line_start();
    for line in lines {
        scan_declarations(line, &mut state, &mut names);
    }
    names
}

/// Adds the local bindings one rendered line introduces. Only keywords at a token boundary
/// count, so `myvar(...)` and a `var` inside a string are not declarations. Lexical state is
/// carried across lines, so a declaration inside a `/* ... */` span is not counted.
fn scan_declarations(line: &str, state: &mut CursorState, names: &mut BTreeSet<String>) {
    let mut cursor = Cursor::continuing_with_state(line, std::mem::take(state));
    while let Some(token) = cursor.next() {
        match token {
            Token::Identifier("var" | "const") if cursor.previous() != Some('.') => {
                collect_declarators(&mut cursor, names)
            }
            Token::Identifier("catch") if cursor.previous() != Some('.') => {
                collect_catch_binding(&mut cursor, names)
            }
            Token::Identifier("function") if cursor.previous() != Some('.') => {
                collect_function_params(&mut cursor, names)
            }
            _ => {}
        }
    }
    *state = cursor.state();
}

fn peek_after_trivia<'a>(cursor: &Cursor<'a>) -> Cursor<'a> {
    let mut probe = cursor.clone();
    probe.skip_trivia();
    probe
}

/// A declaration starts at a token boundary and with a name character (a digit-led run is
/// not a declared name).
fn is_declaration_start(text: &str) -> bool {
    text.chars().next().is_some_and(is_identifier_start)
}

/// Collects the declarators of a `var`/`const` statement: a name, then an initializer/type up
/// to the next top-level comma. The declaration ends at a top-level `;`, at the `)`/`}` of the
/// construct the declaration sits in (a `for (var i = 0; ...)` header), or at the line end.
fn collect_declarators(cursor: &mut Cursor<'_>, names: &mut BTreeSet<String>) {
    loop {
        let mut probe = peek_after_trivia(cursor);
        let tagged = matches!(probe.rest().chars().next(), Some('\u{2}'));
        if tagged {
            probe.next();
        }
        let Some(Token::Identifier(ident)) = probe.next() else {
            *cursor = probe;
            return;
        };
        if !is_declaration_start(ident) {
            *cursor = probe;
            return;
        }
        *cursor = probe;
        if !tagged {
            names.insert(ident.to_owned());
        }
        skip_initializer(cursor, names);
        if cursor.previous() != Some(',') {
            return;
        }
    }
}

/// Skips a declarator's type and initializer, honouring nested calls, literals, and comments,
/// and stops at a top-level `,` or at the `;`/`)`/`}` that ends the declaration. A `function`
/// literal inside the initializer (the common `var cb = function (state:String) {...}` form)
/// still declares its parameters, so its list is collected while the rest is skipped. Whether
/// an identifier is a keyword is decided by the token stream (a keyword followed by `(` is a
/// declaration head, while a property access after `.` is not), never by the previous character.
fn skip_initializer(cursor: &mut Cursor<'_>, names: &mut BTreeSet<String>) {
    let mut depth = 0usize;
    let mut previous_was_dot = false;
    loop {
        let Some(token) = cursor.next() else {
            return;
        };
        match token {
            Token::Identifier("function") if !previous_was_dot => {
                collect_function_params(cursor, names);
                previous_was_dot = false;
            }
            Token::FunctionBody | Token::Open('(' | '[' | '{') => {
                depth += 1;
                previous_was_dot = false;
            }
            Token::Close(')' | ']' | '}') => {
                let Some(next) = depth.checked_sub(1) else {
                    return;
                };
                depth = next;
                previous_was_dot = false;
            }
            Token::Comma | Token::Symbol(';') if depth == 0 => return,
            Token::LineComment(_) => return,
            Token::Symbol('.') => previous_was_dot = true,
            Token::Whitespace(_) | Token::BlockComment(_) => {}
            _ => previous_was_dot = false,
        }
    }
}

/// Collects the binding of a `catch (` clause: typed AS3 `catch (e:Type)` and untyped AS2
/// `catch (e) {` / `catch (e)` at end-of-line both declare `e` (a call like `catch(e);` does
/// not).
fn collect_catch_binding(cursor: &mut Cursor<'_>, names: &mut BTreeSet<String>) {
    let mut probe = peek_after_trivia(cursor);
    if !matches!(probe.next(), Some(Token::Open('('))) {
        return;
    }
    probe.skip_trivia();
    let Some(Token::Identifier(binding)) = probe.next() else {
        return;
    };
    if is_declaration_start(binding) {
        let mut after = peek_after_trivia(&probe);
        match after.next() {
            Some(Token::Symbol(':')) => {
                names.insert(binding.to_owned());
            }
            Some(Token::Close(')')) => {
                let mut after_close = peek_after_trivia(&after);
                if matches!(
                    after_close.next(),
                    Some(Token::Open('{')) | Some(Token::LineComment(_)) | None
                ) {
                    names.insert(binding.to_owned());
                }
            }
            _ => {}
        }
        *cursor = probe;
    }
}

/// Collects a nested `function` literal's declared name and parameter names. The header is
/// parsed as a small token state machine: an optional `get`/`set` accessor keyword, an optional
/// identifier or quoted/escaped name, then the parenthesized parameter list. `get`/`set` is
/// only an accessor keyword when a name or `(` follows it; `function get(...)` keeps `get` as
/// the function name.
fn collect_function_params(cursor: &mut Cursor<'_>, names: &mut BTreeSet<String>) {
    let mut probe = peek_after_trivia(cursor);
    let tagged = matches!(probe.rest().chars().next(), Some('\u{2}'));
    if tagged {
        probe.next();
        probe.skip_trivia();
    }
    let first = probe.clone();
    let Some(token) = first_token_after_trivia(&first) else {
        return;
    };
    match token {
        NameToken::Identifier(word) if matches!(word, "get" | "set") => {
            let mut after_keyword = first.clone();
            after_keyword.next();
            let mut look = peek_after_trivia(&after_keyword);
            let next = look.next();
            match next {
                Some(Token::Open('(')) => {
                    // `function get(...)`: the accessor keyword is the function name.
                    if !tagged {
                        names.insert(word.to_owned());
                    }
                    *cursor = after_keyword;
                }
                Some(Token::Identifier(_)) | Some(Token::Quoted(_)) => {
                    // Accessor header: `function get foo(...)`.
                    let mut header = after_keyword.clone();
                    header.skip_trivia();
                    let mut name_probe = header;
                    if let Some(Token::Identifier(ident)) = name_probe.next() {
                        if is_declaration_start(ident) && !tagged {
                            names.insert(ident.to_owned());
                        }
                        *cursor = name_probe;
                    } else if let Some(Token::Quoted(text)) = name_probe.next() {
                        if let Some(name) = quoted_identifier_name(text) {
                            if !tagged {
                                names.insert(name);
                            }
                        }
                        *cursor = name_probe;
                    } else {
                        *cursor = after_keyword;
                    }
                }
                _ => {
                    *cursor = after_keyword;
                }
            }
        }
        NameToken::Identifier(word) => {
            if is_declaration_start(word) && !tagged {
                names.insert(word.to_owned());
            }
            probe.next();
            *cursor = probe;
        }
        NameToken::Quoted(text) => {
            if let Some(name) = quoted_identifier_name(text) {
                if !tagged {
                    names.insert(name);
                }
            }
            probe.next();
            *cursor = probe;
        }
        NameToken::Other => {}
    }
    let mut open = peek_after_trivia(cursor);
    if matches!(open.next(), Some(Token::Open('('))) {
        *cursor = open;
        collect_parameter_list(cursor, names);
    }
}

enum NameToken<'a> {
    Identifier(&'a str),
    Quoted(&'a str),
    Other,
}

fn first_token_after_trivia<'a>(cursor: &Cursor<'a>) -> Option<NameToken<'a>> {
    let mut probe = cursor.clone();
    probe.skip_trivia();
    Some(match probe.next()? {
        Token::Identifier(word) => NameToken::Identifier(word),
        Token::Quoted(text) => NameToken::Quoted(text),
        _ => NameToken::Other,
    })
}

/// Decodes a quoted or escaped (`§...§`) identifier spelling to its declared name. A plain
/// quoted string (AS2 dynamic function/parameter name) contributes its inner text; `§...§`
/// follows the decompiler's `escape_oidentifier` escapes.
fn quoted_identifier_name(text: &str) -> Option<String> {
    let first = text.chars().next()?;
    let last = text.chars().last()?;
    if text.len() < 2 || first != last || !matches!(first, '"' | '\'' | '\u{a7}') {
        return None;
    }
    let inner = &text[first.len_utf8()..text.len() - first.len_utf8()];
    if first != '\u{a7}' {
        return Some(inner.to_owned());
    }
    let mut out = String::new();
    let mut chars = inner.chars().peekable();
    let mut repeat = 1usize;
    let mut decoded_chars = 0usize;
    while let Some(c) = chars.next() {
        let decoded = if c != '\\' {
            c
        } else {
            match chars.next() {
                None => '\\',
                Some(escaped) => match escaped {
                    'b' => '\u{8}',
                    't' => '\t',
                    'n' => '\n',
                    'f' => '\u{c}',
                    'r' => '\r',
                    '\u{a7}' => '\u{a7}',
                    '\\' => '\\',
                    'x' | 'u' => {
                        let digits: String = chars
                            .by_ref()
                            .take(if escaped == 'x' { 2 } else { 4 })
                            .collect();
                        match u32::from_str_radix(&digits, 16)
                            .ok()
                            .and_then(char::from_u32)
                        {
                            Some(ch) => ch,
                            None => {
                                repeat = 1;
                                continue;
                            }
                        }
                    }
                    '{' => {
                        // `\{n}` sets the repetition count for the next decoded character.
                        let mut count = 0usize;
                        while let Some(digit) = chars.next_if(char::is_ascii_digit) {
                            count = count * 10 + (digit as usize - '0' as usize);
                            if count > QUOTED_IDENTIFIER_MAX_CHARS {
                                return None;
                            }
                        }
                        if count == 0 || chars.next() != Some('}') || chars.peek().is_none() {
                            return None;
                        }
                        repeat = count;
                        continue;
                    }
                    other => other,
                },
            }
        };
        if repeat > QUOTED_IDENTIFIER_MAX_CHARS - decoded_chars {
            return None;
        }
        decoded_chars += repeat;
        for _ in 0..repeat {
            out.push(decoded);
        }
        repeat = 1;
    }
    Some(out)
}

/// Bound the total number of decoded characters across all `\{n}` runs in one identifier.
const QUOTED_IDENTIFIER_MAX_CHARS: usize = 64 * 1024;

/// Walks a parameter list up to its closing parenthesis and records the names that precede a
/// declared type. Nested groups (a default value's call or object literal) are skipped so only
/// depth-one names count; a `...` rest marker marks the following name as a parameter even
/// though the decompiler prints it without a type.
fn collect_parameter_list(cursor: &mut Cursor<'_>, names: &mut BTreeSet<String>) {
    let mut depth = 1usize;
    let mut at_start = true;
    let mut tagged = false;
    while let Some(token) = cursor.next() {
        match token {
            Token::Symbol('\u{2}') if depth == 1 && at_start => {
                tagged = true;
            }
            Token::Identifier(ident) if depth == 1 && at_start && is_declaration_start(ident) => {
                if !tagged {
                    names.insert(ident.to_owned());
                }
                tagged = false;
                at_start = false;
            }
            Token::Quoted(text) if depth == 1 && at_start => {
                if let Some(name) = quoted_identifier_name(text) {
                    if !tagged {
                        names.insert(name);
                    }
                }
                tagged = false;
                at_start = false;
            }
            Token::FunctionBody | Token::Open('(' | '[' | '{') => {
                depth += 1;
                tagged = false;
                at_start = false;
            }
            Token::Close(')' | ']' | '}') => {
                depth = depth.saturating_sub(1);
                tagged = false;
                at_start = false;
                if depth == 0 {
                    return;
                }
            }
            Token::Comma if depth == 1 => {
                tagged = false;
                at_start = true;
            }
            Token::DotDotDot if depth == 1 => {
                tagged = false;
                at_start = true;
            }
            Token::Whitespace(_) | Token::BlockComment(_) => {}
            Token::LineComment(_) => return,
            _ => {
                tagged = false;
                at_start = false;
            }
        }
    }
}

/// Implicit-receiver folding: `this.<member>` becomes `<member>` when the member is not a
/// declared local or parameter (a shadowed name would change meaning). String literals,
/// comments, and `obj.this` are untouched, so the rewrite stays textual, symmetric, and blind
/// to formatting.
///
/// The open block-comment state is carried from line to line. A rendered view is one text
/// block, so a block comment opened on one line and closed on a later one must not be re-read
/// as code in between: its text is documentation, and a `this.` inside it stays as written.
/// Callers fold a whole view with one instance; a single line is just a one-line view.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BraceKind {
    Function,
    With,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WithPending {
    None,
    AwaitParen,
    InParen(usize),
    AwaitBody,
}

pub(super) struct LineStripper<'a> {
    shadowed: &'a BTreeSet<String>,
    allow_this_fold: bool,
    state: CursorState,
    /// Per-function implicit shadowed names keyed by the scope id assigned to each printed
    /// function literal in `Token::FunctionBody` order (root method is scope 0).
    scoped_shadowed: BTreeMap<usize, BTreeSet<String>>,
    /// Active function scopes; index 0 is the root method.
    scope_stack: Vec<usize>,
    /// One entry per open `{` classifying whether it opened a function body, a `with` block,
    /// or another block/literal.
    brace_kinds: Vec<BraceKind>,
    with_pending: WithPending,
    with_brace_depth: usize,
    with_single_stmt: usize,
    single_stmt_paren_depth: usize,
    next_scope: usize,
    /// Whether the last `line` call contained any code token outside comments.
    last_line_has_code: bool,
}

impl<'a> LineStripper<'a> {
    #[cfg(test)]
    pub(super) fn new(shadowed: &'a BTreeSet<String>) -> Self {
        Self::new_with(shadowed, true)
    }

    pub(super) fn new_with(shadowed: &'a BTreeSet<String>, allow_this_fold: bool) -> Self {
        let mut scoped_shadowed: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
        for entry in shadowed {
            if let Some((scope, name)) = split_scoped_shadow_entry(entry) {
                scoped_shadowed
                    .entry(scope)
                    .or_default()
                    .insert(name.to_owned());
            }
        }
        Self {
            shadowed,
            allow_this_fold,
            state: CursorState::line_start(),
            scoped_shadowed,
            scope_stack: vec![0],
            brace_kinds: Vec::new(),
            with_pending: WithPending::None,
            with_brace_depth: 0,
            with_single_stmt: 0,
            single_stmt_paren_depth: 0,
            next_scope: 1,
            last_line_has_code: false,
        }
    }

    fn is_shadowed(&self, ident: &str) -> bool {
        if self.shadowed.contains(ident) {
            return true;
        }
        let current = self.scope_stack.last().copied().unwrap_or(0);
        self.scoped_shadowed
            .get(&current)
            .is_some_and(|names| names.contains(ident))
    }

    fn can_fold_this(&self) -> bool {
        self.allow_this_fold
            && self.scope_stack.len() == 1
            && self.with_brace_depth == 0
            && self.with_single_stmt == 0
    }

    pub(super) fn line(&mut self, line: &str) -> String {
        let mut out = String::with_capacity(line.len());
        let mut cursor = Cursor::continuing_with_state(line, self.state.clone());
        let mut has_code = false;
        loop {
            let previous = cursor.previous();
            let Some(token) = cursor.next() else {
                break;
            };
            let is_trivia = matches!(
                token,
                Token::LineComment(_) | Token::BlockComment(_) | Token::Whitespace(_)
            );
            if !is_trivia {
                match self.with_pending {
                    WithPending::None => {}
                    WithPending::AwaitParen => {
                        self.with_pending = if matches!(token, Token::Open('(')) {
                            WithPending::InParen(1)
                        } else {
                            WithPending::None
                        };
                    }
                    WithPending::InParen(depth) => match token {
                        Token::Open('(') => self.with_pending = WithPending::InParen(depth + 1),
                        Token::Close(')') => {
                            self.with_pending = if depth == 1 {
                                WithPending::AwaitBody
                            } else {
                                WithPending::InParen(depth - 1)
                            };
                        }
                        _ => {}
                    },
                    WithPending::AwaitBody => {
                        self.with_pending = WithPending::None;
                        if matches!(token, Token::Open('{')) {
                            self.brace_kinds.push(BraceKind::With);
                            self.with_brace_depth += 1;
                            has_code = true;
                            out.push('{');
                            continue;
                        }
                        if !matches!(token, Token::FunctionBody) {
                            self.with_single_stmt += 1;
                            self.single_stmt_paren_depth = 0;
                        }
                    }
                }
            }
            match token {
                Token::FunctionBody => {
                    let scope = self.next_scope;
                    self.next_scope += 1;
                    self.scope_stack.push(scope);
                    self.brace_kinds.push(BraceKind::Function);
                    has_code = true;
                    out.push('{');
                }
                Token::Open('{') => {
                    self.brace_kinds.push(BraceKind::Other);
                    has_code = true;
                    out.push('{');
                }
                Token::Close('}') => {
                    match self.brace_kinds.pop() {
                        Some(BraceKind::Function) if self.scope_stack.len() > 1 => {
                            self.scope_stack.pop();
                        }
                        Some(BraceKind::With) => {
                            self.with_brace_depth = self.with_brace_depth.saturating_sub(1);
                        }
                        _ => {}
                    }
                    has_code = true;
                    out.push('}');
                }
                Token::Identifier("with") if previous != Some('.') => {
                    if self.with_pending == WithPending::None {
                        self.with_pending = WithPending::AwaitParen;
                    }
                    has_code = true;
                    out.push_str("with");
                }
                Token::Identifier("this") if previous != Some('.') => {
                    has_code = true;
                    if self.can_fold_this() {
                        let rest = cursor.rest();
                        if let Some(after_dot) = rest.strip_prefix('.') {
                            let ident = identifier_prefix(after_dot);
                            if !ident.is_empty() && !self.is_shadowed(ident) {
                                out.push_str(ident);
                                let len = 1 + ident.len();
                                cursor.advance_after_identifier(len, ident.chars().last());
                                continue;
                            }
                        }
                    }
                    out.push_str("this");
                }
                Token::LineComment(text)
                | Token::BlockComment(text)
                | Token::Whitespace(text) => out.push_str(text),
                Token::Quoted(text) | Token::Regex(text) | Token::Identifier(text) => {
                    has_code = true;
                    out.push_str(text);
                }
                Token::DotDotDot => {
                    has_code = true;
                    out.push_str("...");
                }
                other => {
                    has_code = true;
                    let ch = other.char().expect("non-delimited token has one character");
                    if self.with_single_stmt > 0 {
                        match ch {
                            '(' | '[' => self.single_stmt_paren_depth += 1,
                            ')' | ']' => {
                                self.single_stmt_paren_depth =
                                    self.single_stmt_paren_depth.saturating_sub(1);
                            }
                            ';' if self.single_stmt_paren_depth == 0 => {
                                self.with_single_stmt = 0;
                            }
                            _ => {}
                        }
                    }
                    out.push(ch);
                }
            }
        }
        self.state = cursor.state();
        self.last_line_has_code = has_code;
        out
    }

    /// The stripped line with standalone update spellings canonicalized only when the line
    /// carries real code outside comments. Text wholly inside a multi-line block comment is
    /// documentation and must stay byte-for-byte distinct across versions.
    pub(super) fn canonical_line(&mut self, line: &str) -> String {
        let stripped = self.line(line);
        if self.last_line_has_code {
            canonicalize_update(&stripped)
        } else {
            stripped
        }
    }
}

/// The comparison keys of one rendered view: the implicit receiver folded (when enabled and
/// outside closures/`with` blocks) and every standalone update spelled as its canonical marker.
/// Used only as alignment keys, never as output text.
pub(super) fn canonical_lines_with(
    lines: &[String],
    shadowed: &BTreeSet<String>,
    allow_this_fold: bool,
) -> Vec<String> {
    let mut stripper = LineStripper::new_with(shadowed, allow_this_fold);
    lines
        .iter()
        .map(|line| stripper.canonical_line(line))
        .collect()
}

#[cfg(test)]
pub(super) fn canonical_lines(lines: &[String], shadowed: &BTreeSet<String>) -> Vec<String> {
    canonical_lines_with(lines, shadowed, true)
}

/// Symmetric AST-text equality modulo the implicit receiver (when `allow_this_fold` is enabled,
/// outside closures and `with` blocks). Declared locals/parameters are collected from both
/// signatures and both bodies, so a name that is shadowed anywhere is never stripped.
///
/// Standalone `++x`/`x++`/`--x`/`x--`/`x += 1`/`x = x + 1` statements are canonicalized so
/// their prefix/postfix/compound spellings compare equal **at the same position**. The
/// comparison stays positional: that is what proves the bytecode order is unchanged (a
/// statement moved across a branch is a real difference, not non-semantic noise).
pub(super) fn as_lines_eq_with_options(
    a_signature: &str,
    b_signature: &str,
    a: &[String],
    b: &[String],
    a_implicit_shadowed: Option<&BTreeSet<String>>,
    b_implicit_shadowed: Option<&BTreeSet<String>>,
    allow_this_fold: bool,
) -> bool {
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    let shadowed = shared_shadowed_with_implicit(
        a_signature,
        a,
        b_signature,
        b,
        a_implicit_shadowed,
        b_implicit_shadowed,
    );
    let mut a_stripper = LineStripper::new_with(&shadowed, allow_this_fold);
    let mut b_stripper = LineStripper::new_with(&shadowed, allow_this_fold);
    a.iter().zip(b).all(|(left, right)| {
        a_stripper.canonical_line(left) == b_stripper.canonical_line(right)
    })
}

#[cfg(test)]
pub(super) fn as_lines_eq_ignoring_this(
    a_signature: &str,
    b_signature: &str,
    a: &[String],
    b: &[String],
) -> bool {
    as_lines_eq_with_options(a_signature, b_signature, a, b, None, None, true)
}

/// The shadowed-identifier set two rendered units share: the declared locals/parameters of
/// both signatures and both bodies, plus any AST-provided implicit bindings (such as unnamed
/// `param<N>` parameters). Equivalence and hunk alignment fold the same spellings, so both
/// passes take this set from one computation.
pub(super) fn shared_shadowed_with_implicit(
    a_signature: &str,
    a: &[String],
    b_signature: &str,
    b: &[String],
    a_implicit_shadowed: Option<&BTreeSet<String>>,
    b_implicit_shadowed: Option<&BTreeSet<String>>,
) -> BTreeSet<String> {
    let mut shadowed = declared_identifiers(a_signature, a);
    shadowed.extend(declared_identifiers(b_signature, b));
    if let Some(extra) = a_implicit_shadowed {
        shadowed.extend(extra.iter().cloned());
    }
    if let Some(extra) = b_implicit_shadowed {
        shadowed.extend(extra.iter().cloned());
    }
    shadowed
}

/// Rewrites a standalone update statement on a simple l-value (`x`, `\u{2}local0`, or `this.x`)
/// to a semantics-preserving canonical marker:
/// - `++x;` and `x++;` -> `inc(x)` (always `ToNumber(x) + 1`)
/// - `x += 1;` and `x = x + 1;` -> `add1(x)` (dynamic `+ 1`, kept distinct from `inc(x)` so
///   `"10" + 1 == "101"` never folds with `"10"++ == 11`)
/// - `--x;`, `x--;`, `x -= 1;`, `x = x - 1;` -> `dec(x)` (all always `ToNumber(x) - 1`)
/// Multi-segment member chains (`a.b`, `a.b.c`) are never folded because their receiver/getter
/// evaluation count can differ across spellings.
pub(super) fn canonicalize_update(line: &str) -> String {
    const MARK: char = '\u{1}';
    let indent_len = line.len() - line.trim_start().len();
    let indent = &line[..indent_len];
    let Some(inner) = line.trim_start().strip_suffix(';') else {
        return line.to_owned();
    };
    let inner = inner.trim();
    let marker = |kind: &str, lhs: &str| format!("{indent}{MARK}{kind}({lhs});");
    let inc = |lhs: &str| pure_lvalue(lhs).then(|| marker("inc", lhs));
    let add1 = |lhs: &str| pure_lvalue(lhs).then(|| marker("add1", lhs));
    let dec = |lhs: &str| pure_lvalue(lhs).then(|| marker("dec", lhs));
    if let Some(lhs) = inner.strip_prefix("--").map(str::trim) {
        if let Some(canonical) = dec(lhs) {
            return canonical;
        }
    }
    if let Some(lhs) = inner.strip_suffix("--").map(str::trim) {
        if let Some(canonical) = dec(lhs) {
            return canonical;
        }
    }
    if let Some(lhs) = inner.strip_prefix("++").map(str::trim) {
        if let Some(canonical) = inc(lhs) {
            return canonical;
        }
    }
    if let Some(lhs) = inner.strip_suffix("++").map(str::trim) {
        if let Some(canonical) = inc(lhs) {
            return canonical;
        }
    }
    if let Some(lhs) = inner.strip_suffix("-= 1").map(str::trim) {
        if let Some(canonical) = dec(lhs) {
            return canonical;
        }
    }
    if let Some(lhs) = inner.strip_suffix("+= 1").map(str::trim) {
        if let Some(canonical) = add1(lhs) {
            return canonical;
        }
    }
    if let Some((left, right)) = inner.split_once(" = ") {
        let left = left.trim();
        if !pure_lvalue(left) {
            return line.to_owned();
        }
        let right = right.trim();
        if right.strip_suffix(" - 1").map(str::trim) == Some(left) {
            return marker("dec", left);
        }
        if right.strip_suffix(" + 1").map(str::trim) == Some(left) {
            return marker("add1", left);
        }
    }
    line.to_owned()
}

/// A single identifier (`x`, `\u{2}local0`) or an explicit `this.<ident>` access: the only
/// shapes whose standalone update spellings do not re-evaluate intermediate receivers or getters.
pub(super) fn pure_lvalue(text: &str) -> bool {
    let ident = text
        .strip_prefix("this.")
        .or_else(|| text.strip_prefix('\u{2}'))
        .unwrap_or(text);
    if ident.is_empty() || ident.contains('.') {
        return false;
    }
    let mut chars = ident.chars();
    let starts = chars
        .next()
        .is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | '$'));
    starts && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
}

pub(super) fn structural_eq(a_lines: &[String], b_lines: &[String]) -> bool {
    fn is_non_catch_structural(line: &str) -> bool {
        line.starts_with("scope ")
            || line.starts_with("getscopeobject ")
            || line.starts_with("getouterscope ")
            || line.starts_with("activation ")
            || line.starts_with("referenced method ")
            || line.starts_with("callstatic ")
            || line.starts_with("getslot ")
            || line.starts_with("setslot ")
            || line.starts_with("getglobalslot ")
            || line.starts_with("setglobalslot ")
            || line.starts_with("callmethod ")
            || line.starts_with("ConstantPool ")
            || line.starts_with("Unknown(")
            || line.starts_with("; undecoded bytecode")
            || line.contains("UnknownString(")
            || line.starts_with("Jump invalid-")
            || line.starts_with("If invalid-")
    }

    if !a_lines
        .iter()
        .filter(|l| is_non_catch_structural(l))
        .eq(b_lines.iter().filter(|l| is_non_catch_structural(l)))
    {
        return false;
    }

    /// Observable arithmetic/constant-domain markers that can differ behind identical AS text:
    /// - AVM2 integer (`*_i`) vs Number/dynamic arithmetic ops (`add` vs `add_i`, `subtract`/
    ///   `decrement`/`declocal` vs `*_i`, `increment`/`inclocal` vs `*_i`, `multiply` vs
    ///   `multiply_i`, `divide`, `modulo`, `negate` vs `negate_i`)
    /// - AVM2 decimal NumberContext ops (`*_p`): the packed precision/rounding operand is
    ///   observable, so both the opcode family and its operand value are compared
    /// - Coercion opcodes (`coerce_i`/`b`/`d`/`o`/`u`/`s`, `coerce`): these runtime coercions
    ///   are erased by the decompiler, so only p-code preserves the difference
    /// - Scope/property/call opcodes whose runtime lookup semantics differ while the decompiler
    ///   renders the same source: `findpropstrict` vs `findproperty`, `callproplex` vs
    ///   `callproperty`/`callpropvoid`, `initproperty` vs `setproperty`
    /// - AVM1 `Add` (numeric) vs `Add2` (ECMA dynamic)
    /// - Signed zero (`-0.0` / `-0.0f`) vs positive zero (`0` / `0f`)
    /// - AVM2 `pushstring null` (index 0) vs a string literal: the shared decompiler prints
    ///   both as `""`, so p-code keeps the null sentinel distinguishable
    /// Non-observable coercions like `coerce_a` are deliberately excluded so they still fold.
    fn semantic_op_tokens(lines: &[String]) -> Vec<String> {
        /// `*_p` opcodes carry a packed NumberContext immediate as their first operand.
        fn number_context_token(line: &str) -> Option<String> {
            const OPS: [&str; 11] = [
                "negate_p",
                "increment_p",
                "inclocal_p",
                "decrement_p",
                "declocal_p",
                "add_p",
                "subtract_p",
                "multiply_p",
                "divide_p",
                "modulo_p",
                "convert_m_p",
            ];
            for op in OPS {
                if line == op {
                    return Some(format!("op:{op}:"));
                }
                if let Some(rest) = line
                    .strip_prefix(op)
                    .and_then(|rest| rest.strip_prefix(' '))
                {
                    let context = rest.split(' ').next().unwrap_or("");
                    return Some(format!("op:{op}:{context}"));
                }
            }
            None
        }

        /// A bare lookup feeds the next access of the same multiname on its straight-line
        /// path. `this.x(...)` loads `getlocal this` before the same access, so this receiver
        /// producer is the only instruction the token stream may omit. Expressions or call
        /// arguments may sit between lookup and access (e.g. `x = x - 1`); labels, branches
        /// and exits delimit a different path and stop the search.
        fn receiver_lookup_lines(lines: &[String], i: usize) -> bool {
            let Some(mn) = lines[i]
                .strip_prefix("findpropstrict ")
                .or_else(|| lines[i].strip_prefix("findproperty "))
            else {
                return false;
            };
            const ACCESS_OPS: [&str; 7] = [
                "callproperty",
                "callpropvoid",
                "callproplex",
                "getproperty",
                "setproperty",
                "initproperty",
                "deleteproperty",
            ];
            for line in &lines[i + 1..] {
                if let Some(op) = ACCESS_OPS.iter().find(|op| line.starts_with(*op)) {
                    let Some(rest) = line
                        .strip_prefix(op)
                        .and_then(|rest| rest.strip_prefix(' '))
                    else {
                        return false;
                    };
                    return if matches!(*op, "callproperty" | "callpropvoid" | "callproplex") {
                        rest.strip_prefix(mn)
                            .and_then(|r| r.strip_prefix(' '))
                            .is_some_and(|count| {
                                !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit())
                            })
                    } else {
                        rest == mn
                    };
                }
                if line.ends_with(':')
                    || line.starts_with("catch ")
                    || line == "returnvoid"
                    || line == "returnvalue"
                    || line.starts_with("jump")
                    || line.starts_with("if")
                    || line.starts_with("throw")
                {
                    return false;
                }
            }
            false
        }

        let mut out = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if let Some(token) = number_context_token(line) {
                out.push(token);
                continue;
            }
            if line.starts_with("findpropstrict ") || line.starts_with("findproperty ") {
                if receiver_lookup_lines(lines, i) {
                    continue;
                }
                out.push(format!("receiver-lookup:{line}"));
                continue;
            }
            // Anonymous private namespaces render the same source text after cleanup, so their
            // stable identity markers must be compared even on instructions whose opcode is
            // otherwise handled only by the AST layer (e.g. getlex). Lookup operands are compared
            // separately: a receiver-only lookup never changes the member's own identity.
            if line.contains("PrivateNamespace(null,\"#") && !line.starts_with("coerce ") {
                out.push(format!("pns:{line}"));
                continue;
            }
            match line.as_str() {
                "add" => out.push("op:add".into()),
                "add_i" => out.push("op:add_i".into()),
                "subtract" | "decrement" => out.push("op:sub_num".into()),
                "subtract_i" | "decrement_i" => out.push("op:sub_i".into()),
                "increment" => out.push("op:inc_num".into()),
                "increment_i" => out.push("op:inc_i".into()),
                "multiply" => out.push("op:mul_num".into()),
                "multiply_i" => out.push("op:mul_i".into()),
                "divide" => out.push("op:div_num".into()),
                "modulo" => out.push("op:mod_num".into()),
                "negate" => out.push("op:neg_num".into()),
                "negate_i" => out.push("op:neg_i".into()),
                "coerce_b" => out.push("op:coerce_b".into()),
                "coerce_d" => out.push("op:coerce_d".into()),
                "coerce_i" => out.push("op:coerce_i".into()),
                "coerce_o" => out.push("op:coerce_o".into()),
                "coerce_s" => out.push("op:coerce_s".into()),
                "coerce_u" => out.push("op:coerce_u".into()),
                "convert_b" => out.push("op:convert_b".into()),
                "convert_d" => out.push("op:convert_d".into()),
                "convert_f" => out.push("op:convert_f".into()),
                "convert_f4" => out.push("op:convert_f4".into()),
                "convert_i" => out.push("op:convert_i".into()),
                "convert_m" => out.push("op:convert_m".into()),
                "convert_o" => out.push("op:convert_o".into()),
                "convert_s" => out.push("op:convert_s".into()),
                "convert_u" => out.push("op:convert_u".into()),
                // Both E4X escape operations print as {expr}, but attribute and element escaping differ.
                "esc_xattr" | "esc_xelem" => out.push(format!("op:{line}")),
                "unplus" => out.push("op:unplus".into()),
                "add_d" => out.push("op:add_d".into()),
                "concat" => out.push("op:concat".into()),
                "Add" => out.push("as2:add".into()),
                "Add2" => out.push("as2:add2".into()),
                "pushdouble -0.0" => out.push("zero:neg_f64".into()),
                "pushfloat -0.0f" => out.push("zero:neg_f32".into()),
                "pushdouble 0" | "pushfloat 0f" | "pushint 0" | "pushuint 0" => {
                    out.push("zero:pos_num".into())
                }
                other if other == "coerce" || other.starts_with("coerce ") => {
                    out.push(format!("op:coerce:{other}"))
                }
                other if other == "declocal" || other.starts_with("declocal ") => {
                    out.push("op:sub_num".into())
                }
                other if other.starts_with("declocal_i ") => out.push("op:sub_i".into()),
                other if other.starts_with("inclocal ") => out.push("op:inc_num".into()),
                other if other.starts_with("inclocal_i ") => out.push("op:inc_i".into()),
                other if other == "findpropglobal" || other.starts_with("findpropglobal ") => {
                    out.push("op:findpropglobal".into())
                }
                other if other == "callproplex" || other.starts_with("callproplex ") => {
                    out.push("op:callproplex".into())
                }
                other
                    if other == "callproperty"
                        || other.starts_with("callproperty ")
                        || other == "callpropvoid"
                        || other.starts_with("callpropvoid ") =>
                {
                    out.push("op:callprop".into())
                }
                other if other == "initproperty" || other.starts_with("initproperty ") => {
                    out.push("op:initproperty".into())
                }
                other if other == "setproperty" || other.starts_with("setproperty ") => {
                    out.push("op:setproperty".into())
                }
                other if other.starts_with("pushstring ") => {
                    out.push(
                        if other == "pushstring null" {
                            "string:null"
                        } else {
                            "string:literal"
                        }
                        .into(),
                    );
                }
                other
                    if other.starts_with("pushint ")
                        || other.starts_with("pushuint ")
                        || other.starts_with("pushdouble ")
                        || other.starts_with("pushfloat ")
                        || other.starts_with("pushfloat4 ")
                        || other.starts_with("pushdecimal ")
                => {
                    out.push(format!("const:{other}"))
                }
                other if other.starts_with("Push ") => {
                    // Inspect unquoted Push items for signed vs unsigned zero constants.
                    let rest = &other["Push ".len()..];
                    let mut in_quote = false;
                    let mut escaped = false;
                    let mut item_start = 0usize;
                    let bytes = rest.as_bytes();
                    for i in 0..=bytes.len() {
                        let at_end = i == bytes.len();
                        let b = if at_end { b',' } else { bytes[i] };
                        if !at_end && in_quote {
                            if escaped {
                                escaped = false;
                            } else if b == b'\\' {
                                escaped = true;
                            } else if b == b'"' {
                                in_quote = false;
                            }
                            continue;
                        }
                        if !at_end && b == b'"' {
                            in_quote = true;
                            continue;
                        }
                        if at_end || b == b',' {
                            match rest[item_start..i].trim() {
                                "-0.0" => out.push("zero:neg_f64".into()),
                                "-0.0f" => out.push("zero:neg_f32".into()),
                                "0" | "0.0" | "0f" => out.push("zero:pos_num".into()),
                                _ => {}
                            }
                            item_start = i + 1;
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    if semantic_op_tokens(a_lines) != semantic_op_tokens(b_lines) {
        return false;
    }

    // The names looked up only with `op`. `x = 1` and `x(1)` look their receiver up where
    // the equal `this.x = 1` and `this.x(1)` load `this`, so a lookup on one side alone is no
    // change. `findpropstrict` and `findproperty` are different runtime lookup operations;
    // switching a name between them in either direction must still be reported.
    fn only_found_by<'a>(lines: &'a [String], op: &str, other: &str) -> BTreeSet<&'a str> {
        let names = |op: &str| {
            lines
                .iter()
                .filter_map(|l| l.strip_prefix(op))
                .collect::<BTreeSet<_>>()
        };
        &names(op) - &names(other)
    }
    let (strict, plain) = ("findpropstrict ", "findproperty ");
    if !only_found_by(a_lines, strict, plain).is_disjoint(&only_found_by(b_lines, plain, strict))
        || !only_found_by(a_lines, plain, strict).is_disjoint(&only_found_by(b_lines, strict, plain))
    {
        return false;
    }

    // Gap 3.8: catch rows must stay comparable across pure label renumbering (`L0 -> L1`),
    // while moving the protected range's start/end or the handler target must be caught.
    // Compare the bounds by their positions in the normalized instruction stream (resolved
    // through the `L<id>:` markers), which is invariant under renaming and detects range
    // moves even when the catch row text itself looks identical. When the input carries no
    // markers (manual line-slice comparisons), compare label numbers modulo a per-side base
    // offset instead; that still folds a uniform renumbering and rejects changed bounds.
    fn label_number(tok: &str) -> Option<u128> {
        tok.strip_prefix('L')
            .filter(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|rest| rest.parse::<u128>().ok())
    }

    fn catch_lines(lines: &[String]) -> Vec<&str> {
        lines
            .iter()
            .map(String::as_str)
            .filter(|line| line.starts_with("catch "))
            .collect()
    }

    fn label_markers(lines: &[String]) -> std::collections::HashMap<&str, usize> {
        let mut markers = std::collections::HashMap::new();
        let mut position = 0usize;
        for line in lines {
            if let Some(label) = line.strip_suffix(':') {
                if label_number(label).is_some() {
                    markers.entry(label).or_insert(position);
                    continue;
                }
            }
            // `coerce_a` is the explicitly allowed verifier-only no-op: it must not shift
            // instruction positions used for exception-range comparisons.
            if line == "coerce_a" || line.starts_with("catch ") {
                continue;
            }
            position += 1;
        }
        markers
    }

    fn referenced_labels<'a>(catches: &[&'a str]) -> Vec<&'a str> {
        catches
            .iter()
            .flat_map(|line| line.split(' '))
            .filter(|tok| label_number(tok).is_some())
            .collect()
    }

    fn canonical_by_markers(
        line: &str,
        markers: &std::collections::HashMap<&str, usize>,
    ) -> String {
        line.split(' ')
            .map(|tok| match markers.get(tok) {
                Some(position) => format!("@{position}"),
                None => tok.to_owned(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn canonical_by_deltas(line: &str, base: u128) -> String {
        line.split(' ')
            .map(|tok| match label_number(tok) {
                Some(number) => format!("@{}", number - base),
                None => tok.to_owned(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    let a_catches = catch_lines(a_lines);
    let b_catches = catch_lines(b_lines);
    if a_catches.len() != b_catches.len() {
        return false;
    }
    let a_markers = label_markers(a_lines);
    let b_markers = label_markers(b_lines);
    let a_labels = referenced_labels(&a_catches);
    let b_labels = referenced_labels(&b_catches);
    let markers_complete = (!a_labels.is_empty() || !b_labels.is_empty())
        && a_labels.iter().all(|label| a_markers.contains_key(label))
        && b_labels.iter().all(|label| b_markers.contains_key(label));
    if markers_complete {
        a_catches
            .iter()
            .zip(&b_catches)
            .all(|(a_line, b_line)| {
                canonical_by_markers(a_line, &a_markers)
                    == canonical_by_markers(b_line, &b_markers)
            })
    } else {
        let base_a = a_labels
            .iter()
            .filter_map(|tok| label_number(tok))
            .min()
            .unwrap_or(0);
        let base_b = b_labels
            .iter()
            .filter_map(|tok| label_number(tok))
            .min()
            .unwrap_or(0);
        a_catches
            .iter()
            .zip(&b_catches)
            .all(|(a_line, b_line)| {
                canonical_by_deltas(a_line, base_a) == canonical_by_deltas(b_line, base_b)
            })
    }
}

#[cfg(test)]
mod non_semantic_tests {
    use std::collections::BTreeSet;

    use super::{
        as_lines_eq_ignoring_this, canonical_lines, diff_lines_by_key, is_slot_renumber_only,
    };
    use crate::diff::DiffLine;

    fn lines(values: &[&str]) -> Vec<String> {
        values.iter().copied().map(str::to_owned).collect()
    }

    fn eq(one: &[&str], two: &[&str]) -> bool {
        as_lines_eq_ignoring_this("", "", &lines(one), &lines(two))
    }

    fn eq_sig(signature: &str, one: &[&str], two: &[&str]) -> bool {
        as_lines_eq_ignoring_this(signature, signature, &lines(one), &lines(two))
    }

    #[test]
    fn implicit_and_explicit_receivers_compare_equal() {
        assert!(eq(&["return audioPlayer;"], &["return this.audioPlayer;"]));
        assert!(eq(
            &["this._state = CombatStates.WAITING_CALL;"],
            &["_state = CombatStates.WAITING_CALL;"],
        ));
        assert!(eq(
            &["this._openCombatData.handler.call(this.resultInfo.finished);"],
            &["_openCombatData.handler.call(resultInfo.finished);"],
        ));
    }

    #[test]
    fn receiver_rewrite_is_symmetric() {
        let explicit = ["this.cache.put(this.key, this.value);"];
        let implicit = ["cache.put(key, value);"];
        assert!(eq(&explicit, &implicit));
        assert!(eq(&implicit, &explicit));
        assert!(!eq(&explicit, &["cache.put(otherKey, value);"]));
    }

    #[test]
    fn shadowed_or_generated_names_keep_the_receiver() {
        // A parameter named like the field: `this.state` means the field and `state` the
        // parameter, so the receiver must not be stripped.
        let single =
            "method [attributes 0] \"demo:Demo/run\" (\"state\": QName(PackageNamespace(\"\"),\"String\")) -> * [flags 08]";
        assert!(
            !eq_sig(single, &["return this.state;"], &["return state;"]),
            "a shadowed field name cannot be folded"
        );

        // Every parameter in a multi-parameter signature shadows, not just the first.
        let multi = "method [attributes 0] \"demo:Demo/run\" (\"a\": QName(PackageNamespace(\"\"),\"int\"), \"state\": QName(PackageNamespace(\"\"),\"String\")) -> * [flags 08]";
        assert!(
            !eq_sig(multi, &["return this.state;"], &["return state;"]),
            "the second parameter must shadow too"
        );
        // A member no parameter names still folds.
        assert!(eq_sig(multi, &["return this.alpha;"], &["return alpha;"]));

        // A real field literally named `local0` folds `this.local0` <-> `local0`, while a
        // generated register (tagged `\u{2}local0`) never collides with `this.local0` or `local0`.
        assert!(eq(&["return this.local0;"], &["return local0;"]));
        assert!(!eq(&["return this.local0;"], &["return \u{2}local0;"]));
        assert!(!eq(&["return local0;"], &["return \u{2}local0;"]));

        // Method flags NEED_ARGUMENTS (0x01) and NEED_REST (0x04) shadow `arguments` and `rest`.
        let with_args = "method [attributes 0] \"demo:Demo/run\" () -> * [flags 01]";
        let with_rest = "method [attributes 0] \"demo:Demo/run\" () -> * [flags 04]";
        let plain = "method [attributes 0] \"demo:Demo/run\" () -> * [flags 00]";
        assert!(!eq_sig(with_args, &["return this.arguments;"], &["return arguments;"]));
        assert!(eq_sig(plain, &["return this.arguments;"], &["return arguments;"]));
        assert!(!eq_sig(with_rest, &["return this.rest;"], &["return rest;"]));
        assert!(eq_sig(plain, &["return this.rest;"], &["return rest;"]));
    }

    #[test]
    fn strings_comments_and_member_chains_are_untouched() {
        assert!(!eq(&["trace(\"this.value\");"], &["trace(\"value\");"]));
        assert!(!eq(&["return /this.value/g;"], &["return /value/g;"]));
        assert!(!eq(&["// this.value stays"], &["// value stays"]));
        assert!(!eq(&["obj.this.value;"], &["obj.value;"]));
        assert!(eq(&["f(... this.value);"], &["f(... value);"]));
    }

    #[test]
    fn wrapped_object_literal_keeps_division_after_its_closing_brace() {
        // Line 1 ends in `[`, where an expression starts. That state must survive the line
        // break, so the wrapped `{}` is still an object literal and the `}` closing it ends a
        // value: `/ x,"/ this.y"]` is a division followed by a quoted string, not a regex
        // literal that swallows the string's opening quote.
        assert!(
            !eq(
                &["return [", "    {} / x,\"/ this.y\"];"],
                &["return [", "    {} / x,\"/ y\"];"],
            ),
            "a wrapped object literal must not swallow the following string"
        );

        // Control: a `}` that closes a real statement block still starts a regex literal, so the
        // `this.` inside `/this.b/` stays opaque on both sides.
        assert!(
            eq(
                &["{", "  this.a();", "} /this.b/.test(s);"],
                &["{", "  a();", "} /this.b/.test(s);"],
            ),
            "a block-closing brace must still start a regex literal"
        );
    }

    #[test]
    fn object_literal_division_keeps_string_bounds_on_one_line() {
        // On one line the `}` closes an object literal, so `/ x,"/ this.y"` is a division and a
        // quoted string. Reading it as a regex would swallow the opening quote and let the
        // `this.` fold rewrite the string's contents, hiding this difference.
        assert!(!eq(
            &[r#"return [{} / x,"/ this.y"];"#],
            &[r#"return [{} / x,"/ y"];"#],
        ));
        // Chained division after the object literal still folds the implicit receiver.
        assert!(eq(
            &["return [{} / x / this.y];"],
            &["return [{} / x / y];"]
        ));
    }

    #[test]
    fn default_label_block_closing_brace_still_starts_a_regex() {
        // `default: { ... }` opens a statement block exactly as `case N: { ... }` does, so the
        // `}` that closes it ends a statement and the following `/this.b/` stays a regex whose
        // text must be compared verbatim.
        assert!(eq(
            &["default: { this.a(); } /this.b/.test(s);"],
            &["default: { a(); } /this.b/.test(s);"]
        ));
        assert!(!eq(
            &["default: { this.a(); } /this.b/.test(s);"],
            &["default: { this.a(); } /b/.test(s);"]
        ));
    }

    #[test]
    fn wrapped_object_literal_keeps_declarations_after_its_closing_brace() {
        // A multi-line object literal closing in front of code: without the carried brace state
        // the scanner reads `/x; var state = "/ y";` as a regex literal, misses the `var state`
        // declaration, and then folds `this.state` into a different spelling.
        assert!(!eq(
            &[
                "return [",
                "  {",
                "    a: 1",
                "  } / x; var state = \"/ y\";",
                "return this.state;",
            ],
            &[
                "return [",
                "  {",
                "    a: 1",
                "  } / x; var state = \"/ y\";",
                "return state;",
            ],
        ));
    }

    #[test]
    fn var_declarations_shadow_members_with_token_boundaries() {
        assert!(!eq(
            &["var state:String;", "return this.state;"],
            &["var state:String;", "return state;"],
        ));
        // `myvar` is not a `var` declaration; it must not shadow the field.
        assert!(eq(
            &["myvar(state);", "return this.state;"],
            &["myvar(state);", "return state;"]
        ));
        // A `var` inside a string is not a declaration either.
        assert!(eq(
            &["trace(\"var state\");", "return this.state;"],
            &["trace(\"var state\");", "return state;"],
        ));
    }

    #[test]
    fn different_line_counts_are_not_equivalent() {
        assert!(!eq(&["return this.a;"], &["return a;", "return b;"]));
        assert!(!eq(&[], &[]));
    }

    #[test]
    fn every_local_binding_form_shadows_members() {
        assert!(!eq(
            &["var cb = function named(x:int):int { return this.x; };"],
            &["var cb = function named(x:int):int { return x; };"],
        ));
        // `const` declares a local exactly as `var` does.
        assert!(!eq(
            &["const state:String = \"a\";", "return this.state;"],
            &["const state:String = \"a\";", "return state;"],
        ));
        // A `catch (`e:Type)` binding shadows.
        assert!(!eq(
            &[
                "try {",
                "} catch(error:Error) {",
                "   return this.error;",
                "}"
            ],
            &["try {", "} catch(error:Error) {", "   return error;", "}"],
        ));
        // AS2 untyped `catch(e) {` also shadows `e`, while a plain statement `catch(e);` does not.
        assert!(!eq(
            &["try {", "} catch(e) {", "   return this.e;", "}"],
            &["try {", "} catch(e) {", "   return e;", "}"],
        ));
        assert!(eq(
            &["try {", "} catch(e) {", "   return this.other;", "}"],
            &["try {", "} catch(e) {", "   return other;", "}"],
        ));
        assert!(eq(&["catch(e);", "return this.e;"], &["catch(e);", "return e;"]));
        // The second declarator of `var a, b` shadows too.
        assert!(!eq(
            &["var first:int, state:String;", "return this.state;"],
            &["var first:int, state:String;", "return state;"],
        ));
        // An initializer containing a comma or a call does not hide the next declarator.
        assert!(!eq(
            &[
                "var a:int = f(1, 2), state:String = g(3);",
                "return this.state;"
            ],
            &["var a:int = f(1, 2), state:String = g(3);", "return state;"],
        ));
        // A nested function literal's parameter shadows inside its own body (and anywhere in
        // the unit, which is the conservative direction).
        assert!(!eq(
            &[
                "var cb = function (state:String):void {",
                "   return this.state;",
                "};"
            ],
            &[
                "var cb = function (state:String):void {",
                "   return state;",
                "};"
            ],
        ));
        // A `for (var i = 0; ...)` header declares `i`.
        assert!(!eq(
            &[
                "for (var index:int = 0; index < 3; index++) {",
                "   return this.index;",
                "}"
            ],
            &[
                "for (var index:int = 0; index < 3; index++) {",
                "   return index;",
                "}"
            ],
        ));
    }

    #[test]
    fn block_comments_keep_their_state_across_lines() {
        // Comment text is documentation and stays verbatim: a `this.` inside a multi-line
        // block comment is not an implicit receiver to fold, so a comment that differs from
        // the other side stays a real difference.
        assert!(eq(
            &["/* explain", "this.value;", "*/"],
            &["/* explain", "this.value;", "*/"],
        ));
        assert!(!eq(
            &["/* explain", "this.value;", "*/"],
            &["/* explain", "value;", "*/"],
        ));
        // A closed comment resumes normal scanning, so code after `*/` still folds.
        assert!(eq(
            &["/* note */ return this.audioPlayer;"],
            &["/* note */ return audioPlayer;"],
        ));

        // The same holds for the line-by-line key view used by alignment.
        let old = lines(&["/* note", "this.value;", "*/", "return this.audioPlayer;"]);
        let new = lines(&["/* note", "value;", "*/", "return audioPlayer;"]);
        let keys_old = super::canonical_lines(&old, &BTreeSet::new());
        let keys_new = super::canonical_lines(&new, &BTreeSet::new());
        assert_ne!(keys_old, keys_new, "{keys_old:?} vs {keys_new:?}");
    }

    #[test]
    fn slot_renumbering_is_layout_noise_only() {
        assert!(is_slot_renumber_only(
            "QName(PrivateNamespace(null,\"4\"),\"_combatData\") slot [attributes 0] QName(...CombatData) [slot 10]",
            "QName(PrivateNamespace(null,\"4\"),\"_combatData\") slot [attributes 0] QName(...CombatData) [slot 13]",
        ));
        // Same id is not a renumbering (and would have compared equal already).
        assert!(!is_slot_renumber_only(
            "QName(Pkg,\"Object\") [slot 10]",
            "QName(Pkg,\"Object\") [slot 10]"
        ));
        // Different payload text is a real change, even if both carry ids.
        assert!(!is_slot_renumber_only(
            "QName(PackageNamespace(\"\"),\"Object\") [slot 7]",
            "QName(PackageNamespace(\"\"),\"String\") [slot 9]",
        ));
        // A missing id on either side is a real layout difference.
        assert!(!is_slot_renumber_only("no layout", "[slot 9]"));
        assert!(!is_slot_renumber_only("[slot 7]", "no layout"));
    }

    #[test]
    fn canonical_keys_fold_in_hunk_noise_but_keep_real_edits() {
        let old = lines(&[
            "  if (x.id == _data.id) {",
            "    effectnm = effectnm - 1;",
            "  }",
        ]);
        let new = lines(&[
            "  if (x.id == this._data.id) {",
            "    --this.effectnm;",
            "    trace(1);",
            "  }",
        ]);
        let shadowed = BTreeSet::new();
        let old_keys = canonical_lines(&old, &shadowed);
        let new_keys = canonical_lines(&new, &shadowed);
        let hunks = diff_lines_by_key(
            &old,
            &new,
            &old_keys,
            &new_keys,
            0,
            None,
            Some(crate::diff::line_diff::MaskStrategy::always(
                crate::diff::script::mask::local_register_mask,
            )),
        );
        let shown: Vec<_> = hunks.iter().flat_map(|hunk| &hunk.lines).collect();
        // Only the inserted statement survives; the receiver and update spellings are context.
        assert_eq!(shown.len(), 1, "{hunks:?}");
        assert!(
            matches!(shown[0], DiffLine::Insert(text) if text.contains("trace(1)")),
            "{hunks:?}"
        );
    }

    #[test]
    fn escaped_repeat_identifier_round_trips_real_encoder() {
        use super::quoted_identifier_name;
        use crate::abc::decomp::names::escape_oidentifier;

        let mut raw_prefix = String::from("a");
        raw_prefix.push_str(&"b".repeat(25));
        let cases = [
            "x".repeat(21),
            raw_prefix,
            format!("pre{}tail", "é".repeat(22)),
        ];
        for raw in cases {
            let encoded = format!("\u{a7}{}\u{a7}", escape_oidentifier(&raw));
            assert_eq!(
                quoted_identifier_name(&encoded).as_deref(),
                Some(raw.as_str()),
                "{encoded}"
            );
        }
        // A repeat marker applies to the next character, including an escaped one.
        assert_eq!(
            quoted_identifier_name("\u{a7}a\\{3}\\tb\u{a7}").as_deref(),
            Some("a\t\t\tb")
        );
        assert_eq!(
            quoted_identifier_name("\u{a7}\\{2}\\\\b\u{a7}").as_deref(),
            Some("\\\\b")
        );
    }

    #[test]
    fn escaped_repeat_identifier_shadows_this_receiver() {
        use crate::abc::decomp::names::escape_oidentifier;

        let name = format!("state{}", "x".repeat(25));
        let escaped = format!("\u{a7}{}\u{a7}", escape_oidentifier(&name));
        let declaration = format!("var cb = function ({escaped}:int):void {{");
        let explicit = format!("   return this.{name};");
        let implicit = format!("   return {name};");
        let one = [declaration.as_str(), explicit.as_str(), "};"];
        let two = [declaration.as_str(), implicit.as_str(), "};"];
        assert!(
            !eq(&one, &two),
            "a parameter declared with an escaped run must shadow this.{name}"
        );
    }

    #[test]
    fn escaped_repeat_identifier_bounds_expansion() {
        use super::quoted_identifier_name;

        // A huge repeat after a prefix would otherwise allocate on the order of `n` characters.
        assert_eq!(
            quoted_identifier_name("\u{a7}a\\{100000}x\u{a7}"),
            None,
            "expansion past the bound must be rejected"
        );
        // A count that does not fit in usize is not a valid repeat escape.
        assert_eq!(
            quoted_identifier_name("\u{a7}\\{99999999999999999999}x\u{a7}"),
            None
        );
    }

    #[test]
    fn closure_with_block_and_as2_preserve_this_receiver() {
        // Inside an AS3 closure, `this` is bound dynamically while unqualified `x()` walks the
        // lexical scope chain, so `this.x()` and `x()` are semantically distinct.
        assert!(!eq(
            &["var f = function():int {", "  return this.x();", "};"],
            &["var f = function():int {", "  return x();", "};"],
        ));
        // Nested closure inside a closure also preserves `this.`.
        assert!(!eq(
            &[
                "var f = function():Function {",
                "  return function():int {",
                "    return this.x();",
                "  };",
                "};",
            ],
            &[
                "var f = function():Function {",
                "  return function():int {",
                "    return x();",
                "  };",
                "};",
            ],
        ));
        // After the closure ends, unshadowed top-level `this.y()` in the AS3 method still folds.
        assert!(eq(
            &["var f = function():void {};", "return this.y();"],
            &["var f = function():void {};", "return y();"],
        ));
        // Inside a `with (...) { ... }` block or single-statement `with`, `this.x()` bypasses
        // the `with` scope object while `x()` resolves on it.
        assert!(!eq(
            &["with (obj) {", "  this.x();", "}"],
            &["with (obj) {", "  x();", "}"],
        ));
        assert!(!eq(
            &["with (obj) this.x();"],
            &["with (obj) x();"],
        ));
        // After the `with` block ends, unshadowed `this.y()` folds again.
        assert!(eq(
            &["with (obj) {", "  z();", "}", "this.y();"],
            &["with (obj) {", "  z();", "}", "y();"],
        ));
        // When `allow_this_fold` is false (AS2), `this.x()` and `x()` never fold.
        assert!(!super::as_lines_eq_with_options(
            "",
            "",
            &lines(&["this.x();"]),
            &lines(&["x();"]),
            None,
            None,
            false,
        ));
    }
}

#[cfg(test)]
mod numeric_and_update_tests {
    use super::{as_lines_eq_ignoring_this, canonicalize_update, is_numeric_default_equiv};

    fn lines(values: &[&str]) -> Vec<String> {
        values.iter().copied().map(str::to_owned).collect()
    }

    #[test]
    fn standalone_updates_fold_at_the_same_position_and_reject_reordering() {
        let eq = |one: &[&str], two: &[&str]| {
            as_lines_eq_ignoring_this("", "", &lines(one), &lines(two))
        };
        // Same statement position, different update spelling: the bytecode order is unchanged.
        assert!(eq(
            &["effectnm = effectnm - 1;", "if(this.effectnm <= 0)"],
            &["--this.effectnm;", "if(this.effectnm <= 0)"],
        ));
        assert!(eq(
            &[
                "   this.totalCount = this.totalCount - 1;",
                "if(this.totalCount == 0)"
            ],
            &["   --this.totalCount;", "if(this.totalCount == 0)"],
        ));
        // A moved update changes execution order: it stays a real difference.
        assert!(!eq(&["--x;", "if(x <= 0)"], &["if(x <= 0)", "--x;"]));
        // A different target, a different magnitude, or an added update stays real.
        assert!(!eq(&["x = x - 1;"], &["--y;"]));
        assert!(!eq(&["x = x - 2;"], &["--x;"]));
        assert!(!eq(&["--x;", "return;"], &["return;"]));
        // Value-consuming updates are not standalone statements.
        assert!(!eq(&["if(--x <= 0)"], &["if(x-- <= 0)"]));
        assert!(!eq(&["y = x++;"], &["y = ++x;"]));
        assert!(!eq(&["arr[i]++;", "return;"], &["--arr[i];", "return;"]));
    }

    #[test]
    fn update_spellings_canonicalize_to_the_same_marker() {
        for spelling in [
            "--this.effectnm;",
            "this.effectnm--;",
            "this.effectnm -= 1;",
            "this.effectnm = this.effectnm - 1;",
        ] {
            assert_eq!(
                canonicalize_update(&super::LineStripper::new(&Default::default()).line(spelling)),
                "\u{1}dec(effectnm);",
                "{spelling}"
            );
        }
        for spelling in ["++this.totalCount;", "this.totalCount++;"] {
            assert_eq!(
                canonicalize_update(&super::LineStripper::new(&Default::default()).line(spelling)),
                "\u{1}inc(totalCount);",
                "{spelling}"
            );
        }
        for spelling in ["this.totalCount += 1;", "this.totalCount = this.totalCount + 1;"] {
            assert_eq!(
                canonicalize_update(&super::LineStripper::new(&Default::default()).line(spelling)),
                "\u{1}add1(totalCount);",
                "{spelling}"
            );
        }
        // `x++` (ToNumber + 1) and `x += 1` / `x = x + 1` (dynamic + 1, e.g. `"10" + 1 == "101"`)
        // must NOT fold into the same marker.
        assert_ne!(canonicalize_update("x++;"), canonicalize_update("x += 1;"));
        assert_ne!(
            canonicalize_update("++x;"),
            canonicalize_update("x = x + 1;")
        );
        // Multi-segment member chains may invoke getters on intermediate segments and must never
        // fold across spellings.
        assert_eq!(canonicalize_update("a.b.c += 1;"), "a.b.c += 1;");
        assert_eq!(canonicalize_update("a.b.c = a.b.c + 1;"), "a.b.c = a.b.c + 1;");
        assert_eq!(canonicalize_update("a.b++;"), "a.b++;");
        assert_eq!(canonicalize_update("++a.b;"), "++a.b;");
        assert_ne!(
            canonicalize_update("a.b.c += 1;"),
            canonicalize_update("a.b.c = a.b.c + 1;")
        );
        assert_ne!(canonicalize_update("a.b++;"), canonicalize_update("++a.b;"));
        assert_eq!(canonicalize_update("x = y - 1;"), "x = y - 1;");
        assert_eq!(canonicalize_update("x = x - 1"), "x = x - 1");
    }

    #[test]
    fn structural_eq_catches_int_arithmetic_and_signed_zero_while_folding_coerce_a() {
        use super::structural_eq;

        assert!(!structural_eq(
            &lines(&["scope init=0 max=2", "getlocal p1", "getlocal p2", "add", "returnvalue"]),
            &lines(&["scope init=0 max=2", "getlocal p1", "getlocal p2", "add_i", "returnvalue"]),
        ));
        assert!(!structural_eq(
            &lines(&["scope init=0 max=2", "subtract"]),
            &lines(&["scope init=0 max=2", "subtract_i"]),
        ));
        assert!(!structural_eq(
            &lines(&["scope init=0 max=2", "multiply"]),
            &lines(&["scope init=0 max=2", "multiply_i"]),
        ));
        assert!(!structural_eq(
            &lines(&["scope init=0 max=2", "increment"]),
            &lines(&["scope init=0 max=2", "increment_i"]),
        ));
        assert!(!structural_eq(
            &lines(&["scope init=0 max=2", "decrement"]),
            &lines(&["scope init=0 max=2", "decrement_i"]),
        ));
        assert!(!structural_eq(
            &lines(&["scope init=0 max=2", "negate"]),
            &lines(&["scope init=0 max=2", "negate_i"]),
        ));
        assert!(!structural_eq(
            &lines(&["scope init=0 max=2", "pushdouble 0", "returnvalue"]),
            &lines(&["scope init=0 max=2", "pushdouble -0.0", "returnvalue"]),
        ));
        assert!(!structural_eq(
            &lines(&["scope init=0 max=2", "pushfloat 0f", "returnvalue"]),
            &lines(&["scope init=0 max=2", "pushfloat -0.0f", "returnvalue"]),
        ));
        // `coerce_a` remains foldable when AST matches.
        assert!(structural_eq(
            &lines(&["scope init=0 max=2", "pushint 7", "returnvalue"]),
            &lines(&["scope init=0 max=2", "pushint 7", "coerce_a", "returnvalue"]),
        ));
    }

    #[test]
    fn structural_eq_catches_erased_coercions_property_and_call_variants() {
        use super::structural_eq;
        let se = |one: &[&str], two: &[&str]| structural_eq(&lines(one), &lines(two));

        // The decompiler erases `coerce_i/b/d/o/u` (and their siblings) so the AS text is
        // identical; only the normalized p-code retains the runtime coercion.
        for op in [
            "coerce_b",
            "coerce_d",
            "coerce_i",
            "coerce_o",
            "coerce_s",
            "coerce_u",
            r#"coerce QName(PackageNamespace(""),"Object")"#,
        ] {
            assert!(
                !se(&["getlocal p0", op, "returnvalue"], &["getlocal p0", "returnvalue"]),
                "{op} must not fold with its absence"
            );
            assert!(
                se(&["getlocal p0", op, "returnvalue"], &["getlocal p0", op, "returnvalue"]),
                "{op} equal on both sides must fold"
            );
        }
        assert!(!se(
            &["getlocal p0", "coerce_i", "returnvalue"],
            &["getlocal p0", "coerce_b", "returnvalue"],
        ));
        // `coerce_a` is verifier-only and stays explicitly foldable.
        assert!(se(
            &["getlocal p0", "coerce_a", "returnvalue"],
            &["getlocal p0", "returnvalue"],
        ));

        let prop = r#"QName(PackageNamespace(""),"foo")"#;
        let find_strict = format!("findpropstrict {prop}");
        let find_plain = format!("findproperty {prop}");
        assert!(!structural_eq(
            &lines(&[&find_strict]),
            &lines(&[&find_plain]),
        ));
        assert!(structural_eq(
            &lines(&[&find_strict]),
            &lines(&[&find_strict]),
        ));

        let call_prop = r#"callproperty QName(PackageNamespace(""),"f") 0"#;
        let call_plex = r#"callproplex QName(PackageNamespace(""),"f") 0"#;
        assert!(!se(&[call_prop], &[call_plex]));
        assert!(se(&[call_prop], &[call_prop]));

        let init = r#"initproperty QName(PackageNamespace(""),"x")"#;
        let set = r#"setproperty QName(PackageNamespace(""),"x")"#;
        assert!(!se(&[init], &[set]));
        assert!(se(&[init], &[init]));

        // `coerce` carries a runtime target type, so differing targets must not fold.
        let coerce_obj = r#"coerce QName(PackageNamespace(""),"Object")"#;
        let coerce_str = r#"coerce QName(PackageNamespace(""),"String")"#;
        assert!(!se(&[coerce_obj], &[coerce_str]));
    }

    #[test]
    fn structural_eq_preserves_lookup_target_and_strictness() {
        use super::structural_eq;
        let se = |one: &[&str], two: &[&str]| structural_eq(&lines(one), &lines(two));
        let a = r##"QName(PrivateNamespace(null,"#h1"),"x")"##;
        let b = r##"QName(PrivateNamespace(null,"#h2"),"x")"##;
        let access = format!("getproperty {b}");
        // The lookup selects the scope object and the access selects the member; changing
        // only the lookup's private namespace target is observable.
        assert!(!se(
            &[&format!("findpropstrict {a}"), &access],
            &[&format!("findpropstrict {b}"), &access],
        ));
        // A strict lookup and a plain lookup of the same multiname are different operations;
        // swapping them between positions must not fold as a set of names.
        let name = r#"QName(PackageNamespace(""),"x")"#;
        let strict = format!("findpropstrict {name}");
        let plain = format!("findproperty {name}");
        assert!(!se(
            &[&strict, "pop", &plain, "pop"],
            &[&plain, "pop", &strict, "pop"],
        ));
    }

    #[test]
    fn structural_eq_folds_implicit_this_with_arguments() {
        use super::structural_eq;
        let se = |one: &[&str], two: &[&str]| structural_eq(&lines(one), &lines(two));
        let name = r##"QName(PrivateNamespace(null,"#h1"),"go")"##;
        let call = format!("callpropvoid {name} 1");
        let set = format!("initproperty {name}");
        for (lookup, end) in [("findpropstrict", &call), ("findproperty", &set)] {
            let found = format!("{lookup} {name}");
            assert!(
                se(
                    &[&found, "pushstring \"a\"", end],
                    &["getlocal this", "pushstring \"a\"", end]
                ),
                "{lookup} must fold with an explicit receiver and arguments"
            );
        }
        let get = format!("getproperty {name}");
        assert!(se(&[&get], &["getlocal this", &get]));
        let lex = format!("getlex {name}");
                assert!(!se(&[&lex], &["getlocal this", &get]),
            "getlex using another private name must not fold with getproperty");
        assert!(!se(&[&lex], &[&lex.replace("#h1", "#h2")]));
    }

    #[test]
    fn structural_eq_distinguishes_strict_and_plain_lookup() {
        use super::structural_eq;
        let se = |one: &[&str], two: &[&str]| structural_eq(&lines(one), &lines(two));
        let name = r#"QName(PackageNamespace(""),"x")"#;
        let strict = format!("findpropstrict {name}");
        let plain = format!("findproperty {name}");
        assert!(!se(&[&strict, "returnvalue"], &[&plain, "returnvalue"]));
        assert!(!se(&[&plain, "returnvalue"], &[&strict, "returnvalue"]));
        assert!(se(&[&strict, "returnvalue"], &[&strict, "returnvalue"]));
        assert!(se(&[&plain, "returnvalue"], &[&plain, "returnvalue"]));
    }

    #[test]
    fn structural_eq_catches_conversion_unplus_and_decimal_variants() {
        use super::structural_eq;
        let se = |one: &[&str], two: &[&str]| structural_eq(&lines(one), &lines(two));
        for op in [
            "convert_b",
            "convert_d",
            "convert_f",
            "convert_f4",
            "convert_i",
            "convert_m",
            "convert_m_p 0",
            "convert_o",
            "convert_s",
            "convert_u",
            "unplus",
            "add_d",
            "concat",
        ] {
            assert!(
                !se(&["getlocal p0", op, "returnvalue"], &["getlocal p0", "returnvalue"]),
                "{op} must not fold with its absence"
            );
            assert!(
                se(&["getlocal p0", op, "returnvalue"], &["getlocal p0", op, "returnvalue"]),
                "{op} equal on both sides must fold"
            );
        }
        assert!(!se(&["getlocal p0", "convert_i"], &["getlocal p0", "convert_u"]));
        assert!(!se(&["add"], &["add_d"]));
        assert!(!se(&["pushfloat4 float4(1)"], &["pushfloat4 float4(2)"]));

        let strict = r#"findpropstrict QName(PackageNamespace(""),"x")"#;
        let global = r#"findpropglobal QName(PackageNamespace(""),"x")"#;
        assert!(!se(&[strict], &[global]));
    }

    #[test]
    fn structural_eq_catches_modulo_and_number_context_operands() {
        use super::structural_eq;
        let se = |one: &[&str], two: &[&str]| structural_eq(&lines(one), &lines(two));

        // Dynamic modulo/divide vs the decimal NumberContext variants decompile to the same
        // operator text.
        assert!(!se(&["modulo"], &["modulo_p 0"]));
        assert!(!se(&["divide"], &["divide_p 0"]));
        assert!(!se(&["add"], &["add_p 0"]));
        assert!(!se(&["add_p 0"], &["subtract_p 0"]));
        // The packed precision/rounding context operand is observable.
        assert!(!se(&["add_p 0"], &["add_p 192"]));
        assert!(!se(&["modulo_p 0"], &["modulo_p 192"]));
        assert!(!se(&["multiply_p 0"], &["multiply_p 192"]));
        assert!(!se(&["inclocal_p 0 r1"], &["inclocal_p 192 r1"]));
        // Identical operations stay equal.
        assert!(se(&["add_p 192", "modulo_p 64"], &["add_p 192", "modulo_p 64"]));
    }

    #[test]
    fn structural_eq_catch_range_changes_over_calls_and_slots() {
        use super::structural_eq;
        let call = r#"callproperty QName(PackageNamespace(""),"f") 0"#;
        let base = lines(&[
            "L0:",
            "getlocal0",
            "L1:",
            "getslot 1",
            "L2:",
            call,
            "L3:",
            "returnvalue",
            "catch * * from L0 to L1 in L1",
        ]);
        // Extending the protected end past the slot read and property call changes which
        // exceptions are caught even though the instruction stream itself is identical.
        let wider_end = lines(&[
            "L0:",
            "getlocal0",
            "L1:",
            "getslot 1",
            "L2:",
            call,
            "L3:",
            "returnvalue",
            "catch * * from L0 to L2 in L2",
        ]);
        assert!(!structural_eq(&base, &wider_end));
        // Moving the protected start past the property call is equally observable.
        let wider_start = lines(&[
            "L0:",
            "getlocal0",
            "L1:",
            "getslot 1",
            "L2:",
            call,
            "L3:",
            "returnvalue",
            "catch * * from L2 to L3 in L3",
        ]);
        assert!(!structural_eq(&base, &wider_start));
        // The same range stays equal.
        assert!(structural_eq(&base, &base));
    }

    #[test]
    fn structural_eq_compares_exception_bounds_by_label_marker_positions() {
        use super::structural_eq;
        let catch = "catch * * from L0 to L1 in L1";
        let base = lines(&["L0:", "getlocal0", "L1:", "returnvalue", catch]);

        // Pure label renumbering keeps the marker positions: fold it, including non-uniform
        // renamed ids.
        let shifted = lines(&[
            "L1:",
            "getlocal0",
            "L2:",
            "returnvalue",
            "catch * * from L1 to L2 in L2",
        ]);
        assert!(structural_eq(&base, &shifted));
        let renamed = lines(&[
            "L7:",
            "getlocal0",
            "L9:",
            "returnvalue",
            "catch * * from L7 to L9 in L9",
        ]);
        assert!(structural_eq(&base, &renamed));

        // Moving start: the label marker is now after the first instruction, even though the
        // catch row text itself is unchanged.
        let start_moved = lines(&["getlocal0", "L0:", "L1:", "returnvalue", catch]);
        assert!(!structural_eq(&base, &start_moved));
        // Moving end to cover an extra instruction.
        let end_moved = lines(&[
            "L0:",
            "getlocal0",
            "L1:",
            "returnvalue",
            "L2:",
            "pop",
            "catch * * from L0 to L2 in L2",
        ]);
        assert!(!structural_eq(&base, &end_moved));
        // Moving only the handler target.
        let target_moved = lines(&[
            "L0:",
            "getlocal0",
            "L1:",
            "returnvalue",
            "catch * * from L0 to L1 in L0",
        ]);
        assert!(!structural_eq(&base, &target_moved));

        // The allowed `coerce_a` no-op must not shift instruction positions.
        let with_noop = lines(&[
            "L0:",
            "getlocal0",
            "coerce_a",
            "L1:",
            "returnvalue",
            catch,
        ]);
        assert!(structural_eq(&base, &with_noop));
        // Catch kind/binding differences remain semantic.
        let typed = lines(&[
            "L0:",
            "getlocal0",
            "L1:",
            "returnvalue",
            "catch Error err from L0 to L1 in L1",
        ]);
        assert!(!structural_eq(&base, &typed));
    }

    #[test]
    fn structural_eq_catch_only_inputs_fold_uniform_renumbering_and_reject_bounds() {
        use super::structural_eq;
        let base = lines(&["catch * * from L0 to L2 in L3"]);
        // Pure uniform label shift.
        assert!(structural_eq(
            &base,
            &lines(&["catch * * from L1 to L3 in L4"]),
        ));
        assert!(structural_eq(
            &base,
            &lines(&["catch * * from L4 to L6 in L7"]),
        ));
        // Start, end and target edits alter the relative label offsets.
        assert!(!structural_eq(
            &base,
            &lines(&["catch * * from L1 to L2 in L3"]),
        ));
        assert!(!structural_eq(
            &base,
            &lines(&["catch * * from L0 to L1 in L3"]),
        ));
        assert!(!structural_eq(
            &base,
            &lines(&["catch * * from L0 to L2 in L2"]),
        ));
        // Multiple rows share the same uniform base.
        let two = lines(&[
            "catch * * from L0 to L2 in L3",
            "catch * * from L2 to L4 in L5",
        ]);
        let two_shifted = lines(&[
            "catch * * from L1 to L3 in L4",
            "catch * * from L3 to L5 in L6",
        ]);
        assert!(structural_eq(&two, &two_shifted));
        let two_target_moved = lines(&[
            "catch * * from L0 to L2 in L3",
            "catch * * from L2 to L4 in L4",
        ]);
        assert!(!structural_eq(&two, &two_target_moved));
    }

    #[test]
    fn exact_integral_double_matches_the_integer_pool() {
        let prefix = "QName(PrivateNamespace(null,\"4\"),\"ballId\") slot [attributes 0] QName(PackageNamespace(\"\"),\"int\")";
        let as_double = format!(
            "{prefix} = double({:016x}) [slot 5]",
            17039362.0f64.to_bits()
        );
        let as_int = format!("{prefix} = Integer(17039362) [slot 5]");
        assert!(is_numeric_default_equiv(&as_double, &as_int, false));
        assert!(is_numeric_default_equiv(&as_int, &as_double, false));

        let non_integral = format!("{prefix} = double({:016x}) [slot 5]", 1.5f64.to_bits());
        assert!(!is_numeric_default_equiv(&non_integral, &as_int, false));
        let negative_zero = format!("{prefix} = double({:016x}) [slot 5]", (-0.0f64).to_bits());
        let zero = format!("{prefix} = Integer(0) [slot 5]");
        assert!(!is_numeric_default_equiv(&negative_zero, &zero, false));
        // A different declared type (even with the same value) is a real layout change.
        let other_type = "QName(PrivateNamespace(null,\"4\"),\"ballId\") slot [attributes 0] QName(PackageNamespace(\"\"),\"Number\")";
        let as_number = format!("{other_type} = Integer(17039362) [slot 5]");
        assert!(!is_numeric_default_equiv(&as_number, &as_int, false));
        // Different slot ids alone are not folded unless the caller allows an instance renumber.
        let other_slot = format!("{prefix} = Integer(17039362) [slot 6]");
        assert!(!is_numeric_default_equiv(&other_slot, &as_int, false));
        assert!(
            is_numeric_default_equiv(&other_slot, &as_int, true),
            "combined instance renumber"
        );
        // A missing id on either side is a real layout difference, even for an instance slot.
        let no_slot = format!("{prefix} = Integer(17039362)");
        assert!(!is_numeric_default_equiv(&no_slot, &as_int, true));
        // Different values stay real.
        let other_value = format!("{prefix} = Integer(17039363) [slot 5]");
        assert!(!is_numeric_default_equiv(&other_value, &as_int, false));
    }
}
