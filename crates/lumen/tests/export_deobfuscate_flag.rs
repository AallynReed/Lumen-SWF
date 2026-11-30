//! The Exporter's deobfuscation flag reaches every AS3 export path, the batch pack export included.

use lumen::abc::scripts::entries;
use lumen::abc::tag_abc;
use lumen::export::Exporter;
use std::path::Path;

/// The corpus SWF with the first script's class body replaced by code whose output depends
/// on the deobfuscation setting, as an ABC tag replacement through the public edit API.
fn swf_with_flag_dependent_body() -> Option<lumen::Swf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/libsrc/ffdec_lib");
    let swf = lumen::Swf::parse(&std::fs::read(root.join("testdata/as3/as3.swf")).ok()?).unwrap();
    let mut paths = Vec::new();
    let mut abcs = Vec::new();
    swf.walk(|p, t| {
        if let Some((d, _)) = tag_abc(t) {
            if let Ok(a) = lumen::abc::Abc::parse(d) {
                paths.push(p.to_vec());
                abcs.push(a);
            }
        }
    });
    let e = entries(&abcs[0]).into_iter().find(|e| e.trait_index.is_some())?;
    let text = format!("package {} {{ public class {} {{  public static function log(s){{ }} public static function test(){{ if(1!=5){{log(\"OK\");}} else {{log(\"FAIL\");}} }}   }}  }}", e.package, e.name);
    let abc = lumen::abc::decomp::with_big_stack(|| lumen::as3_replace::replace_script(&abcs, 0, e.script, e.trait_index, &text, &[])).ok()?;
    let mut swf = swf;
    swf.set_abc_bytes(&paths[0], &abc).ok()?;
    Some(swf)
}

#[test]
fn batch_pack_export_follows_the_deobfuscate_flag() {
    let Some(swf) = swf_with_flag_dependent_body() else {
        eprintln!("test corpus not found; skipping");
        return;
    };
    let plain = Exporter::new(&swf).as3_pack_sources(false, false).0.into_iter().map(|(_, t)| t).collect::<Vec<_>>().join("\n");
    let deobfuscated = Exporter::with_deobfuscate(&swf, true).as3_pack_sources(false, false).0.into_iter().map(|(_, t)| t).collect::<Vec<_>>().join("\n");
    // Without the flag the `if(1 != 5)` guard survives; with it only the taken branch is printed.
    assert!(plain.contains("FAIL"), "the plain export should keep both branches:\n{plain}");
    assert!(!deobfuscated.contains("FAIL") && deobfuscated.contains("\"OK\""), "the flagged export should drop the constant condition:\n{deobfuscated}");
}
