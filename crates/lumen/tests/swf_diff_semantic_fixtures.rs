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

use lumen::abc::{
    ns_kind, pool, Abc, Class, Instance, MethodBody, MethodInfo, Script, Trait, TraitData,
};
use lumen::action::compile::{compile, Target};
use lumen::diff::{
    diff_swfs, write_unified, AbcMetaChange, AssetChange, DiffKind, DiffOptions, RenderOptions,
    ScriptMode,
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
    let mut body = flags.to_le_bytes().to_vec();
    body.extend_from_slice(name);
    body.push(0);
    body.extend_from_slice(abc_bytes);
    Tag::new(code::DO_ABC2, body)
}

fn do_abc(abc_bytes: &[u8]) -> Tag {
    Tag::new(code::DO_ABC, abc_bytes.to_vec())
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

fn minimal_abc(marker: i32, swap_string_pool: bool) -> Vec<u8> {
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
    wrap_class_abc(&mut abc, &format!("Cls{marker}"), traits)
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
        for (l, r) in [(&with_this, &bare), (&bare, &with_this)] {
            let rep = diff_swfs(l, r, &opts).unwrap();
            assert!(
                rep.has_differences(),
                "AS3 closure this.x() vs x() must differ in {mode:?}: {rep:#?}"
            );
            assert_eq!(rep.summary.non_semantic_suppressed, 0, "{rep:#?}");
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

    for (l, r) in [(&with_this, &bare), (&bare, &with_this)] {
        let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
        assert!(
            rep.has_differences(),
            "nested AS3 closure this.x() vs x() must differ: {rep:#?}"
        );
        assert_eq!(rep.summary.non_semantic_suppressed, 0, "{rep:#?}");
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
        for (l, r) in [(&with_this, &bare), (&bare, &with_this)] {
            let rep = diff_swfs(l, r, &opts).unwrap();
            assert!(
                rep.has_differences(),
                "AS3 with(obj) this.x() vs x() must differ in {mode:?}: {rep:#?}"
            );
            assert_eq!(rep.summary.non_semantic_suppressed, 0, "{rep:#?}");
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
            for (l, r) in [(a, b), (b, a)] {
                let rep = diff_swfs(l, r, &opts).unwrap();
                assert!(
                    rep.has_differences(),
                    "{label} this.x() vs x() must differ in {mode:?}: {rep:#?}"
                );
                assert_eq!(rep.summary.non_semantic_suppressed, 0, "{label}: {rep:#?}");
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
            !rep.has_differences(),
            "unshadowed AS3 instance method this.x() vs x() should fold: {rep:#?}"
        );
        assert_eq!(rep.summary.non_semantic_suppressed, 1, "{rep:#?}");
    }

    // Shadow guard A7: parameter `x` shadows member `this.x`.
    let shadow_this = as3_shadowed_param_swf(true);
    let shadow_param = as3_shadowed_param_swf(false);
    for (l, r) in [(&shadow_this, &shadow_param), (&shadow_param, &shadow_this)] {
        let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
        assert!(
            rep.has_differences(),
            "shadowed param this.x vs x must differ: {rep:#?}"
        );
        assert_eq!(rep.summary.non_semantic_suppressed, 0, "{rep:#?}");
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
    }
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

    for (label, a, b) in [
        ("empty unknown tag added/removed", &base, &empty_unk),
        ("unknown tag added/removed", &base, &unk_a),
        ("unknown tag modified", &unk_a, &unk_b),
        ("second duplicate unknown tag modified", &dup_a, &dup_b),
    ] {
        for opts in [
            DiffOptions::default(),
            DiffOptions {
                kinds: [DiffKind::Swf].into(),
                ..Default::default()
            },
        ] {
            for (l, r) in [(a, b), (b, a)] {
                let rep = diff_swfs(l, r, &opts).unwrap();
                assert!(rep.has_differences(), "{label} must differ: {rep:#?}");
                assert!(
                    rep.swf.iter().any(|f| f.field.starts_with("unknown_tag.777")),
                    "{label} should report unknown_tag.777: {rep:#?}"
                );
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
        for (l, r) in [(a, b), (b, a)] {
            let rep = diff_swfs(l, r, &DiffOptions::default()).unwrap();
            assert!(rep.has_differences(), "{label} must differ: {rep:#?}");
            assert!(
                rep.assets.iter().any(|a| {
                    a.kind == Kind::Sprites && matches!(a.change, AssetChange::Modified { .. })
                }),
                "{label} must mark sprite modified: {rep:#?}"
            );
        }
    }

    // Symmetry guard C6: identical unknown tag on root and inside sprite reports zero differences.
    let both_same = single_frame_swf(vec![
        Tag::new(777, vec![4, 5, 6]),
        sprite_with_tags(1, vec![Tag::new(777, vec![1, 2])]),
    ]);
    let rep = diff_swfs(&both_same, &both_same, &DiffOptions::default()).unwrap();
    assert!(!rep.has_differences(), "identical unknown tags must not differ: {rep:#?}");
}
