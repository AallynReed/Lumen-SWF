//! Opcode/constant fingerprints and p-code line similarity.
//!
//! These are comparison-derived values computed from an already decoded method or action list.
//! Pool resolution, register canonicalization and method-ID numbering stay in the parent module:
//! this module only consumes their output, so both raw and normalized renderings share one
//! decoder and one naming path.

use std::borrow::Cow;

use rustc_hash::FxHashMap;

use crate::abc::opcodes::Operand;
use super::raw::{DisasmItem, Disassembly};
use crate::abc::Abc;
use crate::action::{ActionList, Op, Value};

use super::body;
use super::events::CanonEncoder;
use super::{string_text, AbcFastPools, CANON_NAN32, CANON_NAN64};

pub(in crate::diff) fn hash_tag_str(tag: u8, value: &str) -> u128 {
    let mut bytes = Vec::with_capacity(value.len() + 10);
    CanonEncoder::new(&mut bytes, tag).text(value);
    crate::diff::digest::short(&bytes)
}

fn hash_tag_i64(tag: u8, value: i64) -> u128 {
    let mut bytes = [0; 10];
    bytes[..2].copy_from_slice(&[1, tag]);
    bytes[2..].copy_from_slice(&value.to_le_bytes());
    crate::diff::digest::short(&bytes)
}

fn hash_tag_u32(tag: u8, value: u32) -> u128 {
    let mut bytes = [0; 6];
    bytes[..2].copy_from_slice(&[1, tag]);
    bytes[2..].copy_from_slice(&value.to_le_bytes());
    crate::diff::digest::short(&bytes)
}

/// Hash a double's bit pattern. NaN payloads normalize to `CANON_NAN64` (matching the
/// normalized rendering and AS3 fingerprints); signed zero is preserved (`+0.0` and `-0.0`
/// are observable and stay distinct, as in normalized p-code).
fn hash_double_bits(tag: u8, n: f64) -> u128 {
    let bits = if n.is_nan() { CANON_NAN64 } else { n.to_bits() };
    hash_tag_i64(tag, bits as i64)
}

/// Hash a float's bit pattern. NaN payloads normalize to `CANON_NAN32`; signed zero is
/// preserved and stays distinct.
fn hash_float_bits(tag: u8, n: f32) -> u128 {
    let bits = if n.is_nan() { CANON_NAN32 } else { n.to_bits() };
    hash_tag_u32(tag, bits)
}

/// Tagged hash for inline numeric operands that have no pool value (`OptU30`, `NumberContext`,
/// `Float4Index`). Distinct tags keep their domains separate from pool-backed constants and
/// from each other, even when the raw operand numbers coincide.
fn hash_operand(tag: u8, value: i64) -> u128 {
    hash_tag_i64(tag, value)
}

pub(in crate::diff) fn as3_body_fingerprint(
    abc: &Abc,
    pools: &AbcFastPools,
    disasm: &Disassembly,
    opcodes: &mut FxHashMap<u16, usize>,
    constants: &mut Vec<u128>,
    immediates: &mut Vec<u128>,
) {
    for item in &disasm.items {
        let DisasmItem::Decoded(ins) = item else {
            continue;
        };
        if body::erased(ins.code) {
            continue;
        }
        *opcodes
            .entry(u16::from(body::canonical_opcode(ins.code)))
            .or_insert(0) += 1;
        match ins.code {
            0x24 | 0x25 => immediates.push(hash_tag_i64(
                b'i',
                ins.operands.first().copied().unwrap_or(0),
            )),
            0x28 => immediates.push(hash_double_bits(b'd', f64::NAN)),
            _ => {}
        }
        for (kind, &v) in ins.kinds.iter().zip(&ins.operands) {
            let idx = v as usize;
            match *kind {
                Operand::StringIndex => constants.push(hash_tag_str(b's', &string_text(abc, idx))),
                Operand::IntIndex => {
                    let h = abc.constants.ints.get(idx).map_or_else(
                        || {
                            if idx == 0 {
                                hash_tag_i64(b'i', 0)
                            } else {
                                hash_tag_i64(b'?', v)
                            }
                        },
                        |&n| hash_tag_i64(b'i', i64::from(n)),
                    );
                    constants.push(h);
                    immediates.push(h);
                }
                Operand::UintIndex => constants.push(abc.constants.uints.get(idx).map_or_else(
                    || {
                        if idx == 0 {
                            hash_tag_u32(b'u', 0)
                        } else {
                            hash_tag_i64(b'?', v)
                        }
                    },
                    |&n| hash_tag_u32(b'u', n),
                )),
                Operand::DoubleIndex => {
                    let h = abc.constants.doubles.get(idx).map_or_else(
                        || {
                            if idx == 0 {
                                hash_double_bits(b'd', f64::NAN)
                            } else {
                                hash_tag_i64(b'?', v)
                            }
                        },
                        |&n| hash_double_bits(b'd', n),
                    );
                    constants.push(h);
                    immediates.push(h);
                }
                Operand::FloatIndex => {
                    let h = abc.constants.floats.get(idx).map_or_else(
                        || {
                            if idx == 0 {
                                hash_float_bits(b'f', f32::NAN)
                            } else {
                                hash_tag_i64(b'?', v)
                            }
                        },
                        |&n| hash_float_bits(b'f', n),
                    );
                    constants.push(h);
                    immediates.push(h);
                }
                Operand::DecimalIndex => {
                    let h = abc.constants.decimals.get(idx).map_or_else(
                        || hash_tag_i64(b'?', v),
                        |bytes| {
                            let mut encoded = Vec::with_capacity(26);
                            CanonEncoder::new(&mut encoded, b'D').bytes(bytes);
                            crate::diff::digest::short(&encoded)
                        },
                    );
                    constants.push(h);
                    immediates.push(h);
                }
                Operand::MultinameIndex if idx != 0 => {
                    constants.push(hash_tag_str(b'm', &pools.multiname(abc, idx, false)))
                }
                Operand::NamespaceIndex if idx != 0 => {
                    let ns = if idx < abc.constants.namespaces.len().max(1) {
                        Cow::Borrowed(pools.norm_names.ns(idx))
                    } else {
                        Cow::Owned(format!("UnknownNamespace({idx})"))
                    };
                    constants.push(hash_tag_str(b'n', &ns));
                }
                // Inline operands without a pool value carry semantic weight of their own:
                // `pushconstant`'s slot/id, every `*_p` opcode's packed precision/rounding
                // context, and `pushfloat4`'s index. Each gets its own domain tag so equal
                // raw numbers in different operand domains never collide.
                Operand::OptU30 => {
                    let h = hash_operand(b'k', v);
                    constants.push(h);
                    immediates.push(h);
                }
                Operand::NumberContext => {
                    let h = hash_operand(b'p', v);
                    constants.push(h);
                    immediates.push(h);
                }
                Operand::Float4Index => {
                    let h = hash_operand(b'4', v);
                    constants.push(h);
                    immediates.push(h);
                }
                _ => {}
            }
        }
    }
}

/// Accumulates the opcode histogram and resolved constant set of exactly one AS3 method
/// (no closure recursion: the caller's method graph drives traversal with a visited set),
/// for fuzzy rename matching.
#[cfg(test)]
pub(in crate::diff) fn as3_method_fingerprint(
    abc: &Abc,
    pools: &AbcFastPools,
    method_idx: usize,
    opcodes: &mut FxHashMap<u16, usize>,
    constants: &mut Vec<u128>,
) {
    if let Some(body) = abc.body(method_idx) {
        as3_body_fingerprint(
            abc,
            pools,
            &super::decode_body(abc, body),
            opcodes,
            constants,
            &mut Vec::new(),
        );
    }
}

/// Accumulates the action histogram and resolved constant set of one AS1/2 action list,
/// using path-sensitive constant-pool resolution and retaining unresolved constant indices.
pub(in crate::diff) fn as2_fingerprint(
    actions: &ActionList,
    opcodes: &mut FxHashMap<u16, usize>,
    constants: &mut Vec<u128>,
) {
    let has_cpool = actions
        .actions
        .iter()
        .any(|a| matches!(a.op, Op::ConstantPool(_)));
    let resolved_pools = if has_cpool {
        super::avm1::resolve_pools(actions)
    } else {
        Vec::new()
    };
    for (i, a) in actions.actions.iter().enumerate() {
        if a.ignored {
            continue;
        }
        let op_key = match &a.op {
            Op::Unknown(_) => 0x0100 | (a.code as u16),
            _ => a.code as u16,
        };
        *opcodes.entry(op_key).or_insert(0) += 1;
        match &a.op {
            Op::Push { values, pool } => {
                let p = if has_cpool {
                    resolved_pools.get(i).copied().flatten()
                } else {
                    pool.as_deref().map(Vec::as_slice)
                };
                for v in values {
                    if let Some(h) = constant_hash_as2(v, p) {
                        constants.push(h);
                    }
                }
            }
            Op::GoToLabel(s) => constants.push(hash_tag_str(b'L', s)),
            Op::GetUrl { url, target } => {
                constants.push(hash_tag_str(b'U', url));
                constants.push(hash_tag_str(b'T', target));
            }
            _ => {}
        }
    }
}

fn constant_hash_as2(v: &Value, pool: Option<&[String]>) -> Option<u128> {
    match v {
        Value::Str(s) => Some(hash_tag_str(b's', s)),
        Value::Constant(i) => match pool.and_then(|p| p.get(*i as usize)) {
            Some(s) => Some(hash_tag_str(b's', s)),
            None => Some(hash_tag_u32(b'c', u32::from(*i))),
        },
        Value::Int(i) => Some(hash_tag_i64(b'i', *i)),
        // NaN payloads normalize like AS3 and the normalized renderer; signed zero remains
        // distinct (`+0.0` vs `-0.0` are different actions at runtime).
        Value::Double(d) => Some(hash_double_bits(b'd', *d)),
        Value::Float(f) => Some(hash_float_bits(b'f', *f)),
        Value::Bool(b) => Some(hash_tag_u32(b'b', u32::from(*b))),
        Value::Null => Some(hash_tag_u32(b'0', 0)),
        Value::Undefined => Some(hash_tag_u32(b'0', 1)),
        Value::Register(_) => None,
    }
}

/// Line-set similarity of two normalized p-code listings, in basis points (`0..=10_000`).
pub(in crate::diff) fn pcode_similarity_bps(old_lines: &[String], new_lines: &[String]) -> u16 {
    if old_lines.is_empty() && new_lines.is_empty() {
        return 10_000;
    }
    let mut old_counts: FxHashMap<&str, usize> =
        FxHashMap::with_capacity_and_hasher(old_lines.len(), Default::default());
    for l in old_lines {
        *old_counts.entry(l.as_str()).or_insert(0) += 1;
    }
    let mut new_counts: FxHashMap<&str, usize> =
        FxHashMap::with_capacity_and_hasher(new_lines.len(), Default::default());
    for l in new_lines {
        *new_counts.entry(l.as_str()).or_insert(0) += 1;
    }
    let mut overlap = 0usize;
    let mut total = 0usize;
    for (line, &old_n) in &old_counts {
        let new_n = new_counts.get(line).copied().unwrap_or(0);
        overlap += old_n.min(new_n);
        total += old_n.max(new_n);
    }
    for (line, &new_n) in &new_counts {
        if !old_counts.contains_key(line) {
            total += new_n;
        }
    }
    if total == 0 {
        return 10_000;
    }
    ((overlap as u64 * 10_000) / total as u64).min(10_000) as u16
}

#[cfg(test)]
mod tests {
    use rustc_hash::FxHashMap;

    use crate::abc::opcodes::{def_in, Dialect, Instruction};

    use super::*;

    fn test_abc() -> Abc {
        let mut abc = Abc::empty();
        abc.minor = 17;
        abc.constants.floats = vec![f32::NAN, 1.25, 2.5, f32::from_bits(0x7fc0_0001)];
        abc
    }

    fn disasm(items: Vec<(u8, Vec<i64>)>) -> Disassembly {
        Disassembly {
            items: items
                .into_iter()
                .map(|(code, operands)| {
                    let def = def_in(code, Dialect { float: true, decimal: true }).expect("test opcode");
                    DisasmItem::Decoded(Instruction {
                        offset: 0,
                        len: 1,
                        code,
                        name: def.name,
                        kinds: def.operands,
                        operands,
                    })
                })
                .collect(),
            has_failures: false,
        }
    }

    #[test]
    fn as3_fingerprint_resolves_float_and_decimal_values() {
        let fingerprint = |float: usize, decimal: usize, decimals: Vec<[u8; 16]>| {
            let mut abc = test_abc();
            abc.constants.decimals = decimals;
            let pools = AbcFastPools::new(&abc);
            let mut opcodes = FxHashMap::default();
            let mut constants = Vec::new();
            let mut immediates = Vec::new();
            as3_body_fingerprint(
                &abc,
                &pools,
                &disasm(vec![(0x22, vec![float as i64]), (0x33, vec![decimal as i64])]),
                &mut opcodes,
                &mut constants,
                &mut immediates,
            );
            assert_eq!(opcodes.get(&0x22), Some(&1));
            assert_eq!(opcodes.get(&0x33), Some(&1));
            assert_eq!(constants, immediates);
            assert_eq!(constants.len(), 2);
            constants
        };

        let first = fingerprint(1, 1, vec![[0; 16], [1; 16], [2; 16]]);
        let different_float = fingerprint(2, 1, vec![[0; 16], [1; 16], [2; 16]]);
        let different_decimal = fingerprint(1, 2, vec![[0; 16], [1; 16], [2; 16]]);
        assert_ne!(first[0], different_float[0]);
        assert_ne!(first[1], different_decimal[1]);

        let pooled_two = fingerprint(1, 1, vec![[0; 16], [2; 16], [1; 16]]);
        assert_eq!(pooled_two, different_decimal, "pool ordinals do not affect resolved values");
        let bad_indices = fingerprint(4, 9, vec![[0; 16]]);
        assert_ne!(bad_indices[0], bad_indices[1], "damaged operands retain their raw indices");

        let nan = fingerprint(0, 0, vec![[0; 16]]);
        let other_nan = fingerprint(3, 0, vec![[0; 16]]);
        assert_eq!(nan, other_nan, "NaN payloads normalize and decimal 0 remains index-visible");

        let decimal_bytes = *b"0123456789abcdef";
        let decimal_fp = fingerprint(1, 1, vec![[0; 16], decimal_bytes]);
        assert_ne!(
            decimal_fp[1],
            hash_tag_str(b'm', "0123456789abcdef"),
            "DecimalIndex domain separator must not collide with MultinameIndex"
        );
    }

    #[test]
    fn as3_fingerprint_distinguishes_out_of_bounds_namespace_indices() {
        let abc = test_abc();
        let pools = AbcFastPools::new(&abc);
        let fp_of = |ns_idx: i64| {
            let mut opcodes = FxHashMap::default();
            let mut constants = Vec::new();
            let mut immediates = Vec::new();
            // 0x31 = pushnamespace (Operand::NamespaceIndex)
            as3_body_fingerprint(
                &abc,
                &pools,
                &disasm(vec![(0x31, vec![ns_idx])]),
                &mut opcodes,
                &mut constants,
                &mut immediates,
            );
            constants
        };
        assert_ne!(fp_of(9), fp_of(10));
    }

    #[test]
    fn as2_nan_and_signed_zero_fingerprints_match_normalized_numeric_semantics() {
        use crate::action::{Action, Charset};

        let push_fp = |value: Value| {
            let list = ActionList {
                actions: vec![Action::new(
                    0x96,
                    Op::Push {
                        values: vec![value],
                        pool: None,
                    },
                )],
                charset: Charset::Utf8,
                version: 6,
            };
            let mut ops = FxHashMap::default();
            let mut constants = Vec::new();
            as2_fingerprint(&list, &mut ops, &mut constants);
            constants
        };

        let payload_nan64 = f64::from_bits(0x7ff8_0000_0000_0123);
        let other_nan64 = f64::from_bits(0x7ff8_0000_0000_0456);
        assert_eq!(
            push_fp(Value::Double(f64::NAN)),
            push_fp(Value::Double(payload_nan64)),
            "AS2 NaN payloads normalize like AS3/normalized fingerprinting"
        );
        assert_eq!(push_fp(Value::Double(payload_nan64)), push_fp(Value::Double(other_nan64)));
        assert_eq!(
            push_fp(Value::Double(f64::NAN)),
            vec![hash_double_bits(b'd', f64::NAN)],
            "canonical NaN hash matches the AS3 convention"
        );

        let payload_nan32 = f32::from_bits(0x7fc0_0123);
        let other_nan32 = f32::from_bits(0x7fc0_0456);
        assert_eq!(push_fp(Value::Float(f32::NAN)), push_fp(Value::Float(payload_nan32)));
        assert_eq!(push_fp(Value::Float(payload_nan32)), push_fp(Value::Float(other_nan32)));
        assert_eq!(
            push_fp(Value::Float(f32::NAN)),
            vec![hash_float_bits(b'f', f32::NAN)]
        );
        assert_ne!(
            push_fp(Value::Double(f64::NAN)),
            push_fp(Value::Float(f32::NAN)),
            "double and float NaNs remain type-distinct"
        );

        // Signed zero stays distinct by existing design: -0.0 is observable at runtime.
        assert_ne!(push_fp(Value::Double(0.0)), push_fp(Value::Double(-0.0)));
        assert_ne!(push_fp(Value::Float(0.0)), push_fp(Value::Float(-0.0)));
        assert_ne!(push_fp(Value::Double(0.0)), push_fp(Value::Float(0.0)));
    }

    #[test]
    fn as3_fingerprint_includes_opt_u30_number_context_and_float4_operands() {
        // 0x22 pushconstant / OptU30 in the default dialect.
        let opt_u30 = |value: i64| {
            let abc = test_abc();
            let pools = AbcFastPools::new(&abc);
            let mut opcodes = FxHashMap::default();
            let mut constants = Vec::new();
            let mut immediates = Vec::new();
            as3_body_fingerprint(
                &abc,
                &pools,
                &disasm(vec![(0x22, vec![value])]),
                &mut opcodes,
                &mut constants,
                &mut immediates,
            );
            (constants, immediates)
        };
        let (a, ai) = opt_u30(7);
        let (b, bi) = opt_u30(8);
        assert_eq!(a, ai);
        assert_eq!(b, bi);
        assert_eq!(a.len(), 1);
        assert_ne!(a, b, "pushconstant OptU30 values must change the fingerprint");

        // NumberContext `*_p` opcodes (e.g. add_p 0xb5): packed precision and rounding bits matter.
        let number_context = |value: i64| {
            let abc = test_abc();
            let pools = AbcFastPools::new(&abc);
            let mut opcodes = FxHashMap::default();
            let mut constants = Vec::new();
            let mut immediates = Vec::new();
            as3_body_fingerprint(
                &abc,
                &pools,
                &disasm(vec![(0xb5, vec![value])]),
                &mut opcodes,
                &mut constants,
                &mut immediates,
            );
            (constants, immediates)
        };
        let (a, ai) = number_context(0);
        let (b, bi) = number_context(0 | (3 << 6));
        assert_eq!(a, ai);
        assert_eq!(b, bi);
        assert_eq!(a.len(), 1);
        assert_eq!(a, vec![hash_operand(b'p', 0)]);
        assert_eq!(b, vec![hash_operand(b'p', 3 << 6)]);
        assert_ne!(a, b, "NumberContext precision/rounding bits must change the fingerprint");

        // Float4Index (pushfloat4 0x54) values matter.
        let float4 = |value: i64| {
            let abc = test_abc();
            let pools = AbcFastPools::new(&abc);
            let mut opcodes = FxHashMap::default();
            let mut constants = Vec::new();
            let mut immediates = Vec::new();
            as3_body_fingerprint(
                &abc,
                &pools,
                &disasm(vec![(0x54, vec![value])]),
                &mut opcodes,
                &mut constants,
                &mut immediates,
            );
            (constants, immediates)
        };
        let (a, ai) = float4(0);
        let (b, bi) = float4(1);
        assert_eq!(a, ai);
        assert_eq!(b, bi);
        assert_eq!(a.len(), 1);
        assert_eq!(a, vec![hash_operand(b'4', 0)]);
        assert_ne!(a, b, "pushfloat4 indices must change the fingerprint");

        // Domain separation: the same raw operand in each operand kind hashes differently.
        assert_ne!(opt_u30(0).0, number_context(0).0);
        assert_ne!(number_context(0).0, float4(0).0);
        assert_ne!(opt_u30(0).0, float4(0).0);
    }

    #[test]
    fn as3_fingerprint_remaps_pool_ids_without_affecting_identity() {
        // Same constants at different pool ordinals must yield identical templates even with
        // special operands mixed in.
        let fingerprint = |swap: bool| {
            let mut abc = test_abc();
            abc.constants.ints = if swap {
                vec![0, 22, 11, 33]
            } else {
                vec![0, 11, 22, 33]
            };
            abc.constants.doubles = if swap {
                vec![f64::NAN, 9.5, 3.25]
            } else {
                vec![f64::NAN, 3.25, 9.5]
            };
            abc.constants.floats = if swap {
                vec![f32::NAN, 5.5, 2.5]
            } else {
                vec![f32::NAN, 2.5, 5.5]
            };
            let int_a = if swap { 2 } else { 1 };
            let int_b = if swap { 1 } else { 2 };
            let double_a = if swap { 2 } else { 1 };
            let double_b = if swap { 1 } else { 2 };
            let float_a = if swap { 2 } else { 1 };
            let float_b = if swap { 1 } else { 2 };
            let pools = AbcFastPools::new(&abc);
            let mut opcodes = FxHashMap::default();
            let mut constants = Vec::new();
            let mut immediates = Vec::new();
            as3_body_fingerprint(
                &abc,
                &pools,
                &disasm(vec![
                    (0x24, vec![7]),
                    (0x2d, vec![int_a as i64]),
                    (0x2d, vec![int_b as i64]),
                    (0x2f, vec![double_a as i64]),
                    (0x2f, vec![double_b as i64]),
                    (0x54, vec![float_a as i64]),
                    (0x54, vec![float_b as i64]),
                    (0x22, vec![9]),
                    (0xb5, vec![5 << 6]),
                ]),
                &mut opcodes,
                &mut constants,
                &mut immediates,
            );
            (opcodes, constants, immediates)
        };
        let (ops_a, mut const_a, mut imm_a) = fingerprint(false);
        let (ops_b, mut const_b, mut imm_b) = fingerprint(true);
        const_a.sort_unstable();
        const_b.sort_unstable();
        imm_a.sort_unstable();
        imm_b.sort_unstable();
        assert_eq!(ops_a, ops_b, "opcode histograms ignore pool ids");
        assert_eq!(const_a, const_b, "constant values resolve through remapped pool ids");
        assert_eq!(imm_a, imm_b, "immediates resolve through remapped pool ids");
    }

    #[test]
    fn as2_fingerprint_retains_unresolved_constants_and_uses_path_sensitive_pools() {
        use crate::action::{read_action_list, Action, Charset};

        let unresolved_fp = |idx: u16| {
            let list = ActionList {
                actions: vec![Action::new(
                    0x96,
                    Op::Push {
                        values: vec![Value::Constant(idx)],
                        pool: None,
                    },
                )],
                charset: Charset::Utf8,
                version: 6,
            };
            let mut ops = FxHashMap::default();
            let mut consts = Vec::new();
            as2_fingerprint(&list, &mut ops, &mut consts);
            consts
        };
        let c0 = unresolved_fp(0);
        let c1 = unresolved_fp(1);
        assert_eq!(c0.len(), 1);
        assert_ne!(c0, c1, "unresolved constant indices must be retained and distinct");

        // Branching pools: taken branch sets ["beta"], fallthrough sets ["alpha"], then merge
        // before `Push constant0`. Path-sensitive resolution must abstain and keep index 0,
        // matching neither resolved "alpha" nor resolved "beta".
        let mut bytes = Vec::new();
        let cpool = |s: &str| {
            let mut payload = vec![1, 0];
            payload.extend_from_slice(s.as_bytes());
            payload.push(0);
            let mut out = vec![0x88];
            out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
            out.extend_from_slice(&payload);
            out
        };
        let alpha = cpool("alpha");
        let beta = cpool("beta");
        let if_offset = (alpha.len() + 5) as i16;
        bytes.extend_from_slice(&[0x9d, 2, 0]);
        bytes.extend_from_slice(&if_offset.to_le_bytes());
        bytes.extend_from_slice(&alpha);
        let jmp_offset = beta.len() as i16;
        bytes.extend_from_slice(&[0x99, 2, 0]);
        bytes.extend_from_slice(&jmp_offset.to_le_bytes());
        bytes.extend_from_slice(&beta);
        bytes.extend_from_slice(&[0x96, 2, 0, 8, 0, 0x00]);

        let list = read_action_list(&bytes, 0, bytes.len(), 6);
        let mut ops = FxHashMap::default();
        let mut consts = Vec::new();
        as2_fingerprint(&list, &mut ops, &mut consts);
        assert_eq!(consts, c0, "ambiguous merged pool must hash unresolved constant index 0");
        assert_ne!(consts[0], hash_tag_str(b's', "alpha"));
        assert_ne!(consts[0], hash_tag_str(b's', "beta"));
    }
}
