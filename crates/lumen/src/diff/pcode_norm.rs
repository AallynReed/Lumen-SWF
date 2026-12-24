//! Normalized p-code text and fingerprints for script diffing.
//!
//! Unlike [`crate::abc::pcode`] and [`crate::action::pcode`] (raw inventory listings), this
//! module renders p-code for *comparison*: constant-pool indices are resolved to values,
//! branch targets become stable labels, and (unless `strict`) register numbers are canonical
//! and debug instructions are erased, so that semantically equal code produces equal text.
//! Damaged bytecode is kept visible instead of silently normalizing to `nop`.

pub(in crate::diff) mod raw;

mod avm1;
mod body;
mod events;
mod fingerprint;
mod format;
mod method_identity;
mod slots;

use std::borrow::Cow;
use std::ops::Deref;
use std::sync::OnceLock;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::diff::names::{escape_pcode, local_name, NameCache};
use crate::abc::opcodes::{Dialect, Instruction, Operand};
use self::raw::{
    decode_instruction_at_in, disassemble_checked_raw, target_i64, DisasmItem, Disassembly,
};
use crate::abc::{ns_kind, Abc, MethodBody, Multiname, Trait, TraitData};

use self::events::StringRef;
use self::method_identity::MethodIdentities;

pub(super) use self::avm1::format_as2_pcode;
pub(super) use self::body::{encode_body, erased, render_body};
pub(in crate::diff) use self::events::{CanonEncoder, LocalPrivateNsMap};
#[cfg(test)]
pub(super) use self::fingerprint::as3_method_fingerprint;
#[cfg(test)]
use self::fingerprint::hash_tag_str;
pub(super) use self::fingerprint::{as2_fingerprint, as3_body_fingerprint, pcode_similarity_bps};
pub(super) use self::format::{method_signature, name, value};
pub(super) use self::slots::{declared_slot, effective_slots, SlotDispResolver};

const CANON_NAN64: u64 = 0x7ff8_0000_0000_0000;
const CANON_NAN32: u32 = 0x7fc0_0000;

fn is_ns_value_kind(kind: u8) -> bool {
    matches!(kind, 0x05 | 0x08 | 0x16..=0x1a)
}

fn quoted_name(abc: &Abc, string_idx: usize) -> String {
    if string_idx == 0 {
        "null".to_owned()
    } else if let Some(text) = abc.constants.strings.get(string_idx) {
        format!("\"{}\"", escape_pcode(text))
    } else {
        format!("Unknown({string_idx})")
    }
}

fn quoted_local(abc: &Abc, multiname_idx: usize) -> String {
    format!("\"{}\"", escape_pcode(&local_name(abc, multiname_idx)))
}

fn usage_ns_shape(norm: &NameCache, candidates: &FxHashSet<usize>, idx: usize) -> String {
    if candidates.contains(&idx) {
        return "PrivateNamespace(null)".to_owned();
    }
    if idx == 0 {
        return "null".to_owned();
    }
    norm.ns_cow(idx).into_owned()
}

fn usage_ns_set_shape(
    abc: &Abc,
    norm: &NameCache,
    candidates: &FxHashSet<usize>,
    idx: usize,
) -> String {
    if idx == 0 {
        return "null".to_owned();
    }
    let Some(set) = abc.constants.ns_sets.get(idx) else {
        return format!("Unknown({idx})");
    };
    let mut members: Vec<String> = set
        .iter()
        .map(|&ns| usage_ns_shape(norm, candidates, ns))
        .collect();
    members.sort_unstable();
    members.dedup();
    format!("[{}]", members.join(","))
}

fn collect_usage_refs(
    abc: &Abc,
    candidates: &FxHashSet<usize>,
    idx: usize,
    out: &mut FxHashSet<usize>,
) {
    let mut stack = vec![idx];
    let mut seen = FxHashSet::default();
    while let Some(node) = stack.pop() {
        if node == 0 || !seen.insert(node) {
            continue;
        }
        match abc.constants.multinames.get(node) {
            Some(Multiname::TypeName { name, params }) => {
                stack.push(*name);
                stack.extend(params.iter().copied());
            }
            Some(Multiname::QName { ns, .. }) => {
                if candidates.contains(ns) {
                    out.insert(*ns);
                }
            }
            Some(Multiname::Multiname { ns_set, .. } | Multiname::MultinameL { ns_set, .. }) => {
                if let Some(set) = abc.constants.ns_sets.get(*ns_set) {
                    for &ns in set {
                        if candidates.contains(&ns) {
                            out.insert(ns);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn usage_multiname_leaf_shape(
    abc: &Abc,
    norm: &NameCache,
    candidates: &FxHashSet<usize>,
    idx: usize,
) -> String {
    if idx == 0 {
        return "null".to_owned();
    }
    let Some(mn) = abc.constants.multinames.get(idx) else {
        return format!("Unknown({idx})");
    };
    let tag = format!("mn{:02x}", mn.kind());
    match mn {
        Multiname::QName { ns, name, .. } => format!(
            "{tag}({},{})",
            usage_ns_shape(norm, candidates, *ns),
            quoted_name(abc, *name)
        ),
        Multiname::RtqName { name, .. } => format!("{tag}({})", quoted_name(abc, *name)),
        Multiname::RtqNameL { .. } => format!("{tag}()"),
        Multiname::Multiname { name, ns_set, .. } => format!(
            "{tag}({},{})",
            quoted_name(abc, *name),
            usage_ns_set_shape(abc, norm, candidates, *ns_set)
        ),
        Multiname::MultinameL { ns_set, .. } => {
            format!("{tag}({})", usage_ns_set_shape(abc, norm, candidates, *ns_set))
        }
        Multiname::TypeName { .. } => tag,
    }
}

fn usage_multiname_shape_depth(
    abc: &Abc,
    norm: &NameCache,
    candidates: &FxHashSet<usize>,
    idx: usize,
    depth: u8,
    budget: &mut usize,
) -> Option<String> {
    *budget = budget.checked_sub(1)?;
    if let Some(Multiname::TypeName { name, params }) = abc
        .constants
        .multinames
        .get(idx)
        .filter(|_| idx != 0)
    {
        if depth >= 17 || params.len() > *budget {
            return None;
        }
        let base = usage_multiname_shape_depth(abc, norm, candidates, *name, depth + 1, budget)?;
        let mut parts = Vec::with_capacity(params.len());
        for &param in params {
            parts.push(usage_multiname_shape_depth(
                abc,
                norm,
                candidates,
                param,
                depth + 1,
                budget,
            )?);
        }
        return Some(format!("TypeName({base}<{}>)", parts.join(",")));
    }
    Some(usage_multiname_leaf_shape(abc, norm, candidates, idx))
}

fn usage_multiname_shape(
    abc: &Abc,
    norm: &NameCache,
    candidates: &FxHashSet<usize>,
    idx: usize,
) -> String {
    let mut budget = 4096usize;
    usage_multiname_shape_depth(abc, norm, candidates, idx, 0, &mut budget)
        .unwrap_or_else(|| "TypeNameGraph".to_owned())
}

/// Collects content-derived live usage tokens for unowned unnamed (`name == 0`) private
/// namespaces. Two namespaces that own different trait/binding/instruction footprints stay
/// distinct, while an unrelated pool insertion or traversal reorder leaves the footprint stable.
struct UsageScanner<'a> {
    abc: &'a Abc,
    norm: &'a NameCache,
    candidates: &'a FxHashSet<usize>,
    tokens: FxHashMap<usize, Vec<String>>,
    multinames: FxHashMap<usize, (String, Vec<usize>)>,
}

impl<'a> UsageScanner<'a> {
    fn new(abc: &'a Abc, norm: &'a NameCache, candidates: &'a FxHashSet<usize>) -> Self {
        Self {
            abc,
            norm,
            candidates,
            tokens: FxHashMap::default(),
            multinames: FxHashMap::default(),
        }
    }

    fn multiname(&mut self, idx: usize) -> (String, Vec<usize>) {
        if let Some(cached) = self.multinames.get(&idx) {
            return cached.clone();
        }
        let mut refs = FxHashSet::default();
        collect_usage_refs(self.abc, self.candidates, idx, &mut refs);
        let mut refs: Vec<usize> = refs.into_iter().collect();
        refs.sort_unstable();
        let shape = usage_multiname_shape(self.abc, self.norm, self.candidates, idx);
        self.multinames.insert(idx, (shape.clone(), refs.clone()));
        (shape, refs)
    }

    fn note(&mut self, idx: usize, token: String) {
        if self.candidates.contains(&idx) {
            self.tokens.entry(idx).or_default().push(token);
        }
    }

    fn note_refs(&mut self, refs: &[usize], token: &str) {
        for &idx in refs {
            self.note(idx, token.to_owned());
        }
    }

    fn scan_trait(&mut self, t: &Trait, scope: &str, is_static: bool) {
        let abc = self.abc;
        let local = quoted_local(abc, t.name);
        let (name_shape, refs) = self.multiname(t.name);
        let trait_token = format!(
            "trait:{scope}:{}:{}:{local}:{name_shape}",
            u8::from(is_static),
            t.kind()
        );
        self.note_refs(&refs, &trait_token);
        if let TraitData::Slot {
            type_name, value, ..
        }
        | TraitData::Const {
            type_name, value, ..
        } = &t.data
        {
            let (type_shape, refs) = self.multiname(*type_name);
            let type_token = format!("type:{scope}:{}:{local}:{type_shape}", t.kind());
            self.note_refs(&refs, &type_token);
            if let Some(v) = value {
                if is_ns_value_kind(v.kind) {
                    self.note(v.index, format!("value:{scope}:{local}:0x{:02x}", v.kind));
                }
            }
        }
    }

    fn scan(&mut self) {
        let abc = self.abc;

        for si in 0..abc.scripts.len() {
            for t in &abc.scripts[si].traits {
                self.scan_trait(t, "script", false);
            }
        }

        let class_count = abc.instances.len().max(abc.classes.len());
        for ci in 0..class_count {
            if let Some(inst) = abc.instances.get(ci) {
                // A namespace's own trait and type contents identify it; the owning class or
                // method position does not. Inserting an unrelated class or method must not
                // relabel every namespace that happens to be referenced elsewhere.
                let refs = self.multiname(inst.name).1;
                self.note_refs(&refs, "class_name");
                let refs = self.multiname(inst.super_name).1;
                self.note_refs(&refs, "super");
                for &iface in &inst.interfaces {
                    let refs = self.multiname(iface).1;
                    self.note_refs(&refs, "interface");
                }
                if self.candidates.contains(&inst.protected_ns) {
                    self.note(inst.protected_ns, "protected_ns".into());
                }
                for t in &inst.traits {
                    self.scan_trait(t, "class_instance", false);
                }
            }
            if let Some(cls) = abc.classes.get(ci) {
                for t in &cls.traits {
                    self.scan_trait(t, "class_static", true);
                }
            }
        }

        for body in &abc.bodies {
            for t in &body.traits {
                self.scan_trait(t, "body", false);
            }
            let legacy = (abc.major, abc.minor) <= (46, 15);
            for e in &body.exceptions {
                if !(legacy && e.type_name != 0) {
                    let refs = self.multiname(e.type_name).1;
                    self.note_refs(&refs, "catch_type");
                }
                let refs = self.multiname(e.var_name).1;
                self.note_refs(&refs, "catch_var");
            }
            let disasm = decode_body(abc, body);
            for item in &disasm.items {
                let Some(ins) = item.as_instruction() else {
                    continue;
                };
                for (&kind, &raw) in ins.kinds.iter().zip(&ins.operands) {
                    let Ok(idx) = usize::try_from(raw) else {
                        continue;
                    };
                    match kind {
                        Operand::MultinameIndex => {
                            if idx == 0 || idx >= abc.constants.multinames.len() {
                                continue;
                            }
                            // Which names it holds, not where or how often they are used: one new
                            // use must not relabel the namespace in every other method.
                            let (_, refs) = self.multiname(idx);
                            let token = usage_multiname_shape(abc, self.norm, self.candidates, idx);
                            self.note_refs(&refs, &format!("name:{token}"));
                        }
                        Operand::NamespaceIndex => {
                            if idx == 0 || idx >= abc.constants.namespaces.len().max(1) {
                                continue;
                            }
                            self.note(idx, "name:PrivateNamespace(null)".into());
                        }
                        _ => {}
                    }
                }
            }
        }

        for method in &abc.methods {
            let refs = self.multiname(method.return_type).1;
            self.note_refs(&refs, "method_ret");
            for param in &method.param_types {
                let refs = self.multiname(*param).1;
                self.note_refs(&refs, "method_param");
            }
            for opt in &method.optional {
                if is_ns_value_kind(opt.kind) {
                    self.note(opt.index, format!("method_default:0x{:02x}", opt.kind));
                }
            }
        }
    }
}

fn null_private_footprint_digest(mut tokens: Vec<String>) -> [u8; 32] {
    tokens.sort_unstable();
    tokens.dedup();
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(tokens.len() as u64).to_le_bytes());
    for token in &tokens {
        hasher.update(&(token.len() as u64).to_le_bytes());
        hasher.update(token.as_bytes());
    }
    hasher.finalize().into()
}

fn hex_prefix(digest: &[u8; 32], bytes: usize) -> String {
    let mut out = String::with_capacity(bytes * 2);
    for b in &digest[..bytes] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Content-addressed labels for unowned unnamed private namespaces. A namespace's label
/// depends on its own usage-token multiset, never on its pool ordinal, so inserting a new
/// referenced namespace in the middle of the pool cannot renumber existing ones. Only
/// namespaces whose footprints are byte-for-byte identical (indistinguishable by content)
/// share a digest group and receive a pool-order `t<k>` suffix to stay distinct.
#[derive(Default)]
struct StablePrivateNames {
    labels: Vec<(usize, String)>,
}

impl StablePrivateNames {
    fn compute(abc: &Abc, norm: &NameCache) -> Self {
        let mut candidates = FxHashSet::default();
        for (idx, ns) in abc.constants.namespaces.iter().enumerate().skip(1) {
            if ns.kind == ns_kind::PRIVATE
                && ns.name == 0
                && norm.ns(idx).starts_with("PrivateNamespace(null")
            {
                candidates.insert(idx);
            }
        }
        if candidates.is_empty() {
            return Self::default();
        }
        let mut scanner = UsageScanner::new(abc, norm, &candidates);
        scanner.scan();
        let mut groups: std::collections::BTreeMap<[u8; 32], Vec<usize>> =
            std::collections::BTreeMap::new();
        for (idx, tokens) in scanner.tokens {
            if !tokens.is_empty() {
                groups
                    .entry(null_private_footprint_digest(tokens))
                    .or_default()
                    .push(idx);
            }
        }
        let digests: Vec<[u8; 32]> = groups.keys().copied().collect();
        let mut prefix_bytes = 8usize;
        for pair in digests.windows(2) {
            while prefix_bytes < 32 && pair[0][..prefix_bytes] == pair[1][..prefix_bytes] {
                prefix_bytes += 1;
            }
        }
        let mut labels = Vec::new();
        for (digest, mut indices) in groups {
            indices.sort_unstable();
            let prefix = hex_prefix(&digest, prefix_bytes);
            let group_len = indices.len();
            for (k, idx) in indices.into_iter().enumerate() {
                let text = if group_len == 1 {
                    format!("PrivateNamespace(null,\"#h{prefix}\")")
                } else {
                    format!("PrivateNamespace(null,\"#h{prefix}t{k}\")")
                };
                labels.push((idx, text));
            }
        }
        Self { labels }
    }
}

/// A per-ABC view over [`NameCache`] that gives unowned unnamed private namespaces a stable
/// identity and otherwise delegates namespace and multiname rendering to the underlying cache.
/// Raw mode and raw-name parameter paths can still coerce to the inner cache through [`Deref`].
pub(in crate::diff) struct AbcNames {
    inner: NameCache,
}

impl AbcNames {
    fn raw(inner: NameCache) -> Self {
        Self { inner }
    }

    fn normalized(inner: NameCache) -> Self {
        Self { inner }
    }

    fn inner(&self) -> &NameCache {
        &self.inner
    }

    pub(in crate::diff) fn multiname(&self, abc: &Abc, idx: usize, sort_set: bool) -> String {
        self.inner.multiname(abc, idx, sort_set)
    }

    pub(in crate::diff) fn ns(&self, idx: usize) -> &str {
        self.inner.ns(idx)
    }
}

impl Deref for AbcNames {
    type Target = NameCache;

    fn deref(&self) -> &NameCache {
        &self.inner
    }
}

/// Shared name and member caches for the two AVM2 comparison modes.
pub(super) struct AbcFastPools {
    pub raw_names: AbcNames,
    pub norm_names: AbcNames,
    pub norm_resolver: SlotDispResolver,
    multinames: [Vec<OnceLock<String>>; 2],
    method_identities: OnceLock<MethodIdentities>,
    pub(super) owned_methods: OnceLock<std::collections::BTreeSet<usize>>,
}

impl AbcFastPools {
    pub(super) fn new(abc: &Abc) -> Self {
        let raw_names = AbcNames::raw(abc.build_name_cache(false));
        let mut norm_inner = abc.build_name_cache(true);
        let stable = StablePrivateNames::compute(abc, &norm_inner);
        norm_inner.set_ns_labels(&stable.labels);
        let norm_names = AbcNames::normalized(norm_inner);
        let norm_resolver = SlotDispResolver::new(abc, norm_names.inner(), true);
        let multinames = std::array::from_fn(|_| {
            (0..abc.constants.multinames.len())
                .map(|_| OnceLock::new())
                .collect()
        });
        Self {
            raw_names,
            norm_names,
            norm_resolver,
            multinames,
            method_identities: OnceLock::new(),
            owned_methods: OnceLock::new(),
        }
    }

    fn multiname<'a>(&'a self, abc: &Abc, idx: usize, strict: bool) -> Cow<'a, str> {
        let names = if strict {
            &self.raw_names
        } else {
            &self.norm_names
        };
        if let Some(value) = self.multinames[usize::from(strict)].get(idx) {
            Cow::Borrowed(value.get_or_init(|| names.multiname(abc, idx, !strict)))
        } else {
            Cow::Owned(names.multiname(abc, idx, !strict))
        }
    }

    fn static_method<'a>(&'a self, abc: &Abc, idx: usize) -> Cow<'a, str> {
        let methods = self
            .method_identities
            .get_or_init(|| MethodIdentities::new(abc, &self.norm_names));
        methods
            .get(idx)
            .map_or_else(|| format!("missing-method#{idx}").into(), Cow::Borrowed)
    }
}

pub(super) fn string_ref(abc: &Abc, idx: usize) -> StringRef<'_> {
    if idx == 0 {
        StringRef::Null
    } else if let Some(s) = abc.constants.string(idx) {
        StringRef::Value(s)
    } else {
        StringRef::Missing(idx as u64)
    }
}

pub(super) fn string_text(abc: &Abc, idx: usize) -> String {
    string_ref(abc, idx).to_string()
}

/// Use the linear decoder only if every in-body entry point hits an instruction boundary.
/// All diff consumers use the same recovery path for ambiguous or damaged bytecode.
pub(super) fn decode_body(abc: &Abc, body: &MethodBody) -> Disassembly {
    let dialect = Dialect::of(abc.major, abc.minor);
    // Validate exception ranges against the actual instruction stream, including recovery.
    // Older producers can place an inclusive end inside the last protected instruction.
    let checked = |mut disasm: Disassembly| {
        disasm.has_failures |= body.exceptions.iter().any(|e| {
            e.start > e.end || e.end > body.code.len() || disasm.items
                .binary_search_by_key(&e.start, DisasmItem::offset)
                .ok().and_then(|i| disasm.items[i].as_instruction()).is_none()
        });
        disasm
    };
    let recover = || {
        let handlers: Vec<_> = body.exceptions.iter().map(|e| e.target).collect();
        checked(disassemble_checked_raw(&body.code, &handlers, dialect))
    };
    let mut items = Vec::new();
    let mut ops = Vec::new();
    let mut offset = 0;
    while offset < body.code.len() {
        let Some((def, len)) = decode_instruction_at_in(&body.code, offset, dialect, &mut ops)
        else {
            return recover();
        };
        items.push(DisasmItem::Decoded(Instruction {
            offset,
            len,
            code: def.code,
            name: def.name,
            kinds: def.operands,
            operands: ops.clone(),
        }));
        offset += len;
    }
    let end = body.code.len();
    // A protected range may end at code_length, but execution cannot resume there.
    let is_instruction = |addr: usize| {
        addr < end && items.binary_search_by_key(&addr, DisasmItem::offset).is_ok()
    };
    let is_valid_target = |target: i64| usize::try_from(target).is_ok_and(is_instruction);
    let has_invalid_target = items
        .iter()
        .filter_map(DisasmItem::as_instruction)
        .any(|ins| {
            ins.kinds
                .iter()
                .enumerate()
                .any(|(i, kind)| match kind {
                    Operand::Offset | Operand::CaseBaseoffset => {
                        !target_i64(ins, i).is_some_and(is_valid_target)
                    }
                    Operand::OptCaseOffsets => (i + 1..ins.operands.len())
                        .any(|j| !target_i64(ins, j).is_some_and(is_valid_target)),
                    _ => false,
                })
        });
    if has_invalid_target
        || body
            .exceptions
            .iter()
            .any(|e| !is_instruction(e.target))
    {
        return recover();
    }
    checked(Disassembly { items, has_failures: false })
}

pub(super) struct MethodIds {
    root: usize,
    closures: FxHashMap<usize, usize>,
    next_id: usize,
}

impl MethodIds {
    pub(super) fn new(root: usize) -> Self {
        Self {
            root,
            closures: FxHashMap::default(),
            next_id: 0,
        }
    }

    pub(super) fn from_graph(iter: impl IntoIterator<Item = usize>) -> Self {
        let mut iter = iter.into_iter();
        let mut ids = Self::new(iter.next().unwrap_or(0));
        for method in iter {
            ids.closures.insert(method, ids.next_id);
            ids.next_id += 1;
        }
        ids
    }

    pub(super) fn format_newfunction(&mut self, idx: usize, len: usize) -> String {
        if idx >= len {
            return format!("missing-method#{idx}");
        }
        if idx == self.root {
            return "method#self".to_owned();
        }
        let id = if let Some(&existing) = self.closures.get(&idx) {
            existing
        } else {
            let id = self.next_id;
            self.next_id += 1;
            self.closures.insert(idx, id);
            id
        };
        format!("method#{id}")
    }
}

#[cfg(test)]
fn format_as3_method_pcode(abc: &Abc, method_idx: usize, strict: bool) -> Vec<String> {
    let Some(body) = abc.body(method_idx) else {
        return Vec::new();
    };
    let pools = AbcFastPools::new(abc);
    let mut lines = Vec::new();
    let mut local_priv = (!strict).then(LocalPrivateNsMap::default);
    render_body(
        &mut lines,
        abc,
        &pools,
        body,
        &decode_body(abc, body),
        strict,
        &mut MethodIds::new(method_idx),
        local_priv.as_mut(),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abc::{Exception, MethodInfo, Multiname};
    use crate::action::{Action, ActionList, Charset, Op, Value};

    fn test_abc(code: Vec<u8>) -> Abc {
        let mut abc = Abc::empty();
        abc.constants.strings = vec![String::new(), "x".to_owned()];
        abc.constants.namespaces = vec![
            crate::abc::Namespace { kind: 0, name: 0 },
            crate::abc::Namespace {
                kind: crate::abc::ns_kind::PACKAGE,
                name: 0,
            },
        ];
        abc.constants.multinames = vec![Multiname::QName {
            attr: false,
            ns: 1,
            name: 1,
        }];
        abc.methods = vec![MethodInfo {
            param_types: vec![],
            return_type: 0,
            name: 0,
            flags: 0,
            optional: vec![],
            param_names: vec![],
        }];
        abc.bodies = vec![MethodBody {
            method: 0,
            max_stack: 2,
            max_regs: 2,
            init_scope_depth: 1,
            max_scope_depth: 2,
            code,
            exceptions: vec![],
            traits: vec![],
        }];
        abc.body_of = vec![Some(0)];
        abc
    }

    fn one_method(abc: &mut Abc, code: Vec<u8>) {
        abc.methods = vec![MethodInfo {
            param_types: vec![],
            return_type: 0,
            name: 0,
            flags: 0,
            optional: vec![],
            param_names: vec![],
        }];
        abc.bodies = vec![MethodBody {
            method: 0,
            max_stack: 2,
            max_regs: 4,
            init_scope_depth: 1,
            max_scope_depth: 2,
            code,
            exceptions: vec![],
            traits: vec![],
        }];
        abc.body_of = vec![Some(0)];
    }

    #[test]
    fn short_and_long_local_forms_agree() {
        let short = format_as3_method_pcode(&test_abc(vec![0xd1, 0x48]), 0, false);
        let long = format_as3_method_pcode(&test_abc(vec![0x62, 0x01, 0x48]), 0, false);
        assert_eq!(short, long);
        assert_eq!(short, vec!["getlocal r0", "returnvalue"]);
    }

    #[test]
    fn register_renumber_absorbs_slot_shift() {
        let mut old = test_abc(vec![0xd1, 0xd5, 0x48]);
        let mut new = test_abc(vec![0xd2, 0xd6, 0x48]);
        new.methods[0].param_types = vec![0];
        one_method(&mut old, vec![0xd1, 0xd5, 0x48]);
        one_method(&mut new, vec![0xd2, 0xd6, 0x48]);
        assert_eq!(
            format_as3_method_pcode(&old, 0, false),
            format_as3_method_pcode(&new, 0, false)
        );
        assert_ne!(
            format_as3_method_pcode(&old, 0, true),
            format_as3_method_pcode(&new, 0, true)
        );
    }

    #[test]
    fn inserted_nops_do_not_shift_labels() {
        let old = test_abc(vec![0x10, 0x00, 0x00, 0x00, 0x48]);
        let new = test_abc(vec![0x10, 0x00, 0x00, 0x00, 0x02, 0x48]);
        assert_eq!(
            format_as3_method_pcode(&old, 0, false),
            format_as3_method_pcode(&new, 0, false)
        );
        assert_ne!(
            format_as3_method_pcode(&old, 0, true),
            format_as3_method_pcode(&new, 0, true)
        );
    }

    #[test]
    fn damaged_byte_shows_as_unknown_not_nop() {
        let abc = test_abc(vec![0x47, 0x7c]);
        let lines = format_as3_method_pcode(&abc, 0, false);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("Unknown(0x7c") || l.contains("undecoded")),
            "{lines:?}"
        );
    }

    #[test]
    fn exception_line_has_type_and_bounds() {
        let mut abc = test_abc(vec![0xd1, 0x48]);
        abc.bodies[0].exceptions = vec![Exception {
            start: 0,
            end: 1,
            target: 1,
            type_name: 1,
            var_name: 1,
        }];
        let lines = format_as3_method_pcode(&abc, 0, false);
        let catch = lines
            .iter()
            .find(|l| l.starts_with("catch "))
            .expect("catch line");
        assert!(catch.contains("from L0 to L1 in L1"), "{catch}");
    }

    #[test]
    fn negative_zero_double_is_exact() {
        let double_text = |n: &f64, strict| events::number_text(*n, n.to_bits(), 16, "", strict);
        let neg = double_text(&-0.0, false);
        assert_eq!(neg, "-0.0");
        assert_ne!(double_text(&0.0, false), neg);
        assert_eq!(double_text(&f64::NAN, false), "NaN");
        let nan1 = f64::from_bits(0x7ff8_0000_0000_0001);
        let nan2 = f64::from_bits(0x7ff8_0000_0000_0002);
        assert_eq!(double_text(&nan1, false), double_text(&nan2, false));
        assert_ne!(double_text(&nan1, true), double_text(&nan2, true));
    }

    #[test]
    fn zero_pool_indices_and_push_canonicals_match_spec() {
        // pushstring 0 -> "null"; pushint 0 -> pushint 0; pushbyte 0 -> pushint 0; pushnan -> pushdouble NaN
        let abc_a = test_abc(vec![0x2c, 0x00, 0x2d, 0x00, 0x28, 0x47]);
        let abc_b = test_abc(vec![0x2c, 0x00, 0x24, 0x00, 0x2f, 0x00, 0x47]);
        let a = format_as3_method_pcode(&abc_a, 0, false);
        let b = format_as3_method_pcode(&abc_b, 0, false);
        assert_eq!(a, b);
        assert_eq!(
            a,
            vec![
                "pushstring null",
                "pushint 0",
                "pushdouble NaN",
                "returnvoid"
            ]
        );
    }

    #[test]
    fn canonical_strings_keep_null_empty_and_bad_indices_distinct() {
        let canonical = |idx| {
            let mut abc = test_abc(vec![0x2c, idx, 0x48]);
            abc.constants.strings.push(String::new());
            let pools = AbcFastPools::new(&abc);
            let body = &abc.bodies[0];
            let mut bytes = Vec::new();
            let mut encoder = CanonEncoder::new(&mut bytes, 2);
            encode_body(
                &mut encoder,
                &abc,
                &pools,
                body,
                &decode_body(&abc, body),
                false,
                &mut MethodIds::new(0),
                None,
            );
            bytes
        };
        let encodings = [canonical(0), canonical(2), canonical(3), canonical(4)];
        for (i, a) in encodings.iter().enumerate() {
            assert!(encodings[i + 1..].iter().all(|b| a != b));
        }
    }

    #[test]
    fn graph_and_render_follow_the_same_recovered_instruction_boundaries() {
        let mut abc = test_abc(vec![0x10, 1, 0, 0, 0x24, 0x40, 1, 0x47]);
        abc.methods.push(abc.methods[0].clone());
        abc.body_of.push(None);
        let pools = AbcFastPools::new(&abc);
        let graph = crate::diff::index::scripts::method_graph(&abc, &pools, 0);
        assert_eq!(graph.iter().map(|item| item.0).collect::<Vec<_>>(), [0, 1]);
        let (raw, norm) = crate::diff::index::scripts::as3_pcode_both(&abc, &pools, 0, true, true);
        assert!(
            raw.iter().any(|line| line.contains("newfunction m1")),
            "{raw:?}"
        );
        assert!(
            norm.iter().any(|line| line == "newfunction method#0"),
            "{norm:?}"
        );
    }

    fn as2_list(items: Vec<(u8, Op)>) -> ActionList {
        let mut actions = Vec::new();
        let mut address = 0u64;
        for (code, op) in items {
            let mut a = Action::new(code, op);
            a.address = address;
            address += a.total_len();
            actions.push(a);
        }
        ActionList {
            actions,
            charset: Charset::Utf8,
            version: 6,
        }
    }

    #[test]
    fn as2_labels_and_push_normalize() {
        let old = as2_list(vec![
            (
                0x96,
                Op::Push {
                    values: vec![Value::Str("hi".into())],
                    pool: None,
                },
            ),
            (
                0x99,
                Op::Jump {
                    offset: 0,
                    deobfuscate: false,
                },
            ),
            (
                0x96,
                Op::Push {
                    values: vec![Value::Str("lo".into())],
                    pool: None,
                },
            ),
            (0x00, Op::End),
        ]);
        let lines = format_as2_pcode(&old, false, None);
        assert!(lines.iter().any(|l| l == "Push \"hi\""), "{lines:?}");
        assert!(lines.iter().any(|l| l == "Jump L0"), "{lines:?}");
        let strict = format_as2_pcode(&old, true, None);
        assert!(strict.iter().any(|l| l.starts_with("loc00")), "{strict:?}");
    }

    #[test]
    fn as2_nested_function_block() {
        let list = as2_list(vec![
            (
                0x9b,
                Op::DefineFunction {
                    name: "f".into(),
                    params: vec![],
                    code_size: 8,
                },
            ),
            (
                0x96,
                Op::Push {
                    values: vec![Value::Int(1)],
                    pool: None,
                },
            ),
            (0x00, Op::End),
        ]);
        let lines = format_as2_pcode(&list, false, None);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("DefineFunction") && l.ends_with('{')),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l == "{"),
            "no stray bare brace: {lines:?}"
        );
        assert!(
            lines.iter().filter(|l| l.as_str() == "}").count() == 1,
            "{lines:?}"
        );
    }

    #[test]
    fn as2_try_catch_finally_closes_and_normalizes_registers() {
        let make = |register| {
            as2_list(vec![
                (
                    0x8f,
                    Op::Try(Box::new(crate::action::Try {
                        catch_in_register: true,
                        finally_flag: true,
                        catch_flag: true,
                        catch_name: None,
                        catch_register: register,
                        try_size: 1,
                        catch_size: 1,
                        finally_size: 1,
                    })),
                ),
                (0x04, Op::Simple),
                (0x05, Op::Simple),
                (0x06, Op::Simple),
                (0x87, Op::StoreRegister(register)),
                (0x00, Op::End),
            ])
        };
        let a = make(3);
        let b = make(8);
        let lines = format_as2_pcode(&a, false, None);
        assert_eq!(
            lines,
            [
                "Try r0 {",
                "NextFrame",
                "}",
                "Catch {",
                "PrevFrame",
                "}",
                "Finally {",
                "Play",
                "}",
                "StoreRegister r0",
                "End"
            ]
        );
        assert_eq!(lines, format_as2_pcode(&b, false, None));
        assert_ne!(
            format_as2_pcode(&a, true, None),
            format_as2_pcode(&b, true, None)
        );
    }

    #[test]
    fn as2_fingerprint_resolves_constants() {
        let list = as2_list(vec![
            (0x88, Op::ConstantPool(vec!["alpha".into()])),
            (
                0x96,
                Op::Push {
                    values: vec![Value::Constant(0), Value::Register(1)],
                    pool: None,
                },
            ),
            (0x00, Op::End),
        ]);
        let mut opcodes = FxHashMap::default();
        let mut constants = Vec::new();
        as2_fingerprint(&list, &mut opcodes, &mut constants);
        assert_eq!(opcodes.get(&0x88), Some(&1));
        assert_eq!(opcodes.get(&0x96), Some(&1));
        assert!(constants.contains(&hash_tag_str(b's', "alpha")));
        assert_eq!(constants.len(), 1, "registers are not constants");
    }

    #[test]
    fn as3_fingerprint_counts_one_method_canonically() {
        let mut abc = test_abc(vec![0xd1, 0x48]);
        abc.methods.push(MethodInfo {
            param_types: vec![],
            return_type: 0,
            name: 0,
            flags: 0,
            optional: vec![],
            param_names: vec![],
        });
        abc.bodies.push(MethodBody {
            method: 1,
            max_stack: 1,
            max_regs: 1,
            init_scope_depth: 1,
            max_scope_depth: 2,
            code: vec![0x62, 0x01, 0x48],
            exceptions: vec![],
            traits: vec![],
        });
        abc.body_of.push(Some(1));
        let pools = AbcFastPools::new(&abc);
        let mut opcodes = FxHashMap::default();
        let mut constants = Vec::new();
        as3_method_fingerprint(&abc, &pools, 0, &mut opcodes, &mut constants);
        assert_eq!(opcodes.get(&0x62), Some(&1));
        assert_eq!(opcodes.get(&0x48), Some(&1));
        let mut long = FxHashMap::default();
        let mut long_constants = Vec::new();
        as3_method_fingerprint(&abc, &pools, 1, &mut long, &mut long_constants);
        assert_eq!(long, opcodes);
    }

    #[test]
    fn similarity_bps_basics() {
        assert_eq!(pcode_similarity_bps(&[], &[]), 10_000);
        let a = vec!["getlocal p1".to_owned(), "returnvalue".to_owned()];
        assert_eq!(pcode_similarity_bps(&a, &a), 10_000);
        let b = vec![
            "getlocal p1".to_owned(),
            "kill r0".to_owned(),
            "returnvalue".to_owned(),
        ];
        let score = pcode_similarity_bps(&a, &b);
        assert!(score > 5000 && score < 10_000, "{score}");
        assert_eq!(pcode_similarity_bps(&a, &["x".to_owned()]), 0);
    }

    #[test]
    fn similarity_ignores_line_order() {
        let a = vec!["a".to_owned(), "b".to_owned()];
        let b = vec!["b".to_owned(), "a".to_owned()];
        assert_eq!(pcode_similarity_bps(&a, &b), 10_000);
    }

    fn private_ns_abc(extra_nulls: usize, shared_uses_second: bool) -> (Abc, usize) {
        use crate::abc::{
            Class, Instance, MethodBody, MethodInfo, Namespace, Script, Trait, TraitData,
        };

        let mut abc = Abc::empty();
        abc.constants.strings = vec![
            String::new(),
            "a".into(),
            "b".into(),
            "shared".into(),
            "C".into(),
        ];
        abc.constants.namespaces = vec![Namespace { kind: 0, name: 0 }];
        for _ in 0..extra_nulls {
            abc.constants.namespaces.push(Namespace {
                kind: crate::abc::ns_kind::PRIVATE,
                name: 0,
            });
        }
        let ns1 = abc.constants.namespaces.len();
        abc.constants.namespaces.push(Namespace {
            kind: crate::abc::ns_kind::PRIVATE,
            name: 0,
        });
        let ns2 = abc.constants.namespaces.len();
        abc.constants.namespaces.push(Namespace {
            kind: crate::abc::ns_kind::PRIVATE,
            name: 0,
        });
        let shared_ns = if shared_uses_second { ns2 } else { ns1 };
        abc.constants.multinames = vec![
            Multiname::QName { attr: false, ns: 0, name: 0 },
            Multiname::QName { attr: false, ns: ns1, name: 1 },
            Multiname::QName { attr: false, ns: ns2, name: 2 },
            Multiname::QName { attr: false, ns: shared_ns, name: 3 },
        ];
        let slot_trait = |name: usize, slot_id: usize| Trait {
            name,
            attrs: 0,
            data: TraitData::Slot {
                slot_id,
                type_name: 0,
                value: None,
            },
            metadata: vec![],
        };
        let push_method = |abc: &mut Abc, code: Vec<u8>, traits: Vec<Trait>| {
            let idx = abc.methods.len();
            abc.methods.push(MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 0,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            });
            abc.body_of.push(Some(abc.bodies.len()));
            abc.bodies.push(MethodBody {
                method: idx,
                max_stack: 2,
                max_regs: 2,
                init_scope_depth: 0,
                max_scope_depth: 1,
                code,
                exceptions: vec![],
                traits,
            });
            idx
        };
        let init = push_method(&mut abc, vec![0x47], vec![]);
        let cinit = push_method(&mut abc, vec![0x47], vec![]);
        let iinit = push_method(&mut abc, vec![0x47], vec![]);
        let run = push_method(
            &mut abc,
            vec![0x24, 1, 0x48],
            vec![slot_trait(1, 1), slot_trait(2, 2), slot_trait(3, 3)],
        );
        let pkg = abc.constants.namespaces.len();
        abc.constants.namespaces.push(Namespace {
            kind: crate::abc::ns_kind::PACKAGE,
            name: 0,
        });
        let cls = abc.constants.multinames.len();
        abc.constants.multinames.push(Multiname::QName {
            attr: false,
            ns: pkg,
            name: 4,
        });
        abc.instances.push(Instance {
            name: cls,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![],
        });
        abc.classes.push(Class { cinit, traits: vec![] });
        abc.scripts.push(Script {
            init,
            traits: vec![Trait {
                name: cls,
                attrs: 0,
                data: TraitData::Class { slot_id: 0, class: 0 },
                metadata: vec![],
            }],
        });
        (abc, run)
    }

    #[test]
    fn unnamed_private_namespace_identity_is_stable_and_distinguishes_binding_changes() {
        let (old, root) = private_ns_abc(0, false);
        let (drift, _) = private_ns_abc(5, false);
        let (changed, _) = private_ns_abc(0, true);
        let old_pools = AbcFastPools::new(&old);
        let drift_pools = AbcFastPools::new(&drift);
        let changed_pools = AbcFastPools::new(&changed);
        let (old_raw, old_norm) =
            crate::diff::index::scripts::as3_pcode_both(&old, &old_pools, root, true, true);
        let (drift_raw, drift_norm) =
            crate::diff::index::scripts::as3_pcode_both(&drift, &drift_pools, root, true, true);
        let (_, changed_norm) =
            crate::diff::index::scripts::as3_pcode_both(&changed, &changed_pools, root, true, true);

        assert_ne!(old_raw, drift_raw, "raw p-code keeps ordinal drift");
        assert_eq!(
            old_norm, drift_norm,
            "unreferenced null private entries must not change normalized identity"
        );
        assert!(
            old_norm
                .iter()
                .any(|line| line.contains("PrivateNamespace(null,\"#")),
            "{old_norm:?}"
        );
        assert!(
            old_norm
                .iter()
                .all(|line| !line.contains("PrivateNamespace(null,\"5\")")),
            "{old_norm:?}"
        );
        let (mut reordered, _) = private_ns_abc(0, false);
        let reordered_body = reordered.body_of[root].expect("body");
        reordered.bodies[reordered_body].traits.swap(0, 1);
        let reordered_pools = AbcFastPools::new(&reordered);
        let (_, reordered_norm) =
            crate::diff::index::scripts::as3_pcode_both(&reordered, &reordered_pools, root, false, true);
        assert_eq!(
            old_norm, reordered_norm,
            "identity must not depend on trait traversal order"
        );
        assert_ne!(
            old_norm, changed_norm,
            "moving a member to another unnamed private namespace must be reported"
        );
        let marker_of = |lines: &[String], local: &str| -> String {
            let line = lines
                .iter()
                .find(|l| {
                    l.contains(&format!("\"{local}\"")) && l.contains("PrivateNamespace(null,\"#")
                })
                .unwrap_or_else(|| panic!("missing {local} line in {lines:?}"));
            let start = line.find("PrivateNamespace(null,\"#").unwrap();
            let end = line[start..].find(')').unwrap() + start;
            line[start..=end].to_owned()
        };
        let a_old = marker_of(&old_norm, "a");
        let b_old = marker_of(&old_norm, "b");
        let shared_old = marker_of(&old_norm, "shared");
        let shared_new = marker_of(&changed_norm, "shared");
        assert_eq!(shared_old, a_old);
        assert_ne!(a_old, b_old);
        assert_eq!(
            shared_new,
            marker_of(&changed_norm, "b"),
            "in changed, `shared` must carry the same namespace marker as sibling `b`"
        );
        assert_ne!(
            shared_new,
            marker_of(&changed_norm, "a"),
            "in changed, `shared` must differ from ns1's `a` marker"
        );
        assert_ne!(
            shared_old, shared_new,
            "moving `shared` to a different namespace must change its rendered marker"
        );
    }

    #[test]
    fn unnamed_private_namespace_reverse_difference_is_symmetric() {
        let (old, root) = private_ns_abc(0, false);
        let (changed, _) = private_ns_abc(0, true);
        let old_pools = AbcFastPools::new(&old);
        let changed_pools = AbcFastPools::new(&changed);
        let (_, old_norm) =
            crate::diff::index::scripts::as3_pcode_both(&old, &old_pools, root, false, true);
        let (_, changed_norm) =
            crate::diff::index::scripts::as3_pcode_both(&changed, &changed_pools, root, false, true);
        let (_, reverse_old) =
            crate::diff::index::scripts::as3_pcode_both(&old, &old_pools, root, false, true);
        let (_, reverse_changed) =
            crate::diff::index::scripts::as3_pcode_both(&changed, &changed_pools, root, false, true);
        assert_ne!(old_norm, changed_norm);
        assert_ne!(reverse_changed, reverse_old);
    }

    #[test]
    fn private_ns_rewrite_leaves_unquoted_and_quoted_string_literals_untouched() {
        let mut abc = test_abc(vec![0x2c, 2, 0x29, 0x2c, 3, 0x48]);
        abc.constants.strings = vec![
            String::new(),
            "x".into(),
            "PrivateNamespace(null)".into(),
            "PrivateNamespace(null,\"385\")".into(),
        ];
        let lines = format_as3_method_pcode(&abc, 0, false);
        assert!(
            lines
                .iter()
                .any(|line| line == "pushstring \"PrivateNamespace(null)\""),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line == "pushstring \"PrivateNamespace(null,\\\"385\\\")\""),
            "{lines:?}"
        );

        let mut map = LocalPrivateNsMap::default();
        let rewritten = map.rewrite_owned(
            "pushstring \"PrivateNamespace(null)\" QName(PrivateNamespace(null),\"x\")".into(),
        );
        assert_eq!(
            rewritten,
            "pushstring \"PrivateNamespace(null)\" QName(PrivateNamespace(null,\"#0\"),\"x\")"
        );
    }

    fn caller_abc(get_disp: usize, set_disp: usize, call_disp: usize) -> (Abc, usize) {
        use crate::abc::{Class, Instance, MethodBody, MethodInfo, Namespace, Script, Trait, TraitData};

        let mut abc = Abc::empty();
        abc.constants.strings = vec![
            String::new(),
            "C".into(),
            "prop".into(),
            "caller".into(),
        ];
        let pkg = abc.constants.namespaces.len();
        abc.constants.namespaces.push(Namespace {
            kind: crate::abc::ns_kind::PACKAGE,
            name: 0,
        });
        abc.constants.multinames = vec![
            Multiname::QName { attr: false, ns: 0, name: 0 },
            Multiname::QName { attr: false, ns: pkg, name: 1 },
            Multiname::QName { attr: false, ns: pkg, name: 2 },
            Multiname::QName { attr: false, ns: pkg, name: 3 },
        ];
        let push_method = |abc: &mut Abc, code: Vec<u8>| {
            let idx = abc.methods.len();
            abc.methods.push(MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 0,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            });
            abc.body_of.push(Some(abc.bodies.len()));
            abc.bodies.push(MethodBody {
                method: idx,
                max_stack: 4,
                max_regs: 4,
                init_scope_depth: 0,
                max_scope_depth: 1,
                code,
                exceptions: vec![],
                traits: vec![],
            });
            idx
        };
        let init = push_method(&mut abc, vec![0x47]);
        let cinit = push_method(&mut abc, vec![0x47]);
        let iinit = push_method(&mut abc, vec![0x47]);
        let m_get = push_method(&mut abc, vec![0x47]);
        let m_set = push_method(&mut abc, vec![0x47]);
        let caller = push_method(
            &mut abc,
            vec![0xd0, 0x43, call_disp as u8, 0x00, 0x48],
        );
        abc.instances.push(Instance {
            name: 1,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![
                Trait {
                    name: 2,
                    attrs: 0,
                    data: TraitData::Getter {
                        disp_id: get_disp,
                        method: m_get,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: 2,
                    attrs: 0,
                    data: TraitData::Setter {
                        disp_id: set_disp,
                        method: m_set,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: 3,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: 0,
                        method: caller,
                    },
                    metadata: vec![],
                },
            ],
        });
        abc.classes.push(Class { cinit, traits: vec![] });
        abc.scripts.push(Script {
            init,
            traits: vec![Trait {
                name: 1,
                attrs: 0,
                data: TraitData::Class { slot_id: 0, class: 0 },
                metadata: vec![],
            }],
        });
        (abc, caller)
    }

    #[test]
    fn getter_setter_dispatch_swap_is_visible_in_both_directions() {
        let (old_abc, old_caller) = caller_abc(5, 6, 5);
        let (new_abc, new_caller) = caller_abc(6, 5, 5);
        let old_pools = AbcFastPools::new(&old_abc);
        let new_pools = AbcFastPools::new(&new_abc);
        let (_, old_norm) = crate::diff::index::scripts::as3_pcode_both(
            &old_abc,
            &old_pools,
            old_caller,
            false,
            true,
        );
        let (_, new_norm) = crate::diff::index::scripts::as3_pcode_both(
            &new_abc,
            &new_pools,
            new_caller,
            false,
            true,
        );
        assert!(
            old_norm.iter().any(|line| line.contains("disp<getter ")),
            "{old_norm:?}"
        );
        assert!(
            new_norm.iter().any(|line| line.contains("disp<setter ")),
            "{new_norm:?}"
        );
        assert_ne!(old_norm, new_norm);
        let (_, reverse_old) = crate::diff::index::scripts::as3_pcode_both(
            &old_abc,
            &old_pools,
            old_caller,
            false,
            true,
        );
        let (_, reverse_new) = crate::diff::index::scripts::as3_pcode_both(
            &new_abc,
            &new_pools,
            new_caller,
            false,
            true,
        );
        assert_ne!(reverse_new, reverse_old);
    }

    #[test]
    fn decode_body_invalid_branch_and_lookup_targets_match_raw_failures_without_panicking() {
        use crate::diff::pcode_norm::raw::disassemble_checked_raw;
        use crate::abc::opcodes::Dialect;

        let check = |code: Vec<u8>, expect_failure: bool| {
            let abc = test_abc(code.clone());
            let body = &abc.bodies[0];
            let raw = disassemble_checked_raw(&code, &[], Dialect::default());
            let decoded = decode_body(&abc, body);
            assert_eq!(
                decoded.has_failures, raw.has_failures,
                "decode_body must mirror raw failure flags for {code:?}"
            );
            assert_eq!(decoded.has_failures, expect_failure, "{code:?}");
            let norm = format_as3_method_pcode(&abc, 0, false);
            let strict = format_as3_method_pcode(&abc, 0, true);
            (norm, strict)
        };

        // The exclusive end of a protected range is not an executable target (AVM2 §3.4).
        check(vec![0x10, 0, 0, 0], true);
        check(vec![0x26, 0x11, 1, 0, 0, 0x47], true);
        check(vec![0x24, 0, 0x1b, 9, 0, 0, 0, 8, 0, 0, 0x47], true);
        check(vec![0x24, 0, 0x1b, 8, 0, 0, 0, 9, 0, 0, 0x47], true);
        check(vec![0x24, 0, 0x1b, 8, 0, 0, 0, 8, 0, 0, 0x47], false);

        // Negative branch target: jump -10 from end 4 lands at -6.
        let (norm, strict) = check(vec![0x10, 0xf6, 0xff, 0xff, 0x47], true);
        assert!(
            norm.iter().any(|line| line.contains("invalid-neg-0006")),
            "{norm:?}"
        );
        assert!(
            strict.iter().any(|line| line.contains("invalid-neg-0006")),
            "{strict:?}"
        );

        // Out-of-bounds branch target: jump +100 from end 4 lands past code end 5.
        let (norm, strict) = check(vec![0x10, 0x64, 0x00, 0x00, 0x47], true);
        assert!(
            norm.iter().any(|line| line.contains("invalid-ofs0068")),
            "{norm:?}"
        );
        assert!(
            strict.iter().any(|line| line.contains("ofs0068")),
            "{strict:?}"
        );

        // LookupSwitch case offsets that land mid-switch or before the body start.
        let (norm, _) = check(
            vec![
                0x1b, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x47,
            ],
            true,
        );
        assert!(
            norm.iter().any(|line| line.contains("invalid-ofs0005")),
            "{norm:?}"
        );
        check(
            vec![
                0x1b, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0x47,
            ],
            true,
        );

        // A legal boundary target and a truncated lookupswitch remain failure-consistent.
        check(vec![0x10, 0x00, 0x00, 0x00, 0x47], false);
        check(vec![0x47, 0x1b, 0x00, 0x00, 0x00, 0x01], true);

        // An exception handler target past the end of the code must fail in both the linear
        // decoder and the raw fallback instead of being silently ignored by one path.
        let code = vec![0x47];
        let mut abc = test_abc(code.clone());
        abc.bodies[0].exceptions = vec![Exception {
            start: 0,
            end: 1,
            target: 9,
            type_name: 0,
            var_name: 0,
        }];
        let raw = disassemble_checked_raw(&code, &[9], Dialect::default());
        let decoded = decode_body(&abc, &abc.bodies[0]);
        assert!(raw.has_failures, "raw must flag an out-of-range handler target");
        assert_eq!(
            decoded.has_failures, raw.has_failures,
            "linear decode must agree with raw for an out-of-range handler target"
        );
        let norm = format_as3_method_pcode(&abc, 0, false);
        assert!(
            norm.iter().any(|line| line.contains("undecoded bytecode")),
            "out-of-range handler target must stay visible as a decode failure: {norm:?}"
        );
    }

    #[test]
    fn scope_index_width_depends_on_the_opcode() {
        // AVM2 p. 65: getscopeobject uses a byte, even with the high bit set.
        for (code, index, next) in [
            (vec![0x65, 0x7f, 0x48], 127, 2),
            (vec![0x65, 0x80, 0x48], 128, 2),
            (vec![0x65, 0xff, 0x48], 255, 2),
            (vec![0x67, 0x80, 0x01, 0x48], 128, 3),
        ] {
            let abc = test_abc(code.clone());
            for disasm in [
                decode_body(&abc, &abc.bodies[0]),
                raw::disassemble_checked_raw(&code, &[], Dialect::default()),
            ] {
                assert!(!disasm.has_failures);
                let op = disasm.items[0].as_instruction().unwrap();
                assert_eq!(op.operands, [index]);
                assert_eq!(disasm.items[1].offset(), next);
                assert_eq!(disasm.items[1].as_instruction().unwrap().code, 0x48);
            }
        }
    }

    #[test]
    fn invalid_exception_starts_are_not_rounded_to_the_next_instruction() {
        let mut abc = test_abc(vec![0xf0, 1, 0x47, 0x29, 0x47]);
        for (start, end) in [(1, 2), (5, 5), (3, 2), (0, 6)] {
            abc.bodies[0].exceptions = vec![Exception {
                start,
                end,
                target: 3,
                type_name: 0,
                var_name: 0,
            }];
            assert!(
                decode_body(&abc, &abc.bodies[0]).has_failures,
                "{start}..{end}"
            );
            if start == 1 {
                let norm = format_as3_method_pcode(&abc, 0, false);
                assert!(
                    norm.iter().any(|l| l.contains("from invalid-ofs0001")),
                    "{norm:?}"
                );
            }
        }
    }

    #[test]
    fn handler_requires_an_instruction_but_range_end_can_equal_length() {
        let mut abc = test_abc(vec![0x47]);
        for target in [0, 1] {
            abc.bodies[0].exceptions = vec![Exception {
                start: 0,
                end: 1,
                target,
                type_name: 0,
                var_name: 0,
            }];
            let raw = raw::disassemble_checked_raw(&[0x47], &[target], Dialect::default());
            assert_eq!(raw.has_failures, target == 1);
            assert_eq!(
                decode_body(&abc, &abc.bodies[0]).has_failures,
                raw.has_failures
            );
        }
    }

    #[test]
    fn scope_events_only_emit_in_strict_pcode() {
        let abc = test_abc(vec![0xd1, 0x48]);
        let norm = format_as3_method_pcode(&abc, 0, false);
        assert!(
            norm.iter().all(|line| !line.starts_with("scope ")),
            "{norm:?}"
        );
        let strict = format_as3_method_pcode(&abc, 0, true);
        assert!(
            strict.iter().any(|line| line == "scope init=1 max=2"),
            "{strict:?}"
        );

        let mut changed = test_abc(vec![0xd1, 0x48]);
        changed.bodies[0].init_scope_depth = 5;
        changed.bodies[0].max_scope_depth = 9;
        assert_eq!(
            format_as3_method_pcode(&abc, 0, false),
            format_as3_method_pcode(&changed, 0, false),
            "scope-depth-only drift folds in normalized Auto/As output"
        );
        assert_ne!(
            format_as3_method_pcode(&abc, 0, true),
            format_as3_method_pcode(&changed, 0, true),
            "raw/pcode strict output retains scope depth"
        );

        let encode = |abc: &Abc| {
            let pools = AbcFastPools::new(abc);
            let body = &abc.bodies[0];
            let mut bytes = Vec::new();
            let mut encoder = CanonEncoder::new(&mut bytes, 2);
            encode_body(
                &mut encoder,
                abc,
                &pools,
                body,
                &decode_body(abc, body),
                false,
                &mut MethodIds::new(0),
                None,
            );
            bytes
        };
        assert_eq!(encode(&abc), encode(&changed));
    }

    fn insert_middle_fixture(mid_kind: u8, merge_into_first: bool) -> (Abc, usize, usize) {
        use crate::abc::{
            Class, Instance, MethodBody, MethodInfo, Namespace, Script, Trait, TraitData,
        };
        let mut abc = Abc::empty();
        abc.constants.namespaces = vec![
            Namespace { kind: 0, name: 0 },
            Namespace {
                kind: crate::abc::ns_kind::PACKAGE,
                name: 0,
            },
        ];
        let ns1 = abc.constants.namespaces.len();
        abc.constants.namespaces.push(Namespace {
            kind: crate::abc::ns_kind::PRIVATE,
            name: 0,
        });
        let ns_mid = if mid_kind == 1 {
            let id = abc.constants.namespaces.len();
            abc.constants.namespaces.push(Namespace {
                kind: crate::abc::ns_kind::PRIVATE,
                name: 0,
            });
            Some(id)
        } else {
            for _ in 0..(if mid_kind == 2 { 4 } else { 0 }) {
                abc.constants.namespaces.push(Namespace {
                    kind: crate::abc::ns_kind::PRIVATE,
                    name: 0,
                });
            }
            None
        };
        let ns2 = abc.constants.namespaces.len();
        abc.constants.namespaces.push(Namespace {
            kind: crate::abc::ns_kind::PRIVATE,
            name: 0,
        });
        let ns2_actual = if merge_into_first { ns1 } else { ns2 };

        let mn_alpha = crate::abc::pool::qname(&mut abc, ns1, "alpha");
        let mn_beta = crate::abc::pool::qname(&mut abc, ns2_actual, "beta");
        let mn_mid = ns_mid.map(|id| crate::abc::pool::qname(&mut abc, id, "gamma"));
        let cls1_mn = crate::abc::pool::qname(&mut abc, 1, "C1");
        let cls2_mn = crate::abc::pool::qname(&mut abc, 1, "C2");
        let name_mid = crate::abc::pool::qname(&mut abc, 1, "gamma");
        let name_a = crate::abc::pool::qname(&mut abc, 1, "method_a");
        let name_b = crate::abc::pool::qname(&mut abc, 1, "method_b");

        let push_method = |abc: &mut Abc, code: Vec<u8>| {
            let idx = abc.methods.len();
            abc.methods.push(MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 0,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            });
            abc.body_of.push(Some(abc.bodies.len()));
            abc.bodies.push(MethodBody {
                method: idx,
                max_stack: 4,
                max_regs: 4,
                init_scope_depth: 0,
                max_scope_depth: 1,
                code,
                exceptions: vec![],
                traits: vec![],
            });
            idx
        };
        let slot_trait = |name: usize, slot_id: usize| Trait {
            name,
            attrs: 0,
            data: TraitData::Slot {
                slot_id,
                type_name: 0,
                value: None,
            },
            metadata: vec![],
        };
        let method_trait = |name: usize, method: usize| Trait {
            name,
            attrs: 0,
            data: TraitData::Method { disp_id: 0, method },
            metadata: vec![],
        };
        let init = push_method(&mut abc, vec![0x47]);
        let cinit1 = push_method(&mut abc, vec![0x47]);
        let iinit1 = push_method(&mut abc, vec![0x47]);
        let cinit2 = push_method(&mut abc, vec![0x47]);
        let iinit2 = push_method(&mut abc, vec![0x47]);
        let run_a = push_method(&mut abc, vec![0x60, mn_alpha as u8, 0x29, 0x47]);
        let body_a = abc.body_of[run_a].unwrap();
        abc.bodies[body_a].traits.push(slot_trait(mn_alpha, 1));
        let mut mid_method = None;
        if let Some(mn_mid) = mn_mid {
            let run_mid = push_method(&mut abc, vec![0x60, mn_mid as u8, 0x29, 0x47]);
            mid_method = Some(run_mid);
            let body_mid = abc.body_of[run_mid].unwrap();
            abc.bodies[body_mid].traits.push(slot_trait(mn_mid, 1));
        }
        let run_b = push_method(&mut abc, vec![0x60, mn_beta as u8, 0x29, 0x47]);
        let body_b = abc.body_of[run_b].unwrap();
        abc.bodies[body_b].traits.push(slot_trait(mn_beta, 1));

        abc.instances.push(Instance {
            name: cls1_mn,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit: iinit1,
            traits: vec![],
        });
        abc.classes.push(Class {
            cinit: cinit1,
            traits: vec![method_trait(name_a, run_a)],
        });
        let mut cls2_static_traits = vec![method_trait(name_b, run_b)];
        if let Some(method) = mid_method {
            cls2_static_traits.push(method_trait(name_mid, method));
        }
        abc.instances.push(Instance {
            name: cls2_mn,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit: iinit2,
            traits: vec![],
        });
        abc.classes.push(Class {
            cinit: cinit2,
            traits: cls2_static_traits,
        });
        abc.scripts.push(Script {
            init,
            traits: vec![
                Trait {
                    name: cls1_mn,
                    attrs: 0,
                    data: TraitData::Class {
                        slot_id: 1,
                        class: 0,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: cls2_mn,
                    attrs: 0,
                    data: TraitData::Class {
                        slot_id: 2,
                        class: 1,
                    },
                    metadata: vec![],
                },
            ],
        });
        (abc, run_a, run_b)
    }

    fn abc_to_test_swf(abc: &Abc) -> crate::Swf {
        let mut bytes = vec![0; 5];
        bytes.extend(abc.to_bytes());
        let swf = crate::Swf::new(
            10,
            crate::types::Rect {
                x_min: 0,
                x_max: 800,
                y_min: 0,
                y_max: 600,
            },
            24.0,
            1,
            vec![
                crate::Tag::new(crate::tags::code::DO_ABC2, bytes),
                crate::Tag::new(crate::tags::code::SHOW_FRAME, vec![]),
                crate::Tag::new(crate::tags::code::END, vec![]),
            ],
        );
        let bytes = swf
            .save(&crate::SaveOptions {
                compression: crate::Compression::None,
                encrypt: false,
            })
            .unwrap();
        crate::Swf::parse(&bytes).unwrap()
    }

    fn norm_graph_bytes_for(abc: &Abc, method: usize) -> Vec<u8> {
        let pools = AbcFastPools::new(abc);
        let graph = crate::diff::index::scripts::method_graph(abc, &pools, method);
        let mut out = Vec::new();
        crate::diff::index::as3_format::encode_graph(abc, &pools, &graph, false, &mut out);
        out
    }

    fn test_script_opts(mode: crate::diff::ScriptMode) -> crate::diff::DiffOptions {
        crate::diff::DiffOptions {
            kinds: [crate::diff::DiffKind::Export(crate::export::Kind::Scripts)].into(),
            script_mode: mode,
            ..Default::default()
        }
    }

    #[test]
    fn inserted_private_namespace_does_not_shift_existing_labels() {
        let (old, old_a, old_b) = insert_middle_fixture(0, false);
        let a_swf = abc_to_test_swf(&old);
        for (label, kind) in [("middle inserted referenced ns", 1), ("unreferenced null pool pads", 2)] {
            let (other, new_a, new_b) = insert_middle_fixture(kind, false);
            for (name, m_old, m_new) in [("method_a", old_a, new_a), ("method_b", old_b, new_b)] {
                let old_lines = norm_lines_for(&old, m_old);
                let new_lines = norm_lines_for(&other, m_new);
                assert!(old_lines.iter().any(|line| line.contains("PrivateNamespace(null,\"#h")), "{old_lines:?}");
                assert_eq!(
                    old_lines, new_lines,
                    "{label}: {name} normalized p-code must stay identical"
                );
                assert_eq!(
                    norm_graph_bytes_for(&old, m_old),
                    norm_graph_bytes_for(&other, m_new),
                    "{label}: {name} graph encoding must stay identical"
                );
            }
            let b_swf = abc_to_test_swf(&other);
            for mode in [crate::diff::ScriptMode::Auto, crate::diff::ScriptMode::As] {
                for (forward, lhs, rhs) in [(true, &a_swf, &b_swf), (false, &b_swf, &a_swf)] {
                    let report = crate::diff::diff_swfs(lhs, rhs, &test_script_opts(mode)).unwrap();
                    if kind == 2 {
                        assert!(!report.has_differences(), "{mode:?} {label}: {report:#?}");
                        continue;
                    }
                    assert_eq!(report.scripts.len(), 1, "{mode:?} {label}: {report:#?}");
                    for script in &report.scripts {
                        let crate::diff::ScriptChange::Modified {
                            structure, units, ..
                        } = &script.change
                        else {
                            panic!("{mode:?} {label}: unexpected non-modified script: {report:#?}");
                        };
                        assert_eq!(units.len(), 1, "{mode:?} {label}: {report:#?}");
                        for u in units {
                            let ok_verdict = if forward {
                                u.verdict == crate::diff::SemanticVerdict::Added
                            } else {
                                u.verdict == crate::diff::SemanticVerdict::Removed
                            };
                            assert!(
                                ok_verdict && u.name.contains("gamma"),
                                "{mode:?} {label}: existing unit must not be modified/removed: {report:#?}"
                            );
                        }
                        for field in structure {
                            assert!(
                                field.field.contains("gamma"),
                                "{mode:?} {label}: existing structure field must not drift: {field:#?}"
                            );
                        }
                    }
                }
            }
        }

    }

    #[test]
    fn private_namespace_merge_and_split_are_reported_without_other_edits() {
        for class_owned in [false, true] {
            let make = |merge| {
                let (mut abc, a, b) = insert_middle_fixture(1, merge);
                if class_owned {
                    for (i, method) in [a, b].into_iter().enumerate() {
                        abc.instances[i].traits = abc.body(method).unwrap().traits.clone();
                    }
                }
                (abc, b)
            };
            let (separate, before) = make(false);
            let (merged, after) = make(true);
            assert_ne!(norm_graph_bytes_for(&separate, before), norm_graph_bytes_for(&merged, after));
            let old = abc_to_test_swf(&separate);
            let new = abc_to_test_swf(&merged);
            for mode in [crate::diff::ScriptMode::Auto, crate::diff::ScriptMode::As, crate::diff::ScriptMode::Pcode] {
                for (lhs, rhs) in [(&old, &new), (&new, &old)] {
                    let report = crate::diff::diff_swfs(lhs, rhs, &test_script_opts(mode)).unwrap();
                    assert!(report.has_differences(), "{mode:?} class_owned={class_owned}: {report:#?}");
                }
            }
        }
    }

    fn norm_lines_for(abc: &Abc, method: usize) -> Vec<String> {
        let pools = AbcFastPools::new(abc);
        crate::diff::index::scripts::as3_pcode_both(abc, &pools, method, false, true).1
    }

    #[test]
    fn one_more_use_keeps_the_private_namespace_label() {
        let (old, a, _) = insert_middle_fixture(0, false);
        let mut new = old.clone();
        let body = new.body_of[a].unwrap();
        let mut more = new.bodies[body].clone();
        more.method = new.methods.len();
        new.methods.push(new.methods[a].clone());
        new.body_of.push(Some(new.bodies.len()));
        new.bodies.push(more);
        assert_eq!(norm_lines_for(&old, a), norm_lines_for(&new, a));
        assert_eq!(norm_graph_bytes_for(&old, a), norm_graph_bytes_for(&new, a));
        let old_swf = abc_to_test_swf(&old);
        let new_swf = abc_to_test_swf(&new);
        for mode in [crate::diff::ScriptMode::Auto, crate::diff::ScriptMode::As] {
            for (lhs, rhs) in [(&old_swf, &new_swf), (&new_swf, &old_swf)] {
                let report = crate::diff::diff_swfs(lhs, rhs, &test_script_opts(mode)).unwrap();
                assert_eq!(report.summary.modified, 0, "{mode:?}: {report:#?}");
            }
        }
        // Add the same getlex/pop use that method_a already contains:
        // `[0x60, 0x02, 0x29, 0x47]` for the fixture's `alpha` multiname. It must not move
        // method_a's graph bytes (the namespace already uses this token).
        // A repeated identical use in the cloned method is also deduplicated; neither its
        // footprint nor the original method's label changes.
        let clone_idx = new.bodies.len() - 1;
        let alpha_mn = new.bodies[clone_idx].code[1];
        new.bodies[clone_idx].code.extend([0x60, alpha_mn, 0x29]);
        assert_eq!(norm_graph_bytes_for(&old, a), norm_graph_bytes_for(&new, a));
    }

    #[test]
    fn anonymous_private_namespace_use_swap_changes_normalized_output() {
        use crate::abc::Namespace;
        let build = |swap: bool| {
            let mut abc = Abc::empty();
            abc.constants.strings = vec![String::new(), "x".into()];
            abc.constants.namespaces = vec![
                Namespace { kind: 0, name: 0 },
                Namespace { kind: crate::abc::ns_kind::PRIVATE, name: 0 },
                Namespace { kind: crate::abc::ns_kind::PRIVATE, name: 0 },
            ];
            abc.constants.multinames = vec![
                Multiname::QName { attr: false, ns: 0, name: 0 },
                Multiname::QName { attr: false, ns: 1, name: 1 },
                Multiname::QName { attr: false, ns: 2, name: 1 },
            ];
            let (first, second): (u8, u8) = if swap { (2, 1) } else { (1, 2) };
            let code = vec![0x60, first, 0x60, second, 0x48];
            abc.methods = vec![MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 0,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            }];
            abc.bodies = vec![MethodBody {
                method: 0,
                max_stack: 2,
                max_regs: 2,
                init_scope_depth: 0,
                max_scope_depth: 1,
                code,
                exceptions: vec![],
                traits: vec![],
            }];
            abc.body_of = vec![Some(0)];
            let pools = AbcFastPools::new(&abc);
            let (raw, norm) = crate::diff::index::scripts::as3_pcode_both(&abc, &pools, 0, true, true);
            (raw, norm)
        };
        let (old_raw, old_norm) = build(false);
        let (new_raw, new_norm) = build(true);
        assert_ne!(old_raw, new_raw);
        assert_ne!(old_norm, new_norm, "swapped anonymous private namespaces must differ");
    }
}
