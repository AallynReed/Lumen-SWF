//! Diff-targeted AS3 inspection driver.
//!
//! Internalized from the shared export inspection path so the diff skips path planning,
//! `colliding_multinames` for unselected ABCs, and clones no parsed `Abc`; selected packs of
//! shardable ABCs run in parallel through `rayon` when requested.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

use rayon::prelude::*;

use crate::abc::decomp::ctx::{Config, Ctx};
use crate::abc::decomp::names::Dotted;
use crate::abc::decomp::script::{self, Pack, PackAst};
use crate::abc::decomp::{index_for, with_big_stack, SwfContext};
use crate::abc::usages::colliding_multinames;
use crate::abc::Abc;
use crate::export::batch::abc_shard_safe;
use crate::export::inspection::report::Diagnostic as DiagnosticT;
use crate::export::inspection::{
    ast_diag_of, ast_usable, failed_diag, plan_panic_message, AbcId, DiagnosticKind,
    DiagnosticPhase, InputId, InputView, Location, PackExecKind, PackId, PackView, Stage,
};
use crate::export::{pack_rel_path, Exporter};
use crate::Swf;

/// Diff-targeted AS3 inspection: skips `pack_rel_path`/`unique_pack_path`/`pack_weight` and
/// `colliding_multinames` for unselected ABCs, borrows `&Abc` without cloning, and shards
/// `abc_shard_safe` packs in parallel via `rayon` when `parallel` is `true`.
pub(in crate::diff) fn inspect_as3_diff<R, I>(
    swf: &Swf,
    inv: &InputView<'_>,
    selected: &BTreeSet<PackId>,
    deobfuscated: &BTreeSet<u32>,
    parallel: bool,
    inspect: I,
) -> (Vec<(PackId, R)>, Vec<DiagnosticT>)
where
    I: for<'a> Fn(PackView<'a>, PackAst<'a>) -> R + Sync,
    R: Send,
{
    debug_assert!(std::ptr::eq(inv.swf(), swf));
    let mut diags = inv.diagnostics().to_vec();
    if selected.is_empty() {
        return (Vec::new(), diags);
    }
    let input_id = inv.identity().id;

    // Build type index across all non-blocked parsed ABCs without cloning any `Abc`.
    let abcs: Vec<&Abc> = inv
        .abcs()
        .filter(|v| !v.enumeration_blocked())
        .filter_map(|v| v.abc())
        .collect();
    let index = match catch_unwind(AssertUnwindSafe(|| index_for(&abcs))) {
        Ok(index) => index,
        Err(payload) => {
            diags.push(
                DiagnosticT::new(
                    Stage::Input,
                    DiagnosticKind::PlanPreparation,
                    Location::input(input_id),
                    plan_panic_message(payload.as_ref()),
                )
                .with_phase(DiagnosticPhase::Plan),
            );
            return (Vec::new(), diags);
        }
    };

    let embeds = Arc::new(Exporter::new(swf).as3_embeds(false));
    let swf_ctx = SwfContext::of(swf);
    // Use the same per-ABC eligibility decision as the diff index, including shared ABCs.
    let config =
        |ord| Config { file_writer: true, deobfuscate: deobfuscated.contains(&ord), ..Default::default() };

    // Group selected packs by ABC ordinal.
    let mut selected_by_abc: HashMap<u32, Vec<PackView<'_>>> = HashMap::new();
    for pv in inv.packs() {
        if selected.contains(&pv.id()) {
            selected_by_abc.entry(pv.abc_id().ordinal).or_default().push(pv);
        }
    }
    let mut ordinals: Vec<u32> = selected_by_abc.keys().copied().collect();
    ordinals.sort_unstable();

    struct SafeTask<'a> {
        pv: PackView<'a>,
        custom_ns: Arc<HashMap<String, Dotted>>,
        display_ns: Arc<HashSet<usize>>,
        absence_trust: bool,
    }

    let mut safe_tasks: Vec<SafeTask<'_>> = Vec::new();
    let mut unsafe_abcs: Vec<u32> = Vec::new();

    for ord in ordinals {
        let Some(abc_view) = inv.abc_view(ord) else { continue };
        let Some(abc) = abc_view.abc() else { continue };
        let custom_ns = index.custom_namespaces(abc);
        let safe = abc_shard_safe(abc, &custom_ns);
        // Diff inspection tracks no cross-ABC file path deduplication set, so an earlier
        // `enumeration_blocked` ABC does not force later healthy ABCs into serial replay.
        if safe && !abc_view.enumeration_blocked() {
            let custom_ns = Arc::new(custom_ns);
            let display_ns = Arc::new(colliding_multinames(abc));
            let absence_trust = abc_view.absence_trustworthy();
            for pv in selected_by_abc.remove(&ord).unwrap_or_default() {
                safe_tasks.push(SafeTask {
                    pv,
                    custom_ns: Arc::clone(&custom_ns),
                    display_ns: Arc::clone(&display_ns),
                    absence_trust,
                });
            }
        } else {
            unsafe_abcs.push(ord);
        }
    }

    let run_safe = |task: SafeTask<'_>| -> (Option<(PackId, R)>, Vec<DiagnosticT>) {
        let pv = task.pv;
        let abc = pv.abc();
        let abc_id = pv.abc_id();
        let id = pv.id();
        let mut local_diags = Vec::new();
        let mut visited: Option<R> = None;
        let seen = with_big_stack(|| {
            catch_unwind(AssertUnwindSafe(|| {
                let mut ctx = Ctx::with_parts(
                    abc,
                    config(abc_id.ordinal),
                    (*task.custom_ns).clone(),
                    (*task.display_ns).clone(),
                    Some(index.clone()),
                );
                ctx.swf_version = swf_ctx.version;
                ctx.doc = swf_ctx.doc.clone();
                ctx.embeds = (*embeds).clone();
                ctx.fla = false;
                script::inspect_pack_with(&ctx, pv.pack(), task.absence_trust, |ast| {
                    for d in ast.diagnostics() {
                        let (kind, phase, message) = ast_diag_of(&d);
                        local_diags.push(
                            DiagnosticT::new(
                                Stage::Body,
                                kind,
                                Location::body(
                                    input_id,
                                    abc_id.tag_path.clone(),
                                    abc_id.ordinal,
                                    d.method,
                                    None,
                                    None,
                                ),
                                message,
                            )
                            .with_phase(phase),
                        );
                    }
                    if !ast_usable(&ast, task.absence_trust) {
                        local_diags.push(
                            DiagnosticT::new(
                                Stage::Pack,
                                DiagnosticKind::AstUnavailable,
                                Location::pack(
                                    input_id,
                                    abc_id.tag_path.clone(),
                                    abc_id.ordinal,
                                    pv.pack().script,
                                    id.pack(),
                                ),
                                "<unknown>: the pass produced no usable AST",
                            )
                            .with_phase(DiagnosticPhase::Convert),
                        );
                        return;
                    }
                    let view_copy = pv.clone();
                    if let Ok(val) = catch_unwind(AssertUnwindSafe(|| inspect(view_copy, ast))) {
                        visited = Some(val);
                    } else {
                        local_diags.push(
                            failed_diag(
                                input_id,
                                &abc_id.tag_path,
                                abc_id.ordinal,
                                pv.pack().script,
                                id.pack(),
                                "<unknown>",
                                PackExecKind::VisitorFailed,
                            )
                            .with_phase(DiagnosticPhase::Inspect),
                        );
                    }
                });
            }))
        });
        if seen.is_err() {
            local_diags.push(
                failed_diag(
                    input_id,
                    &abc_id.tag_path,
                    abc_id.ordinal,
                    pv.pack().script,
                    id.pack(),
                    "<unknown>",
                    PackExecKind::ConversionFailed,
                )
                .with_phase(DiagnosticPhase::Convert),
            );
        }
        (visited.map(|v| (id, v)), local_diags)
    };

    let mut results = Vec::new();
    let run_serial_replay = |results: &mut Vec<(PackId, R)>, diags: &mut Vec<DiagnosticT>| {
        for &ord in &unsafe_abcs {
            let Some(abc_view) = inv.abc_view(ord) else { continue };
            let Some(abc) = abc_view.abc() else { continue };
            let abc_id = abc_view.id();
            let absence_trust = abc_view.absence_trustworthy();
            let all_packs: Vec<PackView<'_>> =
                inv.packs().filter(|p| p.abc_id().ordinal == ord).collect();
            if !all_packs.iter().any(|p| selected.contains(&p.id())) {
                continue;
            }
            let mut ctx = Ctx::new(abc, config(ord)).with_index(index.clone());
            ctx.swf_version = swf_ctx.version;
            ctx.doc = swf_ctx.doc.clone();
            ctx.embeds = (*embeds).clone();
            ctx.fla = false;
            replay_unsafe_abc_diff(
                &ctx,
                abc,
                abc_id,
                input_id,
                absence_trust,
                &all_packs,
                selected,
                &inspect,
                results,
                diags,
                |ctx, pack, trust, f| script::inspect_pack_with(ctx, pack, trust, f),
            );
        }
    };

    if parallel && safe_tasks.len() > 1 {
        let safe_results: Vec<_> = safe_tasks.into_par_iter().map(run_safe).collect();
        for (res, d) in safe_results {
            if let Some(item) = res {
                results.push(item);
            }
            diags.extend(d);
        }
        if !unsafe_abcs.is_empty() {
            with_big_stack(|| run_serial_replay(&mut results, &mut diags));
        }
    } else if !safe_tasks.is_empty() || !unsafe_abcs.is_empty() {
        // Reuse one big-stack thread across all serial safe packs and unsafe ABC replays.
        with_big_stack(|| {
            for task in safe_tasks {
                let (res, d) = run_safe(task);
                if let Some(item) = res {
                    results.push(item);
                }
                diags.extend(d);
            }
            run_serial_replay(&mut results, &mut diags);
        });
    }

    (results, diags)
}

fn skipped_state_lost_diag(
    input_id: InputId,
    tag_path: &[usize],
    abc_ordinal: u32,
    script: usize,
    pack: usize,
    path: &str,
) -> DiagnosticT {
    DiagnosticT::new(
        Stage::Pack,
        DiagnosticKind::Other,
        Location::pack(input_id, tag_path.to_vec(), abc_ordinal, script, pack),
        format!(
            "selected pack `{path}` was skipped: an earlier conversion in the same ABC lost the shared identifier state"
        ),
    )
}

#[allow(clippy::too_many_arguments)]
fn replay_unsafe_abc_diff<R, I, F>(
    ctx: &Ctx<'_>,
    abc: &Abc,
    abc_id: &AbcId,
    input_id: InputId,
    absence_trust: bool,
    all_packs: &[PackView<'_>],
    selected: &BTreeSet<PackId>,
    inspect: &I,
    results: &mut Vec<(PackId, R)>,
    diags: &mut Vec<DiagnosticT>,
    run_pack: F,
) where
    I: for<'a> Fn(PackView<'a>, PackAst<'a>) -> R,
    F: Fn(&Ctx<'_>, &Pack, bool, &mut dyn FnMut(PackAst<'_>)),
{
    let Some(last_selected) = all_packs.iter().rposition(|p| selected.contains(&p.id())) else {
        return;
    };
    let names = ctx.names();
    let mut pool_lost = false;
    for pv in &all_packs[..=last_selected] {
        let id = pv.id();
        let pack = pv.pack();
        if pool_lost {
            if selected.contains(&id) {
                diags.push(
                    skipped_state_lost_diag(
                        input_id,
                        &abc_id.tag_path,
                        abc_id.ordinal,
                        pack.script,
                        id.pack(),
                        "<unknown>",
                    )
                    .with_phase(DiagnosticPhase::Convert),
                );
            }
            continue;
        }
        let _ = pack_rel_path(abc, pack.script, &pack.traits, &names, &ctx.ids, ".as", false);
        if selected.contains(&id) {
            let seen = catch_unwind(AssertUnwindSafe(|| {
                let mut cb = |ast: PackAst<'_>| {
                    for d in ast.diagnostics() {
                        let (kind, phase, message) = ast_diag_of(&d);
                        diags.push(
                            DiagnosticT::new(
                                Stage::Body,
                                kind,
                                Location::body(
                                    input_id,
                                    abc_id.tag_path.clone(),
                                    abc_id.ordinal,
                                    d.method,
                                    None,
                                    None,
                                ),
                                message,
                            )
                            .with_phase(phase),
                        );
                    }
                    if !ast_usable(&ast, absence_trust) {
                        diags.push(
                            DiagnosticT::new(
                                Stage::Pack,
                                DiagnosticKind::AstUnavailable,
                                Location::pack(
                                    input_id,
                                    abc_id.tag_path.clone(),
                                    abc_id.ordinal,
                                    pack.script,
                                    id.pack(),
                                ),
                                "<unknown>: the pass produced no usable AST",
                            )
                            .with_phase(DiagnosticPhase::Convert),
                        );
                        return;
                    }
                    if let Ok(val) = catch_unwind(AssertUnwindSafe(|| inspect(pv.clone(), ast))) {
                        results.push((id, val));
                    } else {
                        diags.push(
                            failed_diag(
                                input_id,
                                &abc_id.tag_path,
                                abc_id.ordinal,
                                pack.script,
                                id.pack(),
                                "<unknown>",
                                PackExecKind::VisitorFailed,
                            )
                            .with_phase(DiagnosticPhase::Inspect),
                        );
                    }
                };
                run_pack(ctx, pack, absence_trust, &mut cb);
            }));
            if seen.is_err() {
                diags.push(
                    failed_diag(
                        input_id,
                        &abc_id.tag_path,
                        abc_id.ordinal,
                        pack.script,
                        id.pack(),
                        "<unknown>",
                        PackExecKind::ConversionFailed,
                    )
                    .with_phase(DiagnosticPhase::Convert),
                );
                pool_lost = true;
            }
        } else {
            // Unselected state-advance packs follow the serial `advance` semantics: a panic
            // loses the ABC's shared identifier state for later selected packs, but yields no
            // diagnostic of its own (the serial path does not report unselected conversions).
            let seen = catch_unwind(AssertUnwindSafe(|| {
                let mut noop = |_: PackAst<'_>| {};
                run_pack(ctx, pack, false, &mut noop);
            }));
            if seen.is_err() {
                pool_lost = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abc::Abc;

    fn make_classes_abc(classes: &[(&str, Vec<u8>)]) -> Abc {
        use crate::abc::{ns_kind, pool, Class, Instance, MethodBody, MethodInfo, Script, Trait, TraitData};
        let mut abc = Abc::empty();
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let add_m = |abc: &mut Abc, code: Vec<u8>| {
            let mi = abc.methods.len();
            abc.methods.push(MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 0,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            });
            let bi = abc.bodies.len();
            abc.bodies.push(MethodBody {
                method: mi,
                max_stack: 2,
                max_regs: 2,
                init_scope_depth: 0,
                max_scope_depth: 2,
                code,
                exceptions: vec![],
                traits: vec![],
            });
            abc.body_of.push(Some(bi));
            mi
        };
        for (idx, (name, body_code)) in classes.iter().enumerate() {
            let mn = pool::qname(&mut abc, pkg, name);
            let iinit = add_m(&mut abc, body_code.clone());
            let cinit = add_m(&mut abc, vec![0xD0, 0x30, 0x47]);
            let sinit = add_m(&mut abc, vec![0xD0, 0x30, 0x47]);
            abc.instances.push(Instance {
                name: mn,
                super_name: 0,
                flags: 0,
                protected_ns: 0,
                interfaces: vec![],
                iinit,
                traits: vec![],
            });
            abc.classes.push(Class { cinit, traits: vec![] });
            abc.scripts.push(Script {
                init: sinit,
                traits: vec![Trait {
                    name: mn,
                    attrs: 0,
                    data: TraitData::Class { slot_id: 1, class: idx },
                    metadata: vec![],
                }],
            });
        }
        abc
    }

    fn swf_from_abcs(abcs: &[Abc]) -> crate::Swf {
        let mut tags: Vec<crate::tags::Tag> = abcs
            .iter()
            .map(|a| crate::tags::Tag::new(crate::tags::code::DO_ABC, a.to_bytes()))
            .collect();
        tags.push(crate::tags::Tag::new(crate::tags::code::SHOW_FRAME, vec![]));
        tags.push(crate::tags::Tag::new(crate::tags::code::END, vec![]));
        crate::Swf::new(
            10,
            crate::types::Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
            24.0,
            1,
            tags,
        )
    }

    #[test]
    fn serial_inspect_as3_diff_reuses_one_big_stack_thread() {
        let abc0 = make_classes_abc(&[
            ("A0", vec![0xD0, 0x30, 0x47]),
            ("A1", vec![0xD0, 0x30, 0x47]),
            ("A2", vec![0xD0, 0x30, 0x47]),
        ]);
        let abc1 = make_classes_abc(&[
            ("B0", vec![0xD0, 0x30, 0x47]),
            ("B1", vec![0xD0, 0x30, 0x47]),
            ("B2", vec![0xD0, 0x30, 0x47]),
        ]);
        let swf = swf_from_abcs(&[abc0, abc1]);
        let inv = InputView::build("serial-w01", &swf);
        let selected: BTreeSet<PackId> = inv.packs().map(|p| p.id()).collect();
        assert_eq!(selected.len(), 6);

        let before = crate::abc::decomp::big_stack_spawn_count();
        let (res, diags) = inspect_as3_diff(
            &swf,
            &inv,
            &selected,
            &BTreeSet::new(),
            false,
            |pv, _| pv.id(),
        );
        let spawns = crate::abc::decomp::big_stack_spawn_count() - before;
        assert_eq!(res.len(), 6);
        assert!(diags.is_empty(), "{diags:?}");
        assert!(
            spawns <= 1,
            "serial inspect_as3_diff must reuse a single big-stack thread across 6 packs, got {spawns} spawns"
        );

        // Inside a BigStackPool worker, zero new threads are spawned.
        let pool = crate::abc::decomp::pool::BigStackPool::new(1, 32 << 20).expect("pool");
        let (pool_res, pool_diags, pool_spawns) = pool.install(|| {
            let before_pool = crate::abc::decomp::big_stack_spawn_count();
            let (r, d) = inspect_as3_diff(
                &swf,
                &inv,
                &selected,
                &BTreeSet::new(),
                false,
                |pv, _| pv.id(),
            );
            let spawns = crate::abc::decomp::big_stack_spawn_count() - before_pool;
            (r, d, spawns)
        });
        assert_eq!(pool_res.len(), 6);
        assert!(pool_diags.is_empty(), "{pool_diags:?}");
        assert_eq!(pool_spawns, 0, "pool worker must run inline without spawning");
    }

    #[test]
    fn earlier_enumeration_blocked_abc_does_not_force_later_healthy_abc_to_replay_unselected_packs() {
        use crate::abc::{ns_kind, pool, MethodBody, MethodInfo, Script, Trait, TraitData};

        // ABC 0: references out-of-range class index 99 -> enumeration_blocked = true.
        let mut blocked = Abc::empty();
        let pkg = pool::ns(&mut blocked, ns_kind::PACKAGE, "bad");
        let bad_mn = pool::qname(&mut blocked, pkg, "Broken");
        blocked.methods.push(MethodInfo {
            param_types: vec![],
            return_type: 0,
            name: 0,
            flags: 0,
            optional: vec![],
            param_names: vec![],
        });
        blocked.bodies.push(MethodBody {
            method: 0,
            max_stack: 1,
            max_regs: 1,
            init_scope_depth: 0,
            max_scope_depth: 1,
            code: vec![0x47],
            exceptions: vec![],
            traits: vec![],
        });
        blocked.body_of.push(Some(0));
        blocked.scripts.push(Script {
            init: 0,
            traits: vec![Trait {
                name: bad_mn,
                attrs: 0,
                data: TraitData::Class { slot_id: 1, class: 99 },
                metadata: vec![],
            }],
        });

        // ABC 1: healthy abc_shard_safe ABC; pack 0 is unselected and has damaged bytecode, pack 1 is selected and clean.
        let healthy = make_classes_abc(&[
            ("UnselectedDamaged", vec![0x00, 0x01]),
            ("SelectedClean", vec![0xD0, 0x30, 0x47]),
        ]);

        let swf = swf_from_abcs(&[blocked, healthy]);
        let inv = InputView::build("w03", &swf);
        assert!(inv.abc_view(0).unwrap().enumeration_blocked());
        assert!(!inv.abc_view(1).unwrap().enumeration_blocked());

        let packs: Vec<PackView<'_>> = inv.packs().collect();
        assert_eq!(packs.len(), 2);
        let mut selected = BTreeSet::new();
        selected.insert(packs[1].id());

        let (res, diags) = inspect_as3_diff(
            &swf,
            &inv,
            &selected,
            &BTreeSet::new(),
            false,
            |pv, _| pv.id(),
        );
        assert_eq!(res, vec![(packs[1].id(), packs[1].id())]);
        // Only the blocked ABC 0's ClassOutOfRange diagnostic should be present - no diagnostics
        // from converting the unselected damaged pack 0 of ABC 1!
        assert!(diags.iter().any(|d| d.kind == DiagnosticKind::ClassOutOfRange));
        assert!(
            !diags.iter().any(|d| d.stage == Stage::Body),
            "unselected pack in healthy ABC 1 must not be converted: {diags:?}"
        );
    }

    #[test]
    fn unsafe_abc_state_loss_reports_skipped_diagnostics_for_remaining_selected_packs() {
        let abc = make_classes_abc(&[
            ("P0", vec![0xD0, 0x30, 0x47]),
            ("P1", vec![0xD0, 0x30, 0x47]),
            ("P2", vec![0xD0, 0x30, 0x47]),
        ]);
        let swf = swf_from_abcs(&[abc]);
        let inv = InputView::build("w04", &swf);
        let abc_view = inv.abc_view(0).unwrap();
        let all_packs: Vec<PackView<'_>> = inv.packs().collect();
        assert_eq!(all_packs.len(), 3);
        let ctx = Ctx::new(abc_view.abc().unwrap(), Config::default());

        // Case 1: unselected pack 0 panics during pre-run. The serial `advance` path emits no
        // diagnostic for an unselected conversion, so only selected packs 1 and 2 receive
        // skipped-state-lost diagnostics: no ConversionPanic and no <unknown> warning for pack 0.
        let selected: BTreeSet<PackId> = [all_packs[1].id(), all_packs[2].id()].into_iter().collect();
        let mut results: Vec<(PackId, ())> = Vec::new();
        let mut diags = Vec::new();
        replay_unsafe_abc_diff(
            &ctx,
            abc_view.abc().unwrap(),
            abc_view.id(),
            inv.identity().id,
            true,
            &all_packs,
            &selected,
            &|_, _| (),
            &mut results,
            &mut diags,
            |_ctx, pack, _trust, _cb| {
                if pack.script == 0 {
                    panic!("simulated pre-run failure");
                }
            },
        );
        assert!(results.is_empty());
        assert_eq!(diags.len(), 2, "expected only the 2 skipped diags: {diags:?}");
        assert!(diags.iter().all(|d| d.kind == DiagnosticKind::Other), "{diags:?}");
        assert!(diags.iter().all(|d| d.message.contains("skipped")), "{diags:?}");
        assert!(
            diags.iter().all(|d| !d.message.contains("decompilation error")),
            "an unselected panic must not expose the extra raw <unknown> warning: {diags:?}"
        );
        assert!(
            diags.iter().all(|d| !matches!(&d.location, Location::Pack { script: 0, .. })),
            "no diagnostic may be pinned to the unselected pack 0: {diags:?}"
        );

        // Case 2: selected pack 0 panics -> pack 0 gets ConversionPanic, selected pack 2 gets skipped diag.
        let selected2: BTreeSet<PackId> = [all_packs[0].id(), all_packs[2].id()].into_iter().collect();
        let mut results2: Vec<(PackId, ())> = Vec::new();
        let mut diags2 = Vec::new();
        replay_unsafe_abc_diff(
            &ctx,
            abc_view.abc().unwrap(),
            abc_view.id(),
            inv.identity().id,
            true,
            &all_packs,
            &selected2,
            &|_, _| (),
            &mut results2,
            &mut diags2,
            |_ctx, pack, _trust, _cb| {
                if pack.script == 0 {
                    panic!("simulated selected failure");
                }
            },
        );
        assert!(results2.is_empty());
        assert_eq!(
            diags2.len(),
            2,
            "expected 1 ConversionPanic + 1 skipped diag: {diags2:?}"
        );
        assert_eq!(diags2[0].kind, DiagnosticKind::ConversionPanic);
        assert_eq!(diags2[1].kind, DiagnosticKind::Other);
        assert!(diags2[1].message.contains("was skipped"));

        // Case 3: only the trailing pack 2 is selected; unselected pack 0 panics, pack 2 gets
        // the state-lost skip diagnostic with its own coordinates and no inner <unknown> warning.
        let selected3: BTreeSet<PackId> = [all_packs[2].id()].into_iter().collect();
        let mut results3: Vec<(PackId, ())> = Vec::new();
        let mut diags3 = Vec::new();
        replay_unsafe_abc_diff(
            &ctx,
            abc_view.abc().unwrap(),
            abc_view.id(),
            inv.identity().id,
            true,
            &all_packs,
            &selected3,
            &|_, _| (),
            &mut results3,
            &mut diags3,
            |_ctx, pack, _trust, _cb| {
                if pack.script == 0 {
                    panic!("simulated pre-run failure");
                }
            },
        );
        assert!(results3.is_empty());
        assert_eq!(diags3.len(), 1, "only the selected pack is diagnosed: {diags3:?}");
        assert_eq!(diags3[0].kind, DiagnosticKind::Other);
        assert!(diags3[0].message.contains("was skipped"));
        assert!(!diags3[0].message.contains("decompilation error"), "{diags3:?}");
        assert!(
            matches!(&diags3[0].location, Location::Pack { script: 2, .. }),
            "the single diagnostic pins the selected pack, not the unselected panicking pack: {diags3:?}"
        );

        // Case 4: an empty selection returns without touching any pack or emitting diagnostics.
        let mut results4: Vec<(PackId, ())> = Vec::new();
        let mut diags4 = Vec::new();
        replay_unsafe_abc_diff(
            &ctx,
            abc_view.abc().unwrap(),
            abc_view.id(),
            inv.identity().id,
            true,
            &all_packs,
            &BTreeSet::new(),
            &|_, _| (),
            &mut results4,
            &mut diags4,
            |_ctx, _pack, _trust, _cb| panic!("empty selection must not run a pack"),
        );
        assert!(results4.is_empty() && diags4.is_empty(), "{diags4:?}");
    }
}
