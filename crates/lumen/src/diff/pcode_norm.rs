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
use crate::abc::{ns_kind, Abc, Instance, MethodBody, Multiname, Trait, TraitData};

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
    method_contexts: FxHashMap<usize, String>,
}

impl<'a> UsageScanner<'a> {
    fn new(abc: &'a Abc, norm: &'a NameCache, candidates: &'a FxHashSet<usize>) -> Self {
        Self {
            abc,
            norm,
            candidates,
            tokens: FxHashMap::default(),
            multinames: FxHashMap::default(),
            method_contexts: FxHashMap::default(),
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

    fn method_context(&mut self, method: usize) -> String {
        if let Some(ctx) = self.method_contexts.get(&method) {
            return ctx.clone();
        }
        let abc = self.abc;
        let Some(info) = abc.methods.get(method) else {
            return "<missing>".to_owned();
        };
        let name = abc
            .constants
            .string(info.name)
            .filter(|s| !s.is_empty())
            .map_or_else(String::new, |s| format!("\"{}\"", escape_pcode(s)));
        let (ret, _) = self.multiname(info.return_type);
        let mut parts = Vec::with_capacity(info.param_types.len() + 3);
        parts.push(format!("name={name}"));
        parts.push(format!("flags=0x{:02x}", info.flags));
        parts.push(format!("ret={ret}"));
        for (pos, &param) in info.param_types.iter().enumerate() {
            let (shape, _) = self.multiname(param);
            parts.push(format!("p{pos}={shape}"));
        }
        let ctx = parts.join("|");
        self.method_contexts.insert(method, ctx.clone());
        ctx
    }

    fn class_context(&mut self, inst: &Instance) -> String {
        let (name, _) = self.multiname(inst.name);
        let (super_name, _) = self.multiname(inst.super_name);
        let mut interfaces = Vec::with_capacity(inst.interfaces.len());
        for &iface in &inst.interfaces {
            let (shape, _) = self.multiname(iface);
            interfaces.push(shape);
        }
        interfaces.sort_unstable();
        format!(
            "name={name}|super={super_name}|flags=0x{:02x}|implements=[{}]",
            inst.flags,
            interfaces.join(",")
        )
    }

    fn trait_shape(&mut self, t: &Trait) -> String {
        let local = quoted_local(self.abc, t.name);
        let (shape, _) = self.multiname(t.name);
        format!("{}:{local}:{shape}", t.kind())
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
            let init = self.method_context(abc.scripts[si].init);
            let mut shapes = Vec::with_capacity(abc.scripts[si].traits.len());
            for t in &abc.scripts[si].traits {
                shapes.push(self.trait_shape(t));
            }
            shapes.sort_unstable();
            let scope = format!("script:init={init};traits=[{}]", shapes.join(","));
            for t in &abc.scripts[si].traits {
                self.scan_trait(t, &scope, false);
            }
        }

        let class_count = abc.instances.len().max(abc.classes.len());
        for ci in 0..class_count {
            let class_scope = abc.instances.get(ci).map_or_else(
                || "class:<missing>".to_owned(),
                |inst| format!("class:{}", self.class_context(inst)),
            );
            if let Some(inst) = abc.instances.get(ci) {
                let (name_shape, refs) = self.multiname(inst.name);
                let token = format!("class_name:{class_scope}:{name_shape}");
                self.note_refs(&refs, &token);
                let (super_shape, refs) = self.multiname(inst.super_name);
                let token = format!("super:{class_scope}:{super_shape}");
                self.note_refs(&refs, &token);
                for &iface in &inst.interfaces {
                    let (shape, refs) = self.multiname(iface);
                    let token = format!("interface:{class_scope}:{shape}");
                    self.note_refs(&refs, &token);
                }
                if self.candidates.contains(&inst.protected_ns) {
                    let ns_shape = usage_ns_shape(self.norm, self.candidates, inst.protected_ns);
                    self.note(
                        inst.protected_ns,
                        format!("protected_ns:{class_scope}:{ns_shape}"),
                    );
                }
                for t in &inst.traits {
                    self.scan_trait(t, &class_scope, false);
                }
            }
            if let Some(cls) = abc.classes.get(ci) {
                for t in &cls.traits {
                    self.scan_trait(t, &class_scope, true);
                }
            }
        }

        for body in &abc.bodies {
            let mctx = self.method_context(body.method);
            let body_scope = format!("body:{mctx}");
            for t in &body.traits {
                self.scan_trait(t, &body_scope, false);
            }
            let legacy = (abc.major, abc.minor) <= (46, 15);
            for e in &body.exceptions {
                if !(legacy && e.type_name != 0) {
                    let (shape, refs) = self.multiname(e.type_name);
                    let token = format!("catch_type:{mctx}:{shape}");
                    self.note_refs(&refs, &token);
                }
                let (shape, refs) = self.multiname(e.var_name);
                let token = format!("catch_var:{mctx}:{shape}");
                self.note_refs(&refs, &token);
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
                            let (shape, refs) = self.multiname(idx);
                            let token = format!("ins_mn:{mctx}:0x{:02x}:{shape}", ins.code);
                            self.note_refs(&refs, &token);
                        }
                        Operand::NamespaceIndex => {
                            if idx == 0 || idx >= abc.constants.namespaces.len().max(1) {
                                continue;
                            }
                            self.note(idx, format!("ins_ns:{mctx}:0x{:02x}", ins.code));
                        }
                        _ => {}
                    }
                }
            }
        }

        for mi in 0..abc.methods.len() {
            let mctx = self.method_context(mi);
            let method = &abc.methods[mi];
            let (ret_shape, refs) = self.multiname(method.return_type);
            let token = format!("method_type:{mctx}:ret:{ret_shape}");
            self.note_refs(&refs, &token);
            for (pos, &param) in method.param_types.iter().enumerate() {
                let (shape, refs) = self.multiname(param);
                let token = format!("method_type:{mctx}:{pos}:{shape}");
                self.note_refs(&refs, &token);
            }
            for (pos, opt) in method.optional.iter().enumerate() {
                if is_ns_value_kind(opt.kind) {
                    self.note(opt.index, format!("method_default:{mctx}:{pos}:0x{:02x}", opt.kind));
                }
            }
        }
    }
}

#[derive(Default)]
struct StablePrivateNames {
    ns_map: FxHashMap<usize, String>,
    raw_map: FxHashMap<String, String>,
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
        // Rank only namespaces that are actually referenced, in raw constant-pool order.
        // Unreferenced null entries inserted around them must not shift identities, while
        // swapping which raw namespace an instruction uses changes the rendered marker.
        // Traversal order (trait/body scanning) never affects this order.
        let mut referenced: Vec<usize> = scanner
            .tokens
            .into_iter()
            .filter_map(|(idx, tokens)| (!tokens.is_empty()).then_some(idx))
            .collect();
        referenced.sort_unstable();
        let mut stable = Self::default();
        for (rank, idx) in referenced.into_iter().enumerate() {
            let text = format!("PrivateNamespace(null,\"#{rank}\")");
            stable.ns_map.insert(idx, text.clone());
            stable.raw_map.insert(norm.ns(idx).to_owned(), text);
        }
        stable
    }
}

/// A per-ABC view over [`NameCache`] that gives unowned unnamed private namespaces a stable
/// identity and otherwise delegates namespace and multiname rendering to the underlying cache.
/// Raw mode and raw-name parameter paths can still coerce to the inner cache through [`Deref`].
pub(in crate::diff) struct AbcNames {
    inner: NameCache,
    stable: StablePrivateNames,
}

impl AbcNames {
    fn raw(inner: NameCache) -> Self {
        Self {
            inner,
            stable: StablePrivateNames::default(),
        }
    }

    fn normalized(inner: NameCache, stable: StablePrivateNames) -> Self {
        Self { inner, stable }
    }

    fn inner(&self) -> &NameCache {
        &self.inner
    }

    pub(in crate::diff) fn multiname(&self, abc: &Abc, idx: usize, sort_set: bool) -> String {
        let text = self.inner.multiname(abc, idx, sort_set);
        if self.stable.raw_map.is_empty() {
            return text;
        }
        events::rewrite_namespace_tokens(&text, |raw| self.stable.raw_map.get(raw).cloned())
            .into_owned()
    }

    pub(in crate::diff) fn ns(&self, idx: usize) -> &str {
        self.stable
            .ns_map
            .get(&idx)
            .map_or_else(|| self.inner.ns(idx), String::as_str)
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
        let norm_inner = abc.build_name_cache(true);
        let stable = StablePrivateNames::compute(abc, &norm_inner);
        let norm_names = AbcNames::normalized(norm_inner, stable);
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
    let recover = || {
        let handlers: Vec<_> = body.exceptions.iter().map(|e| e.target).collect();
        disassemble_checked_raw(&body.code, &handlers, dialect)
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
    let is_interior = |target: usize| {
        target < end
            && items
                .binary_search_by_key(&target, DisasmItem::offset)
                .is_err()
    };
    // Match the raw disassembler's target validation exactly: a branch or switch target is
    // valid only when it is non-negative, within the body, and lands on an instruction start or
    // exactly at the code end. Negative, past-the-end, overflowing and interior targets all force
    // the recovery path so `has_failures` agrees with `disassemble_checked_raw`.
    let is_valid_target = |target: i64| match usize::try_from(target) {
        Ok(addr) if addr <= end => {
            addr == end || items.binary_search_by_key(&addr, DisasmItem::offset).is_ok()
        }
        _ => false,
    };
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
            .any(|e| e.target > end || is_interior(e.target))
    {
        return recover();
    }
    Disassembly {
        items,
        has_failures: false,
    }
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
                .any(|line| line.contains("PrivateNamespace(null,\"#0\")")),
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
        assert!(
            old_norm
                .iter()
                .any(|line| line.contains("PrivateNamespace(null,\"#0\"") && line.contains("\"shared\"")),
            "{old_norm:?}"
        );
        assert!(
            changed_norm
                .iter()
                .any(|line| line.contains("PrivateNamespace(null,\"#1\"") && line.contains("\"shared\"")),
            "{changed_norm:?}"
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
