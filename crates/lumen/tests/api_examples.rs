//! Acceptance tests backing the `api_walkthrough` and `diff_two_swfs` examples.
//!
//! The examples keep the minimal, readable call flows; the heavier parity, fail-closed and
//! degraded-input assertions live here. Both exercise the exact shared implementation:
//! `consumer` is the same module the `diff_two_swfs` example uses, and the fixtures are
//! shared too, so the tests verify what the examples actually run.

#[path = "support/api_examples/mod.rs"]
mod api_examples;

use std::collections::HashSet;
use std::sync::Mutex;
use std::thread::{self, ThreadId};
use std::time::Duration;

use api_examples::consumer::{self, compare, find_symbol, harvest, never_inspect, owned_report, paired_packs, select, Verdict};
use api_examples::fixtures;
use lumen::abc::decomp::BigStackPool;
use lumen::abc::decomp::inspection::BodyState;
use lumen::abc::decomp::script::PackAst;
use lumen::abc::{Trait, TraitData};
use lumen::export::batch::{batch_inspect_as3, BatchInput};
use lumen::export::inspection::{Coverage, DiagnosticKind, InputView, PackStatus, PackView, Selection};
use lumen::export::{Exporter, ScriptAst};
use lumen::Swf;

// ---------------------------------------------------------------------------
// diff_two_swfs acceptance
// ---------------------------------------------------------------------------

fn serial(bytes: &[Vec<u8>; 2]) -> ([consumer::Catalog; 2], [consumer::Evidence; 2]) {
    let swfs = bytes.each_ref().map(|bytes| Swf::parse(bytes).unwrap());
    consumer::diff_swfs(&swfs)
}

fn batch(inputs: &[BatchInput], threads: usize) -> ([consumer::Catalog; 2], [consumer::Evidence; 2]) {
    let pool = BigStackPool::new(threads, 16 << 20).unwrap();
    let catalogs = Mutex::new([consumer::Catalog::default(), consumer::Catalog::default()]);
    batch_inspect_as3(
        &pool,
        inputs,
        false,
        |view| {
            let catalog = harvest(view);
            catalogs.lock().unwrap()[view.identity().id.0 as usize] = catalog;
            Selection::None
        },
        never_inspect,
    );
    let catalogs = catalogs.into_inner().unwrap();
    // Rebuild the selection the same way the consumer's own driver does: pair the packs the
    // two catalogs share.
    let selected = paired_packs(&catalogs[0], &catalogs[1]);
    let workers: Mutex<[HashSet<ThreadId>; 2]> = Mutex::new(Default::default());
    let run = batch_inspect_as3(
        &pool,
        inputs,
        false,
        |view| select(view, &selected[view.identity().id.0 as usize]),
        |pack, ast| {
            workers.lock().unwrap()[pack.id().input().0 as usize].insert(thread::current().id());
            // Make overlapping dispatch observable without synchronizing callbacks.
            if threads > 1 {
                thread::sleep(Duration::from_millis(1));
            }
            consumer::snapshot(pack, ast)
        },
    );
    let stats = run.batch.unwrap();
    let workers = workers.into_inner().unwrap();
    for side in [0, 1] {
        assert!(
            stats.results[side].method_bodies > 500,
            "fixture exceeds the current heavy-input threshold"
        );
        assert!(
            selected[side].len() > 12,
            "fixture fills more than one current pack micro-batch"
        );
        if threads == 1 {
            assert_eq!(workers[side].len(), 1);
        } else {
            assert!(
                workers[side].len() >= 2,
                "callbacks for one SWF ran on multiple workers: {workers:?}"
            );
        }
    }
    (
        catalogs,
        run.inputs
            .into_iter()
            .map(owned_report)
            .collect::<Vec<_>>()
            .try_into()
            .unwrap(),
    )
}

#[test]
fn diff_run_case() {
    run_diff_case(false);
    run_diff_case(true);
}

fn run_diff_case(damaged: bool) {
    let bytes = [fixtures::diff_bytes(false, false), fixtures::diff_bytes(true, damaged)];
    let dir = api_examples::TempDir::new("diff");
    let inputs = ["old", "new"]
        .into_iter()
        .zip(&bytes)
        .map(|(key, data)| {
            let input = dir.path().join(format!("{key}.swf"));
            std::fs::write(&input, data).unwrap();
            BatchInput {
                input,
                key: key.into(),
            }
        })
        .collect::<Vec<_>>();
    let (catalogs, evidence) = serial(&bytes);
    for threads in [1, 4] {
        let (batch_catalogs, batch_evidence) = batch(&inputs, threads);
        assert_eq!(batch_catalogs, catalogs, "{threads}T declaration inventory");
        assert_eq!(batch_evidence, evidence, "{threads}T ordered reports");
    }
    let symbol = |namespace: &str, class: &str, member: &str| {
        find_symbol(&catalogs[0], namespace, class, member)
            .or_else(|| find_symbol(&catalogs[1], namespace, class, member))
            .unwrap()
    };
    let pair = |member| symbol("alpha", "Probe", member);
    assert_eq!(
        compare(pair("signature"), &catalogs, &evidence),
        Verdict::Modified {
            signature: true,
            metadata: false,
            body: false
        }
    );
    assert_eq!(compare(pair("pool"), &catalogs, &evidence), Verdict::Same);
    assert_eq!(
        compare(pair("default"), &catalogs, &evidence),
        Verdict::Modified {
            signature: true,
            metadata: false,
            body: false
        }
    );
    assert_eq!(
        compare(pair("metadata"), &catalogs, &evidence),
        Verdict::Modified {
            signature: false,
            metadata: true,
            body: false
        }
    );
    // The Anchor class is identical on both sides, so its members with an unchanged signature,
    // metadata, and body must read Same — including the closure, whose resolved signature is
    // part of the compared shape.
    let anchor = |member| symbol("gamma", "Anchor", member);
    for member in ["body", "signature", "closure"] {
        assert_eq!(
            compare(anchor(member), &catalogs, &evidence),
            Verdict::Same,
            "the unchanged {member} member must read Same"
        );
    }
    // final/override trait attrs are part of the symbol identity: flipping them renames the
    // symbol, so the same-QName old member reads Deleted and the new one Added — while the
    // byte-identical body keeps every Modified dimension false. The fixture puts FINAL only
    // on `sealed` and OVERRIDE only on `overridden` of the new side; `plain` (METADATA both
    // sides) is the unchanged control and must read Same. A damaged inventory cannot prove
    // the deletion, so the one-sided members fail closed to Unknown.
    let attrs_expected = if damaged { Verdict::Unknown } else { Verdict::Deleted };
    let attrs_added = if damaged { Verdict::Unknown } else { Verdict::Added };
    // The attrs flip renames the Symbol, so the same member name resolves to a different key
    // per side: fetch each side's key explicitly by its declaring attrs.
    let attrs_symbol = |side: usize, member: &str, attr_bit: u8| {
        catalogs[side]
            .declarations
            .keys()
            .find(|s| {
                s.class.namespace == "alpha"
                    && s.class.local == "Probe"
                    && s.member.local == member
                    && (s.attrs & attr_bit) != 0
            })
            .unwrap()
    };
    assert_eq!(
        compare(symbol("alpha", "Probe", "plain"), &catalogs, &evidence),
        Verdict::Same,
        "the unchanged attrs control must read Same"
    );
    assert_eq!(
        compare(attrs_symbol(0, "sealed", lumen::abc::trait_attr::METADATA), &catalogs, &evidence),
        attrs_expected,
        "the old FINAL-less sealed member fails closed when damaged"
    );
    assert_eq!(
        compare(attrs_symbol(0, "overridden", lumen::abc::trait_attr::METADATA), &catalogs, &evidence),
        attrs_expected,
        "the old OVERRIDE-less overridden member"
    );
    assert_eq!(
        compare(attrs_symbol(1, "sealed", lumen::abc::trait_attr::FINAL), &catalogs, &evidence),
        attrs_added,
        "the new sealed member (attrs-only Added when the inventory is complete)"
    );
    assert_eq!(
        compare(attrs_symbol(1, "overridden", lumen::abc::trait_attr::OVERRIDE), &catalogs, &evidence),
        attrs_added,
        "the new overridden member"
    );
    let body = |side: usize, symbol: &consumer::Symbol| {
        evidence[side]
            .packs
            .iter()
            .flat_map(|p| &p.bodies)
            .find(|(key, _)| key == symbol)
            .map(|(_, body)| body)
            .unwrap()
    };
    let [a, b] = [body(0, pair("pool")), body(1, pair("pool"))];
    assert_ne!(a.literal_pool_index, b.literal_pool_index);
    assert_eq!(a.shape, Some(consumer::Shape::ReturnString("sample".into())));
    assert_eq!(a.shape, b.shape);
    let [old_tag, new_tag] = catalogs
        .each_ref()
        .map(|catalog| &catalog.declarations[pair("pool")][0].tag);
    assert_ne!(old_tag, new_tag);
    assert_eq!(
        compare(symbol("beta", "Probe", "signature"), &catalogs, &evidence),
        Verdict::Same
    );
    let [a, b] = [body(0, pair("closure")), body(1, pair("closure"))];
    assert!(
        a.closure_evidence
            .is_some_and(|(_, _, source)| source == Some(2))
    );
    assert!(
        b.closure_evidence
            .is_some_and(|(_, _, source)| source == Some(2))
    );
    assert!(matches!(&a.shape, Some(consumer::Shape::ReturnClosure { value, .. }) if value == "before"));
    assert!(matches!(&b.shape, Some(consumer::Shape::ReturnClosure { value, .. }) if value == "after"));
    let closure_signature = pair("closureSignature");
    for side in [0, 1] {
        assert!(matches!(&body(side, closure_signature).shape, Some(consumer::Shape::ReturnClosure { value, .. }) if value == "same"));
    }
    assert_eq!(compare(closure_signature, &catalogs, &evidence), Verdict::Modified { signature: false, metadata: false, body: true });
    assert_eq!(
        compare(pair("closure"), &catalogs, &evidence),
        Verdict::Modified {
            signature: false,
            metadata: false,
            body: true
        }
    );
    assert_eq!(
        compare(symbol("alpha", "Duplicate", "pool"), &catalogs, &evidence),
        Verdict::Ambiguous
    );
    let removed = compare(symbol("alpha", "Removed", "pool"), &catalogs, &evidence);
    assert_eq!(
        removed,
        if damaged {
            Verdict::Unknown
        } else {
            Verdict::Deleted
        }
    );
    assert_eq!(
        evidence[1].inventory,
        if damaged {
            Coverage::Partial
        } else {
            Coverage::Complete
        }
    );
    assert_eq!(
        evidence[1].ast,
        Coverage::Complete,
        "selected healthy packs keep their scope"
    );
    assert_eq!(
        evidence[1]
            .diagnostics
            .iter()
            .filter(|(kind, _, _, _, _)| *kind == DiagnosticKind::AbcParseFailed)
            .count(),
        usize::from(damaged)
    );
}

/// The fail-closed path against a blocked ABC: the old side's `delta.Ghost` class trait
/// points at a missing instance, so the core preflight blocks that ABC's pack enumeration
/// (typed `ClassOutOfRange` diagnostics, `Coverage::Partial`, raw parsed ABC retained). A
/// healthy ABC rides *after* the blocked one on BOTH sides, so the preflight must not cost
/// later healthy ABCs their AST evidence: `Healthy.body` exists on both sides, converts on
/// both, and the old side's healthy path stays unknown (its planning was blocked). The
/// counterpart side holds `Removed.body`, absent on the blocked side: a real deletion is not
/// provable, so the verdict must fail closed to Unknown, not Deleted.
#[test]
fn diff_lossy_case() {
    let bytes = [fixtures::lossy_bytes(), fixtures::lossy_counterpart_bytes()];
    let (catalogs, evidence) = serial(&bytes);
    assert_eq!(
        evidence[0].inventory,
        Coverage::Partial,
        "the dangling class reference is inventory damage"
    );
    assert_eq!(
        evidence[1].inventory, Coverage::Complete,
        "the healthy counterpart stays complete"
    );
    assert!(
        evidence[0]
            .diagnostics
            .iter()
            .any(|(kind, _, _, _, _)| *kind == DiagnosticKind::ClassOutOfRange),
        "the ghost class trait reports a typed ClassOutOfRange diagnostic"
    );
    assert!(
        evidence[0]
            .diagnostics
            .iter()
            .all(|(kind, _, _, _, _)| *kind != DiagnosticKind::PlanPanicked),
        "a blocked ABC must not abort the plan: later healthy ABCs still run"
    );
    // The healthy ABC rides after the blocked one on both sides: both must have converted it
    // and hold owned evidence.
    let healthy = find_symbol(&catalogs[0], "epsilon", "Healthy", "pool")
        .or_else(|| find_symbol(&catalogs[1], "epsilon", "Healthy", "pool"))
        .expect("the healthy ABC after the blocked one is still catalogued");
    for (side, catalog) in catalogs.each_ref().into_iter().enumerate() {
        assert!(
            catalog.declarations.contains_key(healthy),
            "side {side}: the healthy ABC after the blocked one is still catalogued"
        );
        assert!(
            evidence[side]
                .packs
                .iter()
                .any(|p| p.bodies.iter().any(|(key, body)| key == healthy
                    && body.shape == Some(consumer::Shape::ReturnString("sample".into())))),
            "side {side}: the healthy ABC after the blocked one still receives Done evidence"
        );
    }
    // The old side's healthy ABC path was blocked (the blocked tag precedes it): its pack
    // paths stay None while the counterpart's are proven.
    let old_healthy_path = evidence[0]
        .packs
        .iter()
        .find(|p| p.bodies.iter().any(|(key, _)| key == healthy))
        .map(|p| p.path.clone())
        .flatten();
    let new_healthy_path = evidence[1]
        .packs
        .iter()
        .find(|p| p.bodies.iter().any(|(key, _)| key == healthy))
        .map(|p| p.path.clone())
        .flatten();
    assert_eq!(
        old_healthy_path, None,
        "the blocked ABC poisoned the old side's later paths"
    );
    assert!(
        new_healthy_path.is_some(),
        "the counterpart's healthy ABC has a planned path"
    );
    // `Removed.body` exists only on the healthy counterpart; with the blocked side unable to
    // prove absence, the verdict must fail closed.
    let removed = find_symbol(&catalogs[1], "alpha", "Removed", "pool")
        .expect("the counterpart's Removed.pool is catalogued");
    assert!(find_symbol(&catalogs[0], "alpha", "Removed", "pool").is_none());
    assert_eq!(
        compare(removed, &catalogs, &evidence),
        Verdict::Unknown,
        "a blocked side must fail closed instead of reporting Deleted"
    );
}

/// A complete inventory can still contain declarations outside the consumer's identity space.
/// The missing side must be able to establish absence before comparing a one-sided symbol.
#[test]
fn diff_unsupported_case() {
    let bytes = [
        fixtures::unsupported_bytes(true),
        fixtures::unsupported_bytes(false),
    ];
    let (catalogs, evidence) = serial(&bytes);
    assert_eq!(
        evidence[0].inventory, Coverage::Complete,
        "the private-namespace fixture is structurally intact"
    );
    assert_eq!(evidence[1].inventory, Coverage::Complete);
    assert!(
        !catalogs[0].supported,
        "the old side skips the private-namespace declarations"
    );
    assert!(
        catalogs[1].supported,
        "the new side catalogues everything it can name"
    );
    // The private symbol is outside the identity space on both sides: never catalogued.
    assert!(find_symbol(&catalogs[0], "hidden", "Private", "pool").is_none());
    assert!(find_symbol(&catalogs[1], "hidden", "Private", "pool").is_none());
    let removed = find_symbol(&catalogs[1], "alpha", "Removed", "pool")
        .expect("the supported side's Removed.pool is catalogued");
    assert!(find_symbol(&catalogs[0], "alpha", "Removed", "pool").is_none());
    assert_eq!(compare(removed, &catalogs, &evidence), Verdict::Unknown);
}

// ---------------------------------------------------------------------------
// api_walkthrough acceptance
// ---------------------------------------------------------------------------

#[test]
fn walkthrough_two_phase_inspection() {
    let swf = fixtures::greeting_swf();

    // Full inspection: both packs convert, both coverages are complete, the initializer pack
    // reports its closure and moved initializer, and the counters reflect a single decode.
    let report = Exporter::new(&swf).inspect_as3(walkthrough_summarize_all, walkthrough_summarize);
    assert_eq!(report.inventory_coverage, Coverage::Complete, "fixture discovery is complete");
    assert_eq!(report.ast_coverage, Coverage::Complete, "fixture AST evidence is complete");
    assert_eq!(
        report.packs.len(),
        2,
        "the fixture has the class pack and the script-initializer pack"
    );
    assert!(
        report.packs.iter().all(|p| p.status == PackStatus::Done),
        "an All run visits every pack"
    );
    let init_pack = report
        .packs
        .iter()
        .find(|p| p.path.as_deref() == Some("script_0.as"))
        .expect("the script-initializer pack");
    let init_summary = init_pack.value.as_ref().expect("the initializer pack was visited");
    assert!(!init_summary.closures.is_empty(), "the initializer's closure is reported");
    assert!(!init_summary.moved.is_empty(), "the moved declaration initializer is reported");
    let stats = report.stats.expect("the driver reports its work counters");
    assert_eq!(stats.rounds.input_reads, 0, "the exporter already holds its SWF");
    assert_eq!(stats.rounds.abc_parses, 1, "the inventory's single decode round");
    assert_eq!(stats.conversions.unmeasured_packs, 0, "the fixture has no panicking pack");

    // Selection by raw trait membership: the class pack runs, the initializer pack is skipped
    // with no owned summary, and only the class pack's roots convert.
    let class_only =
        Exporter::new(&swf).inspect_as3(walkthrough_select_class, walkthrough_summarize);
    let skipped = class_only
        .packs
        .iter()
        .find(|p| p.status == PackStatus::Skipped)
        .expect("the initializer pack was skipped");
    assert_eq!(skipped.ast_coverage, Coverage::NotRequested);
    assert!(
        skipped.value.is_none(),
        "a skipped pack has no callback result: no owned summary is produced"
    );
    assert!(class_only
        .packs
        .iter()
        .find(|p| p.status == PackStatus::Done)
        .is_some_and(|p| p.path.as_deref().is_some_and(|p| p.ends_with("Greeting.as"))));
    assert_eq!(
        class_only.stats.expect("counters").conversions.counts.roots,
        2,
        "only the class pack's roots convert (iinit + cinit)"
    );
}

fn walkthrough_summarize_all(_: &InputView<'_>) -> Selection {
    Selection::All
}

fn walkthrough_select_class(inv: &InputView<'_>) -> Selection {
    // The class pack holds the script's `TraitData::Class` trait; match on the raw trait
    // membership so the selection does not depend on the planned path.
    let class_trait = |t: &Trait| matches!(t.data, TraitData::Class { .. });
    let class_pack = inv
        .packs()
        .find(|p| {
            p.script_info()
                .traits
                .iter()
                .enumerate()
                .any(|(j, t)| p.pack().traits.contains(&j) && class_trait(t))
        })
        .map(|p| p.id())
        .expect("the fixture's script pack carries the class trait");
    Selection::only([class_pack])
}

#[derive(Debug, PartialEq, Eq)]
struct WalkthroughSummary {
    bodies: usize,
    failed: usize,
    degraded: usize,
    closures: Vec<(usize, bool)>,
    moved: Vec<(String, usize)>,
}

fn walkthrough_summarize(_: PackView<'_>, ast: PackAst<'_>) -> WalkthroughSummary {
    walkthrough_summarize_ast(ast)
}

fn walkthrough_summarize_ast(ast: PackAst<'_>) -> WalkthroughSummary {
    let (mut failed, mut degraded) = (0, 0);
    for (_, state) in ast.body_states() {
        match state {
            BodyState::Ok => {}
            BodyState::Failed { .. } | BodyState::InFlight => failed += 1,
            BodyState::CfgFallbackEmpty | BodyState::DecoderRecovered | BodyState::PrintPanic => {
                degraded += 1
            }
        }
    }
    WalkthroughSummary {
        bodies: ast.bodies().len(),
        failed,
        degraded,
        closures: ast
            .closures()
            .iter()
            .map(|c| (c.method, c.result.is_err()))
            .collect(),
        moved: ast
            .declaration_initializers()
            .map(|d| (d.name.raw().to_string(), d.method))
            .collect(),
    }
}

#[test]
fn walkthrough_visit_matches_serial_export() {
    let swf = fixtures::greeting_swf();
    let (visits, errors) = Exporter::new(&swf).visit_script_asts(|_, ast| match ast {
        ScriptAst::As3 { ast, .. } => Some(walkthrough_summarize_ast(ast)),
        ScriptAst::As2(_) => None,
    });
    assert!(errors.is_empty(), "the fixture must decompile cleanly: {errors:?}");
    assert_eq!(visits.len(), 2, "the fixture has two AS3 packs");
    let summaries = || visits.iter().map(|v| v.value.as_ref().expect("AS3 pack"));
    assert!(summaries().all(|s| s.bodies > 0 && s.failed == 0));
    assert!(summaries().any(|s| !s.closures.is_empty()), "the fixture reports a closure");
    assert!(summaries().any(|s| !s.moved.is_empty()), "the fixture reports a moved initializer");

    // The visited paths reproduce the serial mainline in count and order.
    let (sources, _) = Exporter::new(&swf).as3_pack_sources(false, false);
    let visited_paths = visits.iter().map(|v| v.path.as_str());
    let serial_paths = sources.iter().map(|(path, _)| path.as_str());
    assert!(
        visited_paths.eq(serial_paths),
        "AS3 visit paths match serial export in count and order"
    );

    // The legacy selective export writes exactly the filtered pack with mainline content.
    let dir = api_examples::TempDir::new("walkthrough");
    let (files, errors) = Exporter::new(&swf)
        .write_scripts_filtered(dir.path(), |p| p.ends_with("Greeting.as"));
    assert_eq!(files, 1, "the filter selects exactly one pack");
    assert!(errors.is_empty(), "the selected pack must write cleanly: {errors:?}");
    let written = std::fs::read_to_string(dir.path().join("scripts").join("Greeting.as"))
        .expect("the selected pack was written");
    assert_eq!(
        sources.iter().find(|(p, _)| p == "Greeting.as").map(|(_, s)| s.as_str()),
        Some(written.as_str()),
        "the selective output matches the serial mainline"
    );
}
