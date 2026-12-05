//! A public API acceptance consumer for two SWF versions containing fixture-style class methods.
//! Discovery runs on both inputs before the coordinator selects matched packs for AST inspection.
//!
//! The identity, catalog, selection, snapshot and verdict implementation lives in
//! `tests/support/api_examples/consumer.rs`, shared verbatim with the acceptance tests in
//! `tests/api_examples.rs`; this example is only the demo/CLI layer on top of it. With no
//! arguments it runs the built-in fixture pair and prints the per-symbol verdicts. With two
//! SWF paths it reports on the supported subset of those inputs: package-namespace class
//! methods and the AST shapes handled by `snapshot`. Each SWF is loaded once. Additions and
//! deletions require complete inventories and supported catalogs on both sides. A matched
//! declaration whose AST or signature cannot be compared yields `Partial`.
//! The CLI reports when the catalog skips declarations outside its supported subset.
//! Use the raw evidence and coverage in the library API to support other comparison rules.
//!
//! Run with `cargo run -p lumen --locked --release --example diff_two_swfs`
//! or `cargo run -p lumen --locked --release --example diff_two_swfs -- old.swf new.swf`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use lumen::Swf;

#[path = "../tests/support/api_examples/fixtures.rs"]
mod fixtures;

#[path = "../tests/support/api_examples/consumer.rs"]
mod consumer;

use consumer::{compare, diff_swfs, find_symbol, Verdict};

fn fixture_case() {
    let bytes = [fixtures::diff_bytes(false, false), fixtures::diff_bytes(true, false)];
    let swfs = bytes.each_ref().map(|bytes| Swf::parse(bytes).unwrap());
    let (catalogs, evidence) = consumer::diff_swfs(&swfs);
    let pair = |member| {
        find_symbol(&catalogs[0], "alpha", "Probe", member).expect("the fixture's probe member")
    };
    assert_eq!(
        compare(pair("signature"), &catalogs, &evidence),
        Verdict::Modified { signature: true, metadata: false, body: false }
    );
    assert_eq!(compare(pair("pool"), &catalogs, &evidence), Verdict::Same);
    let anchor_closure =
        find_symbol(&catalogs[0], "gamma", "Anchor", "closure").expect("the anchor's closure");
    assert_eq!(
        compare(anchor_closure, &catalogs, &evidence),
        Verdict::Same,
        "the unchanged anchor closure must read Same"
    );
    assert_eq!(
        compare(pair("closure"), &catalogs, &evidence),
        Verdict::Modified { signature: false, metadata: false, body: true }
    );
    let duplicate =
        find_symbol(&catalogs[0], "alpha", "Duplicate", "pool").expect("the duplicate's pool");
    assert_eq!(compare(duplicate, &catalogs, &evidence), Verdict::Ambiguous);
    let removed = find_symbol(&catalogs[0], "alpha", "Removed", "pool").expect("the removed pool");
    assert_eq!(compare(removed, &catalogs, &evidence), Verdict::Deleted);
    println!("fixture verdicts: signature/metadata/body dimensions, ambiguity, deletion all detected");
}

fn cli_case(old: PathBuf, new: PathBuf) -> Result<(), String> {
    let load = |path: &Path| {
        let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Swf::parse(&data).map_err(|e| format!("{}: {e}", path.display()))
    };
    let (catalogs, evidence) = diff_swfs(&[load(&old)?, load(&new)?]);
    let scope = |text: &str| {
        text.replacen("InputId(0)", "old", 1).replacen("InputId(1)", "new", 1)
    };
    for (side, (path, report)) in [0usize, 1]
        .into_iter()
        .zip([&old, &new].into_iter().zip(&evidence))
    {
        println!(
            "{}: inventory {:?}, requested AST {:?}, diagnostics {}",
            path.display(),
            report.inventory,
            report.ast,
            report.diagnostics.len()
        );
        if !catalogs[side].supported {
            println!("  catalog skips unsupported class or member declarations; additions and deletions read Unknown");
        }
        for (kind, phase, _, location, message) in &report.diagnostics {
            println!("  {kind:?}/{phase:?} {} {}: {message}", path.display(), scope(location));
        }
    }
    let [left, right] = catalogs.each_ref();
    let symbols = left
        .declarations
        .keys()
        .chain(
            right
                .declarations
                .keys()
                .filter(|key| !left.declarations.contains_key(*key)),
        );
    let mut same = 0;
    println!("Package-namespace class methods with supported AST shapes");
    for symbol in symbols {
        let verdict = compare(symbol, &catalogs, &evidence);
        if verdict == Verdict::Same {
            same += 1;
        } else {
            println!("{verdict:?} {symbol:?}");
        }
    }
    println!("{same} unchanged within the supported subset");
    Ok(())
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    match (args.next(), args.next(), args.next()) {
        (None, None, None) => {
            fixture_case();
            ExitCode::SUCCESS
        }
        (Some(old), Some(new), None) => match cli_case(old.into(), new.into()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("usage: diff_two_swfs [old.swf new.swf]");
            ExitCode::FAILURE
        }
    }
}
