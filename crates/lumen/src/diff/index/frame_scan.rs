//! `addFrameScript` scanning for one instance initializer.
//!
//! Every registration is read straight from the decoded bytecode: the call is matched by
//! name and its arguments are walked backwards, so unrelated calls and stack traffic never
//! affect the result. A registration that cannot be vouched for degrades the whole pack
//! instead of asserting a shift that may not exist.

use crate::abc::opcodes::Instruction;
use crate::diff::pcode_norm::raw::Disassembly;
use crate::abc::{self, Abc, Trait};
use crate::diff::frame_events::FrameRegistration;
use crate::diff::pcode_norm::{
    decode_body, encode_body, erased, AbcFastPools, CanonEncoder, MethodIds,
};

use super::as3_format::{ns_qualifier, trait_name};

/// One decoded `addFrameScript` argument: a literal (zero-based) frame index or the
/// multiname index of the handler method reference.
pub(super) enum FrameOperand {
    Int(i64),
    Handler(usize),
}

/// The local (namespace-free) name of a multiname that can name a method trait.
pub(super) fn multiname_short_name(abc: &Abc, index: usize) -> Option<String> {
    match abc.constants.multinames.get(index) {
        Some(
            abc::Multiname::QName { name, .. }
            | abc::Multiname::RtqName { name, .. }
            | abc::Multiname::Multiname { name, .. },
        ) => {
            let text = abc.str(*name);
            (!text.is_empty()).then(|| text.to_owned())
        }
        _ => None,
    }
}

/// Reads the `argc` arguments of one call backwards from the call instruction. AVM2 emits
/// argument producers contiguously immediately before the call, so the walk never has to
/// model the whole stack — and an unrelated call (`super()`, `stop()`, `gotoAndStop(1)`,
/// `setproperty`, ...) can never degrade the pack. The accepted producer shapes are the
/// ones the compiler emits for a literal frame (`pushbyte`/`pushshort`/`pushint`/`pushuint`)
/// and for a handler reference (`getlocal0` + `getproperty` for `this.handler`, a lexical
/// reference + `getproperty` for `Class.handler`, and a bare `getlex`/`findpropstrict`
/// naming the handler directly). Returns `None` when any argument is not one of those.
pub(super) fn frame_call_arguments(
    abc: &Abc,
    disasm: &Disassembly,
    call: usize,
    argc: usize,
) -> Option<Vec<FrameOperand>> {
    const PUSHBYTE: u8 = 0x24;
    const PUSHSHORT: u8 = 0x25;
    const PUSHINT: u8 = 0x2d;
    const PUSHUINT: u8 = 0x2e;
    const GETLEX: u8 = 0x60;
    const FINDPROPSTRICT: u8 = 0x5d;
    const FINDPROPERTY: u8 = 0x5e;
    const GETPROPERTY: u8 = 0x66;
    const GETLOCAL0: u8 = 0xd0;

    // Each argument requires at least one preceding instruction; reject impossible `argc`
    // before allocating so untrusted bytecode cannot trigger an unbounded allocation.
    if argc > call {
        return None;
    }
    let mut args = Vec::with_capacity(argc.min(64));
    let mut cursor = call;
    let previous = |cursor: &mut usize| -> Option<&Instruction> {
        loop {
            *cursor = cursor.checked_sub(1)?;
            let ins = disasm.items.get(*cursor)?.as_instruction()?;
            // Non-semantic debug/label/nop opcodes may occur between argument producers.
            if !erased(ins.code) {
                return Some(ins);
            }
        }
    };
    for _ in 0..argc {
        let ins = previous(&mut cursor)?;
        let operand = match ins.code {
            PUSHBYTE | PUSHSHORT => FrameOperand::Int(*ins.operands.first()?),
            PUSHINT => FrameOperand::Int(i64::from(
                *abc.constants
                    .ints
                    .get(usize::try_from(*ins.operands.first()?).ok()?)?,
            )),
            PUSHUINT => FrameOperand::Int(i64::from(
                *abc.constants
                    .uints
                    .get(usize::try_from(*ins.operands.first()?).ok()?)?,
            )),
            GETPROPERTY => {
                let handler = usize::try_from(*ins.operands.first()?).ok()?;
                match previous(&mut cursor)?.code {
                    GETLOCAL0 | GETLEX | FINDPROPSTRICT | FINDPROPERTY => {
                        FrameOperand::Handler(handler)
                    }
                    _ => return None,
                }
            }
            GETLEX | FINDPROPSTRICT | FINDPROPERTY => {
                FrameOperand::Handler(usize::try_from(*ins.operands.first()?).ok()?)
            }
            _ => return None,
        };
        args.push(operand);
    }
    args.reverse();
    Some(args)
}

/// The single non-empty string constant a handler body names, when it names exactly one.
/// Generated frame handlers dispatch `new Event("ATTACK_HIT", ...)`, so the event name is
/// the handler's stable display label across a rebuild that renames `frame30` to `frame64`.
pub(super) fn event_label(abc: &Abc, disasm: &Disassembly) -> Option<String> {
    const PUSHSTRING: u8 = 0x2c;
    let mut labels: Vec<&str> = Vec::new();
    for item in &disasm.items {
        let Some(ins) = item.as_instruction() else {
            continue;
        };
        if ins.code != PUSHSTRING {
            continue;
        }
        let Some(index) = ins
            .operands
            .first()
            .and_then(|value| usize::try_from(*value).ok())
        else {
            continue;
        };
        let Some(text) = abc.constants.string(index) else {
            continue;
        };
        if text.is_empty() || labels.contains(&text) {
            continue;
        }
        labels.push(text);
    }
    (labels.len() == 1).then(|| labels[0].to_owned())
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum HandlerKey {
    Trait(usize),
    Multiname(String),
}

fn is_generated_frame_name(name: &str) -> bool {
    name.strip_prefix("frame")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

fn trait_matches_handler(
    abc: &Abc,
    pools: &AbcFastPools,
    t: &Trait,
    handler: usize,
) -> Option<bool> {
    let mn = abc.constants.multinames.get(handler)?;
    match mn {
        abc::Multiname::QName { .. } => {
            Some(pools.norm_names.multiname(abc, t.name, true) == pools.norm_names.multiname(abc, handler, true))
        }
        abc::Multiname::Multiname { name, ns_set, .. } => {
            let Some(abc::Multiname::QName { ns: t_ns, name: t_name, .. }) =
                abc.constants.multinames.get(t.name)
            else {
                return Some(false);
            };
            if abc.str(*t_name) != abc.str(*name) {
                return Some(false);
            }
            let set = abc.constants.ns_sets.get(*ns_set)?;
            let t_ns_str = pools.norm_names.ns(*t_ns);
            Some(set.iter().any(|&ns| ns == *t_ns || pools.norm_names.ns(ns) == t_ns_str))
        }
        abc::Multiname::RtqName { name, .. } => Some(trait_name(abc, t) == abc.str(*name)),
        _ => None,
    }
}

/// Resolves the handler multiname `handler` against `traits` using full multiname/namespace
/// matching. Returns `Err(())` when resolution is ambiguous (e.g. multiple traits match a
/// namespace set or runtime QName) so the caller degrades the pack cleanly.
fn resolve_handler_trait(
    abc: &Abc,
    pools: &AbcFastPools,
    traits: &[Trait],
    handler: usize,
) -> Result<Option<(usize, usize)>, ()> {
    let mut matched = None;
    for (ordinal, t) in traits.iter().enumerate() {
        if matches!(t.data, abc::TraitData::Setter { .. }) {
            continue;
        }
        let Some(method_idx) = t.method() else {
            continue;
        };
        let is_match = trait_matches_handler(abc, pools, t, handler).ok_or(())?;
        if is_match {
            if matched.is_some() {
                return Err(());
            }
            matched = Some((ordinal, method_idx));
        }
    }
    Ok(matched)
}

/// The normalized-body fingerprint and stable label of the handler method trait resolved from
/// `handler` on a class. Returns `Err(())` when multiple method traits match ambiguously, or
/// `Ok((None, None, key))` when no local trait matches (the registration is still readable, it
/// just cannot pair across a generated-handler rename).
fn handler_identity(
    abc: &Abc,
    pools: &AbcFastPools,
    traits: &[Trait],
    handler: usize,
) -> Result<(Option<[u8; 32]>, Option<String>, HandlerKey, Option<usize>), ()> {
    let Some((ordinal, index)) = resolve_handler_trait(abc, pools, traits, handler)? else {
        let key = HandlerKey::Multiname(pools.norm_names.multiname(abc, handler, true));
        return Ok((None, None, key, None));
    };
    let key = HandlerKey::Trait(ordinal);
    let Some(body) = abc.body(index) else {
        return Ok((None, None, key, Some(ordinal)));
    };
    let disasm = decode_body(abc, body);
    let mut bytes = Vec::new();
    let mut out = CanonEncoder::new(&mut bytes, 2);
    let mut local_priv = crate::diff::pcode_norm::LocalPrivateNsMap::default();
    encode_body(
        &mut out,
        abc,
        pools,
        body,
        &disasm,
        false,
        &mut MethodIds::new(index),
        Some(&mut local_priv),
    );
    Ok((
        Some(crate::diff::digest::content(&bytes)),
        event_label(abc, &disasm),
        key,
        Some(ordinal),
    ))
}

/// The `addFrameScript(frame, handler)` registrations in one instance initializer, read
/// directly from the decoded bytecode. Every `addFrameScript` call is matched by name and
/// its arguments are read backwards from the call, so unrelated calls and stack traffic
/// between registrations never affect the result. Returns `None` when the scan cannot vouch
/// for every registration: an odd argument count, an argument outside the compiler shapes,
/// an unreadable or ambiguous handler name, or two different handlers on the same frame.
/// Bytecode damage simply yields no call (the missing call still shows up in the ordinary body diff).
pub(super) fn scan_frame_registrations(
    abc: &Abc,
    pools: &AbcFastPools,
    iinit: usize,
    traits: &[Trait],
) -> Option<Vec<FrameRegistration>> {
    const ADD_FRAME_SCRIPT: &str = "addFrameScript";
    const CALLPROPERTY: u8 = 0x46;
    const CALLPROPVOID: u8 = 0x4f;

    let Some(body) = abc.body(iinit) else {
        // A bodyless constructor registers nothing; that is a readable empty result.
        return Some(Vec::new());
    };
    let disasm = decode_body(abc, body);
    let mut items: Vec<(FrameRegistration, HandlerKey)> = Vec::new();
    for (position, item) in disasm.items.iter().enumerate() {
        let Some(ins) = item.as_instruction() else {
            continue;
        };
        if !matches!(ins.code, CALLPROPERTY | CALLPROPVOID) {
            continue;
        }
        let name = usize::try_from(*ins.operands.first()?).ok()?;
        if crate::diff::names::local_name(abc, name) != ADD_FRAME_SCRIPT {
            continue;
        }
        let argc = usize::try_from(*ins.operands.get(1)?).ok()?;
        if argc == 0 {
            continue;
        }
        if !argc.is_multiple_of(2) || argc > position {
            return None;
        }
        let args = frame_call_arguments(abc, &disasm, position, argc)?;
        for pair in args.chunks(2) {
            let (frame, handler) = match (&pair[0], &pair[1]) {
                (FrameOperand::Int(frame), FrameOperand::Handler(handler)) => (*frame, *handler),
                _ => return None,
            };
            // `addFrameScript` indexes frames from zero; trait names and timeline frames
            // are one-based (`addFrameScript(29, this.frame30)` handles timeline frame 30).
            if frame < 0 {
                return None;
            }
            let frame = i32::try_from(frame.checked_add(1)?).ok()?;
            let local = multiname_short_name(abc, handler)?;
            let (body_hash, event_label, handler_key, matched_ordinal) =
                handler_identity(abc, pools, traits, handler).ok()?;
            let local_collides = traits
                .iter()
                .filter(|t| t.method().is_some() && trait_name(abc, t) == local)
                .count()
                > 1;
            let method = if local_collides && !is_generated_frame_name(&local) {
                let mn_idx = matched_ordinal.map_or(handler, |ord| traits[ord].name);
                let qual = ns_qualifier(abc, &pools.norm_names, mn_idx);
                if qual.is_empty() {
                    local
                } else {
                    format!("{qual}::{local}")
                }
            } else {
                local
            };
            items.push((
                FrameRegistration {
                    frame,
                    method,
                    body_hash,
                    event_label,
                },
                handler_key,
            ));
        }
    }
    // Sort in O(n log n) by frame so any two different handlers on the same frame are adjacent.
    items.sort();
    for pair in items.windows(2) {
        if pair[0].0.frame == pair[1].0.frame && pair[0].1 != pair[1].1 {
            return None;
        }
    }
    let mut registrations: Vec<FrameRegistration> = items.into_iter().map(|(r, _)| r).collect();
    registrations.dedup();
    Some(registrations)
}

#[cfg(test)]
mod frame_scan_tests {
    use super::*;
    use crate::abc::{ns_kind, pool};

    #[test]
    fn scan_reads_a_findpropstrict_pushbyte_getlex_callpropvoid_pair() {
        let mut abc = Abc::empty();
        let iinit = {
            let m = abc.methods.len();
            abc.methods.push(crate::abc::MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 0,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            });
            abc.body_of.push(Some(abc.bodies.len()));
            abc.bodies.push(crate::abc::MethodBody {
                method: m,
                max_stack: 4,
                max_regs: 4,
                init_scope_depth: 0,
                max_scope_depth: 2,
                code: vec![0x47],
                exceptions: vec![],
                traits: vec![],
            });
            m
        };
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let call_mn = pool::qname(&mut abc, pkg, "addFrameScript");
        let handler_mn = pool::qname(&mut abc, pkg, "onEnter");
        abc.bodies[iinit].code = vec![
            0x5d,
            call_mn as u8,
            0x24,
            2,
            0x60,
            handler_mn as u8,
            0x4f,
            call_mn as u8,
            0x02,
            0x47,
        ];
        let pools = AbcFastPools::new(&abc);
        let frame = 2;
        let pairs =
            scan_frame_registrations(&abc, &pools, iinit, &[]).expect("readable registration");
        assert_eq!(pairs.len(), 1, "{pairs:?}");
        assert_eq!(
            pairs[0].frame,
            frame + 1,
            "addFrameScript is zero-based: {pairs:?}"
        );
        assert_eq!(pairs[0].method, "onEnter", "{pairs:?}");
    }

    #[test]
    fn unrelated_calls_before_the_registration_do_not_degrade_the_pack() {
        let mut abc = Abc::empty();
        let iinit = {
            let m = abc.methods.len();
            abc.methods.push(crate::abc::MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 0,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            });
            abc.body_of.push(Some(abc.bodies.len()));
            abc.bodies.push(crate::abc::MethodBody {
                method: m,
                max_stack: 4,
                max_regs: 4,
                init_scope_depth: 0,
                max_scope_depth: 2,
                code: vec![0x47],
                exceptions: vec![],
                traits: vec![],
            });
            m
        };
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let call_mn = pool::qname(&mut abc, pkg, "addFrameScript");
        let stop_mn = pool::qname(&mut abc, pkg, "stop");
        let handler_mn = pool::qname(&mut abc, pkg, "onEnter");
        // getlocal0; callpropvoid stop 0; findpropstrict addFrameScript;
        // pushbyte 4; getlex onEnter; callpropvoid addFrameScript 2; returnvoid
        abc.bodies[iinit].code = vec![
            0xd0,
            0x4f,
            stop_mn as u8,
            0x00,
            0x5d,
            call_mn as u8,
            0x24,
            4,
            0x60,
            handler_mn as u8,
            0x4f,
            call_mn as u8,
            0x02,
            0x47,
        ];
        let pools = AbcFastPools::new(&abc);
        let pairs = scan_frame_registrations(&abc, &pools, iinit, &[])
            .expect("unrelated calls are not registrations");
        assert_eq!(pairs.len(), 1, "{pairs:?}");
        assert_eq!(pairs[0].frame, 5, "{pairs:?}");
    }

    #[test]
    fn absurd_argc_degrades_cleanly_without_large_allocation() {
        let mut abc = Abc::empty();
        let iinit = 0;
        abc.methods.push(crate::abc::MethodInfo {
            param_types: vec![],
            return_type: 0,
            name: 0,
            flags: 0,
            optional: vec![],
            param_names: vec![],
        });
        abc.body_of.push(Some(0));
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let call_mn = pool::qname(&mut abc, pkg, "addFrameScript");
        // callpropvoid addFrameScript, argc = 0x7fff_fffe (u30 LEB128: fe ff ff ff 07)
        let code = vec![
            0x5d,
            call_mn as u8,
            0x4f,
            call_mn as u8,
            0xfe,
            0xff,
            0xff,
            0xff,
            0x07,
            0x47,
        ];
        abc.bodies.push(crate::abc::MethodBody {
            method: iinit,
            max_stack: 4,
            max_regs: 4,
            init_scope_depth: 0,
            max_scope_depth: 2,
            code,
            exceptions: vec![],
            traits: vec![],
        });
        let pools = AbcFastPools::new(&abc);
        assert!(scan_frame_registrations(&abc, &pools, iinit, &[]).is_none());
    }

    #[test]
    fn handler_matching_uses_full_multiname_and_degrades_on_ambiguity() {
        let mut abc = Abc::empty();
        let add_m = |abc: &mut Abc, code: Vec<u8>| {
            let m = abc.methods.len();
            abc.methods.push(crate::abc::MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 0,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            });
            abc.body_of.push(Some(abc.bodies.len()));
            abc.bodies.push(crate::abc::MethodBody {
                method: m,
                max_stack: 4,
                max_regs: 4,
                init_scope_depth: 0,
                max_scope_depth: 2,
                code,
                exceptions: vec![],
                traits: vec![],
            });
            m
        };
        let label_one = pool::str_id(&mut abc, "EV_ONE");
        let label_two = pool::str_id(&mut abc, "EV_TWO");
        let ns1 = pool::ns(&mut abc, ns_kind::NAMESPACE, "ns1");
        let ns2 = pool::ns(&mut abc, ns_kind::NAMESPACE, "ns2");
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "");
        let call_mn = pool::qname(&mut abc, pkg, "addFrameScript");
        let h1 = pool::qname(&mut abc, ns1, "onEnter");
        let h2 = pool::qname(&mut abc, ns2, "onEnter");
        let set_idx = abc.constants.ns_sets.len();
        abc.constants.ns_sets.push(vec![ns1, ns2]);
        let name_id = pool::str_id(&mut abc, "onEnter");
        let ambig_mn = abc.constants.multinames.len();
        abc.constants.multinames.push(abc::Multiname::Multiname {
            attr: false,
            name: name_id,
            ns_set: set_idx,
        });

        let m1 = add_m(&mut abc, vec![0x2c, label_one as u8, 0x29, 0x47]);
        let m2 = add_m(&mut abc, vec![0x2c, label_two as u8, 0x29, 0x47]);
        let traits = vec![
            Trait {
                name: h1,
                attrs: 0,
                data: crate::abc::TraitData::Method { disp_id: 0, method: m1 },
                metadata: vec![],
            },
            Trait {
                name: h2,
                attrs: 0,
                data: crate::abc::TraitData::Method { disp_id: 0, method: m2 },
                metadata: vec![],
            },
        ];

        // 1. Single registration targeting ns2::onEnter gets EV_TWO (not first trait EV_ONE).
        let iinit_ns2 = add_m(
            &mut abc,
            vec![0x5d, call_mn as u8, 0x24, 2, 0x60, h2 as u8, 0x4f, call_mn as u8, 2, 0x47],
        );
        // 2. Both ns1::onEnter and ns2::onEnter on the same frame must degrade (conflict).
        let iinit_same_frame = add_m(
            &mut abc,
            vec![
                0x5d, call_mn as u8, 0x24, 2, 0x60, h1 as u8, 0x24, 2, 0x60, h2 as u8, 0x4f,
                call_mn as u8, 4, 0x47,
            ],
        );
        // 3. Ambiguous Multiname({ns1, ns2}, "onEnter") matching both traits must degrade.
        let iinit_ambig = add_m(
            &mut abc,
            vec![0x5d, call_mn as u8, 0x24, 2, 0x60, ambig_mn as u8, 0x4f, call_mn as u8, 2, 0x47],
        );

        let pools = AbcFastPools::new(&abc);
        let regs = scan_frame_registrations(&abc, &pools, iinit_ns2, &traits)
            .expect("exact QName resolves unambiguously");
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].event_label.as_deref(), Some("EV_TWO"));
        assert!(scan_frame_registrations(&abc, &pools, iinit_same_frame, &traits).is_none());
        assert!(scan_frame_registrations(&abc, &pools, iinit_ambig, &traits).is_none());
    }

    #[test]
    fn non_semantic_bkpt_timestamp_and_label_between_args_do_not_degrade() {
        let mut abc = Abc::empty();
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let call_mn = pool::qname(&mut abc, pkg, "addFrameScript");
        let handler_mn = pool::qname(&mut abc, pkg, "onEnter");
        abc.methods.push(crate::abc::MethodInfo {
            param_types: vec![],
            return_type: 0,
            name: 0,
            flags: 0,
            optional: vec![],
            param_names: vec![],
        });
        abc.body_of.push(Some(0));
        // Interleave bkpt (0x01), label (0x09), bkptline 1 (0xf2, 1), timestamp (0xf3).
        abc.bodies.push(crate::abc::MethodBody {
            method: 0,
            max_stack: 4,
            max_regs: 4,
            init_scope_depth: 0,
            max_scope_depth: 2,
            code: vec![
                0x5d,
                call_mn as u8,
                0x01,
                0x24,
                4,
                0x09,
                0xf2,
                0x01,
                0xf3,
                0x60,
                handler_mn as u8,
                0x01,
                0x4f,
                call_mn as u8,
                2,
                0x47,
            ],
            exceptions: vec![],
            traits: vec![],
        });
        let pools = AbcFastPools::new(&abc);
        let regs = scan_frame_registrations(&abc, &pools, 0, &[]).expect("erased opcodes ignored");
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].frame, 5);
        assert_eq!(regs[0].method, "onEnter");
    }

    #[test]
    fn large_unique_frame_registration_list_scans_linearithmically() {
        let mut abc = Abc::empty();
        let pkg = pool::ns(&mut abc, ns_kind::PACKAGE, "demo");
        let call_mn = pool::qname(&mut abc, pkg, "addFrameScript");
        let h1 = pool::qname(&mut abc, pkg, "h1");
        let h2 = pool::qname(&mut abc, pkg, "h2");
        abc.methods.push(crate::abc::MethodInfo {
            param_types: vec![],
            return_type: 0,
            name: 0,
            flags: 0,
            optional: vec![],
            param_names: vec![],
        });
        abc.body_of.push(Some(0));
        let mut code = Vec::new();
        // 500 distinct frames via pushshort (0x25 + u30).
        let push_u30 = |buf: &mut Vec<u8>, mut v: usize| {
            loop {
                let mut byte = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    byte |= 0x80;
                }
                buf.push(byte);
                if v == 0 {
                    break;
                }
            }
        };
        for f in 0..500usize {
            code.push(0x5d);
            push_u30(&mut code, call_mn);
            code.push(0x25);
            push_u30(&mut code, f);
            code.push(0x60);
            push_u30(&mut code, h1);
            code.push(0x4f);
            push_u30(&mut code, call_mn);
            code.push(2);
        }
        let mut with_conflict = code.clone();
        code.push(0x47);
        abc.bodies.push(crate::abc::MethodBody {
            method: 0,
            max_stack: 4,
            max_regs: 4,
            init_scope_depth: 0,
            max_scope_depth: 2,
            code,
            exceptions: vec![],
            traits: vec![],
        });
        let pools = AbcFastPools::new(&abc);
        let regs = scan_frame_registrations(&abc, &pools, 0, &[]).expect("500 unique frames");
        assert_eq!(regs.len(), 500);
        assert_eq!(regs.first().unwrap().frame, 1);
        assert_eq!(regs.last().unwrap().frame, 500);

        // Appending a second different handler on frame 250 must degrade.
        with_conflict.push(0x5d);
        push_u30(&mut with_conflict, call_mn);
        with_conflict.push(0x25);
        push_u30(&mut with_conflict, 250);
        with_conflict.push(0x60);
        push_u30(&mut with_conflict, h2);
        with_conflict.push(0x4f);
        push_u30(&mut with_conflict, call_mn);
        with_conflict.push(2);
        with_conflict.push(0x47);
        abc.bodies[0].code = with_conflict;
        assert!(scan_frame_registrations(&abc, &pools, 0, &[]).is_none());
    }
}
