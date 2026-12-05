//! Build an AS3 inspection fixture in memory and decompile its actual AVM2 bytecode.
//!
//! Run: `cargo run -p lumen --locked --example as3_deobfuscation`

#[path = "deobfuscation/bytecode.rs"]
mod bytecode;
#[path = "deobfuscation/cases.rs"]
mod cases;
#[path = "deobfuscation/lift.rs"]
mod lift;
#[path = "deobfuscation/passes.rs"]
mod passes;

use lumen::export::inspection::{Coverage, Selection};
use lumen::export::Exporter;

fn decompile() -> (String, passes::Ast) {
    let swf = bytecode::fixture();
    let exporter = Exporter::new(&swf);
    let report = exporter.inspect_as3(
        |_| Selection::All,
        |pack, ast| {
            let abc = pack.abc();
            ast.methods().find_map(|(id, result)| {
                let name = abc.constants.string(abc.methods.get(id)?.name)?;
                if name == "testFold" {
                    lift::integer_method(abc, id, result.as_ref().ok()?)
                } else {
                    None
                }
            })
        },
    );
    assert_eq!(
        report.inventory_coverage,
        Coverage::Complete,
        "{:?}",
        report.diagnostics
    );
    assert_eq!(
        report.ast_coverage,
        Coverage::Complete,
        "{:?}",
        report.diagnostics
    );
    let method = report
        .packs
        .into_iter()
        .find_map(|pack| pack.value.flatten())
        .expect("project testFold's lifted AST");
    let (sources, _) = exporter.as3_pack_sources(false, false);
    let source = sources
        .into_iter()
        .map(|(_, source)| source)
        .collect::<Vec<_>>()
        .join("\n");
    (source, method)
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--deobfuscate") {
        let swf = bytecode::fixture();
        let (sources, _) = Exporter::with_deobfuscate(&swf, true).as3_pack_sources(false, false);
        for (_, source) in sources {
            println!("{source}");
        }
        return;
    }
    let (source, mut method) = decompile();
    println!("=== AS3 decompiled from the in-memory ABC ===\n{source}");
    let stats = passes::run_passes(&mut method);
    println!(
        "=== testFold: lifted AST after passes ===\n{:?}\n{stats:?}",
        method.body
    );
    cases::demo();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integrated_deobfuscation_updates_rendered_strings_and_keeps_dynamic_access() {
        let swf = bytecode::fixture();
        let exporter = Exporter::with_deobfuscate(&swf, true);
        let (sources, _) = exporter.as3_pack_sources(false, false);
        let source = &sources
            .iter()
            .find(|(name, _)| name.ends_with("InspectionMvp.as"))
            .unwrap()
            .1;
        for expected in [
            "return param1 + param2;",
            "[\"length\",\"substr\",\"a-b\"]",
            "checkAndMutate()",
            "return §_-1a§;",
            "[\"§-raw§\"]",
            "_loc3_[0] = \"other\";",
            "param1[_loc3_[0]]",
            "case 99:",
            "getNextState",
        ] {
            assert!(source.contains(expected), "missing {expected:?}:\n{source}");
        }
    }

    #[test]
    fn decompiles_all_four_scenarios() {
        let (source, mut lifted) = decompile();
        for expected in [
            "if((0x2F ^ 0x2F | 0) == 0)",
            "return Boolean(checkAndMutate()) && false;",
            "§0_fn§",
            "var §_-1a§:int",
            "return §_-1a§;",
            "[\"§-raw§\"]",
            "[\"len\" + \"gth\",\"sub\" + \"str\",\"a-b\"]",
            "_loc3_[0] = \"other\";",
            "while(true)",
            "case 99:",
            "getNextState",
        ] {
            assert!(source.contains(expected), "missing {expected:?}:\n{source}");
        }
        use passes::{bin, run_passes, Expr::Local, Op::AddInt, Stmt::Return};
        assert!(run_passes(&mut lifted).changed);
        assert_eq!(lifted.body, vec![Return(bin(AddInt, Local(1), Local(2)))]);
        assert!(!run_passes(&mut lifted).changed);
    }
}
