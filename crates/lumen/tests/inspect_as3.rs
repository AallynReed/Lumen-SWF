//! The opt-in AS3 AST hooks: converted bodies by method, and the function closures their
//! printing converts, without changing what `pack_source` prints.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};

use lumen::abc::decomp::ctx::{Config, Ctx};
use lumen::abc::decomp::item::{self, K};
use lumen::abc::decomp::names::Dotted;
use lumen::abc::decomp::writer::Writer;
use lumen::abc::decomp::{script, with_big_stack};
use lumen::abc::{pool, tag_abc, Abc, Class, Instance, MethodBody, MethodInfo, Script, Trait, TraitData};
use lumen::tags::{code, Tag};
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf};

fn send_sync<T: Send + Sync>() {}

fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    payload.downcast_ref::<String>().cloned().or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_else(|| "non-string panic".into())
}

/// `Writer` keeps its auto traits: the inspection marker is a plain flag, no AST is stored.
#[test]
fn writer_stays_send_sync() {
    send_sync::<Writer>();
}

fn add_method(abc: &mut Abc) -> usize {
    let m = abc.methods.len();
    abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    let b = abc.bodies.len();
    abc.bodies.push(MethodBody { method: m, max_stack: 3, max_regs: 2, init_scope_depth: 0, max_scope_depth: 1, code: vec![0x47], exceptions: vec![], traits: vec![] });
    abc.body_of.push(Some(b));
    m
}

/// Replaces a method's code in the p-code form `assemble_method` parses.
fn assemble(abc: &mut Abc, m: usize, code: &str) {
    let text = lumen::abc::pcode::method_pcode(abc, m);
    let start = text.find("      code\n").unwrap() + "      code\n".len();
    let end = text.find("      end ; code").unwrap();
    let text = format!("{}{code}\n{}", &text[..start], &text[end..]);
    lumen::abc::asm::assemble_method(abc, m, None, &text).unwrap();
}

/// One script with a public class. `m0` the script initializer stores a closure; `m1` the class
/// initializer and `m3` the method do the same; `m2` the instance initializer assigns a closure
/// to slot `p`, which conversion moves into the class body. Each stored closure nestles one
/// function, and `m3` stores `m4` twice: `m5` is converted only while `m4` prints.
fn nested_functions_abc() -> (Abc, Vec<usize>) {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let m: Vec<usize> = (0..8).map(|_| add_method(&mut abc)).collect();
    let store = |f: usize, name: &str| format!("getlocal0\nnewfunction {f}\nsetproperty QName(PackageNamespace(\"\"),\"{name}\")");
    let body = |f: usize, name: &str| format!("getlocal0\npushscope\n{}\nreturnvoid", store(f, name));
    assemble(&mut abc, m[0], &body(4, "a"));
    // The class initializer assigns a closure to static slot `s`: extraction keeps the assignment
    // in the list and replaces it with `TraitSlotConst`, so one closure must be reported, once.
    assemble(&mut abc, m[1], "getlocal0\npushscope\ngetlocal0\nnewfunction 6\nsetproperty QName(PackageNamespace(\"\"),\"s\")\nreturnvoid");
    // Assigning slot `p` of the instance initializer moves an array holding a closure out of
    // its own list: the moved value is composite, not a bare NewFunction.
    assemble(&mut abc, m[2], "getlocal0\npushscope\ngetlocal0\npushbyte 0\nnewfunction 7\nnewarray 2\nsetproperty QName(PackageNamespace(\"\"),\"p\")\nreturnvoid");
    assemble(&mut abc, m[3], &format!("getlocal0\npushscope\n{}\n{}\nreturnvoid", store(4, "d"), store(4, "e")));
    assemble(&mut abc, m[4], &body(5, "f"));
    assemble(&mut abc, m[5], "getlocal0\npushscope\nreturnvoid");
    assemble(&mut abc, m[6], "getlocal0\npushscope\nreturnvoid");
    assemble(&mut abc, m[7], "getlocal0\npushscope\nreturnvoid");
    let ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let class_name = pool::qname(&mut abc, ns, "Test");
    let run = pool::qname(&mut abc, ns, "run");
    let p = pool::qname(&mut abc, ns, "p");
    let s = pool::qname(&mut abc, ns, "s");
    let inst = Instance {
        name: class_name,
        super_name: 0,
        flags: lumen::abc::instance_flags::SEALED,
        protected_ns: 0,
        interfaces: vec![],
        iinit: m[2],
        traits: vec![Trait { name: p, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] }],
    };
    abc.instances.push(inst);
    abc.classes.push(Class {
        cinit: m[1],
        traits: vec![
            Trait { name: s, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] },
            Trait { name: run, attrs: 0, data: TraitData::Method { disp_id: 0, method: m[3] }, metadata: vec![] },
        ],
    });
    abc.scripts.push(Script { init: m[0], traits: vec![Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] }] });
    (abc, m)
}

/// The published synthetic ABC inside an in-memory SWF, parsed back like the exporter sees it.
fn swf_roundtrip(abc: &Abc) -> Swf {
    let swf = Swf::new(
        10,
        Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        vec![Tag::new(code::DO_ABC, abc.to_bytes()), Tag::new(code::SHOW_FRAME, vec![]), Tag::new(code::END, vec![])],
    );
    let data = swf.save(&SaveOptions { compression: Compression::None, encrypt: false }).unwrap();
    Swf::parse(&data).expect("the synthetic SWF parses back")
}

fn abc_of(swf: &Swf) -> Abc {
    let tag = swf.timeline.tags.iter().find(|t| t.code == code::DO_ABC).expect("the movie has a DoABC tag");
    Abc::parse(tag_abc(tag).expect("a DoABC body is an ABC").0).expect("the ABC parses back")
}

struct Seen {
    methods: Vec<(usize, bool)>,
    iinit_items: usize,
    closures: Vec<(usize, Option<usize>, usize, usize)>,
    /// script, class, name, is_static, method, value is the moved array, value holds a closure.
    decls: Vec<(usize, i32, Dotted, bool, usize, bool, bool)>,
    script_init_empty: bool,
    class_init_empty: Option<bool>,
}

fn inspect_pack_of(abc: &Abc) -> (String, Seen) {
    let ctx = Ctx::new(abc, Config::default());
    let pack = script::packs(&ctx, 0).into_iter().next().expect("one public class pack");
    let seen = script::inspect_pack(&ctx, &pack, |ast| Seen {
        methods: ast.methods().map(|(id, r)| (id, r.is_ok())).collect(),
        iinit_items: ast.method(2).map_or(0, |r| r.as_ref().map_or(0, |c| c.items.borrow().len())),
        closures: ast.closures().iter().map(|c| (c.id, c.parent, c.root, c.method)).collect(),
        decls: ast
            .declaration_initializers()
            .map(|d| (d.script, d.class, d.name.clone(), d.is_static, d.method, matches!(d.value.borrow().k, K::NewArray { .. }), item::all_sub_items(d.value).iter().any(item::is::new_function)))
            .collect(),
        script_init_empty: ast.script_init_empty(),
        class_init_empty: ast.class_init_empty(0),
    });
    (script::pack_source(&ctx, &pack), seen)
}

#[test]
fn roots_report_closures_in_postorder_with_exact_parents() {
    let (abc, m) = nested_functions_abc();
    let swf = swf_roundtrip(&abc);
    let abc = abc_of(&swf);
    with_big_stack(|| {
        let (src, seen) = inspect_pack_of(&abc);
        // Every root converts in the conversion pass: script init, cinit, iinit and the method.
        for &id in &m[..4] {
            assert!(seen.methods.contains(&(id, true)), "method {id} missing or failed: {:?}", seen.methods);
        }
        assert!(!seen.script_init_empty, "script initializer printed something");
        assert_eq!(seen.class_init_empty, Some(false), "class initializer printed something");

        let mut by_method: HashMap<usize, Vec<usize>> = HashMap::new();
        for (i, &(id, parent, root, method)) in seen.closures.iter().enumerate() {
            by_method.entry(method).or_default().push(id);
            // Postorder: a parent is recorded after every child, and a child shares its root.
            if let Some(parent) = parent {
                let at = seen.closures.iter().position(|c| c.0 == parent).expect("parent recorded");
                assert!(at > i, "parent {parent} must follow child {id}");
                let proot = seen.closures.iter().find(|c| c.0 == parent).expect("parent recorded").2;
                assert_eq!(root, proot, "closure {id} inherits its parent's root");
            }
        }
        assert_eq!(by_method[&m[4]].len(), 3, "m4 occurs once under the script initializer and twice under the method");
        assert_eq!(by_method[&m[5]].len(), 3, "each m4 occurrence converts its own m5 at print time");
        // Exact root identity of the initializer closures.
        let root_of = |method: usize| -> Vec<usize> { seen.closures.iter().filter(|c| c.3 == method).map(|c| c.2).collect() };
        assert_eq!(root_of(m[4]).iter().filter(|r| **r == m[3]).count(), 2, "two method occurrences: {:?}", root_of(m[4]));
        assert!(root_of(m[4]).contains(&m[0]), "the script initializer's occurrence: {:?}", root_of(m[4]));
        assert_eq!(root_of(m[6]), vec![m[1]], "the class initializer root");
        assert_eq!(root_of(m[7]), vec![m[2]], "the instance initializer root");
        // Nested bodies exist only as closure records, converted while their parent printed.
        assert!(seen.methods.iter().all(|&(id, _)| !(4..8).contains(&id)));
        // The instance initializer assigned its closure to slot `p`: conversion moved it out of
        // the constructor list into the class-body declaration, and the report still has it.
        assert_eq!(seen.iinit_items, 0, "the instance initializer list is empty after extraction");
        assert!(src.contains("var p:* = [0,function"), "the moved composite initializer prints as a member:\n{src}");
        assert!(!src.contains("this.p ="), "the constructor no longer assigns it:\n{src}");
        // The complete AST carries the moved declaration expression itself, borrowed from the
        // extraction record. The class static slot `s` is not a declaration initializer: its
        // value stays in the class initializer's converted body.
        assert_eq!(seen.decls.len(), 1, "only the instance slot moves to a declaration: {:?}", seen.decls);
        assert_eq!((seen.decls[0].0, seen.decls[0].1, seen.decls[0].3, seen.decls[0].4), (0, 0, false, m[2]));
        assert_eq!(seen.decls[0].2, Dotted::new(&["p"]), "the moved trait's qualified name");
        assert!(seen.decls[0].5, "the declaration value is the composite array");
        assert!(seen.decls[0].6, "the declaration value holds the converted closure");
    });
}

#[test]
fn rendering_matches_pack_source_and_break_skips_it() {
    let (abc, _) = nested_functions_abc();
    with_big_stack(|| {
        // Normal writer.
        let ctx = Ctx::new(&abc, Config::default());
        let pack = script::packs(&ctx, 0).into_iter().next().expect("one public class pack");
        let plain = script::pack_source(&ctx, &pack);
        let (r, text) = script::pack_source_with_ast(&ctx, &pack, |_| ControlFlow::Continue(7u8));
        assert_eq!(r, 7);
        assert_eq!(text.as_deref(), Some(plain.as_str()), "inspected rendering is the default rendering");
        let (r, text) = script::pack_source_with_ast(&ctx, &pack, |_| ControlFlow::Break(9u8));
        assert_eq!((r, text), (9, None));

        // Stream writer, as the file export uses.
        let cfg = Config { file_writer: true, ..Config::default() };
        let ctx = Ctx::new(&abc, cfg);
        let pack = script::packs(&ctx, 0).into_iter().next().expect("one public class pack");
        let plain = script::pack_source(&ctx, &pack);
        let (_, text) = script::pack_source_with_ast(&ctx, &pack, |_| ControlFlow::Continue(()));
        assert_eq!(text.as_deref(), Some(plain.as_str()), "streamed rendering is the default streamed rendering");
    });
}

/// A script with no public class: both its package-namespace script slots are assigned closures
/// in the script initializer. `initializer_slots` removes those values from the converted list,
/// so no print of the root tree reaches them; the hook must still report them under the script
/// initializer, in assignment order.
fn script_slots_abc() -> (Abc, usize, usize, usize) {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let m: Vec<usize> = (0..3).map(|_| add_method(&mut abc)).collect();
    assemble(&mut abc, m[0], "getlocal0\npushscope\ngetglobalscope\nnewfunction 1\nsetslot 0\ngetglobalscope\nnewfunction 2\nsetslot 1\nreturnvoid");
    assemble(&mut abc, m[1], "getlocal0\npushscope\nreturnvoid");
    assemble(&mut abc, m[2], "getlocal0\npushscope\nreturnvoid");
    let pkg_ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "pkg");
    let pkg_int_ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE_INTERNAL, "pkgint");
    let pslot = pool::qname(&mut abc, pkg_ns, "pslot");
    let islot = pool::qname(&mut abc, pkg_int_ns, "islot");
    abc.scripts.push(Script {
        init: m[0],
        traits: vec![
            Trait { name: pslot, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] },
            Trait { name: islot, attrs: 0, data: TraitData::Slot { slot_id: 1, type_name: 0, value: None }, metadata: vec![] },
        ],
    });
    (abc, m[0], m[1], m[2])
}

#[test]
fn script_package_slot_closures_are_reported() {
    let (abc, init, first, second) = script_slots_abc();
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        // The script initializer is converted in the trailing pack that lists no traits.
        let pack = script::packs(&ctx, 0).into_iter().find(|p| p.traits.is_empty()).expect("the script pack");
        let (methods, closures, init_empty, decls) = script::inspect_pack(&ctx, &pack, |ast| {
            let methods: Vec<(usize, bool)> = ast.methods().map(|(id, r)| (id, r.is_ok())).collect();
            let closures: Vec<(usize, usize, usize)> = ast.closures().iter().map(|c| (c.id, c.root, c.method)).collect();
            let decls: Vec<(usize, i32, Dotted, bool, usize, bool)> = ast
                .declaration_initializers()
                .map(|d| {
                    let closure = item::is::new_function(d.value)
                        || item::all_sub_items(d.value).iter().any(item::is::new_function);
                    (d.script, d.class, d.name.clone(), d.is_static, d.method, closure)
                })
                .collect();
            (methods, closures, ast.script_init_empty(), decls)
        });
        assert!(methods.contains(&(init, true)), "the script initializer converts: {methods:?}");
        assert!(init_empty, "the initializer list is empty once its package slots are removed");
        assert_eq!(closures, vec![(0, init, first), (1, init, second)], "both package slot closures, in order");
        // This trailing pack renders no declaration, so the moved expressions are reported from
        // extraction alone, in assignment order, and borrow the functions they assigned. Each
        // `method` is the initializer that extracted the value.
        assert_eq!(
            decls,
            vec![(0, -1, Dotted::new(&["pkg", "pslot"]), false, init, true), (0, -1, Dotted::new(&["pkgint", "islot"]), false, init, true)],
            "both moved package slot initializer expressions"
        );
    });
}

/// P-code mode has no converted bodies, so both opt-in hooks must fail before calling their
/// callback instead of returning an empty, false AST. `pack_source` keeps its p-code output.
#[test]
fn ast_hooks_reject_pcode_without_calling_back() {
    let (abc, _) = nested_functions_abc();
    let ctx = Ctx::new(&abc, Config { pcode: true, ..Config::default() });
    let pack = script::packs(&ctx, 0).into_iter().next().expect("one public class pack");

    let inspected = AtomicBool::new(false);
    let r = catch_unwind(AssertUnwindSafe(|| script::inspect_pack(&ctx, &pack, |_| inspected.store(true, Ordering::SeqCst))));
    let message = panic_text(r.expect_err("inspect_pack must reject a p-code context"));
    assert!(message.contains("pcode = false"), "inspect_pack must name the p-code precondition: {message}");
    assert!(!inspected.load(Ordering::SeqCst), "inspect_pack must not call the AST callback");

    let continued = AtomicBool::new(false);
    let r = catch_unwind(AssertUnwindSafe(|| {
        script::pack_source_with_ast(&ctx, &pack, |_| {
            continued.store(true, Ordering::SeqCst);
            ControlFlow::Continue(())
        })
    }));
    let message = panic_text(r.expect_err("pack_source_with_ast must reject a p-code context"));
    assert!(message.contains("pcode = false"), "pack_source_with_ast must name the p-code precondition: {message}");
    assert!(!continued.load(Ordering::SeqCst), "pack_source_with_ast must not call the AST callback");

    let plain = script::pack_source(&ctx, &pack);
    assert!(plain.contains("code") && plain.contains("function"), "normal p-code text still comes from pack_source: {plain:?}");
}
