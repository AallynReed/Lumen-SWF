//! Frame-event pairing: `addFrameScript(frame, handler)` registrations read from instance
//! initializers, compared across builds so that a handler moving between frames is reported
//! as a shift (with an approximate seconds figure when the two root frame rates agree)
//! instead of hiding inside the constructor hunk.

#[path = "support/swf_diff.rs"]
mod support;

use lumen::abc::{ns_kind, pool, Abc, Class, Instance, Script, Trait, TraitData};
use lumen::diff::{
    diff_swfs, write_json, write_stat, write_unified, CodeViewKind, DiffKind, DiffLine,
    DiffOptions, DiffReport, RenderOptions, ScriptChange, SemanticVerdict,
};
use lumen::export::Kind;
use lumen::tags::code;
use lumen::{Swf, Tag};
use support::method;

fn movie(frame_rate: f32, tags: Vec<Tag>) -> Swf {
    support::build_swf(10, frame_rate, 100, tags)
}

fn abc2_tag(abc: &Abc) -> Tag {
    support::do_abc2_tag_from_abc(0, b"", abc)
}

/// A one-class script whose instance initializer registers `handler` on `frame` via
/// `addFrameScript`. `prologue` is bytecode emitted before the registration arguments (e.g.
/// debug metadata or `super()`/`stop()` calls), and `extra_iinit` appends bytecode between the
/// frame and handler arguments. The handler is an empty method trait on the class.
fn frame_event_movie_with(
    frame_rate: f32,
    frame: i32,
    handler: &str,
    prologue: &[u8],
    extra_iinit: &[u8],
) -> Swf {
    configured_frame_event_movie("Hero", None, frame_rate, frame, handler, prologue, extra_iinit)
}

fn configured_frame_event_movie(
    class: &str,
    label: Option<&str>,
    frame_rate: f32,
    frame: i32,
    handler: &str,
    prologue: &[u8],
    extra_iinit: &[u8],
) -> Swf {
    let mut abc = Abc::empty();
    let script_init = method(&mut abc, &[0x47]);
    let cinit = method(&mut abc, &[0x47]);
    let iinit = method(&mut abc, &[0x47]);
    let label_idx = label.map(|label| pool::str_id(&mut abc, label));
    let on_enter = match label_idx {
        Some(index) => method(&mut abc, &[0x2c, index as u8, 0x29, 0x47]),
        None => method(&mut abc, &[0x47]),
    };
    let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "");
    let cls_qname = pool::qname(&mut abc, pkg, class);
    let handler_qname = pool::qname(&mut abc, pkg, handler);
    // addFrameScript(<frame>, Class.<handler>): findpropstrict addFrameScript;
    // pushbyte <frame>; getlex <handler>; callpropvoid addFrameScript 2.
    // The layout starts after any prologue and is patched below.
    let call_mn = pool::qname(&mut abc, pkg, "addFrameScript");
    let handler_mn = pool::qname(&mut abc, pkg, handler);
    let mut iinit_code = prologue.to_vec();
    let base = iinit_code.len();
    iinit_code.extend_from_slice(&[
        0x5d,
        0x00, // findpropstrict addFrameScript (multiname patched below)
        0x24,
        frame as u8, // pushbyte frame
    ]);
    iinit_code.extend_from_slice(extra_iinit);
    iinit_code.extend_from_slice(&[
        0x60,
        0x00, // getlex <handler> (multiname patched below)
        0x4f,
        0x00,
        0x02, // callpropvoid addFrameScript 2
        0x47, // returnvoid
    ]);
    let patch = base + extra_iinit.len();
    iinit_code[base + 1] = call_mn as u8;
    iinit_code[patch + 5] = handler_mn as u8;
    iinit_code[patch + 7] = call_mn as u8;
    abc.bodies[iinit].code = iinit_code;

    abc.instances.push(Instance {
        name: cls_qname,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit,
        traits: vec![Trait {
            name: handler_qname,
            attrs: 0,
            data: TraitData::Method {
                disp_id: 0,
                method: on_enter,
            },
            metadata: vec![],
        }],
    });
    abc.classes.push(Class {
        cinit,
        traits: vec![],
    });
    abc.scripts.push(Script {
        init: script_init,
        traits: vec![Trait {
            name: cls_qname,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    movie(frame_rate, vec![abc2_tag(&abc)])
}

fn labeled_frame_event_movie(
    class: &str,
    frame_rate: f32,
    frame: i32,
    handler: &str,
    label: Option<&str>,
) -> Swf {
    configured_frame_event_movie(class, label, frame_rate, frame, handler, &[], &[])
}

fn frame_event_movie(frame_rate: f32, frame: i32, handler: &str, extra_iinit: &[u8]) -> Swf {
    frame_event_movie_with(frame_rate, frame, handler, &[], extra_iinit)
}

fn scripts() -> DiffOptions {
    DiffOptions {
        kinds: [DiffKind::Export(Kind::Scripts)].into(),
        ..Default::default()
    }
}

fn shifts_of(report: &DiffReport) -> Vec<(String, i32, i32)> {
    report
        .scripts
        .iter()
        .flat_map(|s| {
            s.frame_event_shifts
                .iter()
                .map(move |sh| (sh.method.clone(), sh.old_frame, sh.new_frame))
        })
        .collect()
}

fn shifted_summary(report: &DiffReport) -> usize {
    report
        .semantic_summary(0)
        .groups
        .iter()
        .find(|g| g.label == "shifted frame events")
        .map(|g| g.total)
        .unwrap_or(0)
}

#[test]
fn movie_fixture_has_the_requested_100_root_frames() {
    let movie = frame_event_movie(24.0, 2, "onEnter", &[]);
    assert_eq!(movie.frame_count, 100);
    assert_eq!(movie.timeline.frame_count(), 100);
    assert_eq!(
        movie
            .timeline
            .tags
            .iter()
            .filter(|t| t.code == code::SHOW_FRAME)
            .count(),
        100,
        "the frame-event fixture must delimit all 100 root frames in the tag stream"
    );
}

/// An empty handler body with an optional event string constant. The class is separately named
/// from the package, so this helper can exercise a rebuild renaming both the class and handler.
// 1. A handler moved between frames while everything else stayed identical: exactly one
//    shift, and the constructor hunk is still present (the registration call itself moved).
#[test]
fn moved_frame_is_a_shift_and_the_hunk_stays() {
    let old = frame_event_movie(24.0, 2, "onEnter", &[]);
    let new = frame_event_movie(24.0, 7, "onEnter", &[]);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        shifts_of(&report),
        vec![("onEnter".into(), 3, 8)],
        "{report:#?}"
    );
    // The constructor still carries the changed call, so the script is Modified with a unit.
    let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
        panic!("{report:#?}");
    };
    assert!(
        units
            .iter()
            .any(|u| u.name.contains("instance initializer")),
        "{report:#?}"
    );
    assert_eq!(shifted_summary(&report), 1, "{report:#?}");
}

// 2. Mirror symmetry: reversing the sides swaps old/new in every shift.
#[test]
fn shifts_mirror_when_sides_swap() {
    let old = frame_event_movie(24.0, 2, "onEnter", &[]);
    let new = frame_event_movie(24.0, 7, "onEnter", &[]);
    let forward = diff_swfs(&old, &new, &scripts()).unwrap();
    let reverse = diff_swfs(&new, &old, &scripts()).unwrap();
    assert_eq!(
        shifts_of(&forward),
        vec![("onEnter".into(), 3, 8)],
        "{forward:#?}"
    );
    assert_eq!(
        shifts_of(&reverse),
        vec![("onEnter".into(), 8, 3)],
        "{reverse:#?}"
    );
}

// 3. Same frame on both sides: no shifts at all, no shifted frame events group.
#[test]
fn unchanged_registration_has_no_shifts() {
    let old = frame_event_movie(24.0, 3, "onEnter", &[]);
    let new = frame_event_movie(24.0, 3, "onEnter", &[]);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert!(shifts_of(&report).is_empty(), "{report:#?}");
    assert_eq!(shifted_summary(&report), 0, "{report:#?}");
}

// 4. An added registration (handler present only on the new side) is not a shift.
#[test]
fn added_registration_is_not_a_shift() {
    // A build whose initializer registers nothing at all.
    let none = {
        let mut abc = Abc::empty();
        let script_init = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        let iinit = method(&mut abc, &[0x47]);
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "");
        let cls_qname = pool::qname(&mut abc, pkg, "Hero");
        abc.instances.push(Instance {
            name: cls_qname,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![],
        });
        abc.classes.push(Class {
            cinit,
            traits: vec![],
        });
        abc.scripts.push(Script {
            init: script_init,
            traits: vec![Trait {
                name: cls_qname,
                attrs: 0,
                data: TraitData::Class {
                    slot_id: 0,
                    class: 0,
                },
                metadata: vec![],
            }],
        });
        movie(24.0, vec![abc2_tag(&abc)])
    };
    let registered = frame_event_movie(24.0, 3, "onEnter", &[]);
    let report = diff_swfs(&none, &registered, &scripts()).unwrap();
    assert!(
        shifts_of(&report).is_empty(),
        "one-sided registration cannot shift: {report:#?}"
    );
    assert_eq!(shifted_summary(&report), 0, "{report:#?}");
    // The one-sided registration must still surface as the real Hero script change: the
    // instance initializer gained the addFrameScript call and the new handler trait appeared.
    assert_eq!(report.scripts.len(), 1, "{report:#?}");
    assert_eq!(report.scripts[0].key, "Hero", "{report:#?}");
    assert_eq!(
        (report.summary.added, report.summary.removed, report.summary.modified),
        (0, 0, 1),
        "Hero stays a modified script: {report:#?}"
    );
    let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
        panic!("expected Modified Hero script: {report:#?}");
    };
    assert!(
        units.iter().any(|u| {
            u.name.contains("instance initializer")
                && matches!(u.verdict, SemanticVerdict::Changed { body: true, .. })
        }),
        "Hero's instance initializer body must be reported changed: {units:#?}"
    );
    assert!(
        units
            .iter()
            .any(|u| u.name.ends_with("onEnter") && u.verdict == SemanticVerdict::Added),
        "the newly registered onEnter handler must be reported added: {units:#?}"
    );
    let summary = report.semantic_summary(0);
    assert!(
        summary.groups.iter().any(|g| {
            g.label == "changed methods"
                && g.entries.iter().any(|e| e.contains("Hero instance initializer"))
        }),
        "semantic summary must show the changed Hero initializer: {summary:#?}"
    );
    assert!(
        summary.groups.iter().any(|g| {
            g.label == "added methods" && g.entries.iter().any(|e| e.contains("Hero onEnter"))
        }),
        "semantic summary must show the added Hero onEnter handler: {summary:#?}"
    );
}

// 5. Odd argument count in the call degrades the whole pack: no shift assertions, while a
//    healthy registration in the same fixture still yields its exact shift.
#[test]
fn odd_argument_count_degrades_to_no_assertions() {
    let old = frame_event_movie(24.0, 2, "onEnter", &[]);

    // Positive control: the healthy registration moving 2 -> 7 shifts exactly 3 -> 8.
    let healthy_moved = frame_event_movie(24.0, 7, "onEnter", &[]);
    let control = diff_swfs(&old, &healthy_moved, &scripts()).unwrap();
    assert_eq!(
        shifts_of(&control),
        vec![("onEnter".into(), 3, 8)],
        "healthy positive control must produce the correct shift: {control:#?}"
    );
    assert_eq!(shifted_summary(&control), 1, "{control:#?}");

    // The malformed variant registers the same handler on frame 7 normally and then makes a
    // second call with an odd argument count (frame, handler, frame). If the odd call were
    // silently dropped rather than degrading the pack, the healthy call would leak the 3 -> 8
    // shift. Its handler body also differs from the old side, so the pack degradation cannot
    // swallow the ordinary function diff.
    let mut abc = Abc::empty();
    let script_init = method(&mut abc, &[0x47]);
    let cinit = method(&mut abc, &[0x47]);
    let iinit = method(&mut abc, &[0x47]);
    let on_enter = method(&mut abc, &[0x24, 42, 0x48]);
    let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "");
    let cls_qname = pool::qname(&mut abc, pkg, "Hero");
    let handler_qname = pool::qname(&mut abc, pkg, "onEnter");
    let call_mn = pool::qname(&mut abc, pkg, "addFrameScript");
    abc.bodies[iinit].code = vec![
        0x5d,
        call_mn as u8,
        0x24,
        7,
        0x60,
        handler_qname as u8,
        0x4f,
        call_mn as u8,
        2,
        0x5d,
        call_mn as u8,
        0x24,
        7,
        0x60,
        handler_qname as u8,
        0x24,
        9,
        0x4f,
        call_mn as u8,
        3,
        0x47,
    ];
    abc.instances.push(Instance {
        name: cls_qname,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit,
        traits: vec![Trait {
            name: handler_qname,
            attrs: 0,
            data: TraitData::Method {
                disp_id: 0,
                method: on_enter,
            },
            metadata: vec![],
        }],
    });
    abc.classes.push(Class {
        cinit,
        traits: vec![],
    });
    abc.scripts.push(Script {
        init: script_init,
        traits: vec![Trait {
            name: cls_qname,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    let new = movie(24.0, vec![abc2_tag(&abc)]);

    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert!(
        shifts_of(&report).is_empty(),
        "odd argc must degrade the whole pack, suppressing even its healthy registration: {report:#?}"
    );
    assert_eq!(shifted_summary(&report), 0, "{report:#?}");
    assert!(report.has_differences(), "{report:#?}");
    assert_eq!(report.scripts.len(), 1, "{report:#?}");
    assert_eq!(report.scripts[0].key, "Hero", "{report:#?}");
    assert_eq!(
        (report.summary.added, report.summary.removed),
        (0, 0),
        "degrading frame events must not drop the normal class/function: {report:#?}"
    );
    let ScriptChange::Modified { structure, units } = &report.scripts[0].change else {
        panic!("expected Modified Hero script: {report:#?}");
    };
    assert!(structure.is_empty(), "{report:#?}");
    assert_eq!(
        units.iter().map(|u| (u.name.as_str(), u.verdict)).collect::<Vec<_>>(),
        [
            (
                "instance initializer",
                SemanticVerdict::Changed { signature: false, metadata: false, body: true }
            ),
            (
                "onEnter",
                SemanticVerdict::Changed { signature: false, metadata: false, body: true }
            ),
        ],
        "{report:#?}"
    );
    for unit in units {
        assert_eq!(unit.views.len(), 1, "{unit:#?}");
        assert_eq!(unit.views[0].kind, CodeViewKind::As, "{unit:#?}");
        assert!(
            unit.views[0].hunks.iter().any(|hunk| !hunk.lines.is_empty()),
            "degraded frame events must keep real hunks: {unit:#?}"
        );
    }
    let handler_lines: Vec<(char, &str)> = units[1].views[0]
        .hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .map(|line| match line {
            DiffLine::Context(text) => (' ', text.as_str()),
            DiffLine::Delete(text) => ('-', text.as_str()),
            DiffLine::Insert(text) => ('+', text.as_str()),
        })
        .collect();
    assert_eq!(
        handler_lines,
        vec![
            (' ', "signature method [attributes 0] () -> * [flags 00]"),
            ('+', "return 42;"),
        ],
        "the handler body edit must render its exact hunk lines"
    );
    assert_eq!(report.summary.modified, 1, "{report:#?}");
}

// 6. Two different handlers on the same frame: ambiguous order, no shift assertions. A healthy
//    third registration on another frame moves in the same pack, so dropping only the
//    conflicting pair would leak its shift.
#[test]
fn two_handlers_on_one_frame_degrade_to_no_assertions() {
    let make = |frame: u8,
                third_frame: u8,
                swap: bool,
                ambiguous: bool,
                third_body: &[u8]|
     -> Swf {
        let mut abc = Abc::empty();
        let script_init = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        let iinit = method(&mut abc, &[0x47]);
        let first = method(&mut abc, &[0x47]);
        let second_m = method(&mut abc, &[0x47]);
        let third_m = method(&mut abc, third_body);
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "");
        let cls_qname = pool::qname(&mut abc, pkg, "Hero");
        let first_qname = pool::qname(&mut abc, pkg, "first");
        let second_qname = pool::qname(&mut abc, pkg, "second");
        let third_qname = pool::qname(&mut abc, pkg, "third");
        let call_mn = pool::qname(&mut abc, pkg, "addFrameScript");
        let (a, b) = if swap {
            (first_qname, second_qname)
        } else {
            (second_qname, first_qname)
        };
        // Ambiguous: addFrameScript(frame, A, frame, B, third_frame, third).
        // Control:  addFrameScript(frame, A, third_frame, third) — no same-frame conflict.
        let mut code = vec![0x5d, call_mn as u8, 0x24, frame, 0x60, a as u8];
        if ambiguous {
            code.extend([0x24, frame, 0x60, b as u8]);
        }
        code.extend([
            0x24,
            third_frame,
            0x60,
            third_qname as u8,
            0x4f,
            call_mn as u8,
            if ambiguous { 6 } else { 4 },
            0x47,
        ]);
        abc.bodies[iinit].code = code;
        abc.instances.push(Instance {
            name: cls_qname,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits: vec![
                Trait {
                    name: first_qname,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: 0,
                        method: first,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: second_qname,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: 0,
                        method: second_m,
                    },
                    metadata: vec![],
                },
                Trait {
                    name: third_qname,
                    attrs: 0,
                    data: TraitData::Method {
                        disp_id: 0,
                        method: third_m,
                    },
                    metadata: vec![],
                },
            ],
        });
        abc.classes.push(Class {
            cinit,
            traits: vec![],
        });
        abc.scripts.push(Script {
            init: script_init,
            traits: vec![Trait {
                name: cls_qname,
                attrs: 0,
                data: TraitData::Class {
                    slot_id: 0,
                    class: 0,
                },
                metadata: vec![],
            }],
        });
        movie(24.0, vec![abc2_tag(&abc)])
    };

    // Positive control in the same fixture layout: without the same-frame conflict, both the
    // moved main handler and the moved third handler produce exact shifts.
    let control_old = make(2, 4, false, false, &[0x47]);
    let control_new = make(7, 9, false, false, &[0x47]);
    let control = diff_swfs(&control_old, &control_new, &scripts()).unwrap();
    assert_eq!(
        shifts_of(&control),
        vec![("second".into(), 3, 8), ("third".into(), 5, 10)],
        "healthy same-pack control must produce both shifts: {control:#?}"
    );
    assert_eq!(shifted_summary(&control), 2, "{control:#?}");

    // Negative: two different handlers on the same frame (frame 2 -> 7), with the healthy
    // third handler moved 4 -> 9 and its body changed.
    let old = make(2, 4, false, true, &[0x24, 1, 0x48]);
    let new = make(7, 9, true, true, &[0x24, 2, 0x48]);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert!(
        shifts_of(&report).is_empty(),
        "same frame with two handlers is ambiguous and must suppress the healthy third shift: {report:#?}"
    );
    assert_eq!(shifted_summary(&report), 0, "{report:#?}");
    assert!(report.has_differences(), "{report:#?}");
    assert_eq!(report.scripts.len(), 1, "{report:#?}");
    assert_eq!(
        (report.summary.added, report.summary.removed),
        (0, 0),
        "degrading frame events must not drop the class or its functions: {report:#?}"
    );
    let ScriptChange::Modified { structure, units } = &report.scripts[0].change else {
        panic!("expected Modified Hero script: {report:#?}");
    };
    assert!(structure.is_empty(), "{report:#?}");
    assert_eq!(
        units.iter().map(|u| (u.name.as_str(), u.verdict)).collect::<Vec<_>>(),
        [
            (
                "instance initializer",
                SemanticVerdict::Changed { signature: false, metadata: false, body: true }
            ),
            (
                "third",
                SemanticVerdict::Changed { signature: false, metadata: false, body: true }
            ),
        ],
        "{report:#?}"
    );
    for unit in units {
        assert_eq!(unit.views.len(), 1, "{unit:#?}");
        assert_eq!(unit.views[0].kind, CodeViewKind::As, "{unit:#?}");
        assert!(
            unit.views[0].hunks.iter().any(|hunk| !hunk.lines.is_empty()),
            "degraded frame events must keep real hunks: {unit:#?}"
        );
    }
    let third_lines: Vec<(char, &str)> = units[1].views[0]
        .hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .map(|line| match line {
            DiffLine::Context(text) => (' ', text.as_str()),
            DiffLine::Delete(text) => ('-', text.as_str()),
            DiffLine::Insert(text) => ('+', text.as_str()),
        })
        .collect();
    assert!(
        third_lines.contains(&('-', "return 1;")) && third_lines.contains(&('+', "return 2;")),
        "{third_lines:?}"
    );
    assert_eq!(report.summary.modified, 1, "{report:#?}");
}

// 6b. Namespace-qualified handlers: two instance traits with the same local name in
//     different namespaces are distinct handlers. The registration targets ns2::onEnter
//     only; its frame move must surface as a shift whose label keeps that namespace
//     qualification instead of colliding with ns1::onEnter.
#[test]
fn namespace_qualified_handlers_keep_their_qualification_in_shifts() {
    let make = |frame: u8, swap_traits: bool| {
        let mut abc = Abc::empty();
        let script_init = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        let iinit = method(&mut abc, &[0x47]);
        let ns1_m = method(&mut abc, &[0x24, 1, 0x48]);
        let ns2_m = method(&mut abc, &[0x24, 2, 0x48]);
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "");
        let ns1 = pool::ns(&mut abc, ns_kind::NAMESPACE, "ns1");
        let ns2 = pool::ns(&mut abc, ns_kind::NAMESPACE, "ns2");
        let cls = pool::qname(&mut abc, pkg, "Hero");
        let h1 = pool::qname(&mut abc, ns1, "onEnter");
        let h2 = pool::qname(&mut abc, ns2, "onEnter");
        let call_mn = pool::qname(&mut abc, pkg, "addFrameScript");
        let t1 = Trait {
            name: h1,
            attrs: 0,
            data: TraitData::Method { disp_id: 0, method: ns1_m },
            metadata: vec![],
        };
        let t2 = Trait {
            name: h2,
            attrs: 0,
            data: TraitData::Method { disp_id: 0, method: ns2_m },
            metadata: vec![],
        };
        let traits = if swap_traits { vec![t2, t1] } else { vec![t1, t2] };
        // Register the ns2 QName explicitly: getlex h2.
        abc.bodies[iinit].code = vec![
            0x5d, call_mn as u8, 0x24, frame, 0x60, h2 as u8, 0x4f, call_mn as u8, 2, 0x47,
        ];
        abc.instances.push(Instance {
            name: cls,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits,
        });
        abc.classes.push(Class { cinit, traits: vec![] });
        abc.scripts.push(Script {
            init: script_init,
            traits: vec![Trait {
                name: cls,
                attrs: 0,
                data: TraitData::Class { slot_id: 0, class: 0 },
                metadata: vec![],
            }],
        });
        movie(24.0, vec![abc2_tag(&abc)])
    };
    let old = make(2, false);
    let new = make(7, true);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        shifts_of(&report),
        vec![("ns2::onEnter".into(), 3, 8)],
        "the ns2-qualified handler must shift without colliding with ns1::onEnter: {report:#?}"
    );
    assert_eq!(shifted_summary(&report), 1, "{report:#?}");
}

// 6c. Accessor handlers: a getter trait names a frame handler the same way a method trait
//     does. With both the getter and setter of the same property declared, an
//     addFrameScript argument reading the property resolves to the getter, so the frame
//     move must still produce a shift and must not degrade the pack as an ambiguous handler.
#[test]
fn accessor_handler_resolves_to_getter_and_shifts() {
    let make = |frame: u8, swap_accessors: bool| {
        let mut abc = Abc::empty();
        let script_init = method(&mut abc, &[0x47]);
        let cinit = method(&mut abc, &[0x47]);
        let iinit = method(&mut abc, &[0x47]);
        let getter_body = method(&mut abc, &[0x24, 7, 0x48]);
        let setter_body = method(&mut abc, &[0x47]);
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "");
        let cls = pool::qname(&mut abc, pkg, "Hero");
        let prop = pool::qname(&mut abc, pkg, "onEnter");
        let call_mn = pool::qname(&mut abc, pkg, "addFrameScript");
        let get_t = Trait {
            name: prop,
            attrs: 0,
            data: TraitData::Getter { disp_id: 0, method: getter_body },
            metadata: vec![],
        };
        let set_t = Trait {
            name: prop,
            attrs: 0,
            data: TraitData::Setter { disp_id: 0, method: setter_body },
            metadata: vec![],
        };
        let traits = if swap_accessors { vec![set_t, get_t] } else { vec![get_t, set_t] };
        abc.bodies[iinit].code = vec![
            0x5d, call_mn as u8, 0x24, frame, 0x60, prop as u8, 0x4f, call_mn as u8, 2, 0x47,
        ];
        abc.instances.push(Instance {
            name: cls,
            super_name: 0,
            flags: 0,
            protected_ns: 0,
            interfaces: vec![],
            iinit,
            traits,
        });
        abc.classes.push(Class { cinit, traits: vec![] });
        abc.scripts.push(Script {
            init: script_init,
            traits: vec![Trait {
                name: cls,
                attrs: 0,
                data: TraitData::Class { slot_id: 0, class: 0 },
                metadata: vec![],
            }],
        });
        movie(24.0, vec![abc2_tag(&abc)])
    };
    let old = make(2, false);
    let new = make(7, true);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        shifts_of(&report),
        vec![("onEnter".into(), 3, 8)],
        "getter handler must shift, not degrade as an ambiguous getter/setter pair: {report:#?}"
    );
    assert_eq!(shifted_summary(&report), 1, "{report:#?}");
}

// 7. A custom (non-generated) handler rename stays semantic even when its frame moves too
//    and its body is identical: custom handlers pair by name, never by body hash.
#[test]
fn renamed_handler_is_semantic_not_a_shift() {
    let old = frame_event_movie(24.0, 2, "first", &[]);
    let new = frame_event_movie(24.0, 7, "second", &[]);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert!(
        shifts_of(&report).is_empty(),
        "renamed custom handler must not pair into a shift even when frame moves: {report:#?}"
    );
    assert_eq!(report.scripts.len(), 1, "{report:#?}");
    assert_eq!(report.scripts[0].key, "Hero", "{report:#?}");
    let ScriptChange::Modified { structure, units } = &report.scripts[0].change else {
        panic!("expected Modified Hero script: {report:#?}");
    };
    assert!(structure.is_empty(), "{report:#?}");
    assert_eq!(
        units.iter().map(|u| (u.name.as_str(), u.verdict)).collect::<Vec<_>>(),
        [
            ("first", SemanticVerdict::Removed),
            (
                "instance initializer",
                SemanticVerdict::Changed { signature: false, metadata: false, body: true }
            ),
            ("second", SemanticVerdict::Added),
        ],
        "{report:#?}"
    );
    for unit in units {
        assert_eq!(unit.views.len(), 1, "{unit:#?}");
        assert_eq!(unit.views[0].kind, CodeViewKind::As, "{unit:#?}");
        assert!(!unit.views[0].hunks.is_empty(), "{unit:#?}");
    }
    let initializer = &units[1];
    let initializer_lines: Vec<(char, &str)> = initializer.views[0]
        .hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .map(|line| match line {
            DiffLine::Context(text) => (' ', text.as_str()),
            DiffLine::Delete(text) => ('-', text.as_str()),
            DiffLine::Insert(text) => ('+', text.as_str()),
        })
        .collect();
    assert!(
        initializer_lines.contains(&('-', "addFrameScript(2,first);"))
            && initializer_lines.contains(&('+', "addFrameScript(7,second);")),
        "{initializer:#?}"
    );
    assert_eq!(report.summary.modified, 1, "{report:#?}");
    assert_eq!(
        (report.summary.added, report.summary.removed, report.summary.renamed),
        (0, 0, 0),
        "{report:#?}"
    );
}

// 8. The seconds figure appears on the rendered line when both root frame rates agree.
#[test]
fn render_line_carries_seconds_when_rates_agree() {
    let old = frame_event_movie(24.0, 2, "onEnter", &[]);
    let new = frame_event_movie(24.0, 36, "onEnter", &[]);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        report.scripts[0].frame_event_shifts[0].root_frame_rate,
        Some(6144),
        "{report:#?}"
    );
    let mut text = Vec::new();
    write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
    let text = String::from_utf8(text).unwrap();
    // 34 frames at 24 fps = 1.417s; the line sits before the structure fields.
    assert!(
        text.contains("frame event Hero: 3 -> 37 (~1.417s @ 24.00fps root timeline) [onEnter]"),
        "{text}"
    );
    // The semantic summary group names the shift too.
    let mut stat = Vec::new();
    write_stat(&report, &mut stat, &RenderOptions::default()).unwrap();
    let stat = String::from_utf8(stat).unwrap();
    assert!(stat.contains("shifted frame events (1)"), "{stat}");
    assert!(stat.contains("Hero: onEnter (3 -> 37)"), "{stat}");
}

// 9. Unequal root frame rates: the bare frame numbers render, no seconds figure.
#[test]
fn render_line_has_no_seconds_when_rates_differ() {
    let old = frame_event_movie(24.0, 2, "onEnter", &[]);
    let new = frame_event_movie(30.0, 36, "onEnter", &[]);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        report.scripts[0].frame_event_shifts[0].root_frame_rate, None,
        "{report:#?}"
    );
    let mut text = Vec::new();
    write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("frame event Hero: 3 -> 37"), "{text}");
    assert!(
        !text.contains("root timeline"),
        "no seconds figure when rates disagree: {text}"
    );
}

// 10. A zero frame rate cannot divide: no seconds figure even when the rates agree at 0.
#[test]
fn zero_frame_rate_has_no_seconds() {
    let old = frame_event_movie(0.0, 2, "onEnter", &[]);
    let new = frame_event_movie(0.0, 7, "onEnter", &[]);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        report.scripts[0].frame_event_shifts[0].root_frame_rate, None,
        "{report:#?}"
    );
    let mut text = Vec::new();
    write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("frame event Hero: 3 -> 8"), "{text}");
    assert!(!text.contains("root timeline"), "{text}");
}

// 11. Calls a real constructor makes before the registration (`getlocal0; constructsuper 0`)
//     are not registrations and must not degrade the pack.
#[test]
fn constructor_calls_before_the_registration_do_not_degrade() {
    let prologue = [0xd0, 0x49, 0x00]; // getlocal0; constructsuper 0
    let old = frame_event_movie_with(24.0, 2, "onEnter", &prologue, &[]);
    let new = frame_event_movie_with(24.0, 7, "onEnter", &prologue, &[]);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        shifts_of(&report),
        vec![("onEnter".into(), 3, 8)],
        "{report:#?}"
    );
}

/// A one-class script whose initializer registers `handler` on `frame`, where the handler
/// body names exactly one string constant —the shape of a generated frame handler that
/// dispatches `new Event("ATTACK_HIT", true)`.
fn labeled_frame_movie(frame_rate: f32, frame: i32, handler: &str, label: &str) -> Swf {
    labeled_frame_event_movie("Hero", frame_rate, frame, handler, Some(label))
}

// 12. A rebuild that renumbers the frames and renames the generated handler (`frame30` ->
//     `frame64`) still pairs the two registrations by their identical handler body, and the
//     shift is labelled with the event the body names.
#[test]
fn renamed_generated_handler_pairs_by_body_and_shows_the_event_label() {
    let old = labeled_frame_movie(24.0, 29, "frame30", "ATTACK_HIT");
    let new = labeled_frame_movie(24.0, 63, "frame64", "ATTACK_HIT");
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        shifts_of(&report),
        vec![("ATTACK_HIT".into(), 30, 64)],
        "{report:#?}"
    );
    let mut text = Vec::new();
    write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(
        text.contains("frame event Hero: 30 -> 64 (~1.417s @ 24.00fps root timeline) [ATTACK_HIT]"),
        "{text}"
    );
    let mut stat = Vec::new();
    write_stat(&report, &mut stat, &RenderOptions::default()).unwrap();
    let stat = String::from_utf8(stat).unwrap();
    assert!(stat.contains("shifted frame events (1)"), "{stat}");
    assert!(stat.contains("Hero: ATTACK_HIT (30 -> 64)"), "{stat}");
}

// 13. Renamed generated handlers with no event label pair by body and fall back to the
//     old -> new handler names in the label slot.
#[test]
fn renamed_generated_handler_without_a_label_shows_both_names() {
    let old = frame_event_movie(24.0, 29, "frame30", &[]);
    let new = frame_event_movie(24.0, 63, "frame64", &[]);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        shifts_of(&report),
        vec![("frame30 -> frame64".into(), 30, 64)],
        "{report:#?}"
    );
    let mut text = Vec::new();
    write_unified(&report, &mut text, &RenderOptions::default()).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(
        text.contains(
            "frame event Hero: 30 -> 64 (~1.417s @ 24.00fps root timeline) [frame30 -> frame64]"
        ),
        "{text}"
    );
}

// 14. Debug instructions between argument producers do not change the registration.
#[test]
fn debug_instructions_between_frame_arguments_do_not_degrade() {
    let prologue = [0xef, 0x01, 0x00, 0x00, 0x00, 0x02];
    let extra = [0xf0, 0x01, 0xf1, 0x00];
    let old = frame_event_movie_with(24.0, 2, "onEnter", &prologue, &extra);
    let new = frame_event_movie_with(24.0, 7, "onEnter", &prologue, &extra);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    assert_eq!(
        shifts_of(&report),
        vec![("onEnter".into(), 3, 8)],
        "{report:#?}"
    );
}

// 15. Both names remain visible when a rebuild renames the class as well as its generated
//     `frame<N>` handler. Reversing the comparison mirrors the shift in both fields.
#[test]
fn renamed_generated_class_shows_both_names() {
    let old = labeled_frame_event_movie("Old_Hero", 24.0, 29, "frame30", None);
    let new = labeled_frame_event_movie("New_Hero", 24.0, 63, "frame64", None);
    let forward = diff_swfs(&old, &new, &scripts()).unwrap();
    let shift = &forward.scripts[0].frame_event_shifts[0];
    assert_eq!(shift.class, "Old_Hero -> New_Hero", "{forward:#?}");
    assert_eq!(shift.method, "frame30 -> frame64", "{forward:#?}");
    assert_eq!((shift.old_frame, shift.new_frame), (30, 64));

    let mut text = Vec::new();
    write_unified(&forward, &mut text, &RenderOptions::default()).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(
        text.contains("frame event Old_Hero -> New_Hero: 30 -> 64"),
        "{text}"
    );
    let mut stat = Vec::new();
    write_stat(&forward, &mut stat, &RenderOptions::default()).unwrap();
    let stat = String::from_utf8(stat).unwrap();
    assert!(
        stat.contains("Old_Hero -> New_Hero: frame30 -> frame64 (30 -> 64)"),
        "{stat}"
    );

    let reverse = diff_swfs(&new, &old, &scripts()).unwrap();
    let shift = &reverse.scripts[0].frame_event_shifts[0];
    assert_eq!(shift.class, "New_Hero -> Old_Hero", "{reverse:#?}");
    assert_eq!(shift.method, "frame64 -> frame30", "{reverse:#?}");
    assert_eq!((shift.old_frame, shift.new_frame), (64, 30));
}

fn encode_u30(out: &mut Vec<u8>, mut value: u32) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// A one-class `Hero` movie whose constructor registers `onEnter` using the exact
/// `frame_producer` bytes before `getlex onEnter; callpropvoid addFrameScript 2`. All pool
/// references use canonical u30 encoding, so the frame literal is the only variable part.
fn encoded_frame_event_movie(frame_rate: f32, frame_producer: &[u8]) -> Swf {
    let mut abc = Abc::empty();
    let script_init = method(&mut abc, &[0x47]);
    let cinit = method(&mut abc, &[0x47]);
    let iinit = method(&mut abc, &[0x47]);
    let on_enter = method(&mut abc, &[0x47]);
    let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "");
    let cls_qname = pool::qname(&mut abc, pkg, "Hero");
    let handler_qname = pool::qname(&mut abc, pkg, "onEnter");
    let call_mn = pool::qname(&mut abc, pkg, "addFrameScript");
    let mut code = vec![0x5d];
    encode_u30(&mut code, call_mn as u32);
    code.extend_from_slice(frame_producer);
    code.push(0x60);
    encode_u30(&mut code, handler_qname as u32);
    code.push(0x4f);
    encode_u30(&mut code, call_mn as u32);
    code.push(2);
    code.push(0x47);
    abc.bodies[iinit].code = code;
    abc.instances.push(Instance {
        name: cls_qname,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit,
        traits: vec![Trait {
            name: handler_qname,
            attrs: 0,
            data: TraitData::Method {
                disp_id: 0,
                method: on_enter,
            },
            metadata: vec![],
        }],
    });
    abc.classes.push(Class {
        cinit,
        traits: vec![],
    });
    abc.scripts.push(Script {
        init: script_init,
        traits: vec![Trait {
            name: cls_qname,
            attrs: 0,
            data: TraitData::Class {
                slot_id: 0,
                class: 0,
            },
            metadata: vec![],
        }],
    });
    movie(frame_rate, vec![abc2_tag(&abc)])
}

fn assert_constructor_changed(report: &DiffReport) {
    assert_eq!(report.scripts.len(), 1, "{report:#?}");
    assert_eq!(report.scripts[0].key, "Hero", "{report:#?}");
    let ScriptChange::Modified { units, .. } = &report.scripts[0].change else {
        panic!("expected Modified Hero script: {report:#?}");
    };
    assert_eq!(units.len(), 1, "only the constructor changed: {report:#?}");
    let unit = &units[0];
    assert!(unit.name.contains("instance initializer"), "{report:#?}");
    assert_eq!(
        unit.verdict,
        SemanticVerdict::Changed {
            signature: false,
            metadata: false,
            body: true
        },
        "{report:#?}"
    );
    assert!(!unit.views.is_empty(), "{report:#?}");
    assert!(
        unit.views
            .iter()
            .any(|view| view.hunks.iter().any(|hunk| !hunk.lines.is_empty())),
        "the constructor change must render a non-empty hunk: {report:#?}"
    );
}

#[test]
fn pushbyte_and_pushshort_frame_literal_boundaries_are_read_exactly() {
    let old = frame_event_movie(24.0, 2, "onEnter", &[]);
    // bytes for pushshort/u30 boundaries:
    // 127 = 0x7f; 128 = 0x80 0x01; 32767 = 0xff 0xff 0x01.
    let cases: [(&str, Vec<u8>, i32); 4] = [
        ("pushbyte 127", vec![0x24, 0x7f], 128),
        ("pushshort 127", vec![0x25, 0x7f], 128),
        ("pushshort 128", vec![0x25, 0x80, 0x01], 129),
        ("pushshort 32767", vec![0x25, 0xff, 0xff, 0x01], 32768),
    ];
    for (label, producer, expected_frame) in cases {
        let new = encoded_frame_event_movie(24.0, &producer);
        let report = diff_swfs(&old, &new, &scripts()).unwrap();
        assert_eq!(
            shifts_of(&report),
            vec![("onEnter".into(), 3, expected_frame)],
            "{label}: {report:#?}"
        );
        assert_eq!(shifted_summary(&report), 1, "{label}: {report:#?}");
        assert_constructor_changed(&report);
    }
}

#[test]
fn invalid_pushbyte_and_pushshort_frame_literals_degrade_without_shifts() {
    let old = frame_event_movie(24.0, 2, "onEnter", &[]);
    // pushbyte 128 is not encodable as a positive signed byte; 0x80 decodes as -128, 0xff
    // as -1. pushshort 32768 and 65535 sign-extend negative, and a missing operand cannot be
    // vouched for. Every invalid producer degrades the whole pack instead of leaking a shift.
    let invalid: [(&str, &[u8]); 5] = [
        ("pushbyte 128 (signed -128)", &[0x24, 0x80]),
        ("pushbyte 0xff (signed -1)", &[0x24, 0xff]),
        ("pushshort 32768 (signed -32768)", &[0x25, 0x80, 0x80, 0x02]),
        ("pushshort 65535 (signed -1)", &[0x25, 0xff, 0xff, 0x03]),
        ("pushshort missing operand", &[0x25]),
    ];
    for (label, producer) in invalid {
        let new = encoded_frame_event_movie(24.0, producer);
        let report = diff_swfs(&old, &new, &scripts()).unwrap();
        assert!(
            shifts_of(&report).is_empty(),
            "{label} must degrade frame events: {report:#?}"
        );
        assert_eq!(shifted_summary(&report), 0, "{label}: {report:#?}");
        assert_constructor_changed(&report);
    }
}

// 16. Lock the JSON contract: `addFrameScript(2, ...)` -> `addFrameScript(7, ...)` emits
//     one-based timeline frames `old_frame: 3` and `new_frame: 8` in both report and JSON.
#[test]
fn json_output_locks_one_based_frame_numbers() {
    let old = frame_event_movie(24.0, 2, "onEnter", &[]);
    let new = frame_event_movie(24.0, 7, "onEnter", &[]);
    let report = diff_swfs(&old, &new, &scripts()).unwrap();
    let shift = &report.scripts[0].frame_event_shifts[0];
    assert_eq!((shift.old_frame, shift.new_frame), (3, 8));

    let mut json_bytes = Vec::new();
    write_json(&report, &mut json_bytes, &RenderOptions::default()).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
    let json_shift = &json["scripts"][0]["frame_event_shifts"][0];
    assert_eq!(json_shift["old_frame"], serde_json::json!(3), "{json}");
    assert_eq!(json_shift["new_frame"], serde_json::json!(8), "{json}");
    assert_eq!(json_shift["method"], serde_json::json!("onEnter"), "{json}");
}
