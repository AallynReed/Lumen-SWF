//! Owned source projections of the decompiler's method and action-block ASTs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;
use std::panic::{catch_unwind, AssertUnwindSafe};

use rustc_hash::FxHashMap;

use crate::abc::decomp::ctx::{Config, Ctx, LocalData};
use crate::abc::decomp::inspection::{BodyState, ClosureState, Owner};
use crate::abc::decomp::item::{self, AVal, It, K};
use crate::abc::decomp::method::{self, ClosureRecord, Converted, MethodReq};
use crate::abc::decomp::script::{DeclarationInitializer, PackAst, ProbeIdents};
use crate::abc::decomp::{print, writer::Writer};
use crate::diff::names::private_file_namespaces;
use crate::abc::{method_flags, ns_kind, Abc, Multiname};
use crate::action::decomp::uninit::Uninitialized;
use crate::action::scripts::{Kind, Source};
use crate::action::ActionList;

use super::lex::{Cursor, Token};
use super::DiffOptions;

pub(super) struct AstBody {
    pub state: BodyState,
    pub lines: Vec<String>,
    pub normalized: Vec<String>,
    /// Comparison view matching `normalized`, except every generated register alias carries a
    /// `\u{2}` prefix (`\u{2}local<N>`) so a real user identifier named `local0` on one side can
    /// never collide with a generated register on the other side.
    pub compare: Vec<String>,
    /// Implicitly shadowed local/parameter names (unnamed `param<N>`, `arguments`, `rest`, or a
    /// debug-named rest register) that must not be stripped by implicit-`this` folding.
    pub implicit_shadowed: BTreeSet<String>,
}

pub(super) fn as3_bodies(ast: PackAst<'_>, targets: Option<&[Owner]>) -> Vec<(Owner, AstBody)> {
    let declarations: Vec<_> = ast.declaration_initializers().collect();
    let all_closures = ast.closures();
    let mut closures = BTreeMap::new();
    for (closure, state) in ast.closure_states() {
        let degraded = match state {
            ClosureState::Ok => continue,
            ClosureState::PrintPanic => BodyState::PrintPanic,
            ClosureState::DecoderRecovered => BodyState::DecoderRecovered,
            ClosureState::CfgFallbackEmpty => BodyState::CfgFallbackEmpty,
            ClosureState::Failed { timeout } => BodyState::Failed { timeout },
        };
        let current = closures
            .entry((closure.root_occurrence, closure.root))
            .or_insert(degraded);
        if degraded == BodyState::PrintPanic {
            *current = degraded;
        }
    }
    let ctx_opt = ast.ctx();
    let mut private_names_cache: Option<HashMap<String, String>> = None;
    ast.body_states()
        .filter(|(instance, _)| targets.is_none_or(|t| t.contains(&instance.owner)))
        .map(|(instance, state)| {
            let owner = &instance.owner;
            let mut req = MethodReq::new(instance.method);
            let (script, class, is_static, initializer) = match owner {
                Owner::Script { script } => (*script, -1, false, true),
                Owner::ClassInit { script, class } => (*script, *class as i32, true, true),
                Owner::InstanceInit { script, class } => (*script, *class as i32, false, true),
                Owner::Trait(t) => (t.script, t.class, t.is_static, false),
                Owner::Partial { script, class, .. } => (*script, *class, false, false),
            };
            req.script_index = script as i32;
            req.class_index = class;
            req.is_static = is_static;
            let mut extracted: Vec<_> = declarations
                .iter()
                .filter(|d| {
                    initializer
                        && d.method == instance.method
                        && (d.script, d.class, d.is_static) == (script, class, is_static)
                })
                .collect();
            let private_names = if extracted.is_empty() {
                None
            } else {
                ctx_opt.map(|ctx| {
                    &*private_names_cache
                        .get_or_insert_with(|| private_file_namespaces(ctx.abc))
                })
            };
            // Preserve the original execution/extraction order (`extraction`) so swapping two
            // side-effecting initializer assignments remains a semantic AST difference; use the
            // canonical qualified name only as a deterministic tie-breaker.
            extracted.sort_by(|a, b| {
                let ka = match (ctx_opt, private_names) {
                    (Some(ctx), Some(names)) => decl_qualified_key(ctx.abc, names, a),
                    _ => a.name.raw(),
                };
                let kb = match (ctx_opt, private_names) {
                    (Some(ctx), Some(names)) => decl_qualified_key(ctx.abc, names, b),
                    _ => b.name.raw(),
                };
                (a.extraction, a.is_static, ka).cmp(&(b.extraction, b.is_static, kb))
            });
            let state = if state == BodyState::Ok {
                closures
                    .get(&(Some(instance.id), instance.method))
                    .or_else(|| closures.get(&(None, instance.method)))
                    .copied()
                    .unwrap_or(state)
            } else {
                state
            };
            let body = match (ctx_opt, instance.ok()) {
                (Some(ctx), Some(conv)) if state == BodyState::Ok => {
                    let instance_closures: Vec<&ClosureRecord> = all_closures
                        .iter()
                        .filter(|c| {
                            c.root_occurrence == Some(instance.id)
                                || (c.root_occurrence.is_none() && c.root == instance.method)
                        })
                        .collect();
                    project_as3(
                        ctx,
                        &req,
                        conv,
                        &extracted,
                        &instance_closures,
                        private_names,
                        state,
                    )
                }
                _ => unavailable(state),
            };
            (owner.clone(), body)
        })
        .collect()
}

fn decl_qualified_key(
    abc: &Abc,
    private_names: &HashMap<String, String>,
    d: &DeclarationInitializer<'_>,
) -> String {
    if let Owner::Trait(t) = d.owner {
        let trait_opt = if t.class >= 0 {
            let ci = t.class as usize;
            if t.is_static {
                abc.classes.get(ci).and_then(|c| c.traits.get(t.ordinal))
            } else {
                abc.instances.get(ci).and_then(|i| i.traits.get(t.ordinal))
            }
        } else {
            abc.scripts
                .get(t.script)
                .and_then(|s| s.traits.get(t.ordinal))
        };
        if let Some(tr) = trait_opt {
            return canonical_multiname_key(abc, private_names, tr.name);
        }
    }
    canonicalize_dotted_str(&d.name.raw(), private_names)
}

fn canonical_multiname_key(
    abc: &Abc,
    private_names: &HashMap<String, String>,
    mn: usize,
) -> String {
    if let Some(Multiname::QName { ns, name, .. }) = abc.constants.multinames.get(mn) {
        if let Some(ns_rec) = abc.constants.namespaces.get(*ns) {
            if ns_rec.kind == ns_kind::PRIVATE {
                let raw = abc.str(ns_rec.name);
                let s = private_names
                    .get(raw)
                    .cloned()
                    .unwrap_or_else(|| raw.to_owned());
                return format!("PrivateNamespace({s})::{}", abc.str(*name));
            }
        }
    }
    super::names::multiname_pcode(abc, mn)
}

fn canonicalize_dotted_str(s: &str, private_names: &HashMap<String, String>) -> String {
    if let Some((head, tail)) = s.rsplit_once('.') {
        if let Some(c) = private_names.get(head) {
            return format!("{c}.{tail}");
        }
    }
    s.to_owned()
}

pub(super) fn unavailable_placeholder(state: BodyState) -> &'static str {
    match state {
        BodyState::PrintPanic => "// ActionScript printing failed",
        BodyState::Failed { timeout: true } => "// ActionScript unavailable (timeout)",
        BodyState::Failed { timeout: false }
        | BodyState::CfgFallbackEmpty
        | BodyState::DecoderRecovered
        | BodyState::InFlight
        | BodyState::Ok => "// ActionScript unavailable",
    }
}

fn unavailable(state: BodyState) -> AstBody {
    let lines = if state == BodyState::Ok {
        Vec::new()
    } else {
        vec![unavailable_placeholder(state).into()]
    };
    AstBody {
        state,
        compare: lines.clone(),
        normalized: lines.clone(),
        lines,
        implicit_shadowed: BTreeSet::new(),
    }
}

fn project_as3(
    ctx: &Ctx<'_>,
    req: &MethodReq<'_>,
    conv: &Converted,
    extracted: &[&DeclarationInitializer<'_>],
    instance_closures: &[&ClosureRecord],
    private_names: Option<&HashMap<String, String>>,
    state: BodyState,
) -> AstBody {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let (lines, names) = {
            let _pool = ProbeIdents::new(&ctx.ids);
            let lines = print_body(ctx, req, conv, extracted, private_names);
            (lines, ctx.ids.renamed())
        };
        if state != BodyState::Ok {
            return unavailable(state);
        }
        let closure_projection =
            project_closures(ctx, req.method, instance_closures, extracted, conv);
        let implicit_shadowed = as3_implicit_shadowed(ctx, req, conv, &closure_projection);
        let (canonical_regs, reg_markers) =
            as3_registers_with_markers(ctx, req.method, conv, extracted);
        let canonical = Converted {
            items: conv.items.clone(),
            local_reg_names: canonical_regs,
        };
        let _pool = ProbeIdents::new(&ctx.ids);
        // The printer sees unique markers for allocated Embed identifiers. Replacing each marker
        // with the escaped raw ABC name keeps the output independent of pack print order while
        // preserving each identifier's semantic identity (swapping two distinct Embed names stays
        // a real difference).
        let embed_entries: Vec<(String, String, String)> = names
            .into_iter()
            .enumerate()
            .map(|(n, (raw_name, _))| {
                let marker = format!("__lumen_diff_ident_{n}__");
                let semantic = format!(
                    "\u{a7}{}\u{a7}",
                    crate::abc::decomp::names::escape_oidentifier(&raw_name)
                );
                (raw_name, marker, semantic)
            })
            .collect();
        let restore_pairs: Vec<_> = embed_entries
            .iter()
            .map(|(raw, marker, _)| (raw.clone(), marker.clone()))
            .collect();
        ctx.ids.restore(restore_pairs);
        let normalized = {
            let _rec_guard = method::canonical_recursive_refs();
            print_body(ctx, req, &canonical, extracted, private_names)
        };
        let closure_maps = closure_projection.reg_maps;
        let embed_map: HashMap<String, String> = embed_entries
            .into_iter()
            .map(|(_, marker, semantic)| (marker, semantic))
            .collect();
        if embed_map.is_empty()
            && reg_markers.is_empty()
            && closure_maps.iter().all(HashMap::is_empty)
        {
            return AstBody {
                state,
                compare: normalized.clone(),
                lines,
                normalized,
                implicit_shadowed,
            };
        }
        let compare = rewrite_identifiers_scoped(
            normalized,
            false,
            &closure_maps,
            |word, scope_map| {
                if let Some(semantic) = embed_map.get(word) {
                    return Some(semantic.clone());
                }
                if let Some(tagged) = reg_markers.get(word) {
                    return Some(tagged.clone());
                }
                scope_map
                    .and_then(|m| m.get(word))
                    .map(|mapped| format!("\u{2}{mapped}"))
            },
        );
        let normalized = compare.iter().map(|line| line.replace('\u{2}', "")).collect();
        AstBody {
            state,
            lines,
            normalized,
            compare,
            implicit_shadowed,
        }
    }));
    result.unwrap_or_else(|_| unavailable(BodyState::PrintPanic))
}

struct ClosureProjection {
    reg_maps: Vec<HashMap<String, String>>,
    /// Method converted for each printed function literal slot, in `Token::FunctionBody`
    /// order. `None` only for a bodyless closure placeholder with no recorded method.
    methods: Vec<Option<usize>>,
    /// Implicitly shadowed names implied by each closure method's flags, aligned 1-to-1 with
    /// `methods` (scope ids start at 1 for the first nested function literal).
    flags_shadowed: Vec<BTreeSet<String>>,
}

impl ClosureProjection {
    fn push(
        &mut self,
        map: HashMap<String, String>,
        method: Option<usize>,
        names: BTreeSet<String>,
    ) {
        self.reg_maps.push(map);
        self.methods.push(method);
        self.flags_shadowed.push(names);
    }
}

/// Names a method's own flags implicitly bind inside its body: `arguments` for
/// NEED_ARGUMENTS, `rest` (and a debug-named rest register) for NEED_REST.
fn flags_implicit_names(
    ctx: &Ctx<'_>,
    method: usize,
    local_reg_names: Option<&HashMap<i32, String>>,
) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let Some(mi) = ctx.abc.methods.get(method) else {
        return names;
    };
    let mut pos = mi.param_types.len() as i32 + 1;
    if mi.flags & method_flags::NEED_ARGUMENTS != 0 {
        names.insert("arguments".into());
        pos += 1;
    }
    if mi.flags & method_flags::NEED_REST != 0 {
        names.insert("rest".into());
        if let Some(name) = local_reg_names.and_then(|names| names.get(&pos)) {
            if !name.is_empty() {
                names.insert(ctx.ids.print(name));
            }
        }
    }
    names
}

#[cfg(test)]
fn build_closure_reg_maps(
    ctx: &Ctx<'_>,
    root_method: usize,
    records: &[&ClosureRecord],
    extracted: &[&DeclarationInitializer<'_>],
    conv: &Converted,
) -> Vec<HashMap<String, String>> {
    project_closures(ctx, root_method, records, extracted, conv).reg_maps
}

fn project_closures(
    ctx: &Ctx<'_>,
    root_method: usize,
    records: &[&ClosureRecord],
    extracted: &[&DeclarationInitializer<'_>],
    conv: &Converted,
) -> ClosureProjection {
    if records.is_empty() {
        return ClosureProjection {
            reg_maps: Vec::new(),
            methods: Vec::new(),
            flags_shadowed: Vec::new(),
        };
    }
    let id_set: HashSet<usize> = records.iter().map(|r| r.id).collect();
    let mut children: FxHashMap<Option<usize>, Vec<usize>> = FxHashMap::default();
    for (idx, r) in records.iter().enumerate() {
        let parent = r.parent.filter(|pid| id_set.contains(pid));
        children.entry(parent).or_default().push(idx);
    }

    enum ClosureSlot {
        Record(usize),
        Bodyless(usize),
    }

    fn emit_record(
        idx: usize,
        children: &FxHashMap<Option<usize>, Vec<usize>>,
        records: &[&ClosureRecord],
        seen_methods: &HashSet<usize>,
        emitted: &mut HashSet<usize>,
        out: &mut ClosureProjection,
        ctx: &Ctx<'_>,
    ) {
        let r = records[idx];
        if !emitted.insert(r.id) {
            return;
        }
        match &r.result {
            Ok(child_conv) => {
                let names = flags_implicit_names(ctx, r.method, Some(&child_conv.local_reg_names));
                out.push(closure_reg_name_map(ctx, r.method, child_conv), Some(r.method), names);
                let mut child_seen = seen_methods.clone();
                child_seen.insert(r.method);
                let child_roots: Vec<It> = child_conv.items.borrow().clone();
                emit_scope(
                    Some(r.id),
                    child_roots.iter(),
                    &child_seen,
                    children,
                    records,
                    emitted,
                    out,
                    ctx,
                );
            }
            Err(_) => {
                let names = flags_implicit_names(ctx, r.method, None);
                out.push(HashMap::default(), Some(r.method), names);
                if let Some(list) = children.get(&Some(r.id)) {
                    for &child_idx in list {
                        emit_record(child_idx, children, records, seen_methods, emitted, out, ctx);
                    }
                }
            }
        }
    }

    /// Walks one printed scope in final print order so every `Token::FunctionBody` matches a
    /// `closure_maps` slot 1-to-1: normal closures emit their register map and recurse into their
    /// body, non-recursive bodyless `NewFunction`s (`ctx.abc.body(method).is_none()`) emit an
    /// empty placeholder map (matching `function(...):* { }` from `print_new_function`), and
    /// recursive references emit neither a body nor a map.
    #[allow(clippy::too_many_arguments)]
    fn emit_scope<'a>(
        parent: Option<usize>,
        roots: impl IntoIterator<Item = &'a It>,
        seen_methods: &HashSet<usize>,
        children: &FxHashMap<Option<usize>, Vec<usize>>,
        records: &[&ClosureRecord],
        emitted: &mut HashSet<usize>,
        out: &mut ClosureProjection,
        ctx: &Ctx<'_>,
    ) {
        let mut occurrence_order: FxHashMap<(usize, usize), Vec<usize>> = FxHashMap::default();
        if let Some(list) = children.get(&parent) {
            for &idx in list.iter().rev() {
                let record = records[idx];
                if let Some(node) = &record.node {
                    occurrence_order
                        .entry((std::rc::Rc::as_ptr(node) as usize, record.method))
                        .or_default()
                        .push(idx);
                }
            }
        }
        let mut slots = Vec::new();
        let mut visit = |node: &It| {
            let K::NewFunction { method, .. } = &node.borrow().k else {
                return;
            };
            if seen_methods.contains(method) {
                return;
            }
            let key = (std::rc::Rc::as_ptr(node) as usize, *method);
            if let Some(candidates) = occurrence_order.get_mut(&key) {
                if let Some(idx) = candidates.pop() {
                    slots.push(ClosureSlot::Record(idx));
                    return;
                }
            }
            if ctx.abc.body(*method).is_none() {
                slots.push(ClosureSlot::Bodyless(*method));
            }
        };
        for root in roots {
            // Sharing a node between extracted declarations must not erase a second printed
            // occurrence: `walk_as3`'s visited set is intentionally reset for each root here.
            walk_as3(std::iter::once(root), &mut visit);
        }
        for slot in slots {
            match slot {
                ClosureSlot::Record(idx) => {
                    emit_record(idx, children, records, seen_methods, emitted, out, ctx);
                }
                ClosureSlot::Bodyless(method) => {
                    let names = flags_implicit_names(ctx, method, None);
                    out.push(HashMap::default(), Some(method), names);
                }
            }
        }
        // Records without positional evidence (or omitted by a fallback printer) retain their
        // original order rather than being discarded.
        if let Some(list) = children.get(&parent) {
            for &idx in list {
                emit_record(idx, children, records, seen_methods, emitted, out, ctx);
            }
        }
    }

    let mut preorder = ClosureProjection {
        reg_maps: Vec::with_capacity(records.len()),
        methods: Vec::with_capacity(records.len()),
        flags_shadowed: Vec::with_capacity(records.len()),
    };
    let mut emitted = HashSet::new();
    let mut root_seen = HashSet::new();
    root_seen.insert(root_method);
    let items = conv.items.borrow();
    emit_scope(
        None,
        extracted
            .iter()
            .map(|declaration| declaration.value)
            .chain(items.iter()),
        &root_seen,
        &children,
        records,
        &mut emitted,
        &mut preorder,
        ctx,
    );
    preorder
}

/// Reserves the plain name a multiname prints as when its receiver is implicit. An empty name
/// (index 0 or an unresolvable record) reserves nothing; the loop bounds a malformed `TypeName`
/// cycle.
fn reserve_multiname(ctx: &Ctx<'_>, mn: usize, used: &mut HashSet<String>) {
    let mut index = mn;
    for _ in 0..8 {
        let Some(multiname) = ctx.abc.constants.multinames.get(index) else {
            return;
        };
        match multiname {
            Multiname::QName { name, .. }
            | Multiname::RtqName { name, .. }
            | Multiname::Multiname { name, .. } => {
                if let Some(raw) = ctx.abc.constants.string(*name) {
                    if !raw.is_empty() {
                        used.insert(ctx.ids.print(raw));
                    }
                }
                return;
            }
            Multiname::TypeName { name, .. } => index = *name,
            Multiname::RtqNameL { .. } | Multiname::MultinameL { .. } => return,
        }
    }
}

/// Reserves every name a printed AS3 body spells as a bare identifier: exception bindings,
/// `getlex`/`finddef` targets, declared slots, and implicit-receiver properties. Only the
/// implicit-receiver shape prints bare; a property on an explicit receiver prints `obj.name`,
/// so reserving it would shift the `localN` ordinals.
///
/// `ABCObject.formatProperty` treats an object as an implicit receiver when it is a
/// `FindProperty` (possibly behind a non-compilable wrapper inside a `LocalReg.computed`), and
/// then appends the property multiname with no receiver at all. `CallProperty`,
/// `ConstructProp`, `DeleteProperty`, `InitProperty`, `SetProperty`, and `GetProperty` all
/// funnel through it, so they reserve alike.
fn is_implicit_as3_receiver(obj: &It) -> bool {
    if matches!(
        crate::abc::decomp::props::through_duplicate(obj).borrow().k,
        K::FindProperty { .. }
    ) {
        return true;
    }
    if let K::LocalReg {
        computed: Some(computed),
        ..
    } = &obj.borrow().k
    {
        return matches!(
            crate::abc::decomp::props::through_not_compilable(computed)
                .borrow()
                .k,
            K::FindProperty { .. }
        );
    }
    false
}

fn collect_as3_scope_used_names<'a>(
    ctx: &Ctx<'_>,
    method: usize,
    roots: impl IntoIterator<Item = &'a It>,
    used: &mut HashSet<String>,
) {
    if let Some(body) = ctx.abc.body(method) {
        for exception in &body.exceptions {
            if exception.var_name != 0 {
                reserve_multiname(ctx, exception.var_name, used);
            }
        }
    }
    walk_as3(roots, &mut |node| {
        let b = node.borrow();
        match &b.k {
            K::GetLex { mn, .. } | K::FindDef { mn } => reserve_multiname(ctx, *mn, used),
            K::GetSlot {
                slot_name: Some(mn),
                ..
            }
            | K::SetSlot {
                slot_name: Some(mn),
                ..
            } => reserve_multiname(ctx, *mn, used),
            K::FindProperty { prop } => {
                if let K::FullMultiname { mn, .. } = &prop.borrow().k {
                    reserve_multiname(ctx, *mn, used);
                }
            }
            K::GetProperty { obj, prop, .. }
            | K::SetProperty { obj, prop, .. }
            | K::InitProperty { obj, prop, .. }
            | K::DeleteProperty { obj, prop, .. }
            | K::ConstructProp { obj, prop, .. }
            | K::CallProperty {
                receiver: obj,
                prop,
                ..
            } if is_implicit_as3_receiver(obj) => {
                if let K::FullMultiname { mn, .. } = &prop.borrow().k {
                    reserve_multiname(ctx, *mn, used);
                }
            }
            _ => {}
        }
    });
}

fn canonical_local_names(
    ctx: &Ctx<'_>,
    method: usize,
    mi: &crate::abc::MethodInfo,
    names: &HashMap<i32, String>,
    roots: &[It],
) -> impl FnMut() -> String {
    let mut used: HashSet<String> = names.values().map(|name| ctx.ids.print(name)).collect();
    for &index in &mi.param_names {
        used.insert(ctx.ids.print(ctx.abc.str(index)));
    }
    // Lexical, slot, and catch bindings print bare as well, so a generated `localN` must not
    // reuse one: `getlocal2` and `getlex local1` would otherwise normalize to the same text.
    collect_as3_scope_used_names(ctx, method, roots.iter(), &mut used);
    let mut ordinal = 0;
    move || loop {
        let name = format!("local{ordinal}");
        ordinal += 1;
        if used.insert(name.clone()) {
            return name;
        }
    }
}

fn closure_reg_name_map(ctx: &Ctx<'_>, method: usize, conv: &Converted) -> HashMap<String, String> {
    let mut map = HashMap::default();
    let Some(mi) = ctx.abc.methods.get(method) else {
        return map;
    };
    let fixed = mi.param_types.len() as i32
        + i32::from(mi.flags & (method_flags::NEED_ARGUMENTS | method_flags::NEED_REST) != 0);
    let mut seen = BTreeSet::new();
    let roots: Vec<It> = conv.items.borrow().clone();
    let mut next_local = canonical_local_names(ctx, method, mi, &conv.local_reg_names, &roots);
    let items = conv.items.borrow();
    walk_as3(items.iter(), &mut |node| {
        let reg = match node.borrow().k {
            K::LocalReg { reg, .. }
            | K::SetLocal { reg, .. }
            | K::IncLocal { reg, .. }
            | K::DecLocal { reg, .. }
            | K::StoreNewActivation { reg }
                if reg > fixed =>
            {
                reg
            }
            _ => return,
        };
        if seen.insert(reg) {
            let canonical = next_local();
            let printed = match conv.local_reg_names.get(&reg) {
                Some(n) => ctx.ids.print(n),
                None => ctx.cfg.reg_name(reg),
            };
            if !printed.is_empty() && printed != canonical {
                map.insert(printed, canonical);
            }
        }
    });
    map
}

fn print_body(
    ctx: &Ctx<'_>,
    req: &MethodReq<'_>,
    conv: &Converted,
    extracted: &[&DeclarationInitializer<'_>],
    private_names: Option<&HashMap<String, String>>,
) -> Vec<String> {
    let mut w = Writer::new();
    if !extracted.is_empty() {
        let private_names =
            private_names.expect("declaration names require the private namespace map");
        let mut ld = LocalData::new(ctx);
        ld.local_reg_names = conv.local_reg_names.clone();
        ld.seen_methods.insert(req.method);
        ld.call_stack.clone_from(&req.call_stack);
        ld.class_index = req.class_index;
        for declaration in extracted {
            let name = canonicalize_dotted_str(&declaration.name.raw(), private_names);
            w.append(&name).append(" = ");
            print::ts(declaration.value, &mut w, &ld);
            w.append(";").new_line();
        }
    }
    method::to_source(ctx, req, conv, &HashSet::new(), req.class_index, &mut w);
    w.finish().lines().map(str::to_owned).collect()
}

fn as3_implicit_shadowed(
    ctx: &Ctx<'_>,
    req: &MethodReq<'_>,
    conv: &Converted,
    closures: &ClosureProjection,
) -> BTreeSet<String> {
    let mut shadowed = BTreeSet::new();
    let method = req.method;
    let Some(mi) = ctx.abc.methods.get(method) else {
        return shadowed;
    };
    // A dynamic property read on `this` need not resolve to the object found by a
    // lexical search (AVM2 findpropstrict/getlex). Only fold a declared receiver trait.
    let class = usize::try_from(req.class_index).ok();
    let traits = match class {
        Some(i) if req.is_static => ctx.abc.classes.get(i).map(|c| &c.traits),
        Some(i) => ctx.abc.instances.get(i).map(|c| &c.traits),
        // A global function can be called with a different receiver. Only the initializer
        // is bound to the script object.
        None => usize::try_from(req.script_index).ok()
            .and_then(|i| ctx.abc.scripts.get(i))
            .filter(|s| s.init == method)
            .map(|s| &s.traits),
    };
    // Duplicate pool records may denote the same QName. Private namespaces retain
    // their individual identities even when the URI strings happen to be equal.
    let qname = |idx: usize| {
        let pool = &ctx.abc.constants;
        let (ns, name, attr) = match pool.multinames.get(idx)? {
            Multiname::QName { ns, name, attr } => (ns, name, attr),
            Multiname::Multiname { ns_set, name, attr } => {
                let [ns] = pool.ns_sets.get(*ns_set)?.as_slice() else { return None };
                (ns, name, attr)
            }
            _ => return None,
        };
        if *ns == 0 || *name == 0 {
            return None;
        }
        let namespace = pool.namespaces.get(*ns)?;
        let private = (namespace.kind == crate::abc::ns_kind::PRIVATE).then_some(*ns);
        Some((
            namespace.kind,
            ctx.abc.str(namespace.name),
            private,
            ctx.abc.str(*name),
            *attr,
        ))
    };
    let mut declared = None;
    walk_as3(conv.items.borrow().iter(), &mut |node| {
        let mn = match &node.borrow().k {
            K::GetLex { mn, .. } => *mn,
            K::FindProperty { prop } => match &prop.borrow().k {
                K::FullMultiname { mn, .. } => *mn,
                _ => return,
            },
            _ => return,
        };
        if let Some(key) = qname(mn) {
            let members = declared.get_or_insert_with(|| {
                traits
                    .into_iter()
                    .flatten()
                    .filter_map(|t| qname(t.name))
                    .collect::<HashSet<_>>()
            });
            if members.contains(&key) {
                return;
            }
        }
        if let Some(Multiname::QName { name, .. } | Multiname::Multiname { name, .. }) =
            ctx.abc.constants.multinames.get(mn)
        {
            shadowed.insert(ctx.ids.print(ctx.abc.str(*name)));
        }
    });
    for i in 0..mi.param_types.len() {
        let named = mi
            .param_names
            .get(i)
            .copied()
            .filter(|&idx| idx != 0)
            .and_then(|idx| ctx.abc.constants.string(idx))
            .filter(|s| !s.is_empty());
        if let Some(name) = named {
            shadowed.insert(ctx.ids.print(name));
        } else if let Some(name) = conv.local_reg_names.get(&(i as i32 + 1)) {
            if !name.is_empty() {
                shadowed.insert(ctx.ids.print(name));
            } else {
                shadowed.insert(format!("param{}", i + 1));
            }
        } else {
            shadowed.insert(format!("param{}", i + 1));
        }
    }
    for name in flags_implicit_names(ctx, method, Some(&conv.local_reg_names)) {
        shadowed.insert(super::script::normalize::scoped_shadow_entry(0, &name));
    }
    // Nested function literals are scoped by their printed `FunctionBody` order: slot `i`
    // becomes scope `i + 1`. Their flags must not leak into the root method or into sibling
    // closures.
    for (index, names) in closures.flags_shadowed.iter().enumerate() {
        let scope = index + 1;
        for name in names {
            shadowed.insert(super::script::normalize::scoped_shadow_entry(scope, name));
        }
    }
    shadowed
}

fn as3_registers_with_markers(
    ctx: &Ctx<'_>,
    method: usize,
    conv: &Converted,
    extracted: &[&DeclarationInitializer<'_>],
) -> (HashMap<i32, String>, HashMap<String, String>) {
    let Some(method_info) = ctx.abc.methods.get(method) else {
        return (conv.local_reg_names.clone(), HashMap::default());
    };
    let fixed = method_info.param_types.len() as i32
        + i32::from(
            method_info.flags & (method_flags::NEED_ARGUMENTS | method_flags::NEED_REST) != 0,
        );
    let mut names = conv.local_reg_names.clone();
    let mut markers = HashMap::default();
    let mut seen = BTreeSet::new();
    let roots: Vec<It> = {
        let items = conv.items.borrow();
        extracted
            .iter()
            .map(|d| d.value.clone())
            .chain(items.iter().cloned())
            .collect()
    };
    let mut next_local = canonical_local_names(ctx, method, method_info, &names, &roots);
    let mut rename = |node: &It| match node.borrow().k {
        K::LocalReg { reg, .. }
        | K::SetLocal { reg, .. }
        | K::IncLocal { reg, .. }
        | K::DecLocal { reg, .. }
        | K::StoreNewActivation { reg }
            if reg > fixed && seen.insert(reg) =>
        {
            let canonical = next_local();
            let marker = format!("__lumen_diff_reg_{reg}__");
            markers.insert(marker.clone(), format!("\u{2}{canonical}"));
            names.insert(reg, marker);
        }
        _ => {}
    };
    let items = conv.items.borrow();
    walk_as3(
        extracted.iter().map(|d| d.value).chain(items.iter()),
        &mut rename,
    );
    (names, markers)
}

#[cfg(test)]
fn as3_registers(
    ctx: &Ctx<'_>,
    method: usize,
    conv: &Converted,
    extracted: &[&DeclarationInitializer<'_>],
) -> HashMap<i32, String> {
    let (mut names, markers) = as3_registers_with_markers(ctx, method, conv, extracted);
    for value in names.values_mut() {
        if let Some(tagged) = markers.get(value) {
            *value = tagged.trim_start_matches('\u{2}').to_owned();
        }
    }
    names
}

// AST children can be shared and can contain back references. Addresses are only used for
// visited membership. Child order determines the first appearance of a register.
fn walk_as3<'a>(roots: impl IntoIterator<Item = &'a It>, visit: &mut impl FnMut(&It)) {
    let mut pending: Vec<_> = roots.into_iter().cloned().collect();
    pending.reverse();
    let mut seen = BTreeSet::new();
    while let Some(node) = pending.pop() {
        if seen.insert(std::rc::Rc::as_ptr(&node)) {
            visit(&node);
            let mut kids = item::children(&node, false);
            match &node.borrow().k {
                K::NextName {
                    local_reg: Some(lr),
                    ..
                }
                | K::NextValue {
                    local_reg: Some(lr),
                    ..
                } => {
                    kids.push(lr.clone());
                }
                K::GetDescendants { mn, .. } => {
                    kids.push(mn.clone());
                }
                K::SetLocal { set, .. }
                | K::SetProperty { set, .. }
                | K::InitProperty { set, .. }
                | K::SetSlot { set, .. }
                | K::SetSuper { set, .. } => {
                    if let Some(compound_value) = &set.compound_value {
                        kids.push(compound_value.clone());
                    }
                }
                _ => {}
            }
            pending.extend(kids.into_iter().rev());
        }
    }
}

pub(super) fn as2_body(
    actions: &ActionList,
    source: &Source,
    uninit: &Uninitialized,
    opts: &DiffOptions,
) -> AstBody {
    let out = crate::action::decomp::actions_to_source_with_ast_cfg(
        actions,
        source.kind == Kind::DoInitAction,
        source.header.as_deref(),
        "",
        uninit,
        opts.deobfuscate,
        &|_| {},
        |items| {
            let cfg = Config::default();
            let (root_map, fn_maps) = collect_as2_scopes(items, &cfg);
            ControlFlow::Continue((root_map, fn_maps))
        },
    );
    let text = out.source.unwrap_or_default();
    let state = match &out.ast {
        Some(_)
            if text
                .lines()
                .any(|line| line.trim() == "* Error type: Exception") =>
        {
            BodyState::PrintPanic
        }
        Some(_) => BodyState::Ok,
        None => BodyState::Failed {
            timeout: text.contains("Not decompiled due to timeout"),
        },
    };
    let mut lines: Vec<_> = text.lines().map(str::to_owned).collect();
    if state != BodyState::Ok && lines.is_empty() {
        lines.push(unavailable_placeholder(state).into());
    }
    let compare = match out.ast {
        Some((root_map, fn_maps))
            if !root_map.is_empty() || fn_maps.iter().any(|m| !m.is_empty()) =>
        {
            rewrite_as2_scoped_tagged(lines.clone(), &root_map, &fn_maps)
        }
        _ => lines.clone(),
    };
    let normalized = compare.iter().map(|line| line.replace('\u{2}', "")).collect();
    AstBody {
        state,
        lines,
        normalized,
        compare,
        implicit_shadowed: BTreeSet::new(),
    }
}

/// The plain AS2 string literal an operand denotes: the only shape whose variable, member, or
/// catch name is printed as a bare identifier, so a generated `localN` must not capture it.
fn as2_direct_string(it: &It) -> Option<String> {
    match &it.borrow().k {
        K::ADirect {
            v: AVal::Str(s), ..
        } if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn collect_as2_scopes(
    items: &[It],
    cfg: &Config,
) -> (HashMap<String, String>, Vec<HashMap<String, String>>) {
    let mut root_map = HashMap::default();
    let mut fn_maps = Vec::new();
    let mut seen = BTreeSet::new();

    fn collect_scope_used_names(roots: &[It], used: &mut HashSet<String>) {
        let mut pending: Vec<It> = roots.iter().cloned().rev().collect();
        let mut visited = BTreeSet::new();
        while let Some(node) = pending.pop() {
            if !visited.insert(std::rc::Rc::as_ptr(&node)) {
                continue;
            }
            let b = node.borrow();
            if let K::AFunction(f) = &b.k {
                if !f.name.is_empty() {
                    used.insert(f.name.clone());
                }
                continue;
            }
            match &b.k {
                K::AStoreReg {
                    name: Some(name), ..
                }
                | K::ADirect {
                    v:
                        AVal::Register {
                            name: Some(name), ..
                        },
                    ..
                } if !name.is_empty() => {
                    used.insert(name.clone());
                }
                // A real variable, member, callee, or catch binding prints as a bare
                // identifier (`print.rs` shortens `_global.x`/`this.x` to `x`), so reserving
                // its spelling keeps a generated `localN` from colliding with it.
                K::AGetVar { name, .. }
                | K::ASetVar { name, .. }
                | K::ADefineLocal { name }
                | K::ACallFunction { name, .. }
                | K::ACallMethod { name, .. }
                | K::ANewObject { name, .. }
                | K::ANewMethod { name, .. }
                | K::ADelete { prop: name, .. }
                | K::AGetMember { member: name, .. }
                | K::ASetMember { member: name, .. } => {
                    if let Some(raw) = as2_direct_string(name) {
                        used.insert(raw);
                    }
                }
                K::ATry { names, .. } => {
                    for name in names.borrow().iter() {
                        if let Some(raw) = as2_direct_string(name) {
                            used.insert(raw);
                        }
                    }
                }
                _ => {}
            }
            match &b.k {
                K::AInitObject { names, values } => {
                    for (n, v) in names.borrow().iter().zip(values.borrow().iter()) {
                        pending.push(v.clone());
                        pending.push(n.clone());
                    }
                }
                // `item::children` answers `getSubs()`, which omits a `with`'s receiver and
                // block, so the names read inside it would otherwise stay unreserved. They
                // print bare, exactly like a root-level read.
                K::AWith { scope, items } => {
                    pending.extend(items.borrow().iter().rev().cloned());
                    pending.push(scope.clone());
                }
                K::ATellTarget { target, cmds } => {
                    pending.extend(cmds.borrow().iter().rev().cloned());
                    pending.push(target.clone());
                }
                _ => {
                    let mut kids = item::children(&node, false);
                    // A compound assignment's `compound_value` is not part of `getValue()`,
                    // so it needs its own visit.
                    match &b.k {
                        K::ASetVar {
                            compound_value: Some(compound_value),
                            ..
                        }
                        | K::ASetMember {
                            compound_value: Some(compound_value),
                            ..
                        }
                        | K::AStoreReg {
                            compound_value: Some(compound_value),
                            ..
                        } => kids.push(compound_value.clone()),
                        _ => {}
                    }
                    pending.extend(kids.into_iter().rev());
                }
            }
        }
    }

    fn next_local_name(used: &mut HashSet<String>, ordinal: &mut usize) -> String {
        loop {
            let name = format!("local{}", *ordinal);
            *ordinal += 1;
            if used.insert(name.clone()) {
                return name;
            }
        }
    }

    fn walk_scope(
        roots: &[It],
        cfg: &Config,
        mut used: HashSet<String>,
        mut ordinal: usize,
        map: &mut HashMap<String, String>,
        fn_maps: &mut Vec<HashMap<String, String>>,
        seen: &mut BTreeSet<*const std::cell::RefCell<item::Item>>,
    ) {
        let mut pending: Vec<It> = roots.iter().cloned().rev().collect();
        while let Some(node) = pending.pop() {
            if !seen.insert(std::rc::Rc::as_ptr(&node)) {
                continue;
            }
            let b = node.borrow();
            if let K::AFunction(f) = &b.k {
                let mut child_map = HashMap::default();
                let child_actions: Vec<It> = f.actions.borrow().clone();
                let mut child_used = HashSet::new();
                for pname in &f.params {
                    if !pname.is_empty() {
                        child_used.insert(pname.clone());
                    }
                }
                for (_, rname) in &f.reg_names {
                    if !rname.is_empty() {
                        child_used.insert(rname.clone());
                    }
                }
                collect_scope_used_names(&child_actions, &mut child_used);
                let mut child_ordinal = 0usize;
                for (p, pname) in f.params.iter().enumerate() {
                    if pname.is_empty() {
                        let reg = match &f.param_registers {
                            Some(registers) => {
                                registers.get(p).copied().unwrap_or(f.reg_start + p as i32)
                            }
                            None => f.reg_start + p as i32,
                        };
                        child_map
                            .entry(cfg.reg_name(reg))
                            .or_insert_with(|| next_local_name(&mut child_used, &mut child_ordinal));
                    }
                }
                let child_idx = fn_maps.len();
                fn_maps.push(HashMap::default());
                walk_scope(
                    &child_actions,
                    cfg,
                    child_used,
                    child_ordinal,
                    &mut child_map,
                    fn_maps,
                    seen,
                );
                fn_maps[child_idx] = child_map;
                continue;
            }
            let reg = match &b.k {
                K::AStoreReg { reg, name, .. } => Some((*reg, name)),
                K::ADirect {
                    v: AVal::Register { num, name },
                    ..
                } => Some((*num, name)),
                _ => None,
            };
            if let Some((reg, _)) =
                reg.filter(|(_, name)| name.as_deref().unwrap_or_default().is_empty())
            {
                map.entry(cfg.reg_name(reg))
                    .or_insert_with(|| next_local_name(&mut used, &mut ordinal));
            }
            match &b.k {
                K::AInitObject { names, values } => {
                    // `print.rs` prints AInitObject entries in reverse order.
                    for (n, v) in names.borrow().iter().zip(values.borrow().iter()) {
                        pending.push(v.clone());
                        pending.push(n.clone());
                    }
                }
                K::AWith { scope, items } => {
                    pending.extend(items.borrow().iter().rev().cloned());
                    pending.push(scope.clone());
                }
                K::ATellTarget { target, cmds } => {
                    pending.extend(cmds.borrow().iter().rev().cloned());
                    pending.push(target.clone());
                }
                _ => {
                    let mut kids = item::children(&node, false);
                    match &b.k {
                        K::ASetVar {
                            compound_value: Some(compound_value),
                            ..
                        }
                        | K::ASetMember {
                            compound_value: Some(compound_value),
                            ..
                        }
                        | K::AStoreReg {
                            compound_value: Some(compound_value),
                            ..
                        } => kids.push(compound_value.clone()),
                        _ => {}
                    }
                    pending.extend(kids.into_iter().rev());
                }
            }
        }
    }

    let mut root_used = HashSet::new();
    collect_scope_used_names(items, &mut root_used);
    walk_scope(
        items,
        cfg,
        root_used,
        0,
        &mut root_map,
        &mut fn_maps,
        &mut seen,
    );
    (root_map, fn_maps)
}

fn rewrite_as2_scoped_tagged(
    lines: Vec<String>,
    root_map: &HashMap<String, String>,
    fn_maps: &[HashMap<String, String>],
) -> Vec<String> {
    rewrite_identifiers_scoped(lines, true, fn_maps, |word, scope| {
        scope
            .unwrap_or(root_map)
            .get(word)
            .map(|mapped| format!("\u{2}{mapped}"))
    })
}

#[cfg(test)]
fn rewrite_as2_scoped(
    lines: Vec<String>,
    root_map: &HashMap<String, String>,
    fn_maps: &[HashMap<String, String>],
) -> Vec<String> {
    rewrite_as2_scoped_tagged(lines, root_map, fn_maps)
        .into_iter()
        .map(|line| line.replace('\u{2}', ""))
        .collect()
}

fn rewrite_identifiers_scoped(
    lines: Vec<String>,
    local_only: bool,
    closure_maps: &[HashMap<String, String>],
    mut rename: impl FnMut(&str, Option<&HashMap<String, String>>) -> Option<String>,
) -> Vec<String> {
    let mut state = crate::diff::lex::CursorState::line_start();
    let mut fn_cursor = 0usize;
    let mut scope_stack: Vec<Option<usize>> = vec![None];
    // For AS2 (`local_only`), bind the function's scope on the `function` keyword so parameter
    // headers (`function(_loc2_)`) use the same register map as the function body.
    let mut pending_fn_scope: Option<Option<usize>> = None;

    lines
        .into_iter()
        .map(|line| {
            let mut out = String::with_capacity(line.len());
            let mut cursor = Cursor::continuing_with_state(&line, std::mem::take(&mut state));
            loop {
                let previous = cursor.previous();
                let Some(token) = cursor.next() else {
                    break;
                };
                match token {
                    Token::LineComment(text)
                    | Token::BlockComment(text)
                    | Token::Quoted(text)
                    | Token::Regex(text)
                    | Token::Whitespace(text) => out.push_str(text),
                    Token::FunctionBody | Token::Open('{') => {
                        if matches!(token, Token::FunctionBody) {
                            let idx = pending_fn_scope.take().unwrap_or_else(|| {
                                let idx = (fn_cursor < closure_maps.len()).then_some(fn_cursor);
                                fn_cursor += 1;
                                idx
                            });
                            scope_stack.push(idx);
                        } else {
                            scope_stack.push(scope_stack.last().copied().flatten());
                        }
                        out.push('{');
                    }
                    Token::Close('}') => {
                        if scope_stack.len() > 1 {
                            scope_stack.pop();
                        }
                        out.push('}');
                    }
                    Token::Identifier("function") if previous != Some('.') => {
                        if local_only {
                            let idx = (fn_cursor < closure_maps.len()).then_some(fn_cursor);
                            fn_cursor += 1;
                            pending_fn_scope = Some(idx);
                        }
                        out.push_str("function")
                    }
                    Token::Identifier(word) => {
                        let mut lookahead = cursor.clone();
                        lookahead.skip_trivia();
                        let next_non_ws = lookahead.rest().chars().next();
                        let is_obj_key =
                            matches!(previous, Some('{') | Some(',')) && next_non_ws == Some(':');
                        let active_scope = if local_only
                            && cursor.function_paren_depth.is_some_and(|d| d >= 1)
                        {
                            pending_fn_scope.flatten()
                        } else {
                            scope_stack.last().copied().flatten()
                        };
                        let scope_map = active_scope.and_then(|i| closure_maps.get(i));
                        // Obfuscated identifiers can be keys or properties, but a register map
                        // may rename neither of those structural positions.
                        let property = previous == Some('.') || is_obj_key;
                        let map = if property { None } else { scope_map };
                        if !local_only || !property {
                            out.push_str(rename(word, map).as_deref().unwrap_or(word));
                        } else {
                            out.push_str(word);
                        }
                    }
                    Token::DotDotDot => out.push_str("..."),
                    Token::Symbol(';') => {
                        pending_fn_scope = None;
                        out.push(';');
                    }
                    other => out.push(other.char().expect("non-delimited token has one character")),
                }
            }
            state = cursor.state();
            out
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closure_defaults_and_marker_keys_do_not_shift_register_scopes() {
        let lines = vec![
            "function(a:Object = {value: 1})".into(),
            "{ return {__lumen_diff_ident_0__: reg, reg: obj.reg}; }".into(),
            "function() { return reg; }".into(),
        ];
        let maps =
            ["first", "second"].map(|name| HashMap::from_iter([("reg".into(), name.into())]));
        let rewritten = rewrite_identifiers_scoped(lines, false, &maps, |word, scope| {
            if word == "__lumen_diff_ident_0__" {
                return Some("ident0".into());
            }
            scope.and_then(|m| m.get(word).cloned())
        });
        assert_eq!(rewritten[1], "{ return {ident0: first, reg: obj.reg}; }");
        assert_eq!(rewritten[2], "function() { return second; }");
    }

    #[test]
    fn multiline_object_keys_and_regex_literals_preserve_scope_and_markers() {
        let lines = vec![
            "function() {".into(),
            "  var re = /reg{}/g;".into(),
            "  return { // start".into(),
            "    reg: reg, // keep key".into(),
            "    __lumen_diff_ident_0__: reg".into(),
            "  };".into(),
            "}".into(),
        ];
        let maps = [HashMap::from_iter([("reg".into(), "local0".into())])];
        let rewritten = rewrite_identifiers_scoped(lines, false, &maps, |word, scope| {
            if word == "__lumen_diff_ident_0__" {
                return Some("ident0".into());
            }
            scope.and_then(|m| m.get(word).cloned())
        });
        assert_eq!(rewritten[1], "  var re = /reg{}/g;");
        assert_eq!(rewritten[3], "    reg: local0, // keep key");
        assert_eq!(rewritten[4], "    ident0: local0");

        let as2_lines = vec![
            "var o = {".into(),
            "  reg: reg,".into(),
            "  k2: reg".into(),
            "};".into(),
        ];
        let root_map = HashMap::from_iter([("reg".into(), "local0".into())]);
        let as2_rewritten = rewrite_as2_scoped(as2_lines, &root_map, &[]);
        assert_eq!(as2_rewritten[1], "  reg: local0,");
        assert_eq!(as2_rewritten[2], "  k2: local0");
    }

    fn test_method_info(param_names: Vec<usize>) -> crate::abc::MethodInfo {
        crate::abc::MethodInfo {
            param_types: vec![0; param_names.len()],
            return_type: 0,
            name: 0,
            flags: 0,
            optional: vec![],
            param_names,
        }
    }

    fn test_method_body(method: usize) -> crate::abc::MethodBody {
        crate::abc::MethodBody {
            method,
            max_stack: 2,
            max_regs: 8,
            init_scope_depth: 0,
            max_scope_depth: 1,
            code: vec![0x47],
            exceptions: vec![],
            traits: vec![],
        }
    }

    fn local_reg_item(reg: i32) -> It {
        item::bare(
            K::LocalReg {
                reg,
                computed: None,
                ty: item::unbounded(),
                is_ct: false,
            },
            0,
        )
    }

    fn new_function_item(method: usize) -> It {
        item::bare(
            K::NewFunction {
                name: String::new(),
                path: String::new(),
                is_static: false,
                script: 0,
                class: -1,
                method,
                scope: Vec::new(),
            },
            0,
        )
    }

    fn get_lex_item(mn: usize) -> It {
        item::bare(
            K::GetLex {
                mn,
                ty: item::unbounded(),
                call_ty: item::unbounded(),
                is_static: false,
                full: crate::abc::decomp::names::Dotted::default(),
            },
            0,
        )
    }

    fn set_info_with_compound(compound_value: It) -> item::SetInfo {
        item::SetInfo {
            compound_value: Some(compound_value),
            compound_op: Some("+".into()),
        }
    }

    /// Every SetInfo node kind prints its `compound_value` (not its plain `value`), so a walk
    /// that only follows `item::children` misses registers and functions stored there.
    #[test]
    fn as3_walk_visits_compound_values_of_every_set_node() {
        let marker = local_reg_item(7);
        let value = local_reg_item(6);
        let set_nodes = |compound_value: It| -> Vec<It> {
            vec![
                item::mk(
                    K::SetLocal {
                        reg: 3,
                        set: set_info_with_compound(compound_value.clone()),
                        ty: item::unbounded(),
                        hide_value: false,
                        caused_by_dup: false,
                        directly_caused_by_dup: false,
                    },
                    None,
                    None,
                    0,
                    Some(value.clone()),
                ),
                item::mk(
                    K::SetProperty {
                        obj: item::bare(K::This { class_name: None, basic: false, show_class: false }, 0),
                        prop: item::bare(K::Str("p".into()), 0),
                        set: set_info_with_compound(compound_value.clone()),
                        ty: item::unbounded(),
                        call_ty: item::unbounded(),
                        is_static: false,
                    },
                    None,
                    None,
                    0,
                    Some(value.clone()),
                ),
                item::mk(
                    K::InitProperty {
                        obj: item::bare(K::This { class_name: None, basic: false, show_class: false }, 0),
                        prop: item::bare(K::Str("p".into()), 0),
                        set: set_info_with_compound(compound_value.clone()),
                        ty: item::unbounded(),
                        call_ty: item::unbounded(),
                        is_static: false,
                    },
                    None,
                    None,
                    0,
                    Some(value.clone()),
                ),
                item::mk(
                    K::SetSlot {
                        slot_name: None,
                        scope: item::bare(K::This { class_name: None, basic: false, show_class: false }, 0),
                        slot_obj: item::bare(K::This { class_name: None, basic: false, show_class: false }, 0),
                        idx: 1,
                        set: set_info_with_compound(compound_value.clone()),
                        ty: item::unbounded(),
                    },
                    None,
                    None,
                    0,
                    Some(value.clone()),
                ),
                item::mk(
                    K::SetSuper {
                        obj: item::bare(K::This { class_name: None, basic: false, show_class: false }, 0),
                        prop: item::bare(K::Str("p".into()), 0),
                        set: set_info_with_compound(compound_value),
                        ty: item::unbounded(),
                        call_ty: item::unbounded(),
                        is_static: false,
                    },
                    None,
                    None,
                    0,
                    Some(value.clone()),
                ),
            ]
        };
        for node in set_nodes(marker.clone()) {
            let mut seen = Vec::new();
            walk_as3(std::iter::once(&node), &mut |visited| {
                if let K::LocalReg { reg, .. } = visited.borrow().k {
                    seen.push(reg);
                }
            });
            assert!(seen.contains(&7), "compound register marker must be visited: {seen:?}");
            // The plain value is still visited through item::children.
            assert!(seen.contains(&6), "plain value must stay visited: {seen:?}");
            assert_eq!(
                seen.iter().filter(|&&reg| reg == 7).count(),
                1,
                "a shared compound node must not be visited twice: {seen:?}"
            );
        }
    }

    #[test]
    fn as3_walk_collects_closure_and_bare_identifier_inside_compound_values() {
        let closure = new_function_item(9);
        let bare = item::bare(
            K::GetLex {
                mn: 0,
                ty: item::unbounded(),
                call_ty: item::unbounded(),
                is_static: false,
                full: crate::abc::decomp::names::Dotted::default(),
            },
            0,
        );
        let node = item::mk(
            K::SetLocal {
                reg: 3,
                set: item::SetInfo {
                    compound_value: Some(closure.clone()),
                    compound_op: Some("+".into()),
                },
                ty: item::unbounded(),
                hide_value: false,
                caused_by_dup: false,
                directly_caused_by_dup: false,
            },
            None,
            None,
            0,
            Some(bare.clone()),
        );
        let mut functions = 0usize;
        let mut lexes = 0usize;
        walk_as3(std::iter::once(&node), &mut |visited| match visited.borrow().k {
            K::NewFunction { method: 9, .. } => functions += 1,
            K::GetLex { mn: 0, .. } => lexes += 1,
            _ => {}
        });
        assert_eq!(functions, 1, "closure inside compound_value must be visited once");
        assert_eq!(lexes, 1, "plain value must be visited once");
    }

    #[test]
    fn bodyless_newfunction_before_normal_closure_keeps_fn_cursor_aligned() {
        let mut abc = Abc::empty();
        // method 0: root (with body)
        // method 1: bodyless closure (no body -> prints `function():* { }` without ClosureRecord)
        // method 2: normal closure (with body -> has ClosureRecord)
        // method 3: nested normal closure inside method 2
        abc.methods = (0..4).map(|_| test_method_info(vec![])).collect();
        abc.bodies = vec![test_method_body(0), test_method_body(2), test_method_body(3)];
        abc.body_of = vec![Some(0), None, Some(1), Some(2)];

        let ctx = Ctx::new(&abc, Config::default());
        let recursive_node = new_function_item(0);
        let bodyless_node = new_function_item(1);
        let normal_node = new_function_item(2);
        let nested_bodyless = new_function_item(1);
        let nested_normal = new_function_item(3);

        let root_conv = Converted {
            items: item::new_list(vec![
                recursive_node,
                bodyless_node,
                normal_node.clone(),
            ]),
            local_reg_names: HashMap::new(),
        };
        let closure2_conv = Converted {
            items: item::new_list(vec![
                local_reg_item(5),
                nested_bodyless,
                nested_normal.clone(),
            ]),
            local_reg_names: HashMap::new(),
        };
        let closure3_conv = Converted {
            items: item::new_list(vec![local_reg_item(6)]),
            local_reg_names: HashMap::new(),
        };
        let record2 = ClosureRecord {
            id: 1,
            parent: None,
            root: 0,
            root_occurrence: Some(0),
            method: 2,
            node: Some(normal_node),
            result: Ok(closure2_conv),
            events: Vec::new(),
            print_panics: Vec::new(),
        };
        let record3 = ClosureRecord {
            id: 2,
            parent: Some(1),
            root: 0,
            root_occurrence: Some(0),
            method: 3,
            node: Some(nested_normal),
            result: Ok(closure3_conv),
            events: Vec::new(),
            print_panics: Vec::new(),
        };

        let maps = build_closure_reg_maps(&ctx, 0, &[&record2, &record3], &[], &root_conv);
        // Recursive ref (method 0) produces no slot; order is:
        // [0] bodyless(1), [1] normal(2), [2] nested bodyless(1), [3] nested normal(3)
        assert_eq!(maps.len(), 4, "{maps:?}");
        assert!(maps[0].is_empty());
        assert_eq!(maps[1].get(&ctx.cfg.reg_name(5)).map(String::as_str), Some("local0"));
        assert!(maps[2].is_empty());
        assert_eq!(maps[3].get(&ctx.cfg.reg_name(6)).map(String::as_str), Some("local0"));

        let r5 = ctx.cfg.reg_name(5);
        let r6 = ctx.cfg.reg_name(6);
        let lines = vec![
            "function():* { }".into(),
            format!("function():* {{ var a = {r5}; function():* {{ }} function():* {{ return {r6}; }} }}"),
        ];
        let rewritten = rewrite_identifiers_scoped(lines, false, &maps, |word, scope| {
            scope.and_then(|m| m.get(word).cloned())
        });
        assert_eq!(
            rewritten[1],
            "function():* { var a = local0; function():* { } function():* { return local0; } }"
        );
    }

    #[test]
    fn as3_canonical_locals_avoid_existing_param_and_local_names() {
        let mut abc = Abc::empty();
        abc.constants.strings = vec![String::new(), "local0".into(), "local1".into()];
        abc.methods = vec![test_method_info(vec![1])];
        abc.bodies = vec![test_method_body(0)];
        abc.body_of = vec![Some(0)];
        let ctx = Ctx::new(&abc, Config::default());

        let conv = Converted {
            items: item::new_list(vec![local_reg_item(3), local_reg_item(4)]),
            local_reg_names: HashMap::from_iter([(2, "local1".into())]),
        };
        let regs = as3_registers(&ctx, 0, &conv, &[]);
        assert_eq!(regs.get(&2).map(String::as_str), Some("local1"));
        assert_eq!(regs.get(&3).map(String::as_str), Some("local2"));
        assert_eq!(regs.get(&4).map(String::as_str), Some("local3"));

        let closure_map = closure_reg_name_map(&ctx, 0, &conv);
        assert_eq!(
            closure_map.get(&ctx.cfg.reg_name(3)).map(String::as_str),
            Some("local2")
        );
        assert_eq!(
            closure_map.get(&ctx.cfg.reg_name(4)).map(String::as_str),
            Some("local3")
        );
    }

    #[test]
    fn as3_canonical_locals_reserve_lexical_and_slot_names() {
        let mut abc = Abc::empty();
        // 1: the param metadata name, 2: the `getlex` target, 3: their shared namespace.
        abc.constants.strings = vec![
            String::new(),
            "local0".into(),
            "local1".into(),
            String::new(),
        ];
        abc.constants.multinames = vec![Multiname::QName {
            attr: false,
            ns: 3,
            name: 2,
        }];
        abc.methods = vec![test_method_info(vec![1])];
        abc.bodies = vec![test_method_body(0)];
        abc.body_of = vec![Some(0)];
        let ctx = Ctx::new(&abc, Config::default());

        let conv = Converted {
            items: item::new_list(vec![
                local_reg_item(2),
                local_reg_item(2),
                get_lex_item(0),
            ]),
            local_reg_names: HashMap::new(),
        };
        let regs = as3_registers(&ctx, 0, &conv, &[]);
        // The temp register must not steal the spelling of the `local1` lexical binding.
        assert_eq!(regs.get(&2).map(String::as_str), Some("local2"));

        let closure_map = closure_reg_name_map(&ctx, 0, &conv);
        assert_eq!(
            closure_map.get(&ctx.cfg.reg_name(2)).map(String::as_str),
            Some("local2")
        );

        let rewritten = rewrite_identifiers_scoped(
            vec![
                "function f():* {".into(),
                "  return [_loc2_, _loc2_];".into(),
                "  return [_loc2_, local1];".into(),
                "}".into(),
            ],
            false,
            &[closure_map],
            |word, scope| scope.and_then(|m| m.get(word).cloned()),
        );
        assert_eq!(rewritten[1], "  return [local2, local2];");
        assert_eq!(rewritten[2], "  return [local2, local1];");
        assert_ne!(rewritten[1], rewritten[2]);
    }

    fn full_multiname_item(mn: usize) -> It {
        item::bare(
            K::FullMultiname {
                mn,
                name: None,
                ns: None,
                property: true,
                resolved: None,
            },
            0,
        )
    }

    fn get_property_item(obj: It, mn: usize) -> It {
        item::bare(
            K::GetProperty {
                obj,
                prop: full_multiname_item(mn),
                ty: item::unbounded(),
                call_ty: item::unbounded(),
                is_static: false,
                null_cond: false,
            },
            0,
        )
    }

    /// `format_property` prints the property alone when its receiver is a `FindProperty`,
    /// possibly behind the `LocalReg.computed` wrapper, so that shape must reserve the name
    /// exactly like a `getlex` target.
    #[test]
    fn as3_canonical_locals_reserve_implicit_receiver_properties() {
        let mut abc = Abc::empty();
        abc.constants.strings = vec![String::new(), "local0".into(), "local1".into()];
        abc.constants.multinames = vec![Multiname::QName {
            attr: false,
            ns: 0,
            name: 2,
        }];
        abc.methods = vec![test_method_info(vec![1])];
        abc.bodies = vec![test_method_body(0)];
        abc.body_of = vec![Some(0)];
        let ctx = Ctx::new(&abc, Config::default());

        let implicit_receiver = item::bare(
            K::LocalReg {
                reg: 5,
                computed: Some(item::bare(K::FindProperty { prop: full_multiname_item(0) }, 0)),
                ty: item::unbounded(),
                is_ct: false,
            },
            0,
        );
        let conv = Converted {
            items: item::new_list(vec![
                local_reg_item(2),
                get_property_item(implicit_receiver, 0),
            ]),
            local_reg_names: HashMap::new(),
        };
        let regs = as3_registers(&ctx, 0, &conv, &[]);
        assert_eq!(regs.get(&2).map(String::as_str), Some("local2"));
        assert_eq!(
            closure_reg_name_map(&ctx, 0, &conv)
                .get(&ctx.cfg.reg_name(2))
                .map(String::as_str),
            Some("local2")
        );

        // An explicit receiver prints `localN.name`, so its property is not a bare binding and
        // must not shift the generated ordinals.
        let explicit_receiver = item::bare(
            K::LocalReg {
                reg: 5,
                computed: None,
                ty: item::unbounded(),
                is_ct: false,
            },
            0,
        );
        let conv = Converted {
            items: item::new_list(vec![
                local_reg_item(2),
                get_property_item(explicit_receiver, 0),
            ]),
            local_reg_names: HashMap::new(),
        };
        let regs = as3_registers(&ctx, 0, &conv, &[]);
        assert_eq!(regs.get(&2).map(String::as_str), Some("local1"));
    }

    #[test]
    fn as2_collect_scopes_avoids_param_and_named_local_register_names() {
        let cfg = Config::default();
        let store_reg = |reg: i32, name: Option<&str>| {
            item::bare(
                K::AStoreReg {
                    reg,
                    name: name.map(str::to_owned),
                    define: false,
                    temporary: false,
                    compound_value: None,
                    compound_op: None,
                },
                0,
            )
        };
        let direct_reg = |num: i32, name: Option<&str>| {
            item::bare(
                K::ADirect {
                    v: AVal::Register {
                        num,
                        name: name.map(str::to_owned),
                    },
                    computed: None,
                },
                0,
            )
        };

        let func = item::bare(
            K::AFunction(Box::new(item::AFunction {
                name: String::new(),
                params: vec!["local0".into(), String::new()],
                reg_names: vec![(1, "local1".into())],
                actions: item::new_list(vec![
                    store_reg(4, None),
                    direct_reg(5, Some("local2")),
                ]),
                calculated_name: None,
                getter: false,
                setter: false,
                reg_start: 2,
                param_registers: Some(vec![2, 3]),
            })),
            0,
        );
        // Root scope has an unnamed register before a named `local0` register.
        let items = vec![store_reg(6, None), store_reg(7, Some("local0")), func];
        let (root_map, fn_maps) = collect_as2_scopes(&items, &cfg);
        assert_eq!(
            root_map.get(&cfg.reg_name(6)).map(String::as_str),
            Some("local1")
        );
        assert_eq!(fn_maps.len(), 1);
        // Function avoids param `local0`, reg_name `local1`, and body named register `local2`.
        assert_eq!(
            fn_maps[0].get(&cfg.reg_name(3)).map(String::as_str),
            Some("local3")
        );
        assert_eq!(
            fn_maps[0].get(&cfg.reg_name(4)).map(String::as_str),
            Some("local4")
        );
    }

    #[test]
    fn as2_collect_scopes_reserves_variable_identifiers() {
        let cfg = Config::default();
        let direct_reg = |num: i32| {
            item::bare(
                K::ADirect {
                    v: AVal::Register { num, name: None },
                    computed: None,
                },
                0,
            )
        };
        let direct_str = |text: &str| {
            item::bare(
                K::ADirect {
                    v: AVal::Str(text.to_owned()),
                    computed: None,
                },
                0,
            )
        };
        let get_var = |text: &str| {
            item::bare(
                K::AGetVar {
                    name: direct_str(text),
                    print_obf: false,
                    computed: None,
                },
                0,
            )
        };
        let function = |params: Vec<&str>, reg_names: Vec<(i32, &str)>, actions: Vec<It>| {
            item::bare(
                K::AFunction(Box::new(item::AFunction {
                    name: "f".into(),
                    params: params.into_iter().map(str::to_owned).collect(),
                    reg_names: reg_names
                        .into_iter()
                        .map(|(reg, name)| (reg, name.to_owned()))
                        .collect(),
                    actions: item::new_list(actions),
                    calculated_name: None,
                    getter: false,
                    setter: false,
                    reg_start: 1,
                    param_registers: Some(vec![1, 2]),
                })),
                0,
            )
        };

        // `local1` is a real variable read beside the register read, so naming the unnamed
        // parameter `local1` would print `_loc2_` and the variable identically.
        let (_, fn_maps) = collect_as2_scopes(
            &[function(
                vec!["local0", ""],
                vec![],
                vec![direct_reg(2), get_var("local1")],
            )],
            &cfg,
        );
        assert_eq!(fn_maps.len(), 1);
        assert_eq!(
            fn_maps[0].get(&cfg.reg_name(2)).map(String::as_str),
            Some("local2")
        );
        let same = rewrite_as2_scoped(vec!["return [_loc2_, _loc2_];".into()], &fn_maps[0], &[]);
        let other = rewrite_as2_scoped(vec!["return [_loc2_, local1];".into()], &fn_maps[0], &[]);
        assert_eq!(same, ["return [local2, local2];".to_owned()]);
        assert_eq!(other, ["return [local2, local1];".to_owned()]);
        assert_ne!(same, other);

        // A named param, a named register, and a real variable consume three ordinals.
        let (_, fn_maps) = collect_as2_scopes(
            &[function(
                vec!["local0", ""],
                vec![(1, "local1")],
                vec![direct_reg(2), get_var("local2")],
            )],
            &cfg,
        );
        assert_eq!(
            fn_maps[0].get(&cfg.reg_name(2)).map(String::as_str),
            Some("local3")
        );
    }

    #[test]
    fn as2_collect_scopes_reserves_method_names_and_with_bodies() {
        let cfg = Config::default();
        let direct_reg = |num: i32| {
            item::bare(
                K::ADirect {
                    v: AVal::Register { num, name: None },
                    computed: None,
                },
                0,
            )
        };
        let direct_str = |text: &str| {
            item::bare(
                K::ADirect {
                    v: AVal::Str(text.to_owned()),
                    computed: None,
                },
                0,
            )
        };
        let get_var = |text: &str| {
            item::bare(
                K::AGetVar {
                    name: direct_str(text),
                    print_obf: false,
                    computed: None,
                },
                0,
            )
        };
        // `print.rs` shortens a `_global.x()` call and a `new _global.x()` to a bare `x(...)`.
        let call_method = |name: &str| {
            item::bare(
                K::ACallMethod {
                    obj: item::bare(
                        K::ADirect {
                            v: AVal::Undefined,
                            computed: None,
                        },
                        0,
                    ),
                    name: direct_str(name),
                    args: item::new_list(Vec::new()),
                },
                0,
            )
        };
        // `getSubs()` omits a `with`'s body, so the walk has to enter it explicitly.
        let with_block = |body: Vec<It>| {
            item::bare(
                K::AWith {
                    scope: direct_str("_global"),
                    items: item::new_list(body),
                },
                0,
            )
        };
        let function = |params: Vec<&str>, actions: Vec<It>| {
            item::bare(
                K::AFunction(Box::new(item::AFunction {
                    name: "f".into(),
                    params: params.into_iter().map(str::to_owned).collect(),
                    reg_names: Vec::new(),
                    actions: item::new_list(actions),
                    calculated_name: None,
                    getter: false,
                    setter: false,
                    reg_start: 1,
                    param_registers: Some(vec![1, 2]),
                })),
                0,
            )
        };

        let (_, fn_maps) = collect_as2_scopes(
            &[function(
                vec!["local0", ""],
                vec![
                    direct_reg(2),
                    call_method("local1"),
                    with_block(vec![get_var("local2")]),
                ],
            )],
            &cfg,
        );
        assert_eq!(fn_maps.len(), 1);
        // `local1` is a bare method name and `local2` a bare read inside the `with` body, so the
        // unnamed parameter register must skip all three reserved spellings.
        assert_eq!(
            fn_maps[0].get(&cfg.reg_name(2)).map(String::as_str),
            Some("local3")
        );
    }

    #[test]
    fn as2_walk_scope_traverses_with_and_telltarget_and_binds_param_header() {
        let cfg = Config::default();
        let direct_reg = |num: i32| {
            item::bare(
                K::ADirect {
                    v: AVal::Register { num, name: None },
                    computed: None,
                },
                0,
            )
        };
        let nested_fn = |param_reg: i32| {
            item::bare(
                K::AFunction(Box::new(item::AFunction {
                    name: String::new(),
                    params: vec![String::new()],
                    reg_names: Vec::new(),
                    actions: item::new_list(vec![direct_reg(param_reg)]),
                    calculated_name: None,
                    getter: false,
                    setter: false,
                    reg_start: param_reg,
                    param_registers: Some(vec![param_reg]),
                })),
                0,
            )
        };
        let with_node = item::bare(
            K::AWith {
                scope: direct_reg(4),
                items: item::new_list(vec![nested_fn(5)]),
            },
            0,
        );
        let tell_target_node = item::bare(
            K::ATellTarget {
                target: direct_reg(6),
                cmds: item::new_list(vec![nested_fn(7)]),
            },
            0,
        );
        let (root_map, fn_maps) = collect_as2_scopes(&[with_node, tell_target_node], &cfg);
        assert_eq!(
            root_map.get(&cfg.reg_name(4)).map(String::as_str),
            Some("local0")
        );
        assert_eq!(
            root_map.get(&cfg.reg_name(6)).map(String::as_str),
            Some("local1")
        );
        assert_eq!(fn_maps.len(), 2, "both nested functions must be collected");
        assert_eq!(
            fn_maps[0].get(&cfg.reg_name(5)).map(String::as_str),
            Some("local0")
        );
        assert_eq!(
            fn_maps[1].get(&cfg.reg_name(7)).map(String::as_str),
            Some("local0")
        );

        // Parameter headers use the function's own scope, matching the body even when the outer
        // scope maps the same register name differently.
        let rewritten = rewrite_as2_scoped(
            vec![
                "with(_loc4_) {".into(),
                "  var a = function(_loc5_) {".into(),
                "    return _loc5_;".into(),
                "  };".into(),
                "}".into(),
                "tellTarget(_loc6_) {".into(),
                "  var b = function(_loc7_) {".into(),
                "    return _loc7_;".into(),
                "  };".into(),
                "}".into(),
            ],
            &root_map,
            &fn_maps,
        );
        assert_eq!(rewritten[0], "with(local0) {");
        assert_eq!(rewritten[1], "  var a = function(local0) {");
        assert_eq!(rewritten[2], "    return local0;");
        assert_eq!(rewritten[5], "tellTarget(local1) {");
        assert_eq!(rewritten[6], "  var b = function(local0) {");
        assert_eq!(rewritten[7], "    return local0;");
    }

    #[test]
    fn recursive_placeholders_survive_colliding_local_variable_renames() {
        let maps = [HashMap::from_iter([
            ("self".into(), "local0".into()),
            ("outer".into(), "local1".into()),
            ("method".into(), "local2".into()),
        ])];
        let lines = vec![
            "function():* {".into(),
            "  return [§§self, §§outer#1, §§method#0, self, outer, method];".into(),
            "}".into(),
        ];
        let rewritten = rewrite_identifiers_scoped(lines, false, &maps, |word, scope| {
            scope.and_then(|m| m.get(word).cloned())
        });
        assert_eq!(
            rewritten[1],
            "  return [§§self, §§outer#1, §§method#0, local0, local1, local2];"
        );
    }
}
