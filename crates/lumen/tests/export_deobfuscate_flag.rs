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

/// A minimal AS1/2 movie whose only script is a constant condition the deobfuscator folds.
fn as2_flag_dependent_swf() -> lumen::Swf {
    use lumen::action::compile::{compile, Target};
    let bytes = compile("if(1!=5){trace(\"OK\");} else {trace(\"FAIL\");}", 10, Target::Actions, &[], None).unwrap().actions.to_bytes();
    lumen::Swf::new(
        10,
        lumen::types::Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        vec![
            lumen::tags::Tag::new(lumen::tags::code::DO_ACTION, bytes),
            lumen::tags::Tag::new(lumen::tags::code::SHOW_FRAME, vec![]),
            lumen::tags::Tag::new(lumen::tags::code::END, vec![]),
        ],
    )
}

/// The AS1/2 CLI p-code path reads its record through `Source::actions_with`, the only way the
/// flag reaches it: the plain read keeps both branches, the flagged one folds the condition.
#[test]
fn as2_actions_with_pcode_follows_the_deobfuscate_flag() {
    let swf = as2_flag_dependent_swf();
    let sources = lumen::action::scripts::export_paths(&lumen::action::scripts::tree(&swf));
    let src = sources.first().expect("the movie has one DoAction script").1.clone();
    let plain = lumen::action::pcode::to_pcode(&src.actions_with(&swf, false));
    let deobfuscated = lumen::action::pcode::to_pcode(&src.actions_with(&swf, true));
    assert!(plain.contains("Push \"FAIL\""), "the plain p-code should keep both branches:\n{plain}");
    assert!(deobfuscated.contains("Push \"OK\"") && !deobfuscated.contains("Push \"FAIL\""), "the flagged p-code should drop the constant condition:\n{deobfuscated}");
    assert_ne!(plain, deobfuscated, "the flag must change the AS1/2 p-code");
}

/// A decoded p-code list whose second conditional leaves two jump-only blocks (`locA`, `locB`)
/// between the branches and their join. `flattenJumps` bypasses each block, so only the flagged
/// graph stops seeing a cycle through them.
fn as2_list_with_jump_only_blocks() -> lumen::action::ActionList {
    lumen::action::asm::parse_pcode(
        "Push \"seed\"\nPop\nPush 1\nIf locA\nPush 1\nIf locB\nPush \"x\"\nTrace\nJump locA\nlocA:Jump locC\nlocB:Jump locC\nlocC:Push \"c\"\nTrace",
        10,
    )
    .unwrap()
}

/// Whether the decoded list has an unconditional `Jump` after its entry action, i.e. a block the
/// graph can only form out of that one jump.
fn has_jump_only_block(list: &lumen::action::ActionList) -> bool {
    list.actions.iter().skip(1).any(|a| matches!(a.op, lumen::action::Op::Jump { .. }))
}

/// The AS1/2 source path takes the same decoded list under both settings. Without the flag the
/// jump-only blocks survive as graph edges and the structurer reads their cycle as a loop; with it
/// `flattenJumps` bypasses them and only the nested conditions remain.
#[test]
fn as2_source_follows_the_deobfuscate_flag_on_a_jump_only_block() {
    let list = as2_list_with_jump_only_blocks();
    assert!(has_jump_only_block(&list), "the case needs a jump-only non-entry block");
    let source = |deobfuscate: bool| lumen::action::decomp::actions_to_source_with_cfg(&list, false, None, "", &Default::default(), deobfuscate, &|_| {}).replace("\r\n", "\n");
    let plain = source(false);
    let deobfuscated = source(true);
    assert!(plain.contains("while(true)") && plain.contains("break;"), "the plain graph should still see the cycle through the jump-only blocks:\n{plain}");
    assert!(!deobfuscated.contains("while(true)"), "the flagged graph should bypass the jump-only blocks:\n{deobfuscated}");
    assert!(plain.contains("trace(\"x\")") && deobfuscated.contains("trace(\"x\")") && deobfuscated.contains("trace(\"c\")"), "both settings must keep the reachable code:\nplain:\n{plain}\nflagged:\n{deobfuscated}");
    assert_ne!(plain, deobfuscated, "the flag must change the AS1/2 source of one decoded list");
}

#[test]
fn as2_class_fields_follow_the_exporter_toggle() {
    use lumen::action::compile::{compile, Target};
    use lumen::action::scripts::{export_paths, tree, Kind};
    use lumen::tags::{code, Tag};

    let actions = |text| compile(text, 10, Target::Actions, &[], None).unwrap().actions.to_bytes();
    let mut init = 1u16.to_le_bytes().to_vec();
    init.extend(actions("class CacheProbe { function CacheProbe() {} }"));
    let mut exports = vec![1, 0, 1, 0]; // One exported sprite, with character ID 1.
    exports.extend_from_slice(b"__Packages.CacheProbe\0");
    let swf = lumen::Swf::new(
        10,
        lumen::types::Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        vec![
            Tag::new(code::DEFINE_SPRITE, vec![1, 0, 1, 0, 0x40, 0, 0, 0]),
            Tag::new(code::EXPORT_ASSETS, exports),
            Tag::new(code::DO_INIT_ACTION, init),
            // These assignments are outside the class, so only the field scan adds declarations.
            Tag::new(code::DO_ACTION, actions("if (1!=5) { CacheProbe.liveField = 1; } else { CacheProbe.deadField = 2; }")),
            Tag::new(code::SHOW_FRAME, vec![]),
            Tag::new(code::END, vec![]),
        ],
    );
    let (_, class) = export_paths(&tree(&swf)).into_iter().find(|(_, s)| s.kind == Kind::DoInitAction).expect("AS2 class initializer");
    let plain = Exporter::new(&swf).as2_source(&class);
    let deobfuscated = Exporter::with_deobfuscate(&swf, true).as2_source(&class);
    for source in [&plain, &deobfuscated] {
        assert!(source.contains("class CacheProbe") && source.contains("var liveField;"), "{source}");
    }
    assert!(plain.contains("var deadField;"), "{plain}");
    assert!(!deobfuscated.contains("deadField"), "{deobfuscated}");

    for initial in [false, true] {
        let exporter = Exporter::with_deobfuscate(&swf, initial);
        for mode in [initial, !initial, initial] {
            exporter.set_deobfuscate(mode);
            let expected = if mode { &deobfuscated } else { &plain };
            assert_eq!(&exporter.as2_source(&class), expected, "initial mode {initial}, current mode {mode}");
            assert_eq!(&exporter.as2_source_with(&class, &|_| {}), expected, "source with hook, current mode {mode}");
        }
    }
}

/// A minimal AS3 ABC whose only method folds a constant condition when traps are removed.
fn as3_flag_dependent_abc() -> lumen::abc::Abc {
    use lumen::abc::{asm::assemble_method, pcode::method_pcode, Abc, MethodBody, MethodInfo, Script};
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    abc.bodies.push(MethodBody { method: 0, max_stack: 2, max_regs: 1, init_scope_depth: 0, max_scope_depth: 1, code: vec![0x47], exceptions: vec![], traits: vec![] });
    abc.body_of = vec![Some(0)];
    abc.scripts.push(Script { init: 0, traits: vec![] });
    let text = method_pcode(&abc, 0).replace(
        "returnvoid",
        "getlocal0\npushscope\npushtrue\niftrue done\npushstring \"unreachable\"\npop\ndone:\nreturnvoid",
    );
    assemble_method(&mut abc, 0, None, &text).unwrap();
    abc
}

/// The AS3 `pcode` path of the CLI reads through `entry_pcode_with`, the only way the flag
/// reaches ABC p-code: the plain read keeps the trap, the flagged one removes it.
#[test]
fn as3_entry_pcode_with_follows_the_deobfuscate_flag() {
    let abc = as3_flag_dependent_abc();
    let e = lumen::abc::scripts::entries(&abc)
        .into_iter()
        .find(|e| e.trait_index.is_none())
        .expect("the script has its own pack entry");
    let plain = lumen::abc::scripts::entry_pcode_with(&abc, &e, false);
    let deobfuscated = lumen::abc::scripts::entry_pcode_with(&abc, &e, true);
    assert!(plain.contains("pushstring \"unreachable\"") && plain.contains("iftrue"), "the plain p-code keeps the trap:\n{plain}");
    assert!(!deobfuscated.contains("unreachable") && !deobfuscated.contains("iftrue"), "the flagged p-code removes the trap:\n{deobfuscated}");
    assert_ne!(plain, deobfuscated, "the flag must change the AS3 p-code");
}
