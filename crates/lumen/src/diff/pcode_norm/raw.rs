//! Diff-local raw AVM2 disassembler.
//!
//! Built on the shared public opcode table (`crate::abc::opcodes`) without changing its
//! zeroing behavior: this pass never rewrites unreachable branch offsets, distinguishes
//! uncovered raw bytes from decoded `0x02 nop`, and validates branch targets against the
//! original decoded offsets. `callinterface` decodes its real multiname + argcount pair
//! locally.

use std::collections::VecDeque;
use std::sync::OnceLock;

use crate::abc::opcodes::{
    Dialect, Instruction, OpDef, Operand, JUMP, LOOKUPSWITCH, NO_FP, NOP, OPS,
};
use crate::abc::read_u30;
use crate::io::Reader;

static FLOAT_OP_DEFS: [OpDef; 3] = [
    OpDef { code: 0x22, name: "pushfloat", operands: &[Operand::FloatIndex], flags: NO_FP },
    OpDef { code: 0x79, name: "convert_f", operands: &[], flags: NO_FP },
    OpDef { code: 0x7a, name: "unplus", operands: &[], flags: NO_FP },
];

static DECIMAL_OP_DEFS: [OpDef; 2] = [
    OpDef { code: 0x79, name: "convert_m", operands: &[], flags: NO_FP },
    OpDef { code: 0x7a, name: "convert_m_p", operands: &[Operand::NumberContext], flags: NO_FP },
];

static BASE_OP_DEFS: OnceLock<[Option<OpDef>; 256]> = OnceLock::new();

fn base_op_defs() -> &'static [Option<OpDef>; 256] {
    BASE_OP_DEFS.get_or_init(|| {
        let mut table: [Option<OpDef>; 256] = [const { None }; 256];
        for &(code, name, operands, flags) in OPS {
            table[code as usize] = Some(OpDef { code, name, operands, flags });
        }
        // The real callinterface wire layout is multiname index + argc, not a class index.
        table[0x4d] = Some(OpDef {
            code: 0x4d,
            name: "callinterface",
            operands: &[Operand::MultinameIndex, Operand::ArgCount],
            flags: NO_FP,
        });
        table
    })
}

fn def_ref_in(code: u8, dialect: Dialect) -> Option<&'static OpDef> {
    if dialect.float {
        if let Some(d) = FLOAT_OP_DEFS.iter().find(|o| o.code == code) {
            return Some(d);
        }
    }
    if dialect.decimal {
        if let Some(d) = DECIMAL_OP_DEFS.iter().find(|o| o.code == code) {
            return Some(d);
        }
    }
    base_op_defs()[code as usize].as_ref()
}

#[cfg(test)]
pub(in crate::diff) fn def_in(code: u8, dialect: Dialect) -> Option<OpDef> {
    def_ref_in(code, dialect).map(|d| OpDef {
        code: d.code,
        name: d.name,
        operands: d.operands,
        flags: d.flags,
    })
}

fn s24(r: &mut Reader) -> Result<i64, ()> {
    let b = r.bytes(3).map_err(|_| ())?;
    let v = b[0] as i32 | (b[1] as i32) << 8 | (b[2] as i32) << 16;
    Ok(((v << 8) >> 8) as i64)
}

/// One entry of [`Disassembly`]: either a decoded instruction (including real `0x02 nop`)
/// or a raw uncovered byte left over from failed/unreached decoding.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::diff) enum DisasmItem {
    Decoded(Instruction),
    RawByte { offset: usize, byte: u8 },
}

impl DisasmItem {
    pub(in crate::diff) fn offset(&self) -> usize {
        match self {
            DisasmItem::Decoded(ins) => ins.offset,
            DisasmItem::RawByte { offset, .. } => *offset,
        }
    }

    pub(in crate::diff) fn as_instruction(&self) -> Option<&Instruction> {
        match self {
            DisasmItem::Decoded(ins) => Some(ins),
            DisasmItem::RawByte { .. } => None,
        }
    }

    pub(in crate::diff) fn is_raw(&self) -> bool {
        matches!(self, DisasmItem::RawByte { .. })
    }
}

/// Raw disassembly result preserving original unreachable branch/switch offsets and keeping
/// uncovered bytes distinct from decoded `0x02 nop` instructions. `has_failures` covers decode
/// failures, overlapping instruction spans, and invalid branch targets in both reachable and
/// unreachable code.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::diff) struct Disassembly {
    pub items: Vec<DisasmItem>,
    pub has_failures: bool,
}

/// Signed jump/switch target address for `operand_index`, without wrapping negative targets.
pub(in crate::diff) fn target_i64(ins: &Instruction, operand_index: usize) -> Option<i64> {
    let v = *ins.operands.get(operand_index)?;
    match ins.kinds.get(operand_index) {
        Some(Operand::Offset) => (ins.offset as i64).checked_add(ins.len as i64)?.checked_add(v),
        Some(Operand::CaseBaseoffset) => (ins.offset as i64).checked_add(v),
        _ if operand_index >= 2 && ins.kinds.get(1) == Some(&Operand::OptCaseOffsets) => {
            (ins.offset as i64).checked_add(v)
        }
        _ => None,
    }
}

/// Zero-allocation decoder for a single instruction at `offset` using `Dialect::default()`.
#[cfg(test)]
pub(in crate::diff) fn decode_instruction_at(
    code: &[u8],
    offset: usize,
    operands: &mut Vec<i64>,
) -> Option<(&'static OpDef, usize)> {
    decode_instruction_at_in(code, offset, Dialect::default(), operands)
}

/// Zero-allocation decoder for a single instruction at `offset` under `dialect`.
/// Populates `operands` (reusing caller capacity) and returns `(op_def, ins_len)`, or `None` on
/// out-of-bounds, unknown opcode, or truncated operands.
pub(in crate::diff) fn decode_instruction_at_in(
    code: &[u8],
    offset: usize,
    dialect: Dialect,
    operands: &mut Vec<i64>,
) -> Option<(&'static OpDef, usize)> {
    operands.clear();
    let op = *code.get(offset)?;
    let d = def_ref_in(op, dialect)?;
    let mut r = Reader::new(code);
    r.skip(offset + 1).ok()?;
    for o in d.operands {
        match o {
            Operand::Offset | Operand::CaseBaseoffset => operands.push(s24(&mut r).ok()?),
            Operand::OptCaseOffsets => {
                let count = read_u30(&mut r).ok()?;
                let needed = count.checked_add(1)?.checked_mul(3)?;
                if r.pos().checked_add(needed)? > code.len() {
                    operands.clear();
                    return None;
                }
                operands.push(count as i64);
                for _ in 0..=count {
                    operands.push(s24(&mut r).ok()?);
                }
            }
            Operand::OptS8 => operands.push(r.i8().ok()? as i64),
            Operand::OptS16 => operands.push(read_u30(&mut r).ok()? as u16 as i16 as i64),
            Operand::ScopeIndex if op == 0x65 => operands.push(r.u8().ok()? as i64),
            Operand::DebugType | Operand::RegisterIndex => operands.push(r.u8().ok()? as i64),
            _ => operands.push(read_u30(&mut r).ok()? as i64),
        }
    }
    Some((d, r.pos() - offset))
}

fn is_exit(op: u8) -> bool {
    matches!(op, 0x03 | 0x47 | 0x48)
}

fn is_branch(op: u8) -> bool {
    matches!(op, 0x0c..=0x1a) && op != JUMP
}

/// Only an instruction start is an executable destination (AVM2 §3.4).
fn target_on_boundary(
    target: Option<i64>,
    n: i64,
    owner: &[Option<usize>],
    found: &[Instruction],
) -> bool {
    let Some(t) = target else { return false };
    if t < 0 || t >= n {
        return false;
    }
    owner
        .get(t as usize)
        .copied()
        .flatten()
        .is_some_and(|idx| found[idx].offset == t as usize)
}

/// Whether any jump, conditional branch or lookupswitch case offset in `ins` has an invalid
/// target (negative, past the end, or landing inside an instruction).
fn has_invalid_target(
    ins: &Instruction,
    n: i64,
    owner: &[Option<usize>],
    found: &[Instruction],
) -> bool {
    ins.kinds
        .iter()
        .enumerate()
        .any(|(i, kind)| match kind {
            Operand::Offset | Operand::CaseBaseoffset => {
                !target_on_boundary(target_i64(ins, i), n, owner, found)
            }
            Operand::OptCaseOffsets => (i + 1..ins.operands.len())
                .any(|j| !target_on_boundary(target_i64(ins, j), n, owner, found)),
            _ => false,
        })
}

type RawParts = (Vec<Instruction>, Vec<bool>, bool, bool);

fn disassemble_raw_impl(code: &[u8], handlers: &[usize], dialect: Dialect) -> RawParts {
    let n = code.len();
    let mut owner: Vec<Option<usize>> = vec![None; n];
    let mut found: Vec<Instruction> = Vec::new();
    let mut decode_error = false;
    let mut overlap_error = false;
    // An exception handler target at or past the end of the code cannot decode to an instruction;
    // treat it as an undecodable body so raw and linear recovery agree on `has_failures`.
    if handlers.iter().any(|&handler| handler >= n) {
        decode_error = true;
    }
    let mut addresses: VecDeque<usize> = VecDeque::from(vec![0]);
    addresses.extend(handlers.iter().copied());
    let mut switches: VecDeque<usize> = Default::default();
    let mut unreached: VecDeque<usize> = Default::default();

    loop {
        let (mut pos, mut is_switch, follow) = if let Some(a) = addresses.pop_front() {
            (a, false, true)
        } else if let Some(a) = switches.pop_front() {
            (a, true, true)
        } else if let Some(a) = unreached.pop_front() {
            (a, false, false)
        } else {
            break;
        };
        'path: while pos < n {
            if let Some(idx) = owner[pos] {
                if found[idx].offset != pos {
                    overlap_error = true;
                }
                break;
            }
            let start = pos;
            let op = code[pos];
            let Some(d) = def_ref_in(op, dialect) else {
                decode_error = true;
                break;
            };
            if op == LOOKUPSWITCH {
                if !is_switch {
                    switches.push_back(start);
                    break;
                }
                is_switch = false;
            }
            let mut r = Reader::new(code);
            let _ = r.skip(start + 1);
            let mut operands = Vec::with_capacity(d.operands.len());
            let ok = (|| -> Result<(), ()> {
                for o in d.operands {
                    match o {
                        Operand::Offset | Operand::CaseBaseoffset => {
                            operands.push(s24(&mut r)?);
                        }
                        Operand::OptCaseOffsets => {
                            let count = read_u30(&mut r).map_err(|_| ())?;
                            let needed = count
                                .checked_add(1)
                                .and_then(|c| c.checked_mul(3))
                                .ok_or(())?;
                            let end = r.pos().checked_add(needed).ok_or(())?;
                            if end > n || (start..end).any(|a| owner[a].is_some()) {
                                return Err(());
                            }
                            operands.push(count as i64);
                            for _ in 0..=count {
                                operands.push(s24(&mut r)?);
                            }
                        }
                        Operand::OptS8 => operands.push(r.i8().map_err(|_| ())? as i64),
                        Operand::OptS16 => {
                            operands.push(read_u30(&mut r).map_err(|_| ())? as u16 as i16 as i64);
                        }
                        Operand::ScopeIndex if op == 0x65 => {
                            operands.push(r.u8().map_err(|_| ())? as i64);
                        }
                        Operand::DebugType | Operand::RegisterIndex => {
                            operands.push(r.u8().map_err(|_| ())? as i64);
                        }
                        _ => operands.push(read_u30(&mut r).map_err(|_| ())? as i64),
                    }
                }
                Ok(())
            })();
            if ok.is_err() {
                decode_error = true;
                break;
            }
            let end = r.pos();
            if (start..end).any(|a| owner[a].is_some()) {
                overlap_error = true;
                break;
            }
            let ins = Instruction {
                offset: start,
                len: end - start,
                code: op,
                name: d.name,
                kinds: d.operands,
                operands,
            };
            let mut stop = false;
            if is_branch(op) {
                if follow {
                    if let Some(t) = (end as i64)
                        .checked_add(ins.operands[0])
                        .and_then(|t| usize::try_from(t).ok())
                    {
                        addresses.push_back(t);
                    }
                }
            } else if op == JUMP {
                if follow {
                    if let Some(t) = (end as i64)
                        .checked_add(ins.operands[0])
                        .and_then(|t| usize::try_from(t).ok())
                    {
                        addresses.push_back(t);
                    }
                    unreached.push_back(end);
                    stop = true;
                }
            } else if is_exit(op) && follow {
                unreached.push_back(end);
                stop = true;
            } else if op == LOOKUPSWITCH {
                if follow {
                    if let Some(t) = (start as i64)
                        .checked_add(ins.operands[0])
                        .and_then(|t| usize::try_from(t).ok())
                    {
                        addresses.push_back(t);
                    }
                    for v in &ins.operands[2..] {
                        if let Some(t) = (start as i64)
                            .checked_add(*v)
                            .and_then(|t| usize::try_from(t).ok())
                        {
                            addresses.push_back(t);
                        }
                    }
                    unreached.push_back(end);
                    stop = true;
                }
            }
            let idx = found.len();
            for slot in &mut owner[start..end] {
                *slot = Some(idx);
            }
            found.push(ins);
            if stop {
                break 'path;
            }
            pos = end;
        }
    }

    let n_i64 = i64::try_from(n).unwrap_or(i64::MAX);
    if found
        .iter()
        .any(|ins| has_invalid_target(ins, n_i64, &owner, &found))
    {
        overlap_error = true;
    }

    let mut out = Vec::with_capacity(found.len());
    let mut is_decoded = Vec::with_capacity(found.len());
    let mut i = 0;
    while i < n {
        match owner[i] {
            Some(idx) => {
                let ins = found[idx].clone();
                i += ins.len;
                out.push(ins);
                is_decoded.push(true);
            }
            None => {
                out.push(Instruction {
                    offset: i,
                    len: 1,
                    code: NOP,
                    name: "nop",
                    kinds: &[],
                    operands: Vec::new(),
                });
                is_decoded.push(false);
                i += 1;
            }
        }
    }
    (out, is_decoded, decode_error, overlap_error)
}

/// Raw disassembly plus separate `(decode_error, overlap_error)` flags so jump-repair passes
/// can repair overlapping/broken targets while rejecting undecodable bytecode.
pub(in crate::diff) fn disassemble_checked_raw_parts(
    code: &[u8],
    handlers: &[usize],
    dialect: Dialect,
) -> (Disassembly, bool, bool) {
    let (out, is_decoded, decode_error, overlap_error) = disassemble_raw_impl(code, handlers, dialect);
    let items = out
        .into_iter()
        .zip(is_decoded)
        .map(|(ins, decoded)| {
            if decoded {
                DisasmItem::Decoded(ins)
            } else {
                DisasmItem::RawByte {
                    offset: ins.offset,
                    byte: code[ins.offset],
                }
            }
        })
        .collect();
    (
        Disassembly {
            items,
            has_failures: decode_error || overlap_error,
        },
        decode_error,
        overlap_error,
    )
}

/// Raw disassembly preserving original unreachable offsets and distinguishing decoded `nop`
/// from uncovered raw bytes. `has_failures` covers decode failures, overlaps and invalid
/// branch targets in both reachable and unreachable code.
pub(in crate::diff) fn disassemble_checked_raw(
    code: &[u8],
    handlers: &[usize],
    dialect: Dialect,
) -> Disassembly {
    disassemble_checked_raw_parts(code, handlers, dialect).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callinterface_has_multiname_and_argcount() {
        let d = def_in(0x4d, Dialect::default()).unwrap();
        assert_eq!(d.name, "callinterface");
        assert_eq!(d.operands, &[Operand::MultinameIndex, Operand::ArgCount]);
    }

    #[test]
    fn raw_disassembly_preserves_unreachable_offsets_and_distinguishes_raw_bytes() {
        // returnvoid (0x47), unreachable jump +5 (0x10 05 00 00), decoded nop (0x02), invalid opcode (0x7c -> RawByte).
        let code = [0x47, 0x10, 0x05, 0x00, 0x00, 0x02, 0x7c];
        let raw = disassemble_checked_raw(&code, &[], Dialect::default());
        assert!(raw.has_failures);
        assert_eq!(raw.items.len(), 4);
        assert_eq!(raw.items[0].as_instruction().unwrap().code, 0x47);
        let jmp = raw.items[1].as_instruction().unwrap();
        assert_eq!(jmp.code, JUMP);
        assert_eq!(jmp.operands, vec![5]);
        assert_eq!(target_i64(jmp, 0), Some(10));
        assert_eq!(raw.items[2].as_instruction().unwrap().code, NOP);
        assert_eq!(raw.items[3], DisasmItem::RawByte { offset: 6, byte: 0x7c });

        // Branch into middle of a decoded instruction:
        // 0: iftrue +1 (0x11, 0x01, 0x00, 0x00 -> target 5), 4: pushbyte 1 (0x24, 0x01)
        // Fallthrough decodes pushbyte at 4..6; branch target 5 lands mid-instruction!
        let collision = [0x11, 0x01, 0x00, 0x00, 0x24, 0x01];
        let raw_col = disassemble_checked_raw(&collision, &[], Dialect::default());
        assert!(raw_col.has_failures);

        // Normal merge to instruction boundary is NOT a failure:
        // 0: iftrue +0 (target 4), 4: returnvoid (0x47)
        let normal_merge = [0x11, 0x00, 0x00, 0x00, 0x47];
        let raw_ok = disassemble_checked_raw(&normal_merge, &[], Dialect::default());
        assert!(!raw_ok.has_failures);
    }

    #[test]
    fn target_i64_and_decode_instruction_at_handle_edge_cases() {
        // Negative jump target: offset 0, len 4, offset operand -10 -> -6 (no usize wrap)
        let neg_code = [0x10, 0xf6, 0xff, 0xff];
        let mut ops = Vec::new();
        let (d, len) = decode_instruction_at(&neg_code, 0, &mut ops).unwrap();
        assert_eq!(d.code, JUMP);
        assert_eq!(len, 4);
        assert_eq!(ops, vec![-10]);
        let ins = Instruction {
            offset: 0,
            len,
            code: d.code,
            name: d.name,
            kinds: d.operands,
            operands: ops.clone(),
        };
        assert_eq!(target_i64(&ins, 0), Some(-6));
        assert_eq!(target_i64(&ins, 1), None);

        // LookupSwitch parity & target_i64
        let sw_code = [0x24, 0xff, 0x10, 0, 0, 0, 0x1b, 2, 0, 0, 1, 0xff, 0xff, 0xff, 0x03, 0x00, 0x00];
        let (sw_def, sw_len) = decode_instruction_at(&sw_code, 6, &mut ops).unwrap();
        assert_eq!(sw_def.code, LOOKUPSWITCH);
        assert_eq!(sw_len, 11);
        assert_eq!(ops, vec![2, 1, -1, 3]);
        let sw_ins = Instruction {
            offset: 6,
            len: sw_len,
            code: sw_def.code,
            name: sw_def.name,
            kinds: sw_def.operands,
            operands: ops.clone(),
        };
        assert_eq!(target_i64(&sw_ins, 0), Some(8));
        assert_eq!(target_i64(&sw_ins, 1), None);
        assert_eq!(target_i64(&sw_ins, 2), Some(5));
        assert_eq!(target_i64(&sw_ins, 3), Some(9));

        // Truncated / invalid / OOB
        assert!(decode_instruction_at(&[0x7c], 0, &mut ops).is_none());
        assert!(decode_instruction_at(&[0x47], 1, &mut ops).is_none());
        assert!(decode_instruction_at(&[0x2d, 0x80], 0, &mut ops).is_none());
        assert!(decode_instruction_at(&[0x1b, 0, 0, 0, 5, 0, 0, 0], 0, &mut ops).is_none());

        let sw_neg = Instruction {
            offset: 2,
            len: 11,
            code: LOOKUPSWITCH,
            name: "lookupswitch",
            kinds: &[Operand::CaseBaseoffset, Operand::OptCaseOffsets],
            operands: vec![-5, 1, -3, 4],
        };
        assert_eq!(target_i64(&sw_neg, 0), Some(-3));
        assert_eq!(target_i64(&sw_neg, 2), Some(-1));
        assert_eq!(target_i64(&sw_neg, 3), Some(6));

        // Raw overlap detection flags mid-instruction branch collisions.
        let collision = [0x11, 0x01, 0x00, 0x00, 0x24, 0x01];
        let (_, decode_error, overlap_error) =
            disassemble_checked_raw_parts(&collision, &[], Dialect::default());
        assert!(!decode_error);
        assert!(overlap_error);
    }

    #[test]
    fn unreachable_branch_targets_are_validated_in_raw_mode() {
        // returnvoid (0x47), then an unreachable iftrue at 1 (+1 lands inside pushbyte at 5..7).
        let unreachable_mid = [0x47, 0x11, 0x01, 0x00, 0x00, 0x24, 0x01, 0x47];
        let raw = disassemble_checked_raw(&unreachable_mid, &[], Dialect::default());
        assert!(raw.has_failures);
        let raw_branch = raw
            .items
            .iter()
            .filter_map(DisasmItem::as_instruction)
            .find(|i| i.code == 0x11)
            .unwrap();
        assert_eq!(
            raw_branch.operands,
            vec![1],
            "raw mode preserves the damaged original offset"
        );
        assert_eq!(target_i64(raw_branch, 0), Some(6));

        // Negative and out-of-range unreachable targets.
        let unreachable_negative = [0x47, 0x10, 0xf0, 0xff, 0xff, 0x47]; // jump -16 from end 5 -> -11
        let raw = disassemble_checked_raw(&unreachable_negative, &[], Dialect::default());
        assert!(raw.has_failures);
        let branch = raw
            .items
            .iter()
            .filter_map(DisasmItem::as_instruction)
            .find(|i| i.code == JUMP)
            .unwrap();
        assert_eq!(target_i64(branch, 0), Some(-11));

        let unreachable_past_end = [0x47, 0x11, 0x64, 0x00, 0x00, 0x47]; // iftrue +100 -> 105
        let raw = disassemble_checked_raw(&unreachable_past_end, &[], Dialect::default());
        assert!(raw.has_failures);
        let branch = raw
            .items
            .iter()
            .filter_map(DisasmItem::as_instruction)
            .find(|i| i.code == 0x11)
            .unwrap();
        assert_eq!(target_i64(branch, 0), Some(105));

        // A legal nested unreachable control-flow graph is not damaged.
        let legal_nested = [
            0x47, // 0: returnvoid (reachable)
            0x11, 0x00, 0x00, 0x00, // 1: iftrue -> 5 (unreachable)
            0x11, 0x00, 0x00, 0x00, // 5: iftrue -> 9 (unreachable)
            0x47, // 9: returnvoid
        ];
        let raw = disassemble_checked_raw(&legal_nested, &[], Dialect::default());
        assert!(!raw.has_failures);
        let targets: Vec<_> = raw
            .items
            .iter()
            .filter_map(DisasmItem::as_instruction)
            .filter(|i| i.code == 0x11)
            .map(|i| target_i64(i, 0).unwrap())
            .collect();
        assert_eq!(targets, vec![5, 9], "raw mode preserves both legal targets");
    }

    #[test]
    fn unreachable_lookupswitch_targets_validate_in_raw_mode() {
        // returnvoid; unreachable lookupswitch at 1 with count=1. The instruction spans
        // bytes 1..12 (len 11). Case offsets are relative to the switch start (1):
        // case 0 = +0 -> 1 (the switch's own start, a valid boundary), case 1 = +5 -> 6
        // (inside the lookupswitch's operand bytes: mid-instruction, invalid).
        let mid_switch = [
            0x47, // 0: returnvoid
            0x1b, 0x00, 0x00, 0x00, // 1: lookupswitch base +0
            0x01, // 5: count = 1 (two cases: default base + cases 0 and 1)
            0x00, 0x00, 0x00, // 6: case offset 0 -> 1
            0x05, 0x00, 0x00, // 9: case offset 5 -> 6 (mid-instruction)
        ];
        let raw = disassemble_checked_raw(&mid_switch, &[], Dialect::default());
        assert!(raw.has_failures);
        let raw_switch = raw
            .items
            .iter()
            .filter_map(DisasmItem::as_instruction)
            .find(|i| i.code == LOOKUPSWITCH)
            .unwrap();
        assert_eq!(raw_switch.operands, vec![0, 1, 0, 5]);
        assert_eq!(target_i64(raw_switch, 0), Some(1));
        assert_eq!(target_i64(raw_switch, 2), Some(1));
        assert_eq!(target_i64(raw_switch, 3), Some(6));

        // Past-end case target (offset 20 from start 1 -> 21, beyond code end 12).
        let past_end = [
            0x47,
            0x1b, 0x00, 0x00, 0x00,
            0x01,
            0x00, 0x00, 0x00,
            0x14, 0x00, 0x00,
        ];
        let raw = disassemble_checked_raw(&past_end, &[], Dialect::default());
        assert!(raw.has_failures);

        // Legal unreachable lookupswitch: base and both cases point at the unreachable
        // returnvoid at 12 (offset +11 from start 1, a real instruction boundary).
        let legal = [
            0x47, // 0: returnvoid (reachable)
            0x1b, 0x0b, 0x00, 0x00, // 1: lookupswitch base +11 -> 12
            0x01, // 5: count = 1
            0x0b, 0x00, 0x00, // 6: case 0 +11 -> 12
            0x0b, 0x00, 0x00, // 9: case 1 +11 -> 12
            0x47, // 12: unreachable returnvoid
        ];
        let raw = disassemble_checked_raw(&legal, &[], Dialect::default());
        assert!(!raw.has_failures);
        let raw_switch = raw
            .items
            .iter()
            .filter_map(DisasmItem::as_instruction)
            .find(|i| i.code == LOOKUPSWITCH)
            .unwrap();
        assert_eq!(raw_switch.operands, vec![11, 1, 11, 11]);
        assert_eq!(target_i64(raw_switch, 0), Some(12));
        assert_eq!(target_i64(raw_switch, 2), Some(12));
        assert_eq!(target_i64(raw_switch, 3), Some(12));

        // A truncated lookupswitch (missing case operand) reports a decode failure, not a panic.
        let truncated = [0x47, 0x1b, 0x00, 0x00, 0x00, 0x01];
        let (_, decode_error, _) =
            disassemble_checked_raw_parts(&truncated, &[], Dialect::default());
        assert!(decode_error);
        let raw = disassemble_checked_raw(&truncated, &[], Dialect::default());
        assert!(raw.has_failures);
    }
}
