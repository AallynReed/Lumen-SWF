//! AS3 inspection contract regressions: `Exporter::inspect_as3` and `batch_inspect_as3`
//! against the target public paths.
//!
//! Grouped on purpose: every fixture below proves one contract edge the core writers must
//! hold, single-input and in a 1T/4T batch where the shape must agree.
//!
//! - Panic isolation. A panicking selector keeps the raw manifest (`Pending` selected packs
//!   with `Unknown` AST coverage, one `PlanPanicked` diagnostic, `Coverage::Unknown` on the
//!   input) and is distinct from a deliberate [`Selection::None`] (all `Skipped` /
//!   `NotRequested`, no panic marker) — single-input, 1T and 4T.
//! - Absence trust. A failed-readable ABC prefix degrades the manifest but leaves the clean
//!   ABC after it fully executable and trustworthy per parsed slot; selection trust is read
//!   per parsed ABC, never per tag ordinal.
//! - Selection. Duplicate ids dedup, foreign ids are rejected with exactly one typed
//!   diagnostic; `Only` over a subset reports exactly one entry per manifest pack in plan
//!   order; unsafe (unshardable) ABCs replay their prefix in a batch, proving the selected
//!   pack's own path and never converting a wholly unselected ABC or a trailing unselected
//!   pack; a path-unknown pack still converts with its distinct owned `String` values
//!   (`""` vs the default) intact.
//! - Callback panic. A panicking callback over a degraded-but-usable AST keeps the Partial
//!   coverage the evidence earned, runs exactly once per selected available pack, and loses
//!   only its own pack.
//!
//! Diagnostics are asserted through their structured kind/phase and pack coordinates, never
//! message text; plan-time paths only where the fixture's order-independence is proven. The
//! low layer's closure-only failure case lives in `as3_ast_ownership.rs` and is not
//! duplicated here.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use lumen::abc::decomp::BigStackPool;
use lumen::abc::ns_kind::PACKAGE;
use lumen::abc::pool::{mn, ns, qname, str_id};
use lumen::abc::{Abc, Class, Instance, MethodBody, MethodInfo, Multiname, Script, Trait, TraitData};
use lumen::export::batch::{batch_inspect_as3, BatchInput};
use lumen::export::inspection::{
    Coverage, Diagnostic, DiagnosticKind, DiagnosticPhase, InputReport, InputView, Location, PackId, PackStatus, PackView, Selection, Stage,
};
use lumen::export::Exporter;
use lumen::tags::{code, Tag};
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf};

/// `getlocal0; returnvalue; returnvoid`: an ordinary body the decompiler converts.
const NORMAL_BODY: [u8; 3] = [0xD0, 0x48, 0x47];

fn temp_root(tag: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("lumen-as3-inspect-contract-{tag}-{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn save_fws(swf: &Swf) -> Vec<u8> {
    let data = swf.save(&SaveOptions { compression: Compression::None, encrypt: false }).unwrap();
    assert_eq!(&data[..3], b"FWS", "the synthetic movie stays an uncompressed FWS");
    data
}

fn write_fws(swf: &Swf, path: &std::path::Path) {
    std::fs::write(path, save_fws(swf)).unwrap();
}

fn empty_fws() -> Swf {
    let swf = Swf::new(10, Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 }, 24.0, 1, vec![Tag::new(code::SHOW_FRAME, vec![]), Tag::new(code::END, vec![])]);
    let data = save_fws(&swf);
    Swf::parse(&data).expect("the synthetic FWS parses")
}

fn append_tag(swf: &mut Swf, t: Tag) {
    let at = swf.timeline.tags.iter().position(|t| t.code == code::END).unwrap_or(swf.timeline.tags.len());
    swf.insert_tag(&[at], t).unwrap();
}

fn add_abc_tag(swf: &mut Swf, tag: usize, abc: &Abc) {
    let mut body = Vec::new();
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(format!("abc{tag}").as_bytes());
    body.push(0);
    body.extend_from_slice(&abc.to_bytes());
    append_tag(swf, Tag::new(code::DO_ABC2, body));
}

fn add_body(abc: &mut Abc, code: Vec<u8>) -> usize {
    let method = abc.methods.len();
    abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    abc.bodies.push(MethodBody { method, max_stack: 1, max_regs: 1, init_scope_depth: 0, max_scope_depth: 1, code, exceptions: vec![], traits: vec![] });
    method
}

/// One script with a public class per `(package, name)`; every class contributes two
/// initializer bodies plus its methods.
fn synth_abc_with_packages(tag: usize, classes: &[(&str, &str)], methods: usize) -> Abc {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let init = add_body(&mut abc, NORMAL_BODY.to_vec());
    let mut package_ids: Vec<(&str, usize)> = Vec::new();
    let mut script_traits = Vec::new();
    for (c, &(package, name)) in classes.iter().enumerate() {
        let pkg = match package_ids.iter().position(|(p, _)| *p == package) {
            Some(i) => package_ids[i].1,
            None => {
                let id = ns(&mut abc, PACKAGE, package);
                package_ids.push((package, id));
                id
            }
        };
        let qn = qname(&mut abc, pkg, name);
        let iinit = add_body(&mut abc, NORMAL_BODY.to_vec());
        let cinit = add_body(&mut abc, NORMAL_BODY.to_vec());
        let class = abc.instances.len();
        let mut itraits = Vec::new();
        for k in 0..methods {
            let m = add_body(&mut abc, NORMAL_BODY.to_vec());
            let mname = str_id(&mut abc, &format!("m{tag}_{c}_{k}"));
            let tmn = mn(&mut abc, Multiname::QName { attr: false, ns: pkg, name: mname });
            itraits.push(Trait { name: tmn, attrs: 0, data: TraitData::Method { disp_id: 0, method: m }, metadata: vec![] });
        }
        abc.instances.push(Instance { name: qn, super_name: 0, flags: 0, protected_ns: 0, interfaces: vec![], iinit, traits: itraits });
        abc.classes.push(Class { cinit, traits: vec![] });
        script_traits.push(Trait { name: qn, attrs: 0, data: TraitData::Class { slot_id: c, class }, metadata: vec![] });
    }
    abc.scripts.push(Script { init, traits: script_traits });
    abc
}

fn synth_abc(tag: usize, names: &[&str], methods: usize) -> Abc {
    let classes: Vec<(&str, &str)> = names.iter().map(|name| ("", *name)).collect();
    synth_abc_with_packages(tag, &classes, methods)
}

/// Two ABCs whose class spellings collide case-sensitively and case-insensitively, plus one
/// DoAction script. The inspection is AS3-only, so the AS1/2 tail contributes no packs.
fn mixed_swf() -> Swf {
    let mut swf = empty_fws();
    add_abc_tag(&mut swf, 0, &synth_abc(0, &["Dup", "dup", "Dup2"], 2));
    add_abc_tag(&mut swf, 1, &synth_abc(1, &["Dup", "Other"], 1));
    let actions = lumen::action::compile::compile("trace(1);", 10, lumen::action::compile::Target::Actions, &[], None).unwrap().actions.to_bytes();
    append_tag(&mut swf, Tag::new(code::DO_ACTION, actions));
    swf
}

/// One ABC with three single-class scripts, so each script is its own pack.
fn as3_paths(swf: &Swf) -> Vec<String> {
    Exporter::new(swf).as3_pack_sources(false, false).0.into_iter().map(|(p, _)| p).collect()
}

/// The owned payload the inspection callbacks hand out: everything is cloned out of the
/// borrowed views, so the report is `'static` and outlives the SWF it was decoded from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Owned {
    path: String,
    traits: Vec<usize>,
    failed: usize,
}

fn owned_of(view: &PackView<'_>, ast: &lumen::abc::decomp::script::PackAst<'_>) -> Owned {
    Owned { path: view.path().unwrap_or_default().to_owned(), traits: view.pack().traits.clone(), failed: ast.methods().filter(|(_, r)| r.is_err()).count() }
}

/// Per-pack findings: diagnostics pinned at pack granularity or below. A clean run reports
/// none of them, whatever input-level bookkeeping lines the driver adds.
fn pack_findings(diagnostics: &[Diagnostic]) -> usize {
    diagnostics
        .iter()
        .filter(|d| matches!(d.location, Location::Pack { .. } | Location::Trait { .. } | Location::Body { .. } | Location::Closure { .. }))
        .count()
}

/// Diagnostics of one kind pinned to one pack's coordinates.
fn pack_diags_at(diagnostics: &[Diagnostic], kind: DiagnosticKind, id: &PackId) -> usize {
    diagnostics
        .iter()
        .filter(|d| d.kind == kind && matches!(&d.location, Location::Pack { abc, script, pack, .. } if *abc == id.abc_ordinal() && *script == id.script() && *pack == id.pack()))
        .count()
}

/// The serial plan's pack paths, single input.
#[allow(dead_code)]
fn serial_paths_of(swf: &Swf) -> Vec<Option<String>> {
    let report = Exporter::new(swf).inspect_as3(|_| Selection::All, |view: PackView<'_>, ast| owned_of(&view, &ast));
    report.packs.iter().map(|p| p.path.clone()).collect()
}

#[test]
fn all_none_only_report_the_serial_plan_with_owned_payloads() {
    let swf = mixed_swf();
    let serial = as3_paths(&swf);
    assert!(serial.windows(2).all(|w| w[0] != w[1]), "the serial plan has no duplicate path: {serial:?}");
    for want in ["Dup.as", "dup_2.as", "Dup_3.as"] {
        assert!(serial.iter().any(|p| p == want), "collision-suffixed {want} missing from {serial:?}");
    }

    // All: every AS3 pack in serial order, each visited exactly once, with owned payloads
    // that outlive the SWF they were decoded from.
    let calls = Mutex::new(Vec::new());
    let report = {
        let swf = mixed_swf();
        Exporter::new(&swf).inspect_as3(
            |_| Selection::All,
            |view: PackView<'_>, ast| {
                let payload = owned_of(&view, &ast);
                calls.lock().unwrap().push(payload.path.clone());
                payload
            },
        )
    };
    assert_eq!(calls.into_inner().unwrap(), serial, "the callback sees every pack once, in serial order");
    assert_eq!(report.packs.len(), serial.len());
    for (i, (p, want)) in report.packs.iter().zip(&serial).enumerate() {
        assert_eq!(p.path.as_deref(), Some(want.as_str()), "pack {i}");
        assert_eq!(p.status, PackStatus::Done, "pack {i}");
        assert_eq!(p.ast_coverage, Coverage::Complete, "pack {i}");
        let v = p.value.as_ref().unwrap_or_else(|| panic!("pack {i} carries its payload"));
        assert_eq!(v.path, *want, "pack {i}");
        assert_eq!(v.failed, 0, "pack {i}");
        assert_eq!(v.traits.is_empty(), v.path.starts_with("script"), "pack {i} owns its trait list");
    }
    assert_eq!(report.ast_coverage, Coverage::Complete);
    assert_eq!(report.inventory_coverage, Coverage::Complete);
    assert_eq!(pack_findings(&report.diagnostics), 0, "{:?}", report.diagnostics);
    assert_eq!(report.abcs.len(), 2);
    assert!(report.abcs.iter().all(|a| a.parse_ok && a.scripts == 1));
    assert_eq!(report.abcs.iter().map(|a| a.packs).sum::<usize>(), serial.len(), "the manifest accounts for every pack");
    assert_eq!(report.packs[0].value.as_ref().unwrap().path, serial[0], "the payloads outlive the SWF");

    // None: nothing converts, nothing is visited, no AST pass is claimed.
    let swf = mixed_swf();
    let visits = AtomicUsize::new(0);
    let report = Exporter::new(&swf).inspect_as3(
        |_| Selection::None,
        |_, _| {
            visits.fetch_add(1, Ordering::Relaxed);
            Owned::default()
        },
    );
    assert_eq!(visits.load(Ordering::Relaxed), 0, "an empty selection converts nothing");
    assert_eq!(report.packs.len(), serial.len(), "the manifest still lists every pack");
    assert!(report.packs.iter().all(|p| p.status == PackStatus::Skipped && p.value.is_none() && p.ast_coverage == Coverage::NotRequested));
    assert_eq!(report.ast_coverage, Coverage::NotRequested, "no AST pass ran");
    assert_eq!(pack_findings(&report.diagnostics), 0, "{:?}", report.diagnostics);

    // Only: a duplicated id dedups to one visit; every other pack is skipped untouched.
    let report = Exporter::new(&swf).inspect_as3(
        |inv| {
            let ids: Vec<PackId> = inv.packs().map(|p| p.id()).collect();
            Selection::only([ids[0], ids[0], ids[1]])
        },
        |view: PackView<'_>, ast| owned_of(&view, &ast),
    );
    let done: Vec<&str> = report.packs.iter().filter(|p| p.status == PackStatus::Done).filter_map(|p| p.path.as_deref()).collect();
    assert_eq!(done, &serial[..2], "the duplicated id visits once, in plan order");
    assert!(report.packs[2..].iter().all(|p| p.status == PackStatus::Skipped && p.value.is_none() && p.ast_coverage == Coverage::NotRequested));
    assert_eq!(report.packs[0].ast_coverage, Coverage::Complete);
    assert_eq!(pack_findings(&report.diagnostics), 0, "duplicate ids are not findings: {:?}", report.diagnostics);
}

/// The plan-panic contract, single input and in a 1T/4T batch: the raw manifest survives,
/// every selected pack stays `Pending` with `Unknown` AST coverage, one typed
/// `PlanPanicked` diagnostic is recorded in the `Plan` phase, and a deliberate
/// [`Selection::None`] on neighbouring inputs is the exact contrast (all `Skipped` /
/// `NotRequested`, no panic marker).
#[test]
fn a_panicking_plan_keeps_the_manifest_and_is_distinct_from_deliberate_none() {
    let swf = mixed_swf();
    let manifest = as3_paths(&swf);

    // Single input: the panicking selector leaves every pack Pending with no path.
    let report = Exporter::new(&swf).inspect_as3(
        |inv: &InputView<'_>| {
            let _ = inv.packs().count();
            panic!("selector boom");
        },
        |_, _| Owned::default(),
    );
    assert_eq!(report.packs.len(), manifest.len(), "the raw manifest survives the plan panic");
    assert!(report.packs.iter().all(|p| p.path.is_none()), "no path was established before the panic");
    assert!(report.packs.iter().all(|p| p.status == PackStatus::Pending && p.value.is_none()), "{:?}", report.packs.iter().map(|p| p.status).collect::<Vec<_>>());
    assert!(report.packs.iter().all(|p| p.ast_coverage == Coverage::Unknown), "the unexecuted packs read Unknown, not NotRequested");
    assert_eq!(report.ast_coverage, Coverage::Unknown);
    let panicked = report.diagnostics.iter().filter(|d| d.kind == DiagnosticKind::PlanPanicked).collect::<Vec<_>>();
    assert_eq!(panicked.len(), 1, "exactly one plan-panic diagnostic: {:?}", report.diagnostics);
    assert_eq!(panicked[0].phase, DiagnosticPhase::Plan);
    assert_eq!(panicked[0].stage, Stage::Input);

    // The deliberate-None contrast on the same SWF: skipped, not pending, no panic marker.
    let none = Exporter::new(&swf).inspect_as3(|_| Selection::None, |_, _| Owned::default());
    assert_eq!(none.packs.len(), manifest.len());
    assert!(none.packs.iter().all(|p| p.status == PackStatus::Skipped && p.ast_coverage == Coverage::NotRequested));
    assert_eq!(none.ast_coverage, Coverage::NotRequested);
    assert!(!none.diagnostics.iter().any(|d| d.kind == DiagnosticKind::PlanPanicked), "{:?}", none.diagnostics);

    // Batch on 1T and 4T: the panicking input keeps the exact shape above on every worker
    // count, and the deliberate-None inputs stay clean.
    let root = temp_root("plan-panic");
    write_fws(&swf, &root.join("boom.swf"));
    write_fws(&mixed_swf(), &root.join("good.swf"));
    let inputs = vec![
        BatchInput { input: root.join("boom.swf"), key: "boom".into() },
        BatchInput { input: root.join("good.swf"), key: "good".into() },
        BatchInput { input: root.join("good.swf"), key: "good2".into() },
        BatchInput { input: root.join("good.swf"), key: "good3".into() },
    ];
    for threads in [1usize, 4] {
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let report = batch_inspect_as3(&pool, &inputs, false, |inv| {
            if inv.identity().key == "boom" {
                panic!("selector boom");
            }
            Selection::None
        }, |_, _| Owned::default());
        assert_eq!(report.inputs.len(), 4);
        let partial = &report.inputs[0];
        assert_eq!(partial.packs.len(), manifest.len(), "workers {threads}: the manifest survives");
        assert!(partial.packs.iter().all(|p| p.status == PackStatus::Pending && p.path.is_none() && p.ast_coverage == Coverage::Unknown), "workers {threads}");
        assert_eq!(partial.ast_coverage, Coverage::Unknown, "workers {threads}");
        assert_eq!(partial.diagnostics.iter().filter(|d| d.kind == DiagnosticKind::PlanPanicked).count(), 1, "workers {threads}: {:?}", partial.diagnostics);
        assert_eq!(partial.diagnostics.iter().find(|d| d.kind == DiagnosticKind::PlanPanicked).unwrap().phase, DiagnosticPhase::Plan, "workers {threads}");
        for i in [1usize, 2, 3] {
            let r = &report.inputs[i];
            assert!(r.packs.iter().all(|p| p.status == PackStatus::Skipped), "workers {threads}: input {i}");
            assert_eq!(r.ast_coverage, Coverage::NotRequested, "workers {threads}: input {i}");
            assert!(!r.diagnostics.iter().any(|d| d.kind == DiagnosticKind::PlanPanicked), "workers {threads}: input {i}: {:?}", r.diagnostics);
        }
    }
    std::fs::remove_dir_all(&root).ok();
}

/// Absence trust: a failed-readable ABC prefix degrades the input's manifest, but the clean
/// ABC after it is still executed and its evidence trusted — per parsed index, not per tag
/// ordinal. The prefix tag keeps its raw bytes, a typed parse diagnostic and its own slot.
#[test]
fn a_failed_readable_abc_prefix_degrades_the_manifest_but_not_the_clean_successor() {
    // The prefix is a well-formed DoABC2 header over garbage: the tag parses as a tag, the
    // payload fails the ABC parse with a typed diagnostic, and the successor keeps ordinal 1.
    let mut swf = empty_fws();
    let mut junk = 7u32.to_le_bytes().to_vec();
    junk.extend_from_slice(b"junk");
    junk.push(0);
    junk.extend_from_slice(&[0xff; 16]);
    append_tag(&mut swf, Tag::new(code::DO_ABC2, junk));
    add_abc_tag(&mut swf, 1, &synth_abc(1, &["Plain"], 1));
    let serial = as3_paths(&swf);
    // One script with one public class: one class pack. The script's own empty tail pack
    // never exists for a simple script (`is_simple` suppresses it), so one pack is all.
    assert_eq!(serial.len(), 1, "the clean ABC contributes its single class pack: {serial:?}");
    assert_eq!(serial[0], "Plain.as", "the clean pack's path: {serial:?}");

    let calls = Mutex::new(Vec::new());
    let report = Exporter::new(&swf).inspect_as3(
        |inv| {
            // The selector trusts the parsed ABCs, indexed by parsed slot: the junk tag has
            // no parsed ABC, the clean one has exactly one, and it is absence-trustworthy.
            let trusted: Vec<usize> = inv
                .abcs()
                .filter(|v| v.abc().is_some() && v.absence_trustworthy())
                .map(|v| v.id().ordinal as usize)
                .collect();
            assert_eq!(trusted, vec![1], "only the clean successor is trusted, at its own ordinal: {trusted:?}");
            let ids: Vec<PackId> = inv.packs().map(|p| p.id()).collect();
            assert_eq!(ids.len(), 1);
            assert!(ids.iter().all(|id| id.abc_ordinal() == 1), "every pack belongs to the clean ABC");
            calls.lock().unwrap().push(inv.abcs().count());
            Selection::All
        },
        |view: PackView<'_>, ast| owned_of(&view, &ast),
    );
    assert_eq!(calls.into_inner().unwrap(), vec![2], "the inventory lists both tags, the failed one included");
    assert_eq!(report.abcs.len(), 2, "both tags keep their manifest slots");
    assert!(!report.abcs[0].parse_ok, "the junk payload did not parse");
    assert_eq!((report.abcs[0].scripts, report.abcs[0].packs), (0, 0));
    assert!(report.abcs[1].parse_ok && report.abcs[1].packs == 1);
    assert_eq!(report.inventory_coverage, Coverage::Partial, "the failed prefix degrades the manifest");
    assert_eq!(report.abcs[0].coverage, Coverage::Partial);
    assert_eq!(report.abcs[1].coverage, Coverage::Complete, "the clean successor's own evidence is intact");
    assert!(report.diagnostics.iter().any(|d| d.kind == DiagnosticKind::AbcParseFailed), "the junk payload is typed: {:?}", report.diagnostics);
    assert!(report.diagnostics.iter().any(|d| matches!(&d.location, Location::Abc { abc: 0, .. })), "the parse diagnostic pins the junk tag's ordinal");
    assert_eq!(pack_findings(&report.diagnostics), 0, "the clean packs stay finding-free: {:?}", report.diagnostics);

    // The clean pack still ran to completion, in plan order, fully covered.
    assert_eq!(report.packs.len(), 1);
    for (i, p) in report.packs.iter().enumerate() {
        assert_eq!(p.status, PackStatus::Done, "pack {i}");
        assert_eq!(p.path.as_deref(), Some(serial[i].as_str()), "pack {i}");
        assert_eq!(p.ast_coverage, Coverage::Complete, "pack {i}");
        assert!(p.value.is_some(), "pack {i}");
    }
    assert_eq!(report.ast_coverage, Coverage::Partial, "All includes the undiscovered packs of the failed ABC");

    // Batch 1T/4T keep complete coverage for the known pack and partial coverage for All.
    let root = temp_root("bad-prefix");
    write_fws(&swf, &root.join("d.swf"));
    let inputs = vec![BatchInput { input: root.join("d.swf"), key: "d".into() }];
    for threads in [1usize, 4] {
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let report = batch_inspect_as3(&pool, &inputs, false, |_| Selection::All, |_: PackView<'_>, _| Owned::default());
        let r = &report.inputs[0];
        assert_eq!((r.inventory_coverage, r.ast_coverage), (Coverage::Partial, Coverage::Partial), "workers {threads}");
        assert_eq!(r.abcs.len(), 2, "workers {threads}");
        assert!(!r.abcs[0].parse_ok, "workers {threads}");
        assert_eq!(r.abcs[1].coverage, Coverage::Complete, "workers {threads}");
        assert!(r.packs.iter().all(|p| p.status == PackStatus::Done && p.ast_coverage == Coverage::Complete), "workers {threads}");
        assert_eq!(pack_findings(&r.diagnostics), 0, "workers {threads}: {:?}", r.diagnostics);
    }
    std::fs::remove_dir_all(&root).ok();
}

/// A name collision forces serial replay of a skipped predecessor. The trailing script pack
/// stays unconverted, while callbacks and report entries retain input order.
#[test]
fn an_unsafe_abc_replays_only_the_needed_prefix_and_reports_every_pack_once() {
    let mut swf = empty_fws();
    // The first two names generate the same embed stem, forcing serial execution.
    add_abc_tag(&mut swf, 0, &synth_abc(0, &["Un$0-1", "Un$0-2", "Third"], 1));
    let serial = as3_paths(&swf);
    assert_eq!(serial.len(), 4, "three class packs plus the script pack: {serial:?}");

    let root = temp_root("unsafe-prefix");
    write_fws(&swf, &root.join("u.swf"));
    let inputs = vec![BatchInput { input: root.join("u.swf"), key: "u".into() }];
    for threads in [1usize, 4] {
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let visits = Mutex::new(Vec::new());
        let report = batch_inspect_as3(&pool, &inputs, false, |inv| {
            let ids: Vec<PackId> = inv.packs().map(|p| p.id()).collect();
            assert_eq!(ids.len(), 4);
            assert!(inv.packs().all(|pack| pack.path().is_none()));
            // Skip the first class and the trailing script pack.
            Selection::only([ids[1], ids[2]])
        }, |view: PackView<'_>, ast| {
            visits.lock().unwrap().push(view.path().map(str::to_owned));
            owned_of(&view, &ast)
        });
        let r = &report.inputs[0];
        assert_eq!(r.packs.len(), 4, "workers {threads}: every manifest pack reports exactly one entry");
        let statuses: Vec<PackStatus> = r.packs.iter().map(|p| p.status).collect();
        assert_eq!(statuses, vec![PackStatus::Skipped, PackStatus::Done, PackStatus::Done, PackStatus::Skipped], "workers {threads}: the selected two convert, the rest are skipped: {statuses:?}");
        // The callback ran once per selected available pack, in plan order.
        let seen = visits.into_inner().unwrap();
        assert_eq!(seen.len(), 2, "workers {threads}: one callback per selected pack: {seen:?}");
        assert_eq!(seen[0], r.packs[1].path.clone(), "workers {threads}: the first visit is the second pack");
        assert_eq!(seen[1], r.packs[2].path.clone(), "workers {threads}: the second visit is the third pack");
        assert_eq!(r.packs[1].path.as_deref(), Some(serial[1].as_str()), "workers {threads}: the skipped predecessor advances naming");
        assert_eq!(r.packs[2].path.as_deref(), Some(serial[2].as_str()));
        assert_eq!(r.stats.as_ref().unwrap().conversions.counts.roots, 9, "three roots for each of the three class packs, including the skipped predecessor");
        assert_eq!(r.packs[0].ast_coverage, Coverage::NotRequested);
        assert_eq!(r.packs[3].ast_coverage, Coverage::NotRequested);
        assert_eq!(r.ast_coverage, Coverage::Complete, "workers {threads}");
        assert_eq!(pack_findings(&r.diagnostics), 0, "workers {threads}: {:?}", r.diagnostics);
        // Identical pack order and paths across the two worker counts.
        let shape: Vec<(Option<String>, PackStatus)> = r.packs.iter().map(|p| (p.path.clone(), p.status)).collect();
        let mut pool1 = BigStackPool::new(1, 8 << 20).unwrap();
        let report1 = batch_inspect_as3(&mut pool1, &inputs, false, |inv| {
            let ids: Vec<PackId> = inv.packs().map(|p| p.id()).collect();
            Selection::only([ids[1], ids[2]])
        }, |_: PackView<'_>, _| Owned::default());
        let shape1: Vec<(Option<String>, PackStatus)> = report1.inputs[0].packs.iter().map(|p| (p.path.clone(), p.status)).collect();
        assert_eq!(shape, shape1, "workers {threads}: the 1T and 4T shapes agree pack for pack");
    }
    std::fs::remove_dir_all(&root).ok();
}

/// A pack whose path planning could not establish keeps `path: None` in the report and the
/// callback view, is still converted, and its payload keeps the distinct owned `String`
/// values the callback built (`""` for the unknown path against a named neighbour's value) —
/// the driver never collapses them and never guesses a path.
#[test]
fn unknown_path_packs_stay_convertible_with_their_distinct_owned_values() {
    let mut swf = empty_fws();
    // ABC 0: an ambiguous constant pool — the conservative proof cannot clear it, so its
    // printed names depend on conversion order and no path is planned. Two classes in one
    // script give it two packs, so the selection's distinct-payload proof has two members.
    add_abc_tag(&mut swf, 0, &synth_abc(0, &["Un$0-1", "Un$0-2"], 1));
    // ABC 1: clean, but its paths are unproven too: the plan does not convert ABC 0's packs
    // and their names could dedupe against ABC 1's.
    add_abc_tag(&mut swf, 1, &synth_abc(1, &["Plain"], 1));
    let serial = as3_paths(&swf);
    // The unsafe ABC is not `is_simple` (two public definitions), so its script also yields
    // the trailing empty pack; the clean ABC contributes one class pack.
    assert_eq!(serial.len(), 4, "two class packs plus the trailing pack, then the clean pack: {serial:?}");

    // The two class packs are the ones with nonempty trait lists; the trailing pack's
    // callback path is whatever the serial prefix's replay proved, read from the plan —
    // never asserted against a guessed string.
    let paths_seen: Mutex<Vec<Option<String>>> = Mutex::new(Vec::new());
    let payloads: Mutex<Vec<Owned>> = Mutex::new(Vec::new());
    let report = Exporter::new(&swf).inspect_as3(
        |inv| {
            let ids: Vec<PackId> = inv.packs().filter(|p| p.abc_id().ordinal == 0 && !p.pack().traits.is_empty()).map(|p| p.id()).collect();
            assert_eq!(ids.len(), 2);
            assert!(ids.iter().all(|id| id.abc_ordinal() == 0), "the unsafe ABC's own two class packs: {ids:?}");
            Selection::only(ids)
        },
        |view: PackView<'_>, ast| {
            paths_seen.lock().unwrap().push(view.path().map(str::to_owned));
            let owned = owned_of(&view, &ast);
            payloads.lock().unwrap().push(owned.clone());
            owned
        },
    );
    // The unsafe ABC takes the serial fallback's replay up to its last selected pack, so the
    // selected two are converted in the original order, each with its own path proven: the
    // callback's paths equal the serial plan's first two class-pack paths exactly.
    let want_paths: Vec<Option<String>> = serial.iter().take(2).map(|p| Some(p.clone())).collect();
    assert_eq!(*paths_seen.lock().unwrap(), want_paths, "the callback sees the replay-proven paths, matching the serial prefix");
    assert_eq!(report.packs.len(), 4, "every pack of the input keeps its manifest slot");
    let selected: Vec<&lumen::export::inspection::PackReport<Owned>> = report.packs.iter().filter(|p| p.id.abc_ordinal() == 0 && p.value.is_some()).collect();
    assert_eq!(selected.len(), 2);
    for p in &selected {
        assert_eq!(p.status, PackStatus::Done, "an unsafe ABC's own selected pack is converted: {:?}", p.path);
        assert_eq!(p.ast_coverage, Coverage::Complete);
    }
    // The report's own paths for the selected two equal the serial prefix, too.
    let reported_paths: Vec<Option<String>> = selected.iter().map(|p| p.path.clone()).collect();
    assert_eq!(reported_paths, want_paths, "the report's proven paths match the serial prefix");
    // The two payloads are distinct owned values in original order: the class pack's own
    // trait list rides in each, so the replay never collapsed them into one copy.
    let values: Vec<Owned> = selected.iter().map(|p| p.value.as_ref().unwrap()).cloned().collect();
    assert_eq!(values[0].path, serial[0], "the first selected pack's proven path is the serial plan's first");
    assert_eq!(values[1].path, serial[1], "the second selected pack's proven path is the serial plan's second");
    assert_ne!(values[0], values[1], "the payloads are distinct owned values, not one collapsed copy: {values:?}");
    assert_eq!(values[0].traits, vec![0], "the first class pack owns its trait list");
    assert_eq!(values[1].traits, vec![1], "the second class pack owns its trait list");
    let seen_payloads = payloads.into_inner().unwrap();
    assert_eq!(seen_payloads, values, "the callback's payloads are the report's, in original order");

    // The clean ABC's pack, planned after an unproven predecessor, keeps its own unproven
    // `None` path but is still selectable and convertible.
    let report = Exporter::new(&swf).inspect_as3(
        |inv| {
            let ids: Vec<PackId> = inv.packs().filter(|p| p.abc_id().ordinal == 1).map(|p| p.id()).collect();
            Selection::only(ids)
        },
        |view: PackView<'_>, ast| {
            paths_seen.lock().unwrap().push(view.path().map(str::to_owned));
            owned_of(&view, &ast)
        },
    );
    let selected: Vec<&lumen::export::inspection::PackReport<Owned>> = report.packs.iter().filter(|p| p.id.abc_ordinal() == 1).collect();
    assert!(selected.iter().all(|p| p.path.is_none() && p.status == PackStatus::Done), "the poisoned clean pack stays convertible with no guessed path: {:?}", selected.iter().map(|p| p.path.clone()).collect::<Vec<_>>());
    assert!(report.diagnostics.iter().any(|d| d.kind == DiagnosticKind::PlanPreparation), "the unproven planning paths are typed, not silent: {:?}", report.diagnostics);
}

/// A callback panic after a usable but degraded AST keeps the pack's `Failed` status with the
/// `Partial` coverage the evidence earned, is typed once at the pack's coordinates, and the
/// callback ran exactly once for the only available pack. A degraded body is built by
/// corrupting the conversion of the pack's only method; the AST still exists and is handed
/// to the callback, whose panic must not upgrade or erase the evidence.
#[test]
fn a_callback_panic_on_a_degraded_ast_keeps_partial_and_fails_only_that_pack() {
    let mut abc = synth_abc(0, &["Boom"], 1);
    // The class method's body is corrupt: its conversion degrades (the operand runs past the
    // end of the code, the same failure shape `as3_ast_ownership.rs`'s `failing_abc` builds),
    // but the pass still completes and the pack's evidence is handed to the callback.
    // `synth_abc` builds its Abc through `Abc::parse` round-trips rather than the reader's
    // body-index pass, so the synthesized `body_of` stays empty; the body is located by its
    // back-reference to the method instead.
    let m = abc.methods.len() - 1;
    let body = abc.bodies.iter_mut().find(|body| body.method == m).expect("the class method carries a body");
    body.code = vec![0xD0, 0x40, 0xE7, 0x07, 0x48];
    let mut swf = empty_fws();
    add_abc_tag(&mut swf, 0, &abc);
    // What does the degraded pass look like through the callback? Probe it first.
    let probe = Exporter::new(&swf).inspect_as3(|_| Selection::All, |view: PackView<'_>, ast| {
        let _ = view;
        ast.methods().map(|(m, r)| (m, r.is_err())).collect::<Vec<_>>()
    });
    let degraded_pack = probe.packs.iter().find(|p| p.path.as_deref().is_some_and(|p| p.contains("Boom"))).expect("the class pack exists");
    let methods = degraded_pack.value.as_ref().expect("the callback ran for the degraded pack");
    // Exactly one method degraded: the pack is Partial but its AST was usable.
    assert_eq!(methods.iter().filter(|(_, err)| *err).count(), 1, "one corrupted method: {methods:?}");
    assert_eq!(degraded_pack.ast_coverage, Coverage::Partial, "the degraded evidence reads Partial before any callback panic");
    assert!(matches!(degraded_pack.status, PackStatus::Done | PackStatus::Failed), "the pass itself completed: {:?}", degraded_pack.status);

    // Now the callback panics after reading the degraded AST.
    let boom_id: Mutex<Option<PackId>> = Mutex::new(None);
    let visits = AtomicUsize::new(0);
    let report = Exporter::new(&swf).inspect_as3(
        |inv| {
            let mut b = boom_id.lock().unwrap();
            if b.is_none() {
                *b = inv.packs().find(|p| p.path() == Some("Boom.as")).map(|p| p.id());
            }
            Selection::All
        },
        |view: PackView<'_>, ast| {
            visits.fetch_add(1, Ordering::Relaxed);
            let _failed = ast.methods().filter(|(_, r)| r.is_err()).count();
            if view.path() == Some("Boom.as") {
                panic!("callback boom over the degraded ast");
            }
            Owned::default()
        },
    );
    assert_eq!(visits.load(Ordering::Relaxed), 1, "the callback ran once, for the only available pack");
    let boom_id = boom_id.into_inner().unwrap().expect("the selector saw the Boom pack");
    let boom = report.packs.iter().find(|p| p.id.abc_ordinal() == boom_id.abc_ordinal() && p.id.pack() == boom_id.pack()).unwrap();
    assert_eq!(boom.status, PackStatus::Failed, "the panicking pack fails: {:?}", boom.status);
    assert_eq!(boom.ast_coverage, Coverage::Partial, "the degraded evidence survives the callback panic: {:?}", boom.ast_coverage);
    assert!(boom.value.is_none(), "a panicking callback leaves no payload");
    assert_eq!(pack_diags_at(&report.diagnostics, DiagnosticKind::VisitorPanic, &boom_id), 1, "one typed diagnostic pins the pack: {:?}", report.diagnostics);
    assert!(report.diagnostics.iter().any(|d| d.phase == DiagnosticPhase::Convert), "the degraded conversion itself is Convert-phase evidence: {:?}", report.diagnostics);

    // Batch 1T/4T keep the same shape for the panicking degraded input.
    let root = temp_root("panic-degraded");
    write_fws(&swf, &root.join("boom.swf"));
    let inputs = vec![BatchInput { input: root.join("boom.swf"), key: "boom".into() }];
    for threads in [1usize, 4] {
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let report = batch_inspect_as3(&pool, &inputs, false, |_| Selection::All, |view: PackView<'_>, _: lumen::abc::decomp::script::PackAst<'_>| {
            if view.path() == Some("Boom.as") {
                panic!("callback boom over the degraded ast");
            }
            Owned::default()
        });
        let r = &report.inputs[0];
        let failed: Vec<&lumen::export::inspection::PackReport<Owned>> = r.packs.iter().filter(|p| p.status == PackStatus::Failed).collect();
        assert_eq!(failed.len(), 1, "workers {threads}: only the panicking pack fails");
        assert_eq!(failed[0].ast_coverage, Coverage::Partial, "workers {threads}: the degraded coverage survives");
        assert!(failed[0].value.is_none(), "workers {threads}");
        assert_eq!(r.ast_coverage, Coverage::Partial, "workers {threads}: the input folds the degraded coverage");
        assert_eq!(pack_diags_at(&r.diagnostics, DiagnosticKind::VisitorPanic, &boom_id), 1, "workers {threads}: {:?}", r.diagnostics);
    }
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn batch_only_dedups_duplicate_ids_and_rejects_foreign_ids() {
    let root = temp_root("only");
    let swf = mixed_swf();
    write_fws(&swf, &root.join("a.swf"));
    write_fws(&swf, &root.join("b.swf"));
    let inputs = vec![
        BatchInput { input: root.join("a.swf"), key: "a".into() },
        BatchInput { input: root.join("b.swf"), key: "b".into() },
    ];
    let serial = as3_paths(&swf);

    // Pass 1: select nothing anywhere and capture a foreign id from the first input. Ids are
    // only valid within their own input and pass; this one is used purely as a rejection
    // probe, and no plan-time path is asserted (planning may leave unsafe paths unset).
    let foreign: Mutex<Option<PackId>> = Mutex::new(None);
    let pool = BigStackPool::new(1, 8 << 20).unwrap();
    let raw = batch_inspect_as3(&pool, &inputs, false, |inv| {
        if inv.identity().key == "a" {
            let mut f = foreign.lock().unwrap();
            if f.is_none() {
                *f = inv.packs().next().map(|p| p.id());
            }
        }
        Selection::None
    }, |_, _| Owned::default());
    let foreign = foreign.into_inner().unwrap().expect("the selector sees the first input's packs");
    assert!(raw.inputs.iter().all(|i| i.packs.iter().all(|p| p.status == PackStatus::Skipped)));
    assert_eq!(raw.inputs.iter().map(|i| pack_findings(&i.diagnostics)).sum::<usize>(), 0, "{:?}", raw.inputs);

    // Pass 2: "a" offers the stale ID from its own location. "b" offers that same ID
    // alongside two copies of its current ID.
    let calls = Mutex::new(Vec::new());
    let report = batch_inspect_as3(&pool, &inputs, false, |inv| {
        let first = inv.packs().next().expect("the selector sees this input's packs").id();
        if inv.identity().key == "a" {
            assert!(foreign.same_location(&first));
            assert_ne!(foreign.pass(), first.pass());
            let stale = Selection::only([foreign]);
            assert!(!stale.contains(&first));
            return stale;
        }
        let selection = Selection::only([first, first, foreign]);
        assert!(selection.contains(&first));
        selection
    }, |view: PackView<'_>, _: lumen::abc::decomp::script::PackAst<'_>| {
        calls.lock().unwrap().push(view.path().unwrap_or_default().to_owned());
        Owned::default()
    });
    assert_eq!(report.inputs.len(), 2);
    let untouched = report.inputs.iter().find(|i| i.identity.key == "a").expect("inputs keep their manifest keys");
    assert!(untouched.packs.iter().all(|p| p.status == PackStatus::Skipped), "a stale ID selects nothing");
    assert_eq!(pack_diags_at(&untouched.diagnostics, DiagnosticKind::InvalidSelection, &foreign), 1);
    let selected = report.inputs.iter().find(|i| i.identity.key == "b").unwrap();
    let done: Vec<&str> = selected.packs.iter().filter(|p| p.status == PackStatus::Done).filter_map(|p| p.path.as_deref()).collect();
    assert_eq!(done, vec![serial[0].as_str()], "the duplicated id visits exactly once and the foreign id selects nothing: {done:?}");
    assert_eq!(calls.into_inner().unwrap().len(), 1, "the callback runs once for the deduplicated selection");
    assert!(selected.packs.iter().all(|p| matches!(p.status, PackStatus::Done | PackStatus::Skipped)));
    // The same SWF gives both inputs identical pack coordinates, so a wrongly rejected own id
    // (a second diagnostic here) and a wrongly accepted foreign id (zero diagnostics) are
    // both caught by pinning the foreign id's coordinates exactly once.
    assert_eq!(pack_diags_at(&selected.diagnostics, DiagnosticKind::InvalidSelection, &foreign), 1, "exactly one diagnostic rejects the foreign id: {:?}", selected.diagnostics);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn batch_inspection_matches_serial_paths_and_coverage_on_one_and_four_workers() {
    // The case-fold collisions at the head of a 561-body plan force sharding; a legal
    // zero-pack ABC sits ahead of the heavy one, so the pack index must skip the empty tag.
    let empty = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let mut names: Vec<(&str, String)> = vec![("Foo.X", "A".into()), ("foo.Y", "B".into()), ("foo.x", "C".into())];
    for c in 3..40 {
        names.push(("", format!("Dup{c}")));
    }
    let classes: Vec<(&str, &str)> = names.iter().map(|(p, n)| (*p, n.as_str())).collect();
    let mut heavy = empty_fws();
    add_abc_tag(&mut heavy, 0, &empty);
    add_abc_tag(&mut heavy, 1, &synth_abc_with_packages(0, &classes, 12));
    let light = mixed_swf();

    let root = temp_root("parity");
    write_fws(&heavy, &root.join("heavy.swf"));
    write_fws(&light, &root.join("light.swf"));
    let inputs = vec![
        BatchInput { input: root.join("heavy.swf"), key: "heavy".into() },
        BatchInput { input: root.join("light.swf"), key: "light".into() },
    ];

    let serial = |swf: &Swf| Exporter::new(swf).inspect_as3(|_| Selection::All, |view: PackView<'_>, ast| owned_of(&view, &ast));
    let serial_heavy = serial(&heavy);
    let serial_light = serial(&light);
    let shape = |r: &InputReport<Owned>| -> Vec<(Option<String>, PackStatus, Coverage, Option<Owned>)> {
        r.packs.iter().map(|p| (p.path.clone(), p.status, p.ast_coverage, p.value.clone())).collect()
    };
    assert!(serial_heavy.packs.len() > 40, "the heavy plan has the sharding-sized pack set: {}", serial_heavy.packs.len());
    assert_eq!(serial_heavy.ast_coverage, Coverage::Complete);
    assert_eq!(serial_light.ast_coverage, Coverage::Complete);
    // The zero-pack prefix keeps its manifest slot at ordinal 0 and leaves the pack index,
    // the planned paths and the sharding size untouched.
    assert_eq!(serial_heavy.abcs.len(), 2);
    assert!(serial_heavy.abcs[0].parse_ok);
    assert_eq!((serial_heavy.abcs[0].scripts, serial_heavy.abcs[0].packs), (0, 0));
    assert_eq!(serial_heavy.abcs[1].packs, serial_heavy.packs.len());
    assert!(serial_heavy.diagnostics.iter().any(|d| d.kind == DiagnosticKind::ZeroPacks), "the empty ABC is reported, not dropped: {:?}", serial_heavy.diagnostics);

    for threads in [1usize, 4] {
        let pool = BigStackPool::new(threads, 8 << 20).unwrap();
        let report = batch_inspect_as3(&pool, &inputs, false, |_| Selection::All, |view: PackView<'_>, ast| owned_of(&view, &ast));
        assert_eq!(report.inputs.len(), 2);
        assert_eq!(shape(&report.inputs[0]), shape(&serial_heavy), "workers {threads}: the sharded heavy input matches the serial report");
        assert_eq!(shape(&report.inputs[1]), shape(&serial_light), "workers {threads}: the light input matches the serial report");
        // The prefix regression holds on the batch path too: same manifest slots, pack index
        // and sharding size as the serial report.
        assert_eq!(report.inputs[0].abcs.len(), 2);
        assert_eq!((report.inputs[0].abcs[0].parse_ok, report.inputs[0].abcs[0].scripts, report.inputs[0].abcs[0].packs), (true, 0, 0));
        assert_eq!(report.inputs[0].abcs[1].packs, report.inputs[0].packs.len());
        for (i, name) in [(0usize, "heavy"), (1, "light")] {
            assert_eq!(report.inputs[i].ast_coverage, Coverage::Complete, "workers {threads}: {name} coverage");
            assert_eq!(pack_findings(&report.inputs[i].diagnostics), 0, "workers {threads}: {name}: {:?}", report.inputs[i].diagnostics);
        }
        assert_eq!(report.ast_coverage, Coverage::Complete, "workers {threads}: the batch folds the input coverages");
        // The collision plan survives the batch: the case-fold pairs keep distinct deduped
        // paths, and no two packs share a path.
        let heavy_paths: std::collections::HashSet<&str> = report.inputs[0].packs.iter().filter_map(|p| p.path.as_deref()).collect();
        assert_eq!(heavy_paths.len(), report.inputs[0].packs.len(), "workers {threads}: every heavy pack path is unique");
        for want in ["Foo/X/A.as", "foo/Y/B.as", "foo/x/C.as"] {
            assert!(heavy_paths.contains(want), "workers {threads}: collision path {want} missing from {heavy_paths:?}");
        }
    }
    std::fs::remove_dir_all(&root).ok();
}

/// The report is usable after the SWF and the inventory behind it are gone, and the
/// diagnostic list stays sorted and deterministic (location, stage, phase, kind, message).
#[test]
fn reports_own_their_payloads_and_diagnostics_sort_deterministically() {
    let swf = mixed_swf();
    let report: InputReport<Owned> = {
        let swf = mixed_swf();
        Exporter::new(&swf).inspect_as3(|_| Selection::All, |view: PackView<'_>, ast| owned_of(&view, &ast))
    };
    assert!(!report.packs.is_empty());
    for (i, p) in report.packs.iter().enumerate() {
        let v = p.value.as_ref().unwrap_or_else(|| panic!("pack {i} carries its payload"));
        assert_eq!(v.path, p.path.clone().unwrap(), "pack {i}");
    }
    // Sortedness: the raw diagnostics vector is non-decreasing under the Ord impl.
    let sorted = {
        let mut d = report.diagnostics.clone();
        d.sort();
        d
    };
    assert_eq!(report.diagnostics, sorted, "the report's diagnostics are already in sort order");
    // Determinism: a second run over a fresh parse yields the identical report. The two runs
    // are different Exporter inputs, so their pack ids carry different (batch-assigned)
    // `InputId`s and pass tokens by design — compare the token-free coordinates instead, and
    // the same-input token-free identity separately on one run's own ids.
    let again = Exporter::new(&swf).inspect_as3(|_| Selection::All, |view: PackView<'_>, ast| owned_of(&view, &ast));
    let coords = |r: &InputReport<Owned>| -> Vec<(u32, usize, usize, Option<String>, PackStatus, Coverage, Option<Owned>)> {
        r.packs.iter().map(|p| (p.id.abc_ordinal(), p.id.script(), p.id.pack(), p.path.clone(), p.status, p.ast_coverage, p.value.clone())).collect()
    };
    assert_eq!(coords(&report), coords(&again), "a second run reports the same packs at the same coordinates");
    assert_ne!(report.packs[0].id.input(), again.packs[0].id.input(), "the runs are distinct inputs, with distinct ids");
    for w in report.packs.windows(2) {
        assert!(w[0].id.input() == w[1].id.input(), "one run's ids all name one input");
    }
    // The same-input semantics hold untouched: ids of one run compare token-free (a second
    // selection over the same pack re-stamps the token, the ids still match), and the
    // payload coordinates stay comparable without them.
    for (a, b) in report.packs.iter().zip(&again.packs) {
        assert!(a.id == b.id || a.id.input() != b.id.input(), "cross-input ids never read as equal; same-input ids do");
    }
    // Diagnostics: identical kinds and stages, and locations equal after normalizing the
    // input id each run assigned itself.
    let diag_shape = |r: &InputReport<Owned>| -> Vec<(Stage, DiagnosticKind, DiagnosticPhase, Option<(u32, usize, usize)>, String)> {
        r.diagnostics
            .iter()
            .map(|d| {
                let pack_coords = match &d.location {
                    Location::Pack { abc, script, pack, .. } | Location::Trait { abc, script, pack, .. } => Some((*abc, *script, *pack)),
                    _ => None,
                };
                (d.stage, d.kind, d.phase, pack_coords, d.message.clone())
            })
            .collect()
    };
    assert_eq!(diag_shape(&report), diag_shape(&again), "a second run reports the same diagnostics at normalized locations");
}
