//! Walkthrough of the AST-inspection and selective-export APIs.
//!
//! Builds one small SWF in memory and shows, using only the crate's public API, the minimal
//! call flow of each driver:
//! 1. `visit_script_asts` — a borrowed AST read synchronously into an owned summary.
//! 2. `write_scripts_filtered` — selective export with a path filter (the legacy demo).
//! 3. `inspect_as3` — the plan-driven AS3 driver: one raw inventory and one `Selection` in,
//!    one owned `InputReport` out; selection keys on raw trait membership, skipped packs
//!    never get a callback, and the summaries outlive the SWF.
//!
//! The heavy acceptance checks behind these calls live in `tests/api_examples.rs`.
//! Run with `cargo run -p lumen --example api_walkthrough`.

use lumen::abc::decomp::inspection::BodyState;
use lumen::abc::decomp::script::PackAst;
use lumen::export::inspection::{Coverage, InputView, PackStatus, Selection};
use lumen::export::{Exporter, ScriptAst};

#[path = "../tests/support/api_examples/fixtures.rs"]
mod fixtures;

#[path = "../tests/support/api_examples/temp_dir.rs"]
mod temp_dir;

fn main() {
    let swf = fixtures::greeting_swf();

    // 1. Borrowed ASTs: the visitor sees each pack's converted bodies while they are alive and
    //    returns one owned value per script path. Nothing materializes the AST.
    let (visits, errors) = Exporter::new(&swf).visit_script_asts(|_, ast| match ast {
        ScriptAst::As3 { ast, .. } => ast.methods().count(),
        ScriptAst::As2(items) => items.len(),
    });
    assert!(errors.is_empty(), "the fixture must decompile cleanly: {errors:?}");
    println!("== visited ASTs ==");
    for v in &visits {
        println!("{}: {} bodies", v.path, v.value);
    }

    // 2. Legacy selective export: a path filter picks the packs; a failed method conversion
    //    prints an error comment inside the file instead of failing the call.
    let out_dir = temp_dir::TempDir::new("walkthrough");
    let (files, errors) = Exporter::new(&swf)
        .write_scripts_filtered(out_dir.path(), |p| p.ends_with("Greeting.as"));
    println!("\n== selective export ==");
    println!("wrote {files} files to {}, filter/write errors: {errors:?}", out_dir.path().display());
    assert_eq!(files, 1, "the filter selects exactly one pack");
    // `out_dir` cleans itself up on drop.

    // 3. Plan-driven inspection. Selection keys on the raw trait membership, not the optional
    //    planned path. The summary uses the body-instance view, so a method reachable under
    //    several owners counts once per owner.
    let report = Exporter::new(&swf).inspect_as3(select_all, summarize);
    println!("\n== plan-driven inspection ==");
    for p in &report.packs {
        println!(
            "{:?} {:?} ast={:?}",
            p.path.as_deref().unwrap_or("-"),
            p.status,
            p.ast_coverage
        );
    }

    // This fixture can skip the unselected initializer pack. An order-sensitive ABC may need
    // to replay a prefix; only selected packs with usable ASTs invoke the callback.
    let class_only = Exporter::new(&swf).inspect_as3(select_class_pack, summarize);
    println!("\n== class-pack-only selection ==");
    for p in &class_only.packs {
        println!(
            "{:?} {:?} ast={:?} value={}",
            p.path.as_deref().unwrap_or("-"),
            p.status,
            p.ast_coverage,
            p.value.is_some()
        );
    }
    let skipped = class_only
        .packs
        .iter()
        .find(|p| p.status == PackStatus::Skipped)
        .expect("the initializer pack was skipped");
    assert_eq!(skipped.ast_coverage, Coverage::NotRequested);
    assert!(skipped.value.is_none(), "a skipped pack produces no owned summary");
    assert_eq!(
        class_only.stats.expect("counters").conversions.counts.roots,
        2,
        "only the class pack's roots convert (iinit + cinit)"
    );

    // The reports are owned: the SWF can be released and the summaries read afterwards.
    drop(swf);
    println!("\n== owned summaries after releasing the SWF ==");
    for p in &report.packs {
        println!(
            "{:?} {:?} ast={:?} summary={}",
            p.path.as_deref().unwrap_or("-"),
            p.status,
            p.ast_coverage,
            p.value.as_deref().unwrap_or("<no summary: pack was skipped or failed>")
        );
    }
    let stats = report.stats.expect("the driver reports its work counters");
    println!(
        "inventory coverage: {:?}, requested AST coverage: {:?}, rounds: abc_parses={}",
        report.inventory_coverage, report.ast_coverage, stats.rounds.abc_parses
    );
    println!("(full coverage/skip/counter assertions live in tests/api_examples.rs)");
}

fn select_all(_: &InputView<'_>) -> Selection {
    Selection::All
}

fn select_class_pack(inv: &InputView<'_>) -> Selection {
    // The class pack holds the script's `TraitData::Class` trait; match on the raw trait
    // membership so the selection does not depend on the planned path.
    let class_trait = |t: &lumen::abc::Trait| matches!(t.data, lumen::abc::TraitData::Class { .. });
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

/// The owned per-pack summary, counted lazily over the borrowed view: conversion outcomes
/// from the body-instance view, plus the closure and moved-initializer counts.
fn summarize(_: lumen::export::inspection::PackView<'_>, ast: PackAst<'_>) -> String {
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
    format!(
        "bodies={bodies} failed={failed} degraded={degraded} closures={} moved={}",
        ast.closures().len(),
        ast.declaration_initializers().count(),
        bodies = ast.bodies().len(),
    )
}
