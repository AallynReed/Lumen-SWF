//! Shared fixtures for the public-API examples and their acceptance tests.
//!
//! Each fixture is a real, serializable SWF built through the crate's own public types, so the
//! examples and the tests exercise exactly the bytes a consumer would hand the API.

#![allow(dead_code)]

use lumen::abc::pool::{ns, qname, str_id};
use lumen::abc::{
    method_flags, ns_kind, trait_attr, Abc, Class, Instance, Metadata, MethodBody, MethodInfo,
    Script, Trait, TraitData, ValueKind,
};
use lumen::tags::{code, Tag};
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf};

/// One SWF with one ABC: a class `Greeting` plus the package slot `message`, whose script
/// initializer assigns the slot a closure, so the declaration initializer moves out of the
/// initializer's converted body.
pub fn greeting_swf() -> Swf {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let pkg = ns(&mut abc, ns_kind::PACKAGE, "");
    let class_name = qname(&mut abc, pkg, "Greeting");
    let slot_name = qname(&mut abc, pkg, "message");
    let hi = str_id(&mut abc, "hi");
    assert!(hi < 128, "the fixture keeps operand encodings single-byte");

    // Method 0: the script initializer, `message = function() { return "hi"; }`.
    let init = simple_method(&mut abc);
    set_body(
        &mut abc,
        init,
        vec![0xD0, 0x30, 0x64, 0x40, 0x01, 0x6D, 0x01, 0x47], // getlocal0; pushscope; getglobalscope; newfunction 1; setslot 1; returnvoid
    );
    // Method 1: the closure body, `return "hi";`.
    let closure = simple_method(&mut abc);
    set_body(
        &mut abc,
        closure,
        vec![0xD0, 0x30, 0x2C, hi as u8, 0x48], // getlocal0; pushscope; pushstring "hi"; returnvalue
    );
    // Methods 2/3: the class iinit/cinit.
    let iinit = simple_method(&mut abc);
    set_body(&mut abc, iinit, vec![0xD0, 0x30, 0x47]); // getlocal0; pushscope; returnvoid
    let cinit = simple_method(&mut abc);
    set_body(&mut abc, cinit, vec![0xD0, 0x30, 0x47]);

    let class = abc.instances.len();
    abc.instances.push(Instance {
        name: class_name,
        super_name: 0,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit,
        traits: vec![],
    });
    abc.classes.push(Class { cinit, traits: vec![] });

    abc.scripts.push(Script {
        init,
        traits: vec![
            Trait {
                name: slot_name,
                attrs: 0,
                data: TraitData::Slot { slot_id: 1, type_name: 0, value: None },
                metadata: vec![],
            },
            Trait {
                name: class_name,
                attrs: 0,
                data: TraitData::Class { slot_id: 2, class },
                metadata: vec![],
            },
        ],
    });

    let mut swf = Swf::new(
        10,
        Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        vec![Tag::new(code::SHOW_FRAME, vec![]), Tag::new(code::END, vec![])],
    );
    insert_abc_tag(&mut swf, "example", abc);
    parse_saved(swf)
}

fn simple_method(abc: &mut Abc) -> usize {
    let m = abc.methods.len();
    abc.methods.push(MethodInfo {
        param_types: vec![],
        return_type: 0,
        name: 0,
        flags: 0,
        optional: vec![],
        param_names: vec![],
    });
    m
}

fn set_body(abc: &mut Abc, method: usize, code: Vec<u8>) {
    abc.bodies.push(MethodBody {
        method,
        max_stack: 2,
        max_regs: 1,
        init_scope_depth: 0,
        max_scope_depth: 1,
        code,
        exceptions: vec![],
        traits: vec![],
    });
}

fn insert_abc_tag(swf: &mut Swf, name: &str, abc: Abc) {
    let mut tag_body = Vec::new();
    tag_body.extend_from_slice(&0u32.to_le_bytes());
    tag_body.extend_from_slice(name.as_bytes());
    tag_body.push(0);
    tag_body.extend_from_slice(&abc.to_bytes());
    let at = swf
        .timeline
        .tags
        .iter()
        .position(|t| t.code == code::END)
        .expect("fixture has an End tag");
    swf.insert_tag(&[at], Tag::new(code::DO_ABC2, tag_body))
        .expect("fixture tag insertion succeeds");
}

fn parse_saved(swf: Swf) -> Swf {
    let data = swf
        .save(&SaveOptions { compression: Compression::None, encrypt: false })
        .unwrap();
    Swf::parse(&data).expect("the fixture SWF parses")
}

fn add_method(
    abc: &mut Abc,
    params: Vec<usize>,
    returns: usize,
    default: Option<usize>,
    code: Vec<u8>,
) -> usize {
    let method = abc.methods.len();
    abc.methods.push(MethodInfo {
        flags: if default.is_some() {
            method_flags::HAS_OPTIONAL
        } else {
            0
        },
        param_types: params,
        return_type: returns,
        name: 0,
        optional: default
            .into_iter()
            .map(|index| ValueKind { index, kind: 1 })
            .collect(),
        param_names: Vec::new(),
    });
    abc.bodies.push(MethodBody {
        method,
        max_stack: 2,
        max_regs: 2,
        init_scope_depth: 0,
        max_scope_depth: 1,
        code,
        exceptions: Vec::new(),
        traits: Vec::new(),
    });
    method
}

/// One ABC holding one class whose members probe each compared dimension. `new` flips exactly
/// the values the diff example must detect: a return type, a default value, a metadata value,
/// a closure's string literal. `fixture` picks the small member set (with the named probes)
/// over the bulk padding set that only feeds the batch thresholds.
///
/// `plain` carries `attrs = METADATA` on both sides; `sealed` (`FINAL`) and `overridden`
/// (`OVERRIDE`) exist on both sides too, so an attrs flip between two *identical* declarations
/// renames the symbol and reads Deleted/Added rather than Modified.
pub fn class_abc(namespace: &str, class: &str, new: bool, fixture: bool) -> Abc {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    // Swap two actually used strings. QName and string operands are rebuilt against the new pool.
    let (sample, default) = if new {
        let b = str_id(&mut abc, "default");
        (str_id(&mut abc, "sample"), b)
    } else {
        let a = str_id(&mut abc, "sample");
        (a, str_id(&mut abc, "default"))
    };
    let pkg = ns(&mut abc, ns_kind::PACKAGE, namespace);
    let public = ns(&mut abc, ns_kind::PACKAGE, "");
    let name = qname(&mut abc, pkg, class);
    let string = qname(&mut abc, public, "String");
    let object = qname(&mut abc, public, "Object");
    let init = vec![0xd0, 0x30, 0x47]; // getlocal0; pushscope; returnvoid
    let (script, iinit, cinit) = (
        add_method(&mut abc, vec![], 0, None, init.clone()),
        add_method(&mut abc, vec![], 0, None, init.clone()),
        add_method(&mut abc, vec![], 0, None, init),
    );
    let metadata_name = str_id(&mut abc, "Probe");
    let metadata_key = str_id(&mut abc, "value");
    abc.metadata.push(Metadata {
        name: metadata_name,
        keys: vec![metadata_key],
        values: vec![sample],
    });
    abc.metadata.push(Metadata {
        name: metadata_name,
        keys: vec![metadata_key],
        values: vec![if new { default } else { sample }],
    });
    let mut members = Vec::new();
    let names: Vec<String> = if fixture {
        [
            "pool", "signature", "default", "metadata", "closure", "closureSignature", "sealed", "overridden", "plain",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    } else {
        (0..17).map(|i| format!("member{i}")).collect()
    };
    for member in names {
        let member_name = qname(&mut abc, public, &member);
        let (params, returns, default, code) = if matches!(member.as_str(), "closure" | "closureSignature") {
            let signature_only = member == "closureSignature";
            let literal = str_id(&mut abc, if signature_only { "same" } else if new { "after" } else { "before" });
            let closure = add_method(
                &mut abc,
                vec![],
                if signature_only && new { object } else { string },
                None,
                vec![0xd0, 0x30, 0x2c, u8::try_from(literal).unwrap(), 0x48],
            );
            (
                Vec::new(),
                object,
                None,
                vec![0xd0, 0x30, 0x40, u8::try_from(closure).unwrap(), 0x48],
            )
        } else {
            let returns = if member == "signature" && new {
                object
            } else {
                string
            };
            (
                vec![string],
                returns,
                Some(if member == "default" && new { sample } else { default }),
                vec![0xd0, 0x30, 0x2c, u8::try_from(sample).unwrap(), 0x48],
            )
        };
        let method = add_method(&mut abc, params, returns, default, code);
        // `sealed`/`overridden` carry their final/override bits only on the new side: the same
        // QName with flipped attrs renames the Symbol, so the old trait reads Deleted and the
        // new one Added — the attrs-only identity flip, with byte-identical signature and body
        // (every other compared dimension false). `plain` keeps METADATA on both sides as the
        // unchanged control.
        let attrs =
            trait_attr::METADATA | if new {
                match member.as_str() {
                    "sealed" => trait_attr::FINAL,
                    "overridden" => trait_attr::OVERRIDE,
                    _ => 0,
                }
            } else {
                0
            };
        members.push(Trait {
            name: member_name,
            attrs,
            data: TraitData::Method { disp_id: 0, method },
            metadata: vec![usize::from(member == "metadata")],
        });
    }
    push_class(&mut abc, name, object, iinit, cinit, script, members);
    abc
}

/// A stable class both fixture versions share with identical members: the anchor for the
/// unchanged signature/body verdicts.
pub fn stable_abc() -> Abc {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let pkg = ns(&mut abc, ns_kind::PACKAGE, "gamma");
    let public = ns(&mut abc, ns_kind::PACKAGE, "");
    let name = qname(&mut abc, pkg, "Anchor");
    let string = qname(&mut abc, public, "String");
    let object = qname(&mut abc, public, "Object");
    let init = vec![0xd0, 0x30, 0x47];
    let (script, iinit, cinit) = (
        add_method(&mut abc, vec![], 0, None, init.clone()),
        add_method(&mut abc, vec![], 0, None, init.clone()),
        add_method(&mut abc, vec![], 0, None, init),
    );
    let mut members = Vec::new();
    for member in ["body", "signature", "closure"] {
        let member_name = qname(&mut abc, public, member);
        let (params, returns, default, code) = if member == "closure" {
            let literal = str_id(&mut abc, "still");
            let closure = add_method(
                &mut abc,
                vec![],
                string,
                None,
                vec![0xd0, 0x30, 0x2c, u8::try_from(literal).unwrap(), 0x48],
            );
            (
                Vec::new(),
                object,
                None,
                vec![0xd0, 0x30, 0x40, u8::try_from(closure).unwrap(), 0x48],
            )
        } else {
            (
                vec![string],
                string,
                None,
                vec![0xd0, 0x30, 0x2c, u8::try_from(str_id(&mut abc, "stable")).unwrap(), 0x48],
            )
        };
        let method = add_method(&mut abc, params, returns, default, code);
        members.push(Trait {
            name: member_name,
            attrs: 0,
            data: TraitData::Method { disp_id: 0, method },
            metadata: vec![],
        });
    }
    push_class(&mut abc, name, object, iinit, cinit, script, members);
    abc
}

fn push_class(
    abc: &mut Abc,
    name: usize,
    object: usize,
    iinit: usize,
    cinit: usize,
    script: usize,
    members: Vec<Trait>,
) {
    let class = abc.instances.len();
    abc.instances.push(Instance {
        name,
        super_name: object,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit,
        traits: members,
    });
    abc.classes.push(Class { cinit, traits: vec![] });
    abc.scripts.push(Script {
        init: script,
        traits: vec![Trait {
            name,
            attrs: 0,
            data: TraitData::Class { slot_id: 1, class },
            metadata: vec![],
        }],
    });
}

/// The two-version diff fixture pair. `new` flips the probed values; `damaged` appends an
/// unparsable ABC tag so the inventory reads `Coverage::Partial`.
pub fn diff_bytes(new: bool, damaged: bool) -> Vec<u8> {
    let tag = |abc: Abc| Tag::new(code::DO_ABC2, [vec![0; 5], abc.to_bytes()].concat());
    let mut tags = Vec::new();
    if new {
        tags.push(Tag::new(code::SHOW_FRAME, vec![]));
    }
    tags.push(tag(class_abc("alpha", "Probe", new, true)));
    tags.push(tag(class_abc("beta", "Probe", false, true)));
    tags.push(tag(stable_abc()));
    for i in 0..28 {
        tags.push(tag(class_abc("padding", &format!("Pack{i}"), false, false)));
    }
    if new {
        tags.push(tag(class_abc("alpha", "Duplicate", false, true)));
    } else {
        tags.push(tag(class_abc("alpha", "Removed", false, true)));
    }
    tags.push(tag(class_abc("alpha", "Duplicate", false, true)));
    if damaged {
        tags.push(Tag::new(code::DO_ABC2, vec![0, 0, 0, 0, 0, 0xff]));
    }
    tags.push(Tag::new(code::END, vec![]));
    Swf::new(
        10,
        Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        tags,
    )
    .save(&SaveOptions { compression: Compression::None, encrypt: false })
    .unwrap()
}

/// Fixture for the fail-closed Added/Deleted path: the old side's ABC carries a class trait
/// whose instance is missing, so its ABC's pack enumeration is blocked (typed
/// `ClassOutOfRange` diagnostics, `Coverage::Partial`) and any symbol only the other side
/// holds must not read as Deleted. A healthy ABC rides *after* the blocked one on BOTH sides,
/// so the preflight's skipping of the blocked tag must not cost later healthy ABCs their AST
/// evidence: `Healthy.body` exists on both sides, converts on both, and the old side's path
/// stays unknown (its planning was blocked).
pub fn lossy_bytes() -> Vec<u8> {
    let tag = |abc: Abc| Tag::new(code::DO_ABC2, [vec![0; 5], abc.to_bytes()].concat());
    let mut tags = Vec::new();
    tags.push(tag(class_abc("alpha", "Probe", false, true)));
    let mut abc = class_abc("delta", "Ghost", false, true);
    let script = abc.scripts.last_mut().unwrap();
    script.traits[0].data = TraitData::Class { slot_id: 1, class: 99 };
    tags.push(tag(abc));
    // The healthy ABC after the blocked one: its packs must still convert and report.
    tags.push(tag(class_abc("epsilon", "Healthy", false, true)));
    for i in 0..28 {
        tags.push(tag(class_abc("padding", &format!("Pack{i}"), false, false)));
    }
    tags.push(Tag::new(code::END, vec![]));
    Swf::new(
        10,
        Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        tags,
    )
    .save(&SaveOptions { compression: Compression::None, encrypt: false })
    .unwrap()
}

/// The healthy counterpart of `lossy_bytes`: the same probe classes and the same trailing
/// healthy ABC, but no blocked tag. `Removed.body` exists only on this side, so with the
/// other side's blocked ABC the verdict must fail closed to Unknown, not Deleted.
pub fn lossy_counterpart_bytes() -> Vec<u8> {
    let tag = |abc: Abc| Tag::new(code::DO_ABC2, [vec![0; 5], abc.to_bytes()].concat());
    let mut tags = Vec::new();
    tags.push(tag(class_abc("alpha", "Probe", false, true)));
    tags.push(tag(class_abc("epsilon", "Healthy", false, true)));
    tags.push(tag(class_abc("alpha", "Removed", false, true)));
    for i in 0..28 {
        tags.push(tag(class_abc("padding", &format!("Pack{i}"), false, false)));
    }
    tags.push(Tag::new(code::END, vec![]));
    Swf::new(
        10,
        Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        tags,
    )
    .save(&SaveOptions { compression: Compression::None, encrypt: false })
    .unwrap()
}

/// One structurally intact ABC whose class and member declarations are all in a private
/// namespace: the inventory stays `Complete` (every reference resolves), but the consumer's
/// identity space does not cover private names, so its catalog marks the side unsupported
/// without skipping any raw evidence. The fail-closed Added/Deleted guard's missing-side arm.
pub fn unsupported_namespaced_abc(namespace: &str, class: &str, member: &str) -> Abc {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let private = ns(&mut abc, ns_kind::PRIVATE, namespace);
    let public = ns(&mut abc, ns_kind::PACKAGE, "");
    let name = qname(&mut abc, private, class);
    let string = qname(&mut abc, public, "String");
    let object = qname(&mut abc, public, "Object");
    let init = vec![0xd0, 0x30, 0x47]; // getlocal0; pushscope; returnvoid
    let (script, iinit, cinit) = (
        add_method(&mut abc, vec![], 0, None, init.clone()),
        add_method(&mut abc, vec![], 0, None, init.clone()),
        add_method(&mut abc, vec![], 0, None, init),
    );
    let member_name = qname(&mut abc, private, member);
    let literal = str_id(&mut abc, "hidden");
    let method = add_method(
        &mut abc,
        vec![],
        string,
        None,
        vec![0xd0, 0x30, 0x2c, u8::try_from(literal).unwrap(), 0x48],
    );
    push_class(
        &mut abc,
        name,
        object,
        iinit,
        cinit,
        script,
        vec![Trait {
            name: member_name,
            attrs: 0,
            data: TraitData::Method { disp_id: 0, method },
            metadata: vec![],
        }],
    );
    abc
}

/// The unsupported side carries a private class. Its counterpart carries the one-sided
/// public symbol whose absence the unsupported catalog cannot establish.
pub fn unsupported_bytes(unsupported: bool) -> Vec<u8> {
    let tag = |abc: Abc| Tag::new(code::DO_ABC2, [vec![0; 5], abc.to_bytes()].concat());
    let mut tags = Vec::new();
    tags.push(tag(class_abc("alpha", "Probe", false, true)));
    if unsupported {
        tags.push(tag(unsupported_namespaced_abc("hidden", "Private", "pool")));
    } else {
        tags.push(tag(class_abc("alpha", "Removed", false, true)));
    }
    tags.push(Tag::new(code::END, vec![]));
    Swf::new(
        10,
        Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 },
        24.0,
        1,
        tags,
    )
    .save(&SaveOptions { compression: Compression::None, encrypt: false })
    .unwrap()
}
