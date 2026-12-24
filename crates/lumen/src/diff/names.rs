//! Namespace and multiname text, as printed in p-code and AS3.

use std::borrow::Cow;
use std::sync::OnceLock;

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::abc::{ns_kind, Abc, Multiname, TraitData};
use super::digest::short;

pub const NS_KINDS: [(u8, &str, &str); 7] = [
    (0x08, "Namespace", ""),
    (0x05, "PrivateNamespace", "private"),
    (0x16, "PackageNamespace", "public"),
    (0x17, "PackageInternalNs", "internal"),
    (0x18, "ProtectedNamespace", "protected"),
    (0x19, "ExplicitNamespace", "explicit"),
    (0x1a, "StaticProtectedNs", "protected"),
];

pub fn ns_kind_name(kind: u8) -> &'static str {
    NS_KINDS.iter().find(|k| k.0 == kind).map_or("?", |k| k.1)
}

/// Maximum inline `TypeName` depth before switching to the graph representation.
const TYPE_DEPTH_LIMIT: u8 = 17;

/// Maximum `TypeName` nodes expanded per top-level render. A cyclic or fan-out-heavy
/// `TypeName` graph would otherwise expand as `params.len()^depth`; this bounds it without
/// depending on the shape of the damaged input.
const TYPE_NODE_BUDGET: usize = 4096;

/// How a string-pool reference renders. The three cases stay distinct so damaged input,
/// the implicit "none" entry, and a legitimately empty string never collapse together.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum StrRef<'a> {
    /// Index 0: the pool's implicit `none`.
    Null,
    /// A valid index, possibly pointing at an empty string.
    Text(&'a str),
    /// A non-zero index past the end of the pool.
    Oob(usize),
}

fn str_ref(abc: &Abc, idx: usize) -> StrRef<'_> {
    if idx == 0 {
        StrRef::Null
    } else {
        match abc.constants.strings.get(idx) {
            Some(s) => StrRef::Text(s),
            None => StrRef::Oob(idx),
        }
    }
}

/// Escapes a p-code string, including the `\{n}` run-length form for long runs.
pub fn escape_pcode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut needs_escape = false;
    let mut prev = 0u8;
    let mut run = 0usize;
    for &b in bytes {
        if b < 32 || matches!(b, b'\\' | b'"' | b'\'') {
            needs_escape = true;
            break;
        }
        if b >= 128 {
            if bytes.len() > 20 {
                needs_escape = true;
                break;
            }
        } else if b == prev {
            run += 1;
            if run > 20 {
                needs_escape = true;
                break;
            }
        } else {
            prev = b;
            run = 1;
        }
    }
    if !needs_escape {
        return s.to_owned();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\'' => out.push_str("\\'"),
            c if (c as u32) < 32 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => {
                let run = chars[i..].iter().take_while(|&&x| x == c).count();
                if run > 20 {
                    out.push_str(&format!("\\{{{run}}}"));
                    i += run - 1;
                }
                out.push(c);
            }
        }
        i += 1;
    }
    out
}

/// Escapes an ActionScript string literal.
pub fn escape_as(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\'' => out.push_str("\\'"),
            c if (c as u32) < 32 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn quoted(abc: &Abc, i: usize) -> String {
    let mut out = String::new();
    match str_ref(abc, i) {
        StrRef::Null => out.push_str("null"),
        StrRef::Text(s) => {
            out.push('"');
            out.push_str(&escape_pcode(s));
            out.push('"');
        }
        // Unquoted so a damaged reference can never collide with a real name of that text.
        StrRef::Oob(i) => out.push_str(&format!("Unknown({i})")),
    }
    out
}

fn is_version_char(c: char) -> bool {
    ('\u{e000}'..='\u{f8ff}').contains(&c)
}

fn split_version_char(text: &str) -> (&str, Option<char>) {
    match text.chars().next_back() {
        Some(last) if is_version_char(last) => (&text[..text.len() - last.len_utf8()], Some(last)),
        _ => (text, None),
    }
}

fn protected_stamp(text: &str) -> Option<(&str, &str, &str)> {
    // Scan `:` from the right so a `$` inside `<Class>` (e.g. `Host.as$482:Foo$Bar` or
    // `Host.as$482:Foo$1`) or a `:` earlier in `<stem>` does not defeat stamp extraction.
    for (colon, _) in text.match_indices(':').rev() {
        let class = &text[colon + 1..];
        if class.is_empty() {
            continue;
        }
        let Some((stem, stamp)) = text[..colon].rsplit_once('$') else {
            continue;
        };
        if !stamp.is_empty() && stamp.bytes().all(|b| b.is_ascii_digit()) {
            return Some((stem, class, stamp));
        }
    }
    None
}

fn file_private_stamp(text: &str) -> Option<(&str, &str)> {
    let (stem, digits) = text.rsplit_once('$')?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some((stem, digits))
}

/// Escapes the generated-marker prefix in a *source* name so a generated `$priv#<k>` can
/// never collide with a namespace that already spells that text. Injective and marker-free.
fn escape_priv_marker(text: &str) -> Cow<'_, str> {
    // `!` is the escape character: `$priv!#` stands for a literal `$priv#` and `$priv!!`
    // for a literal `$priv!`, so the output only ever contains `$priv#` in generated
    // markers and the mapping decodes unambiguously.
    if !text.contains("$priv") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut start = 0;
    while let Some(offset) = text[start..].find("$priv") {
        let at = start + offset;
        out.push_str(&text[start..at]);
        let tail = &text[at..];
        if tail.starts_with("$priv#") {
            out.push_str("$priv!#");
            start = at + 6;
        } else if tail.starts_with("$priv!") {
            out.push_str("$priv!!");
            start = at + 6;
        } else {
            out.push_str("$priv");
            start = at + 5;
        }
    }
    out.push_str(&text[start..]);
    Cow::Owned(out)
}

fn namespace_stamp_tables(
    abc: &Abc,
) -> (HashMap<(&str, &str), Vec<&str>>, HashMap<&str, Vec<&str>>) {
    let mut stamps = HashMap::<(&str, &str), Vec<&str>>::new();
    let mut private_stems = HashMap::<&str, Vec<&str>>::new();
    for ns in abc.constants.namespaces.iter().skip(1) {
        if !matches!(
            ns.kind,
            ns_kind::PRIVATE | ns_kind::PROTECTED | ns_kind::STATIC_PROTECTED
        ) {
            continue;
        }
        let StrRef::Text(raw_str) = str_ref(abc, ns.name) else {
            continue;
        };
        let base = split_version_char(raw_str).0;
        if let Some((stem, class, stamp)) = protected_stamp(base) {
            stamps.entry((stem, class)).or_default().push(stamp);
        } else if ns.kind == ns_kind::PRIVATE {
            if let Some((stem, digits)) = file_private_stamp(base) {
                private_stems.entry(stem).or_default().push(digits);
            }
        }
    }
    for values in stamps.values_mut() {
        values.sort_unstable_by_key(|s| (s.len(), *s));
        values.dedup();
    }
    for values in private_stems.values_mut() {
        values.sort_unstable_by_key(|s| (s.len(), *s));
        values.dedup();
    }
    (stamps, private_stems)
}

/// Canonical markers for PRIVATE namespaces used by declaration names in diff inspection.
/// Stamp numbers rank independently per stem exactly like [`NameCache`], and escaped source
/// text cannot collide with a generated `$priv#<k>` marker.
pub(crate) fn private_file_namespaces(abc: &Abc) -> HashMap<String, String> {
    let (_, private_stems) = namespace_stamp_tables(abc);
    let mut out = HashMap::new();
    for ns in abc.constants.namespaces.iter().skip(1) {
        if ns.kind != ns_kind::PRIVATE {
            continue;
        }
        let StrRef::Text(raw) = str_ref(abc, ns.name) else {
            continue;
        };
        let (base, version) = split_version_char(raw);
        let version = version.map_or_else(String::new, |c| c.to_string());
        let marker = if let Some((stem, digits)) = file_private_stamp(base) {
            let k = private_stems.get(stem).map_or(0, |values| {
                values.partition_point(|s| (s.len(), *s) < (digits.len(), digits))
            });
            format!("{}$priv#{k}{version}", escape_priv_marker(stem))
        } else {
            format!("{}{version}", escape_priv_marker(base))
        };
        out.insert(raw.to_owned(), marker);
    }
    out
}


    pub fn ns_pcode(abc: &Abc, index: usize) -> String {
        if index == 0 {
            return "null".into();
        }
        let Some(ns) = abc.constants.namespaces.get(index) else { return format!("Unknown({index})") };
        let name = abc.constants.strings.get(ns.name).filter(|_| ns.name != 0).map(|s| split_version_char(s).0);
        // Assembly matches the full spelling, including a trailing version character, and
        // preserves ordinals for duplicate namespaces of any kind so round-trips stay exact.
        let key = str_ref(abc, ns.name);
        let sub = abc.constants.namespaces[1..index]
            .iter()
            .filter(|n| n.kind == ns.kind && str_ref(abc, n.name) == key)
            .count();
        let version = match abc.str(ns.name).chars().next_back() {
            Some(last) if ns.name != 0 && is_version_char(last) => format!("\\u{:04x}", last as u32),
            _ => String::new(),
        };
        let name = match name {
            Some(n) => format!("\"{}{version}\"", escape_pcode(n)),
            None => quoted(abc, ns.name),
        };
        let sub = if sub > 0 { format!(",\"{sub}\"") } else { String::new() };
        format!("{}({name}{sub})", ns_kind_name(ns.kind))
    }

    pub fn ns_set_pcode(abc: &Abc, index: usize) -> String {
        if index == 0 {
            return "null".into();
        }
        let Some(set) = abc.constants.ns_sets.get(index) else { return format!("Unknown({index})") };
        format!("[{}]", set.iter().map(|&n| ns_pcode(abc, n)).collect::<Vec<_>>().join(","))
    }

    pub fn multiname_pcode(abc: &Abc, index: usize) -> String {
        // Share the 17-level inline budget with `NameCache::multiname`. Beyond the budget,
        // refer to the original pool entry instead of emitting the graph notation used for diffing.
        let mut budget = TYPE_NODE_BUDGET;
        format_multiname_depth(abc, index, TYPE_DEPTH_LIMIT, &mut budget, &|idx| {
            multiname_pcode_leaf(abc, idx)
        })
        .unwrap_or_else(|| format!("Unknown({index})"))
    }

    fn multiname_pcode_leaf(abc: &Abc, index: usize) -> String {
        if index == 0 {
            return "null".into();
        }
        let Some(m) = abc.constants.multinames.get(index) else {
            return format!("Unknown({index})");
        };
        let kind = kind_name(m);
        match m {
            Multiname::QName { ns, name, .. } => {
                format!("{kind}({},{})", ns_pcode(abc, *ns), quoted(abc, *name))
            }
            Multiname::RtqName { name, .. } => format!("{kind}({})", quoted(abc, *name)),
            Multiname::RtqNameL { .. } => format!("{kind}()"),
            Multiname::Multiname { name, ns_set, .. } => {
                format!("{kind}({},{})", quoted(abc, *name), ns_set_pcode(abc, *ns_set))
            }
            Multiname::MultinameL { ns_set, .. } => {
                format!("{kind}({})", ns_set_pcode(abc, *ns_set))
            }
            Multiname::TypeName { .. } => unreachable!("type names are expanded as graphs"),
        }
    }

    /// The local name of a multiname, without namespace.
    pub fn local_name(abc: &Abc, index: usize) -> String {
        let mut budget = TYPE_NODE_BUDGET;
        local_name_depth(abc, index, 0, &mut budget)
            .unwrap_or_else(|| type_graph(abc, index, "LocalNameGraph[", |node| local_name_leaf(abc, node)))
    }

    fn local_name_depth(abc: &Abc, index: usize, depth: u8, budget: &mut usize) -> Option<String> {
        *budget = budget.checked_sub(1)?;
        if let Some(Multiname::TypeName { name, params }) = abc.constants.multinames.get(index) {
            if depth >= TYPE_DEPTH_LIMIT || params.len() > *budget {
                return None;
            }
            let base = local_name_depth(abc, *name, depth + 1, budget)?;
            let params = params
                .iter()
                .map(|&param| {
                    if param == 0 {
                        *budget = budget.checked_sub(1)?;
                        Some("*".to_owned())
                    } else {
                        local_name_depth(abc, param, depth + 1, budget)
                    }
                })
                .collect::<Option<Vec<_>>>()?;
            return Some(format!("{base}.<{}>", params.join(",")));
        }
        Some(local_name_leaf(abc, index))
    }

    fn local_name_leaf(abc: &Abc, index: usize) -> String {
        match abc.constants.multinames.get(index) {
            Some(Multiname::QName { name, .. } | Multiname::RtqName { name, .. } | Multiname::Multiname { name, .. }) => abc.str(*name).to_string(),
            _ => String::new(),
        }
    }

    /// Package (namespace name) of a QName, or of the first package namespace of a multiname.
    pub fn package_of(abc: &Abc, index: usize) -> String {
        let ns = match abc.constants.multinames.get(index) {
            Some(Multiname::QName { ns, .. }) => *ns,
            Some(Multiname::Multiname { ns_set, .. }) => abc.constants.ns_sets.get(*ns_set).and_then(|s| s.first().copied()).unwrap_or(0),
            _ => 0,
        };
        abc.constants.namespaces.get(ns).map(|n| abc.str(n.name).to_string()).unwrap_or_default()
    }

    pub fn ns_kind_of(abc: &Abc, index: usize) -> u8 {
        match abc.constants.multinames.get(index) {
            Some(Multiname::QName { ns, .. }) => abc.constants.namespaces.get(*ns).map_or(0, |n| n.kind),
            _ => 0,
        }
    }


impl Abc {
    /// Precomputes namespace strings and lazily caches shared namespace sets.
    ///
    /// When `normalize_file_private` is `true`:
    /// - Private namespaces matching `<stem>$<digits>` (e.g. `Foo.as$123`) are canonicalized to
    ///   `<stem>$priv#<k>` sequentially per stem.
    /// - Private, protected, and static-protected namespaces matching `<stem>$<digits>:<Class>`
    ///   are canonicalized per `(stem, class)` as `<stem>$priv#<k>:<Class>` independently of pool
    ///   order.
    /// - Private namespaces exclusively owned by a single script's traits (when that script has at
    ///   least one non-`PRIVATE` anchor trait) are canonicalized to `<escaped_script_key>$priv#s<k>`
    ///   (updating `private_names` as well), so named (`File.as$482`) and release-stripped (`null`
    ///   at any pool ordinal) file-private script namespaces map to the same canonical form.
    /// - Private namespaces exclusively owned by a single class's instance/static traits (and not
    ///   used on script-level traits or as a class's own package namespace) are canonicalized to
    ///   `<escaped_class_key>$priv#c<k>`, so named (`pkg:Class`), stamped (`File.as$482:Helper`),
    ///   and release-stripped (`null` at any pool ordinal) spellings map to the same canonical form.
    ///
    /// Generated `$priv#<k>` / `$priv#s<k>` / `$priv#c<k>` markers can therefore never collide
    /// with a source namespace that already spells that text: stems, classes, script keys, class
    /// keys, and non-stamped names pass through `escape_priv_marker`, which rewrites a literal
    /// `$priv#` to `$priv!#`.
    pub fn build_name_cache(&self, normalize_file_private: bool) -> NameCache {
        let n = self.constants.namespaces.len().max(1);
        let mut ns_strings = Vec::with_capacity(n);
        ns_strings.push("null".to_owned());

        // Rank distinct compiler stamps within a file/class, independently of pool order.
        let (stamps, private_stems) = if normalize_file_private {
            namespace_stamp_tables(self)
        } else {
            (HashMap::new(), HashMap::new())
        };
        let mut private_names = HashMap::new();
        let mut pass1_raw: Vec<Option<String>> = Vec::with_capacity(n);
        let mut pass1_version: Vec<String> = Vec::with_capacity(n);
        pass1_raw.push(None);
        pass1_version.push(String::new());

        for (idx, ns) in self.constants.namespaces.iter().enumerate().skip(1) {
            let source = str_ref(self, ns.name);
            let mut raw = match source {
                StrRef::Text(text) => Some(text.to_owned()),
                _ => None,
            };
            let mut version = String::new();
            if let Some(text) = &mut raw {
                if let Some(last) = text.chars().last() {
                    if is_version_char(last) {
                        text.pop();
                        version = format!("\\u{:04x}", last as u32);
                    }
                }
                if normalize_file_private {
                    match ns.kind {
                        ns_kind::PRIVATE => {
                            // A helper-class stamp `<stem>$<digits>:<Class>` becomes
                            // `<stem>$priv#<k>:<Class>`, and a file-private `<stem>$<digits>`
                            // becomes `<stem>$priv#<k>` ranked by numeric suffix per stem.
                            // Anything else that already spells a marker is escaped so the two
                            // never meet.
                            let rendered = if let Some((stem, class, stamp)) = protected_stamp(text)
                            {
                                let k = stamps[&(stem, class)]
                                    .partition_point(|s| (s.len(), *s) < (stamp.len(), stamp));
                                Some(format!(
                                    "{}$priv#{k}:{}",
                                    escape_priv_marker(stem),
                                    escape_priv_marker(class)
                                ))
                            } else if let Some((stem, digits)) = file_private_stamp(text) {
                                let k = private_stems[stem]
                                    .partition_point(|s| (s.len(), *s) < (digits.len(), digits));
                                Some(format!("{}$priv#{k}", escape_priv_marker(stem)))
                            } else {
                                None
                            };
                            if let Some(rendered) = rendered {
                                *text = rendered;
                            } else if let Cow::Owned(escaped) = escape_priv_marker(text) {
                                *text = escaped;
                            }
                        }
                        // A protected namespace generated for a helper class carries the same
                        // per-file ordinal stamp (`<stem>$<n>:<Class>`); counting per
                        // `(stem, class)` keeps distinct helper classes apart.
                        ns_kind::PROTECTED | ns_kind::STATIC_PROTECTED => {
                            let rendered = protected_stamp(text).map(|(stem, class, stamp)| {
                                let k = stamps[&(stem, class)]
                                    .partition_point(|s| (s.len(), *s) < (stamp.len(), stamp));
                                format!(
                                    "{}$priv#{k}:{}",
                                    escape_priv_marker(stem),
                                    escape_priv_marker(class)
                                )
                            });
                            if let Some(rendered) = rendered {
                                *text = rendered;
                            } else if let Cow::Owned(escaped) = escape_priv_marker(text) {
                                *text = escaped;
                            }
                        }
                        _ => {}
                    }
                }
            }
            if normalize_file_private && ns.kind == ns_kind::PRIVATE {
                if let Some(text) = &raw {
                    private_names.insert(idx, text.clone());
                }
            }
            pass1_raw.push(raw);
            pass1_version.push(version);
        }

        let mut canonical_private: HashMap<usize, String> = HashMap::new();
        if normalize_file_private && !self.scripts.is_empty() {
            let mut script_ns_owner: HashMap<usize, usize> = HashMap::new();
            let mut script_ns_shared: HashSet<usize> = HashSet::new();
            let mut script_ns_traits: HashMap<(usize, usize), Vec<(String, u8)>> = HashMap::new();
            for (si, script) in self.scripts.iter().enumerate() {
                for t in &script.traits {
                    if let Some(Multiname::QName { ns, .. }) =
                        (t.name != 0).then(|| self.constants.multinames.get(t.name)).flatten()
                    {
                        if *ns != 0
                            && !script_ns_shared.contains(ns)
                            && self
                                .constants
                                .namespaces
                                .get(*ns)
                                .is_some_and(|n| n.kind == ns_kind::PRIVATE)
                        {
                            match script_ns_owner.get(ns) {
                                None => {
                                    script_ns_owner.insert(*ns, si);
                                }
                                Some(&other) if other != si => {
                                    script_ns_owner.remove(ns);
                                    script_ns_shared.insert(*ns);
                                    continue;
                                }
                                Some(_) => {}
                            }
                            script_ns_traits
                                .entry((si, *ns))
                                .or_default()
                                .push((local_name(self, t.name), t.kind()));
                        }
                    }
                }
            }

            // Group by semantic identity: trait composition, pass-1 name and version char.
            // Namespace pool indices are deliberately not part of the key or order, so a
            // reordered pool assigns the same `$priv#s<k>` to the same semantic namespace.
            type ScriptGroupKey = (Vec<(String, u8)>, Option<String>, String);
            let mut script_groups: HashMap<String, BTreeMap<ScriptGroupKey, Vec<usize>>> = HashMap::new();
            for (ns_idx, si) in script_ns_owner {
                let mut public_classes: Vec<String> = Vec::new();
                let mut non_private_traits: Vec<(u8, String, String)> = Vec::new();
                for t in &self.scripts[si].traits {
                    let Some(Multiname::QName { ns, name, .. }) =
                        (t.name != 0).then(|| self.constants.multinames.get(t.name)).flatten()
                    else {
                        continue;
                    };
                    let is_non_private = *ns == 0
                        || self
                            .constants
                            .namespaces
                            .get(*ns)
                            .is_some_and(|n| n.kind != ns_kind::PRIVATE);
                    if !is_non_private {
                        continue;
                    }
                    let ns_text = if *ns == 0 {
                        ""
                    } else {
                        pass1_raw.get(*ns).and_then(Option::as_deref).unwrap_or("")
                    };
                    let local = self.str(*name);
                    if matches!(t.data, TraitData::Class { .. }) {
                        let key = if ns_text.is_empty() {
                            local.to_owned()
                        } else {
                            format!("{ns_text}:{local}")
                        };
                        public_classes.push(key);
                    }
                    non_private_traits.push((t.kind(), ns_text.to_owned(), local.to_owned()));
                }
                if non_private_traits.is_empty() {
                    continue;
                }
                let script_key = if !public_classes.is_empty() {
                    public_classes.sort_unstable();
                    public_classes.join(",")
                } else {
                    non_private_traits.sort_unstable();
                    non_private_traits
                        .into_iter()
                        .map(|(kind, ns, local)| {
                            if ns.is_empty() {
                                format!("{kind}:{local}")
                            } else {
                                format!("{kind}:{ns}:{local}")
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(",")
                };
                let mut trait_sigs = script_ns_traits.remove(&(si, ns_idx)).unwrap_or_default();
                trait_sigs.sort_unstable();
                script_groups
                    .entry(script_key)
                    .or_default()
                    .entry((trait_sigs, pass1_raw[ns_idx].clone(), pass1_version[ns_idx].clone()))
                    .or_default()
                    .push(ns_idx);
            }

            for (script_key, group) in script_groups {
                let escaped_script_key = escape_priv_marker(&script_key);
                for (k, (_, ns_indices)) in group.into_iter().enumerate() {
                    for ns_idx in ns_indices {
                        let version = &pass1_version[ns_idx];
                        let canonical_text = format!("{escaped_script_key}$priv#s{k}");
                        private_names.insert(ns_idx, canonical_text.clone());
                        pass1_raw[ns_idx] = Some(canonical_text.clone());
                        canonical_private.insert(
                            ns_idx,
                            format!("PrivateNamespace(\"{}{version}\")", escape_pcode(&canonical_text)),
                        );
                    }
                }
            }
        }

        if normalize_file_private && !self.instances.is_empty() {
            let mut excluded = HashSet::<usize>::new();
            for script in &self.scripts {
                for t in &script.traits {
                    if let Some(Multiname::QName { ns, .. }) = self.constants.multinames.get(t.name)
                    {
                        if *ns != 0
                            && self
                                .constants
                                .namespaces
                                .get(*ns)
                                .is_some_and(|n| n.kind == ns_kind::PRIVATE)
                        {
                            excluded.insert(*ns);
                        }
                    }
                }
            }
            for inst in &self.instances {
                if inst.name != 0 {
                    if let Some(Multiname::QName { ns, .. }) =
                        self.constants.multinames.get(inst.name)
                    {
                        if *ns != 0
                            && self
                                .constants
                                .namespaces
                                .get(*ns)
                                .is_some_and(|n| n.kind == ns_kind::PRIVATE)
                        {
                            excluded.insert(*ns);
                        }
                    }
                }
            }

            let mut ns_owner: HashMap<usize, usize> = HashMap::new();
            let mut ns_traits: HashMap<(usize, usize), Vec<(bool, u8, String)>> = HashMap::new();
            for (ci, inst) in self.instances.iter().enumerate() {
                let instance_traits = inst.traits.iter().map(|t| (false, t));
                let class_traits = self
                    .classes
                    .get(ci)
                    .into_iter()
                    .flat_map(|c| c.traits.iter().map(|t| (true, t)));
                for (is_static, t) in instance_traits.chain(class_traits) {
                    if let Some(Multiname::QName { ns, .. }) = self.constants.multinames.get(t.name)
                    {
                        if *ns != 0
                            && !excluded.contains(ns)
                            && self
                                .constants
                                .namespaces
                                .get(*ns)
                                .is_some_and(|n| n.kind == ns_kind::PRIVATE)
                        {
                            match ns_owner.get(ns) {
                                None => {
                                    ns_owner.insert(*ns, ci);
                                }
                                Some(&other) if other != ci => {
                                    ns_owner.remove(ns);
                                    excluded.insert(*ns);
                                    continue;
                                }
                                Some(_) => {}
                            }
                            ns_traits
                                .entry((ci, *ns))
                                .or_default()
                                .push((is_static, t.kind(), local_name(self, t.name)));
                        }
                    }
                }
            }

            // Same deterministic semantic grouping as script-owned namespaces; a reordered
            // pool must not change which namespace receives `$priv#c<k>`.
            type GroupKey = (Vec<(bool, u8, String)>, Option<String>, String);
            let mut groups: HashMap<String, BTreeMap<GroupKey, Vec<usize>>> = HashMap::new();
            for (ns_idx, ci) in ns_owner {
                let inst_mn = self.instances[ci].name;
                let Some(Multiname::QName { ns, name, .. }) =
                    (inst_mn != 0).then(|| self.constants.multinames.get(inst_mn)).flatten()
                else {
                    continue;
                };
                let ns_part = if *ns == 0 {
                    ""
                } else if let Some(ns_rec) = self.constants.namespaces.get(*ns) {
                    if ns_rec.kind == ns_kind::PRIVATE {
                        pass1_raw.get(*ns).and_then(Option::as_deref).unwrap_or("")
                    } else {
                        self.str(ns_rec.name)
                    }
                } else {
                    ""
                };
                let local = self.str(*name);
                let class_key = if ns_part.is_empty() {
                    local.to_owned()
                } else {
                    format!("{ns_part}:{local}")
                };
                let mut trait_sigs = ns_traits.remove(&(ci, ns_idx)).unwrap_or_default();
                trait_sigs.sort_unstable();
                groups
                    .entry(class_key)
                    .or_default()
                    .entry((trait_sigs, pass1_raw[ns_idx].clone(), pass1_version[ns_idx].clone()))
                    .or_default()
                    .push(ns_idx);
            }

            for (class_key, group) in groups {
                let escaped_class_key = escape_priv_marker(&class_key);
                for (k, (_, ns_indices)) in group.into_iter().enumerate() {
                    for ns_idx in ns_indices {
                        let version = &pass1_version[ns_idx];
                        let canonical_text = format!("{escaped_class_key}$priv#c{k}");
                        canonical_private.insert(
                            ns_idx,
                            format!("PrivateNamespace(\"{}{version}\")", escape_pcode(&canonical_text)),
                        );
                    }
                }
            }
        }

        // Keep full spelling (including trailing version char) in the ordinal bucket so
        // versioned and unversioned names stay distinct and pool-order independent. Raw caches
        // also preserve ordinals for non-private duplicates to match `ns_pcode`.
        let mut ns_ordinals: HashMap<(u8, StrRef<'_>), usize> = HashMap::new();
        for (idx, ns) in self.constants.namespaces.iter().enumerate().skip(1) {
            if let Some(canonical) = canonical_private.remove(&idx) {
                ns_strings.push(canonical);
                continue;
            }
            let sub = if !normalize_file_private || ns.kind == ns_kind::PRIVATE {
                let key = (ns.kind, str_ref(self, ns.name));
                let entry = ns_ordinals.entry(key).or_insert(0);
                let ord = *entry;
                *entry += 1;
                ord
            } else {
                0
            };
            let version = &pass1_version[idx];
            let name_part = match pass1_raw[idx] {
                Some(ref text) => format!("\"{}{version}\"", escape_pcode(text)),
                None => quoted(self, ns.name),
            };
            let sub_part = if sub > 0 { format!(",\"{sub}\"") } else { String::new() };
            let kind = ns_kind_name(ns.kind);
            let kind = if kind == "?" {
                Cow::Owned(format!("UnknownNamespaceKind(0x{:02x})", ns.kind))
            } else {
                Cow::Borrowed(kind)
            };
            ns_strings.push(format!("{kind}({name_part}{sub_part})"));
        }
        let mut references = vec![0u8; self.constants.ns_sets.len()];
        for name in &self.constants.multinames {
            if let Multiname::Multiname { ns_set, .. } | Multiname::MultinameL { ns_set, .. } = name {
                if let Some(count) = references.get_mut(*ns_set) {
                    *count = count.saturating_add(1);
                }
            }
        }
        let shared_sets = references.into_iter().enumerate().filter(|&(idx, count)| idx != 0 && count > 1)
            .map(|(idx, _)| (idx, [OnceLock::new(), OnceLock::new()])).collect();
        let ns_len = ns_strings.len();
        let mut oob_ns = HashMap::<usize, String>::new();
        let mut record_oob = |idx: usize| {
            if idx >= ns_len {
                oob_ns.entry(idx).or_insert_with(|| format!("Unknown({idx})"));
            }
        };
        for m in &self.constants.multinames {
            if let Multiname::QName { ns, .. } = m {
                record_oob(*ns);
            }
        }
        for set in &self.constants.ns_sets {
            for &ns in set {
                record_oob(ns);
            }
        }
        for inst in &self.instances {
            record_oob(inst.protected_ns);
        }
        let is_ns_value = |k: u8| matches!(k, 0x05 | 0x08 | 0x16..=0x1a);
        for m in &self.methods {
            for v in &m.optional {
                if is_ns_value(v.kind) {
                    record_oob(v.index);
                }
            }
        }
        for traits in self
            .scripts
            .iter()
            .map(|s| s.traits.as_slice())
            .chain(self.instances.iter().map(|i| i.traits.as_slice()))
            .chain(self.classes.iter().map(|c| c.traits.as_slice()))
            .chain(self.bodies.iter().map(|b| b.traits.as_slice()))
        {
            for t in traits {
                let value = match &t.data {
                    TraitData::Slot { value, .. } | TraitData::Const { value, .. } => value.as_ref(),
                    _ => None,
                };
                if let Some(v) = value.filter(|v| is_ns_value(v.kind)) {
                    record_oob(v.index);
                }
            }
        }
        NameCache { ns_strings, oob_ns, private_names, shared_sets }
    }
}

/// Canonical namespace and multiname text shared by the diff renderers.
#[derive(Debug, Clone)]
pub struct NameCache {
    ns_strings: Vec<String>,
    oob_ns: HashMap<usize, String>,
    private_names: HashMap<usize, String>,
    shared_sets: HashMap<usize, [OnceLock<String>; 2]>,
}

impl NameCache {
    /// Overrides canonical strings for specific namespace indices and resets cached
    /// namespace-set cells so they are rebuilt from the updated strings.
    pub(crate) fn set_ns_labels(&mut self, labels: &[(usize, String)]) {
        for &(idx, ref text) in labels {
            if let Some(slot) = self.ns_strings.get_mut(idx) {
                *slot = text.clone();
            }
        }
        if !labels.is_empty() {
            for cells in self.shared_sets.values_mut() {
                for cell in cells {
                    let _ = cell.take();
                }
            }
        }
    }

    pub(crate) fn private_name(&self, idx: usize) -> Option<&str> {
        self.private_names.get(&idx).map(String::as_str)
    }

    /// Canonical namespace text at `idx` in O(1) (`"null"` for `0`, `"Unknown(idx)"` for
    /// out-of-bounds indices referenced by this ABC, or `"Unknown"` otherwise; use [`Self::ns_cow`]
    /// when formatting arbitrary out-of-bounds indices).
    #[inline]
    pub fn ns(&self, idx: usize) -> &str {
        if let Some(s) = self.ns_strings.get(idx) {
            return s.as_str();
        }
        self.oob_ns.get(&idx).map_or("Unknown", String::as_str)
    }

    /// Deterministic 128-bit hash of the canonical namespace at `idx`.
    #[inline]
    pub fn ns_hash(&self, idx: usize) -> u128 {
        short(self.ns_cow(idx).as_bytes())
    }

    /// Canonical namespace text at `idx`, always formatting out-of-bounds indices as `Unknown(idx)`.
    pub fn ns_cow(&self, idx: usize) -> Cow<'_, str> {
        if let Some(s) = self.ns_strings.get(idx) {
            return Cow::Borrowed(s.as_str());
        }
        if let Some(s) = self.oob_ns.get(&idx) {
            return Cow::Borrowed(s.as_str());
        }
        Cow::Owned(format!("Unknown({idx})"))
    }

    /// Canonical namespace set text; sorts and deduplicates member namespace texts when `sort_set` is `true`.
    pub fn ns_set(&self, abc: &Abc, idx: usize, sort_set: bool) -> String {
        self.ns_set_ref(abc, idx, sort_set).into_owned()
    }

    fn ns_set_ref(&self, abc: &Abc, idx: usize, sort_set: bool) -> Cow<'_, str> {
        if let Some(entry) = self.shared_sets.get(&idx) {
            Cow::Borrowed(entry[usize::from(sort_set)].get_or_init(|| self.render_ns_set(abc, idx, sort_set)))
        } else {
            Cow::Owned(self.render_ns_set(abc, idx, sort_set))
        }
    }

    fn render_ns_set(&self, abc: &Abc, idx: usize, sort_set: bool) -> String {
        if idx == 0 {
            return "null".into();
        }
        let Some(set) = abc.constants.ns_sets.get(idx) else {
            return format!("Unknown({idx})");
        };
        let mut members: Vec<Cow<'_, str>> = set.iter().map(|&n| self.ns_cow(n)).collect();
        if sort_set {
            members.sort_unstable();
            members.dedup();
        }
        let mut out = String::with_capacity(2 + members.iter().map(|m| m.len() + 1).sum::<usize>());
        out.push('[');
        for (i, m) in members.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(m);
        }
        out.push(']');
        out
    }

    /// Deterministic 128-bit hash of the canonical namespace set at `idx`.
    pub fn ns_set_hash(&self, abc: &Abc, idx: usize, sort_set: bool) -> u128 {
        short(self.ns_set_ref(abc, idx, sort_set).as_bytes())
    }

    /// Canonical multiname text; propagates `sort_set` to any contained `ns_set`.
    pub fn multiname(&self, abc: &Abc, idx: usize, sort_set: bool) -> String {
        format_multiname(abc, idx, &|node| self.multiname_leaf(abc, node, sort_set))
    }

    fn multiname_leaf(&self, abc: &Abc, idx: usize, sort_set: bool) -> String {
        if idx == 0 {
            return "null".into();
        }
        let Some(m) = abc.constants.multinames.get(idx) else { return format!("Unknown({idx})"); };
        let kind = kind_name(m);
        match m {
            Multiname::QName { ns, name, .. } => format!("{kind}({},{})", self.ns_cow(*ns), quoted(abc, *name)),
            Multiname::RtqName { name, .. } => format!("{kind}({})", quoted(abc, *name)),
            Multiname::RtqNameL { .. } => format!("{kind}()"),
            Multiname::Multiname { name, ns_set, .. } => format!("{kind}({},{})", quoted(abc, *name), self.ns_set_ref(abc, *ns_set, sort_set)),
            Multiname::MultinameL { ns_set, .. } => format!("{kind}({})", self.ns_set_ref(abc, *ns_set, sort_set)),
            Multiname::TypeName { .. } => unreachable!("type names are expanded as graphs"),
        }
    }

    /// Deterministic 128-bit structural hash of the canonical multiname at `idx`.
    pub fn multiname_hash(&self, abc: &Abc, idx: usize, sort_set: bool) -> u128 {
        short(self.multiname(abc, idx, sort_set).as_bytes())
    }
}

/// Recursive `TypeName` expansion shared by the p-code and canonical spellings. `leaf`
/// formats one non-`TypeName` node; the depth and node-budget limits keep a malformed pool
/// from expanding forever, and `type_graph` takes over once they run out.
fn format_multiname(abc: &Abc, idx: usize, leaf: &impl Fn(usize) -> String) -> String {
    let mut budget = TYPE_NODE_BUDGET;
    format_multiname_depth(abc, idx, TYPE_DEPTH_LIMIT, &mut budget, leaf)
        .unwrap_or_else(|| type_graph(abc, idx, "TypeNameGraph[", leaf))
}

fn format_multiname_depth(
    abc: &Abc,
    idx: usize,
    remaining: u8,
    budget: &mut usize,
    leaf: &impl Fn(usize) -> String,
) -> Option<String> {
    *budget = budget.checked_sub(1)?;
    if let Some(Multiname::TypeName { name, params }) =
        abc.constants.multinames.get(idx).filter(|_| idx != 0)
    {
        if remaining == 0 || params.len() > *budget {
            return None;
        }
        let base = format_multiname_depth(abc, *name, remaining - 1, budget, leaf)?;
        let params = params
            .iter()
            .map(|&p| format_multiname_depth(abc, p, remaining - 1, budget, leaf))
            .collect::<Option<Vec<_>>>()?;
        return Some(format!("TypeName({base}<{}>)", params.join(",")));
    }
    Some(leaf(idx))
}

/// Graph fallback for cyclic/over-budget `TypeName` pools. Parameter index 0 is the pool's
/// wildcard `*`; it is rendered as a leaf `*` rather than an empty leaf or a dangling slot so
/// `TypeName(Vector<*>)` cannot collide with an all-empty graph, and `TypeName(@0<>)` never
/// collapses a two-parameter or wildcard-bearing graph into another shape.
fn type_graph(abc: &Abc, idx: usize, prefix: &str, leaf: impl Fn(usize) -> String) -> String {
    use std::fmt::Write;
    let mut nodes = vec![idx];
    let mut ids = HashMap::from([(idx, 0usize)]);
    let mut cursor = 0;
    let mut out = String::from(prefix);
    while let Some(&node) = nodes.get(cursor) {
        if cursor != 0 { out.push(','); }
        if let Some(Multiname::TypeName { name, params }) = abc.constants.multinames.get(node).filter(|_| node != 0) {
            let mut id = |key| *ids.entry(key).or_insert_with(|| { let id = nodes.len(); nodes.push(key); id });
            write!(out, "TypeName(@{}<", id(*name)).unwrap();
            for (i, &param) in params.iter().enumerate() {
                if i != 0 { out.push(','); }
                if param == 0 {
                    out.push('*');
                } else {
                    write!(out, "@{}", id(param)).unwrap();
                }
            }
            out.push_str(">)");
        } else {
            out.push_str(&leaf(node));
        }
        cursor += 1;
    }
    out.push(']');
    out
}

fn kind_name(m: &Multiname) -> &'static str {
    match m {
        Multiname::QName { attr: false, .. } => "QName",
        Multiname::QName { attr: true, .. } => "QNameA",
        Multiname::RtqName { attr: false, .. } => "RTQName",
        Multiname::RtqName { attr: true, .. } => "RTQNameA",
        Multiname::RtqNameL { attr: false } => "RTQNameL",
        Multiname::RtqNameL { attr: true } => "RTQNameLA",
        Multiname::Multiname { attr: false, .. } => "Multiname",
        Multiname::Multiname { attr: true, .. } => "MultinameA",
        Multiname::MultinameL { attr: false, .. } => "MultinameL",
        Multiname::MultinameL { attr: true, .. } => "MultinameLA",
        Multiname::TypeName { .. } => "TypeName",
    }
}

/// ECMAScript `Number.prototype.toString()` for doubles.
pub fn ecma_number(v: f64) -> String {
    if v.is_nan() {
        return "NaN".into();
    }
    if v.is_infinite() {
        return if v > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if v == 0.0 {
        return "0".into();
    }
    let neg = v < 0.0;
    let sci = format!("{:e}", v.abs());
    let (mant, exp) = sci.split_once('e').unwrap();
    let digits: String = mant.chars().filter(|c| c.is_ascii_digit()).collect();
    let k = digits.len() as i32;
    let n = exp.parse::<i32>().unwrap() + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let sign = if e >= 0 { "+" } else { "-" };
        if k == 1 { format!("{digits}e{sign}{}", e.abs()) } else { format!("{}.{}e{sign}{}", &digits[..1], &digits[1..], e.abs()) }
    };
    if neg { format!("-{body}") } else { body }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_like_javascript() {
        assert_eq!(ecma_number(1.0), "1");
        assert_eq!(ecma_number(0.5), "0.5");
        assert_eq!(ecma_number(-123.456), "-123.456");
        assert_eq!(ecma_number(1e21), "1e+21");
        assert_eq!(ecma_number(1e20), "100000000000000000000");
        assert_eq!(ecma_number(0.000001), "0.000001");
        assert_eq!(ecma_number(1e-7), "1e-7");
        assert_eq!(ecma_number(1.5e-7), "1.5e-7");
        assert_eq!(ecma_number(f64::NAN), "NaN");
    }

    #[test]
    fn pcode_escapes() {
        assert_eq!(escape_pcode(""), "");
        assert_eq!(escape_pcode("flash.display"), "flash.display");
        assert_eq!(escape_pcode("a\"b\n"), "a\\\"b\\n");
        assert_eq!(escape_pcode(&"x".repeat(20)), "x".repeat(20));
        assert_eq!(escape_pcode(&"x".repeat(21)), "\\{21}x");
        assert_eq!(escape_pcode(&"x".repeat(25)), "\\{25}x");
        assert_eq!(escape_pcode("héllo"), "héllo");
        assert_eq!(escape_pcode(&"é".repeat(21)), "\\{21}é");
    }

    #[test]
    fn ns_pcode_and_name_cache_canonicalize_namespaces() {
        use crate::abc::{Constants, Namespace};

        let mut abc = Abc::empty();
        abc.constants = Constants {
            strings: vec![
                String::new(),
                "Foo.as$101".into(),
                "Foo.as$102".into(),
                "dup".into(),
                "dup".into(),
                "flash.display".into(),
                "flash.display".into(),
            ],
            namespaces: vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PRIVATE, name: 1 },
                Namespace { kind: ns_kind::PRIVATE, name: 2 },
                Namespace { kind: ns_kind::PRIVATE, name: 3 },
                Namespace { kind: ns_kind::PRIVATE, name: 4 },
                Namespace { kind: ns_kind::PACKAGE, name: 5 },
                Namespace { kind: ns_kind::PACKAGE, name: 6 },
                Namespace { kind: ns_kind::PRIVATE, name: 0 },
                Namespace { kind: ns_kind::PRIVATE, name: 0 },
            ],
            ns_sets: vec![Vec::new(), vec![5, 3, 6], vec![3, 5]],
            multinames: vec![
                Multiname::QName { attr: false, ns: 0, name: 0 },
                Multiname::QName { attr: false, ns: 5, name: 3 },
                Multiname::QName { attr: false, ns: 6, name: 4 },
                Multiname::Multiname { attr: false, name: 3, ns_set: 1 },
                Multiname::Multiname { attr: false, name: 4, ns_set: 2 },
            ],
            ..Constants::default()
        };

        // Resolved string comparison preserves duplicate ordinals in raw p-code for all kinds,
        // while normalized diff collapses non-private duplicates.
        assert_eq!(ns_pcode(&abc, 3), "PrivateNamespace(\"dup\")");
        assert_eq!(ns_pcode(&abc, 4), "PrivateNamespace(\"dup\",\"1\")");
        assert_eq!(ns_pcode(&abc, 5), "PackageNamespace(\"flash.display\")");
        assert_eq!(ns_pcode(&abc, 6), "PackageNamespace(\"flash.display\",\"1\")");
        assert_eq!(ns_pcode(&abc, 7), "PrivateNamespace(null)");
        assert_eq!(ns_pcode(&abc, 8), "PrivateNamespace(null,\"1\")");

        let raw_cache = abc.build_name_cache(false);
        for i in 0..abc.constants.namespaces.len() {
            assert_eq!(raw_cache.ns(i), ns_pcode(&abc, i));
        }

        let norm_cache = abc.build_name_cache(true);
        assert_eq!(norm_cache.ns(1), "PrivateNamespace(\"Foo.as$priv#0\")");
        assert_eq!(norm_cache.ns(2), "PrivateNamespace(\"Foo.as$priv#1\")");
        assert_eq!(norm_cache.ns(3), "PrivateNamespace(\"dup\")");
        assert_eq!(norm_cache.ns(4), "PrivateNamespace(\"dup\",\"1\")");
        assert_eq!(norm_cache.ns(5), "PackageNamespace(\"flash.display\")");
        assert_eq!(norm_cache.ns(6), "PackageNamespace(\"flash.display\")");

        // Equivalent QNames across distinct pool indices produce identical text & hash.
        assert_eq!(norm_cache.multiname(&abc, 1, false), norm_cache.multiname(&abc, 2, false));
        assert_eq!(norm_cache.multiname_hash(&abc, 1, false), norm_cache.multiname_hash(&abc, 2, false));

        // Sorted & deduplicated ns_sets match regardless of raw pool order or duplicates.
        assert_eq!(
            norm_cache.ns_set(&abc, 1, true),
            "[PackageNamespace(\"flash.display\"),PrivateNamespace(\"dup\")]"
        );
        assert_eq!(norm_cache.ns_set(&abc, 1, true), norm_cache.ns_set(&abc, 2, true));
        assert_eq!(norm_cache.ns_set_hash(&abc, 1, true), norm_cache.ns_set_hash(&abc, 2, true));
        assert_eq!(norm_cache.multiname(&abc, 3, true), norm_cache.multiname(&abc, 4, true));
        assert_eq!(norm_cache.multiname_hash(&abc, 3, true), norm_cache.multiname_hash(&abc, 4, true));
        assert_ne!(norm_cache.ns_set(&abc, 1, false), norm_cache.ns_set(&abc, 2, false));
    }

    #[test]
    fn protected_file_private_ordinals_normalize_per_stem_and_class() {
        use crate::abc::{Constants, Namespace};

        let mut abc = Abc::empty();
        abc.constants = Constants {
            strings: vec![
                String::new(),
                "CacheManager.as$13:CacheManagerProtector".into(),
                "CacheManager.as$12:CacheManagerProtector".into(),
                "CacheManager.as$9:OtherProtector".into(),
                "plain.protected".into(),
            ],
            namespaces: vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PROTECTED, name: 1 },
                Namespace { kind: ns_kind::PROTECTED, name: 2 },
                Namespace { kind: ns_kind::STATIC_PROTECTED, name: 3 },
                Namespace { kind: ns_kind::PROTECTED, name: 4 },
            ],
            ..Constants::default()
        };

        let normalized = abc.build_name_cache(true);
        // References to two distinct definitions in one pool must stay distinguishable.
        assert_eq!(
            normalized.ns(1),
            "ProtectedNamespace(\"CacheManager.as$priv#1:CacheManagerProtector\")"
        );
        assert_ne!(normalized.ns(2), normalized.ns(1));
        // A different helper class keeps its own counter and never collides.
        assert_eq!(
            normalized.ns(3),
            "StaticProtectedNs(\"CacheManager.as$priv#0:OtherProtector\")"
        );
        assert_ne!(normalized.ns(3), normalized.ns(1));
        // A protected name without the `<stem>$<digits>:<Class>` shape stays verbatim.
        assert_eq!(normalized.ns(4), "ProtectedNamespace(\"plain.protected\")");

        // The raw cache keeps the stamped ordinals distinct.
        let raw = abc.build_name_cache(false);
        assert_eq!(raw.ns(1), ns_pcode(&abc, 1));
        assert_eq!(raw.ns(2), ns_pcode(&abc, 2));
        assert_ne!(raw.ns(1), raw.ns(2));
    }

    #[test]
    fn private_file_namespaces_rank_only_private_stamps_and_escape_source_markers() {
        use crate::abc::{Constants, Namespace};

        let mut abc = Abc::empty();
        abc.constants = Constants {
            strings: vec![
                String::new(),
                "File.as$1".into(),
                "File.as$2".into(),
                "File.as$3".into(),
                "File.as$priv#0".into(),
            ],
            namespaces: vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PRIVATE, name: 1 },
                Namespace { kind: ns_kind::PRIVATE, name: 2 },
                // A non-private namespace spelling the same stem must not affect private ranks.
                Namespace { kind: ns_kind::PACKAGE, name: 3 },
                Namespace { kind: ns_kind::PRIVATE, name: 4 },
            ],
            ..Constants::default()
        };

        let markers = private_file_namespaces(&abc);
        assert_eq!(markers.get("File.as$1").map(String::as_str), Some("File.as$priv#0"));
        assert_eq!(markers.get("File.as$2").map(String::as_str), Some("File.as$priv#1"));
        assert!(!markers.contains_key("File.as$3"));
        assert_eq!(
            markers.get("File.as$priv#0").map(String::as_str),
            Some("File.as$priv!#0")
        );
    }

    #[test]
    fn escape_priv_marker_is_injective_and_marker_free() {
        // No marker: borrowed, byte-identical.
        assert!(matches!(escape_priv_marker("Foo.as$123"), Cow::Borrowed("Foo.as$123")));
        assert_eq!(&*escape_priv_marker("Foo.as$priv#0"), "Foo.as$priv!#0");
        assert_eq!(&*escape_priv_marker("Foo.as$priv!#0"), "Foo.as$priv!!#0");
        assert_eq!(&*escape_priv_marker("Foo.as$priv!!#0"), "Foo.as$priv!!!#0");
        assert_eq!(&*escape_priv_marker("$priv#$priv!"), "$priv!#$priv!!");
        assert_eq!(&*escape_priv_marker("$priv"), "$priv");
        for text in ["Foo.as$priv#0", "Foo.as$priv!#0", "Foo.as$priv!!#0", "$priv#$priv!"] {
            let escaped = escape_priv_marker(text);
            // A source name can never spell a generated marker once escaped...
            assert!(!escaped.contains("$priv#"), "{text} -> {escaped}");
            // ...and the escaped forms stay pairwise distinct, so the mapping is injective.
            assert_ne!(&*escaped, text, "{text}");
        }
    }

    #[test]
    fn protected_priv_marker_escape_never_collides_with_a_generated_ordinal() {
        use crate::abc::{Constants, Namespace};

        let mut abc = Abc::empty();
        abc.constants = Constants {
            strings: vec![
                String::new(),
                "Foo.as$123:Helper".into(),
                "Foo.as$priv#0:Helper".into(),
                "Foo.as$priv!#0:Helper".into(),
            ],
            namespaces: vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PROTECTED, name: 1 },
                Namespace { kind: ns_kind::PROTECTED, name: 2 },
                Namespace { kind: ns_kind::PROTECTED, name: 3 },
                Namespace { kind: ns_kind::STATIC_PROTECTED, name: 1 },
                Namespace { kind: ns_kind::STATIC_PROTECTED, name: 2 },
                Namespace { kind: ns_kind::STATIC_PROTECTED, name: 3 },
            ],
            ..Constants::default()
        };

        let normalized = abc.build_name_cache(true);
        // The generated marker keeps its exact spelling...
        assert_eq!(normalized.ns(1), "ProtectedNamespace(\"Foo.as$priv#0:Helper\")");
        // ...while a literal name that already spelled it is escaped instead of colliding.
        assert_eq!(normalized.ns(2), "ProtectedNamespace(\"Foo.as$priv!#0:Helper\")");
        assert_eq!(normalized.ns(3), "ProtectedNamespace(\"Foo.as$priv!!#0:Helper\")");
        for (i, j) in [(1, 2), (1, 3), (2, 3)] {
            assert_ne!(normalized.ns(i), normalized.ns(j), "protected {i} vs {j}");
            assert_ne!(normalized.ns_hash(i), normalized.ns_hash(j), "protected hash {i} vs {j}");
        }
        assert_eq!(normalized.ns(4), "StaticProtectedNs(\"Foo.as$priv#0:Helper\")");
        assert_eq!(normalized.ns(5), "StaticProtectedNs(\"Foo.as$priv!#0:Helper\")");
        assert_eq!(normalized.ns(6), "StaticProtectedNs(\"Foo.as$priv!!#0:Helper\")");
        for (i, j) in [(4, 5), (4, 6), (5, 6)] {
            assert_ne!(normalized.ns(i), normalized.ns(j), "static protected {i} vs {j}");
            assert_ne!(normalized.ns_hash(i), normalized.ns_hash(j), "static protected hash {i} vs {j}");
        }

        // Without normalization every name stays byte-identical to the raw p-code.
        let raw = abc.build_name_cache(false);
        for index in 1..abc.constants.namespaces.len() {
            assert_eq!(raw.ns(index), ns_pcode(&abc, index), "raw ns {index}");
        }
    }

    #[test]
    fn private_priv_marker_escape_never_collides_with_a_generated_ordinal() {
        use crate::abc::{Constants, Namespace};

        let mut abc = Abc::empty();
        abc.constants = Constants {
            strings: vec![
                String::new(),
                "Foo.as$123".into(),
                "Foo.as$priv#0".into(),
                "Foo.as$priv!#0".into(),
            ],
            namespaces: vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PRIVATE, name: 1 },
                Namespace { kind: ns_kind::PRIVATE, name: 2 },
                Namespace { kind: ns_kind::PRIVATE, name: 3 },
            ],
            ..Constants::default()
        };

        let normalized = abc.build_name_cache(true);
        assert_eq!(normalized.ns(1), "PrivateNamespace(\"Foo.as$priv#0\")");
        assert_eq!(normalized.ns(2), "PrivateNamespace(\"Foo.as$priv!#0\")");
        assert_eq!(normalized.ns(3), "PrivateNamespace(\"Foo.as$priv!!#0\")");
        for (i, j) in [(1, 2), (1, 3), (2, 3)] {
            assert_ne!(normalized.ns(i), normalized.ns(j), "private {i} vs {j}");
            assert_ne!(normalized.ns_hash(i), normalized.ns_hash(j), "private hash {i} vs {j}");
        }
        assert_eq!(normalized.private_name(1), Some("Foo.as$priv#0"));
        assert_eq!(normalized.private_name(2), Some("Foo.as$priv!#0"));
        assert_eq!(normalized.private_name(3), Some("Foo.as$priv!!#0"));

        let raw = abc.build_name_cache(false);
        for index in 1..abc.constants.namespaces.len() {
            assert_eq!(raw.ns(index), ns_pcode(&abc, index), "raw ns {index}");
            assert_eq!(raw.private_name(index), None, "raw private {index}");
        }
    }

    #[test]
    fn priv_marker_in_the_stem_is_escaped_too() {
        use crate::abc::{Constants, Namespace};

        let mut abc = Abc::empty();
        abc.constants = Constants {
            strings: vec![
                String::new(),
                "Foo$priv#0.as$123:Helper".into(),
                "Foo$priv!#0.as$priv#0:Helper".into(),
            ],
            namespaces: vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PROTECTED, name: 1 },
                Namespace { kind: ns_kind::PROTECTED, name: 2 },
            ],
            ..Constants::default()
        };

        let normalized = abc.build_name_cache(true);
        // The stem's literal `$priv#` is escaped, so only the generated marker survives verbatim.
        assert_eq!(normalized.ns(1), "ProtectedNamespace(\"Foo$priv!#0.as$priv#0:Helper\")");
        // The literal name of the same shape is escaped in both halves instead of matching it.
        assert_eq!(
            normalized.ns(2),
            "ProtectedNamespace(\"Foo$priv!!#0.as$priv!#0:Helper\")"
        );
        assert_ne!(normalized.ns(1), normalized.ns(2));

        let raw = abc.build_name_cache(false);
        assert_eq!(raw.ns(1), ns_pcode(&abc, 1));
        assert_eq!(raw.ns(2), ns_pcode(&abc, 2));
    }

    #[test]
    fn protected_ordinals_are_independent_across_stems_and_pool_order() {
        use crate::abc::{Constants, Namespace};

        fn normalized(stamps: &[&str]) -> Vec<String> {
            let mut abc = Abc::empty();
            abc.constants = Constants {
                strings: std::iter::once(String::new())
                    .chain(stamps.iter().map(|s| (*s).to_owned()))
                    .collect(),
                namespaces: std::iter::once(Namespace { kind: 0, name: 0 })
                    .chain((1..=stamps.len()).map(|name| Namespace { kind: ns_kind::PROTECTED, name }))
                    .collect(),
                ..Constants::default()
            };
            (1..=stamps.len()).map(|index| abc.build_name_cache(true).ns(index).to_owned()).collect()
        }

        let first = normalized(&[
            "Foo.as$31:Main",
            "Bar.as$4:Main",
            "Foo.as$30:Helper",
            "Foo.as$29:Main",
            "Bar.as$3:Helper",
        ]);
        assert_eq!(
            first,
            [
                "ProtectedNamespace(\"Foo.as$priv#1:Main\")",
                "ProtectedNamespace(\"Bar.as$priv#0:Main\")",
                "ProtectedNamespace(\"Foo.as$priv#0:Helper\")",
                "ProtectedNamespace(\"Foo.as$priv#0:Main\")",
                "ProtectedNamespace(\"Bar.as$priv#0:Helper\")",
            ]
        );

        let reordered = normalized(&[
            "Bar.as$3:Helper",
            "Foo.as$30:Helper",
            "Bar.as$4:Main",
            "Foo.as$31:Main",
            "Foo.as$29:Main",
        ]);
        assert_eq!(reordered[3], first[0]);
        assert_eq!(reordered[2], first[1]);
        assert_eq!(reordered[1], first[2]);
        assert_eq!(reordered[4], first[3]);
        assert_eq!(reordered[0], first[4]);
    }

    #[test]
    fn private_ordinals_preserve_version_char_across_order_and_match_ns_pcode() {
        use crate::abc::{Constants, Namespace};

        let make = |order: [usize; 2]| {
            let mut abc = Abc::empty();
            abc.constants = Constants {
                strings: vec![String::new(), "dup\u{e000}".into(), "dup".into()],
                namespaces: vec![
                    Namespace { kind: 0, name: 0 },
                    Namespace { kind: ns_kind::PRIVATE, name: order[0] },
                    Namespace { kind: ns_kind::PRIVATE, name: order[1] },
                    Namespace { kind: ns_kind::PRIVATE, name: 1 },
                    Namespace { kind: ns_kind::PRIVATE, name: 0 },
                    Namespace { kind: ns_kind::PRIVATE, name: 0 },
                    Namespace { kind: ns_kind::PRIVATE, name: 99 },
                ],
                ..Constants::default()
            };
            abc
        };
        let abc = make([1, 2]);
        assert_eq!(ns_pcode(&abc, 1), "PrivateNamespace(\"dup\\ue000\")");
        assert_eq!(ns_pcode(&abc, 2), "PrivateNamespace(\"dup\")");
        assert_eq!(ns_pcode(&abc, 3), "PrivateNamespace(\"dup\\ue000\",\"1\")");
        assert_eq!(ns_pcode(&abc, 4), "PrivateNamespace(null)");
        assert_eq!(ns_pcode(&abc, 5), "PrivateNamespace(null,\"1\")");
        assert_eq!(ns_pcode(&abc, 6), "PrivateNamespace(Unknown(99))");

        let swapped = make([2, 1]);
        for normalize in [false, true] {
            let names = abc.build_name_cache(normalize);
            let swapped_names = swapped.build_name_cache(normalize);
            for index in 1..abc.constants.namespaces.len() {
                assert_eq!(names.ns(index), ns_pcode(&abc, index));
            }
            // Swapping versioned and unversioned private namespaces preserves both text and hash.
            assert_eq!(names.ns(1), swapped_names.ns(2));
            assert_eq!(names.ns_hash(1), swapped_names.ns_hash(2));
            assert_eq!(names.ns(2), swapped_names.ns(1));
            assert_eq!(names.ns_hash(2), swapped_names.ns_hash(1));
        }
    }

    #[test]
    fn type_names_bound_expansion_and_expose_cycles_as_graphs() {
        use crate::abc::Constants;

        let mut abc = Abc::empty();
        abc.constants = Constants {
            strings: vec![String::new(), "Vector".into()],
            namespaces: vec![crate::abc::Namespace { kind: 0, name: 0 }],
            multinames: vec![
                Multiname::QName { attr: false, ns: 0, name: 1 },
                Multiname::TypeName { name: 0, params: vec![0] },
            ],
            ..Constants::default()
        };
        assert_eq!(local_name(&abc, 1), "Vector.<*>");
        assert_eq!(multiname_pcode(&abc, 1), "TypeName(null<null>)");

        // A self-reference must never enter another recursive call tree.
        abc.constants.multinames[1] = Multiname::TypeName { name: 1, params: vec![1] };
        assert_eq!(local_name(&abc, 1), "LocalNameGraph[TypeName(@0<@0>)]");
        assert_eq!(multiname_pcode(&abc, 1), "Unknown(1)");
        assert_eq!(abc.build_name_cache(false).multiname(&abc, 1, false), "TypeNameGraph[TypeName(@0<@0>)]");

        let mut deep = Abc::empty();
        deep.constants.multinames.push(Multiname::QName { attr: false, ns: 0, name: 0 });
        for _ in 0..=TYPE_DEPTH_LIMIT {
            let name = deep.constants.multinames.len() - 1;
            deep.constants.multinames.push(Multiname::TypeName { name, params: vec![] });
        }
        let at_limit = deep.constants.multinames.len() - 2;
        let past_limit = deep.constants.multinames.len() - 1;
        let raw_deep = deep.build_name_cache(false);
        // At exact TYPE_DEPTH_LIMIT (17), all three expand inline and p-code agrees with NameCache.
        assert!(!local_name(&deep, at_limit).starts_with("LocalNameGraph["));
        assert!(multiname_pcode(&deep, at_limit).starts_with("TypeName("));
        assert_eq!(raw_deep.multiname(&deep, at_limit, false), multiname_pcode(&deep, at_limit));
        // One level deeper (18), all three cross the budget together.
        assert!(local_name(&deep, past_limit).starts_with("LocalNameGraph["));
        assert_eq!(multiname_pcode(&deep, past_limit), format!("Unknown({past_limit})"));
        assert!(raw_deep.multiname(&deep, past_limit, false).starts_with("TypeNameGraph["));

        abc.constants.multinames[1] = Multiname::TypeName { name: 0, params: vec![0; TYPE_NODE_BUDGET] };
        assert!(local_name(&abc, 1).starts_with("LocalNameGraph["));
        assert_eq!(multiname_pcode(&abc, 1), "Unknown(1)");
        assert!(abc.build_name_cache(false).multiname(&abc, 1, false).starts_with("TypeNameGraph["));
    }

    #[test]
    fn type_graph_fallback_preserves_wildcards_and_parameter_composition() {
        use crate::abc::Constants;

        let mut abc = Abc::empty();
        abc.constants = Constants {
            strings: vec![String::new(), "Box".into(), "Map".into(), "empty".into()],
            namespaces: vec![crate::abc::Namespace { kind: 0, name: 0 }],
            multinames: vec![
                Multiname::QName { attr: false, ns: 0, name: 0 },
                Multiname::QName { attr: false, ns: 0, name: 1 },
                Multiname::QName { attr: false, ns: 0, name: 2 },
                Multiname::QName { attr: false, ns: 0, name: 3 },
                // 4: cyclic Box with a single wildcard parameter.
                Multiname::TypeName { name: 4, params: vec![0] },
                // 5: cyclic Box with no parameters (must differ from wildcard composition).
                Multiname::TypeName { name: 5, params: vec![] },
                // 6: cyclic Box with wildcard and a QName parameter.
                Multiname::TypeName { name: 6, params: vec![0, 3] },
                // 7: cyclic Box with the same parameters in reverse order.
                Multiname::TypeName { name: 7, params: vec![3, 0] },
                // 8: cyclic TypeName whose base is the null multiname, with a wildcard param.
                Multiname::TypeName { name: 0, params: vec![0] },
                // 9: cyclic Box with two wildcards and a nested concrete parameter.
                Multiname::TypeName { name: 9, params: vec![0, 0, 1] },
            ],
            ..Constants::default()
        };

        let wildcard = local_name(&abc, 4);
        let none = local_name(&abc, 5);
        assert_eq!(wildcard, "LocalNameGraph[TypeName(@0<*>)]");
        assert_eq!(none, "LocalNameGraph[TypeName(@0<>)]");
        assert_ne!(wildcard, none, "a wildcard parameter must not look like no parameters");

        let mixed = local_name(&abc, 6);
        let reversed = local_name(&abc, 7);
        let two_wild = local_name(&abc, 9);
        assert_eq!(mixed, "LocalNameGraph[TypeName(@0<*,@1>),empty]");
        assert_eq!(reversed, "LocalNameGraph[TypeName(@0<@1,*>),empty]");
        assert_ne!(mixed, reversed, "parameter order is part of the type composition");
        assert_eq!(two_wild, "LocalNameGraph[TypeName(@0<*,*,@1>),Box]");
        assert_ne!(mixed, two_wild);

        // A null multiname base stays empty in local-name form while the wildcard parameter
        // remains `*`; the canonical multiname spelling keeps `null` for both slots.
        assert_eq!(local_name(&abc, 8), ".<*>");
        assert_eq!(
            abc.build_name_cache(false).multiname(&abc, 8, false),
            "TypeName(null<null>)"
        );
    }

    #[test]
    fn pcode_and_canonical_multinames_agree_within_the_shared_budget() {
        use crate::abc::{Constants, Namespace};
        let mut abc = Abc::empty();
        abc.constants = Constants {
            strings: vec![
                String::new(),
                "Vector".into(),
                "int".into(),
                "Vector.<int>".into(),
                "dup".into(),
                "dup\u{e000}".into(),
            ],
            namespaces: vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PRIVATE, name: 4 },
                Namespace { kind: ns_kind::PRIVATE, name: 5 },
                Namespace { kind: ns_kind::PACKAGE, name: 4 },
            ],
            ns_sets: vec![Vec::new(), vec![1], vec![1, 3], vec![1, 3, 1]],
            multinames: vec![
                Multiname::QName { attr: false, ns: 3, name: 1 },      // Vector
                Multiname::QName { attr: false, ns: 3, name: 2 },      // int
                Multiname::Multiname { attr: false, name: 3, ns_set: 2 },
                Multiname::MultinameL { attr: true, ns_set: 3 },
                Multiname::RtqName { attr: false, name: 2 },
                Multiname::RtqNameL { attr: true },
                Multiname::TypeName { name: 0, params: vec![0] },
                Multiname::TypeName { name: 3, params: vec![0, 1] },
                Multiname::TypeName { name: 7, params: vec![6, 0] },  // nested Vector
                Multiname::TypeName { name: 9, params: vec![9] },     // malformed self reference
                Multiname::TypeName { name: 0, params: vec![0; TYPE_NODE_BUDGET] },
            ],
            ..Constants::default()
        };
        // A deep chain that exceeds TYPE_DEPTH_LIMIT, appended last.
        let mut deep_index = 1;
        for _ in 0..=TYPE_DEPTH_LIMIT {
            abc.constants.multinames.push(Multiname::TypeName { name: deep_index, params: vec![] });
            deep_index = abc.constants.multinames.len() - 1;
        }
        let cache = abc.build_name_cache(false);
        for index in 0..deep_index {
            if matches!(index, 9 | 10) {
                assert_eq!(multiname_pcode(&abc, index), format!("Unknown({index})"));
                assert!(cache.multiname(&abc, index, false).starts_with("TypeNameGraph["));
                continue;
            }
            assert_eq!(
                multiname_pcode(&abc, index),
                cache.multiname(&abc, index, false),
                "multiname {index}"
            );
        }
        assert_eq!(multiname_pcode(&abc, deep_index), format!("Unknown({deep_index})"));
        assert!(cache.multiname(&abc, deep_index, false).starts_with("TypeNameGraph["));
    }

    #[test]
    fn private_file_private_helper_stamps_normalize_per_stem_and_class() {
        use crate::abc::{Constants, Namespace};

        let make = |stamp: &str| {
            let mut abc = Abc::empty();
            abc.constants = Constants {
                strings: vec![String::new(), format!("Foo.as${stamp}:Helper")],
                namespaces: vec![
                    Namespace { kind: 0, name: 0 },
                    Namespace { kind: ns_kind::PRIVATE, name: 1 },
                ],
                ..Constants::default()
            };
            abc
        };

        let a = make("482");
        let b = make("472");
        let norm_a = a.build_name_cache(true);
        let norm_b = b.build_name_cache(true);
        assert_eq!(norm_a.ns(1), "PrivateNamespace(\"Foo.as$priv#0:Helper\")");
        assert_eq!(norm_a.ns(1), norm_b.ns(1));
        assert_eq!(norm_a.ns_hash(1), norm_b.ns_hash(1));
        assert_eq!(a.build_name_cache(false).ns(1), "PrivateNamespace(\"Foo.as$482:Helper\")");
        assert_eq!(b.build_name_cache(false).ns(1), "PrivateNamespace(\"Foo.as$472:Helper\")");

        // Multiple stamps and literal marker text in one pool remain pairwise distinct and
        // share ranking across PRIVATE and PROTECTED namespaces.
        let mut mixed = Abc::empty();
        mixed.constants = Constants {
            strings: vec![
                String::new(),
                "Foo.as$482:Helper".into(),
                "Foo.as$472:Helper".into(),
                "Foo.as$priv#0:Helper".into(),
            ],
            namespaces: vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PRIVATE, name: 1 },
                Namespace { kind: ns_kind::PROTECTED, name: 2 },
                Namespace { kind: ns_kind::PRIVATE, name: 3 },
            ],
            ..Constants::default()
        };
        let norm = mixed.build_name_cache(true);
        assert_eq!(norm.ns(1), "PrivateNamespace(\"Foo.as$priv#1:Helper\")");
        assert_eq!(norm.ns(2), "ProtectedNamespace(\"Foo.as$priv#0:Helper\")");
        assert_eq!(norm.ns(3), "PrivateNamespace(\"Foo.as$priv!#0:Helper\")");
        assert_ne!(norm.ns(1), norm.ns(3));
        assert_eq!(mixed.build_name_cache(false).ns(1), ns_pcode(&mixed, 1));
    }

    #[test]
    fn class_owned_private_namespaces_canonicalize_across_spellings_and_ordinals() {
        use crate::abc::{Class, Constants, Instance, Namespace, Script, Trait, TraitData};

        fn build_class_abc(
            extra_leading_null_priv: usize,
            priv_name: Option<&str>,
            helper_stamp: &str,
        ) -> (Abc, usize, usize, usize, usize) {
            let mut abc = Abc::empty();
            let mut strings = vec![
                String::new(),
                "pkg".into(),
                "MyClass".into(),
                "secret".into(),
                "count".into(),
                format!("File.as${helper_stamp}"),
                "Helper".into(),
                "assist".into(),
            ];
            let priv_str_idx = match priv_name {
                Some(name) => {
                    strings.push(name.to_owned());
                    strings.len() - 1
                }
                None => 0,
            };
            let mut namespaces = vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PACKAGE, name: 1 }, // 1: PackageNamespace("pkg")
                Namespace { kind: ns_kind::PRIVATE, name: 5 }, // 2: file-private script ns
            ];
            for _ in 0..extra_leading_null_priv {
                namespaces.push(Namespace { kind: ns_kind::PRIVATE, name: 0 });
            }
            let class_priv_ns = namespaces.len();
            namespaces.push(Namespace { kind: ns_kind::PRIVATE, name: priv_str_idx });
            let helper_priv_ns = namespaces.len();
            let helper_priv_str = match priv_name {
                Some(_) => {
                    strings.push(format!("File.as${helper_stamp}:Helper"));
                    strings.len() - 1
                }
                None => 0,
            };
            namespaces.push(Namespace { kind: ns_kind::PRIVATE, name: helper_priv_str });

            let multinames = vec![
                Multiname::QName { attr: false, ns: 0, name: 0 },
                Multiname::QName { attr: false, ns: 1, name: 2 }, // 1: pkg:MyClass
                Multiname::QName { attr: false, ns: class_priv_ns, name: 3 }, // 2: secret
                Multiname::QName { attr: false, ns: class_priv_ns, name: 4 }, // 3: count
                Multiname::QName { attr: false, ns: 2, name: 6 }, // 4: File.as$N:Helper
                Multiname::QName { attr: false, ns: helper_priv_ns, name: 7 }, // 5: assist
            ];
            abc.constants = Constants {
                strings,
                namespaces,
                multinames,
                ..Constants::default()
            };
            abc.instances = vec![
                Instance {
                    name: 1,
                    super_name: 0,
                    flags: 0,
                    protected_ns: 0,
                    interfaces: vec![],
                    iinit: 0,
                    traits: vec![Trait {
                        name: 2,
                        attrs: 0,
                        data: TraitData::Method { disp_id: 0, method: 0 },
                        metadata: vec![],
                    }],
                },
                Instance {
                    name: 4,
                    super_name: 0,
                    flags: 0,
                    protected_ns: 0,
                    interfaces: vec![],
                    iinit: 0,
                    traits: vec![Trait {
                        name: 5,
                        attrs: 0,
                        data: TraitData::Method { disp_id: 0, method: 0 },
                        metadata: vec![],
                    }],
                },
            ];
            abc.classes = vec![
                Class {
                    cinit: 0,
                    traits: vec![Trait {
                        name: 3,
                        attrs: 0,
                        data: TraitData::Slot { slot_id: 0, type_name: 0, value: None },
                        metadata: vec![],
                    }],
                },
                Class { cinit: 0, traits: vec![] },
            ];
            abc.scripts = vec![Script {
                init: 0,
                traits: vec![
                    Trait {
                        name: 1,
                        attrs: 0,
                        data: TraitData::Class { slot_id: 0, class: 0 },
                        metadata: vec![],
                    },
                    Trait {
                        name: 4,
                        attrs: 0,
                        data: TraitData::Class { slot_id: 0, class: 1 },
                        metadata: vec![],
                    },
                ],
            }];
            (abc, class_priv_ns, helper_priv_ns, 2, 5)
        }

        let (named_abc, named_ns, named_helper_ns, named_mn, named_helper_mn) =
            build_class_abc(0, Some("pkg:MyClass"), "482");
        let (stripped_abc, stripped_ns, stripped_helper_ns, stripped_mn, stripped_helper_mn) =
            build_class_abc(4, None, "472");

        let norm_named = named_abc.build_name_cache(true);
        let norm_stripped = stripped_abc.build_name_cache(true);

        // Public class private namespace canonicalizes identically across named vs null-at-ordinal.
        assert_eq!(norm_named.ns(named_ns), "PrivateNamespace(\"pkg:MyClass$priv#c0\")");
        assert_eq!(norm_named.ns(named_ns), norm_stripped.ns(stripped_ns));
        assert_eq!(norm_named.ns_hash(named_ns), norm_stripped.ns_hash(stripped_ns));
        assert_eq!(
            norm_named.multiname(&named_abc, named_mn, true),
            norm_stripped.multiname(&stripped_abc, stripped_mn, true)
        );
        assert_eq!(
            norm_named.multiname_hash(&named_abc, named_mn, true),
            norm_stripped.multiname_hash(&stripped_abc, stripped_mn, true)
        );

        // File-private script namespace is anchored to the script's public class (`pkg:MyClass`),
        // and the helper class's member private namespace inherits that canonical script prefix.
        assert_eq!(norm_named.ns(2), "PrivateNamespace(\"pkg:MyClass$priv#s0\")");
        assert_eq!(norm_stripped.ns(2), "PrivateNamespace(\"pkg:MyClass$priv#s0\")");
        assert_eq!(norm_named.private_name(2), Some("pkg:MyClass$priv#s0"));
        assert_eq!(norm_stripped.private_name(2), Some("pkg:MyClass$priv#s0"));
        assert_eq!(
            norm_named.ns(named_helper_ns),
            "PrivateNamespace(\"pkg:MyClass$priv!#s0:Helper$priv#c0\")"
        );
        assert_eq!(norm_named.ns(named_helper_ns), norm_stripped.ns(stripped_helper_ns));
        assert_eq!(
            norm_named.multiname_hash(&named_abc, named_helper_mn, true),
            norm_stripped.multiname_hash(&stripped_abc, stripped_helper_mn, true)
        );

        // Unnormalized (raw) cache remains completely raw.
        let raw_named = named_abc.build_name_cache(false);
        let raw_stripped = stripped_abc.build_name_cache(false);
        assert_eq!(raw_named.ns(named_ns), "PrivateNamespace(\"pkg:MyClass\")");
        assert_eq!(raw_stripped.ns(stripped_ns), "PrivateNamespace(null,\"4\")");
        assert_eq!(raw_named.ns(named_helper_ns), "PrivateNamespace(\"File.as$482:Helper\")");
        assert_eq!(raw_stripped.ns(stripped_helper_ns), "PrivateNamespace(null,\"5\")");

        // Two distinct private namespaces owned by one class stay distinct and pool-order-independent.
        let mut two_ns = Abc::empty();
        two_ns.constants = Constants {
            strings: vec![String::new(), "pkg".into(), "Dual".into(), "alpha".into(), "beta".into()],
            namespaces: vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PACKAGE, name: 1 },
                Namespace { kind: ns_kind::PRIVATE, name: 0 }, // owns "beta"
                Namespace { kind: ns_kind::PRIVATE, name: 0 }, // owns "alpha"
            ],
            multinames: vec![
                Multiname::QName { attr: false, ns: 0, name: 0 },
                Multiname::QName { attr: false, ns: 1, name: 2 },
                Multiname::QName { attr: false, ns: 2, name: 4 },
                Multiname::QName { attr: false, ns: 3, name: 3 },
            ],
            ..Constants::default()
        };
        two_ns.instances.push(Instance {
            name: 1,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit: 0,
            traits: vec![
                Trait { name: 2, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] },
                Trait { name: 3, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] },
            ],
        });
        let dual_norm = two_ns.build_name_cache(true);
        // "alpha" sorts before "beta", regardless of pool index (3 vs 2).
        assert_eq!(dual_norm.ns(3), "PrivateNamespace(\"pkg:Dual$priv#c0\")");
        assert_eq!(dual_norm.ns(2), "PrivateNamespace(\"pkg:Dual$priv#c1\")");
        assert_ne!(dual_norm.ns(2), dual_norm.ns(3));

        // A private namespace shared across two classes is excluded from class-owned canonicalization.
        let mut shared = Abc::empty();
        shared.constants = Constants {
            strings: vec![String::new(), "pkg".into(), "A".into(), "B".into(), "shared_ns".into(), "x".into()],
            namespaces: vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PACKAGE, name: 1 },
                Namespace { kind: ns_kind::PRIVATE, name: 4 },
            ],
            multinames: vec![
                Multiname::QName { attr: false, ns: 0, name: 0 },
                Multiname::QName { attr: false, ns: 1, name: 2 },
                Multiname::QName { attr: false, ns: 1, name: 3 },
                Multiname::QName { attr: false, ns: 2, name: 5 },
            ],
            ..Constants::default()
        };
        shared.instances = vec![
            Instance {
                name: 1,
                super_name: 0,
                flags: 0,
                protected_ns: 0,
                interfaces: vec![],
                iinit: 0,
                traits: vec![Trait { name: 3, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] }],
            },
            Instance {
                name: 2,
                super_name: 0,
                flags: 0,
                protected_ns: 0,
                interfaces: vec![],
                iinit: 0,
                traits: vec![Trait { name: 3, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] }],
            },
        ];
        assert_eq!(shared.build_name_cache(true).ns(2), "PrivateNamespace(\"shared_ns\")");
    }

    #[test]
    fn script_owned_file_private_namespaces_canonicalize_across_release_builds() {
        use crate::abc::{Class, Constants, Instance, Namespace, Script, Trait, TraitData};

        let make_host_and_helper = |release_stripped: bool, extra_nulls: usize| {
            let mut abc = Abc::empty();
            let mut strings = vec![
                String::new(),
                "pkg".into(),
                "Host".into(),
                "Helper".into(),
                "onLoaded".into(),
            ];
            let mut namespaces = vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PACKAGE, name: 1 },
            ];
            for _ in 0..extra_nulls {
                namespaces.push(Namespace { kind: ns_kind::PRIVATE, name: 0 });
            }
            let script_priv_str = if release_stripped {
                0
            } else {
                strings.push("Host.as$482".into());
                strings.len() - 1
            };
            let script_priv_ns = namespaces.len();
            namespaces.push(Namespace { kind: ns_kind::PRIVATE, name: script_priv_str });

            let helper_member_str = if release_stripped {
                0
            } else {
                strings.push("Host.as$482:Helper".into());
                strings.len() - 1
            };
            let helper_member_ns = namespaces.len();
            namespaces.push(Namespace { kind: ns_kind::PRIVATE, name: helper_member_str });

            let multinames = vec![
                Multiname::QName { attr: false, ns: 0, name: 0 },
                Multiname::QName { attr: false, ns: 1, name: 2 }, // 1: pkg:Host
                Multiname::QName { attr: false, ns: script_priv_ns, name: 3 }, // 2: Helper
                Multiname::QName { attr: false, ns: helper_member_ns, name: 4 }, // 3: onLoaded
            ];
            abc.constants = Constants {
                strings,
                namespaces,
                multinames,
                ..Constants::default()
            };
            abc.instances = vec![
                Instance {
                    name: 1,
                    super_name: 0,
                    flags: 0,
                    protected_ns: 0,
                    interfaces: vec![],
                    iinit: 0,
                    traits: vec![],
                },
                Instance {
                    name: 2,
                    super_name: 0,
                    flags: 0,
                    protected_ns: 0,
                    interfaces: vec![],
                    iinit: 0,
                    traits: vec![Trait {
                        name: 3,
                        attrs: 0,
                        data: TraitData::Method { disp_id: 0, method: 0 },
                        metadata: vec![],
                    }],
                },
            ];
            abc.classes = vec![
                Class { cinit: 0, traits: vec![] },
                Class { cinit: 0, traits: vec![] },
            ];
            abc.scripts = vec![Script {
                init: 0,
                traits: vec![
                    Trait {
                        name: 1,
                        attrs: 0,
                        data: TraitData::Class { slot_id: 0, class: 0 },
                        metadata: vec![],
                    },
                    Trait {
                        name: 2,
                        attrs: 0,
                        data: TraitData::Class { slot_id: 0, class: 1 },
                        metadata: vec![],
                    },
                ],
            }];
            (abc, script_priv_ns, helper_member_ns)
        };

        let (debug_abc, dbg_s_ns, dbg_h_ns) = make_host_and_helper(false, 0);
        let (rel_abc, rel_s_ns, rel_h_ns) = make_host_and_helper(true, 4);

        let dbg_norm = debug_abc.build_name_cache(true);
        let rel_norm = rel_abc.build_name_cache(true);

        // Script-owned file-private namespace canonicalizes identically across debug vs null-at-ordinal.
        assert_eq!(dbg_norm.ns(dbg_s_ns), "PrivateNamespace(\"pkg:Host$priv#s0\")");
        assert_eq!(dbg_norm.ns(dbg_s_ns), rel_norm.ns(rel_s_ns));
        assert_eq!(dbg_norm.private_name(dbg_s_ns), Some("pkg:Host$priv#s0"));
        assert_eq!(rel_norm.private_name(rel_s_ns), Some("pkg:Host$priv#s0"));

        // Helper class's own member private namespace inherits the canonical script prefix.
        assert_eq!(dbg_norm.ns(dbg_h_ns), "PrivateNamespace(\"pkg:Host$priv!#s0:Helper$priv#c0\")");
        assert_eq!(dbg_norm.ns(dbg_h_ns), rel_norm.ns(rel_h_ns));
        assert_eq!(
            dbg_norm.multiname_hash(&debug_abc, 2, true),
            rel_norm.multiname_hash(&rel_abc, 2, true)
        );
        assert_eq!(
            dbg_norm.multiname_hash(&debug_abc, 3, true),
            rel_norm.multiname_hash(&rel_abc, 3, true)
        );

        // Raw cache stays completely untouched.
        assert_eq!(debug_abc.build_name_cache(false).ns(dbg_s_ns), "PrivateNamespace(\"Host.as$482\")");
        assert_eq!(rel_abc.build_name_cache(false).ns(rel_s_ns), "PrivateNamespace(null,\"4\")");
        assert_eq!(rel_abc.build_name_cache(false).ns(rel_h_ns), "PrivateNamespace(null,\"5\")");

        // Orphan script (no non-PRIVATE anchor) and cross-script shared PRIVATE namespace keep Pass 1 names.
        let mut edge_abc = Abc::empty();
        edge_abc.constants = Constants {
            strings: vec![
                String::new(),
                "pkg".into(),
                "A".into(),
                "B".into(),
                "Orphan.as$10".into(),
                "Shared.as$20".into(),
                "Helper1".into(),
                "Helper2".into(),
            ],
            namespaces: vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PACKAGE, name: 1 },
                Namespace { kind: ns_kind::PRIVATE, name: 4 }, // orphan script ns
                Namespace { kind: ns_kind::PRIVATE, name: 5 }, // shared across 2 scripts
            ],
            multinames: vec![
                Multiname::QName { attr: false, ns: 0, name: 0 },
                Multiname::QName { attr: false, ns: 1, name: 2 },
                Multiname::QName { attr: false, ns: 1, name: 3 },
                Multiname::QName { attr: false, ns: 2, name: 6 },
                Multiname::QName { attr: false, ns: 3, name: 7 },
            ],
            ..Constants::default()
        };
        edge_abc.scripts = vec![
            Script {
                init: 0,
                traits: vec![Trait {
                    name: 3,
                    attrs: 0,
                    data: TraitData::Slot { slot_id: 0, type_name: 0, value: None },
                    metadata: vec![],
                }],
            },
            Script {
                init: 0,
                traits: vec![
                    Trait {
                        name: 1,
                        attrs: 0,
                        data: TraitData::Function { slot_id: 0, method: 0 },
                        metadata: vec![],
                    },
                    Trait {
                        name: 4,
                        attrs: 0,
                        data: TraitData::Slot { slot_id: 0, type_name: 0, value: None },
                        metadata: vec![],
                    },
                ],
            },
            Script {
                init: 0,
                traits: vec![
                    Trait {
                        name: 2,
                        attrs: 0,
                        data: TraitData::Function { slot_id: 0, method: 0 },
                        metadata: vec![],
                    },
                    Trait {
                        name: 4,
                        attrs: 0,
                        data: TraitData::Slot { slot_id: 0, type_name: 0, value: None },
                        metadata: vec![],
                    },
                ],
            },
        ];
        let edge_norm = edge_abc.build_name_cache(true);
        assert_eq!(edge_norm.ns(2), "PrivateNamespace(\"Orphan.as$priv#0\")");
        assert_eq!(edge_norm.ns(3), "PrivateNamespace(\"Shared.as$priv#0\")");

        // Two distinct private namespaces owned by one anchored script rank by trait local names,
        // independently of pool order.
        let mut dual_script = Abc::empty();
        dual_script.constants = Constants {
            strings: vec![
                String::new(),
                "pkg".into(),
                "utilFn".into(),
                "Zebra".into(),
                "Alpha".into(),
            ],
            namespaces: vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: ns_kind::PACKAGE, name: 1 },
                Namespace { kind: ns_kind::PRIVATE, name: 0 }, // owns Zebra
                Namespace { kind: ns_kind::PRIVATE, name: 0 }, // owns Alpha
            ],
            multinames: vec![
                Multiname::QName { attr: false, ns: 0, name: 0 },
                Multiname::QName { attr: false, ns: 1, name: 2 },
                Multiname::QName { attr: false, ns: 2, name: 3 },
                Multiname::QName { attr: false, ns: 3, name: 4 },
            ],
            ..Constants::default()
        };
        dual_script.scripts = vec![Script {
            init: 0,
            traits: vec![
                Trait {
                    name: 1,
                    attrs: 0,
                    data: TraitData::Function { slot_id: 0, method: 0 },
                    metadata: vec![],
                },
                Trait {
                    name: 2,
                    attrs: 0,
                    data: TraitData::Slot { slot_id: 0, type_name: 0, value: None },
                    metadata: vec![],
                },
                Trait {
                    name: 3,
                    attrs: 0,
                    data: TraitData::Slot { slot_id: 0, type_name: 0, value: None },
                    metadata: vec![],
                },
            ],
        }];
        let dual_norm = dual_script.build_name_cache(true);
        assert_eq!(dual_norm.ns(3), "PrivateNamespace(\"5:pkg:utilFn$priv#s0\")");
        assert_eq!(dual_norm.ns(2), "PrivateNamespace(\"5:pkg:utilFn$priv#s1\")");
    }

    #[test]
    fn protected_stamp_handles_dollar_in_class_name_and_stem() {
        use crate::abc::{Constants, Namespace};

        assert_eq!(
            protected_stamp("Host.as$482:Foo$Bar"),
            Some(("Host.as", "Foo$Bar", "482"))
        );
        assert_eq!(
            protected_stamp("Host.as$482:Foo$1"),
            Some(("Host.as", "Foo$1", "482"))
        );
        assert_eq!(
            protected_stamp("A$B.as$482:Foo$Bar$1"),
            Some(("A$B.as", "Foo$Bar$1", "482"))
        );
        assert_eq!(protected_stamp("Foo$1"), None);

        let make = |stamp: &str| {
            let mut abc = Abc::empty();
            abc.constants = Constants {
                strings: vec![
                    String::new(),
                    format!("Host.as${stamp}:Foo$Bar"),
                    format!("Host.as${stamp}:Foo$1"),
                    format!("A$B.as${stamp}:Foo$2"),
                ],
                namespaces: vec![
                    Namespace { kind: 0, name: 0 },
                    Namespace { kind: ns_kind::PROTECTED, name: 1 },
                    Namespace { kind: ns_kind::PRIVATE, name: 2 },
                    Namespace { kind: ns_kind::STATIC_PROTECTED, name: 3 },
                ],
                ..Constants::default()
            };
            abc
        };
        let a = make("482").build_name_cache(true);
        let b = make("99").build_name_cache(true);
        assert_eq!(a.ns(1), "ProtectedNamespace(\"Host.as$priv#0:Foo$Bar\")");
        assert_eq!(a.ns(2), "PrivateNamespace(\"Host.as$priv#0:Foo$1\")");
        assert_eq!(a.ns(3), "StaticProtectedNs(\"A$B.as$priv#0:Foo$2\")");
        for idx in 1..=3 {
            assert_eq!(a.ns(idx), b.ns(idx), "index {idx}");
        }
    }

    #[test]
    fn file_private_stems_rank_by_numeric_suffix_independently_of_pool_order() {
        use crate::abc::{Constants, Namespace};

        let make = |entries: &[&str]| {
            let mut abc = Abc::empty();
            abc.constants = Constants {
                strings: std::iter::once(String::new())
                    .chain(entries.iter().map(|s| (*s).to_owned()))
                    .collect(),
                namespaces: std::iter::once(Namespace { kind: 0, name: 0 })
                    .chain((1..=entries.len()).map(|name| Namespace { kind: ns_kind::PRIVATE, name }))
                    .collect(),
                ..Constants::default()
            };
            abc
        };

        let forward = make(&["Foo.as$9", "Foo.as$10", "Foo.as$101"]).build_name_cache(true);
        let reversed = make(&["Foo.as$101", "Foo.as$10", "Foo.as$9"]).build_name_cache(true);
        assert_eq!(forward.ns(1), "PrivateNamespace(\"Foo.as$priv#0\")");
        assert_eq!(forward.ns(2), "PrivateNamespace(\"Foo.as$priv#1\")");
        assert_eq!(forward.ns(3), "PrivateNamespace(\"Foo.as$priv#2\")");
        assert_eq!(reversed.ns(3), forward.ns(1));
        assert_eq!(reversed.ns(2), forward.ns(2));
        assert_eq!(reversed.ns(1), forward.ns(3));

        // Genuine duplicates still disambiguate by occurrence order.
        let dup = make(&["Foo.as$101", "Foo.as$101"]).build_name_cache(true);
        assert_eq!(dup.ns(1), "PrivateNamespace(\"Foo.as$priv#0\")");
        assert_eq!(dup.ns(2), "PrivateNamespace(\"Foo.as$priv#0\",\"1\")");
    }

    #[test]
    fn oob_namespaces_include_index_consistently_across_ns_cow_and_hash() {
        use crate::abc::{Constants, Namespace};

        let mut abc = Abc::empty();
        abc.constants = Constants {
            strings: vec![String::new(), "foo".into()],
            namespaces: vec![Namespace { kind: 0, name: 0 }],
            multinames: vec![
                Multiname::QName { attr: false, ns: 0, name: 0 },
                Multiname::QName { attr: false, ns: 99, name: 1 },
                Multiname::QName { attr: false, ns: 100, name: 1 },
            ],
            ..Constants::default()
        };
        let cache = abc.build_name_cache(true);
        assert_eq!(cache.ns(99), "Unknown(99)");
        assert_eq!(cache.ns(100), "Unknown(100)");
        assert_eq!(cache.ns_cow(99), "Unknown(99)");
        assert_eq!(cache.ns_cow(100), "Unknown(100)");
        assert_eq!(cache.ns_cow(101), "Unknown(101)");
        assert_eq!(cache.ns_hash(99), short(cache.ns_cow(99).as_bytes()));
        assert_eq!(cache.ns_hash(100), short(cache.ns_cow(100).as_bytes()));
        assert_ne!(cache.ns_hash(99), cache.ns_hash(100));
        assert_ne!(cache.ns_hash(100), cache.ns_hash(101));
    }

    #[test]
    fn class_and_script_private_namespace_ranking_is_pool_order_independent() {
        use crate::abc::{Class, Constants, Instance, Namespace, Script, Trait, TraitData};

        // Class-owned private namespaces: build the same semantic program with the two
        // private namespaces at swapped pool positions.
        let class_abc = |swap: bool| {
            let mut abc = Abc::empty();
            let mut strings = vec![String::new(), "pkg".into(), "Dual".into(), "alpha".into(), "beta".into()];
            strings.push("pkg:Dual".to_owned());
            let ns_a_name = strings.len() - 1;
            let priv_a = Namespace { kind: ns_kind::PRIVATE, name: ns_a_name };
            let priv_b = Namespace { kind: ns_kind::PRIVATE, name: 0 };
            let (first, second) = if swap { (priv_b, priv_a) } else { (priv_a, priv_b) };
            let (alpha_ns, beta_ns) = if swap { (2, 3) } else { (3, 2) };
            abc.constants = Constants {
                strings,
                namespaces: vec![
                    Namespace { kind: 0, name: 0 },
                    Namespace { kind: ns_kind::PACKAGE, name: 1 },
                    first.clone(),
                    second.clone(),
                ],
                multinames: vec![
                    Multiname::QName { attr: false, ns: 0, name: 0 },
                    Multiname::QName { attr: false, ns: 1, name: 2 },
                    Multiname::QName { attr: false, ns: alpha_ns, name: 3 },
                    Multiname::QName { attr: false, ns: beta_ns, name: 4 },
                ],
                ..Constants::default()
            };
            abc.instances.push(Instance {
                name: 1,
                super_name: 0,
                flags: 0,
                protected_ns: 0,
                interfaces: vec![],
                iinit: 0,
                traits: vec![
                    Trait { name: 2, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] },
                    Trait { name: 3, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] },
                ],
            });
            abc.classes.push(Class { cinit: 0, traits: vec![] });
            // Keep scripts empty so only class-owned canonicalization runs.
            (abc, alpha_ns, beta_ns)
        };

        let (a, a_alpha, a_beta) = class_abc(false);
        let (b, b_alpha, b_beta) = class_abc(true);
        let na = a.build_name_cache(true);
        let nb = b.build_name_cache(true);
        // The semantic alpha namespace is #c0 in both pool orders; beta is #c1 in both.
        let alpha_text = na.ns(a_alpha).to_owned();
        let beta_text = na.ns(a_beta).to_owned();
        assert_eq!(alpha_text, "PrivateNamespace(\"pkg:Dual$priv#c0\")");
        assert_eq!(beta_text, "PrivateNamespace(\"pkg:Dual$priv#c1\")");
        assert_eq!(nb.ns(b_alpha), alpha_text, "alpha moved pool index but keeps #c0");
        assert_eq!(nb.ns(b_beta), beta_text, "beta moved pool index but keeps #c1");
        assert_eq!(nb.ns_hash(b_alpha), na.ns_hash(a_alpha));
        assert_eq!(nb.ns_hash(b_beta), na.ns_hash(a_beta));
        assert_eq!(
            nb.multiname_hash(&b, 2, true),
            na.multiname_hash(&a, 2, true),
            "reordered pool must not change the semantic alpha multiname hash"
        );
        assert_eq!(nb.multiname_hash(&b, 3, true), na.multiname_hash(&a, 3, true));

        // Script-owned private namespaces: anchored by the script's public class.
        let script_abc = |swap: bool| {
            let mut abc = Abc::empty();
            let mut strings = vec![
                String::new(),
                "pkg".into(),
                "Host".into(),
                "utilFn".into(),
                "Alpha".into(),
                "Zebra".into(),
            ];
            let priv_a = Namespace { kind: ns_kind::PRIVATE, name: 0 };
            let priv_b = Namespace { kind: ns_kind::PRIVATE, name: 0 };
            let (first, second) = if swap { (priv_b, priv_a) } else { (priv_a, priv_b) };
            let (alpha_ns, zebra_ns) = if swap { (2, 3) } else { (3, 2) };
            abc.constants = Constants {
                strings: strings.drain(..).collect(),
                namespaces: vec![
                    Namespace { kind: 0, name: 0 },
                    Namespace { kind: ns_kind::PACKAGE, name: 1 },
                    first,
                    second,
                ],
                multinames: vec![
                    Multiname::QName { attr: false, ns: 0, name: 0 },
                    Multiname::QName { attr: false, ns: 1, name: 2 }, // pkg:Host
                    Multiname::QName { attr: false, ns: 1, name: 3 }, // pkg:utilFn anchor
                    Multiname::QName { attr: false, ns: alpha_ns, name: 4 },
                    Multiname::QName { attr: false, ns: zebra_ns, name: 5 },
                ],
                ..Constants::default()
            };
            abc.scripts.push(Script {
                init: 0,
                traits: vec![
                    Trait { name: 1, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] },
                    Trait { name: 2, attrs: 0, data: TraitData::Function { slot_id: 0, method: 0 }, metadata: vec![] },
                    Trait { name: 3, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] },
                    Trait { name: 4, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] },
                ],
            });
            (abc, alpha_ns, zebra_ns)
        };
        let (sa, sa_alpha, sa_zebra) = script_abc(false);
        let (sb, sb_alpha, sb_zebra) = script_abc(true);
        let sna = sa.build_name_cache(true);
        let snb = sb.build_name_cache(true);
        let s_alpha = sna.ns(sa_alpha).to_owned();
        let s_zebra = sna.ns(sa_zebra).to_owned();
        assert_eq!(s_alpha, "PrivateNamespace(\"pkg:Host$priv#s0\")");
        assert_eq!(s_zebra, "PrivateNamespace(\"pkg:Host$priv#s1\")");
        assert_eq!(snb.ns(sb_alpha), s_alpha);
        assert_eq!(snb.ns(sb_zebra), s_zebra);
        assert_eq!(snb.ns_hash(sb_alpha), sna.ns_hash(sa_alpha));
        assert_eq!(snb.ns_hash(sb_zebra), sna.ns_hash(sa_zebra));
        assert_eq!(snb.private_name(sb_alpha), Some("pkg:Host$priv#s0"));
        assert_eq!(snb.private_name(sb_zebra), Some("pkg:Host$priv#s1"));
    }

    #[test]
    fn duplicate_private_namespaces_with_identical_semantics_dedup_to_one_marker() {
        use crate::abc::{Class, Constants, Instance, Namespace, Trait, TraitData};

        let make = |swap: bool| {
            let mut abc = Abc::empty();
            let priv_a = Namespace { kind: ns_kind::PRIVATE, name: 0 };
            let priv_b = Namespace { kind: ns_kind::PRIVATE, name: 0 };
            let (first, second) = if swap { (priv_b, priv_a) } else { (priv_a, priv_b) };
            abc.constants = Constants {
                strings: vec![String::new(), "pkg".into(), "Dup".into(), "same".into()],
                namespaces: vec![
                    Namespace { kind: 0, name: 0 },
                    Namespace { kind: ns_kind::PACKAGE, name: 1 },
                    first,
                    second,
                ],
                multinames: vec![
                    Multiname::QName { attr: false, ns: 0, name: 0 },
                    Multiname::QName { attr: false, ns: 1, name: 2 },
                    Multiname::QName { attr: false, ns: 2, name: 3 },
                    Multiname::QName { attr: false, ns: 3, name: 3 },
                ],
                ..Constants::default()
            };
            abc.instances.push(Instance {
                name: 1,
                super_name: 0,
                flags: 0,
                protected_ns: 0,
                interfaces: vec![],
                iinit: 0,
                traits: vec![
                    Trait { name: 2, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] },
                    Trait { name: 3, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] },
                ],
            });
            abc.classes.push(Class { cinit: 0, traits: vec![] });
            let cache = abc.build_name_cache(true);
            (abc, cache)
        };

        let (abc_a, cache_a) = make(false);
        let (abc_b, cache_b) = make(true);
        // Fully duplicate semantic private namespaces share one canonical marker rather than
        // splitting by pool index into #c0/#c1.
        assert_eq!(cache_a.ns(2), cache_a.ns(3));
        assert_eq!(cache_a.ns(2), "PrivateNamespace(\"pkg:Dup$priv#c0\")");
        assert_eq!(cache_b.ns(2), cache_b.ns(3));
        assert_eq!(cache_b.ns(2), cache_a.ns(2));
        assert_eq!(cache_b.ns_hash(2), cache_a.ns_hash(2));
        assert_eq!(cache_b.multiname_hash(&abc_b, 2, true), cache_a.multiname_hash(&abc_a, 2, true));
        assert_eq!(cache_b.multiname_hash(&abc_b, 3, true), cache_a.multiname_hash(&abc_a, 3, true));
    }

    #[test]
    fn oob_const_value_namespace_matches_ns_cow_and_hash() {
        use crate::abc::{Constants, Namespace, Script, Trait, ValueKind};

        let make = |trait_data: TraitData| {
            let mut abc = Abc::empty();
            abc.constants = Constants {
                strings: vec![String::new(), "pa$const".into()],
                namespaces: vec![Namespace { kind: 0, name: 0 }],
                multinames: vec![Multiname::QName { attr: false, ns: 0, name: 1 }],
                ..Constants::default()
            };
            abc.scripts = vec![Script {
                init: 0,
                traits: vec![Trait { name: 0, attrs: 0, data: trait_data, metadata: vec![] }],
            }];
            abc.build_name_cache(true)
        };

        for is_const in [false, true] {
            let value = ValueKind { kind: crate::abc::ns_kind::PACKAGE, index: 77 };
            let data = if is_const {
                TraitData::Const { slot_id: 0, type_name: 0, value: Some(value) }
            } else {
                TraitData::Slot { slot_id: 0, type_name: 0, value: Some(value) }
            };
            let cache = make(data);
            assert_eq!(cache.ns(77), "Unknown(77)", "is_const={is_const}");
            assert_eq!(cache.ns_cow(77), "Unknown(77)", "is_const={is_const}");
            assert_eq!(cache.ns_hash(77), short(b"Unknown(77)"), "is_const={is_const}");
            assert_ne!(cache.ns(77), "Unknown");
        }
    }
}
