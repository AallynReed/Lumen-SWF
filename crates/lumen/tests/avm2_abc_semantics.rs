use lumen::abc::decomp::{entry_source, index_for, SwfContext};
use lumen::abc::pcode::method_pcode;
use lumen::abc::pool::{ns, qname, qname_of, str_id};
use lumen::abc::scripts::entries;
use lumen::abc::{method_flags, ns_kind, Abc, Exception, MethodBody, MethodInfo, Multiname, Script, Trait, TraitData, ValueKind};

fn method(param_count: usize) -> MethodInfo {
    MethodInfo {
        param_types: vec![0; param_count],
        return_type: 0,
        name: 0,
        flags: 0,
        optional: vec![],
        param_names: vec![],
    }
}

fn body(method: usize, code: Vec<u8>) -> MethodBody {
    MethodBody {
        method,
        max_stack: 2,
        max_regs: 8,
        init_scope_depth: 1,
        max_scope_depth: 2,
        code,
        exceptions: vec![],
        traits: vec![],
    }
}

fn push_body(abc: &mut Abc, m: usize, code: Vec<u8>) {
    abc.body_of.resize(abc.methods.len(), None);
    let bi = abc.bodies.len();
    abc.bodies.push(body(m, code));
    abc.body_of[m] = Some(bi);
}


#[test]
fn body_trait_method_out_of_range_notes() {
    let mut abc = Abc::empty();
    abc.methods.push(method(0));
    let trait_name = qname_of(&mut abc, "helper", ns_kind::PACKAGE, "");
    let mut b = body(0, vec![0x47]);
    b.traits.push(Trait {
        name: trait_name,
        attrs: 0,
        data: TraitData::Function {
            slot_id: 1,
            method: 0,
        },
        metadata: vec![],
    });
    b.traits.push(Trait {
        name: trait_name,
        attrs: 0,
        data: TraitData::Function {
            slot_id: 2,
            method: 1,
        },
        metadata: vec![],
    });
    b.traits.push(Trait {
        name: trait_name,
        attrs: 0,
        data: TraitData::Method {
            disp_id: 3,
            method: 4,
        },
        metadata: vec![],
    });
    abc.bodies.push(b);
    abc.body_of.push(Some(0));

    let bytes = abc.to_bytes();
    let parsed = Abc::parse(&bytes).expect("parse succeeds despite bad body trait method ref");
    assert_eq!(parsed.bodies[0].traits.len(), 3);
    assert_eq!(parsed.bodies[0].traits[1].method(), Some(1));
    assert_eq!(parsed.bodies[0].traits[2].method(), Some(4));
    assert_eq!(parsed.to_bytes(), bytes);

    let (with_notes, notes) = Abc::parse_with_notes(&bytes);
    assert!(with_notes.is_ok());
    assert_eq!(notes.trait_method_out_of_range, vec![(0, 1, 1), (0, 2, 4)]);
    assert!(notes.failed.is_none());

    let mut valid = parsed.clone();
    valid.bodies[0].traits[1].data = TraitData::Function {
        slot_id: 2,
        method: 0,
    };
    valid.bodies[0].traits[2].data = TraitData::Method {
        disp_id: 3,
        method: 0,
    };
    let (_, valid_notes) = Abc::parse_with_notes(&valid.to_bytes());
    assert!(valid_notes.trait_method_out_of_range.is_empty());
}

#[test]
fn optional_count_boundary_notes() {
    let mut abc = Abc::empty();
    let s1 = str_id(&mut abc, "one");
    let s2 = str_id(&mut abc, "two");

    let mut m = method(1);
    m.flags = method_flags::HAS_OPTIONAL;
    m.optional = vec![
        ValueKind { index: s1, kind: 1 },
        ValueKind { index: s2, kind: 1 },
    ];
    abc.methods.push(m.clone());
    push_body(&mut abc, 0, vec![0x47]);

    let bytes = abc.to_bytes();
    let parsed = Abc::parse(&bytes).expect("parser keeps optional tail longer than param_count");
    assert_eq!(parsed.methods[0].optional, m.optional);
    assert_eq!(parsed.to_bytes(), bytes);
    let (with_notes, notes) = Abc::parse_with_notes(&bytes);
    assert!(with_notes.is_ok());
    assert_eq!(notes.optional_count_out_of_range, vec![(0, 2, 1)]);
    assert!(notes.failed.is_none());

    let mut zero_optional = method(3);
    zero_optional.flags = method_flags::HAS_OPTIONAL;
    zero_optional.optional = vec![];
    abc.methods[0] = zero_optional;
    let bytes = abc.to_bytes();
    let parsed = Abc::parse(&bytes).expect("HAS_OPTIONAL with option_count 0 still parses");
    assert_eq!(
        parsed.methods[0].flags & method_flags::HAS_OPTIONAL,
        method_flags::HAS_OPTIONAL
    );
    assert!(parsed.methods[0].optional.is_empty());
    assert_eq!(parsed.to_bytes(), bytes);
    let (_, notes) = Abc::parse_with_notes(&bytes);
    assert_eq!(notes.optional_count_out_of_range, vec![(0, 0, 3)]);

    let mut good = method(3);
    good.flags = method_flags::HAS_OPTIONAL;
    good.optional = vec![
        ValueKind { index: s1, kind: 1 },
        ValueKind { index: s2, kind: 1 },
    ];
    abc.methods[0] = good;
    let bytes = abc.to_bytes();
    assert!(Abc::parse(&bytes).is_ok());
    let (_, notes) = Abc::parse_with_notes(&bytes);
    assert!(notes.optional_count_out_of_range.is_empty());
}

fn function_abc(param_count: usize, defaults: &[&str]) -> Abc {
    let mut abc = Abc::empty();
    abc.methods.push(method(0));
    push_body(&mut abc, 0, vec![0x47]);

    let f = 1;
    let mut mi = method(param_count);
    if !defaults.is_empty() {
        mi.flags = method_flags::HAS_OPTIONAL;
        for d in defaults {
            let index = str_id(&mut abc, d);
            mi.optional.push(ValueKind { index, kind: 1 });
        }
    }
    abc.methods.push(mi);
    push_body(&mut abc, f, vec![0x47]);

    let fname = qname_of(&mut abc, "f", ns_kind::PACKAGE, "");
    abc.scripts.push(Script {
        init: 0,
        traits: vec![Trait {
            name: fname,
            attrs: 0,
            data: TraitData::Function {
                slot_id: 1,
                method: f,
            },
            metadata: vec![],
        }],
    });
    abc
}

#[test]
fn excess_optional_does_not_underflow_param_rendering() {
    // AVM2 §4.5.1 p25 says option_count must not exceed param_count, but malformed ABCs can carry more.
    // JPEXS MethodInfo.getParamStr uses signed Java int arithmetic:
    //   if (i >= param_types.length - optional.length) -> optional[i - (n - optional.length)].
    // For n = 2 and optional = ["one", "two", "three"], i = 0, 1 select optional[1], optional[2].
    let abc = function_abc(2, &["one", "two", "three"]);
    let index = index_for(&[&abc]);
    let entry = entries(&abc)
        .into_iter()
        .find(|e| e.name == "f")
        .expect("public function entry");
    let source = entry_source(&index, &abc, &entry, &SwfContext::default());
    assert!(!source.contains("Decompilation error"), "{source}");
    assert!(
        source.contains("param1:* = \"two\", param2:* = \"three\")"),
        "unexpected source:\n{source}"
    );

    // When optional.len() <= n, non-optional leading parameters never get defaults.
    let abc = function_abc(5, &["one", "two"]);
    let index = index_for(&[&abc]);
    let entry = entries(&abc).into_iter().find(|e| e.name == "f").unwrap();
    let source = entry_source(&index, &abc, &entry, &SwfContext::default());
    assert!(
        source.contains("param1:*, param2:*, param3:*, param4:* = \"one\", param5:* = \"two\")"),
        "unexpected source:\n{source}"
    );

    let abc = function_abc(3, &["one", "two"]);
    let index = index_for(&[&abc]);
    let entry = entries(&abc)
        .into_iter()
        .find(|e| e.name == "f")
        .expect("public function entry");
    let source = entry_source(&index, &abc, &entry, &SwfContext::default());
    assert!(!source.contains("Decompilation error"), "{source}");
    assert!(
        source.contains("param1:*, param2:* = \"one\", param3:* = \"two\""),
        "unexpected source:\n{source}"
    );
}

#[test]
fn exception_type_and_var_multinames_roundtrip() {
    let mut abc = Abc::empty();
    abc.minor = 16;
    abc.major = 46;
    let pkg = ns(&mut abc, ns_kind::PACKAGE, "pkg");
    // Add distinct padding multinames first so type_mn and var_mn exceed strings.len(),
    // while their local-name string indexes stay small and distinct from the multiname indexes.
    let pad_name = str_id(&mut abc, "padding");
    for _ in 0..12 {
        abc.constants.multinames.push(Multiname::QName {
            attr: false,
            ns: pkg,
            name: pad_name,
        });
    }
    let type_mn = qname_of(&mut abc, "Error", ns_kind::PACKAGE, "");
    let var_mn = qname(&mut abc, pkg, "errorVar");
    assert!(
        type_mn > abc.constants.strings.len(),
        "type_mn={type_mn}, strings={}",
        abc.constants.strings.len()
    );
    assert!(
        var_mn > abc.constants.strings.len(),
        "var_mn={var_mn}, strings={}",
        abc.constants.strings.len()
    );

    abc.methods.push(method(0));
    let mut b = body(0, vec![0x47]);
    b.exceptions.push(Exception {
        start: 0,
        end: 1,
        target: 0,
        type_name: type_mn,
        var_name: var_mn,
    });
    abc.bodies.push(b);
    abc.body_of.push(Some(0));

    let bytes = abc.to_bytes();
    let parsed = Abc::parse(&bytes).expect("46.16 parse");
    assert_eq!(parsed.bodies[0].exceptions[0].type_name, type_mn);
    assert_eq!(parsed.bodies[0].exceptions[0].var_name, var_mn);
    assert_eq!(parsed.to_bytes(), bytes);

    let text = method_pcode(&parsed, 0);
    assert!(text.contains("type QName(PackageNamespace(\"\"),\"Error\") name QName(PackageNamespace(\"pkg\"),\"errorVar\")"), "unexpected pcode:\n{text}");

    let mut old = parsed.clone();
    old.minor = 15;
    let old_bytes = old.to_bytes();
    let old_parsed = Abc::parse(&old_bytes).expect("46.15 parse");
    assert_eq!(old_parsed.bodies[0].exceptions[0].type_name, type_mn);
    assert_eq!(old_parsed.bodies[0].exceptions[0].var_name, 0);
    assert_eq!(old_parsed.to_bytes(), old_bytes);
}
