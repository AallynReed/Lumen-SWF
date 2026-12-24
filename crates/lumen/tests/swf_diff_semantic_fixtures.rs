//! End-to-end symmetric SWF comparison fixtures covering semantic edge cases:
//!
//! - Group A: implicit `this.` receiver & scope boundaries (AS3 closures, nested closures,
//!   `with` blocks, shadowed parameters, AS2 frame scripts, AS2 clip events, plus the
//!   unshadowed AS3 instance-method symmetry guard).
//! - Group B: `DoABC`/`DoABC2` container execution order & `ShowFrame` placement (named and
//!   unnamed swaps, moving past the last `ShowFrame`, moving across frames, plus same-frame
//!   unrelated insertion, front insertion, and constant-pool reorder symmetry guards).
//! - Group C: unknown SWF tag codes on the root timeline and inside `DefineSprite` timelines
//!   (add, remove, modify, duplicate codes, empty payload, plus identical-tag symmetry guard).

#[path = "support/swf_diff.rs"]
mod support;

use lumen::abc::{
    ns_kind, pool, Abc, Class, Instance, MethodBody, MethodInfo, Script, Trait, TraitData,
};
use lumen::action::compile::{compile, Target};
use lumen::diff::{
    diff_swfs, write_unified, AbcMetaChange, AssetChange, CodeViewKind, DiffKind, DiffLine,
    DiffOptions, DiffReport, RenderOptions, ScriptChange, ScriptMode, SemanticVerdict, UnitDiff,
};
use lumen::export::Kind;
use lumen::tags::code;
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf, Tag};

fn raw_swf(tags: Vec<Tag>) -> Swf {
    let mut all = tags;
    all.push(Tag::new(code::END, vec![]));
    let frame_count = all
        .iter()
        .filter(|t| t.code == code::SHOW_FRAME)
        .count()
        .max(1) as u16;
    let bytes = Swf::new(
        10,
        Rect {
            x_min: 0,
            x_max: 800,
            y_min: 0,
            y_max: 600,
        },
        24.0,
        frame_count,
        all,
    )
    .save(&SaveOptions {
        compression: Compression::None,
        encrypt: false,
    })
    .unwrap();
    Swf::parse(&bytes).unwrap()
}

fn single_frame_swf(tags: Vec<Tag>) -> Swf {
    let mut all = tags;
    all.push(Tag::new(code::SHOW_FRAME, vec![]));
    raw_swf(all)
}

fn encode_u30(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn add_method(
    abc: &mut Abc,
    param_types: Vec<usize>,
    param_names: Vec<usize>,
    flags: u8,
    code_bytes: Vec<u8>,
) -> usize {
    let idx = abc.methods.len();
    abc.methods.push(MethodInfo {
        param_types,
        return_type: 0,
        name: 0,
        flags,
        optional: vec![],
        param_names,
    });
    abc.body_of.push(Some(abc.bodies.len()));
    abc.bodies.push(MethodBody {
        method: idx,
        max_stack: 8,
        max_regs: 8,
        init_scope_depth: 0,
        max_scope_depth: 6,
        code: code_bytes,
        exceptions: vec![],
        traits: vec![],
    });
    idx
}

fn wrap_class_abc(abc: &mut Abc, cls_name: &str, instance_traits: Vec<Trait>) -> Vec<u8> {
    let pkg = pool::ns(abc, ns_kind::PACKAGE, "demo");
    let cls = pool::qname(abc, pkg, cls_name);
    let script_init = add_method(abc, vec![], vec![], 0, vec![0xd0, 0x30, 0x47]);
    let cinit = add_method(abc, vec![], vec![], 0, vec![0xd0, 0x30, 0x47]);
    let iinit = add_method(abc, vec![], vec![], 0, vec![0xd0, 0x30, 0x47]);
    abc.instances.push(Instance {
        name: cls,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit,
        traits: instance_traits,
    });
    abc.classes.push(Class {
        cinit,
        traits: vec![],
    });
    abc.scripts.push(Script {
        init: script_init,
        traits: vec![Trait {
            name: cls,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    abc.to_bytes()
}

fn do_abc2(flags: u32, name: &[u8], abc_bytes: &[u8]) -> Tag {
    support::do_abc2_tag(flags, name, abc_bytes)
}

fn do_abc(abc_bytes: &[u8]) -> Tag {
    support::do_abc_tag(abc_bytes)
}

fn call_x_body(x_qname: u32, explicit_this: bool) -> Vec<u8> {
    let mut code = vec![0xd0, 0x30]; // getlocal0; pushscope
    if explicit_this {
        code.push(0xd0); // getlocal0 (`this`)
    } else {
        code.push(0x5d); // findpropstrict x
        encode_u30(&mut code, x_qname);
    }
    code.push(0x46); // callproperty x, 0
    encode_u30(&mut code, x_qname);
    code.push(0);
    code.push(0x48); // returnvalue
    code
}

fn return_newfunction_body(fn_idx: u32) -> Vec<u8> {
    let mut code = vec![0xd0, 0x30, 0x40]; // getlocal0; pushscope; newfunction
    encode_u30(&mut code, fn_idx);
    code.push(0x48); // returnvalue
    code
}

fn as3_closure_swf(explicit_this: bool, nested_levels: usize) -> Swf {
    let mut abc = Abc::empty();
    let empty_ns = pool::ns(&mut abc, ns_kind::PACKAGE, "");
    let x_qn = pool::qname(&mut abc, empty_ns, "x");
    let make_qn = pool::qname(&mut abc, empty_ns, "make");

    let x_method = add_method(&mut abc, vec![], vec![], 0, vec![0xd0, 0x30, 0x24, 1, 0x48]);
    let mut cur_fn = add_method(&mut abc, vec![], vec![], 0, call_x_body(x_qn as u32, explicit_this));
    for _ in 1..nested_levels {
        cur_fn = add_method(&mut abc, vec![], vec![], 0, return_newfunction_body(cur_fn as u32));
    }
    let make_method = add_method(&mut abc, vec![], vec![], 0, return_newfunction_body(cur_fn as u32));

    let traits = vec![
        Trait {
            name: x_qn,
            attrs: 0,
            data: TraitData::Method {
                disp_id: 0,
                method: x_method,
            },
            metadata: vec![],
        },
        Trait {
            name: make_qn,
            attrs: 0,
            data: TraitData::Method {
                disp_id: 0,
                method: make_method,
            },
            metadata: vec![],
        },
    ];
    let abc_bytes = wrap_class_abc(&mut abc, "Holder", traits);
    single_frame_swf(vec![do_abc2(0, b"holder", &abc_bytes)])
}

fn as3_instance_method_swf(explicit_this: bool) -> Swf {
    let mut abc = Abc::empty();
    let empty_ns = pool::ns(&mut abc, ns_kind::PACKAGE, "");
    let x_qn = pool::qname(&mut abc, empty_ns, "x");
    let run_qn = pool::qname(&mut abc, empty_ns, "run");

    let x_method = add_method(&mut abc, vec![], vec![], 0, vec![0xd0, 0x30, 0x24, 1, 0x48]);
    let run_method = add_method(
        &mut abc,
        vec![],
        vec![],
        0,
        call_x_body(x_qn as u32, explicit_this),
    );
    let traits = vec![
        Trait {
            name: x_qn,
            attrs: 0,
            data: TraitData::Method {
                disp_id: 0,
                method: x_method,
            },
            metadata: vec![],
        },
        Trait {
            name: run_qn,
            attrs: 0,
            data: TraitData::Method {
                disp_id: 0,
                method: run_method,
            },
            metadata: vec![],
        },
    ];
    let abc_bytes = wrap_class_abc(&mut abc, "Holder", traits);
    single_frame_swf(vec![do_abc2(0, b"holder", &abc_bytes)])
}

fn as3_with_block_swf(explicit_this: bool) -> Swf {
    let mut abc = Abc::empty();
    let empty_ns = pool::ns(&mut abc, ns_kind::PACKAGE, "");
    let x_qn = pool::qname(&mut abc, empty_ns, "x");
    let run_qn = pool::qname(&mut abc, empty_ns, "run");
    let obj_name = pool::str_id(&mut abc, "obj");

    let mut body = vec![0xd0, 0x30, 0xd1, 0x1c]; // getlocal0; pushscope; getlocal1; pushwith
    if explicit_this {
        body.push(0xd0); // getlocal0
    } else {
        body.push(0x5d); // findpropstrict x
        encode_u30(&mut body, x_qn as u32);
    }
    body.push(0x4f); // callpropvoid x, 0
    encode_u30(&mut body, x_qn as u32);
    body.push(0);
    body.push(0x1d); // popscope
    body.push(0x47); // returnvoid

    let x_method = add_method(&mut abc, vec![], vec![], 0, vec![0xd0, 0x30, 0x47]);
    let run_method = add_method(&mut abc, vec![0], vec![obj_name], 0x80, body);
    let traits = vec![
        Trait {
            name: x_qn,
            attrs: 0,
            data: TraitData::Method {
                disp_id: 0,
                method: x_method,
            },
            metadata: vec![],
        },
        Trait {
            name: run_qn,
            attrs: 0,
            data: TraitData::Method {
                disp_id: 0,
                method: run_method,
            },
            metadata: vec![],
        },
    ];
    let abc_bytes = wrap_class_abc(&mut abc, "Holder", traits);
    single_frame_swf(vec![do_abc2(0, b"holder", &abc_bytes)])
}

fn as3_shadowed_param_swf(explicit_this: bool) -> Swf {
    let mut abc = Abc::empty();
    let empty_ns = pool::ns(&mut abc, ns_kind::PACKAGE, "");
    let x_qn = pool::qname(&mut abc, empty_ns, "x");
    let run_qn = pool::qname(&mut abc, empty_ns, "run");
    let x_param_name = pool::str_id(&mut abc, "x");

    let mut body = vec![0xd0, 0x30]; // getlocal0; pushscope
    if explicit_this {
        body.push(0xd0); // getlocal0
        body.push(0x66); // getproperty x
        encode_u30(&mut body, x_qn as u32);
    } else {
        body.push(0xd1); // getlocal1 (parameter `x`)
    }
    body.push(0x48); // returnvalue

    let run_method = add_method(&mut abc, vec![0], vec![x_param_name], 0x80, body);
    let traits = vec![
        Trait {
            name: x_qn,
            attrs: 0,
            data: TraitData::Slot {
                slot_id: 0,
                type_name: 0,
                value: None,
            },
            metadata: vec![],
        },
        Trait {
            name: run_qn,
            attrs: 0,
            data: TraitData::Method {
                disp_id: 0,
                method: run_method,
            },
            metadata: vec![],
        },
    ];
    let abc_bytes = wrap_class_abc(&mut abc, "Holder", traits);
    single_frame_swf(vec![do_abc2(0, b"holder", &abc_bytes)])
}

fn as2_frame_swf(src: &str) -> Swf {
    let actions = compile(src, 7, Target::Actions, &[], None)
        .expect("compile as2 frame")
        .actions
        .to_bytes();
    single_frame_swf(vec![Tag::new(code::DO_ACTION, actions)])
}

fn as2_clip_event_swf(src: &str) -> Swf {
    let compiled = compile(src, 7, Target::ClipAction, &[], None).expect("compile clip action");
    let action_bytes = compiled.actions.to_bytes();
    let flags = compiled.events.map_or(1u32, |e| e.flags);

    // DefineSprite id = 1 with 1 empty frame
    let mut sprite_body = 1u16.to_le_bytes().to_vec();
    sprite_body.extend_from_slice(&1u16.to_le_bytes());
    sprite_body.extend_from_slice(&((code::SHOW_FRAME << 6)).to_le_bytes());
    sprite_body.extend_from_slice(&0u16.to_le_bytes());

    // PlaceObject2 (SWF 10 -> 32-bit clip event flags): HasCharacter (0x02) | HasClipActions (0x80)
    let mut place_body = vec![0x82];
    place_body.extend_from_slice(&1u16.to_le_bytes()); // depth = 1
    place_body.extend_from_slice(&1u16.to_le_bytes()); // character id = 1
    place_body.extend_from_slice(&0u16.to_le_bytes()); // clip actions reserved
    place_body.extend_from_slice(&flags.to_be_bytes()); // all event flags
    place_body.extend_from_slice(&flags.to_be_bytes()); // record event flags
    place_body.extend_from_slice(&(action_bytes.len() as u32).to_le_bytes());
    place_body.extend_from_slice(&action_bytes);
    place_body.extend_from_slice(&0u32.to_le_bytes()); // end clip actions

    single_frame_swf(vec![
        Tag::new(code::DEFINE_SPRITE, sprite_body),
        Tag::new(code::PLACE_OBJECT2, place_body),
    ])
}

fn marker_abc(class: &str, marker: i32, swap_string_pool: bool) -> Vec<u8> {
    let mut abc = Abc::empty();
    if swap_string_pool {
        let _ = pool::str_id(&mut abc, "beta_unused");
        let _ = pool::str_id(&mut abc, "alpha_unused");
    } else {
        let _ = pool::str_id(&mut abc, "alpha_unused");
        let _ = pool::str_id(&mut abc, "beta_unused");
    }
    let val = pool::int_id(&mut abc, marker);
    let mut body = vec![0xd0, 0x30, 0x2d]; // getlocal0; pushscope; pushint
    encode_u30(&mut body, val as u32);
    body.push(0x48); // returnvalue

    let empty_ns = pool::ns(&mut abc, ns_kind::PACKAGE, "");
    let run_qn = pool::qname(&mut abc, empty_ns, "run");
    let run_m = add_method(&mut abc, vec![], vec![], 0, body);
    let traits = vec![Trait {
        name: run_qn,
        attrs: 0,
        data: TraitData::Method {
            disp_id: 0,
            method: run_m,
        },
        metadata: vec![],
    }];
    wrap_class_abc(&mut abc, class, traits)
}

fn minimal_abc(marker: i32, swap_string_pool: bool) -> Vec<u8> {
    marker_abc(&format!("Cls{marker}"), marker, swap_string_pool)
}

fn sprite_with_tags(id: u16, inner_tags: Vec<Tag>) -> Tag {
    let mut body = id.to_le_bytes().to_vec();
    body.extend_from_slice(&1u16.to_le_bytes()); // frame count
    for t in inner_tags {
        if t.body.len() < 63 {
            let hdr = (t.code << 6) | (t.body.len() as u16);
            body.extend_from_slice(&hdr.to_le_bytes());
        } else {
            let hdr = (t.code << 6) | 0x3f;
            body.extend_from_slice(&hdr.to_le_bytes());
            body.extend_from_slice(&(t.body.len() as u32).to_le_bytes());
        }
        body.extend_from_slice(&t.body);
    }
    body.extend_from_slice(&((code::SHOW_FRAME << 6)).to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    Tag::new(code::DEFINE_SPRITE, body)
}

fn single_changed_unit<'a>(
    report: &'a DiffReport,
    key: &str,
    unit_name: &str,
) -> &'a UnitDiff {
    assert_eq!(report.scripts.len(), 1, "{report:#?}");
    assert_eq!(report.scripts[0].key, key, "{report:#?}");
    let ScriptChange::Modified { structure, units } = &report.scripts[0].change else {
        panic!("expected Modified {key}: {report:#?}");
    };
    assert!(structure.is_empty(), "{report:#?}");
    assert_eq!(units.len(), 1, "{report:#?}");
    let unit = &units[0];
    assert_eq!(unit.name, unit_name, "{report:#?}");
    assert_eq!(unit.views.len(), 1, "{report:#?}");
    unit
}

fn changed_body_unit<'a>(report: &'a DiffReport, key: &str, unit_name: &str) -> &'a UnitDiff {
    let unit = single_changed_unit(report, key, unit_name);
    assert_eq!(
        unit.verdict,
        SemanticVerdict::Changed {
            signature: false,
            metadata: false,
            body: true
        },
        "{report:#?}"
    );
    unit
}

fn hunk_changes(unit: &UnitDiff) -> (Vec<&str>, Vec<&str>) {
    let view = &unit.views[0];
    let mut deletes = Vec::new();
    let mut inserts = Vec::new();
    for hunk in &view.hunks {
        for line in &hunk.lines {
            match line {
                DiffLine::Delete(text) => deletes.push(text.as_str()),
                DiffLine::Insert(text) => inserts.push(text.as_str()),
                DiffLine::Context(_) => {}
            }
        }
    }
    assert!(!deletes.is_empty() && !inserts.is_empty(), "unit has no rendered change lines: {unit:#?}");
    (deletes, inserts)
}

fn blake3_hex(bytes: &[u8]) -> String {
    let digest = blake3::hash(bytes);
    digest.to_hex().to_string()
}

fn render_unified(report: &lumen::diff::DiffReport) -> String {
    let mut out = Vec::new();
    write_unified(report, &mut out, &RenderOptions::default()).unwrap();
    String::from_utf8(out).unwrap()
}

// ============================================================================
// Group A: `this.` receiver & scope semantics (Author Review Bug #1)
// ============================================================================

#[test]
fn group_a_as3_closure_this_vs_bare_differs_symmetrically() {
    let with_this = as3_closure_swf(true, 1);
    let bare = as3_closure_swf(false, 1);

    for mode in [ScriptMode::Auto, ScriptMode::As, ScriptMode::Pcode] {
        let opts = DiffOptions {
            script_mode: mode,
            ..Default::default()
        };
        for (label, l, r) in [("forward", &with_this, &bare), ("reverse", &bare, &with_this)] {
            let rep = diff_swfs(l, r, &opts).unwrap();
            let unit = changed_body_unit(&rep, "demo.Holder", "make");
            assert_eq!(rep.summary.non_semantic_suppressed, 0, "{label}/{mode:?}: {rep:#?}");
            let expected_kind = if mode == ScriptMode::Pcode {
                CodeViewKind::RawPcode
            } else {
                CodeViewKind::As
            };
            assert_eq!(unit.views[0].kind, expected_kind, "{label}/{mode:?}: {unit:#?}");
            let (deletes, inserts) = hunk_changes(unit);
            if mode == ScriptMode::Pcode {
                let local_del = [
                    "ofs0002 getlocal0",
                    "ofs0003 callproperty QName(PackageNamespace(\"\"),\"x\") 0",
                    "ofs0006 returnvalue",
                ];
                let prop_del = [
                    "ofs0002 findpropstrict QName(PackageNamespace(\"\"),\"x\")",
                    "ofs0004 callproperty QName(PackageNamespace(\"\"),\"x\") 0",
                    "ofs0007 returnvalue",
                ];
                let (expected_del, expected_ins) = if label == "forward" {
                    (local_del, prop_del)
                } else {
                    (prop_del, local_del)
                };
                assert_eq!(deletes, expected_del, "{label}/{mode:?}: {unit:#?}");
                assert_eq!(inserts, expected_ins, "{label}/{mode:?}: {unit:#?}");
            } else {
                let (old_line, new_line) = if label == "forward" {
                    ("   return this.x();", "   return x();")
                } else {
                    ("   return x();", "   return this.x();")
                };
                assert_eq!(deletes, [old_line], "{label}/{mode:?}: {unit:#?}");
                assert_eq!(inserts, [new_line], "{label}/{mode:?}: {unit:#?}");
            }
            let text = render_unified(&rep);
            assert!(
                text.contains("this.x") || mode == ScriptMode::Pcode,
                "unified diff should surface receiver change: {text}"
            );
        }
    }
}

#[test]
fn group_a_as3_nested_closure_this_vs_bare_differs_symmetrically() {
    let with_this = as3_closure_swf(true, 2);
    let bare = as3_closure_swf(false, 2);

    for (label, l, r) in [("forward", &with_this, &bare), ("reverse", &bare, &with_this)] {
        let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
        let unit = changed_body_unit(&rep, "demo.Holder", "make");
        assert_eq!(rep.summary.non_semantic_suppressed, 0, "{label}: {rep:#?}");
        assert_eq!(unit.views[0].kind, CodeViewKind::As, "{label}: {unit:#?}");
        let (deletes, inserts) = hunk_changes(unit);
        let (old_line, new_line) = if label == "forward" {
            ("      return this.x();", "      return x();")
        } else {
            ("      return x();", "      return this.x();")
        };
        assert_eq!(deletes, [old_line], "{label}: {unit:#?}");
        assert_eq!(inserts, [new_line], "{label}: {unit:#?}");
    }
}

#[test]
fn group_a_as3_with_block_this_vs_bare_differs_symmetrically() {
    let with_this = as3_with_block_swf(true);
    let bare = as3_with_block_swf(false);

    for mode in [ScriptMode::Auto, ScriptMode::As, ScriptMode::Pcode] {
        let opts = DiffOptions {
            script_mode: mode,
            ..Default::default()
        };
        for (label, l, r) in [("forward", &with_this, &bare), ("reverse", &bare, &with_this)] {
            let rep = diff_swfs(l, r, &opts).unwrap();
            let unit = changed_body_unit(&rep, "demo.Holder", "run");
            assert_eq!(rep.summary.non_semantic_suppressed, 0, "{label}/{mode:?}: {rep:#?}");
            let expected_kind = if mode == ScriptMode::Pcode {
                CodeViewKind::RawPcode
            } else {
                CodeViewKind::As
            };
            assert_eq!(unit.views[0].kind, expected_kind, "{label}/{mode:?}: {unit:#?}");
            let (deletes, inserts) = hunk_changes(unit);
            if mode == ScriptMode::Pcode {
                let local_del = [
                    "ofs0004 getlocal0",
                    "ofs0005 callpropvoid QName(PackageNamespace(\"\"),\"x\") 0",
                    "ofs0008 popscope",
                    "ofs0009 returnvoid",
                ];
                let prop_del = [
                    "ofs0004 findpropstrict QName(PackageNamespace(\"\"),\"x\")",
                    "ofs0006 callpropvoid QName(PackageNamespace(\"\"),\"x\") 0",
                    "ofs0009 popscope",
                    "ofs000a returnvoid",
                ];
                let (expected_del, expected_ins) = if label == "forward" {
                    (local_del, prop_del)
                } else {
                    (prop_del, local_del)
                };
                assert_eq!(deletes, expected_del, "{label}/{mode:?}: {unit:#?}");
                assert_eq!(inserts, expected_ins, "{label}/{mode:?}: {unit:#?}");
            } else {
                let (old_line, new_line) = if label == "forward" {
                    ("   this.x();", "   x();")
                } else {
                    ("   x();", "   this.x();")
                };
                assert_eq!(deletes, [old_line], "{label}/{mode:?}: {unit:#?}");
                assert_eq!(inserts, [new_line], "{label}/{mode:?}: {unit:#?}");
            }
        }
    }
}

#[test]
fn group_a_as2_frame_and_clip_event_this_vs_bare_differ_symmetrically() {
    let frame_this = as2_frame_swf("this.x();");
    let frame_bare = as2_frame_swf("x();");
    let clip_this = as2_clip_event_swf("onClipEvent(load) { this.x(); }");
    let clip_bare = as2_clip_event_swf("onClipEvent(load) { x(); }");

    for (label, a, b) in [
        ("AS2 frame", &frame_this, &frame_bare),
        ("AS2 clipEvent", &clip_this, &clip_bare),
    ] {
        for mode in [ScriptMode::Auto, ScriptMode::As, ScriptMode::Pcode] {
            let opts = DiffOptions {
                script_mode: mode,
                ..Default::default()
            };
            for (direction, l, r) in [("forward", a, b), ("reverse", b, a)] {
                let rep = diff_swfs(l, r, &opts).unwrap();
                let (key, unit_name) = if label == "AS2 frame" {
                    ("frame_1/DoAction", "DoAction")
                } else {
                    ("frame_1/ClipAction@1/onClipEvent(load)", "onClipEvent(load)")
                };
                let unit = changed_body_unit(&rep, key, unit_name);
                assert_eq!(rep.summary.non_semantic_suppressed, 0, "{label}/{direction}/{mode:?}: {rep:#?}");
                let expected_kind = if mode == ScriptMode::Pcode {
                    CodeViewKind::RawPcode
                } else {
                    CodeViewKind::As
                };
                assert_eq!(unit.views[0].kind, expected_kind, "{label}/{direction}/{mode:?}: {unit:#?}");
                let (deletes, inserts) = hunk_changes(unit);
                if mode == ScriptMode::Pcode {
                    let (old_del, old_ins) = if direction == "forward" {
                        (
                            vec![
                                "loc0000 ConstantPool \"this\", \"x\"",
                                "loc000c Push 0",
                                "loc0014 Push \"this\"",
                                "loc0019 GetVariable",
                                "loc001a Push \"x\"",
                                "loc001f CallMethod",
                                "loc0020 Pop",
                                "loc0021 End",
                            ],
                            vec![
                                "loc0000 ConstantPool \"x\"",
                                "loc0007 Push 0",
                                "loc000f Push \"x\"",
                                "loc0014 CallFunction",
                                "loc0015 Pop",
                                "loc0016 End",
                            ],
                        )
                    } else {
                        (
                            vec![
                                "loc0000 ConstantPool \"x\"",
                                "loc0007 Push 0",
                                "loc000f Push \"x\"",
                                "loc0014 CallFunction",
                                "loc0015 Pop",
                                "loc0016 End",
                            ],
                            vec![
                                "loc0000 ConstantPool \"this\", \"x\"",
                                "loc000c Push 0",
                                "loc0014 Push \"this\"",
                                "loc0019 GetVariable",
                                "loc001a Push \"x\"",
                                "loc001f CallMethod",
                                "loc0020 Pop",
                                "loc0021 End",
                            ],
                        )
                    };
                    assert_eq!(deletes, old_del, "{label}/{direction}/{mode:?}: {unit:#?}");
                    assert_eq!(inserts, old_ins, "{label}/{direction}/{mode:?}: {unit:#?}");
                } else {
                    let (this_line, bare_line) = if label == "AS2 frame" {
                        ("this.x();", "x();")
                    } else {
                        ("   this.x();", "   x();")
                    };
                    let (old_line, new_line) = if direction == "forward" {
                        (this_line, bare_line)
                    } else {
                        (bare_line, this_line)
                    };
                    assert_eq!(deletes, [old_line], "{label}/{direction}/{mode:?}: {unit:#?}");
                    assert_eq!(inserts, [new_line], "{label}/{direction}/{mode:?}: {unit:#?}");
                }
            }
        }
    }
}

#[test]
fn group_a_symmetry_guards_unshadowed_as3_instance_method_folds_while_shadowed_param_differs() {
    // Symmetry guard A6: top-level unshadowed `this.x()` vs `x()` inside an AS3 class instance
    // method has identical semantics and stays suppressed by default.
    let inst_this = as3_instance_method_swf(true);
    let inst_bare = as3_instance_method_swf(false);
    for (l, r) in [(&inst_this, &inst_bare), (&inst_bare, &inst_this)] {
        let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
        assert!(
            rep.scripts.is_empty() && rep.header.is_empty() && rep.swf.is_empty()
                && rep.abc.is_empty() && rep.assets.is_empty() && rep.bindings.is_empty(),
            "unshadowed AS3 instance method this.x() vs x() should fold: {rep:#?}"
        );
        assert_eq!(rep.summary.non_semantic_suppressed, 1, "{rep:#?}");
        assert_eq!(
            (rep.summary.added, rep.summary.removed, rep.summary.modified, rep.summary.renamed),
            (0, 0, 0, 0),
            "{rep:#?}"
        );
    }

    // Shadow guard A7: parameter `x` shadows member `this.x`.
    let shadow_this = as3_shadowed_param_swf(true);
    let shadow_param = as3_shadowed_param_swf(false);
    for (direction, l, r) in [
        ("forward", &shadow_this, &shadow_param),
        ("reverse", &shadow_param, &shadow_this),
    ] {
        let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
        let unit = changed_body_unit(&rep, "demo.Holder", "run");
        assert_eq!(rep.summary.non_semantic_suppressed, 0, "{direction}: {rep:#?}");
        assert_eq!(unit.views[0].kind, CodeViewKind::As, "{direction}: {unit:#?}");
        let (deletes, inserts) = hunk_changes(unit);
        let (old_line, new_line) = if direction == "forward" {
            ("return this.x;", "return param1;")
        } else {
            ("return param1;", "return this.x;")
        };
        assert_eq!(deletes, [old_line], "{direction}: {unit:#?}");
        assert_eq!(inserts, [new_line], "{direction}: {unit:#?}");
    }
}

// ============================================================================
// Group B: DoABC order & ShowFrame placement (Author Review Bug #2)
// ============================================================================

#[test]
fn group_b_swapped_named_and_unnamed_doabc_tags_differ_symmetrically() {
    let a = minimal_abc(1, false);
    let b = minimal_abc(2, false);

    let named_ab = single_frame_swf(vec![do_abc2(0, b"A", &a), do_abc2(0, b"B", &b)]);
    let named_ba = single_frame_swf(vec![do_abc2(0, b"B", &b), do_abc2(0, b"A", &a)]);
    for (l, r) in [(&named_ab, &named_ba), (&named_ba, &named_ab)] {
        let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
        assert!(rep.has_differences(), "named DoABC2 swap must differ: {rep:#?}");
        assert_eq!(rep.abc.len(), 2, "{rep:#?}");
        assert!(rep.abc.iter().all(|d| matches!(
            &d.change,
            AbcMetaChange::Modified { details } if details.iter().any(|f| f.field == "order")
        )));
        assert!(rep.scripts.is_empty(), "scripts must pair by class key across the container swap: {rep:#?}");
    }

    let unnamed_ab = single_frame_swf(vec![do_abc(&a), do_abc(&b)]);
    let unnamed_ba = single_frame_swf(vec![do_abc(&b), do_abc(&a)]);
    for (l, r) in [(&unnamed_ab, &unnamed_ba), (&unnamed_ba, &unnamed_ab)] {
        let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
        assert!(rep.has_differences(), "unnamed DoABC swap must differ: {rep:#?}");
        assert_eq!(rep.abc.len(), 2, "{rep:#?}");
        assert!(rep.abc.iter().all(|d| matches!(
            &d.change,
            AbcMetaChange::Modified { details } if details.iter().any(|f| f.field == "order")
        )));
        assert!(rep.scripts.is_empty(), "scripts must pair by class key across the container swap: {rep:#?}");
    }
}

#[test]
fn group_b_doabc_moved_past_last_show_frame_or_across_frames_differs_symmetrically() {
    let a = minimal_abc(1, false);
    let b = minimal_abc(2, false);

    // B3: single DoABC2 moved past the last ShowFrame.
    let before = raw_swf(vec![do_abc2(0, b"A", &a), Tag::new(code::SHOW_FRAME, vec![])]);
    let after = raw_swf(vec![Tag::new(code::SHOW_FRAME, vec![]), do_abc2(0, b"A", &a)]);
    for (l, r) in [(&before, &after), (&after, &before)] {
        let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
        assert!(rep.has_differences(), "DoABC past last ShowFrame must differ: {rep:#?}");
        assert_eq!(rep.abc.len(), 1, "{rep:#?}");
        assert!(matches!(
            &rep.abc[0].change,
            AbcMetaChange::Modified { details }
                if details.iter().any(|f| f.field == "placement")
        ));
        assert!(rep.scripts.is_empty(), "moving one unchanged script across a frame must not split scripts: {rep:#?}");
    }

    // B4: second of two DoABC2 tags moved past the last ShowFrame.
    let both_before = raw_swf(vec![
        do_abc2(0, b"A", &a),
        do_abc2(0, b"B", &b),
        Tag::new(code::SHOW_FRAME, vec![]),
    ]);
    let second_after = raw_swf(vec![
        do_abc2(0, b"A", &a),
        Tag::new(code::SHOW_FRAME, vec![]),
        do_abc2(0, b"B", &b),
    ]);
    for (l, r) in [(&both_before, &second_after), (&second_after, &both_before)] {
        let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
        assert!(rep.has_differences(), "second DoABC past ShowFrame must differ: {rep:#?}");
        assert_eq!(rep.abc.len(), 1, "only moved container B should differ: {rep:#?}");
        assert_eq!(rep.abc[0].location, "B");
        assert!(rep.scripts.is_empty(), "the paired scripts stay unchanged: {rep:#?}");
    }

    // B5: DoABC2 moved from frame 1 to frame 2.
    let frame1 = raw_swf(vec![
        do_abc2(0, b"A", &a),
        Tag::new(code::SHOW_FRAME, vec![]),
        Tag::new(code::SHOW_FRAME, vec![]),
    ]);
    let frame2 = raw_swf(vec![
        Tag::new(code::SHOW_FRAME, vec![]),
        do_abc2(0, b"A", &a),
        Tag::new(code::SHOW_FRAME, vec![]),
    ]);
    for (l, r) in [(&frame1, &frame2), (&frame2, &frame1)] {
        let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
        assert!(rep.has_differences(), "DoABC moved across ShowFrame must differ: {rep:#?}");
        assert_eq!(rep.abc.len(), 1, "{rep:#?}");
        assert!(rep.scripts.is_empty(), "the paired script stays unchanged: {rep:#?}");
    }
}

#[test]
fn group_b_symmetry_guards_unrelated_tag_front_insert_and_pool_reorder() {
    let a = minimal_abc(1, false);
    let b = minimal_abc(2, false);
    let c = minimal_abc(3, false);

    // B6a: unrelated tag inserted in same frame does not produce an ABC diff.
    let plain = single_frame_swf(vec![do_abc2(0, b"A", &a)]);
    let with_bg = single_frame_swf(vec![
        Tag::new(code::SET_BACKGROUND_COLOR, vec![10, 20, 30]),
        do_abc2(0, b"A", &a),
    ]);
    let abc_only = DiffOptions {
        kinds: [DiffKind::Abc].into(),
        ..Default::default()
    };
    let rep = diff_swfs(&plain, &with_bg, &abc_only).unwrap();
    assert!(!rep.has_differences(), "unrelated same-frame tag must not change abc: {rep:#?}");

    // B6b: front-inserting a new DoABC2 reports only Added("C"), not spurious order changes on A/B.
    let ab = single_frame_swf(vec![do_abc2(0, b"A", &a), do_abc2(0, b"B", &b)]);
    let cab = single_frame_swf(vec![
        do_abc2(0, b"C", &c),
        do_abc2(0, b"A", &a),
        do_abc2(0, b"B", &b),
    ]);
    let rep = diff_swfs(&ab, &cab, &abc_only).unwrap();
    assert_eq!(rep.abc.len(), 1, "{rep:#?}");
    assert_eq!(rep.abc[0].location, "C");
    assert!(matches!(rep.abc[0].change, AbcMetaChange::Added { .. }));

    // B7: constant-pool string reordering inside the same DoABC2 stays semantically identical.
    let a_reordered = minimal_abc(1, true);
    let old_pool = single_frame_swf(vec![do_abc2(0, b"A", &a)]);
    let new_pool = single_frame_swf(vec![do_abc2(0, b"A", &a_reordered)]);
    for (l, r) in [(&old_pool, &new_pool), (&new_pool, &old_pool)] {
        let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
        assert!(
            !rep.has_differences(),
            "constant-pool reorder at same frame/order should stay identical: {rep:#?}"
        );
        assert!(rep.scripts.is_empty(), "constant-pool reorder must not emit scripts: {rep:#?}");
    }
}

// ============================================================================
// Multi-DoABC script pairing across reorder / move / add / remove
// ============================================================================

#[test]
fn group_b_multi_doabc_reorder_move_add_remove_pair_scripts_exactly() {
    let alpha = marker_abc("ClsAlpha", 1, false);
    let beta = marker_abc("ClsBeta", 2, false);
    let gamma = marker_abc("ClsGamma", 3, false);

    // Reorder two DoABC2 containers: the ABC order changes, but each script pairs with the
    // same class key, so no script entry is emitted.
    let ab = single_frame_swf(vec![do_abc2(0, b"A", &alpha), do_abc2(0, b"B", &beta)]);
    let ba = single_frame_swf(vec![do_abc2(0, b"B", &beta), do_abc2(0, b"A", &alpha)]);
    let report = diff_swfs(&ab, &ba, &DiffOptions::default()).unwrap();
    assert_eq!(report.abc.len(), 2, "{report:#?}");
    assert_eq!(report.scripts.len(), 0, "{report:#?}");
    assert_eq!(
        (report.summary.added, report.summary.removed, report.summary.renamed),
        (0, 0, 0),
        "{report:#?}"
    );
    assert_eq!(
        report.summary.modified, 2,
        "only the two ABC container order fields move: {report:#?}"
    );

    // Moving both DoABC2 containers across frame boundaries keeps both script pairs intact.
    let frame1 = raw_swf(vec![
        do_abc2(0, b"A", &alpha),
        Tag::new(code::SHOW_FRAME, vec![]),
        do_abc2(0, b"B", &beta),
        Tag::new(code::SHOW_FRAME, vec![]),
    ]);
    let frame2 = raw_swf(vec![
        Tag::new(code::SHOW_FRAME, vec![]),
        do_abc2(0, b"A", &alpha),
        Tag::new(code::SHOW_FRAME, vec![]),
        do_abc2(0, b"B", &beta),
    ]);
    let report = diff_swfs(&frame1, &frame2, &DiffOptions::default()).unwrap();
    assert_eq!(report.abc.len(), 2, "{report:#?}");
    assert!(report.abc.iter().all(|d| {
        matches!(
            &d.change,
            AbcMetaChange::Modified { details }
                if details.iter().any(|f| f.field == "placement")
        )
    }), "{report:#?}");
    assert!(report.scripts.is_empty(), "moving containers must leave paired scripts unchanged: {report:#?}");

    // Front-inserting a third script leaves A and B paired and reports only C as Added.
    let cab = single_frame_swf(vec![
        do_abc2(0, b"C", &gamma),
        do_abc2(0, b"A", &alpha),
        do_abc2(0, b"B", &beta),
    ]);
    let forward = diff_swfs(&ab, &cab, &DiffOptions::default()).unwrap();
    assert_eq!(forward.scripts.len(), 1, "{forward:#?}");
    assert_eq!(forward.scripts[0].key, "demo.ClsGamma");
    let ScriptChange::Added { hunks } = &forward.scripts[0].change else {
        panic!("expected Added ClsGamma: {forward:#?}");
    };
    assert!(!hunks.is_empty(), "{forward:#?}");
    let reverse = diff_swfs(&cab, &ab, &DiffOptions::default()).unwrap();
    assert_eq!(reverse.scripts.len(), 1, "{reverse:#?}");
    assert_eq!(reverse.scripts[0].key, "demo.ClsGamma");
    let ScriptChange::Removed { hunks } = &reverse.scripts[0].change else {
        panic!("expected Removed ClsGamma: {reverse:#?}");
    };
    assert!(!hunks.is_empty(), "{reverse:#?}");

    // Removing B from the pair removes exactly B's script and leaves A untouched.
    let a_only = single_frame_swf(vec![do_abc2(0, b"A", &alpha)]);
    let forward = diff_swfs(&ab, &a_only, &DiffOptions::default()).unwrap();
    assert_eq!(forward.scripts.len(), 1, "{forward:#?}");
    assert_eq!(forward.scripts[0].key, "demo.ClsBeta");
    assert!(
        matches!(&forward.scripts[0].change, ScriptChange::Removed { hunks } if !hunks.is_empty()),
        "{forward:#?}"
    );
    let reverse = diff_swfs(&a_only, &ab, &DiffOptions::default()).unwrap();
    assert_eq!(reverse.scripts.len(), 1, "{reverse:#?}");
    assert_eq!(reverse.scripts[0].key, "demo.ClsBeta");
    assert!(
        matches!(&reverse.scripts[0].change, ScriptChange::Added { hunks } if !hunks.is_empty()),
        "{reverse:#?}"
    );

    // Reordering containers while both script bodies change still pairs by class key: the
    // two Modified units carry their own old -> new marker instead of cross-pairing bodies.
    let alpha_changed = marker_abc("ClsAlpha", 10, false);
    let beta_changed = marker_abc("ClsBeta", 20, false);
    let reordered_changed = single_frame_swf(vec![
        do_abc2(0, b"B", &beta_changed),
        do_abc2(0, b"A", &alpha_changed),
    ]);
    let report = diff_swfs(&ab, &reordered_changed, &DiffOptions::default()).unwrap();
    assert_eq!(
        report.scripts.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(),
        ["demo.ClsAlpha", "demo.ClsBeta"],
        "{report:#?}"
    );
    for script in &report.scripts {
        let ScriptChange::Modified { units, .. } = &script.change else {
            panic!("expected Modified {}, got {report:#?}", script.key);
        };
        assert_eq!(units.len(), 1, "{}: {report:#?}", script.key);
        assert_eq!(
            units[0].verdict,
            SemanticVerdict::Changed { signature: false, metadata: false, body: true },
            "{}: {report:#?}",
            script.key
        );
        assert_eq!(units[0].views.len(), 1, "{}: {report:#?}", script.key);
        let view = &units[0].views[0];
        assert_eq!(view.kind, CodeViewKind::As, "{}: {report:#?}", script.key);
        let (deletes, inserts): (Vec<&str>, Vec<&str>) = view
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .fold((Vec::new(), Vec::new()), |(mut d, mut i), line| {
                match line {
                    DiffLine::Delete(t) => d.push(t.as_str()),
                    DiffLine::Insert(t) => i.push(t.as_str()),
                    DiffLine::Context(_) => {}
                }
                (d, i)
            });
        let (old_line, new_line) = match script.key.as_str() {
            "demo.ClsAlpha" => ("return 1;", "return 10;"),
            "demo.ClsBeta" => ("return 2;", "return 20;"),
            other => panic!("unexpected script key {other}: {report:#?}"),
        };
        assert_eq!(deletes, [old_line], "{} old->new pairing: {units:#?}", script.key);
        assert_eq!(inserts, [new_line], "{} old->new pairing: {units:#?}", script.key);
    }
    let text = render_unified(&report);
    assert!(text.lines().any(|line| line.trim() == "-return 1;"), "{text}");
    assert!(text.lines().any(|line| line.trim() == "+return 10;"), "{text}");
    assert!(text.lines().any(|line| line.trim() == "-return 2;"), "{text}");
    assert!(text.lines().any(|line| line.trim() == "+return 20;"), "{text}");
}

// ============================================================================
// Group C: Unknown SWF tags (Author Review Bug #3)
// ============================================================================

#[test]
fn group_c_unknown_root_tags_add_modify_remove_and_duplicates_differ_symmetrically() {
    let base = single_frame_swf(vec![]);
    let empty_unk = single_frame_swf(vec![Tag::new(777, vec![])]);
    let unk_a = single_frame_swf(vec![Tag::new(777, vec![1, 2, 3, 4])]);
    let unk_b = single_frame_swf(vec![Tag::new(777, vec![1, 2, 3, 5])]);
    let dup_a = single_frame_swf(vec![
        Tag::new(777, vec![1, 2, 3, 4]),
        Tag::new(777, vec![9, 8]),
    ]);
    let dup_b = single_frame_swf(vec![
        Tag::new(777, vec![1, 2, 3, 4]),
        Tag::new(777, vec![9, 7]),
    ]);
    let empty_digest = format!("0 bytes (blake3 {})", blake3_hex(&[]));
    let a_value = format!("4 bytes (blake3 {})", blake3_hex(&[1, 2, 3, 4]));
    let b_value = format!("4 bytes (blake3 {})", blake3_hex(&[1, 2, 3, 5]));
    let second_old = format!("2 bytes (blake3 {})", blake3_hex(&[9, 8]));
    let second_new = format!("2 bytes (blake3 {})", blake3_hex(&[9, 7]));

    let cases: [(&str, &Swf, &Swf, &str, &str, &str); 4] = [
        ("empty unknown tag added/removed", &base, &empty_unk, "unknown_tag.777", "", empty_digest.as_str()),
        ("unknown tag added/removed", &base, &unk_a, "unknown_tag.777", "", a_value.as_str()),
        ("unknown tag modified", &unk_a, &unk_b, "unknown_tag.777", a_value.as_str(), b_value.as_str()),
        (
            "second duplicate unknown tag modified",
            &dup_a,
            &dup_b,
            "unknown_tag.777 #2",
            second_old.as_str(),
            second_new.as_str(),
        ),
    ];
    for (label, a, b, expected_field, old_value, new_value) in cases {
        for opts in [
            DiffOptions::default(),
            DiffOptions {
                kinds: [DiffKind::Swf].into(),
                ..Default::default()
            },
        ] {
            for (direction, l, r, expected_old, expected_new) in [
                ("forward", a, b, old_value, new_value),
                ("reverse", b, a, new_value, old_value),
            ] {
                let rep = diff_swfs(l, r, &opts).unwrap();
                assert_eq!(rep.swf.len(), 1, "{label}/{direction}: {rep:#?}");
                let field = &rep.swf[0];
                assert_eq!(field.field, expected_field, "{label}/{direction}: {rep:#?}");
                assert_eq!(field.old, expected_old, "{label}/{direction}: {rep:#?}");
                assert_eq!(field.new, expected_new, "{label}/{direction}: {rep:#?}");
                assert_eq!(rep.summary.modified, 1, "{label}/{direction}: {rep:#?}");
                assert!(rep.assets.is_empty(), "{label}/{direction}: {rep:#?}");
                assert!(rep.scripts.is_empty(), "{label}/{direction}: {rep:#?}");
                assert!(rep.abc.is_empty(), "{label}/{direction}: {rep:#?}");
            }
        }
    }
}

#[test]
fn group_c_unknown_tags_inside_define_sprite_and_identical_symmetry_guard() {
    let sp_plain = single_frame_swf(vec![sprite_with_tags(1, vec![])]);
    let sp_unk_a = single_frame_swf(vec![sprite_with_tags(1, vec![Tag::new(777, vec![1, 2])])]);
    let sp_unk_b = single_frame_swf(vec![sprite_with_tags(1, vec![Tag::new(777, vec![1, 3])])]);

    for (label, a, b) in [
        ("sprite unknown tag added/removed", &sp_plain, &sp_unk_a),
        ("sprite unknown tag modified", &sp_unk_a, &sp_unk_b),
    ] {
        for (direction, l, r) in [("forward", a, b), ("reverse", b, a)] {
            let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
            assert_eq!(rep.assets.len(), 1, "{label}/{direction}: {rep:#?}");
            let asset = &rep.assets[0];
            assert_eq!(asset.kind, Kind::Sprites, "{label}/{direction}: {rep:#?}");
            assert_eq!(asset.key, "sprites:1", "{label}/{direction}: {rep:#?}");
            assert!(
                matches!(asset.change, AssetChange::Modified { .. }),
                "{label}/{direction} must mark sprite modified: {rep:#?}"
            );
            assert_eq!(rep.summary.modified, 1, "{label}/{direction}: {rep:#?}");
            assert!(rep.swf.is_empty(), "{label}/{direction}: {rep:#?}");
            assert!(rep.scripts.is_empty(), "{label}/{direction}: {rep:#?}");
        }
    }

    // Symmetry guard C6: identical unknown tag on root and inside sprite reports zero differences.
    let both_same = single_frame_swf(vec![
        Tag::new(777, vec![4, 5, 6]),
        sprite_with_tags(1, vec![Tag::new(777, vec![1, 2])]),
    ]);
    let rep = diff_swfs(&both_same, &both_same, &DiffOptions::default()).unwrap();
    assert!(!rep.has_differences(), "identical unknown tags must not differ: {rep:#?}");
    assert!(
        rep.swf.is_empty() && rep.assets.is_empty() && rep.scripts.is_empty()
            && rep.abc.is_empty() && rep.header.is_empty() && rep.bindings.is_empty(),
        "{rep:#?}"
    );
    assert_eq!(
        (rep.summary.added, rep.summary.removed, rep.summary.modified, rep.summary.renamed),
        (0, 0, 0, 0),
        "{rep:#?}"
    );
}
