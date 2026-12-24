use lumen::abc::pool::qname_of;
use lumen::abc::{ns_kind, Abc, MethodBody, MethodInfo, Trait, TraitData};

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
