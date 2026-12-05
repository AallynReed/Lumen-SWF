//! AS3 AST hook over a synthetic in-memory SWF: the AVM2 `SecondPass` is emitted, and the
//! converted bodies the hook sees still carry the finalized switch and loop labels.

use std::ops::ControlFlow;

use lumen::abc::asm::assemble_method;
use lumen::abc::decomp::ctx::{Config, Ctx};
use lumen::abc::decomp::graph::G;
use lumen::abc::decomp::item::{self, It, K, List};
use lumen::abc::decomp::ld::{Ld, SecondPass};
use lumen::abc::decomp::method;
use lumen::abc::decomp::names::Dotted;
use lumen::abc::decomp::translate::Tr;
use lumen::abc::pcode::method_pcode;
use lumen::abc::pool;
use lumen::abc::{tag_abc, Abc, Class, Instance, MethodBody, MethodInfo, Multiname, Script, Trait, TraitData};
use lumen::tags::{code, Tag};
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf};

/// A loop whose body has a two-value switch; its `break` leaves the loop, so the switch and the
/// loop only keep their labels once the retry has the first pass's switch map.
const SWITCH_IN_LOOP_PCODE: &str = "\
            pushbyte 0
            setlocal2
            pushbyte 0
            setlocal3
   condition:
            getlocal2
            pushbyte 10
            ifge after
            getlocal1
            pushstring \"A\"
            ifstricteq found
            getlocal1
            pushstring \"B\"
            ifstricteq found
            inclocal_i 2
            jump condition
   found:
            pushbyte 1
            setlocal3
            jump after
   after:
            findproperty QName(PackageNamespace(\"\"),\"trace\")
            getlocal3
            callpropvoid QName(PackageNamespace(\"\"),\"trace\"), 1
";

/// Two loops whose inner one jumps straight to the outer loop's head: the decompiler turns that
/// into a labeled `continue` of the outer loop.
const LABELED_CONTINUE_PCODE: &str = "\
            pushbyte 0
            setlocal2
   outer_condition:
            getlocal2
            pushbyte 3
            ifge done
            pushbyte 0
            setlocal3
   inner_condition:
            getlocal3
            pushbyte 3
            ifge after_inner
            getlocal1
            iftrue outer_continue
            inclocal_i 3
            jump inner_condition
   after_inner:
            findproperty QName(PackageNamespace(\"\"),\"trace\")
            pushstring \"after inner\"
            callpropvoid QName(PackageNamespace(\"\"),\"trace\"), 1
   outer_continue:
            inclocal_i 2
            jump outer_condition
   done:
            findproperty QName(PackageNamespace(\"\"),\"trace\")
            pushstring \"done\"
            callpropvoid QName(PackageNamespace(\"\"),\"trace\"), 1
";

/// A script function `run(param1)`; the script initializer is a body-less method, so the pack
/// converts only the function.
fn test_abc() -> Abc {
    test_abc_with(SWITCH_IN_LOOP_PCODE)
}

/// The same single-body script with a different instruction sequence.
fn test_abc_with(pcode: &str) -> Abc {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    abc.methods.push(MethodInfo { param_types: vec![0], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    abc.bodies.push(MethodBody { method: 0, max_stack: 1, max_regs: 2, init_scope_depth: 0, max_scope_depth: 1, code: vec![0x47], exceptions: vec![], traits: vec![] });
    abc.body_of = vec![Some(0), None];
    let name = pool::str_id(&mut abc, "run");
    let ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let qn = pool::mn(&mut abc, Multiname::QName { attr: false, ns, name });
    abc.instances.push(Instance { name: qn, super_name: 0, flags: 0, protected_ns: 0, interfaces: vec![], iinit: 0, traits: vec![] });
    abc.classes.push(Class { cinit: 0, traits: vec![] });
    abc.scripts.push(Script { init: 1, traits: vec![Trait { name: qn, attrs: 0, data: TraitData::Function { slot_id: 0, method: 0 }, metadata: vec![] }] });
    let text = method_pcode(&abc, 0);
    let start = text.find("      code\n").unwrap() + "      code\n".len();
    let end = text.find("      end ; code").unwrap();
    let text = format!("{}getlocal0\npushscope\n{pcode}returnvoid\n{}", &text[..start], &text[end..]);
    assemble_method(&mut abc, 0, None, &text).unwrap();
    abc
}

/// The synthetic movie for `abc`, parsed back through the container path.
fn swf_roundtrip(abc: &Abc) -> (Swf, Abc) {
    let swf = Swf::new(
        10,
        Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        vec![Tag::new(code::DO_ABC, abc.to_bytes()), Tag::new(code::SHOW_FRAME, vec![]), Tag::new(code::END, vec![])],
    );
    let data = swf.save(&SaveOptions { compression: Compression::None, encrypt: false }).unwrap();
    let swf = Swf::parse(&data).expect("the synthetic SWF parses back");
    let tag = swf.timeline.tags.iter().find(|t| t.code == code::DO_ABC).expect("the movie has a DoABC tag");
    let abc = Abc::parse(tag_abc(tag).expect("a DoABC body is an ABC").0).expect("the ABC parses back");
    (swf, abc)
}

/// One graph translation exactly as `method.rs` runs it, returning the second-pass request.
fn translate_once(ctx: &Ctx, second: Option<SecondPass>) -> Result<List, SecondPass> {
    let body = ctx.abc.body(0).unwrap();
    let code = method::prepare_code(ctx, body, false, 0, false, 0, -1);
    let tr = Tr { ctx, body, code, method: 0, is_static: false, script_index: 0, class_index: -1, local_reg_names: Default::default(), fqn: Vec::<Dotted>::new(), swf_version: ctx.swf_version, call_stack: vec![], path: "run".into() };
    let mut g = G::new(&tr);
    g.heads = g.make_graph(&[]);
    let mut ld = Ld::new(std::rc::Rc::new(std::cell::Cell::new(0)));
    ld.second_pass = second.map(std::rc::Rc::new);
    g.translate_pass(&mut ld, 0)
}

/// Loop ids with their label decisions, plus switch ids, breaks and continues under `items`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Found {
    loops: Vec<(i64, bool)>,
    switches: Vec<(i64, usize)>,
    breaks: Vec<(i64, bool)>,
    continues: Vec<(i64, bool)>,
}

fn collect(items: &[It], out: &mut Found) {
    for it in items {
        match &it.borrow().k {
            K::While { loop_id, label_used, .. }
            | K::DoWhile { loop_id, label_used, .. }
            | K::For { loop_id, label_used, .. }
            | K::ForIn { loop_id, label_used, .. }
            | K::ForEachIn { loop_id, label_used, .. } => out.loops.push((*loop_id, *label_used)),
            K::Switch { loop_id, case_values, label_used, .. } => {
                out.loops.push((*loop_id, *label_used));
                out.switches.push((*loop_id, case_values.borrow().len()));
            }
            K::Break { loop_id, label_required, .. } => out.breaks.push((*loop_id, *label_required)),
            K::Continue { loop_id, label_required } => out.continues.push((*loop_id, *label_required)),
            _ => {}
        }
        for sub in item::subs(it) {
            collect(&sub.borrow().clone(), out);
        }
    }
}

#[test]
fn first_pass_emits_second_pass_data_and_retry_keeps_the_switch() {
    let abc = test_abc();
    let mut ctx = Ctx::new(&abc, Config::testing());
    ctx.swf_version = 10;

    let Err(sp) = translate_once(&ctx, None) else { panic!("the first translation always asks for a second pass") };
    assert_eq!(sp.switch_cases.len(), 1, "the loop's switch is found in the first pass");
    assert!(!sp.switch_cases[0].is_empty(), "the switch's case parts are recorded for the retry");
    assert_eq!(sp.switch_breaks, vec![None], "a non-loop switch records no break part");

    let retry = translate_once(&ctx, Some(sp)).expect("the retry with the switch map succeeds");
    let mut found = Found::default();
    collect(&retry.borrow().clone(), &mut found);
    assert_eq!(found.switches.len(), 1, "{found:?}");
    assert_eq!(found.switches[0].1, 2, "the switch keeps both cases: {found:?}");
    let (break_loop, _) = found.breaks[0];
    assert!(break_loop != found.switches[0].0, "the break leaves the switch's loop: {found:?}");
}

#[test]
fn hook_retains_switch_and_loop_labels_from_a_swf() {
    let abc = test_abc();
    let (swf, abc) = swf_roundtrip(&abc);

    let mut ctx = Ctx::new(&abc, Config::testing());
    ctx.swf_version = swf.header.version;
    let packs = lumen::abc::decomp::script::packs(&ctx, 0);
    let pack = packs.first().expect("the script function forms one pack");
    let found = lumen::abc::decomp::script::inspect_pack(&ctx, pack, |ast| {
        let mut out = Vec::new();
        for (m, r) in ast.methods() {
            let conv = r.as_ref().expect("the body converts");
            let mut f = Found::default();
            collect(&conv.items.borrow().clone(), &mut f);
            out.push((m, f));
        }
        out
    });
    let (_, f) = found.iter().find(|(m, _)| *m == 0).expect("the hook exposes the function body");
    assert_eq!(f.switches.len(), 1, "converted bodies carry the switch: {f:?}");
    assert_eq!(f.switches[0].1, 2, "{f:?}");
    assert_eq!(f.breaks.len(), 1, "{f:?}");
    let (break_loop, label_required) = f.breaks[0];
    assert!(break_loop != f.switches[0].0 && label_required, "the break out of the switch needs its loop label after the dry run: {f:?}");

    let src = lumen::abc::decomp::script::pack_source(&ctx, pack);
    assert!(src.contains("switch(param1)"), "{src}");
    assert!(src.contains("loop0:") && src.contains("break loop0;"), "{src}");
}

#[test]
fn hook_retains_labeled_continue_from_a_swf() {
    let abc = test_abc_with(LABELED_CONTINUE_PCODE);
    let (swf, abc) = swf_roundtrip(&abc);

    let mut ctx = Ctx::new(&abc, Config::testing());
    ctx.swf_version = swf.header.version;
    let packs = lumen::abc::decomp::script::packs(&ctx, 0);
    let pack = packs.first().expect("the script function forms one pack");
    let found = lumen::abc::decomp::script::inspect_pack(&ctx, pack, |ast| {
        let mut out = Vec::new();
        for (m, r) in ast.methods() {
            let conv = r.as_ref().expect("the body converts");
            let mut f = Found::default();
            collect(&conv.items.borrow().clone(), &mut f);
            out.push((m, f));
        }
        out
    });
    let (_, f) = found.iter().find(|(m, _)| *m == 0).expect("the hook exposes the function body");
    assert_eq!(f.continues.len(), 2, "both jumps out of the inner loop become continues: {f:?}");
    let labeled: Vec<i64> = f.continues.iter().filter(|(_, req)| *req).map(|(id, _)| *id).collect();
    assert_eq!(labeled.len(), 1, "only the jump past the inner loop needs a label: {f:?}");
    assert_eq!(f.loops.len(), 2, "both loops are converted: {f:?}");
    let loop_labels: Vec<i64> = f.loops.iter().filter(|(_, used)| *used).map(|(id, _)| *id).collect();
    assert_eq!(loop_labels, labeled, "the labeled continue targets the loop whose label is printed: {f:?}");
    let unlabeled = f.continues.iter().find(|(_, req)| !*req).expect("one continue stays unlabeled");
    assert_ne!(unlabeled.0, labeled[0], "the unlabeled continue is the inner loop's own jump: {f:?}");

    let src = lumen::abc::decomp::script::pack_source(&ctx, pack);
    assert!(src.contains("continue loop0;"), "{src}");
    assert!(src.contains("loop0:"), "{src}");

    let (_, continued) = lumen::abc::decomp::script::pack_source_with_ast(&ctx, pack, |ast| {
        let mut inner = None;
        for (m, r) in ast.methods() {
            if m == 0 {
                let conv = r.as_ref().unwrap();
                let mut f = Found::default();
                collect(&conv.items.borrow().clone(), &mut f);
                inner = Some(f);
            }
        }
        ControlFlow::Continue(inner)
    });
    let continued = continued.expect("Continue keeps the source");
    assert_eq!(continued, src, "the opt-in continuation must print the same source");
}
