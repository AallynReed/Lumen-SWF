//! Shared ActionScript-facing text cleanup for the readable and git projections.

use super::style::{plain, shorten_blake3, DigestStyle};
use crate::diff::{DiffReport, ReportMode};

/// Semantic reports simplify ABC descriptors; raw reports and decompiled AS source stay verbatim.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TextMode {
    Raw,
    Semantic,
}

impl TextMode {
    pub(super) fn for_report(report: &DiffReport) -> Self {
        if report.mode == ReportMode::Semantic {
            Self::Semantic
        } else {
            Self::Raw
        }
    }

    pub(super) fn is_semantic(self) -> bool {
        self == Self::Semantic
    }

    pub(super) fn field(self, name: &str, value: &str, digests: DigestStyle) -> String {
        let value = plain(value);
        let value = match self {
            Self::Raw => value.into_owned(),
            Self::Semantic => readable_field(name, &value),
        };
        match digests {
            DigestStyle::Full => value,
            DigestStyle::Short => shorten_blake3(&value),
        }
    }

    pub(super) fn field_name(self, name: &str) -> String {
        let name = plain(name);
        match self {
            Self::Raw => name.into_owned(),
            Self::Semantic => readable_namespace_qualifiers(&name),
        }
    }

    pub(super) fn line(self, text: &str) -> String {
        let text = plain(text);
        match self {
            Self::Raw => text.into_owned(),
            Self::Semantic => readable_line(&text),
        }
    }
}

/// A structure line has a field name before its value: known ABC descriptor fields clean both
/// their namespace qualifier and descriptor value, non-descriptor structure fields (such as
/// `trait ... metadata` or `class flags`) keep their user-supplied values verbatim, and other
/// lines (signatures, normalized p-code) run descriptor cleanup directly.
pub(super) fn readable_line(line: &str) -> String {
    if let Some((name, value)) = line.split_once(": ") {
        if is_descriptor_field(name) {
            return format!(
                "{}: {}",
                readable_namespace_qualifiers(name),
                readable_field(name, value)
            );
        }
        if is_non_descriptor_structure_field(name) {
            return format!("{}: {}", readable_namespace_qualifiers(name), value);
        }
    }
    readable_text(line)
}

/// Simplifies only genuine ABC namespace qualifiers inside trait/unit names (`[PrivateNamespace(...)]`,
/// `ProtectedNamespace(...)::`, etc.) without touching ordinary identifiers that happen to contain
/// `QName(...)` or `[flags 00]`.
pub(super) fn readable_namespace_qualifiers(text: &str) -> String {
    const NAMESPACE_KINDS: [&str; 3] = [
        "ProtectedNamespace(",
        "StaticProtectedNs(",
        "PrivateNamespace(",
    ];
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        let bracketed = bytes[at] == b'[';
        let ns_start = if bracketed { at + 1 } else { at };
        if let Some(kind) = NAMESPACE_KINDS
            .into_iter()
            .find(|kind| text[ns_start..].starts_with(*kind))
        {
            let after = &text[ns_start + kind.len()..];
            if let Some(close) = close_paren(after) {
                let end = ns_start + kind.len() + close + 1;
                let valid_position = if bracketed {
                    bytes.get(end) == Some(&b']')
                } else {
                    text[end..].starts_with("::")
                };
                if valid_position {
                    let inner = after[..close].trim();
                    let replacement = if kind == "PrivateNamespace(" {
                        is_file_private(inner).then(|| "private".to_owned())
                    } else {
                        unquote(inner)
                    };
                    if let Some(name) = replacement {
                        if bracketed {
                            out.push('[');
                            out.push_str(&name);
                            out.push(']');
                            at = end + 1;
                        } else {
                            out.push_str(&name);
                            at = end;
                        }
                        continue;
                    }
                }
            }
        }
        let ch = text[at..].chars().next().unwrap_or_default();
        out.push(ch);
        at += ch.len_utf8();
    }
    out
}

fn strip_non_semantic_suffix(name: &str) -> &str {
    name.strip_suffix(crate::diff::report::NON_SEMANTIC_FIELD_SUFFIX)
        .unwrap_or(name)
}

fn is_descriptor_field(name: &str) -> bool {
    let base = strip_non_semantic_suffix(name);
    if trait_owner(base).is_some() {
        return true;
    }
    ["extends", "implements", "protected namespace", "instance name"]
        .into_iter()
        .any(|suffix| {
            base == suffix
                || base
                    .strip_suffix(suffix)
                    .is_some_and(|prefix| prefix.ends_with(['.', ' ']))
        })
}

fn is_non_descriptor_structure_field(name: &str) -> bool {
    let base = strip_non_semantic_suffix(name);
    base.ends_with(" metadata")
        || base == "class flags"
        || base
            .strip_suffix("class flags")
            .is_some_and(|prefix| prefix.ends_with(['.', ' ']))
}

fn readable_field(name: &str, value: &str) -> String {
    if !is_descriptor_field(name) {
        return value.to_owned();
    }
    let value = match trait_owner(name) {
        Some(owner) => drop_owner_prefix(owner, value),
        None => value.to_owned(),
    };
    readable_text(&value)
}

/// Strip the disambiguation and non-semantic suffixes before matching the trait's own descriptor.
fn trait_owner(name: &str) -> Option<&str> {
    let name = strip_non_semantic_suffix(name);
    let name = name
        .rsplit_once(" #")
        .filter(|(_, n)| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
        .map_or(name, |(base, _)| base);
    let owner = name.strip_prefix("trait ")?.strip_suffix(')')?;
    Some(owner.rsplit_once('(')?.0.trim())
}

fn drop_owner_prefix(owner: &str, value: &str) -> String {
    let Some(prefix) = split_qname(value) else {
        return value.to_owned();
    };
    let Some(owner) = parse_owner(owner) else {
        return value.to_owned();
    };
    if owner.local != prefix.local {
        return value.to_owned();
    }
    let same_namespace = match owner.namespace {
        Some(namespace) => namespace_matches(namespace, &prefix.namespace),
        // An unqualified trait owner display carries the null/default package namespace; a
        // same local name in any other namespace is a distinct field type, not the owner prefix.
        None => is_default_namespace(&prefix.namespace),
    };
    if !same_namespace {
        return value.to_owned();
    }
    value[prefix.end..].trim_start().to_owned()
}

/// The `QName(...)` namespace spellings that an unqualified owner display can represent:
/// the null namespace or the empty (default) package namespace.
fn is_default_namespace(value_ns: &str) -> bool {
    let value = value_ns.trim();
    if value == "null" {
        return true;
    }
    strip_call(value, "PackageNamespace")
        .and_then(|inner| unquote(inner.trim()))
        .is_some_and(|package| package.is_empty())
}

struct ParsedOwner<'a> {
    /// Namespace qualifier carried by the trait display, when it has one.
    namespace: Option<&'a str>,
    /// Unqualified local member name, with nesting/`static`/accessor display prefixes removed.
    local: &'a str,
}

/// Split a trait field's owner display (`run`, `Inner.run`, `ns::Inner.run`, or
/// `local [Namespace(...)]`) into the local name and the namespace evidence it actually carries.
fn parse_owner(owner: &str) -> Option<ParsedOwner<'_>> {
    let owner = owner.trim();
    if owner.is_empty() {
        return None;
    }
    let (name_part, bracket_ns) = if owner.ends_with(']') {
        let open = owner.find('[')?;
        (owner[..open].trim_end(), Some(&owner[open + 1..owner.len() - 1]))
    } else {
        (owner, None)
    };
    let (explicit_ns, after_ns) = match last_top_level_double_colon(name_part) {
        Some(at) => (Some(&name_part[..at]), &name_part[at + 2..]),
        None => (None, name_part),
    };
    let tail = after_ns.rsplit_once('.').map_or(after_ns, |(_, local)| local);
    let local = strip_member_prefixes(tail.trim());
    if local.is_empty() {
        return None;
    }
    let namespace = bracket_ns
        .map(str::trim)
        .filter(|ns| !ns.is_empty())
        .or_else(|| explicit_ns.map(str::trim).filter(|ns| !ns.is_empty()));
    Some(ParsedOwner { namespace, local })
}

fn strip_member_prefixes(mut text: &str) -> &str {
    loop {
        let next = text
            .strip_prefix("static ")
            .or_else(|| text.strip_prefix("get "))
            .or_else(|| text.strip_prefix("set "));
        match next {
            Some(rest) => text = rest.trim_start(),
            None => return text,
        }
    }
}

/// The last `::` outside quotes and parentheses, so a colon inside a namespace name such as
/// `ProtectedNamespace("Foo.as$priv#0:Bar")` is never mistaken for the qualifier boundary.
fn last_top_level_double_colon(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut quoted = false;
    let mut last = None;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if quoted => i += 1,
            b'"' => quoted = !quoted,
            b'(' if !quoted => depth += 1,
            b')' if !quoted => depth = depth.saturating_sub(1),
            b':' if !quoted && depth == 0 && bytes.get(i + 1) == Some(&b':') => {
                last = Some(i);
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    last
}

/// Compare the namespace carried by a trait owner with the namespace of the repeated
/// `QName(...)`. The display flattens colons to underscores in structure keys and spells a
/// package namespace bare (`demo`) instead of `PackageNamespace("demo")`, so normalize those
/// spellings while still distinguishing different namespaces for the same local name.
fn namespace_matches(owner_ns: &str, value_ns: &str) -> bool {
    let normalize = |ns: &str| ns.trim().replace(':', "_");
    let owner = normalize(owner_ns);
    let value = normalize(value_ns);
    if owner == value {
        return true;
    }
    for call in [
        "PackageNamespace",
        "PackageInternalNs",
        "ExplicitNamespace",
        "Namespace",
    ] {
        let Some(inner) = strip_call(&value, call) else {
            continue;
        };
        let Some(name) = unquote(inner.trim()) else {
            continue;
        };
        let bare = normalize(&name);
        if owner == bare || owner == normalize(&format!("{call}(\"{name}\")")) {
            return true;
        }
    }
    false
}

fn readable_text(text: &str) -> String {
    const QNAME: &str = "QName(";
    const NAMESPACE_KINDS: [&str; 3] = [
        "ProtectedNamespace(",
        "StaticProtectedNs(",
        "PrivateNamespace(",
    ];
    const DEFAULTS: [&str; 2] = [" [attributes 0]", " [flags 00]"];
    // A decompiled view prepends a synthetic `signature method ...` header; only that prefix is
    // spelled differently, and the space after it stays so the flags scanner below still sees
    // ` [attributes 0]` as a standalone token.
    let (head, rest) = match text.strip_prefix("signature method") {
        Some(rest) if rest.starts_with(' ') => ("signature", rest),
        _ => ("", text),
    };
    let bytes = rest.as_bytes();
    let mut out = String::with_capacity(text.len());
    out.push_str(head);
    let mut at = 0;
    while at < bytes.len() {
        // A quoted string literal is source text, not a descriptor: a decompiled line such as
        // `pushstring "x [flags 00]"` must survive byte for byte, escapes included.
        if bytes[at] == b'"' {
            let close = close_quote(bytes, at);
            out.push_str(&rest[at..close]);
            at = close;
            continue;
        }
        if rest[at..].starts_with(QNAME) {
            let after = &rest[at + QNAME.len()..];
            match close_paren(after) {
                // A QName whose namespace or name is not understood stays byte-for-byte: never
                // rewrite nested namespaces/flags inside an unparseable outer descriptor, which
                // would produce a garbled half-converted QName.
                Some(close) => match readable_qname(&after[..close]) {
                    Some(name) => {
                        out.push_str(&name);
                        at += QNAME.len() + close + 1;
                        continue;
                    }
                    None => {
                        let end = at + QNAME.len() + close + 1;
                        out.push_str(&rest[at..end]);
                        at = end;
                        continue;
                    }
                },
                None => {
                    // Unbalanced `QName(`: keep the rest verbatim rather than touching tokens
                    // inside a descriptor that has no known extent.
                    out.push_str(&rest[at..]);
                    at = bytes.len();
                    continue;
                }
            }
        }
        if let Some(kind) = NAMESPACE_KINDS
            .into_iter()
            .find(|kind| rest[at..].starts_with(*kind))
        {
            let after = &rest[at + kind.len()..];
            let close = close_paren(after);
            let replacement = close.and_then(|close| {
                let inner = after[..close].trim();
                if kind == "PrivateNamespace(" {
                    is_file_private(inner).then(|| "private".to_owned())
                } else {
                    unquote(inner)
                }
            });
            match (close, replacement) {
                (Some(close), Some(name)) => {
                    out.push_str(&name);
                    at += kind.len() + close + 1;
                }
                _ => {
                    out.push_str(kind);
                    at += kind.len();
                }
            }
            continue;
        }
        if let Some(default) = DEFAULTS
            .into_iter()
            .find(|default| rest[at..].starts_with(*default))
        {
            at += default.len();
            continue;
        }
        // Everything else copies one whole `char` so non-ASCII text survives.
        let ch = rest[at..].chars().next().unwrap_or_default();
        out.push(ch);
        at += ch.len_utf8();
    }
    out
}

/// The index one past the closing `"` of the literal opening at `bytes[open]`. A `\"` or `\\`
/// inside the literal never closes it, and an unterminated literal runs to the end of the input.
fn close_quote(bytes: &[u8], open: usize) -> usize {
    let mut at = open + 1;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'"' => return at + 1,
            _ => at += 1,
        }
    }
    bytes.len()
}

fn is_file_private(inner: &str) -> bool {
    inner == "null" || inner.starts_with("null,")
}

fn readable_qname(inner: &str) -> Option<String> {
    let (ns, name) = split_last_comma(inner)?;
    let name = unquote(name.trim())?;
    match qname_access(ns.trim())? {
        (Some(access), _) => Some(format!("{access} {name}")),
        (None, Some(package)) => Some(format!("{package}.{name}")),
        (None, None) => Some(name),
    }
}

fn qname_access(ns: &str) -> Option<(Option<&'static str>, Option<String>)> {
    if let Some(package) = strip_call(ns, "PackageNamespace") {
        let package = unquote(package.trim())?;
        return Some((None, (!package.is_empty()).then_some(package)));
    }
    if let Some(inner) = strip_call(ns, "PrivateNamespace") {
        let inner = inner.trim();
        return (inner == "null" || inner.starts_with("null,")).then_some((Some("private"), None));
    }
    if strip_call(ns, "ProtectedNamespace").is_some()
        || strip_call(ns, "StaticProtectedNs").is_some()
    {
        return Some((Some("protected"), None));
    }
    None
}

struct QNamePrefix {
    end: usize,
    namespace: String,
    local: String,
}

fn split_qname(text: &str) -> Option<QNamePrefix> {
    let start = text.len() - text.trim_start().len();
    let rest = text[start..].strip_prefix("QName(")?;
    let close = close_paren(rest)?;
    let inner = &rest[..close];
    let (namespace, name) = split_last_comma(inner)?;
    let local = last_quoted(name)?;
    let end = start + "QName(".len() + close + 1;
    let end = end + usize::from(text[end..].starts_with(' '));
    Some(QNamePrefix {
        end,
        namespace: namespace.trim().to_owned(),
        local,
    })
}

fn close_paren(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 1usize;
    let mut quoted = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if quoted => i += 1,
            b'"' => quoted = !quoted,
            b'(' if !quoted => depth += 1,
            b')' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn last_quoted(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut quoted: Option<(usize, usize)> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut end = start;
        while end < bytes.len() && bytes[end] != b'"' {
            end += if bytes[end] == b'\\' { 2 } else { 1 };
        }
        if end >= bytes.len() {
            return None;
        }
        quoted = Some((start, end));
        i = end + 1;
    }
    let (start, end) = quoted?;
    Some(text[start..end].to_owned())
}

fn split_last_comma(text: &str) -> Option<(&str, &str)> {
    let bytes = text.as_bytes();
    let mut quoted = false;
    let mut last = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if quoted => i += 1,
            b'"' => quoted = !quoted,
            b',' if !quoted => last = Some(i),
            _ => {}
        }
        i += 1;
    }
    let at = last?;
    Some((&text[..at], &text[at + 1..]))
}

fn unquote(text: &str) -> Option<String> {
    let inner = text.strip_prefix('"')?.strip_suffix('"')?;
    if inner.contains(['"', '\\']) {
        return None;
    }
    Some(inner.to_owned())
}

fn strip_call<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.strip_prefix(name)?
        .strip_prefix('(')?
        .strip_suffix(')')
}
