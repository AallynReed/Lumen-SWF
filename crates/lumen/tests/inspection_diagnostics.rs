//! The typed diagnostics the AS3 inspection driver synthesizes from one pass's AST evidence:
//! every evidence kind maps to its own machine-readable [`DiagnosticKind`] (timeout flagged
//! or not) and phase, one-to-one, without reading the message text.
//!
//! - A failed conversion (damaged body) is `ConversionFailed`, never `ConversionPanic` (that
//!   kind stays the real `catch_unwind` case) and never `Other`.
//! - A decoder recovery (truncated operand) is `DecoderRecovered`, not `Other`.
//! - A method converted under two owners is `AmbiguousOwnership`, not `Other`.
//! - A selection id that matches no pack (another pass's stamp) is `InvalidSelection`, not
//!   `Other`, pinned to the Plan phase.
//! - The timeout twin is covered by the lib's own unit test over the pure mapping
//!   (`ast_diag_of` in `export/inspection`): the flag rides the evidence enum, so a synthetic
//!   sample would prove nothing the enum does not already carry.
//!
//! Kinds and phases are asserted structurally; messages are never parsed.

use std::sync::Mutex;

use lumen::abc::decomp::with_big_stack;
use lumen::abc::ns_kind::PACKAGE;
use lumen::abc::pool::qname;
use lumen::abc::pcode::method_pcode;
use lumen::abc::asm::assemble_method;
use lumen::abc::{Abc, Class, Instance, MethodBody, MethodInfo, Script, Trait, TraitData};
use lumen::export::batch::{batch_inspect_as3, BatchInput};
use lumen::export::inspection::{Diagnostic, DiagnosticKind, DiagnosticPhase, InputReport, Location, PackId, PackStatus, Selection};
use lumen::export::Exporter;
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf};

#[path = "support/api_examples/temp_dir.rs"]
mod temp_dir;
use temp_dir::TempDir;

/// `getlocal0; returnvalue; returnvoid`: an ordinary body the decompiler converts.
const NORMAL_BODY: [u8; 3] = [0xD0, 0x48, 0x47];

fn add_body(abc: &mut Abc, body: Option<Vec<u8>>) -> usize {
    let method = abc.methods.len();
    abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    match body {
        Some(code) => {
            let b = abc.bodies.len();
            abc.bodies.push(MethodBody { method, max_stack: 2, max_regs: 2, init_scope_depth: 0, max_scope_depth: 1, code, exceptions: vec![], traits: vec![] });
            abc.body_of.push(Some(b));
        }
        None => abc.body_of.push(None),
    }
    method
}

/// Replaces a method's code in the p-code form `assemble_method` parses.
fn assemble(abc: &mut Abc, m: usize, code: &str) {
    let text = method_pcode(abc, m);
    let start = text.find("      code\n").unwrap() + "      code\n".len();
    let end = text.find("      end ; code").unwrap();
    let text = format!("{}{code}\n{}", &text[..start], &text[end..]);
    assemble_method(abc, m, None, &text).unwrap();
}

fn empty_body(abc: &mut Abc) -> usize {
    add_body(abc, Some(NORMAL_BODY.to_vec()))
}

/// One script with a public class `Test`; `run` is a static method trait with the given body.
fn class_abc(run_body: Vec<u8>) -> (Abc, usize) {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let script_init = empty_body(&mut abc);
    let cinit = empty_body(&mut abc);
    let iinit = empty_body(&mut abc);
    let run = add_body(&mut abc, Some(run_body));
    let pkg = qname_ns(&mut abc);
    let class_name = qname(&mut abc, pkg, "Test");
    let run_name = qname(&mut abc, pkg, "run");
    let inst = Instance { name: class_name, super_name: 0, flags: 0, protected_ns: 0, interfaces: vec![], iinit, traits: vec![] };
    abc.instances.push(inst);
    abc.classes.push(Class {
        cinit,
        traits: vec![Trait { name: run_name, attrs: 0, data: TraitData::Method { disp_id: 0, method: run }, metadata: vec![] }],
    });
    abc.scripts.push(Script { init: script_init, traits: vec![Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] }] });
    (abc, run)
}

fn qname_ns(abc: &mut Abc) -> usize {
    lumen::abc::pool::ns(abc, PACKAGE, "")
}

fn swf_of(abc: &Abc) -> Swf {
    swf_with_abcs(&[abc])
}

fn swf_with_abcs(abcs: &[&Abc]) -> Swf {
    use lumen::tags::{code, Tag};
    let mut tags: Vec<_> = abcs.iter().enumerate().map(|(i, abc)| {
        let mut body = 0u32.to_le_bytes().to_vec();
        body.extend_from_slice(format!("abc{i}").as_bytes());
        body.push(0);
        body.extend_from_slice(&abc.to_bytes());
        Tag::new(code::DO_ABC2, body)
    }).collect();
    tags.push(Tag::new(code::END, vec![]));
    let swf = Swf::new(
        10,
        Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        tags,
    );
    let data = swf.save(&SaveOptions { compression: Compression::None, encrypt: false }).unwrap();
    Swf::parse(&data).expect("the synthetic SWF parses back")
}

#[test]
fn a_dangling_class_in_a_method_body_leaves_a_later_abc_inspectable() {
    use lumen::export::inspection::Coverage;

    let (healthy, run) = class_abc(NORMAL_BODY.to_vec());
    let mut damaged = healthy.clone();
    let script_init = damaged.scripts[0].init;
    let body = damaged.body_of[script_init].unwrap();
    let name = damaged.scripts[0].traits[0].name;
    damaged.bodies[body].traits.push(Trait {
        name,
        attrs: 0,
        data: TraitData::Class { slot_id: 0, class: 99 },
        metadata: vec![],
    });
    let damaged_bytes = damaged.to_bytes();
    let swf = swf_with_abcs(&[&damaged, &healthy]);
    with_big_stack(|| {
        let report = Exporter::new(&swf).inspect_as3(
            |input| {
                let first = input.abc_view(0).unwrap();
                assert_eq!(first.raw_abc(), Some(damaged_bytes.as_slice()));
                assert!(first.abc().is_some());
                assert!(first.parse_error().is_none());
                assert_eq!(first.pack_count(), 0);
                assert_eq!(first.coverage(), Coverage::Partial);
                assert!(!first.absence_trustworthy());
                assert!(input.packs().all(|pack| pack.id().abc_ordinal() == 1));
                Selection::All
            },
            |pack, ast| (pack.id().abc_ordinal(), ast.method(run).is_some_and(Result::is_ok)),
        );
        assert_eq!(report.inventory_coverage, Coverage::Partial);
        assert_eq!(report.ast_coverage, Coverage::Partial);
        assert!(report.diagnostics.iter().any(|d| d.kind == DiagnosticKind::ClassOutOfRange));
        assert!(report.packs.iter().any(|pack| pack.value == Some((1, true))));
        assert!(report.packs.iter().all(|pack| pack.path.is_none()));
    });

    let dir = TempDir::new("dangling-class");
    let path = dir.path().join("input.swf");
    let mut heavy = healthy;
    // Cross the batch sharding threshold. With the healthy ABC first, its paths are
    // already proven, so unknown paths alone would not trigger the serial fallback.
    for _ in 0..512 {
        empty_body(&mut heavy);
    }
    let swf = swf_with_abcs(&[&heavy, &damaged]);
    std::fs::write(&path, swf.save(&SaveOptions { compression: Compression::None, encrypt: false }).unwrap()).unwrap();
    let pool = lumen::abc::decomp::BigStackPool::new(4, 8 << 20).unwrap();
    let batch = batch_inspect_as3(
        &pool,
        &[BatchInput { input: path, key: "mixed".into() }],
        false,
        |_| Selection::All,
        |pack, ast| (pack.id().abc_ordinal(), ast.method(run).is_some_and(Result::is_ok)),
    );
    assert!(batch.batch.as_ref().unwrap().results[0].method_bodies > 500);
    let report = &batch.inputs[0];
    assert_eq!(report.inventory_coverage, Coverage::Partial);
    assert!(report.diagnostics.iter().any(|d| d.kind == DiagnosticKind::ClassOutOfRange));
    assert!(report.packs.iter().any(|pack| pack.value == Some((0, true)) && pack.path.is_some()));
}

/// Body-level diagnostics of one input, by machine kind, phase and method.
fn body_diags(report: &InputReport<()>) -> Vec<(DiagnosticKind, DiagnosticPhase, usize)> {
    report
        .diagnostics
        .iter()
        .filter_map(|d| match &d.location {
            Location::Body { method, .. } => Some((d.kind, d.phase, *method)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_damaged_body_reports_conversion_failed_with_the_convert_phase() {
    // An instruction whose operand runs past the end of the code: the conversion errors out.
    let (abc, run) = class_abc(vec![0xD0, 0x40, 0xE7, 0x07, 0x48]);
    let swf = swf_of(&abc);
    with_big_stack(|| {
        let report = Exporter::new(&swf).inspect_as3(|_| Selection::All, |_, _| ());
        let hits = body_diags(&report).into_iter().filter(|(k, _, m)| *k == DiagnosticKind::ConversionFailed && *m == run).collect::<Vec<_>>();
        assert!(!hits.is_empty(), "the damaged method is typed ConversionFailed: {:?}", report.diagnostics);
        assert!(hits.iter().all(|(_, p, _)| *p == DiagnosticPhase::Convert), "conversion failures are Convert-phase: {hits:?}");
        // The machine key is not ConversionPanic (the real catch_unwind case) nor Other.
        assert!(!report.diagnostics.iter().any(|d| d.kind == DiagnosticKind::ConversionPanic), "no panic kind for a failed conversion: {:?}", report.diagnostics);
        assert!(!report.diagnostics.iter().any(|d| d.kind == DiagnosticKind::Other), "no Other fallbacks: {:?}", report.diagnostics);
    });
}

#[test]
fn out_of_range_literal_reference_degrades_inspection_with_or_without_deobfuscation() {
    // A well-formed pushint instruction referring beyond the ABC constant pool.
    let (abc, run) = class_abc(vec![0xD0, 0x30, 0x2D, 0x7F, 0x48]);
    let swf = swf_of(&abc);
    with_big_stack(|| {
        for enabled in [false, true] {
            let report = Exporter::with_deobfuscate(&swf, enabled)
                .inspect_as3(|_| Selection::All, |_, _| ());
            assert!(body_diags(&report).contains(&(DiagnosticKind::DecoderRecovered, DiagnosticPhase::Convert, run)), "{:?}", report.diagnostics);
            assert_eq!(report.ast_coverage, lumen::export::inspection::Coverage::Partial);
        }
    });
}

#[test]
fn a_truncated_operand_reports_decoder_recovered_with_the_convert_phase() {
    // `pushint` whose u30 runs past the end of the code: the decoder recovers, the AST exists.
    let (abc, run) = class_abc(vec![0xD0, 0x30, 0x2D, 0x80]);
    let swf = swf_of(&abc);
    with_big_stack(|| {
        let report = Exporter::new(&swf).inspect_as3(|_| Selection::All, |_, _| ());
        let hits = body_diags(&report).into_iter().filter(|(k, _, m)| *k == DiagnosticKind::DecoderRecovered && *m == run).collect::<Vec<_>>();
        assert!(!hits.is_empty(), "the truncated method is typed DecoderRecovered: {:?}", report.diagnostics);
        assert!(hits.iter().all(|(_, p, _)| *p == DiagnosticPhase::Convert), "decoder recoveries are Convert-phase: {hits:?}");
        assert_eq!(report.ast_coverage, lumen::export::inspection::Coverage::Partial, "a degraded body degrades the coverage");
    });
}

#[test]
fn a_shared_static_and_instance_trait_reports_ambiguous_ownership_with_the_finalize_phase() {
    // A static method and an instance function trait sharing one method index: two conversion
    // instances with different owners in one pack.
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let cinit = empty_body(&mut abc);
    let shared = empty_body(&mut abc);
    let iinit = empty_body(&mut abc);
    let script_init = empty_body(&mut abc);
    let pkg = qname_ns(&mut abc);
    let class_name = qname(&mut abc, pkg, "Test");
    let shared_name = qname(&mut abc, pkg, "shared");
    let fn_name = qname(&mut abc, pkg, "fn");
    let inst = Instance {
        name: class_name,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit,
        traits: vec![Trait { name: fn_name, attrs: 0, data: TraitData::Function { slot_id: 0, method: shared }, metadata: vec![] }],
    };
    abc.instances.push(inst);
    abc.classes.push(Class {
        cinit,
        traits: vec![Trait { name: shared_name, attrs: 0, data: TraitData::Method { disp_id: 0, method: shared }, metadata: vec![] }],
    });
    abc.scripts.push(Script { init: script_init, traits: vec![Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] }] });
    let swf = swf_of(&abc);
    with_big_stack(|| {
        let report = Exporter::new(&swf).inspect_as3(|_| Selection::All, |_, _| ());
        let hits = body_diags(&report).into_iter().filter(|(k, _, m)| *k == DiagnosticKind::AmbiguousOwnership && *m == shared).collect::<Vec<_>>();
        assert_eq!(hits.len(), 1, "exactly one ambiguity finding for the shared method: {:?}", report.diagnostics);
        assert_eq!(hits[0].1, DiagnosticPhase::Finalize, "ownership ambiguities are Finalize-phase");
    });
}

#[test]
fn a_stale_pass_id_is_invalid_selection_in_the_plan_phase() {
    // The stale-ID shape: capture an id in one pass over the SWF, then offer it again in a
    // later pass. The pass token never matches, so the id selects nothing and produces one
    // typed Plan-phase diagnostic at the id's own coordinates.
    let (abc, _) = class_abc(NORMAL_BODY.to_vec());
    let swf = swf_of(&abc);
    let data = swf.save(&SaveOptions { compression: Compression::None, encrypt: false }).unwrap();
    let root = TempDir::new("inspect-diags");
    let path = root.path().join("stale.swf");
    std::fs::write(&path, &data).unwrap();

    let captured: Mutex<Option<PackId>> = Mutex::new(None);
    let first = {
        let pool = lumen::abc::decomp::BigStackPool::new(1, 8 << 20).unwrap();
        batch_inspect_as3(&pool, &[BatchInput { input: path.clone(), key: "a".into() }], false, |inv| {
            let mut c = captured.lock().unwrap();
            if c.is_none() {
                *c = inv.packs().next().map(|p| p.id());
            }
            Selection::None
        }, |_, _| ())
    };
    let stale = captured.lock().unwrap().expect("the selector sees the input's packs");
    assert!(!first.inputs[0].diagnostics.iter().any(|d| d.kind == DiagnosticKind::InvalidSelection), "a clean None run has no findings: {:?}", first.inputs[0].diagnostics);

    let pool = lumen::abc::decomp::BigStackPool::new(1, 8 << 20).unwrap();
    let report = batch_inspect_as3(&pool, &[BatchInput { input: path, key: "a".into() }], false, |_| Selection::only([stale]), |_, _| ());
    let hits: Vec<&Diagnostic> = report.inputs[0].diagnostics.iter().filter(|d| d.kind == DiagnosticKind::InvalidSelection).collect();
    assert_eq!(hits.len(), 1, "the stale id is typed, not dropped: {:?}", report.inputs[0].diagnostics);
    assert_eq!(hits[0].phase, DiagnosticPhase::Plan, "selection matching is plan-phase");
    assert!(report.inputs[0].packs.iter().all(|p| p.status == PackStatus::Skipped), "a stale id selects nothing: {:?}", report.inputs[0].packs);
    assert!(report.inputs[0].diagnostics.iter().all(|d| d.kind != DiagnosticKind::Other), "no Other fallbacks: {:?}", report.inputs[0].diagnostics);
}

/// A method with a signature but no body, stored as a closure by the initializer: its
/// NewFunction occurrence prints an empty block and is counted separately, producing no
/// finding at all — the healthy-empty edge the callback still accepts.
#[test]
fn a_bodyless_stored_method_produces_no_finding_and_a_healthy_empty_visit() {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let script_init = empty_body(&mut abc);
    let cinit = empty_body(&mut abc);
    let iinit = empty_body(&mut abc);
    let bodyless = add_body(&mut abc, None);
    assemble(
        &mut abc,
        script_init,
        &format!("getlocal0\npushscope\ngetlocal0\nnewfunction {bodyless}\nsetproperty QName(PackageNamespace(\"\"),\"f\")\nreturnvoid"),
    );
    let pkg = qname_ns(&mut abc);
    let class_name = qname(&mut abc, pkg, "Test");
    let inst = Instance { name: class_name, super_name: 0, flags: 0, protected_ns: 0, interfaces: vec![], iinit, traits: vec![] };
    abc.instances.push(inst);
    abc.classes.push(Class { cinit, traits: vec![] });
    abc.scripts.push(Script { init: script_init, traits: vec![Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] }] });
    assert!(abc.body_of[bodyless].is_none(), "the stored method really has no body");
    let swf = swf_of(&abc);
    with_big_stack(|| {
        let visits = Mutex::new(0usize);
        let report = Exporter::new(&swf).inspect_as3(|_| Selection::All, |_, _| {
            *visits.lock().unwrap() += 1;
        });
        assert_eq!(body_diags(&report).len(), 0, "no findings on a healthy pack: {:?}", report.diagnostics);
        assert!(*visits.lock().unwrap() > 0, "the callback ran for the pack with the bodyless stored method");
        assert!(report.packs.iter().all(|p| p.status == PackStatus::Done), "{:?}", report.packs);
        assert_eq!(report.ast_coverage, lumen::export::inspection::Coverage::Complete, "a healthy empty pack reads Complete");
    });
}
