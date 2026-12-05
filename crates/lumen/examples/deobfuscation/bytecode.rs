use lumen::abc::pool::{ns, qname, str_id};
use lumen::abc::{
    method_flags, ns_kind, Abc, Class, Instance, MethodBody, MethodInfo, Multiname, Script, Trait,
    TraitData,
};
use lumen::tags::{code, Tag};
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf};

#[derive(Default)]
struct Code {
    bytes: Vec<u8>,
    labels: Vec<(&'static str, usize)>,
    offsets: Vec<(&'static str, usize, usize)>,
}

impl Code {
    fn emit(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    fn label(&mut self, name: &'static str) {
        self.labels.push((name, self.bytes.len()));
    }

    fn offset(&mut self, label: &'static str, base: usize) {
        self.offsets.push((label, self.bytes.len(), base));
        self.emit(&[0; 3]);
    }

    fn branch(&mut self, opcode: u8, label: &'static str) {
        self.emit(&[opcode]);
        self.offset(label, self.bytes.len() + 3);
    }

    fn switch(&mut self, default: &'static str, targets: &[&'static str]) {
        let base = self.bytes.len();
        self.emit(&[0x1B]); // lookupswitch offsets are relative to the opcode
        self.offset(default, base);
        self.emit(&[operand(targets.len() - 1)]);
        for target in targets {
            self.offset(target, base);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        for (name, at, base) in self.offsets {
            let (_, target) = self
                .labels
                .iter()
                .find(|(label, _)| *label == name)
                .expect(name);
            let delta = i32::try_from(*target).unwrap() - i32::try_from(base).unwrap();
            assert!((-0x800000..0x800000).contains(&delta));
            self.bytes[at..at + 3].copy_from_slice(&delta.to_le_bytes()[..3]);
        }
        self.bytes
    }
}

fn operand(index: usize) -> u8 {
    assert!(index < 128, "fixture operand exceeds one U30 byte");
    index as u8
}

fn fold() -> Vec<u8> {
    let mut code = Code::default();
    code.emit(&[0x24, 47, 0x24, 47, 0xAA, 0x24, 0, 0xA9, 0x24, 0]);
    code.branch(0x14, "dead"); // if (((47 ^ 47) | 0) != 0)
    code.emit(&[0x24, 3, 0x24, 4, 0xC7, 0x24, 10]);
    code.branch(0x0C, "ternary"); // if (!(3 * 4 < 10))
    code.emit(&[0x24, 99, 0xD7]); // dead = 99
    code.label("ternary");
    code.emit(&[0x24, 1, 0x24, 1, 0xC5, 0x24, 2]);
    code.branch(0x14, "subtract");
    code.emit(&[0xD1, 0xD2, 0xC5]); // a + b
    code.branch(0x10, "return");
    code.label("subtract");
    code.emit(&[0xD1, 0xD2, 0xC6]); // a - b
    code.label("return");
    code.emit(&[0x48]);
    code.label("dead");
    code.emit(&[0x24, 255, 0x48]);
    code.finish()
}

fn dispatch(dynamic: Option<u8>) -> Vec<u8> {
    let mut code = Code::default();
    code.emit(&[0x24, 2, 0xD6, 0x24, 0, 0xD7]); // state = 2, acc = 0
    code.label("loop");
    code.emit(&[0x09]); // loop header
    for (value, label) in [
        (0, "index0"),
        (1, "index1"),
        (2, "index2"),
        (3, "index3"),
        (99, "index4"),
    ] {
        code.emit(&[0x24, value, 0xD2]);
        code.branch(0x19, label);
    }
    code.emit(&[0x24, 5]);
    code.branch(0x10, "switch");
    for (index, label) in ["index0", "index1", "index2", "index3", "index4"]
        .into_iter()
        .enumerate()
    {
        code.label(label);
        code.emit(&[0x24, operand(index)]);
        code.branch(0x10, "switch");
    }
    code.label("switch");
    code.switch(
        "exit",
        &["case0", "case1", "case2", "case3", "case99", "exit"],
    );
    code.label("case0");
    if let Some(next) = dynamic {
        code.emit(&[0x5D, next, 0xD1, 0x46, next, 1, 0x73, 0xD6]);
    } else {
        code.emit(&[0xD1, 0x24, 0]);
        code.branch(0x0E, "nonpositive");
        code.emit(&[0x24, 3, 0xD6]);
        code.branch(0x10, "loop");
        code.label("nonpositive");
        code.emit(&[0x24, 1, 0xD6]);
    }
    code.branch(0x10, "loop");
    code.label("case1");
    code.emit(&[0xD3, 0x24, 1, 0xC6, 0x48]);
    code.label("case2");
    code.emit(&[0xD1, 0x24, 10, 0xC5, 0xD7, 0x24, 0, 0xD6]);
    code.branch(0x10, "loop");
    code.label("case3");
    code.emit(&[0xD3, 0x24, 2, 0xC7, 0x48]);
    code.label("case99");
    code.emit(&[0x25, 0xE7, 0x07, 0xD7, 0x24, 1, 0xD6]); // acc = 999
    code.branch(0x10, "loop");
    code.label("exit");
    code.emit(&[0x24, 0, 0x48]);
    code.finish()
}

fn method(
    abc: &mut Abc,
    code: Vec<u8>,
    (max_stack, max_regs, init_scope_depth): (usize, usize, usize),
) -> usize {
    let method = abc.methods.len();
    abc.methods.push(MethodInfo {
        param_types: vec![],
        return_type: 0,
        name: 0,
        flags: 0,
        optional: vec![],
        param_names: vec![],
    });
    abc.bodies.push(MethodBody {
        method,
        max_stack,
        max_regs,
        init_scope_depth,
        max_scope_depth: init_scope_depth + 1,
        code,
        exceptions: vec![],
        traits: vec![],
    });
    method
}

fn make_trait(name: usize, data: TraitData) -> Trait {
    Trait {
        name,
        attrs: 0,
        data,
        metadata: vec![],
    }
}

pub fn fixture() -> Swf {
    let mut abc = Abc::parse(&Abc::empty().to_bytes()).unwrap();
    let package = ns(&mut abc, ns_kind::PACKAGE, "");
    let class = qname(&mut abc, package, "InspectionMvp");
    let object = qname(&mut abc, package, "Object");
    let int = qname(&mut abc, package, "int");
    let string = qname(&mut abc, package, "String");
    let names =
        ["a", "b", "class", "_loc_1", "dynObj", "s", "obj", "x"].map(|name| str_id(&mut abc, name));
    let [len, gth, sub, suffix, dashed, raw, other] =
        ["len", "gth", "sub", "str", "a-b", "§-raw§", "other"]
            .map(|name| operand(str_id(&mut abc, name)));
    let ns_set = abc.constants.ns_sets.len();
    abc.constants.ns_sets.push(vec![package]);
    let index = operand(abc.constants.multinames.len());
    abc.constants.multinames.push(Multiname::MultinameL {
        attr: false,
        ns_set,
    });
    let check = operand(qname(&mut abc, package, "checkAndMutate"));
    let next = operand(qname(&mut abc, package, "getNextState"));

    let script = method(
        &mut abc,
        vec![
            0xD0,
            0x30,
            0xD0,
            0x60,
            operand(object),
            0x30,
            0x60,
            operand(object),
            0x58,
            0,
            0x1D,
            0x68,
            operand(class),
            0x47,
        ],
        (2, 1, 0),
    );
    abc.bodies[script].max_scope_depth = 2;
    let iinit = method(&mut abc, vec![0xD0, 0x30, 0xD0, 0x49, 0, 0x47], (1, 1, 2));
    let cinit = method(&mut abc, vec![0xD0, 0x30, 0x47], (1, 1, 2));

    let capture = qname(&mut abc, package, "§_-1a§");
    let closure = method(
        &mut abc,
        vec![0xD0, 0x30, 0x60, operand(capture), 0x48],
        (1, 1, 4),
    );
    abc.methods[closure].return_type = int;

    let mut negative = Code::default();
    negative.emit(&[0x5D, check, 0x46, check, 0, 0x76, 0x2A]);
    negative.branch(0x12, "done");
    negative.emit(&[0x29, 0x27]);
    negative.label("done");
    negative.emit(&[0x48]);

    let mut table = Code::default();
    table.emit(&[
        0x2C, len, 0x2C, gth, 0xA0, 0x2C, sub, 0x2C, suffix, 0xA0, 0x2C, dashed, 0x56, 3, 0xD7,
    ]);
    let mut mutated = table.bytes.clone();
    mutated.extend_from_slice(&[
        0xD3, 0x24, 0, 0x2C, other, 0x61, index, 0xD1, 0xD3, 0x24, 0, 0x66, index, 0x66, index,
        0x48,
    ]);
    table.emit(&[0xD1, 0xD3, 0x24, 0, 0x66, index, 0x66, index, 0x24, 4]);
    table.branch(0x0E, "fallback");
    table.emit(&[
        0xD1, 0xD3, 0x24, 1, 0x66, index, 0x24, 0, 0x24, 2, 0x46, index, 2, 0x48,
    ]);
    table.label("fallback");
    table.emit(&[0xD2, 0xD3, 0x24, 2, 0x66, index, 0x66, index, 0x48]);

    let traits = [
        ("testFold", &[int, int][..], &names[..2], int, 2, 4, fold()),
        ("foldNegative", &[], &[], 0, 2, 1, negative.finish()),
        (
            "0_fn",
            &[int, int, object],
            &names[2..5],
            0,
            3,
            4,
            vec![
                0x57,
                0x2A,
                0x30, // newactivation; dup; pushscope
                0xD1,
                0xD2,
                0xC5,
                0x6D,
                1, // activation[1] = class + _loc_1
                0xD3,
                0x2C,
                raw,
                0x66,
                index, // dynObj[raw]
                0x40,
                operand(closure),
                0x20,
                0x41,
                0, // call captured closure
                0xA0,
                0x48,
            ],
        ),
        (
            "run",
            &[string, object],
            &names[5..7],
            0,
            4,
            4,
            table.finish(),
        ),
        (
            "tableNegative",
            &[string, object],
            &names[5..7],
            0,
            4,
            4,
            mutated,
        ),
        ("testCff", &[int], &names[7..], int, 2, 4, dispatch(None)),
        (
            "cffNegative",
            &[int],
            &names[7..],
            int,
            2,
            4,
            dispatch(Some(next)),
        ),
    ]
    .into_iter()
    .map(
        |(name, params, param_names, returns, stack, regs, instructions)| {
            let mut code = vec![0xD0, 0x30];
            code.extend(instructions);
            let method = method(&mut abc, code, (stack, regs, 2));
            let method_name = str_id(&mut abc, name);
            let m = &mut abc.methods[method];
            m.name = method_name;
            m.param_types = params.to_vec();
            m.return_type = returns;
            m.param_names = param_names.to_vec();
            if !param_names.is_empty() {
                m.flags = method_flags::HAS_PARAM_NAMES;
            }
            if name == "0_fn" {
                m.flags |= method_flags::NEED_ACTIVATION;
                let body = &mut abc.bodies[method];
                body.max_scope_depth = 4;
                body.traits.push(make_trait(
                    capture,
                    TraitData::Slot {
                        slot_id: 1,
                        type_name: int,
                        value: None,
                    },
                ));
            }
            let name = qname(&mut abc, package, name);
            make_trait(name, TraitData::Method { disp_id: 0, method })
        },
    )
    .collect();

    abc.instances.push(Instance {
        name: class,
        super_name: object,
        flags: 0,
        protected_ns: 0,
        interfaces: vec![],
        iinit,
        traits: vec![],
    });
    abc.classes.push(Class { cinit, traits });
    abc.scripts.push(Script {
        init: script,
        traits: vec![make_trait(
            class,
            TraitData::Class {
                slot_id: 1,
                class: 0,
            },
        )],
    });
    let mut tag_body = b"\0\0\0\0inspection-mvp\0".to_vec();
    tag_body.extend(abc.to_bytes());
    let swf = Swf::new(
        10,
        Rect {
            x_min: 0,
            x_max: 0,
            y_min: 0,
            y_max: 0,
        },
        24.0,
        1,
        vec![
            Tag::new(code::FILE_ATTRIBUTES, vec![8, 0, 0, 0]),
            Tag::new(code::DO_ABC2, tag_body),
            Tag::new(code::SHOW_FRAME, vec![]),
            Tag::new(code::END, vec![]),
        ],
    );
    let bytes = swf
        .save(&SaveOptions {
            compression: Compression::None,
            encrypt: false,
        })
        .unwrap();
    Swf::parse(&bytes).expect("fixture SWF round trip")
}
