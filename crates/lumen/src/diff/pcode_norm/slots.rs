use std::collections::{BTreeSet, HashMap, VecDeque};

use crate::diff::names::NameCache;
use crate::abc::opcodes::Instruction;
use super::raw::{target_i64, DisasmItem};
use crate::abc::{ns_kind, trait_attr, Abc, MethodBody, Multiname, Trait, TraitData};

/// `newfunction`: the only opcode that reaches a nested method from a body.
const NEWFUNCTION: u8 = 0x40;
/// `callmethod`: dispatches a method by `disp_id` on whatever receiver is on the stack.
const CALLMETHOD: u8 = 0x43;
/// `getglobalscope` pushes the global scope object.
const GETGLOBALSCOPE: u8 = 0x64;
/// `getouterscope` pushes a captured outer scope object (which may be the script global scope).
const GETOUTERSCOPE: u8 = 0x67;
/// `getslot`/`setslot` read a slot of whatever receiver is on top of the stack.
const GETSLOT: u8 = 0x6c;
const SETSLOT: u8 = 0x6d;
/// `getglobalslot`/`setglobalslot` read the global scope's own slot table.
const GETGLOBALSLOT: u8 = 0x6e;
const SETGLOBALSLOT: u8 = 0x6f;

pub(in crate::diff) fn declared_slot(t: &Trait) -> Option<usize> {
    match t.data {
        TraitData::Slot { slot_id, .. }
        | TraitData::Const { slot_id, .. }
        | TraitData::Class { slot_id, .. }
        | TraitData::Function { slot_id, .. } => Some(slot_id),
        _ => None,
    }
}

/// Reserve the explicit slots first, respecting any `base_used` slots already claimed by
/// superclasses. A conflict makes the layout unusable for resolution.
fn effective_slots_with_used(
    traits: &[Trait],
    base_used: &BTreeSet<usize>,
) -> Option<(Vec<Option<usize>>, BTreeSet<usize>)> {
    let mut used = base_used.clone();
    for id in traits
        .iter()
        .filter_map(declared_slot)
        .filter(|&id| id != 0)
    {
        if !used.insert(id) {
            return None;
        }
    }
    let mut next = 1;
    let layout = traits
        .iter()
        .map(|t| {
            declared_slot(t).map(|id| {
                if id != 0 {
                    return id;
                }
                while used.contains(&next) {
                    next += 1;
                }
                let assigned = next;
                used.insert(assigned);
                next += 1;
                assigned
            })
        })
        .collect();
    Some((layout, used))
}

/// Reserve the explicit slots first. A conflict makes the layout unusable for resolution.
pub(in crate::diff) fn effective_slots(traits: &[Trait]) -> Option<Vec<Option<usize>>> {
    effective_slots_with_used(traits, &BTreeSet::new()).map(|(layout, _)| layout)
}

pub(super) type MembersById = HashMap<usize, Option<(usize, String)>>;

fn slot_map(abc: &Abc, traits: &[Trait], names: &NameCache, sort_set: bool) -> MembersById {
    let Some(layout) = effective_slots(traits) else {
        return MembersById::default();
    };
    traits
        .iter()
        .zip(layout)
        .filter_map(|(t, id)| Some((id?, Some((t.name, names.multiname(abc, t.name, sort_set))))))
        .collect()
}

fn disp_map(abc: &Abc, traits: &[Trait], names: &NameCache, sort_set: bool) -> MembersById {
    let mut result = MembersById::default();
    for t in traits {
        let disp_id = match t.data {
            TraitData::Method { disp_id, .. }
            | TraitData::Getter { disp_id, .. }
            | TraitData::Setter { disp_id, .. }
                if disp_id != 0 =>
            {
                disp_id
            }
            _ => continue,
        };
        // Getter/setter/method traits of one QName share that name but remain distinct
        // dispatch targets; include the trait kind so swapping their disp_ids cannot fold.
        let identity = format!("{} {}", t.kind_name(), names.multiname(abc, t.name, sort_set));
        result
            .entry(disp_id)
            .and_modify(|v| *v = None)
            .or_insert_with(|| Some((t.name, identity)));
    }
    result
}

fn is_root_object(abc: &Abc, mn_idx: usize) -> bool {
    if mn_idx == 0 {
        return true;
    }
    let Some(Multiname::QName { ns, name, .. }) = abc.constants.multinames.get(mn_idx) else {
        return false;
    };
    let Some(ns_rec) = abc.constants.namespaces.get(*ns) else {
        return false;
    };
    ns_rec.kind == ns_kind::PACKAGE
        && abc.str(ns_rec.name).is_empty()
        && abc.str(*name) == "Object"
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParentLink {
    Root,
    Local(usize),
    External,
    Ambiguous,
}

#[derive(Clone)]
enum InheritedSlots {
    Resolved {
        own: MembersById,
        own_layout: Vec<Option<usize>>,
    },
    External,
    Conflict,
}

#[derive(Clone)]
enum InheritedDisps {
    Resolved {
        own: MembersById,
        overrides: HashMap<usize, bool>,
    },
    Conflict,
}

/// Add one class's own slot layout on top of the shared ancestor `used` set. The caller owns
/// `added` and restores both `used` and `mex` from the recorded pre-call state on failure or when
/// leaving the class's subtree.
fn apply_inherited_slots(
    traits: &[Trait],
    used: &mut BTreeSet<usize>,
    mex: &mut usize,
    added: &mut Vec<usize>,
) -> Option<Vec<Option<usize>>> {
    // Explicit non-zero ids are reserved before automatic ids are assigned, matching
    // `effective_slots_with_used`.
    for id in traits
        .iter()
        .filter_map(declared_slot)
        .filter(|&id| id != 0)
    {
        if !used.insert(id) {
            return None;
        }
        added.push(id);
    }
    while used.contains(&*mex) {
        *mex += 1;
    }
    let mut layout = Vec::with_capacity(traits.len());
    for t in traits {
        match declared_slot(t) {
            None => layout.push(None),
            Some(0) => {
                let assigned = *mex;
                used.insert(assigned);
                added.push(assigned);
                while used.contains(&*mex) {
                    *mex += 1;
                }
                layout.push(Some(assigned));
            }
            Some(id) => layout.push(Some(id)),
        }
    }
    Some(layout)
}

fn owned_slot_map(
    abc: &Abc,
    traits: &[Trait],
    own_layout: &[Option<usize>],
    names: &NameCache,
    sort_set: bool,
) -> MembersById {
    traits
        .iter()
        .zip(own_layout)
        .filter_map(|(t, &id)| {
            Some((
                id?,
                Some((t.name, names.multiname(abc, t.name, sort_set))),
            ))
        })
        .collect()
}

fn build_parent_links(
    abc: &Abc,
    names: &NameCache,
    sort_set: bool,
    n_cls: usize,
) -> Vec<ParentLink> {
    let mut by_name: HashMap<String, Option<usize>> = HashMap::with_capacity(n_cls);
    for (ci, instance) in abc.instances.iter().take(n_cls).enumerate() {
        let key = names.multiname(abc, instance.name, sort_set);
        by_name
            .entry(key)
            .and_modify(|entry| *entry = None)
            .or_insert(Some(ci));
    }
    abc.instances
        .iter()
        .take(n_cls)
        .map(|instance| {
            if is_root_object(abc, instance.super_name) {
                return ParentLink::Root;
            }
            let super_key = names.multiname(abc, instance.super_name, sort_set);
            match by_name.get(&super_key).copied() {
                Some(Some(parent)) => ParentLink::Local(parent),
                Some(None) => ParentLink::Ambiguous,
                None => ParentLink::External,
            }
        })
        .collect()
}

#[derive(Clone, Copy)]
enum SlotWalkFrame {
    Enter(usize),
    Exit { mex: usize, added_len: usize },
}

/// Resolve every class's own slot layout in an explicit depth-first walk over the local
/// superclass forest. Only each class's own ids are stored; ancestor ids live on the shared
/// `used` stack and are rolled back when leaving a subtree, so no level clones the cumulative map
/// and deep chains cannot exhaust the native stack.
fn resolve_all_inherited_inst_slots(
    abc: &Abc,
    names: &NameCache,
    sort_set: bool,
    parents: &[ParentLink],
) -> Vec<InheritedSlots> {
    let n_cls = parents.len().min(abc.instances.len());
    let parents = &parents[..n_cls];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n_cls];
    for (ci, link) in parents.iter().enumerate() {
        if let ParentLink::Local(parent) = *link {
            if parent < n_cls && parent != ci {
                children[parent].push(ci);
            }
        }
    }
    let mut cache: Vec<Option<InheritedSlots>> = vec![None; n_cls];
    let mut used: BTreeSet<usize> = BTreeSet::new();
    let mut mex = 1usize;
    let mut added = Vec::new();
    let mut stack: Vec<SlotWalkFrame> = Vec::new();
    for start in 0..n_cls {
        if matches!(parents[start], ParentLink::Local(_)) || cache[start].is_some() {
            continue;
        }
        stack.push(SlotWalkFrame::Enter(start));
        while let Some(frame) = stack.pop() {
            match frame {
                SlotWalkFrame::Enter(ci) => {
                    if cache[ci].is_some() {
                        continue;
                    }
                    let old_mex = mex;
                    let added_len = added.len();
                    let instance = &abc.instances[ci];
                    let parent_state = match parents[ci] {
                        ParentLink::Local(parent) if parent < n_cls => cache[parent].as_ref(),
                        _ => None,
                    };
                    let result = match parents[ci] {
                        ParentLink::Root => {
                            debug_assert!(used.is_empty());
                            match apply_inherited_slots(&instance.traits, &mut used, &mut mex, &mut added) {
                                Some(own_layout) => InheritedSlots::Resolved {
                                    own: owned_slot_map(
                                        abc,
                                        &instance.traits,
                                        &own_layout,
                                        names,
                                        sort_set,
                                    ),
                                    own_layout,
                                },
                                None => InheritedSlots::Conflict,
                            }
                        }
                        ParentLink::External => {
                            if effective_slots(&instance.traits).is_some() {
                                InheritedSlots::External
                            } else {
                                InheritedSlots::Conflict
                            }
                        }
                        ParentLink::Ambiguous => InheritedSlots::Conflict,
                        ParentLink::Local(parent) => {
                            if parent >= n_cls {
                                InheritedSlots::Conflict
                            } else {
                                match parent_state {
                                    Some(InheritedSlots::Resolved { .. }) => {
                                        match apply_inherited_slots(
                                            &instance.traits,
                                            &mut used,
                                            &mut mex,
                                            &mut added,
                                        ) {
                                            Some(own_layout) => InheritedSlots::Resolved {
                                                own: owned_slot_map(
                                                    abc,
                                                    &instance.traits,
                                                    &own_layout,
                                                    names,
                                                    sort_set,
                                                ),
                                                own_layout,
                                            },
                                            None => InheritedSlots::Conflict,
                                        }
                                    }
                                    Some(InheritedSlots::External) => {
                                        if effective_slots(&instance.traits).is_some() {
                                            InheritedSlots::External
                                        } else {
                                            InheritedSlots::Conflict
                                        }
                                    }
                                    Some(InheritedSlots::Conflict) | None => {
                                        InheritedSlots::Conflict
                                    }
                                }
                            }
                        }
                    };
                    let resolved = matches!(result, InheritedSlots::Resolved { .. });
                    let inherits_children =
                        resolved || matches!(result, InheritedSlots::External);
                    if !resolved {
                        while added.len() > added_len {
                            if let Some(id) = added.pop() {
                                used.remove(&id);
                            }
                        }
                        mex = old_mex;
                    }
                    cache[ci] = Some(result);
                    if resolved {
                        stack.push(SlotWalkFrame::Exit { mex: old_mex, added_len });
                    }
                    if inherits_children {
                        for &child in children[ci].iter().rev() {
                            if cache[child].is_none() {
                                stack.push(SlotWalkFrame::Enter(child));
                            }
                        }
                    }
                }
                SlotWalkFrame::Exit { mex: saved_mex, added_len } => {
                    while added.len() > added_len {
                        if let Some(id) = added.pop() {
                            used.remove(&id);
                        }
                    }
                    mex = saved_mex;
                }
            }
        }
    }
    cache
        .into_iter()
        .map(|entry| entry.unwrap_or(InheritedSlots::Conflict))
        .collect()
}

fn own_disp_overrides(traits: &[Trait]) -> HashMap<usize, bool> {
    traits
        .iter()
        .filter_map(|t| match t.data {
            TraitData::Method { disp_id, .. }
            | TraitData::Getter { disp_id, .. }
            | TraitData::Setter { disp_id, .. }
                if disp_id != 0 =>
            {
                Some((disp_id, t.attrs & trait_attr::OVERRIDE != 0))
            }
            _ => None,
        })
        .collect()
}

/// Resolve every class's local dispatch table iteratively; each class stores only its own entries
/// and override flags, and inherited lookups walk the local parent chain on demand.
fn resolve_all_inherited_inst_disps(
    abc: &Abc,
    names: &NameCache,
    sort_set: bool,
    parents: &[ParentLink],
) -> Vec<InheritedDisps> {
    let n_cls = parents.len().min(abc.instances.len());
    let parents = &parents[..n_cls];
    let mut cache: Vec<Option<InheritedDisps>> = vec![None; n_cls];
    let mut path: Vec<usize> = Vec::new();
    let mut in_path: Vec<u32> = vec![0; n_cls];
    let mut stamp: u32 = 1;
    for start in 0..n_cls {
        if cache[start].is_some() {
            continue;
        }
        path.clear();
        let mut cur = start;
        loop {
            if cache[cur].is_some() {
                break;
            }
            if in_path[cur] == stamp {
                // Every class in `path` depends on this cycle, matching the recursive
                // algorithm's conflict propagation.
                for &node in &path {
                    cache[node] = Some(InheritedDisps::Conflict);
                }
                path.clear();
                break;
            }
            in_path[cur] = stamp;
            path.push(cur);
            if let ParentLink::Local(parent) = parents[cur] {
                if parent < n_cls && cache[parent].is_none() {
                    cur = parent;
                    continue;
                }
            }
            break;
        }
        stamp = stamp.wrapping_add(1);
        if stamp == 0 {
            in_path.fill(0);
            stamp = 1;
        }
        while let Some(ci) = path.pop() {
            let instance = &abc.instances[ci];
            let own = disp_map(abc, &instance.traits, names, sort_set);
            let overrides = own_disp_overrides(&instance.traits);
            let result = match parents[ci] {
                ParentLink::Root | ParentLink::External => {
                    InheritedDisps::Resolved { own, overrides }
                }
                ParentLink::Ambiguous => InheritedDisps::Conflict,
                ParentLink::Local(parent) => {
                    if parent < n_cls
                        && matches!(cache[parent], Some(InheritedDisps::Resolved { .. }))
                    {
                        InheritedDisps::Resolved { own, overrides }
                    } else {
                        InheritedDisps::Conflict
                    }
                }
            };
            cache[ci] = Some(result);
        }
    }
    cache
        .into_iter()
        .map(|entry| entry.unwrap_or(InheritedDisps::Conflict))
        .collect()
}

/// Look up `id` on class `ci` through resolved local ancestors. External bases (and classes
/// inheriting across one) and conflicted classes have no provable slot table.
fn inherited_slot_entry<'a>(
    ci: usize,
    id: usize,
    parents: &[ParentLink],
    slots: &'a [InheritedSlots],
) -> Option<&'a (usize, String)> {
    let mut cur = ci;
    let mut steps = 0;
    loop {
        match slots.get(cur)? {
            InheritedSlots::Resolved { own, .. } => {
                if let Some(entry) = own.get(&id) {
                    return entry.as_ref();
                }
            }
            InheritedSlots::External | InheritedSlots::Conflict => return None,
        }
        match parents.get(cur).copied() {
            Some(ParentLink::Local(parent)) if parent < slots.len() => {
                steps += 1;
                if steps > slots.len() {
                    return None;
                }
                cur = parent;
            }
            _ => return None,
        }
    }
}

/// Look up `id` on class `ci`, replaying each local ancestor's dispatch merge from the base
/// class down to `ci` without allocating a cumulative map per class.
fn inherited_disp_entry<'a>(
    ci: usize,
    id: usize,
    parents: &[ParentLink],
    disps: &'a [InheritedDisps],
) -> Option<&'a (usize, String)> {
    let mut path = Vec::new();
    let mut cur = ci;
    let mut steps = 0;
    loop {
        match disps.get(cur) {
            Some(InheritedDisps::Resolved { .. }) => path.push(cur),
            _ => return None,
        }
        match parents.get(cur).copied() {
            Some(ParentLink::Local(parent)) if parent < disps.len() => {
                steps += 1;
                if steps > disps.len() {
                    return None;
                }
                cur = parent;
            }
            _ => break,
        }
    }
    let mut effective: Option<Option<&'a (usize, String)>> = None;
    for &class in path.iter().rev() {
        let Some(InheritedDisps::Resolved { own, overrides }) = disps.get(class) else {
            continue;
        };
        let Some(entry) = own.get(&id) else {
            continue;
        };
        effective = match effective {
            None => Some(entry.as_ref()),
            Some(existing) => {
                let valid_override = overrides.get(&id).copied().unwrap_or(false)
                    && matches!(
                        (existing, entry.as_ref()),
                        (Some((_, parent_name)), Some((_, child_name)))
                            if parent_name == child_name
                    );
                Some(if valid_override {
                    entry.as_ref()
                } else {
                    None
                })
            }
        };
    }
    effective.flatten()
}

/// Union the local inheritance edges into connected components so an unresolved reference on any
/// related class invalidates every ancestor, descendant and sibling in the same hierarchy.
fn class_components(parents: &[ParentLink]) -> (Vec<usize>, Vec<Vec<usize>>) {
    fn find(dsu: &mut [usize], mut x: usize) -> usize {
        while dsu[x] != x {
            dsu[x] = dsu[dsu[x]];
            x = dsu[x];
        }
        x
    }
    let n = parents.len();
    let mut dsu: Vec<usize> = (0..n).collect();
    for (ci, link) in parents.iter().enumerate() {
        if let ParentLink::Local(parent) = *link {
            if parent < n {
                let a = find(&mut dsu, ci);
                let b = find(&mut dsu, parent);
                if a != b {
                    dsu[a] = b;
                }
            }
        }
    }
    let mut root_of = vec![0usize; n];
    let mut members = vec![Vec::new(); n];
    for ci in 0..n {
        let root = find(&mut dsu, ci);
        root_of[ci] = root;
        members[root].push(ci);
    }
    (root_of, members)
}

fn mark_class_component(
    ci: usize,
    root_of: &[usize],
    members: &[Vec<usize>],
    flags: &mut [bool],
) {
    let Some(&root) = root_of.get(ci) else {
        return;
    };
    let Some(group) = members.get(root) else {
        return;
    };
    for &member in group {
        if let Some(entry) = flags.get_mut(member) {
            *entry = false;
        }
    }
}

fn record_owner<T: Copy + PartialEq>(owners: &mut [Option<Result<T, ()>>], index: usize, owner: T) {
    if let Some(entry) = owners.get_mut(index) {
        match *entry {
            None => *entry = Some(Ok(owner)),
            Some(Ok(old)) if old == owner => {}
            Some(_) => *entry = Some(Err(())),
        }
    }
}

fn record_candidate(
    candidates: &mut HashMap<usize, BTreeSet<usize>>,
    method: usize,
    script: usize,
) {
    candidates.entry(method).or_default().insert(script);
}

/// Every method `body` reaches without leaving the ABC: its activation traits, the initializers
/// and trait methods of the classes it declares, and the closures it creates with `newfunction`.
fn body_children(abc: &Abc, body: &MethodBody, out: &mut Vec<usize>) {
    for t in &body.traits {
        if let Some(method) = t.method() {
            out.push(method);
        }
        if let TraitData::Class { class, .. } = t.data {
            if let Some(instance) = abc.instances.get(class) {
                out.push(instance.iinit);
                out.extend(instance.traits.iter().filter_map(Trait::method));
            }
            if let Some(class) = abc.classes.get(class) {
                out.push(class.cinit);
                out.extend(class.traits.iter().filter_map(Trait::method));
            }
        }
    }
    if body.code.contains(&NEWFUNCTION) {
        for item in super::decode_body(abc, body).items {
            let DisasmItem::Decoded(ins) = item else {
                continue;
            };
            if ins.code == NEWFUNCTION {
                let nested = ins
                    .operands
                    .first()
                    .copied()
                    .and_then(|index| usize::try_from(index).ok());
                if let Some(nested) = nested {
                    out.push(nested);
                }
            }
        }
    }
}

/// A shared closure can gain a second owner after its children have already been
/// visited. Propagate each newly discovered (method, script) pair once, even in cycles.
fn propagate_method_scripts(
    abc: &Abc,
    method_script: &mut [Option<Result<usize, ()>>],
    candidates: &mut HashMap<usize, BTreeSet<usize>>,
) {
    let mut queue = VecDeque::new();
    for (&method, scripts) in candidates.iter() {
        queue.extend(scripts.iter().map(|&script| (method, script)));
    }
    let mut children = Vec::new();
    while let Some((method, script)) = queue.pop_front() {
        let Some(body) = abc.body(method) else {
            continue;
        };
        children.clear();
        body_children(abc, body, &mut children);
        for &child in &children {
            if child < method_script.len() && candidates.entry(child).or_default().insert(script) {
                record_owner(method_script, child, script);
                queue.push_back((child, script));
            }
        }
    }
}

/// The scripts whose global-slot layout a body's references are resolved against: its one owning
/// script, or every script that can reach it when the owner is ambiguous or unknown.
fn owning_scripts(
    method: usize,
    method_script: &[Option<Result<usize, ()>>],
    candidates: &HashMap<usize, BTreeSet<usize>>,
    script_count: usize,
) -> Vec<usize> {
    match method_script.get(method).copied().flatten() {
        Some(Ok(script)) => vec![script],
        _ => match candidates.get(&method) {
            Some(scripts) if !scripts.is_empty() => scripts.iter().copied().collect(),
            _ => (0..script_count).collect(),
        },
    }
}

/// Clear the safety flags for script global slots, instance slots, and dispatch tables whenever
/// a body contains a slot or `callmethod` reference whose target cannot be proven against the
/// resolved layout. Replaying with the exact [`SlotTracker`] and reset boundaries that `body.rs`
/// uses guarantees a layout id is only folded when every consumer renders the resolved member
/// name instead of a raw numeric id.
#[allow(clippy::too_many_arguments)]
fn mark_unprovable_refs(
    abc: &Abc,
    global_slots: &[MembersById],
    inst_slots: &[InheritedSlots],
    inst_disps: &[InheritedDisps],
    class_disps: &[MembersById],
    parents: &[ParentLink],
    component_root: &[usize],
    component_members: &[Vec<usize>],
    method_owner: &[Option<Result<(usize, bool), ()>>],
    method_script: &[Option<Result<usize, ()>>],
    candidates: &HashMap<usize, BTreeSet<usize>>,
    script_initializers: &[bool],
    script_safe: &mut [bool],
    inst_slots_safe: &mut [bool],
    inst_disps_safe: &mut [bool],
    class_disps_safe: &mut [bool],
) {
    let script_count = script_safe.len();
    for method in 0..abc.methods.len() {
        if !script_safe.iter().any(|&e| e)
            && !inst_slots_safe.iter().any(|&e| e)
            && !inst_disps_safe.iter().any(|&e| e)
            && !class_disps_safe.iter().any(|&e| e)
        {
            break;
        }
        let Some(body) = abc.body(method) else {
            continue;
        };
        let initializer = script_initializers[method];
        if !body.code.iter().any(|&byte| {
            matches!(
                byte,
                GETGLOBALSLOT
                    | SETGLOBALSLOT
                    | GETGLOBALSCOPE
                    | GETOUTERSCOPE
                    | GETSLOT
                    | SETSLOT
                    | CALLMETHOD
            )
        }) {
            continue;
        }
        let disasm = super::decode_body(abc, body);
        // Damaged bytecode can hide any reference; nothing in this body is trustworthy.
        if disasm.has_failures {
            for script in owning_scripts(method, method_script, candidates, script_count) {
                if let Some(entry) = script_safe.get_mut(script) {
                    *entry = false;
                }
            }
            // Damaged bytecode can hide a cross-class slot or dispatch reference: no instance or
            // dispatch layout in this ABC can prove itself safe.
            inst_slots_safe.fill(false);
            inst_disps_safe.fill(false);
            class_disps_safe.fill(false);
            continue;
        }
        let mut global_slot_ids = Vec::new();
        let mut unknown_global_slot = false;
        let mut pushes_global_scope = initializer;
        let mut takes_tracked_receivers = false;
        for item in &disasm.items {
            let DisasmItem::Decoded(ins) = item else {
                continue;
            };
            match ins.code {
                GETGLOBALSLOT | SETGLOBALSLOT => match slot_operand(ins) {
                    Some(id) => global_slot_ids.push(id),
                    None => unknown_global_slot = true,
                },
                GETGLOBALSCOPE | GETOUTERSCOPE => pushes_global_scope = true,
                GETSLOT | SETSLOT | CALLMETHOD => takes_tracked_receivers = true,
                _ => {}
            }
        }
        let mut unproven_global_receiver = false;
        if takes_tracked_receivers {
            let end = body.code.len();
            let mut resets: BTreeSet<usize> = BTreeSet::new();
            for item in &disasm.items {
                if let DisasmItem::Decoded(ins) = item {
                    for i in 0..ins.operands.len() {
                        if let Some(t) = target_i64(ins, i).and_then(|t| usize::try_from(t).ok()) {
                            resets.insert(t);
                        }
                    }
                }
            }
            for exception in &body.exceptions {
                resets.extend([
                    super::body::boundary(&disasm.items, end, exception.start),
                    super::body::boundary(&disasm.items, end, exception.end),
                    exception.target,
                ]);
            }
            let mut tracker = SlotTracker::default();
            tracker.start(initializer);
            for item in &disasm.items {
                // Reset before the erased check: a target may land on an erased byte, and the
                // state from the preceding instruction does not hold there either.
                if resets.contains(&item.offset()) {
                    tracker.reset();
                }
                let DisasmItem::Decoded(ins) = item else {
                    tracker.reset();
                    continue;
                };
                if super::body::erased(ins.code) {
                    continue;
                }
                let receiver = tracker.step(ins.code, &ins.operands);
                match ins.code {
                    GETSLOT | SETSLOT => match receiver {
                        SlotSource::Global => match slot_operand(ins) {
                            Some(id) => global_slot_ids.push(id),
                            None => unknown_global_slot = true,
                        },
                        SlotSource::Activation => {}
                        SlotSource::This => match method_owner.get(method).copied().flatten() {
                            Some(Ok((ci, false))) => {
                                let resolved = slot_operand(ins).is_some_and(|id| {
                                    inherited_slot_entry(ci, id, parents, inst_slots).is_some()
                                });
                                if !resolved {
                                    mark_class_component(
                                        ci,
                                        component_root,
                                        component_members,
                                        inst_slots_safe,
                                    );
                                }
                            }
                            Some(Ok((_, true))) => {}
                            _ => inst_slots_safe.fill(false),
                        },
                        SlotSource::Other => {
                            // An earlier `getglobalscope`/`getouterscope` may have produced this
                            // receiver, so an unproven receiver can still be the script's global
                            // object, and any unproven receiver can also be an instance object.
                            if pushes_global_scope {
                                unproven_global_receiver = true;
                            }
                            inst_slots_safe.fill(false);
                        }
                    },
                    CALLMETHOD => match receiver {
                        SlotSource::This => match method_owner.get(method).copied().flatten() {
                            Some(Ok((ci, is_static))) => {
                                let resolved = slot_operand(ins).is_some_and(|id| {
                                    if is_static {
                                        class_disps
                                            .get(ci)
                                            .and_then(|m| m.get(&id))
                                            .is_some_and(Option::is_some)
                                    } else {
                                        inherited_disp_entry(ci, id, parents, inst_disps).is_some()
                                    }
                                });
                                if !resolved {
                                    if is_static {
                                        if let Some(entry) = class_disps_safe.get_mut(ci) {
                                            *entry = false;
                                        }
                                    } else {
                                        mark_class_component(
                                            ci,
                                            component_root,
                                            component_members,
                                            inst_disps_safe,
                                        );
                                    }
                                }
                            }
                            _ => {
                                inst_disps_safe.fill(false);
                                class_disps_safe.fill(false);
                            }
                        },
                        _ => {
                            inst_disps_safe.fill(false);
                            class_disps_safe.fill(false);
                        }
                    },
                    _ => {}
                }
            }
        }
        let owner = method_script
            .get(method)
            .copied()
            .flatten()
            .and_then(Result::ok);
        let unfolded = if global_slot_ids.is_empty() && !unproven_global_receiver {
            // No provable or suspected script-slot reference at all.
            false
        } else if unknown_global_slot || unproven_global_receiver {
            true
        } else {
            match owner {
                None => true,
                Some(script) => {
                    let members = global_slots.get(script);
                    !global_slot_ids
                        .iter()
                        .all(|id| members.is_some_and(|slots| slots.contains_key(id)))
                }
            }
        };
        if unfolded {
            for script in owning_scripts(method, method_script, candidates, script_count) {
                if let Some(entry) = script_safe.get_mut(script) {
                    *entry = false;
                }
            }
        }
    }
}

/// The slot id a `getglobalslot`, `setglobalslot`, `getslot`, `setslot` or `callmethod` reads,
/// when encodable.
fn slot_operand(ins: &Instruction) -> Option<usize> {
    ins.operands
        .first()
        .copied()
        .and_then(|index| usize::try_from(index).ok())
}

pub(in crate::diff) struct SlotDispResolver {
    global_slots: Vec<MembersById>,
    /// Per class: its own instance slot entries; resolved ancestors are followed via `parents`.
    inst_slots: Vec<InheritedSlots>,
    class_slots: Vec<MembersById>,
    /// Per class: its own instance dispatch entries and override flags, composed on lookup.
    inst_disps: Vec<InheritedDisps>,
    class_disps: Vec<MembersById>,
    parents: Vec<ParentLink>,
    method_owner: Vec<Option<Result<(usize, bool), ()>>>,
    method_script: Vec<Option<Result<usize, ()>>>,
    /// Per script: whether every global-slot reference in that script's own bodies provably
    /// resolves the script-level layout. Only then may an automatic script-level class slot id be
    /// folded as layout noise, because a body that renders a raw `slotN` instead of
    /// `slot<Name>` renders the same text before and after the id moves.
    script_global_slots_safe: Vec<bool>,
    /// Per class: whether automatic instance slot/const ids on this class may be folded as
    /// layout noise (false when any `getslot`/`setslot` that may target this class could not
    /// prove its receiver/slot).
    inst_slots_safe: Vec<bool>,
    /// Per class: whether instance/static method `disp_id`s may be hidden as resolvable
    /// (false when any `callmethod` that may target this class could not resolve its target).
    inst_disps_safe: Vec<bool>,
    class_disps_safe: Vec<bool>,
    script_initializers: Vec<bool>,
}

impl SlotDispResolver {
    pub(in crate::diff) fn new(abc: &Abc, names: &NameCache, sort_set: bool) -> Self {
        let mut global_slots = Vec::with_capacity(abc.scripts.len());
        let mut method_script = vec![None; abc.methods.len()];
        let mut script_initializers = vec![false; abc.methods.len()];
        let mut class_scripts = vec![Vec::new(); abc.instances.len()];
        let mut method_owner = vec![None; abc.methods.len()];
        let mut multi_script_methods: HashMap<usize, BTreeSet<usize>> = HashMap::new();
        for (ordinal, script) in abc.scripts.iter().enumerate() {
            global_slots.push(slot_map(abc, &script.traits, names, sort_set));
            if let Some(init) = script_initializers.get_mut(script.init) {
                *init = true;
            }
            for method in
                std::iter::once(script.init).chain(script.traits.iter().filter_map(Trait::method))
            {
                record_owner(&mut method_script, method, ordinal);
                record_candidate(&mut multi_script_methods, method, ordinal);
                if let Some(owner) = method_owner.get_mut(method) {
                    *owner = Some(Err(()));
                }
            }
            for t in &script.traits {
                if let TraitData::Class { class, .. } = t.data {
                    if let Some(scripts) = class_scripts.get_mut(class) {
                        scripts.push(ordinal);
                    }
                }
            }
        }

        let n_cls = abc.instances.len().min(abc.classes.len());
        let parents = build_parent_links(abc, names, sort_set, n_cls);
        let inst_slots = resolve_all_inherited_inst_slots(abc, names, sort_set, &parents);
        let inst_disps = resolve_all_inherited_inst_disps(abc, names, sort_set, &parents);
        let mut class_slots = Vec::with_capacity(n_cls);
        let mut class_disps = Vec::with_capacity(n_cls);
        let mut inst_slots_safe = vec![true; n_cls];
        let mut inst_disps_safe = vec![true; n_cls];
        let mut class_disps_safe = vec![true; n_cls];
        for (ci, (instance, class)) in abc.instances.iter().zip(&abc.classes).enumerate() {
            for (is_static, init, traits) in [
                (false, instance.iinit, &instance.traits),
                (true, class.cinit, &class.traits),
            ] {
                for method in std::iter::once(init).chain(traits.iter().filter_map(Trait::method)) {
                    record_owner(&mut method_owner, method, (ci, is_static));
                    for &script in &class_scripts[ci] {
                        record_owner(&mut method_script, method, script);
                        record_candidate(&mut multi_script_methods, method, script);
                    }
                }
            }
            if matches!(inst_slots.get(ci), Some(InheritedSlots::Conflict)) {
                inst_slots_safe[ci] = false;
            }
            if matches!(inst_disps.get(ci), Some(InheritedDisps::Conflict)) {
                inst_disps_safe[ci] = false;
            }
            class_slots.push(slot_map(abc, &class.traits, names, sort_set));
            class_disps.push(disp_map(abc, &class.traits, names, sort_set));
        }
        let (component_root, component_members) = class_components(&parents);
        propagate_method_scripts(abc, &mut method_script, &mut multi_script_methods);
        let mut script_global_slots_safe: Vec<bool> = abc
            .scripts
            .iter()
            .map(|script| effective_slots(&script.traits).is_some())
            .collect();
        mark_unprovable_refs(
            abc,
            &global_slots,
            &inst_slots,
            &inst_disps,
            &class_disps,
            &parents,
            &component_root,
            &component_members,
            &method_owner,
            &method_script,
            &multi_script_methods,
            &script_initializers,
            &mut script_global_slots_safe,
            &mut inst_slots_safe,
            &mut inst_disps_safe,
            &mut class_disps_safe,
        );
        Self {
            global_slots,
            inst_slots,
            class_slots,
            inst_disps,
            class_disps,
            parents,
            method_owner,
            method_script,
            script_global_slots_safe,
            inst_slots_safe,
            inst_disps_safe,
            class_disps_safe,
            script_initializers,
        }
    }

    pub(super) fn is_script_initializer(&self, method: usize) -> bool {
        self.script_initializers.get(method).copied().unwrap_or(false)
    }

    /// Whether an automatic script-level class slot id in `script` may be folded as layout noise.
    pub(in crate::diff) fn script_global_slots_foldable(&self, script: usize) -> bool {
        self.script_global_slots_safe
            .get(script)
            .copied()
            .unwrap_or(false)
    }

    /// Whether an automatic instance slot/const id on `class` may be folded as layout noise.
    pub(in crate::diff) fn instance_slots_foldable(&self, class: usize) -> bool {
        self.inst_slots_safe.get(class).copied().unwrap_or(false)
    }

    /// The effective slot ids of `class`'s own instance traits along its superclass chain when
    /// resolved inside this ABC, or `None` when the superclass is external or conflicted.
    pub(in crate::diff) fn effective_instance_slots(&self, class: usize) -> Option<&[Option<usize>]> {
        match self.inst_slots.get(class) {
            Some(InheritedSlots::Resolved { own_layout, .. }) => Some(own_layout.as_slice()),
            _ => None,
        }
    }

    /// Whether `class` (or its superclass chain) had an explicit slot conflict or cycle.
    pub(in crate::diff) fn has_instance_slot_conflict(&self, class: usize) -> bool {
        matches!(self.inst_slots.get(class), Some(InheritedSlots::Conflict))
    }

    pub(in crate::diff) fn disp_resolvable(
        &self,
        disp_id: usize,
        class_owner: Option<(usize, bool)>,
    ) -> bool {
        if disp_id == 0 {
            return true;
        }
        let Some((ci, is_static)) = class_owner else {
            return false;
        };
        if is_static {
            self.class_disps_safe.get(ci).copied().unwrap_or(false)
                && self
                    .class_disps
                    .get(ci)
                    .and_then(|m| m.get(&disp_id))
                    .is_some_and(Option::is_some)
        } else {
            self.inst_disps_safe.get(ci).copied().unwrap_or(false)
                && inherited_disp_entry(ci, disp_id, &self.parents, &self.inst_disps).is_some()
        }
    }

    pub(super) fn resolve_slot<'a>(
        &'a self,
        source: SlotSource,
        slot_id: usize,
        method: usize,
        act_slots: &'a MembersById,
    ) -> Option<&'a (usize, String)> {
        let slots = match source {
            SlotSource::Activation => act_slots,
            SlotSource::Global => {
                let script = self.method_script.get(method).copied().flatten()?.ok()?;
                self.global_slots.get(script)?
            }
            SlotSource::This => {
                let (ci, is_static) = self.method_owner.get(method).copied().flatten()?.ok()?;
                if is_static {
                    return self.class_slots.get(ci)?.get(&slot_id)?.as_ref();
                }
                return inherited_slot_entry(ci, slot_id, &self.parents, &self.inst_slots);
            }
            SlotSource::Other => return None,
        };
        slots.get(&slot_id)?.as_ref()
    }

    pub(super) fn resolve_disp(
        &self,
        source: SlotSource,
        disp_id: usize,
        method: usize,
    ) -> Option<&(usize, String)> {
        if source != SlotSource::This {
            return None;
        }
        let (ci, is_static) = self.method_owner.get(method).copied().flatten()?.ok()?;
        if is_static {
            self.class_disps.get(ci)?.get(&disp_id)?.as_ref()
        } else {
            inherited_disp_entry(ci, disp_id, &self.parents, &self.inst_disps)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SlotSource {
    This,
    Global,
    Activation,
    Other,
}

pub(super) fn activation_slot_map(
    abc: &Abc,
    body: &MethodBody,
    names: &NameCache,
    sort_set: bool,
) -> MembersById {
    slot_map(abc, &body.traits, names, sort_set)
}

#[derive(Default)]
pub(super) struct SlotTracker {
    stack: VecDeque<SlotSource>,
    scopes: Vec<SlotSource>,
    scope_known: bool,
    registers: HashMap<i64, SlotSource>,
}

impl SlotTracker {
    pub(super) fn reset(&mut self) {
        self.stack.clear();
        self.scopes.clear();
        self.scope_known = false;
        self.registers.clear();
    }

    pub(super) fn start(&mut self, script_initializer: bool) {
        self.reset();
        self.scope_known = true;
        self.registers.insert(0, if script_initializer { SlotSource::Global } else { SlotSource::This });
    }

    fn store(&mut self, register: i64, source: SlotSource) {
        if source == SlotSource::Other {
            self.registers.remove(&register);
        } else {
            self.registers.insert(register, source);
        }
    }

    fn push(&mut self, source: SlotSource) -> SlotSource {
        if self.stack.len() >= 128 {
            self.stack.pop_front();
        }
        self.stack.push_back(source);
        source
    }

    fn pop(&mut self) -> SlotSource {
        self.stack.pop_back().unwrap_or(SlotSource::Other)
    }

    /// Returns the proven receiver before a slot/dispatch instruction changes the stack.
    pub(super) fn step(&mut self, code: u8, ops: &[i64]) -> SlotSource {
        let operand = ops.first().copied().unwrap_or(-1);
        match code {
            0x2a => return self.push(self.stack.back().copied().unwrap_or(SlotSource::Other)),
            0x2b => {
                let len = self.stack.len();
                if len >= 2 {
                    self.stack.swap(len - 1, len - 2);
                } else if len == 1 {
                    // An untracked value sat below top on the real stack; after `swap`, that
                    // unknown value moves to top and the previous top moves underneath it.
                    self.push(SlotSource::Other);
                }
            }
            0x29 => {
                self.pop();
            }
            0x64 => return self.push(SlotSource::Global),
            0x57 => return self.push(SlotSource::Activation),
            0x1c | 0x30 => {
                let scope = self.pop();
                if self.scope_known {
                    self.scopes.push(scope);
                }
            }
            0x1d => {
                if self.scopes.pop().is_none() {
                    self.scope_known = false;
                }
            }
            0x65 => {
                let source = usize::try_from(operand)
                    .ok()
                    .and_then(|i| self.scopes.get(i))
                    .copied()
                    .unwrap_or(SlotSource::Other);
                return self.push(source);
            }
            0x62 | 0xd0..=0xd3 => {
                let register = if code == 0x62 {
                    operand
                } else {
                    i64::from(code - 0xd0)
                };
                return self.push(
                    self.registers
                        .get(&register)
                        .copied()
                        .unwrap_or(SlotSource::Other),
                );
            }
            0x63 | 0xd4..=0xd7 => {
                let register = if code == 0x63 {
                    operand
                } else {
                    i64::from(code - 0xd4)
                };
                let source = self.pop();
                self.store(register, source);
            }
            0x08 => self.store(operand, SlotSource::Other),
            0x6c => {
                let source = self.pop();
                self.push(SlotSource::Other);
                return source;
            }
            0x6d => {
                self.pop();
                return self.pop();
            }
            0x43 => {
                let argc = ops
                    .get(1)
                    .copied()
                    .and_then(|value| usize::try_from(value).ok())
                    .unwrap_or(0);
                self.stack.truncate(self.stack.len().saturating_sub(argc));
                let receiver = self.pop();
                self.push(SlotSource::Other);
                return receiver;
            }
            0x23 => {
                self.pop();
                self.pop();
                self.push(SlotSource::Other);
            }
            0x20..=0x22
            | 0x24..=0x28
            | 0x2c..=0x2f
            | 0x31
            | 0x33
            | 0x34
            | 0x40
            | 0x54
            | 0x67 => {
                self.push(SlotSource::Other);
            }
            _ => self.reset(),
        }
        SlotSource::Other
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{effective_slots, SlotDispResolver, SlotSource, SlotTracker};

    /// A `getglobalscope; getglobalslot 1` body: the shape that only resolves when the script
    /// that owns the body is known.
    const READ_GLOBAL_SLOT_1: [u8; 4] = [0x64, 0x6e, 1, 0x48];

    #[test]
    fn tracker_discards_only_available_arguments() {
        let mut tracker = SlotTracker::default();
        tracker.start(false);
        tracker.step(0xd0, &[]);
        assert!(tracker.step(0x43, &[1, i64::from(u32::MAX >> 2)]) == SlotSource::Other);
        assert_eq!(tracker.stack.len(), 1);
    }

    #[test]
    fn nextvalue_consumes_the_collection_and_index() {
        let mut tracker = SlotTracker::default();
        tracker.start(false);
        tracker.step(0x64, &[]);
        tracker.step(0xd3, &[]);
        tracker.step(0x20, &[]);
        assert!(tracker.step(0x23, &[]) == SlotSource::Other);
        assert_eq!(tracker.stack.len(), 2);
        // setslot consumes the result as its value, then the receiver underneath it.
        assert!(tracker.step(0x6d, &[1]) == SlotSource::Global);
        assert!(tracker.stack.is_empty());
    }

    #[test]
    fn effective_slots_reject_conflicts_and_reserve_holes() {
        use crate::abc::{Trait, TraitData};

        let trait_with_slot = |slot_id| Trait {
            name: 0,
            attrs: 0,
            data: TraitData::Slot { slot_id, type_name: 0, value: None },
            metadata: Vec::new(),
        };
        let duplicate = [trait_with_slot(4), trait_with_slot(4)];
        assert!(effective_slots(&duplicate).is_none());

        let interleaved = [trait_with_slot(0), trait_with_slot(1), trait_with_slot(0)];
        assert_eq!(effective_slots(&interleaved), Some(vec![Some(2), Some(1), Some(3)]));
    }

    #[test]
    fn nextvalue_preserves_this_slot_and_dispatch_receivers() {
        let mut tracker = SlotTracker::default();
        tracker.start(false);
        for code in [0x6c, 0x6d, 0x43] {
            tracker.start(false);
            tracker.step(0xd0, &[]);
            tracker.step(0x20, &[]);
            tracker.step(0x20, &[]);
            tracker.step(0x23, &[]);
            if code == 0x6c { tracker.step(0x29, &[]); }
            let argc = i64::from(code == 0x43);
            assert!(tracker.step(code, &[1, argc]) == SlotSource::This);
        }
    }

    #[test]
    fn tracker_forgets_scope_and_locals_at_merges() {
        let mut tracker = SlotTracker::default();
        tracker.start(false);
        tracker.step(0x64, &[]);
        tracker.step(0x30, &[]);
        tracker.step(0xd0, &[]);
        tracker.step(0x30, &[]);
        assert!(tracker.step(0x65, &[1]) == SlotSource::This);
        tracker.step(0x57, &[]);
        tracker.step(0xd5, &[]);
        tracker.reset();
        assert!(tracker.step(0xd1, &[]) == SlotSource::Other);
        assert!(tracker.step(0x65, &[1]) == SlotSource::Other);
    }

    /// An ABC with `HelperA`, `HelperB` and `run` in its constant pool, so resolved slot names
    /// are distinguishable in the assertions below.
    fn named_abc() -> crate::abc::Abc {
        use crate::abc::{Constants, Multiname, Namespace};

        let mut abc = crate::abc::Abc::empty();
        abc.constants = Constants {
            strings: vec![
                String::new(),
                "HelperA".into(),
                "HelperB".into(),
                "run".into(),
            ],
            namespaces: vec![Namespace { kind: 0, name: 0 }],
            multinames: vec![
                Multiname::QName { attr: false, ns: 0, name: 0 },
                Multiname::QName { attr: false, ns: 0, name: 1 },
                Multiname::QName { attr: false, ns: 0, name: 2 },
                Multiname::QName { attr: false, ns: 0, name: 3 },
            ],
            ..Constants::default()
        };
        abc
    }

    fn add_method(
        abc: &mut crate::abc::Abc,
        code: Vec<u8>,
        traits: Vec<crate::abc::Trait>,
    ) -> usize {
        use crate::abc::{MethodBody, MethodInfo};

        let index = abc.methods.len();
        abc.methods.push(MethodInfo {
            param_types: Vec::new(),
            return_type: 0,
            name: 0,
            flags: 0,
            optional: Vec::new(),
            param_names: Vec::new(),
        });
        abc.body_of.push(Some(abc.bodies.len()));
        abc.bodies.push(MethodBody {
            method: index,
            max_stack: 4,
            max_regs: 4,
            init_scope_depth: 0,
            max_scope_depth: 2,
            code,
            exceptions: Vec::new(),
            traits,
        });
        index
    }

    fn class_trait(name: usize, class: usize) -> crate::abc::Trait {
        crate::abc::Trait {
            name,
            attrs: 0,
            data: crate::abc::TraitData::Class { slot_id: 0, class },
            metadata: Vec::new(),
        }
    }

    fn method_trait(name: usize, method: usize) -> crate::abc::Trait {
        crate::abc::Trait {
            name,
            attrs: 0,
            data: crate::abc::TraitData::Method { disp_id: 0, method },
            metadata: Vec::new(),
        }
    }

    fn instance(name: usize, iinit: usize) -> crate::abc::Instance {
        crate::abc::Instance {
            name,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: Vec::new(),
            iinit,
            traits: Vec::new(),
        }
    }

    fn resolver(abc: &crate::abc::Abc) -> SlotDispResolver {
        SlotDispResolver::new(abc, &abc.build_name_cache(true), true)
    }

    fn global_slot_name(
        resolver: &SlotDispResolver,
        slot_id: usize,
        method: usize,
    ) -> Option<String> {
        resolver
            .resolve_slot(SlotSource::Global, slot_id, method, &HashMap::new())
            .map(|(_, name)| name.clone())
    }

    /// A closure is created by a class method, so no script seeds it directly. Only the
    /// `newfunction` propagation lets its `getglobalslot 1` reach the owning script's layout,
    /// which is what keeps the name out of the raw `slot1` spelling.
    #[test]
    fn a_closure_inherits_the_script_of_the_method_that_creates_it() {
        use crate::abc::{Class, Script};

        let mut abc = named_abc();
        let init = add_method(&mut abc, vec![0x47], Vec::new());
        let cinit = add_method(&mut abc, vec![0x47], Vec::new());
        let iinit = add_method(&mut abc, vec![0x47], Vec::new());
        let closure = add_method(&mut abc, READ_GLOBAL_SLOT_1.to_vec(), Vec::new());
        let run = add_method(&mut abc, vec![0x40, closure as u8, 0x48], Vec::new());
        abc.instances.push(instance(1, iinit));
        abc.classes.push(Class {
            cinit,
            traits: vec![method_trait(3, run)],
        });
        abc.scripts.push(Script {
            init,
            traits: vec![class_trait(1, 0)],
        });

        let resolver = resolver(&abc);
        let name = global_slot_name(&resolver, 1, closure).expect("closure global slot");
        assert!(name.contains("HelperA"), "{name}");
        assert!(resolver.script_global_slots_foldable(0));
    }

    /// The same closure created from two scripts closes over two different scope chains, so its
    /// global slots name either script's members. Neither script may claim the resolution, and a
    /// fold of either script's automatic class slots could hide the ambiguity.
    #[test]
    fn shared_closure_propagates_late_owners_through_a_cycle() {
        use crate::abc::Script;

        for reverse in [false, true] {
            let mut abc = named_abc();
            // A -> C -> G and B -> D -> C -> G. G also creates C.
            let c = add_method(&mut abc, vec![0x40, 1, 0x48], vec![]);
            let g = add_method(&mut abc, vec![0x40, 0, 0x29, 0x6e, 1, 0x48], vec![]);
            let d = add_method(&mut abc, vec![0x40, c as u8, 0x48], vec![]);
            for target in if reverse { [d, c] } else { [c, d] } {
                let init = add_method(&mut abc, vec![0x40, target as u8, 0x29, 0x47], vec![]);
                abc.scripts.push(Script { init, traits: vec![class_trait(1, 0)] });
            }
            let slots = resolver(&abc);
            assert_eq!(global_slot_name(&slots, 1, g), None);
            assert!(!slots.script_global_slots_foldable(0));
            assert!(!slots.script_global_slots_foldable(1));
        }
    }

    #[test]
    fn a_closure_shared_by_two_scripts_is_ambiguous_and_unfoldable() {
        use crate::abc::{Class, Script};

        let mut abc = named_abc();
        let init_a = add_method(&mut abc, vec![0x47], Vec::new());
        let init_b = add_method(&mut abc, vec![0x47], Vec::new());
        let closure = add_method(&mut abc, READ_GLOBAL_SLOT_1.to_vec(), Vec::new());
        let cinit_a = add_method(&mut abc, vec![0x47], Vec::new());
        let cinit_b = add_method(&mut abc, vec![0x47], Vec::new());
        let iinit_a = add_method(&mut abc, vec![0x47], Vec::new());
        let iinit_b = add_method(&mut abc, vec![0x47], Vec::new());
        let run_a = add_method(&mut abc, vec![0x40, closure as u8, 0x48], Vec::new());
        let run_b = add_method(&mut abc, vec![0x40, closure as u8, 0x48], Vec::new());
        abc.instances.push(instance(1, iinit_a));
        abc.instances.push(instance(2, iinit_b));
        abc.classes.push(Class {
            cinit: cinit_a,
            traits: vec![method_trait(3, run_a)],
        });
        abc.classes.push(Class {
            cinit: cinit_b,
            traits: vec![method_trait(3, run_b)],
        });
        abc.scripts.push(Script {
            init: init_a,
            traits: vec![class_trait(1, 0)],
        });
        abc.scripts.push(Script {
            init: init_b,
            traits: vec![class_trait(2, 1)],
        });

        let resolver = resolver(&abc);
        assert_eq!(global_slot_name(&resolver, 1, closure), None);
        assert!(!resolver.script_global_slots_foldable(0));
        assert!(!resolver.script_global_slots_foldable(1));
    }

    /// A grandchild first attributed to script A through the chain `A -> C -> G` must lose that
    /// attribution when `C` later turns ambiguous via `B -> D -> C -> G`: the stale single-script
    /// owner would resolve `G`'s `getglobalslot 1` against A's layout and hide a reorder of A's
    /// automatic class slots.
    #[test]
    fn a_late_ambiguous_intermediate_passes_the_ambiguity_to_its_grandchild() {
        use crate::abc::{Class, Script};

        let mut abc = named_abc();
        let init_a = add_method(&mut abc, vec![0x47], Vec::new());
        let init_b = add_method(&mut abc, vec![0x47], Vec::new());
        let g = add_method(&mut abc, READ_GLOBAL_SLOT_1.to_vec(), Vec::new());
        let c = add_method(&mut abc, vec![0x40, g as u8, 0x48], Vec::new());
        let d = add_method(&mut abc, vec![0x40, c as u8, 0x48], Vec::new());
        let cinit_a = add_method(&mut abc, vec![0x47], Vec::new());
        let cinit_b = add_method(&mut abc, vec![0x47], Vec::new());
        let iinit_a = add_method(&mut abc, vec![0x47], Vec::new());
        let iinit_b = add_method(&mut abc, vec![0x47], Vec::new());
        // Script A reaches C directly; script B reaches D which reaches C, so C is ambiguous
        // only after B's side has been credited.
        let run_a = add_method(&mut abc, vec![0x40, c as u8, 0x48], Vec::new());
        let run_b = add_method(&mut abc, vec![0x40, d as u8, 0x48], Vec::new());
        abc.instances.push(instance(1, iinit_a));
        abc.instances.push(instance(2, iinit_b));
        abc.classes.push(Class {
            cinit: cinit_a,
            traits: vec![method_trait(3, run_a)],
        });
        abc.classes.push(Class {
            cinit: cinit_b,
            traits: vec![method_trait(3, run_b)],
        });
        abc.scripts.push(Script {
            init: init_a,
            traits: vec![class_trait(1, 0)],
        });
        abc.scripts.push(Script {
            init: init_b,
            traits: vec![class_trait(2, 1)],
        });

        let resolver = resolver(&abc);
        assert_eq!(global_slot_name(&resolver, 1, g), None);
        assert!(!resolver.script_global_slots_foldable(0));
        assert!(!resolver.script_global_slots_foldable(1));
    }

    /// A script initializer's `getlocal0` *is* the global scope object, so its plain
    /// `getslot n` indexes the script layout: the id must resolve to a member name, and a
    /// non-member id (the shape a swapped automatic class id produces) must unfold the fold.
    #[test]
    fn a_script_initializer_reads_global_slots_through_local0() {
        use crate::abc::{Class, Script};

        // getlocal0; getlocal0; getslot 1; setslot 3; returnvoid
        let init_code = vec![0xd0, 0xd0, 0x6c, 1, 0x6d, 3, 0x47];
        let slot_3 = crate::abc::Trait {
            name: 0,
            attrs: 0,
            data: crate::abc::TraitData::Slot { slot_id: 3, type_name: 0, value: None },
            metadata: Vec::new(),
        };

        // Both class traits declared before the explicit slot 3 const: automatic ids 1 and 2,
        // and the initializer reads exactly those members, so the layout is provable and the
        // fold stays available.
        let mut abc = named_abc();
        let init = add_method(&mut abc, init_code.clone(), Vec::new());
        let cinit = add_method(&mut abc, vec![0x47], Vec::new());
        let iinit = add_method(&mut abc, vec![0x47], Vec::new());
        abc.instances.push(instance(1, iinit));
        abc.classes.push(Class { cinit, traits: vec![] });
        abc.scripts.push(Script {
            init,
            traits: vec![class_trait(1, 0), class_trait(2, 0), slot_3],
        });
        let full = resolver(&abc);
        assert!(full.script_global_slots_foldable(0));

        let single = {
            let mut abc = named_abc();
            let init = add_method(&mut abc, vec![0xd0, 0xd0, 0x6c, 2, 0x6d, 3, 0x47], Vec::new());
            let cinit = add_method(&mut abc, vec![0x47], Vec::new());
            let iinit = add_method(&mut abc, vec![0x47], Vec::new());
            abc.instances.push(instance(1, iinit));
            abc.classes.push(Class { cinit, traits: vec![] });
            abc.scripts.push(Script {
                init,
                traits: vec![class_trait(1, 0)],
            });
            abc
        };
        let partial = resolver(&single);
        assert!(!partial.script_global_slots_foldable(0));
    }

    /// A class method's `this` receiver is the instance, not the global object: its plain
    /// `getslot`/`setslot` index the class layout and must never unfold the script fold.
    #[test]
    fn a_class_method_this_slot_does_not_unfold_the_script() {
        use crate::abc::{Class, Script};

        let mut abc = named_abc();
        let init = add_method(&mut abc, vec![0x47], Vec::new());
        let cinit = add_method(&mut abc, vec![0x47], Vec::new());
        let iinit = add_method(&mut abc, vec![0x47], Vec::new());
        // setlocal0-style access on `this`: getlocal0; getslot 1; pop; returnvoid
        let run = add_method(&mut abc, vec![0xd0, 0x6c, 1, 0x29, 0x48], Vec::new());
        abc.instances.push(instance(1, iinit));
        abc.classes.push(Class {
            cinit,
            traits: vec![method_trait(3, run)],
        });
        abc.scripts.push(Script {
            init,
            traits: vec![class_trait(1, 0)],
        });

        let resolver = resolver(&abc);
        assert!(resolver.script_global_slots_foldable(0));
    }

    #[test]
    fn noop_label_keeps_this_receiver_while_branch_merge_and_exception_disable_instance_slot_fold() {
        use crate::abc::{Class, Exception, Script, Trait, TraitData};

        let make = |code: Vec<u8>, exceptions: Vec<Exception>| {
            let mut abc = named_abc();
            let init = add_method(&mut abc, vec![0x47], Vec::new());
            let cinit = add_method(&mut abc, vec![0x47], Vec::new());
            let iinit = add_method(&mut abc, vec![0x47], Vec::new());
            let run = add_method(&mut abc, code, Vec::new());
            abc.bodies[abc.body_of[run].unwrap()].exceptions = exceptions;
            let mut inst = instance(1, iinit);
            inst.traits = vec![
                Trait {
                    name: 1,
                    attrs: 0,
                    data: TraitData::Slot {
                        slot_id: 0,
                        type_name: 0,
                        value: None,
                    },
                    metadata: Vec::new(),
                },
                Trait {
                    name: 2,
                    attrs: 0,
                    data: TraitData::Slot {
                        slot_id: 0,
                        type_name: 0,
                        value: None,
                    },
                    metadata: Vec::new(),
                },
                method_trait(3, run),
            ];
            abc.instances.push(inst);
            abc.classes.push(Class {
                cinit,
                traits: Vec::new(),
            });
            abc.scripts.push(Script {
                init,
                traits: vec![class_trait(1, 0)],
            });
            abc
        };

        // No-op `label` (0x09) between `getlocal0` and `getslot 1`: receiver `This` survives,
        // so slot 1 resolves and automatic instance slot folding stays enabled (R04/R06).
        let noop_label = make(vec![0xd0, 0x09, 0x6c, 1, 0x48], vec![]);
        assert!(resolver(&noop_label).instance_slots_foldable(0));

        // Real branch target (`jump +0` targeting `label` at offset 5) resets tracking before
        // `getslot 1`: receiver is unproven, so instance slots must NOT be folded.
        let branch_merge = make(vec![0xd0, 0x10, 0x00, 0x00, 0x00, 0x09, 0x6c, 1, 0x48], vec![]);
        assert!(!resolver(&branch_merge).instance_slots_foldable(0));

        // Exception boundary at `getslot 1` (offset 1) resets tracking: must NOT fold.
        let exc_boundary = make(
            vec![0xd0, 0x6c, 1, 0x48],
            vec![Exception {
                start: 1,
                end: 3,
                target: 3,
                type_name: 0,
                var_name: 0,
            }],
        );
        assert!(!resolver(&exc_boundary).instance_slots_foldable(0));
    }

    #[test]
    fn inherited_instance_slots_follow_superclass_chain_and_fall_back_conservatively() {
        use crate::abc::{Class, Multiname, Script, Trait, TraitData};

        let slot_t = |name: usize, slot_id: usize| Trait {
            name,
            attrs: 0,
            data: TraitData::Slot {
                slot_id,
                type_name: 0,
                value: None,
            },
            metadata: Vec::new(),
        };

        // R05: Base has Alpha/Beta (swappable), Sub extends Base and adds Gamma; Sub.run reads
        // slot 1 (inherited from Base) and slot 3 (own Gamma).
        let make_r05 = |swap_base: bool| {
            let mut abc = named_abc();
            let gamma_str = abc.constants.strings.len();
            abc.constants.strings.push("Gamma".into());
            let base_str = abc.constants.strings.len();
            abc.constants.strings.push("Base".into());
            let sub_str = abc.constants.strings.len();
            abc.constants.strings.push("Sub".into());
            let gamma_mn = abc.constants.multinames.len();
            abc.constants.multinames.push(Multiname::QName {
                attr: false,
                ns: 0,
                name: gamma_str,
            });
            let base_mn = abc.constants.multinames.len();
            abc.constants.multinames.push(Multiname::QName {
                attr: false,
                ns: 0,
                name: base_str,
            });
            let sub_mn = abc.constants.multinames.len();
            abc.constants.multinames.push(Multiname::QName {
                attr: false,
                ns: 0,
                name: sub_str,
            });

            let init = add_method(&mut abc, vec![0x47], vec![]);
            let cinit_b = add_method(&mut abc, vec![0x47], vec![]);
            let iinit_b = add_method(&mut abc, vec![0x47], vec![]);
            let cinit_s = add_method(&mut abc, vec![0x47], vec![]);
            let iinit_s = add_method(&mut abc, vec![0x47], vec![]);
            let run = add_method(&mut abc, vec![0xd0, 0x6c, 1, 0x48], vec![]);

            let mut base = instance(base_mn, iinit_b);
            base.traits = if swap_base {
                vec![slot_t(2, 0), slot_t(1, 0)]
            } else {
                vec![slot_t(1, 0), slot_t(2, 0)]
            };
            let mut sub = instance(sub_mn, iinit_s);
            sub.super_name = base_mn;
            sub.traits = vec![slot_t(gamma_mn, 0), method_trait(3, run)];

            abc.instances.extend([base, sub]);
            abc.classes.extend([
                Class {
                    cinit: cinit_b,
                    traits: vec![],
                },
                Class {
                    cinit: cinit_s,
                    traits: vec![],
                },
            ]);
            abc.scripts.push(Script {
                init,
                traits: vec![class_trait(base_mn, 0), class_trait(sub_mn, 1)],
            });
            (abc, run)
        };

        let (abc_a, run_a) = make_r05(false);
        let res_a = resolver(&abc_a);
        assert!(res_a
            .resolve_slot(SlotSource::This, 1, run_a, &HashMap::new())
            .is_some_and(|(_, n)| n.contains("HelperA")));
        assert!(res_a
            .resolve_slot(SlotSource::This, 3, run_a, &HashMap::new())
            .is_some_and(|(_, n)| n.contains("Gamma")));
        assert_eq!(res_a.effective_instance_slots(1), Some(&[Some(3), None][..]));

        let (abc_b, run_b) = make_r05(true);
        let res_b = resolver(&abc_b);
        assert!(res_b
            .resolve_slot(SlotSource::This, 1, run_b, &HashMap::new())
            .is_some_and(|(_, n)| n.contains("HelperB")));

        // Unknown external superclass: cannot prove slot 1, so resolution is None and fold is off.
        let mut ext = named_abc();
        let ext_base_str = ext.constants.strings.len();
        ext.constants.strings.push("ExternalBase".into());
        let ext_base_mn = ext.constants.multinames.len();
        ext.constants.multinames.push(Multiname::QName {
            attr: false,
            ns: 0,
            name: ext_base_str,
        });
        let init = add_method(&mut ext, vec![0x47], vec![]);
        let cinit = add_method(&mut ext, vec![0x47], vec![]);
        let iinit = add_method(&mut ext, vec![0x47], vec![]);
        let run = add_method(&mut ext, vec![0xd0, 0x6c, 1, 0x48], vec![]);
        let mut sub = instance(1, iinit);
        sub.super_name = ext_base_mn;
        sub.traits = vec![slot_t(2, 0), method_trait(3, run)];
        ext.instances.push(sub);
        ext.classes.push(Class { cinit, traits: vec![] });
        ext.scripts.push(Script { init, traits: vec![class_trait(1, 0)] });
        let ext_res = resolver(&ext);
        assert!(ext_res
            .resolve_slot(SlotSource::This, 1, run, &HashMap::new())
            .is_none());
        assert!(!ext_res.instance_slots_foldable(0));

        // Cyclic superclass chain terminates cleanly and stays unfoldable.
        let mut cyc = named_abc();
        let init = add_method(&mut cyc, vec![0x47], vec![]);
        let cinit = add_method(&mut cyc, vec![0x47], vec![]);
        let iinit = add_method(&mut cyc, vec![0x47], vec![]);
        let mut a = instance(1, iinit);
        a.super_name = 2;
        let mut b = instance(2, iinit);
        b.super_name = 1;
        cyc.instances.extend([a, b]);
        cyc.classes.extend([
            Class { cinit, traits: vec![] },
            Class { cinit, traits: vec![] },
        ]);
        cyc.scripts.push(Script { init, traits: vec![class_trait(1, 0), class_trait(2, 1)] });
        let cyc_res = resolver(&cyc);
        assert!(cyc_res.has_instance_slot_conflict(0));
        assert!(!cyc_res.instance_slots_foldable(0));
    }

    #[test]
    fn getouterscope_slot_access_disables_script_global_slot_fold() {
        use crate::abc::{Class, Script};

        let mut abc = named_abc();
        let init = add_method(&mut abc, vec![0x47], Vec::new());
        let cinit = add_method(&mut abc, vec![0x47], Vec::new());
        let iinit = add_method(&mut abc, vec![0x47], Vec::new());
        // Closure uses only `getouterscope 0; getslot 1; returnvalue` (no `getglobalscope`).
        let closure = add_method(&mut abc, vec![0x67, 0, 0x6c, 1, 0x48], Vec::new());
        let run = add_method(&mut abc, vec![0x40, closure as u8, 0x48], Vec::new());
        abc.instances.push(instance(1, iinit));
        abc.classes.push(Class {
            cinit,
            traits: vec![method_trait(3, run)],
        });
        abc.scripts.push(Script {
            init,
            traits: vec![class_trait(1, 0), class_trait(2, 0)],
        });

        let res = resolver(&abc);
        assert!(!res.script_global_slots_foldable(0));
    }

    #[test]
    fn swap_with_single_tracked_entry_does_not_leave_stale_global_on_top() {
        let mut tracker = SlotTracker::default();
        tracker.start(false);
        // Simulate an untracked value already on the real stack underneath Global.
        tracker.step(0x64, &[]); // stack: [Global]
        tracker.step(0x2b, &[]); // swap -> stack: [Global, Other]
        // Next `getslot` pops top (`Other`), NOT stale `Global`.
        assert!(tracker.step(0x6c, &[1]) == SlotSource::Other);
    }

    #[test]
    fn callmethod_disp_resolution_handles_swapped_invalidated_synced_and_unproven_receivers() {
        use crate::abc::{Class, Script, Trait, TraitData};

        let m_trait = |name: usize, disp_id: usize, method: usize| Trait {
            name,
            attrs: 0,
            data: TraitData::Method { disp_id, method },
            metadata: Vec::new(),
        };
        let make = |disp_a: usize, disp_b: usize, caller_code: Vec<u8>| {
            let mut abc = named_abc();
            let init = add_method(&mut abc, vec![0x47], vec![]);
            let cinit = add_method(&mut abc, vec![0x47], vec![]);
            let iinit = add_method(&mut abc, vec![0x47], vec![]);
            let ma = add_method(&mut abc, vec![0x47], vec![]);
            let mb = add_method(&mut abc, vec![0x47], vec![]);
            let caller = add_method(&mut abc, caller_code, vec![]);
            let mut inst = instance(1, iinit);
            inst.traits = vec![
                m_trait(1, disp_a, ma),
                m_trait(2, disp_b, mb),
                m_trait(3, 0, caller),
            ];
            abc.instances.push(inst);
            abc.classes.push(Class { cinit, traits: vec![] });
            abc.scripts.push(Script { init, traits: vec![class_trait(1, 0)] });
            (abc, caller)
        };

        // Swapped (R02): disp 5 <-> 6 while caller still calls 5.
        let (old_abc, old_caller) = make(5, 6, vec![0xd0, 0x43, 5, 0, 0x48]);
        let (swap_abc, swap_caller) = make(6, 5, vec![0xd0, 0x43, 5, 0, 0x48]);
        let old_res = resolver(&old_abc);
        let swap_res = resolver(&swap_abc);
        assert!(old_res
            .resolve_disp(SlotSource::This, 5, old_caller)
            .is_some_and(|(_, n)| n.contains("HelperA")));
        assert!(swap_res
            .resolve_disp(SlotSource::This, 5, swap_caller)
            .is_some_and(|(_, n)| n.contains("HelperB")));
        assert!(old_res.disp_resolvable(5, Some((0, false))));

        // Invalidated (R03): A moves 5 -> 7 while caller still calls 5.
        let (inv_abc, inv_caller) = make(7, 6, vec![0xd0, 0x43, 5, 0, 0x48]);
        let inv_res = resolver(&inv_abc);
        assert!(inv_res.resolve_disp(SlotSource::This, 5, inv_caller).is_none());
        assert!(!inv_res.disp_resolvable(7, Some((0, false))));

        // Synced renumber: A moves 5 -> 7 AND caller calls 7.
        let (sync_abc, sync_caller) = make(7, 6, vec![0xd0, 0x43, 7, 0, 0x48]);
        let sync_res = resolver(&sync_abc);
        assert!(sync_res
            .resolve_disp(SlotSource::This, 7, sync_caller)
            .is_some_and(|(_, n)| n.contains("HelperA")));
        assert!(sync_res.disp_resolvable(7, Some((0, false))));

        // Unproven receiver (`getlocal1; callmethod 5 0`): disp_id must NOT be hidden.
        let (unproven_abc, _) = make(5, 6, vec![0xd1, 0x43, 5, 0, 0x48]);
        assert!(!resolver(&unproven_abc).disp_resolvable(5, Some((0, false))));
    }

    fn add_class_multiname(abc: &mut crate::abc::Abc, name: &str) -> usize {
        use crate::abc::Multiname;

        let string = abc.constants.strings.len();
        abc.constants.strings.push(name.into());
        let multiname = abc.constants.multinames.len();
        abc.constants.multinames.push(Multiname::QName {
            attr: false,
            ns: 0,
            name: string,
        });
        multiname
    }

    fn slot_trait(name: usize) -> crate::abc::Trait {
        crate::abc::Trait {
            name,
            attrs: 0,
            data: crate::abc::TraitData::Slot {
                slot_id: 0,
                type_name: 0,
                value: None,
            },
            metadata: Vec::new(),
        }
    }

    fn fixed_slot_trait(name: usize, slot_id: usize) -> crate::abc::Trait {
        crate::abc::Trait {
            name,
            attrs: 0,
            data: crate::abc::TraitData::Slot {
                slot_id,
                type_name: 0,
                value: None,
            },
            metadata: Vec::new(),
        }
    }

    fn disp_trait(name: usize, disp_id: usize, method: usize) -> crate::abc::Trait {
        crate::abc::Trait {
            name,
            attrs: 0,
            data: crate::abc::TraitData::Method { disp_id, method },
            metadata: Vec::new(),
        }
    }

    #[test]
    fn parent_unproven_slot_disables_descendant_instance_slot_fold_but_not_unrelated() {
        use crate::abc::{Class, Script};

        let mut abc = named_abc();
        let base_mn = add_class_multiname(&mut abc, "Base");
        let sub_mn = add_class_multiname(&mut abc, "Sub");
        let other_mn = add_class_multiname(&mut abc, "Other");
        let init = add_method(&mut abc, vec![0x47], vec![]);
        let cinit_b = add_method(&mut abc, vec![0x47], vec![]);
        let iinit_b = add_method(&mut abc, vec![0x47], vec![]);
        let cinit_s = add_method(&mut abc, vec![0x47], vec![]);
        let iinit_s = add_method(&mut abc, vec![0x47], vec![]);
        let cinit_o = add_method(&mut abc, vec![0x47], vec![]);
        let iinit_o = add_method(&mut abc, vec![0x47], vec![]);
        // Base.run reads slot 8 through `this`, which neither Base nor Sub declares.
        let base_run = add_method(&mut abc, vec![0xd0, 0x6c, 8, 0x48], vec![]);

        let mut base = instance(base_mn, iinit_b);
        base.traits = vec![slot_trait(1), method_trait(3, base_run)];
        let mut sub = instance(sub_mn, iinit_s);
        sub.super_name = base_mn;
        sub.traits = vec![slot_trait(2)];
        let mut other = instance(other_mn, iinit_o);
        other.traits = vec![slot_trait(2)];
        abc.instances.extend([base, sub, other]);
        abc.classes.extend([
            Class { cinit: cinit_b, traits: vec![] },
            Class { cinit: cinit_s, traits: vec![] },
            Class { cinit: cinit_o, traits: vec![] },
        ]);
        abc.scripts.push(Script {
            init,
            traits: vec![
                class_trait(base_mn, 0),
                class_trait(sub_mn, 1),
                class_trait(other_mn, 2),
            ],
        });

        let resolver = resolver(&abc);
        assert!(!resolver.instance_slots_foldable(0), "base must unfold");
        assert!(
            !resolver.instance_slots_foldable(1),
            "sub inherits Base's unresolved this.slot access"
        );
        assert!(
            resolver.instance_slots_foldable(2),
            "unrelated class must stay foldable"
        );
    }

    #[test]
    fn parent_unproven_callmethod_disables_descendant_instance_disp_fold_but_not_unrelated() {
        use crate::abc::{Class, Script, Trait, TraitData};

        let mut abc = named_abc();
        let base_mn = add_class_multiname(&mut abc, "Base");
        let sub_mn = add_class_multiname(&mut abc, "Sub");
        let other_mn = add_class_multiname(&mut abc, "Other");
        let init = add_method(&mut abc, vec![0x47], vec![]);
        let cinit_b = add_method(&mut abc, vec![0x47], vec![]);
        let iinit_b = add_method(&mut abc, vec![0x47], vec![]);
        let cinit_s = add_method(&mut abc, vec![0x47], vec![]);
        let iinit_s = add_method(&mut abc, vec![0x47], vec![]);
        let cinit_o = add_method(&mut abc, vec![0x47], vec![]);
        let iinit_o = add_method(&mut abc, vec![0x47], vec![]);
        let m_a = add_method(&mut abc, vec![0x47], vec![]);
        let m_caller = add_method(&mut abc, vec![0xd0, 0x43, 9, 0, 0x48], vec![]);
        let m_other = add_method(&mut abc, vec![0x47], vec![]);

        let disp_trait = |name: usize, disp_id: usize, method: usize| Trait {
            name,
            attrs: 0,
            data: TraitData::Method { disp_id, method },
            metadata: Vec::new(),
        };
        let mut base = instance(base_mn, iinit_b);
        base.traits = vec![
            disp_trait(1, 5, m_a),
            disp_trait(4, 0, m_caller),
        ];
        let mut sub = instance(sub_mn, iinit_s);
        sub.super_name = base_mn;
        let mut other = instance(other_mn, iinit_o);
        other.traits = vec![disp_trait(1, 5, m_other)];
        abc.instances.extend([base, sub, other]);
        abc.classes.extend([
            Class { cinit: cinit_b, traits: vec![] },
            Class { cinit: cinit_s, traits: vec![] },
            Class { cinit: cinit_o, traits: vec![] },
        ]);
        abc.scripts.push(Script {
            init,
            traits: vec![
                class_trait(base_mn, 0),
                class_trait(sub_mn, 1),
                class_trait(other_mn, 2),
            ],
        });

        let resolver = resolver(&abc);
        assert!(!resolver.disp_resolvable(5, Some((0, false))));
        assert!(
            !resolver.disp_resolvable(5, Some((1, false))),
            "sub inherits Base's unresolved this.callmethod access"
        );
        assert!(
            resolver.disp_resolvable(5, Some((2, false))),
            "unrelated class must stay foldable"
        );
    }

    #[test]
    fn descendant_unproven_ref_disables_ancestor_and_sibling_folds_but_not_unrelated() {
        use crate::abc::{Class, Script};

        let mut abc = named_abc();
        let base_mn = add_class_multiname(&mut abc, "Base");
        let sub_mn = add_class_multiname(&mut abc, "Sub");
        let sibling_mn = add_class_multiname(&mut abc, "Sibling");
        let other_mn = add_class_multiname(&mut abc, "Other");
        let init = add_method(&mut abc, vec![0x47], vec![]);
        let cinit = add_method(&mut abc, vec![0x47], vec![]);
        let iinit = add_method(&mut abc, vec![0x47], vec![]);
        // Sub.run reads an undeclared slot through `this`.
        let sub_run = add_method(&mut abc, vec![0xd0, 0x6c, 9, 0x48], vec![]);
        let other_run = add_method(&mut abc, vec![0x47], vec![]);

        let mut base = instance(base_mn, iinit);
        base.traits = vec![slot_trait(1)];
        let mut sub = instance(sub_mn, iinit);
        sub.super_name = base_mn;
        sub.traits = vec![slot_trait(2), method_trait(3, sub_run)];
        let mut sibling = instance(sibling_mn, iinit);
        sibling.super_name = base_mn;
        sibling.traits = vec![slot_trait(2)];
        let mut other = instance(other_mn, iinit);
        other.traits = vec![slot_trait(2), method_trait(4, other_run)];

        abc.instances.extend([base, sub, sibling, other]);
        let classes = || Class { cinit, traits: vec![] };
        abc.classes.extend([classes(), classes(), classes(), classes()]);
        abc.scripts.push(Script {
            init,
            traits: vec![
                class_trait(base_mn, 0),
                class_trait(sub_mn, 1),
                class_trait(sibling_mn, 2),
                class_trait(other_mn, 3),
            ],
        });

        let resolver = resolver(&abc);
        assert!(
            !resolver.instance_slots_foldable(0),
            "an unresolved access in a descendant invalidates the ancestor layout"
        );
        assert!(!resolver.instance_slots_foldable(1));
        assert!(
            !resolver.instance_slots_foldable(2),
            "a sibling in the same hierarchy inherits the invalidation"
        );
        assert!(
            resolver.instance_slots_foldable(3),
            "an unrelated hierarchy must stay foldable"
        );
    }

    #[test]
    fn damaged_body_disables_all_instance_and_dispatch_layouts_conservatively() {
        use crate::abc::{Class, Script, Trait, TraitData};

        let mut abc = named_abc();
        let owner_mn = add_class_multiname(&mut abc, "Owner");
        let other_mn = add_class_multiname(&mut abc, "Other");
        let init = add_method(&mut abc, vec![0x47], vec![]);
        let cinit_o = add_method(&mut abc, vec![0x47], vec![]);
        let iinit_o = add_method(&mut abc, vec![0x47], vec![]);
        let cinit_x = add_method(&mut abc, vec![0x47], vec![]);
        let iinit_x = add_method(&mut abc, vec![0x47], vec![]);
        let m_inst = add_method(&mut abc, vec![0x47], vec![]);
        let m_static = add_method(&mut abc, vec![0x47], vec![]);
        // Undecodable byte 0x7c after a valid `this; getslot 1`.
        let m_damaged = add_method(&mut abc, vec![0xd0, 0x6c, 1, 0x7c], vec![]);
        let disp_trait = |name: usize, disp_id: usize, method: usize| Trait {
            name,
            attrs: 0,
            data: TraitData::Method { disp_id, method },
            metadata: Vec::new(),
        };

        let mut owner = instance(owner_mn, iinit_o);
        // Proper inheritance adds hierarchy coverage on top of the whole-ABC conservative fill.
        owner.super_name = other_mn;
        owner.traits = vec![slot_trait(1), method_trait(4, m_damaged)];
        let mut other = instance(other_mn, iinit_x);
        other.traits = vec![slot_trait(2), disp_trait(1, 5, m_inst)];
        abc.instances.extend([owner, other]);
        abc.classes.extend([
            Class { cinit: cinit_o, traits: vec![] },
            Class { cinit: cinit_x, traits: vec![disp_trait(2, 6, m_static)] },
        ]);
        abc.scripts.push(Script {
            init,
            traits: vec![class_trait(owner_mn, 0), class_trait(other_mn, 1)],
        });

        let resolver = resolver(&abc);
        assert!(!resolver.instance_slots_foldable(0));
        assert!(!resolver.instance_slots_foldable(1));
        assert!(!resolver.disp_resolvable(5, Some((1, false))));
        assert!(!resolver.disp_resolvable(6, Some((1, true))));
    }

    #[test]
    fn inherited_instance_disps_match_override_and_conflict_composition() {
        use crate::abc::{trait_attr, Class, Script, Trait, TraitData};

        let mut abc = named_abc();
        let root_mn = add_class_multiname(&mut abc, "Root");
        let base_mn = add_class_multiname(&mut abc, "Base");
        let override_child_mn = add_class_multiname(&mut abc, "OverrideChild");
        let clash_child_mn = add_class_multiname(&mut abc, "ClashChild");
        let rename_child_mn = add_class_multiname(&mut abc, "RenameChild");
        let unrelated_mn = add_class_multiname(&mut abc, "Unrelated");
        let init = add_method(&mut abc, vec![0x47], vec![]);
        let add_empty = |abc: &mut crate::abc::Abc| add_method(abc, vec![0x47], vec![]);
        let cinit = add_empty(&mut abc);
        let iinit = add_empty(&mut abc);

        let disp_trait = |name: usize, disp_id: usize, method: usize, attrs: u8| Trait {
            name,
            attrs,
            data: TraitData::Method { disp_id, method },
            metadata: Vec::new(),
        };
        let root_m = add_method(&mut abc, vec![0x47], vec![]);
        let child_m = add_method(&mut abc, vec![0x47], vec![]);
        let rename_m = add_method(&mut abc, vec![0x47], vec![]);
        let unrelated_m = add_method(&mut abc, vec![0x47], vec![]);

        let mut root = instance(root_mn, iinit);
        root.traits = vec![disp_trait(1, 5, root_m, 0)];
        let mut base = instance(base_mn, iinit);
        base.super_name = root_mn;
        let mut override_child = instance(override_child_mn, iinit);
        override_child.super_name = base_mn;
        override_child.traits =
            vec![disp_trait(1, 5, child_m, trait_attr::OVERRIDE)];
        let mut clash_child = instance(clash_child_mn, iinit);
        clash_child.super_name = base_mn;
        clash_child.traits = vec![disp_trait(1, 5, child_m, 0)];
        let mut rename_child = instance(rename_child_mn, iinit);
        rename_child.super_name = base_mn;
        rename_child.traits = vec![disp_trait(2, 5, rename_m, trait_attr::OVERRIDE)];
        let mut unrelated = instance(unrelated_mn, iinit);
        unrelated.traits = vec![disp_trait(1, 5, unrelated_m, 0)];

        abc.instances.extend([
            root,
            base,
            override_child,
            clash_child,
            rename_child,
            unrelated,
        ]);
        let mut classes = Vec::new();
        for _ in 0..abc.instances.len() {
            classes.push(Class { cinit, traits: Vec::new() });
        }
        abc.classes = classes;
        abc.scripts.push(Script { init, traits: Vec::new() });

        let resolver = resolver(&abc);
        assert!(resolver.disp_resolvable(5, Some((0, false))));
        assert!(
            resolver.disp_resolvable(5, Some((1, false))),
            "a subclass without a competing entry inherits the root method"
        );
        assert!(resolver.disp_resolvable(5, Some((2, false))), "valid override stays resolvable");
        assert!(
            !resolver.disp_resolvable(5, Some((3, false))),
            "same-name child without OVERRIDE is ambiguous"
        );
        assert!(
            !resolver.disp_resolvable(5, Some((4, false))),
            "OVERRIDE with a different member name is not a valid override"
        );
        assert!(resolver.disp_resolvable(5, Some((5, false))));
    }

    #[test]
    fn deep_superclass_chain_resolves_iteratively_without_overflow_or_quadratic_copies() {
        use crate::abc::{Class, Multiname, Script};

        const DEPTH: usize = 40_000;

        let mut abc = named_abc();
        let init = add_method(&mut abc, vec![0x47], vec![]);
        let cinit = add_method(&mut abc, vec![0x47], vec![]);
        let iinit = add_method(&mut abc, vec![0x47], vec![]);
        // Last class reads slot 1 (declared by the root) and its own last slot.
        let run = add_method(&mut abc, vec![0xd0, 0x6c, 1, 0x48], vec![]);

        let mut class_names = Vec::with_capacity(DEPTH);
        let mut trait_names = Vec::with_capacity(DEPTH);
        for i in 0..DEPTH {
            let class_string = abc.constants.strings.len();
            abc.constants.strings.push(format!("DeepClass{i}"));
            class_names.push(abc.constants.multinames.len());
            abc.constants.multinames.push(Multiname::QName {
                attr: false,
                ns: 0,
                name: class_string,
            });
            let trait_string = abc.constants.strings.len();
            abc.constants.strings.push(format!("field{i}"));
            trait_names.push(abc.constants.multinames.len());
            abc.constants.multinames.push(Multiname::QName {
                attr: false,
                ns: 0,
                name: trait_string,
            });
        }
        let traits = trait_names
            .into_iter()
            .map(slot_trait)
            .collect::<Vec<_>>();

        let mut instances = Vec::with_capacity(DEPTH);
        let mut classes = Vec::with_capacity(DEPTH);
        for i in 0..DEPTH {
            let mut inst = instance(class_names[i], iinit);
            if i > 0 {
                inst.super_name = class_names[i - 1];
            }
            inst.traits.push(traits[i].clone());
            if i + 1 == DEPTH {
                inst.traits.push(method_trait(3, run));
            }
            instances.push(inst);
            classes.push(Class { cinit, traits: Vec::new() });
        }
        abc.instances = instances;
        abc.classes = classes;
        abc.scripts.push(Script { init, traits: Vec::new() });

        let resolver = resolver(&abc);
        let last = DEPTH - 1;
        let root_name = resolver
            .resolve_slot(SlotSource::This, 1, run, &HashMap::new())
            .map(|(_, name)| name.clone());
        assert!(
            root_name.as_deref().is_some_and(|n| n.contains("field0")),
            "slot 1 must resolve to the root declaration: {root_name:?}"
        );
        let own_slot = DEPTH;
        let own_name = resolver
            .resolve_slot(SlotSource::This, own_slot, run, &HashMap::new())
            .map(|(_, name)| name.clone());
        assert!(
            own_name
                .as_deref()
                .is_some_and(|n| n.contains(&format!("field{}", DEPTH - 1))),
            "deepest own slot must resolve to the last declaration: {own_name:?}"
        );
        assert_eq!(
            resolver.effective_instance_slots(last),
            Some(&[Some(DEPTH), None][..])
        );
        assert!(resolver.instance_slots_foldable(last));
    }

    #[test]
    fn sibling_automatic_slots_restart_from_the_parent_state_without_leaking() {
        use crate::abc::{Class, Multiname, Script};

        let mut abc = named_abc();
        let root_mn = add_class_multiname(&mut abc, "Root");
        let left_mn = add_class_multiname(&mut abc, "Left");
        let right_mn = add_class_multiname(&mut abc, "Right");
        let slot_name = |abc: &mut crate::abc::Abc, text: &str| {
            let string = abc.constants.strings.len();
            abc.constants.strings.push(text.into());
            let multiname = abc.constants.multinames.len();
            abc.constants.multinames.push(Multiname::QName {
                attr: false,
                ns: 0,
                name: string,
            });
            multiname
        };
        let root_field = slot_name(&mut abc, "root_field");
        let left_field = slot_name(&mut abc, "left_field");
        let right_field = slot_name(&mut abc, "right_field");
        let fixed_name = slot_name(&mut abc, "fixed");

        let init = add_method(&mut abc, vec![0x47], vec![]);
        let cinit = add_method(&mut abc, vec![0x47], vec![]);
        let iinit = add_method(&mut abc, vec![0x47], vec![]);
        let left_run = add_method(&mut abc, vec![0x47], vec![]);
        let run = add_method(&mut abc, vec![0x47], vec![]);

        let mut root = instance(root_mn, iinit);
        root.traits = vec![slot_trait(root_field)];
        let mut left = instance(left_mn, iinit);
        left.super_name = root_mn;
        left.traits = vec![slot_trait(left_field), method_trait(4, left_run)];
        let mut right = instance(right_mn, iinit);
        right.super_name = root_mn;
        let fixed = crate::abc::Trait {
            name: fixed_name,
            attrs: 0,
            data: crate::abc::TraitData::Slot {
                slot_id: 2,
                type_name: 0,
                value: None,
            },
            metadata: Vec::new(),
        };
        // Right declares explicit slot 2, so its automatic field must skip 2 and take 3 even
        // though Left (an earlier sibling subtree) already consumed slot 2 in the DFS walk.
        right.traits = vec![fixed, slot_trait(right_field), method_trait(3, run)];

        abc.instances.extend([root, left, right]);
        abc.classes.extend([
            Class { cinit, traits: vec![] },
            Class { cinit, traits: vec![] },
            Class { cinit, traits: vec![] },
        ]);
        abc.scripts.push(Script { init, traits: vec![] });

        let resolver = resolver(&abc);
        // Left: root slot 1, own auto slot 2.
        assert!(resolver
            .resolve_slot(SlotSource::This, 2, left_run, &HashMap::new())
            .is_some_and(|(_, n)| n.contains("left_field")));
        // Right: root slot 1, explicit slot 2, own auto slot 3.
        assert!(resolver
            .resolve_slot(SlotSource::This, 2, run, &HashMap::new())
            .is_some_and(|(_, n)| n.contains("fixed")));
        assert!(resolver
            .resolve_slot(SlotSource::This, 3, run, &HashMap::new())
            .is_some_and(|(_, n)| n.contains("right_field")));
        assert_eq!(
            resolver.effective_instance_slots(1),
            Some(&[Some(2), None][..])
        );
        assert_eq!(
            resolver.effective_instance_slots(2),
            Some(&[Some(2), Some(3), None][..])
        );
    }

    #[test]
    fn unresolved_parent_relation_poisons_cycle_and_local_parent_references() {
        // A reference whose parent is itself, and a two-class cycle, both resolve to conflict.
        use crate::abc::{Class, Script};

        for self_loop in [true, false] {
            let mut abc = named_abc();
            let init = add_method(&mut abc, vec![0x47], vec![]);
            let cinit = add_method(&mut abc, vec![0x47], vec![]);
            let iinit = add_method(&mut abc, vec![0x47], vec![]);
            let mut first = instance(1, iinit);
            first.super_name = if self_loop { 1 } else { 2 };
            let mut second = instance(2, iinit);
            second.super_name = 1;
            if self_loop {
                abc.instances.push(first);
            } else {
                abc.instances.extend([first, second]);
            }
            let class_count = abc.instances.len();
            for _ in 0..class_count {
                abc.classes.push(Class { cinit, traits: vec![] });
            }
            abc.scripts.push(Script { init, traits: vec![] });
            let resolver = resolver(&abc);
            for ci in 0..class_count {
                assert!(resolver.has_instance_slot_conflict(ci));
                assert!(!resolver.instance_slots_foldable(ci));
                assert!(!resolver.disp_resolvable(5, Some((ci, false))));
            }
        }
    }

    #[test]
    fn out_of_bounds_classes_never_become_foldable_or_resolvable() {
        let abc = named_abc();
        let resolver = resolver(&abc);
        assert!(!resolver.instance_slots_foldable(9));
        assert!(!resolver.disp_resolvable(5, Some((9, false))));
        assert!(!resolver.disp_resolvable(5, Some((9, true))));
        assert!(resolver.effective_instance_slots(9).is_none());
        assert!(!resolver.has_instance_slot_conflict(9));
    }

    #[test]
    fn external_superclass_chain_stays_unresolved_and_unfoldable() {
        use crate::abc::{Class, Script};

        let mut abc = named_abc();
        let ext_mn = add_class_multiname(&mut abc, "ExternalBase");
        let child_mn = add_class_multiname(&mut abc, "Child");
        let grandchild_mn = add_class_multiname(&mut abc, "GrandChild");
        let other_mn = add_class_multiname(&mut abc, "Other");
        let init = add_method(&mut abc, vec![0x47], vec![]);
        let cinit = add_method(&mut abc, vec![0x47], vec![]);
        let iinit = add_method(&mut abc, vec![0x47], vec![]);
        let ext_run = add_method(&mut abc, vec![0x47], vec![]);
        // A `this.getslot 1` in Child is unresolved across the external base and unfolds the
        // child/grandchild hierarchy without touching the unrelated class.
        let child_run = add_method(&mut abc, vec![0xd0, 0x6c, 1, 0x48], vec![]);
        let grandchild_run = add_method(&mut abc, vec![0x47], vec![]);
        let other_run = add_method(&mut abc, vec![0x47], vec![]);

        // ExternalBase is absent from the ABC; Child inherits from it and GrandChild from Child.
        let mut child = instance(child_mn, iinit);
        child.super_name = ext_mn;
        child.traits = vec![
            slot_trait(2),
            disp_trait(1, 5, ext_run),
            method_trait(4, child_run),
        ];
        let mut grandchild = instance(grandchild_mn, iinit);
        grandchild.super_name = child_mn;
        grandchild.traits = vec![
            slot_trait(3),
            disp_trait(2, 6, grandchild_run),
            method_trait(5, grandchild_run),
        ];
        let mut other = instance(other_mn, iinit);
        other.traits = vec![
            slot_trait(2),
            disp_trait(1, 5, other_run),
            method_trait(4, other_run),
        ];
        abc.instances.extend([child, grandchild, other]);
        abc.classes.extend([
            Class { cinit, traits: vec![] },
            Class { cinit, traits: vec![] },
            Class { cinit, traits: vec![] },
        ]);
        abc.scripts.push(Script {
            init,
            traits: vec![
                class_trait(child_mn, 0),
                class_trait(grandchild_mn, 1),
                class_trait(other_mn, 2),
            ],
        });

        let resolver = resolver(&abc);
        for ci in 0..2 {
            assert!(resolver.effective_instance_slots(ci).is_none());
            assert!(!resolver.has_instance_slot_conflict(ci));
            assert!(!resolver.instance_slots_foldable(ci));
        }
        // Slot ids inherited from beyond the ABC stay unresolvable even though the local
        // instance dispatch entries are still proven from declaration order.
        assert!(resolver
            .resolve_slot(SlotSource::This, 1, child_run, &HashMap::new())
            .is_none());
        assert!(resolver.disp_resolvable(5, Some((0, false))));
        assert!(resolver.disp_resolvable(5, Some((1, false))));
        assert!(!resolver.disp_resolvable(6, Some((0, false))));
        assert!(resolver.disp_resolvable(6, Some((1, false))));
        // The unrelated hierarchy is untouched.
        assert!(resolver.instance_slots_foldable(2));
        assert!(resolver.disp_resolvable(5, Some((2, false))));
        assert_eq!(
            resolver.effective_instance_slots(2),
            Some(&[Some(1), None, None][..])
        );
    }

    #[test]
    fn explicit_parent_slot_conflict_propagates_to_descendants_only() {
        use crate::abc::{Class, Script};

        let mut abc = named_abc();
        let base_mn = add_class_multiname(&mut abc, "Base");
        let sub_mn = add_class_multiname(&mut abc, "Sub");
        let other_mn = add_class_multiname(&mut abc, "Other");
        let field = add_class_multiname(&mut abc, "field");
        let init = add_method(&mut abc, vec![0x47], vec![]);
        let cinit = add_method(&mut abc, vec![0x47], vec![]);
        let iinit = add_method(&mut abc, vec![0x47], vec![]);

        let mut base = instance(base_mn, iinit);
        base.traits = vec![fixed_slot_trait(field, 2), fixed_slot_trait(1, 2)];
        let mut sub = instance(sub_mn, iinit);
        sub.super_name = base_mn;
        sub.traits = vec![slot_trait(1)];
        let mut other = instance(other_mn, iinit);
        other.traits = vec![slot_trait(1)];
        abc.instances.extend([base, sub, other]);
        abc.classes.extend([
            Class { cinit, traits: vec![] },
            Class { cinit, traits: vec![] },
            Class { cinit, traits: vec![] },
        ]);
        abc.scripts.push(Script {
            init,
            traits: vec![
                class_trait(base_mn, 0),
                class_trait(sub_mn, 1),
                class_trait(other_mn, 2),
            ],
        });

        let resolver = resolver(&abc);
        assert!(resolver.has_instance_slot_conflict(0));
        assert!(resolver.has_instance_slot_conflict(1));
        assert!(!resolver.instance_slots_foldable(0));
        assert!(!resolver.instance_slots_foldable(1));
        assert!(resolver.effective_instance_slots(1).is_none());
        assert!(!resolver.has_instance_slot_conflict(2));
        assert!(resolver.instance_slots_foldable(2));
        assert!(resolver.effective_instance_slots(2).is_some());
    }

    #[test]
    fn static_dispatch_unproven_ref_invalidates_only_its_class_dispatch_table() {
        use crate::abc::{Class, Script};

        let mut abc = named_abc();
        let owner_mn = add_class_multiname(&mut abc, "Owner");
        let other_mn = add_class_multiname(&mut abc, "Other");
        let m_a = add_method(&mut abc, vec![0x47], vec![]);
        let m_b = add_method(&mut abc, vec![0x47], vec![]);
        // static_caller: getlocal0; callmethod 9, 0 -> unresolved static dispatch id 9.
        let static_caller = add_method(&mut abc, vec![0xd0, 0x43, 9, 0, 0x48], vec![]);
        let init = add_method(&mut abc, vec![0x47], vec![]);
        let cinit_owner = add_method(&mut abc, vec![0x47], vec![]);
        let cinit_other = add_method(&mut abc, vec![0x47], vec![]);
        let iinit_owner = add_method(&mut abc, vec![0x47], vec![]);
        let iinit_other = add_method(&mut abc, vec![0x47], vec![]);

        let mut owner = instance(owner_mn, iinit_owner);
        owner.traits = vec![slot_trait(1), disp_trait(2, 5, m_a)];
        let mut other = instance(other_mn, iinit_other);
        other.traits = vec![slot_trait(1), disp_trait(2, 5, m_b)];
        abc.instances.extend([owner, other]);
        abc.classes.extend([
            Class {
                cinit: cinit_owner,
                traits: vec![disp_trait(1, 5, m_a), method_trait(3, static_caller)],
            },
            Class {
                cinit: cinit_other,
                traits: vec![disp_trait(1, 5, m_b)],
            },
        ]);
        abc.scripts.push(Script {
            init,
            traits: vec![class_trait(owner_mn, 0), class_trait(other_mn, 1)],
        });

        let resolver = resolver(&abc);
        assert!(!resolver.disp_resolvable(5, Some((0, true))));
        assert!(resolver.disp_resolvable(5, Some((1, true))));
        // Instance dispatch layouts and instance slot folds are unaffected by a static ref.
        assert!(resolver.disp_resolvable(5, Some((0, false))));
        assert!(resolver.disp_resolvable(5, Some((1, false))));
        assert!(resolver.instance_slots_foldable(0));
        assert!(resolver.instance_slots_foldable(1));
    }

    #[test]
    fn getter_setter_disp_identity_includes_trait_kind_and_does_not_fold_swaps() {
        use crate::abc::{Class, Script, Trait, TraitData};

        let make = |get_disp: usize, set_disp: usize, call_disp: usize| {
            let mut abc = named_abc();
            let init = add_method(&mut abc, vec![0x47], vec![]);
            let cinit = add_method(&mut abc, vec![0x47], vec![]);
            let iinit = add_method(&mut abc, vec![0x47], vec![]);
            let m_get = add_method(&mut abc, vec![0x47], vec![]);
            let m_set = add_method(&mut abc, vec![0x47], vec![]);
            let caller = add_method(
                &mut abc,
                vec![0xd0, 0x43, call_disp as u8, 0, 0x48],
                vec![],
            );
            let mut inst = instance(1, iinit);
            inst.traits = vec![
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
            ];
            abc.instances.push(inst);
            abc.classes.push(Class { cinit, traits: vec![] });
            abc.scripts.push(Script {
                init,
                traits: vec![class_trait(1, 0)],
            });
            (abc, caller)
        };

        let (old_abc, old_caller) = make(5, 6, 5);
        let old_res = resolver(&old_abc);
        let getter = old_res
            .resolve_disp(SlotSource::This, 5, old_caller)
            .expect("getter identity")
            .1
            .clone();
        let setter = old_res
            .resolve_disp(SlotSource::This, 6, old_caller)
            .expect("setter identity")
            .1
            .clone();
        assert!(getter.contains("getter"), "{getter}");
        assert!(setter.contains("setter"), "{setter}");
        assert_ne!(getter, setter);

        // Swapping getter/setter disp ids changes what callmethod 5 resolves to.
        let (swap_abc, swap_caller) = make(6, 5, 5);
        let swap_res = resolver(&swap_abc);
        let swapped = swap_res
            .resolve_disp(SlotSource::This, 5, swap_caller)
            .expect("swapped identity")
            .1
            .clone();
        assert!(swapped.contains("setter"), "{swapped}");
        assert_ne!(getter, swapped);
    }
}
