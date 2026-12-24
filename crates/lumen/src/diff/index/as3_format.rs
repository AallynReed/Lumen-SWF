//! Rendering ABC pool entries as the stable text the diff compares.
//!
//! Trait names, signatures, metadata, and slot layouts are all rendered here, and the same
//! rendering feeds the canonical fingerprints used to pair and compare packs. Keeping the
//! single source of truth in one module is what makes the rendered form and the fingerprint
//! form provably agree.

use std::collections::BTreeSet;

use crate::abc::decomp::inspection::Owner;
use crate::diff::names::NameCache;
use crate::diff::pcode_norm::raw::Disassembly;
use crate::abc::{self, ns_kind, trait_attr, Abc, Trait, TraitData};
use crate::diff::pcode_norm::{
    decode_body, declared_slot, effective_slots, encode_body, method_signature, name, render_body,
    string_ref, string_text, value, AbcFastPools, CanonEncoder, LocalPrivateNsMap, MethodIds,
};


pub(super) fn trait_name(abc: &Abc, t: &Trait) -> String {
    match abc.constants.multinames.get(t.name) {
        Some(abc::Multiname::QName { name, .. } | abc::Multiname::RtqName { name, .. } | abc::Multiname::Multiname { name, .. }) => {
            abc.str(*name).to_owned()
        }
        _ => crate::diff::names::multiname_pcode(abc, t.name),
    }
}

pub(in crate::diff) fn ns_qualifier(abc: &Abc, names: &NameCache, mn_idx: usize) -> String {
    let ns = match abc.constants.multinames.get(mn_idx) {
        Some(abc::Multiname::QName { ns, .. }) => *ns,
        _ => return String::new(),
    };
    if ns == 0 {
        return String::new();
    }
    let Some(ns_rec) = abc.constants.namespaces.get(ns) else {
        return names.ns(ns).to_owned();
    };
    match ns_rec.kind {
        ns_kind::PACKAGE => abc.str(ns_rec.name).to_owned(),
        ns_kind::NAMESPACE | ns_kind::EXPLICIT => {
            let s = abc.str(ns_rec.name);
            if s.is_empty() {
                names.ns(ns).to_owned()
            } else {
                s.to_owned()
            }
        }
        _ => names.ns(ns).to_owned(),
    }
}

pub(in crate::diff) fn encode_method_declaration(
    out: &mut CanonEncoder<'_>,
    abc: &Abc,
    names: &NameCache,
    method: usize,
    strict: bool,
    mut local_priv: Option<&mut LocalPrivateNsMap>,
) {
    let Some(info) = abc.methods.get(method) else {
        out.byte(0);
        out.u64(method as u64);
        return;
    };
    let mut rewrite = |text: String| match local_priv.as_deref_mut() {
        Some(map) => map.rewrite_owned(text),
        None => text,
    };
    out.byte(1);
    let method_name = if !strict && abc.constants.string(info.name) == Some("") {
        string_ref(abc, 0)
    } else {
        string_ref(abc, info.name)
    };
    method_name.encode(out);
    out.byte(info.flags);
    out.text(&rewrite(name(abc, names, info.return_type, strict)));
    out.u64(info.param_types.len() as u64);
    for &parameter in &info.param_types {
        out.text(&rewrite(name(abc, names, parameter, strict)));
    }
    out.u64(info.param_names.len() as u64);
    for &parameter in &info.param_names {
        let param_name = if !strict && abc.constants.string(parameter) == Some("") {
            string_ref(abc, 0)
        } else {
            string_ref(abc, parameter)
        };
        param_name.encode(out);
    }
    out.u64(info.optional.len() as u64);
    for option in &info.optional {
        out.byte(option.kind);
        let opt = value(abc, names, option, strict);
        let opt = if option.kind == 0x01 { opt } else { rewrite(opt) };
        out.text(&opt);
    }
}

fn is_compiler_location_metadata(abc: &Abc, m: &abc::Metadata) -> bool {
    // The whitelist only ever sees resolvable text: an unknown name or key stays semantic.
    abc.constants
        .string(m.name)
        .zip(
            m.keys
                .iter()
                .map(|&k| abc.constants.string(k))
                .collect::<Option<Vec<_>>>(),
        )
        .is_some_and(|(resolved, resolved_keys)| {
            crate::diff::metadata::classify_metadata(resolved, &resolved_keys)
                .is_compiler_location()
        })
}

pub(in crate::diff) fn encode_metadata(
    out: &mut CanonEncoder<'_>,
    abc: &Abc,
    indices: &[usize],
    strict: bool,
) {
    out.u64(indices.len() as u64);
    for &index in indices {
        let Some(metadata) = abc.metadata.get(index) else {
            out.byte(0);
            out.u64(index as u64);
            continue;
        };
        let omit_values = !strict && is_compiler_location_metadata(abc, metadata);
        out.byte(if omit_values { 2 } else { 1 });
        string_ref(abc, metadata.name).encode(out);
        out.u64(metadata.keys.len() as u64);
        for &field in &metadata.keys {
            string_ref(abc, field).encode(out);
        }
        if !omit_values {
            out.u64(metadata.values.len() as u64);
            for &field in &metadata.values {
                string_ref(abc, field).encode(out);
            }
        }
    }
}

pub(in crate::diff) fn owner_trait<'a>(abc: &'a Abc, owner: &Owner) -> Option<&'a Trait> {
    let Owner::Trait(owner) = owner else { return None; };
    let traits = if owner.class < 0 {
        &abc.scripts.get(owner.script)?.traits
    } else if owner.is_static {
        &abc.classes.get(owner.class as usize)?.traits
    } else {
        &abc.instances.get(owner.class as usize)?.traits
    };
    traits.get(owner.ordinal)
}

/// One trait's metadata rendered twice. `raw` is the report text, byte for byte what it has
/// always been. `drift_key` is the comparison form: identical exactly when two renderings
/// differ only in the positions a rebuild stamps onto a trait, so no caller has to re-parse
/// the text to tell an address shift from a real metadata edit.
///
/// A position marker contributes its name and keys but not its values; anything else
/// contributes the whole entry. That is what keeps a changed key set, an added or removed
/// entry, and a marker whose name or keys cannot be resolved fully semantic.
pub(in crate::diff) struct RenderedMetadata {
    pub raw: String,
    pub drift_key: String,
}

pub(in crate::diff) fn metadata(abc: &Abc, t: &Trait) -> RenderedMetadata {
    let mut raw = Vec::new();
    let mut drift = Vec::new();
    for &index in &t.metadata {
        let Some(m) = abc.metadata.get(index) else {
            let missing = format!("<missing metadata {index}>");
            raw.push(missing.clone());
            drift.push(missing);
            continue;
        };
        let keys: Vec<_> = m.keys.iter().map(|&i| string_text(abc, i)).collect();
        let values: Vec<_> = m.values.iter().map(|&i| string_text(abc, i)).collect();
        let name = string_text(abc, m.name);
        let entry = format!("{name} keys={keys:?} values={values:?}");
        let position = is_compiler_location_metadata(abc, m);
        drift.push(if position { format!("{name} keys={keys:?}") } else { entry.clone() });
        raw.push(entry);
    }
    RenderedMetadata { raw: raw.join(" "), drift_key: drift.join(" ") }
}

pub(in crate::diff) fn trait_signature(
    abc: &Abc,
    names: &NameCache,
    resolver: &crate::diff::pcode_norm::SlotDispResolver,
    t: &Trait,
    class_owner: Option<(usize, bool)>,
    strict: bool,
) -> String {
    let attrs = if strict { t.attrs } else { t.attrs & !trait_attr::METADATA };
    let mut signature = format!("{} [attributes {:x}]", t.kind_name(), attrs);
    match &t.data {
        TraitData::Slot {
            slot_id,
            type_name,
            value: default,
        }
        | TraitData::Const {
            slot_id,
            type_name,
            value: default,
        } => {
            signature.push_str(&format!(" {}", name(abc, names, *type_name, strict)));
            if let Some(default) = default {
                signature.push_str(&format!(" = {}", value(abc, names, default, strict)));
            }
            if strict {
                signature.push_str(&format!(" [slot {slot_id}]"));
            }
        }
        TraitData::Method { disp_id, .. }
        | TraitData::Getter { disp_id, .. }
        | TraitData::Setter { disp_id, .. } => {
            if strict
                || (*disp_id != 0
                    && ((t.attrs & trait_attr::OVERRIDE != 0)
                        || !resolver.disp_resolvable(*disp_id, class_owner)))
            {
                signature.push_str(&format!(" [dispatch {disp_id}]"));
            }
        }
        TraitData::Class { slot_id, .. } | TraitData::Function { slot_id, .. } if strict => {
            signature.push_str(&format!(" [slot {slot_id}]"));
        }
        _ => {}
    }
    signature
}

pub(in crate::diff) fn append_slot_layout(signature: &mut String, t: &Trait, ordinal: usize, slots: Option<&[Option<usize>]>, strict: bool) {
    if strict || slots.is_none() {
        signature.push_str(&format!(" [declaration {ordinal}]"));
    }
    if !strict {
        match (declared_slot(t), slots) {
            (Some(raw), None) => signature.push_str(&format!(" [unresolved slot {raw}]")),
            (Some(raw), Some(layout)) => {
                // The computed layout wins; an explicit non-zero declaration still renders when
                // the layout has no entry for this ordinal, so an explicit id never disappears.
                if let Some(id) = layout
                    .get(ordinal)
                    .copied()
                    .flatten()
                    .or_else(|| (raw != 0).then_some(raw))
                {
                    signature.push_str(&format!(" [slot {id}]"));
                }
            }
            _ => {}
        }
    }
}

fn enqueue_trait_targets(
    abc: &Abc,
    pools: &AbcFastPools,
    traits: &[Trait],
    seen_classes: &mut BTreeSet<usize>,
    pending: &mut Vec<usize>,
) {
    enum Target {
        Method(usize),
        Class(usize),
    }
    let collect_targets = |t: &Trait| -> Option<Target> {
        if let Some(m) = t.method() {
            Some(Target::Method(m))
        } else if let TraitData::Class { class, .. } = t.data {
            Some(Target::Class(class))
        } else {
            None
        }
    };
    let ordered: Vec<Target> = if let Some(slots) = effective_slots(traits) {
        let mut refs: Vec<_> = traits
            .iter()
            .zip(slots)
            .filter_map(|(t, slot)| {
                Some((
                    (pools.norm_names.multiname(abc, t.name, true), t.kind(), slot),
                    collect_targets(t)?,
                ))
            })
            .collect();
        refs.sort_by(|a, b| a.0.cmp(&b.0));
        refs.into_iter().map(|(_, target)| target).collect()
    } else {
        traits.iter().filter_map(collect_targets).collect()
    };
    for target in ordered.into_iter().rev() {
        match target {
            Target::Method(m) => pending.push(m),
            Target::Class(class) => {
                enqueue_class_methods(abc, pools, class, seen_classes, pending);
            }
        }
    }
}

fn enqueue_class_methods(
    abc: &Abc,
    pools: &AbcFastPools,
    class: usize,
    seen_classes: &mut BTreeSet<usize>,
    pending: &mut Vec<usize>,
) {
    if !seen_classes.insert(class) {
        return;
    }
    // Push in reverse of desired visit order because `pending` is a LIFO stack:
    // desired order: iinit -> instance traits -> cinit -> static traits.
    if let Some(cls) = abc.classes.get(class) {
        enqueue_trait_targets(abc, pools, &cls.traits, seen_classes, pending);
        pending.push(cls.cinit);
    }
    if let Some(inst) = abc.instances.get(class) {
        enqueue_trait_targets(abc, pools, &inst.traits, seen_classes, pending);
        pending.push(inst.iinit);
    }
}

/// Methods that have their own diff unit (initializers and trait methods anywhere in the ABC).
fn structurally_owned_methods(abc: &Abc) -> BTreeSet<usize> {
    fn note(owned: &mut BTreeSet<usize>, traits: &[Trait]) {
        for t in traits {
            if let Some(method) = t.method() {
                owned.insert(method);
            }
        }
    }
    let mut owned = BTreeSet::new();
    for script in &abc.scripts {
        owned.insert(script.init);
        note(&mut owned, &script.traits);
    }
    for inst in &abc.instances {
        owned.insert(inst.iinit);
        note(&mut owned, &inst.traits);
    }
    for cls in &abc.classes {
        owned.insert(cls.cinit);
        note(&mut owned, &cls.traits);
    }
    for body in &abc.bodies {
        note(&mut owned, &body.traits);
    }
    owned
}

/// Reachable method graph: `newfunction` (`0x40`) closures, body traits, classes nested inside
/// body/class traits, and `callstatic` (`0x44`) targets that have no trait/initializer owner.
/// Owned callees already have their own diff unit, so following them here would dirty the
/// caller when only the callee changes; an ownerless callee has no other unit to report it.
pub(in crate::diff) fn method_graph(abc: &Abc, pools: &AbcFastPools, root: usize) -> MethodGraph {
    let mut methods = Vec::new();
    let mut pending = vec![root];
    let mut seen = BTreeSet::new();
    let mut seen_classes = BTreeSet::new();
    while let Some(method) = pending.pop() {
        if !seen.insert(method) {
            continue;
        }
        let decoded = abc.body(method).map(|body| {
            let decoded = decode_body(abc, body);
            enqueue_trait_targets(abc, pools, &body.traits, &mut seen_classes, &mut pending);
            pending.extend(decoded.items.iter().rev().filter_map(|item| {
                let ins = item.as_instruction()?;
                if ins.code == 0x40 {
                    return ins.operands.first().copied().map(|m| m as usize);
                }
                (ins.code == 0x44)
                    .then(|| ins.operands.first().copied().map(|m| m as usize))
                    .flatten()
                    .filter(|target| {
                        // Scan ownership once per ABC, only if a graph actually uses callstatic.
                        let owned = pools.owned_methods.get_or_init(|| structurally_owned_methods(abc));
                        !owned.contains(target)
                    })
            }));
            decoded
        });
        methods.push((method, decoded));
    }
    methods
}

pub(in crate::diff) type MethodGraph = Vec<(usize, Option<Disassembly>)>;

pub(in crate::diff) fn encode_graph(abc: &Abc, pools: &AbcFastPools, graph: &MethodGraph, strict: bool, bytes: &mut Vec<u8>) {
    let mut out = CanonEncoder::new(bytes, if strict { 1 } else { 2 });
    let mut ids = MethodIds::from_graph(graph.iter().map(|&(method, _)| method));
    let mut local_priv = (!strict).then(LocalPrivateNsMap::default);
    out.u64(graph.len() as u64);
    for (ordinal, (method, decoded)) in graph.iter().enumerate() {
        if ordinal != 0 {
            let names = if strict { &pools.raw_names } else { &pools.norm_names };
            encode_method_declaration(&mut out, abc, names, *method, strict, local_priv.as_mut());
        }
        let Some((body, disasm)) = abc.body(*method).zip(decoded.as_ref()) else {
            out.byte(u8::from(abc.methods.get(*method).is_none()) * 2);
            if abc.methods.get(*method).is_none() {
                out.u64(*method as u64);
            }
            continue;
        };
        out.byte(1);
        let traits = activation_traits(abc, pools, *method, strict, &mut ids, local_priv.as_mut());
        out.u64(traits.len() as u64);
        for (line, tr) in traits {
            out.text(&line);
            encode_metadata(&mut out, abc, &tr.metadata, strict);
        }
        encode_body(&mut out, abc, pools, body, disasm, strict, &mut ids, local_priv.as_mut());
    }
}

fn format_method_ref(abc: &Abc, target: usize, strict: bool, ids: &mut MethodIds) -> String {
    if strict {
        format!("m{target}")
    } else {
        ids.format_newfunction(target, abc.methods.len())
    }
}

fn format_nested_class(
    abc: &Abc,
    pools: &AbcFastPools,
    names: &NameCache,
    class: usize,
    strict: bool,
    ids: &mut MethodIds,
    seen_classes: &mut BTreeSet<usize>,
) -> String {
    if !seen_classes.insert(class) {
        return format!("cycle-class#{class}");
    }
    let Some(inst) = abc.instances.get(class) else {
        return format!("missing-class#{class}");
    };
    let mut implements: Vec<_> = inst
        .interfaces
        .iter()
        .map(|&x| name(abc, names, x, strict))
        .collect();
    implements.sort();
    let mut out = format!(
        "class({}, super={}, flags=0x{:02x}, protected={}, implements=[{}], iinit={}",
        names.multiname(abc, inst.name, !strict),
        names.multiname(abc, inst.super_name, !strict),
        inst.flags,
        names.ns(inst.protected_ns),
        implements.join(", "),
        format_method_ref(abc, inst.iinit, strict, ids),
    );
    if let Some(cls) = abc.classes.get(class) {
        out.push_str(&format!(", cinit={}", format_method_ref(abc, cls.cinit, strict, ids)));
    }
    let resolver = &pools.norm_resolver;
    let mut render_member_traits = |traits: &[Trait], is_static: bool| -> Vec<String> {
        let slots = effective_slots(traits);
        let mut rendered = Vec::with_capacity(traits.len());
        for (ordinal, t) in traits.iter().enumerate() {
            let mut sig = trait_signature(abc, names, resolver, t, Some((class, is_static)), strict);
            append_slot_layout(&mut sig, t, ordinal, slots.as_deref(), strict);
            if let Some(target) = t.method() {
                let target = format_method_ref(abc, target, strict, ids);
                sig.push_str(&format!(" [target {target}]"));
            }
            let meta = if strict { metadata(abc, t).raw } else { metadata(abc, t).drift_key };
            let mut item = format!("{} {sig} {meta}", names.multiname(abc, t.name, !strict));
            if let TraitData::Class { class: nested, .. } = t.data {
                let nested_text = format_nested_class(abc, pools, names, nested, strict, ids, seen_classes);
                item.push(' ');
                item.push_str(&nested_text);
            }
            rendered.push(item);
        }
        if !strict && slots.is_some() {
            rendered.sort();
        }
        rendered
    };
    let inst_traits = render_member_traits(&inst.traits, false);
    if !inst_traits.is_empty() {
        out.push_str(&format!(", inst_traits=[{}]", inst_traits.join("; ")));
    }
    if let Some(cls) = abc.classes.get(class) {
        let cls_traits = render_member_traits(&cls.traits, true);
        if !cls_traits.is_empty() {
            out.push_str(&format!(", static_traits=[{}]", cls_traits.join("; ")));
        }
    }
    out.push(')');
    out
}

pub(in crate::diff) fn activation_traits<'a>(
    abc: &'a Abc,
    pools: &AbcFastPools,
    method: usize,
    strict: bool,
    ids: &mut MethodIds,
    mut local_priv: Option<&mut LocalPrivateNsMap>,
) -> Vec<(String, &'a Trait)> {
    let Some(body) = abc.body(method) else {
        return Vec::new();
    };
    let names = if strict { &pools.raw_names } else { &pools.norm_names };
    let resolver = &pools.norm_resolver;
    let mut lines = Vec::new();
    let slots = effective_slots(&body.traits);
    let mut seen_classes = BTreeSet::new();
    for (ordinal, t) in body.traits.iter().enumerate() {
        let mut signature = trait_signature(abc, names, resolver, t, None, strict);
        append_slot_layout(&mut signature, t, ordinal, slots.as_deref(), strict);
        if let Some(target) = t.method() {
            let target = format_method_ref(abc, target, strict, ids);
            signature.push_str(&format!(" [target {target}]"));
        }
        let mut line = format!(
            "activation {} {} {}",
            names.multiname(abc, t.name, !strict),
            signature,
            if strict { metadata(abc, t).raw } else { metadata(abc, t).drift_key }
        );
        if let TraitData::Class { class, .. } = t.data {
            let nested = format_nested_class(abc, pools, names, class, strict, ids, &mut seen_classes);
            line.push(' ');
            line.push_str(&nested);
        }
        if let Some(map) = local_priv.as_deref_mut() {
            line = map.rewrite_owned(line);
        }
        lines.push((line, t));
    }
    if !strict && slots.is_some() {
        lines.sort_by(|a, b| a.0.cmp(&b.0));
    }
    lines
}

pub(in crate::diff) fn as3_pcode_both(
    abc: &Abc,
    pools: &AbcFastPools,
    root: usize,
    need_raw: bool,
    need_norm: bool,
) -> (Vec<String>, Vec<String>) {
    let graph = method_graph(abc, pools, root);
    let render = |strict| {
        let names = if strict { &pools.raw_names } else { &pools.norm_names };
        let mut ids = MethodIds::from_graph(graph.iter().map(|&(method, _)| method));
        let mut local_priv = (!strict).then(LocalPrivateNsMap::default);
        let mut lines = Vec::new();
        for (i, (method, decoded)) in graph.iter().enumerate() {
            if i != 0 {
                let mut sig = method_signature(abc, names, *method, strict);
                if let Some(map) = local_priv.as_mut() {
                    sig = map.rewrite_owned(sig);
                }
                lines.push(format!("referenced method {} {sig}", i - 1));
            }
            lines.extend(
                activation_traits(abc, pools, *method, strict, &mut ids, local_priv.as_mut())
                    .into_iter()
                    .map(|(line, _)| line),
            );
            if let Some((body, disasm)) = abc.body(*method).zip(decoded.as_ref()) {
                render_body(&mut lines, abc, pools, body, disasm, strict, &mut ids, local_priv.as_mut());
            } else if abc.methods.get(*method).is_none() {
                lines.push(format!("missing-method#{method}"));
            }
        }
        lines
    };
    (if need_raw { render(true) } else { Vec::new() }, if need_norm { render(false) } else { Vec::new() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abc::{MethodBody, MethodInfo, Namespace};

    fn slot_trait(slot_id: usize) -> Trait {
        Trait {
            name: 0,
            attrs: 0,
            data: TraitData::Slot {
                slot_id,
                type_name: 0,
                value: None,
            },
            metadata: vec![],
        }
    }

    fn layout(ids: &[Option<usize>]) -> Vec<Option<usize>> {
        ids.to_vec()
    }

    #[test]
    fn automatic_and_explicit_slots_render_the_same_effective_id() {
        // An automatic slot (`0`) whose computed layout id is 1 must render exactly like an
        // explicit slot `1`; an explicit `2` stays distinguishable.
        let auto = slot_trait(0);
        let explicit_one = slot_trait(1);
        let explicit_two = slot_trait(2);
        let auto_layout = layout(&[Some(1)]);
        let one_layout = layout(&[Some(1)]);
        let two_layout = layout(&[Some(2)]);

        let mut auto_text = String::new();
        append_slot_layout(&mut auto_text, &auto, 0, Some(&auto_layout), false);
        let mut one_text = String::new();
        append_slot_layout(&mut one_text, &explicit_one, 0, Some(&one_layout), false);
        let mut two_text = String::new();
        append_slot_layout(&mut two_text, &explicit_two, 0, Some(&two_layout), false);

        assert_eq!(auto_text, " [slot 1]");
        assert_eq!(auto_text, one_text, "automatic 0 resolving to 1 must match explicit 1");
        assert_ne!(one_text, two_text, "an explicit 2 is a real slot change");
    }

    #[test]
    fn explicit_slot_without_layout_falls_back_to_the_declared_id() {
        let explicit = slot_trait(7);
        let mut text = String::new();
        append_slot_layout(&mut text, &explicit, 0, Some(&[]), false);
        assert_eq!(text, " [slot 7]");
    }

    #[test]
    fn missing_layout_keeps_the_unresolved_raw_slot() {
        let explicit = slot_trait(7);
        let mut text = String::new();
        append_slot_layout(&mut text, &explicit, 0, None, false);
        assert_eq!(text, " [declaration 0] [unresolved slot 7]");
    }

    fn activation_abc(traits: Vec<Trait>) -> Abc {
        let mut abc = Abc::empty();
        abc.constants.strings = vec![String::new(), "x".to_owned()];
        abc.constants.namespaces = vec![
            Namespace { kind: 0, name: 0 },
            Namespace {
                kind: ns_kind::PACKAGE,
                name: 0,
            },
        ];
        abc.constants.multinames = vec![abc::Multiname::QName {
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
            code: vec![],
            exceptions: vec![],
            traits,
        }];
        abc.body_of = vec![Some(0)];
        abc
    }

    #[test]
    fn callstatic_ownership_is_lazy_and_shared_across_roots() {
        let mut abc = activation_abc(vec![]);
        abc.bodies[0].code = vec![0x47];
        for method in 1..=2 {
            abc.methods.push(abc.methods[0].clone());
            let mut body = abc.bodies[0].clone();
            body.method = method;
            // Both roots call the script initializer (owned) and the other helper (unowned).
            body.code = vec![0x20, 0x44, 0, 0, 0x29, 0x20, 0x44, 3 - method as u8, 0, 0x29, 0x47];
            abc.bodies.push(body);
            abc.body_of.push(Some(method));
        }
        abc.scripts.push(crate::abc::Script { init: 0, traits: vec![] });
        let pools = AbcFastPools::new(&abc);
        assert_eq!(method_graph(&abc, &pools, 0).len(), 1);
        assert!(pools.owned_methods.get().is_none());
        for root in [1, 2] {
            let graph = method_graph(&abc, &pools, root);
            assert_eq!(graph.iter().map(|m| m.0).collect::<Vec<_>>(), [root, 3 - root]);
            assert_eq!(pools.owned_methods.get().unwrap(), &BTreeSet::from([0]));
        }
    }

    #[test]
    fn conflicting_activation_slots_render_both_unresolved_declarations() {
        let abc = activation_abc(vec![slot_trait(7), slot_trait(7)]);
        let pools = AbcFastPools::new(&abc);
        let lines = activation_traits(&abc, &pools, 0, false, &mut MethodIds::new(0), None);
        assert_eq!(lines.len(), 2);
        for (ordinal, (line, _)) in lines.iter().enumerate() {
            assert!(line.contains(&format!("[declaration {ordinal}] [unresolved slot 7]")), "{line}");
        }
    }

    fn activation_slot_count(slot_id: usize) -> usize {
        let abc = activation_abc(vec![slot_trait(slot_id)]);
        let pools = AbcFastPools::new(&abc);
        let mut ids = MethodIds::new(0);
        let lines = activation_traits(&abc, &pools, 0, false, &mut ids, None);
        assert_eq!(lines.len(), 1);
        let line = &lines[0].0;
        assert_eq!(line.matches(" [slot 1]").count(), 1, "{line}");
        line.matches(" [slot 1]").count()
    }

    #[test]
    fn activation_traits_render_one_slot_marker_for_both_automatic_and_explicit() {
        // Automatic 0 resolves from the effective layout to 1; explicit 1 must produce the same
        // single marker, not a duplicate from a local bypass.
        assert_eq!(activation_slot_count(0), 1);
        assert_eq!(activation_slot_count(1), 1);
    }

    #[test]
    fn encode_graph_ignores_activation_compiler_location_pos_drift_when_non_strict() {
        let make_abc = |meta_name: &str, key: &str, value: &str| {
            let mut tr = slot_trait(1);
            tr.metadata = vec![0];
            let mut abc = activation_abc(vec![tr]);
            let name_id = abc.constants.strings.len();
            abc.constants.strings.push(meta_name.to_owned());
            let key_id = abc.constants.strings.len();
            abc.constants.strings.push(key.to_owned());
            let value_id = abc.constants.strings.len();
            abc.constants.strings.push(value.to_owned());
            abc.metadata.push(abc::Metadata {
                name: name_id,
                keys: vec![key_id],
                values: vec![value_id],
            });
            abc
        };
        let encode = |abc: &Abc, strict: bool| {
            let pools = AbcFastPools::new(abc);
            let graph = method_graph(abc, &pools, 0);
            let mut bytes = Vec::new();
            encode_graph(abc, &pools, &graph, strict, &mut bytes);
            bytes
        };

        let pos_a = make_abc("__go_to_definition_help", "pos", "100");
        let pos_b = make_abc("__go_to_definition_help", "pos", "250");
        assert_eq!(
            encode(&pos_a, false),
            encode(&pos_b, false),
            "non-strict encode_graph must fold compiler location pos drift"
        );
        assert_ne!(
            encode(&pos_a, true),
            encode(&pos_b, true),
            "strict encode_graph must distinguish compiler location pos drift"
        );

        let key_changed = make_abc("__go_to_definition_help", "file", "100");
        assert_ne!(
            encode(&pos_a, false),
            encode(&key_changed, false),
            "compiler location key changes remain semantic"
        );

        let semantic_a = make_abc("Bindable", "pos", "100");
        let semantic_b = make_abc("Bindable", "pos", "250");
        assert_ne!(
            encode(&semantic_a, false),
            encode(&semantic_b, false),
            "non-CompilerLocation metadata values stay semantic in non-strict mode"
        );
        assert_ne!(encode(&semantic_a, true), encode(&semantic_b, true));
    }

    #[test]
    fn encode_method_declaration_treats_empty_name_as_absent_only_when_non_strict() {
        let mut abc = Abc::empty();
        abc.constants.strings = vec![String::new(), String::new(), "named".to_owned()];
        abc.methods = vec![
            MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 0,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            },
            MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 1,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            },
            MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 99,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            },
        ];
        let names = abc.build_name_cache(true);
        let encode = |idx: usize, strict: bool| {
            let mut bytes = Vec::new();
            let mut out = CanonEncoder::new(&mut bytes, 1);
            encode_method_declaration(&mut out, &abc, &names, idx, strict, None);
            bytes
        };

        assert_eq!(encode(0, false), encode(1, false));
        assert_ne!(encode(0, false), encode(2, false));
        assert_ne!(encode(0, true), encode(1, true));
    }

    #[test]
    fn encode_method_declaration_treats_empty_param_name_as_absent_only_when_non_strict() {
        let mut abc = Abc::empty();
        abc.constants.strings = vec![String::new(), String::new(), "arg".to_owned()];
        abc.methods = vec![
            MethodInfo {
                param_types: vec![0],
                return_type: 0,
                name: 0,
                flags: 0x80,
                optional: vec![],
                param_names: vec![0],
            },
            MethodInfo {
                param_types: vec![0],
                return_type: 0,
                name: 0,
                flags: 0x80,
                optional: vec![],
                param_names: vec![1],
            },
            MethodInfo {
                param_types: vec![0],
                return_type: 0,
                name: 0,
                flags: 0x80,
                optional: vec![],
                param_names: vec![2],
            },
        ];
        let names = abc.build_name_cache(true);
        let encode = |idx: usize, strict: bool| {
            let mut bytes = Vec::new();
            let mut out = CanonEncoder::new(&mut bytes, 1);
            encode_method_declaration(&mut out, &abc, &names, idx, strict, None);
            bytes
        };
        assert_eq!(encode(0, false), encode(1, false));
        assert_ne!(encode(0, false), encode(2, false));
        assert_ne!(encode(0, true), encode(1, true));
    }

    #[test]
    fn trait_signature_keeps_dispatch_id_when_callmethod_is_unresolvable() {
        use crate::abc::{Class, Instance, Script};

        let make = |disp_a: usize, caller_code: Vec<u8>| {
            let mut abc = Abc::empty();
            abc.constants.strings = vec![String::new(), "C".into(), "A".into(), "caller".into()];
            abc.constants.namespaces = vec![Namespace { kind: 0, name: 0 }];
            abc.constants.multinames = vec![
                abc::Multiname::QName { attr: false, ns: 0, name: 0 },
                abc::Multiname::QName { attr: false, ns: 0, name: 1 },
                abc::Multiname::QName { attr: false, ns: 0, name: 2 },
                abc::Multiname::QName { attr: false, ns: 0, name: 3 },
            ];
            let push_m = |abc: &mut Abc, code: Vec<u8>| {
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
                    max_scope_depth: 2,
                    code,
                    exceptions: vec![],
                    traits: vec![],
                });
                idx
            };
            let init = push_m(&mut abc, vec![0x47]);
            let cinit = push_m(&mut abc, vec![0x47]);
            let iinit = push_m(&mut abc, vec![0x47]);
            let ma = push_m(&mut abc, vec![0x47]);
            let caller = push_m(&mut abc, caller_code);
            let trait_a = Trait {
                name: 2,
                attrs: 0,
                data: TraitData::Method { disp_id: disp_a, method: ma },
                metadata: vec![],
            };
            abc.instances.push(Instance {
                name: 1,
                super_name: 0,
                flags: 0,
                protected_ns: 0,
                interfaces: vec![],
                iinit,
                traits: vec![
                    trait_a.clone(),
                    Trait {
                        name: 3,
                        attrs: 0,
                        data: TraitData::Method { disp_id: 0, method: caller },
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
            let pools = AbcFastPools::new(&abc);
            trait_signature(&abc, &pools.norm_names, &pools.norm_resolver, &trait_a, Some((0, false)), false)
        };

        // Synced / provable callmethod: disp_id is hidden as layout noise.
        assert!(!make(5, vec![0xd0, 0x43, 5, 0, 0x48]).contains("[dispatch"));
        assert!(!make(7, vec![0xd0, 0x43, 7, 0, 0x48]).contains("[dispatch"));
        // Invalidated callmethod (A moved to 7, caller still calls 5): disp_id stays visible.
        assert!(make(7, vec![0xd0, 0x43, 5, 0, 0x48]).contains("[dispatch 7]"));
        // Unproven receiver (`getlocal1; callmethod 5 0`): disp_id stays visible.
        assert!(make(5, vec![0xd1, 0x43, 5, 0, 0x48]).contains("[dispatch 5]"));
    }

    #[test]
    fn method_graph_and_activation_traits_cover_nested_activation_classes() {
        use crate::abc::{Class, Instance};

        let make = |inner_code: Vec<u8>, iface: usize, cyclic: bool| {
            let mut abc = Abc::empty();
            abc.constants.strings = vec![
                String::new(),
                "Inner".into(),
                "work".into(),
                "IFoo".into(),
                "IBar".into(),
            ];
            abc.constants.namespaces = vec![Namespace { kind: 0, name: 0 }];
            abc.constants.multinames = vec![
                abc::Multiname::QName { attr: false, ns: 0, name: 0 },
                abc::Multiname::QName { attr: false, ns: 0, name: 1 },
                abc::Multiname::QName { attr: false, ns: 0, name: 2 },
                abc::Multiname::QName { attr: false, ns: 0, name: 3 },
                abc::Multiname::QName { attr: false, ns: 0, name: 4 },
            ];
            let push_m = |abc: &mut Abc, code: Vec<u8>, traits: Vec<Trait>| {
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
                    max_scope_depth: 2,
                    code,
                    exceptions: vec![],
                    traits,
                });
                idx
            };
            let outer = push_m(
                &mut abc,
                vec![0x47],
                vec![Trait {
                    name: 1,
                    attrs: 0,
                    data: TraitData::Class { slot_id: 0, class: 0 },
                    metadata: vec![],
                }],
            );
            let iinit = push_m(&mut abc, vec![0x47], vec![]);
            let cinit = push_m(&mut abc, vec![0x47], vec![]);
            let work = push_m(&mut abc, inner_code, vec![]);
            let mut inst_traits = vec![Trait {
                name: 2,
                attrs: 0,
                data: TraitData::Method { disp_id: 0, method: work },
                metadata: vec![],
            }];
            if cyclic {
                inst_traits.push(Trait {
                    name: 1,
                    attrs: 0,
                    data: TraitData::Class { slot_id: 0, class: 0 },
                    metadata: vec![],
                });
            }
            abc.instances.push(Instance {
                name: 1,
                super_name: 0,
                flags: 0,
                protected_ns: 0,
                interfaces: vec![iface],
                iinit,
                traits: inst_traits,
            });
            abc.classes.push(Class { cinit, traits: vec![] });
            let pools = AbcFastPools::new(&abc);
            let graph = method_graph(&abc, &pools, outer);
            let mut bytes = Vec::new();
            encode_graph(&abc, &pools, &graph, false, &mut bytes);
            (graph.len(), bytes)
        };

        let (len_a, enc_a) = make(vec![0x24, 1, 0x48], 3, false);
        let (_, enc_method_changed) = make(vec![0x24, 2, 0x48], 3, false);
        let (_, enc_iface_changed) = make(vec![0x24, 1, 0x48], 4, false);
        assert!(len_a >= 4, "outer + iinit + work + cinit must be in method graph");
        assert_ne!(enc_a, enc_method_changed, "nested class method body change must be detected");
        assert_ne!(enc_a, enc_iface_changed, "nested class interface change must be detected");

        // Cyclic nested class must terminate cleanly without infinite recursion.
        let (cyc_len, _) = make(vec![0x24, 1, 0x48], 3, true);
        assert!(cyc_len >= 4);
    }
}
