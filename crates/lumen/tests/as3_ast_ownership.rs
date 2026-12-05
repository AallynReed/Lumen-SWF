//! The opt-in AS3 AST evidence: every conversion instance attributed to its exact owner,
//! closures tied to the `K::NewFunction` occurrence that triggered them, conversion counts that
//! separate real conversions from recursive references and no-body occurrences, and declaration
//! initializers with trait owner, extraction order and original command.

use lumen::abc::decomp::ctx::{Config, Ctx};
use lumen::abc::decomp::inspection::{self, Coverage, Owner, TraitOwner};
use lumen::abc::decomp::item::{self, K};
use lumen::abc::decomp::method;
use lumen::abc::decomp::{script, with_big_stack};
use lumen::abc::{pool, Abc, Class, Instance, MethodBody, MethodInfo, Script, Trait, TraitData};
use lumen::export::inspection::{PackStatus, Selection};
use lumen::export::Exporter;
use lumen::types::Rect;
use lumen::{Swf, Tag};

fn add_method(abc: &mut Abc) -> usize {
    let m = abc.methods.len();
    abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    let b = abc.bodies.len();
    abc.bodies.push(MethodBody { method: m, max_stack: 3, max_regs: 2, init_scope_depth: 0, max_scope_depth: 1, code: vec![0x47], exceptions: vec![], traits: vec![] });
    abc.body_of.push(Some(b));
    m
}

/// A method with a signature but no body: printing its `NewFunction` yields an empty block.
fn add_bodyless_method(abc: &mut Abc) -> usize {
    let m = abc.methods.len();
    abc.methods.push(MethodInfo { param_types: vec![], return_type: 0, name: 0, flags: 0, optional: vec![], param_names: vec![] });
    abc.body_of.push(None);
    m
}

/// Replaces a method's code in the p-code form `assemble_method` parses.
fn assemble(abc: &mut Abc, m: usize, code: &str) {
    let text = lumen::abc::pcode::method_pcode(abc, m);
    let start = text.find("      code
").unwrap() + "      code
".len();
    let end = text.find("      end ; code").unwrap();
    let text = format!("{}{code}
{}", &text[..start], &text[end..]);
    lumen::abc::asm::assemble_method(abc, m, None, &text).unwrap();
}

/// Stores a closure in a property of the scope object the initializer runs in.
fn store(f: usize, name: &str) -> String {
    format!("getlocal0
newfunction {f}
setproperty QName(PackageNamespace(\"\"),\"{name}\")")
}

fn empty_body(abc: &mut Abc) -> usize {
    let m = add_method(abc);
    assemble(abc, m, "getlocal0
pushscope
returnvoid");
    m
}

/// One class script: m0 script init, m1 cinit, m2 iinit, m3 the static method `run`,
/// m4 the instance method, m5 a private package-level function trait. One pack holds all of it.
fn owners_abc() -> (Abc, Vec<usize>) {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let m0 = empty_body(&mut abc);
    let m1 = empty_body(&mut abc);
    let m2 = empty_body(&mut abc);
    let m3 = empty_body(&mut abc);
    let m4 = empty_body(&mut abc);
    let m5 = empty_body(&mut abc);
    let ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let class_name = pool::qname(&mut abc, ns, "Test");
    let run = pool::qname(&mut abc, ns, "run");
    let inst_m = pool::qname(&mut abc, ns, "im");
    let private_ns = pool::ns(&mut abc, lumen::abc::ns_kind::PRIVATE, "");
    let fn_name = pool::qname(&mut abc, private_ns, "fn");
    let inst = Instance {
        name: class_name,
        super_name: 0,
        flags: lumen::abc::instance_flags::SEALED,
        protected_ns: 0,
        interfaces: vec![],
        iinit: m2,
        traits: vec![Trait { name: inst_m, attrs: 0, data: TraitData::Method { disp_id: 0, method: m4 }, metadata: vec![] }],
    };
    abc.instances.push(inst);
    abc.classes.push(Class {
        cinit: m1,
        traits: vec![Trait { name: run, attrs: 0, data: TraitData::Method { disp_id: 0, method: m3 }, metadata: vec![] }],
    });
    abc.scripts.push(Script {
        init: m0,
        traits: vec![
            Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] },
            Trait { name: fn_name, attrs: 0, data: TraitData::Function { slot_id: 0, method: m5 }, metadata: vec![] },
        ],
    });
    (abc, vec![m0, m1, m2, m3, m4, m5])
}

#[test]
fn each_root_conversion_names_its_exact_owner() {
    let (abc, m) = owners_abc();
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        let pack = script::packs(&ctx, 0).into_iter().next().expect("the class pack");
        let (owners, counts) = script::inspect_pack(&ctx, &pack, |ast| {
            (ast.bodies().iter().map(|b| (b.owner.clone(), b.method)).collect::<Vec<_>>(), ast.conversion_counts())
        });
        // Conversion order: script init, cinit, iinit, then class and instance traits.
        assert_eq!(
            owners,
            vec![
                (Owner::Script { script: 0 }, m[0]),
                (Owner::ClassInit { script: 0, class: 0 }, m[1]),
                (Owner::InstanceInit { script: 0, class: 0 }, m[2]),
                (Owner::Trait(TraitOwner { script: 0, class: 0, ordinal: 0, is_static: true }), m[3]),
                (Owner::Trait(TraitOwner { script: 0, class: 0, ordinal: 0, is_static: false }), m[4]),
                (Owner::Trait(TraitOwner { script: 0, class: -1, ordinal: 1, is_static: false }), m[5]),
            ],
            "each owner is exact, including the trait ordinal"
        );
        assert_eq!(counts.roots, 6, "one root conversion entered per owner");
        assert_eq!((counts.closures, counts.recursive_references, counts.no_body), (0, 0, 0));
        assert_eq!(counts.conversions(), 6);
        assert!(m.iter().all(|&me| abc.body_of.get(me).copied().flatten().is_some()));
    });
}

/// A static method and an instance function trait sharing one method index: two conversion
/// instances with different owners in one pack, and the method-keyed view is marked ambiguous.
fn ambiguous_abc() -> (Abc, Vec<usize>) {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let cinit = empty_body(&mut abc);
    let shared = empty_body(&mut abc);
    let iinit = empty_body(&mut abc);
    let script_init = empty_body(&mut abc);
    let ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let class_name = pool::qname(&mut abc, ns, "Test");
    let shared_name = pool::qname(&mut abc, ns, "shared");
    let fn_name = pool::qname(&mut abc, ns, "fn");
    let inst = Instance {
        name: class_name,
        super_name: 0,
        flags: lumen::abc::instance_flags::SEALED,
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
    (abc, vec![cinit, shared, iinit, script_init])
}

#[test]
fn one_method_under_two_owners_is_two_instances_and_ambiguous() {
    let (abc, m) = ambiguous_abc();
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        let pack = script::packs(&ctx, 0).into_iter().next().expect("the class pack");
        script::inspect_pack(&ctx, &pack, |ast| {
            let instances: Vec<Owner> = ast.bodies().iter().filter(|b| b.method == m[1]).map(|b| b.owner.clone()).collect();
            assert_eq!(
                instances,
                vec![
                    Owner::Trait(TraitOwner { script: 0, class: 0, ordinal: 0, is_static: true }),
                    Owner::Trait(TraitOwner { script: 0, class: 0, ordinal: 0, is_static: false }),
                ],
                "one instance per owner"
            );
            assert!(ast.is_ambiguous(m[1]), "two owners for one method");
            assert!(!ast.is_ambiguous(m[0]));
            assert_eq!(ast.conversion_counts().roots, 5, "the shared method really converted twice: {:?}", ast.bodies());
            assert!(ast.bodies().iter().all(|b| b.result.is_some()));
            // The two owner trees are independent: each instance carries its own state and its
            // own (empty) event slice, so neither can borrow the other's outcome.
            for (b, state) in ast.body_states().filter(|(b, _)| b.method == m[1]) {
                assert_eq!(state, inspection::BodyState::Ok);
                assert!(b.result.as_ref().unwrap().is_ok());
                assert!(b.events.is_empty());
            }
            let diags = ast.diagnostics();
            assert!(diags.contains(&inspection::InspectionDiagnostic { kind: inspection::DiagnosticKind::AmbiguousOwnership, method: m[1] }), "{diags:?}");
        });
    });
}

/// m0 stores m1 twice (two occurrences, each printing a self-reference once) and stores m2,
/// which has no body.
fn counts_abc() -> (Abc, Vec<usize>) {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let m0 = add_method(&mut abc);
    let m1 = add_method(&mut abc);
    let m2 = add_bodyless_method(&mut abc);
    let cinit = empty_body(&mut abc);
    let iinit = empty_body(&mut abc);
    let body = format!("getlocal0
pushscope
{}
{}
{}
returnvoid", store(m1, "a"), store(m1, "b"), store(m2, "c"));
    assemble(&mut abc, m0, &body);
    assemble(&mut abc, m1, &format!("getlocal0
pushscope
{}
returnvoid", store(m1, "self")));
    let ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let class_name = pool::qname(&mut abc, ns, "Test");
    let inst = Instance { name: class_name, super_name: 0, flags: lumen::abc::instance_flags::SEALED, protected_ns: 0, interfaces: vec![], iinit, traits: vec![] };
    abc.instances.push(inst);
    abc.classes.push(Class { cinit, traits: vec![] });
    abc.scripts.push(Script { init: m0, traits: vec![Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] }] });
    (abc, vec![m0, m1, m2, cinit, iinit])
}

#[test]
fn counts_separate_conversions_from_references_and_no_body() {
    let (abc, m) = counts_abc();
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        let pack = script::packs(&ctx, 0).into_iter().next().expect("the class pack");
        script::inspect_pack(&ctx, &pack, |ast| {
            let c = ast.conversion_counts();
            // Roots: script init, cinit, iinit. Closures: `a` and `b` both convert m1.
            assert_eq!(c.roots, 3, "roots: {:?}", ast.bodies());
            assert_eq!(c.closures, 2, "two real closure conversions of m1");
            // Each printed m1 occurrence resolves to itself on the call stack: a reference, not
            // a conversion; m2 has no body and prints an empty block: also not a conversion.
            assert_eq!(c.recursive_references, 2);
            assert_eq!(c.no_body, 1);
            assert_eq!(c.conversions(), c.roots + c.closures, "references and no-body occurrences are not conversions");
            // The closure records match the closure conversions, one occurrence per store.
            let records: Vec<(usize, usize)> = ast.closures().iter().map(|r| (r.root, r.method)).collect();
            assert_eq!(records, vec![(m[0], m[1]), (m[0], m[1])]);
            // The no-body and recursive occurrences produced no records.
            assert_eq!(ast.closures().len(), c.closures);
        });
    });
}

#[test]
fn closure_records_carry_their_new_function_node() {
    let (abc, m) = counts_abc();
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        let pack = script::packs(&ctx, 0).into_iter().next().expect("the class pack");
        script::inspect_pack(&ctx, &pack, |ast| {
            let records = ast.closures();
            assert_eq!(records.len(), 2);
            let (a, b) = (&records[0], &records[1]);
            assert_ne!(a.id, b.id, "occurrences are identified by id");
            for r in records {
                let node = r.node.as_ref().expect("the triggering NewFunction item is attached");
                let n = node.borrow();
                let K::NewFunction { method, .. } = &n.k else { panic!("the node is a K::NewFunction") };
                assert_eq!(*method, r.method, "the node names the converted method");
            }
            // Two occurrences of one method from two different sites: distinct nodes, and the
            // node identity must not be read as the occurrence identity.
            assert!(!item::same(a.node.as_ref().unwrap(), b.node.as_ref().unwrap()));
            assert_eq!(a.parent, None);
            assert_eq!(a.root, m[0]);
        });
    });
}

/// A script whose initializer assigns two package slots, and a class whose instance initializer
/// moves a slot value into the class body.
fn initializer_evidence_abc() -> (Abc, Vec<usize>) {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let script_init = add_method(&mut abc);
    let cinit = empty_body(&mut abc);
    let iinit = add_method(&mut abc);
    let closure = empty_body(&mut abc);
    assemble(&mut abc, script_init, "getlocal0
pushscope
getglobalscope
newfunction 3
setslot 0
getglobalscope
newfunction 3
setslot 1
returnvoid");
    assemble(&mut abc, iinit, &format!("getlocal0
pushscope
{}
returnvoid", store(closure, "p")));
    let pkg_ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "pkg");
    let pkg_int_ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE_INTERNAL, "pkgint");
    let pslot = pool::qname(&mut abc, pkg_ns, "pslot");
    let islot = pool::qname(&mut abc, pkg_int_ns, "islot");
    let ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let class_name = pool::qname(&mut abc, ns, "Test");
    let p = pool::qname(&mut abc, ns, "p");
    let inst = Instance {
        name: class_name,
        super_name: 0,
        flags: lumen::abc::instance_flags::SEALED,
        protected_ns: 0,
        interfaces: vec![],
        iinit,
        traits: vec![Trait { name: p, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] }],
    };
    abc.instances.push(inst);
    abc.classes.push(Class { cinit, traits: vec![] });
    abc.scripts.push(Script {
        init: script_init,
        traits: vec![
            Trait { name: pslot, attrs: 0, data: TraitData::Slot { slot_id: 0, type_name: 0, value: None }, metadata: vec![] },
            Trait { name: islot, attrs: 0, data: TraitData::Slot { slot_id: 1, type_name: 0, value: None }, metadata: vec![] },
            Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] },
        ],
    });
    (abc, vec![script_init, cinit, iinit, closure])
}

#[test]
fn declaration_initializers_carry_owner_ordinal_extraction_command_and_offset() {
    let (abc, m) = initializer_evidence_abc();
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        // The script initializer converts in the trailing pack with no traits; the class pack
        // carries the instance slot's moved value.
        let packs = script::packs(&ctx, 0);
        let trailing = packs.iter().find(|p| p.traits.is_empty()).expect("the trailing script pack");
        let class_pack = packs.iter().find(|p| p.traits.contains(&2)).expect("the class pack");

        let trailing_decls: Vec<(Owner, usize, bool, usize)> = script::inspect_pack(&ctx, trailing, |ast| {
            ast.declaration_initializers().map(|d| (d.owner.clone(), d.extraction, d.command.is_some(), d.method)).collect()
        });
        assert_eq!(
            trailing_decls,
            vec![
                (Owner::Trait(TraitOwner { script: 0, class: -1, ordinal: 0, is_static: false }), 0, true, m[0]),
                (Owner::Trait(TraitOwner { script: 0, class: -1, ordinal: 1, is_static: false }), 1, true, m[0]),
            ],
            "both package slots, in extraction order, with exact script-trait ordinals"
        );
        // The original command is the setslot item, and its offset is real instruction evidence.
        script::inspect_pack(&ctx, trailing, |ast| {
            for d in ast.declaration_initializers() {
                let cmd = d.command.expect("a setslot extraction keeps its command");
                assert!(matches!(cmd.borrow().k, K::SetSlot { .. }));
                assert!(d.original_offset.is_some(), "the command carries its instruction index");
                assert!(item::is::new_function(d.value), "the moved value is the closure");
            }
        });

        let class_decls: Vec<(Owner, usize)> = script::inspect_pack(&ctx, class_pack, |ast| {
            ast.declaration_initializers().map(|d| (d.owner.clone(), d.method)).collect()
        });
        assert_eq!(
            class_decls,
            vec![(Owner::Trait(TraitOwner { script: 0, class: 0, ordinal: 0, is_static: false }), m[2])],
            "the instance slot's moved value names its exact instance-trait owner"
        );
    });
}

/// Script 1 exists so script 0's pack has a method with a body that it never visits, and the
/// bodyless method has no body at all.
fn absence_abc() -> (Abc, usize, usize) {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let script_init = empty_body(&mut abc);
    let unvisited = empty_body(&mut abc);
    let bodyless = add_bodyless_method(&mut abc);
    let cinit = empty_body(&mut abc);
    let iinit = empty_body(&mut abc);
    let other_init = empty_body(&mut abc);
    let ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let class_name = pool::qname(&mut abc, ns, "Test");
    let other_name = pool::qname(&mut abc, ns, "Other");
    let inst = Instance { name: class_name, super_name: 0, flags: lumen::abc::instance_flags::SEALED, protected_ns: 0, interfaces: vec![], iinit, traits: vec![] };
    abc.instances.push(inst);
    abc.classes.push(Class { cinit, traits: vec![] });
    let other_iinit = empty_body(&mut abc);
    let other_cinit = empty_body(&mut abc);
    let other = Instance { name: other_name, super_name: 0, flags: lumen::abc::instance_flags::SEALED, protected_ns: 0, interfaces: vec![], iinit: other_iinit, traits: vec![] };
    abc.instances.push(other);
    abc.classes.push(Class { cinit: other_cinit, traits: vec![] });
    abc.scripts.push(Script { init: script_init, traits: vec![Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] }] });
    abc.scripts.push(Script { init: other_init, traits: vec![Trait { name: other_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 1 }, metadata: vec![] }] });
    (abc, unvisited, bodyless)
}

#[test]
fn absence_trustworthy_propagates_and_coverage_classifies() {
    let (abc, unvisited, bodyless) = absence_abc();
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        let pack = script::packs(&ctx, 0).into_iter().next().expect("the class pack");

        // Old entry: absence is not trustworthy.
        script::inspect_pack(&ctx, &pack, |ast| {
            assert!(!ast.absence_trustworthy());
            assert_eq!(inspection::coverage(&abc, &ast, 0), Coverage::Converted, "the script initializer converted");
            assert_eq!(inspection::coverage(&abc, &ast, unvisited), Coverage::Unresolved, "old entries do not claim absence");
            assert_eq!(inspection::coverage(&abc, &ast, bodyless), Coverage::Unresolved, "the parser also fills unparsed entries with None, so without trust this is unresolved");
        });

        // Driver passes the coverage decision in.
        script::inspect_pack_with(&ctx, &pack, true, |ast| {
            assert!(ast.absence_trustworthy());
            assert_eq!(inspection::coverage(&abc, &ast, unvisited), Coverage::NotVisited);
            assert_eq!(inspection::coverage(&abc, &ast, bodyless), Coverage::NoBody);
            // An index beyond the method table is out of range, never NoBody.
            assert_eq!(inspection::coverage(&abc, &ast, abc.methods.len() + 5), Coverage::OutOfRange);
            // A method that only exists as a closure occurrence here is covered by its records.
            let closure_only = ast.closures().first().map(|c| c.method);
            assert!(closure_only.is_none() || closure_only.is_some_and(|me| {
                assert_eq!(inspection::coverage(&abc, &ast, me), Coverage::Converted);
                true
            }));
        });
    });
}

#[test]
fn timeout_errors_are_recognizable_and_counts_stay_dry_pass_scoped() {
    assert!(method::is_timeout_error("\u{0}timeout123"));
    assert!(!method::is_timeout_error("method has no body"));

    let (abc, _) = counts_abc();
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        let pack = script::packs(&ctx, 0).into_iter().next().expect("the class pack");
        let plain = script::pack_source(&ctx, &pack);
        let ((counts, _), text) = script::pack_source_with_ast_with(&ctx, &pack, false, |ast| {
            std::ops::ControlFlow::Continue((ast.conversion_counts(), ()))
        });
        // The counts cover the observed dry pass only: the final rendering converts each closure
        // once more outside any observation, which the driver annotates as its residual.
        assert_eq!(counts.roots, 3);
        assert_eq!(counts.closures, 2);
        assert_eq!(text.as_deref(), Some(plain.as_str()), "rendering is unchanged");
    });
}

/// A method whose body is malformed (`export_inspection.rs`'s `BROKEN_BODY`: an instruction whose
/// operand runs past the end of the code): its conversion fails, so the instance and any closure
/// occurrence of it have no AST.
fn failing_abc() -> (Abc, usize) {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let script_init = add_method(&mut abc);
    let failing = add_method(&mut abc);
    assemble(&mut abc, script_init, &format!("getlocal0\npushscope\n{}\nreturnvoid", store(failing, "f")));
    let bi = abc.body_of[failing].expect("the body exists");
    abc.bodies[bi].code = vec![0xD0, 0x40, 0xE7, 0x07, 0x48];
    let cinit = empty_body(&mut abc);
    let iinit = empty_body(&mut abc);
    let ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let class_name = pool::qname(&mut abc, ns, "Test");
    let run = pool::qname(&mut abc, ns, "run");
    let inst = Instance { name: class_name, super_name: 0, flags: lumen::abc::instance_flags::SEALED, protected_ns: 0, interfaces: vec![], iinit, traits: vec![] };
    abc.instances.push(inst);
    abc.classes.push(Class { cinit, traits: vec![Trait { name: run, attrs: 0, data: TraitData::Method { disp_id: 0, method: failing }, metadata: vec![] }] });
    abc.scripts.push(Script { init: script_init, traits: vec![Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] }] });
    (abc, failing)
}

#[test]
fn failed_conversions_are_failed_instances_failed_closures_and_diagnostics() {
    let (abc, failing) = failing_abc();
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        let pack = script::packs(&ctx, 0).into_iter().next().expect("the class pack");
        script::inspect_pack(&ctx, &pack, |ast| {
            // The root conversion of the failing method was entered (and counted), but has no AST.
            let c = ast.conversion_counts();
            assert_eq!(c.roots, 4, "script init, cinit, iinit and the failing method: {:?}", ast.bodies());
            assert_eq!(c.closures, 1, "the closure conversion was entered too");
            let (b, state) = ast.body_states().find(|(b, _)| b.method == failing).expect("the failing root instance");
            assert_eq!(state, inspection::BodyState::Failed { timeout: false }, "no AST for the failed instance");
            assert!(b.result.as_ref().unwrap().is_err());
            // The closure occurrence of the same method failed on its own, as its own record.
            let records: Vec<_> = ast.closure_states().map(|(r, s)| (r.method, r.root, s)).collect();
            assert_eq!(records, vec![(failing, m0_of(&abc), inspection::ClosureState::Failed { timeout: false })]);
            // Coverage sees the method as failed, not absent, and the diagnostics list both
            // failed conversions (the root instance and the closure occurrence).
            assert_eq!(inspection::coverage(&abc, &ast, failing), Coverage::Failed);
            let diags = ast.diagnostics();
            let failures: Vec<&inspection::InspectionDiagnostic> = diags.iter().filter(|d| matches!(d.kind, inspection::DiagnosticKind::ConversionFailed { timeout: false })).collect();
            assert_eq!(failures.len(), 2, "the root instance and the closure occurrence: {diags:?}");
            assert!(diags.iter().all(|d| d.method == failing), "no other method produced a finding: {diags:?}");
        });
    });
}

/// A pack whose only failure is a closure conversion (every root converted cleanly) must still
/// report degraded AST coverage: the driver's coverage synthesis reads root bodies, degradation
/// events and printing panics, and the closure records are the fourth evidence source.
fn closure_only_failure_abc() -> (Abc, usize, usize) {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let script_init = add_method(&mut abc);
    let failing = add_method(&mut abc);
    assemble(&mut abc, script_init, &format!("getlocal0\npushscope\n{}\nreturnvoid", store(failing, "f")));
    // Corrupt only the closure's body, not any root's: every root conversion succeeds.
    let bi = abc.body_of[failing].expect("the body exists");
    abc.bodies[bi].code = vec![0xD0, 0x40, 0xE7, 0x07, 0x48];
    let cinit = empty_body(&mut abc);
    let iinit = empty_body(&mut abc);
    let ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let class_name = pool::qname(&mut abc, ns, "Test");
    let inst = Instance { name: class_name, super_name: 0, flags: lumen::abc::instance_flags::SEALED, protected_ns: 0, interfaces: vec![], iinit, traits: vec![] };
    abc.instances.push(inst);
    abc.classes.push(Class { cinit, traits: vec![] });
    abc.scripts.push(Script { init: script_init, traits: vec![Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] }] });
    (abc, script_init, failing)
}

#[test]
fn closure_failure_degrades_the_packs_ast_coverage() {
    let (abc, script_init, failing) = closure_only_failure_abc();
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        let pack = script::packs(&ctx, 0).into_iter().next().expect("the class pack");
        script::inspect_pack(&ctx, &pack, |ast| {
            // Every root conversion succeeded — the failure is closure-only.
            assert!(ast.bodies().iter().all(|b| b.result.as_ref().is_some_and(|r| r.is_ok())), "all roots converted: {:?}", ast.bodies());
            assert_eq!(ast.conversion_counts().roots, 3, "script init, cinit, iinit");
            assert!(ast.closures().iter().any(|c| c.method == failing && c.result.is_err()), "the fixture has its failing closure");
            // The driver-level synthesis (tested through `Exporter::inspect_as3` in the
            // contract suite) folds this closure record into the pack's `Partial`; here we pin
            // the evidence itself: the closure state is Failed while the events are empty, so
            // any coverage synthesis that ignores closures would wrongly report Complete.
            let states: Vec<_> = ast.closure_states().map(|(_, s)| s).collect();
            assert_eq!(states, vec![inspection::ClosureState::Failed { timeout: false }]);
            assert!(ast.events().is_empty() && ast.print_panics().is_empty(), "no other degradation channel fired");
            // The script initializer's root is clean, and coverage marks the failing method
            // attempted-but-failed through its closure record alone.
            assert!(ast.body_states().all(|(_, s)| s == inspection::BodyState::Ok));
            assert_eq!(inspection::coverage(&abc, &ast, failing), Coverage::Failed);
            assert_eq!(inspection::coverage(&abc, &ast, script_init), Coverage::Converted);
            let diags = ast.diagnostics();
            assert!(diags.contains(&inspection::InspectionDiagnostic { kind: inspection::DiagnosticKind::ConversionFailed { timeout: false }, method: failing }), "{diags:?}");
            assert!(diags.iter().all(|d| d.method == failing), "the closure failure is the only finding: {diags:?}");
        });
    });
}

/// A method index the body section never answered for: `body_of` is shorter than the method
/// table (a truncated body section), which is unresolved absence — distinct from an explicit
/// `None` entry (a bodyless method), which is a legitimate NoBody.
#[test]
fn missing_body_index_is_unresolved_while_explicit_none_is_no_body() {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let init = empty_body(&mut abc);
    let bodyless = add_bodyless_method(&mut abc);
    // The iinit and cinit last, so `unindexed` can be re-created after them: its body_of entry
    // is appended and removed at the end, leaving the index genuinely shorter than the method
    // table while the script itself stays well-formed.
    let iinit = empty_body(&mut abc);
    let cinit = empty_body(&mut abc);
    let unindexed = add_method(&mut abc);
    // The body section never reached `unindexed`: drop its entry.
    assert_eq!(abc.body_of.pop(), Some(Some(abc.bodies.len() - 1)), "the popped entry is `unindexed`'s");
    assert_eq!(abc.body_of.len(), unindexed, "the index is shorter than the method table");
    let ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let class_name = pool::qname(&mut abc, ns, "Test");
    let inst = Instance { name: class_name, super_name: 0, flags: lumen::abc::instance_flags::SEALED, protected_ns: 0, interfaces: vec![], iinit, traits: vec![] };
    abc.instances.push(inst);
    abc.classes.push(Class { cinit, traits: vec![] });
    abc.scripts.push(Script { init, traits: vec![Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] }] });
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        let pack = script::packs(&ctx, 0).into_iter().next().expect("the class pack");
        script::inspect_pack_with(&ctx, &pack, true, |ast| {
            assert_eq!(inspection::coverage(&abc, &ast, bodyless), Coverage::NoBody, "an explicit None entry is a legitimate absence");
            assert_eq!(inspection::coverage(&abc, &ast, unindexed), Coverage::Unresolved, "a missing index is unresolved, never NotVisited");
        });
    });
}

/// m0 stores m1, whose body stores m2: a nested closure chain. Every conversion succeeds, so
/// each occurrence's record resolves to its parent and the occurrence states are all `Ok` —
/// including after the pass's own bookkeeping saw both occurrences open at once.
#[test]
fn nested_closures_recover_cleanly_and_parents_resolve() {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let m0 = add_method(&mut abc);
    let m1 = add_method(&mut abc);
    let m2 = add_method(&mut abc);
    assemble(&mut abc, m0, &format!("getlocal0\npushscope\n{}\nreturnvoid", store(m1, "a")));
    assemble(&mut abc, m1, &format!("getlocal0\npushscope\n{}\nreturnvoid", store(m2, "b")));
    assemble(&mut abc, m2, "getlocal0\npushscope\nreturnvoid");
    let cinit = empty_body(&mut abc);
    let iinit = empty_body(&mut abc);
    let ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let class_name = pool::qname(&mut abc, ns, "Test");
    let inst = Instance { name: class_name, super_name: 0, flags: lumen::abc::instance_flags::SEALED, protected_ns: 0, interfaces: vec![], iinit, traits: vec![] };
    abc.instances.push(inst);
    abc.classes.push(Class { cinit, traits: vec![] });
    abc.scripts.push(Script { init: m0, traits: vec![Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] }] });
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        let pack = script::packs(&ctx, 0).into_iter().next().expect("the class pack");
        script::inspect_pack(&ctx, &pack, |ast| {
            let c = ast.conversion_counts();
            assert_eq!(c.roots, 3, "script init, cinit, iinit");
            assert_eq!(c.closures, 2, "m1 and m2 converted once each");
            assert!(ast.events().is_empty() && ast.print_panics().is_empty(), "a clean chain fires no degradation");
            // Postorder: the nested m2 finishes first, and its parent is m1's occurrence.
            let records: Vec<(usize, usize, Option<usize>)> = ast.closures().iter().map(|r| (r.method, r.root, r.parent)).collect();
            let (outer_id, inner_parent) = match &records[..] {
                [(m2m, _, Some(parent)), (m1m, root, None)] if *m2m == m2 && *m1m == m1 && *root == m0 => (ast.closures()[1].id, *parent),
                other => panic!("expected the nested chain postorder, got {other:?}"),
            };
            assert_eq!(inner_parent, outer_id, "the nested occurrence names its containing closure");
            assert!(ast.closure_states().all(|(_, s)| s == inspection::ClosureState::Ok), "every occurrence converted and printed cleanly");
            for rec in ast.closures() {
                assert!(rec.events.is_empty() && rec.print_panics.is_empty(), "a clean occurrence carries no per-occurrence evidence");
            }
            // Root conversions all succeeded and coverage covers every method through either view.
            assert!(ast.body_states().all(|(_, s)| s == inspection::BodyState::Ok));
            for m in [m0, m1, m2] {
                assert_eq!(inspection::coverage(&abc, &ast, m), Coverage::Converted, "method {m} is covered by its root or closure record");
            }
            assert!(ast.diagnostics().is_empty(), "{:?}", ast.diagnostics());
        });
    });
}

fn m0_of(abc: &Abc) -> usize {
    abc.scripts[0].init
}

/// A body whose operand is truncated: `pushint` whose u30 runs past the end of the code.
/// Disassembly fills the tail with nops and the conversion succeeds, but the pass records
/// the damage, so the method's state is degraded (`DecoderRecovered`) and the pack's AST
/// coverage is `Partial` — not silently treated as a complete AST.
#[test]
fn truncated_operand_degrades_the_packs_ast_coverage() {
    let (mut abc, failing) = failing_abc();
    // Replace the failing body with a truncated-operand one: decode fails, no conversion error.
    let bi = abc.body_of[failing].expect("the body exists");
    abc.bodies[bi].code = vec![0xD0, 0x30, 0x2D, 0x80];
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        let pack = script::packs(&ctx, 0).into_iter().next().expect("the class pack");
        script::inspect_pack(&ctx, &pack, |ast| {
            let (b, state) = ast.body_states().find(|(b, _)| b.method == failing).expect("the truncated root instance");
            assert!(b.result.as_ref().is_some_and(|r| r.is_ok()), "a truncated operand converts, it does not fail");
            assert_eq!(state, inspection::BodyState::DecoderRecovered, "the body is degraded, not clean");
            let events: Vec<_> = ast.events().iter().filter(|e| matches!(e, inspection::PassEvent::DamagedBytecode { .. })).collect();
            assert!(!events.is_empty(), "the damage is recorded as evidence: {:?}", ast.events());
            assert_eq!(ast.diagnostics().iter().filter(|d| d.method == failing).count(), 2, "the root instance and the closure occurrence both degraded: {:?}", ast.diagnostics());
        });
    });
}

/// A body with a branch whose target lies outside the code: `fix_jumps` drops the branch
/// (the legacy normalization) and the conversion succeeds, but the pass records the drop,
/// so the pack's AST coverage degrades instead of reading complete.
#[test]
fn out_of_range_branch_target_degrades_the_packs_ast_coverage() {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let script_init = add_method(&mut abc);
    let damaged = add_method(&mut abc);
    assemble(&mut abc, script_init, &format!("getlocal0\npushscope\n{}\nreturnvoid", store(damaged, "d")));
    // getlocal0; pushscope; iftrue +100 (lands past the end); returnvoid.
    let bi = abc.body_of[damaged].expect("the body exists");
    abc.bodies[bi].code = vec![0xD0, 0x30, 0x11, 0x64, 0x00, 0x00, 0x47];
    let cinit = empty_body(&mut abc);
    let iinit = empty_body(&mut abc);
    let ns = pool::ns(&mut abc, lumen::abc::ns_kind::PACKAGE, "");
    let class_name = pool::qname(&mut abc, ns, "Test");
    let run = pool::qname(&mut abc, ns, "run");
    let inst = Instance { name: class_name, super_name: 0, flags: lumen::abc::instance_flags::SEALED, protected_ns: 0, interfaces: vec![], iinit, traits: vec![] };
    abc.instances.push(inst);
    abc.classes.push(Class { cinit, traits: vec![Trait { name: run, attrs: 0, data: TraitData::Method { disp_id: 0, method: damaged }, metadata: vec![] }] });
    abc.scripts.push(Script { init: script_init, traits: vec![Trait { name: class_name, attrs: 0, data: TraitData::Class { slot_id: 0, class: 0 }, metadata: vec![] }] });
    with_big_stack(|| {
        let ctx = Ctx::new(&abc, Config::default());
        let pack = script::packs(&ctx, 0).into_iter().next().expect("the class pack");
        script::inspect_pack(&ctx, &pack, |ast| {
            let (b, state) = ast.body_states().find(|(b, _)| b.method == damaged).expect("the damaged root instance");
            assert!(b.result.as_ref().is_some_and(|r| r.is_ok()), "a dropped out-of-range branch converts");
            assert_eq!(state, inspection::BodyState::DecoderRecovered, "the dropped branch degrades the body");
            let dropped: Vec<_> = ast.events().iter().filter(|e| matches!(e, inspection::PassEvent::DamagedBytecode { .. })).collect();
            assert!(!dropped.is_empty(), "the drop is recorded as evidence: {:?}", ast.events());
            // The clean script initializer stays Ok; only the damaged method degraded.
            assert!(ast.body_states().filter(|(b, _)| b.method != damaged).all(|(_, s)| s == inspection::BodyState::Ok));
        });
    });
}

/// The closure-only failure through the public driver path: an `Exporter::inspect_as3` run over
/// a SWF whose only damage is the failing closure body must report the pack `Partial` while the
/// evidence itself stays as the unit tests above pin it. The report's diagnostics come from the
/// driver's own synthesis over `PackAst`.
#[test]
fn exporter_inspect_reports_partial_for_a_closure_only_failure() {
    let (abc, _init, failing) = closure_only_failure_abc();
    // One DoABC2 tag over the ABC, the shape the inventory parses.
    let mut body = Vec::new();
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(b"abc0");
    body.push(0);
    body.extend_from_slice(&abc.to_bytes());
    let swf = Swf::new(10, Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 }, 24.0, 1, vec![Tag::new(lumen::tags::code::DO_ABC2, body), Tag::new(lumen::tags::code::END, vec![])]);
    let report = Exporter::new(&swf).inspect_as3(|_| Selection::All, |_view: lumen::export::inspection::PackView<'_>, _ast| ());
    // Every pack ran and carries a payload; the AST coverage degraded to Partial because the
    // closure conversion failed even though every root conversion succeeded.
    assert!(!report.packs.is_empty(), "the ABC has packs");
    assert!(report.packs.iter().all(|p| p.status == PackStatus::Done), "{:?}", report.packs.iter().map(|p| p.status).collect::<Vec<_>>());
    assert_eq!(report.ast_coverage, lumen::export::inspection::Coverage::Partial, "a failed closure degrades the pack's AST coverage");
    assert_eq!(report.inventory_coverage, lumen::export::inspection::Coverage::Complete);
    // The driver's diagnostics include the failing conversion (synthesized over
    // `PackAst::diagnostics` into `ConversionFailed` with the method named in the text).
    let conversion_failures: Vec<&str> = report
        .diagnostics
        .iter()
        .filter(|d| matches!(d.kind, lumen::export::inspection::DiagnosticKind::ConversionFailed))
        .map(|d| d.message.as_str())
        .collect();
    assert!(conversion_failures.iter().any(|m| m.contains(&format!("method {failing}"))), "the failing closure's method is named: {conversion_failures:?}");
}
