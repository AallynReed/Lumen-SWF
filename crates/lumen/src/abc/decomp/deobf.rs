//! Automatic AS3 deobfuscation: trap removal passes over a method's instruction list.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;

use super::code::{op, Code, Ins, Lit};
use super::ctx::Ctx;
use super::ecma::result_as_bool;
use super::item::*;
use super::ld::Ld;
use super::stack::Stack;
use super::translate::Tr;
use crate::abc::opcodes::Operand;
use crate::abc::{method_flags, Abc, Exception, MethodBody, TraitData};

const EXECUTION_LIMIT: usize = 30000;

/// Why a pass stopped; the caller falls back to the raw body.
struct Abort;

type R<T> = Result<T, Abort>;

type St = Rc<RefCell<Stack>>;

fn new_stack(path: bool) -> St {
    let mut s = Stack::new(path, Rc::new(Cell::new(0)));
    s.no_push_to_output = true;
    Rc::new(RefCell::new(s))
}

fn deob_pop() -> Ins {
    Ins::make(op::POP, Some("deobfuscatepop"), Vec::new(), None)
}

fn is_pop(i: &Ins) -> bool {
    i.code == op::POP
}

/// `getNotCoerced`.
fn not_coerced(it: &It) -> It {
    let b = it.borrow();
    match &b.k {
        K::Coerce { .. } | K::Convert { .. } => not_coerced(b.value.as_ref().expect("value")),
        _ => it.clone(),
    }
}

/// Instructions `executeInstructions` may run through.
fn executable(name: &str) -> bool {
    matches!(
        name,
        "pushbyte" | "pushshort" | "pushint" | "pushdouble" | "pushstring" | "pushnull" | "pushundefined" | "pushfalse" | "pushtrue" | "dup" | "swap" | "add" | "add_i" | "subtract" | "subtract_i" | "modulo"
            | "multiply" | "multiply_i" | "divide" | "bitand" | "bitxor" | "bitor" | "lshift" | "rshift" | "urshift" | "equals" | "not" | "negate" | "negate_i" | "increment" | "increment_i" | "decrement"
            | "decrement_i" | "jump" | "iftrue" | "iffalse" | "ifeq" | "ifne" | "iflt" | "ifle" | "ifgt" | "ifge" | "ifstricteq" | "ifstrictne" | "ifnlt" | "ifnle" | "ifngt" | "ifnge" | "lessequals"
            | "greaterequals" | "greaterthan" | "lessthan" | "bitnot" | "strictequals" | "pop" | "deobfuscatepop" | "getlocal" | "getlocal0" | "getlocal1" | "getlocal2" | "getlocal3"
            | "newfunction" | "newarray" | "newobject" | "getproperty" | "coerce" | "coerce_a" | "coerce_b" | "coerce_d" | "coerce_i" | "coerce_o" | "coerce_s" | "coerce_u" | "convert_b" | "convert_d"
            | "convert_i" | "convert_o" | "convert_s" | "convert_u" | "convert_f" | "convert_f4" | "convert_m" | "convert_m_p" | "construct" | "call" | "typeof" | "debugline" | "debugfile" | "debug" | "nop"
    )
}

fn simple_push(i: &Ins) -> bool {
    matches!(i.name, "pushbyte" | "pushdouble" | "pushfalse" | "pushint" | "pushnan" | "pushnull" | "pushshort" | "pushstring" | "pushtrue" | "pushuint" | "pushundefined")
}

struct Deob<'c, 'a> {
    tr: Tr<'c, 'a>,
    reserved: usize,
    max_regs: usize,
    /// Constants new pushes add to the pool, as `getIntId(..., true)` would.
    extra_ints: Vec<i32>,
    extra_doubles: Vec<f64>,
    extra_strings: Vec<String>,
}

impl<'c, 'a> Deob<'c, 'a> {
    fn code(&self) -> &Code {
        &self.tr.code
    }

    fn code_mut(&mut self) -> &mut Code {
        &mut self.tr.code
    }

    fn pops(&self, i: &Ins) -> usize {
        self.tr.stack_effect(i).0.max(0) as usize
    }

    fn new_ld(&self) -> Ld {
        let ld = Ld::new(Rc::new(Cell::new(0)));
        ld.local_regs.borrow_mut().clear();
        ld
    }

    /// `initLocalRegs`: parameters are not compile time, other registers start undefined.
    fn init_regs(&self, ld: &Ld) {
        let mut regs = ld.local_regs.borrow_mut();
        regs.clear();
        for i in 0..self.reserved.max(self.max_regs) {
            regs.insert(i as i32, if i < self.reserved { mk(K::Unparsed(String::new()), None, None, prec::PRIMARY, None) } else { undefined(None, None) });
        }
    }

    fn reset(&self, ld: &mut Ld) {
        ld.scope_stack.borrow_mut().clear();
        ld.local_scope_stack.borrow_mut().clear();
        ld.local_reg_assignment_ips.borrow_mut().clear();
        self.init_regs(ld);
    }

    /// Translates `ins` at `ip`, standing in for the instruction there.
    fn translate(&mut self, ld: &mut Ld, out: &List, st: &St, ip: usize, ins: Option<&Ins>) -> R<()> {
        let saved = ins.map(|i| std::mem::replace(&mut self.tr.code.ins[ip], i.clone()));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.tr.translate_one(ld, out, st, ip)));
        if let Some(s) = saved {
            self.tr.code.ins[ip] = s;
        }
        r.map_err(|e| if super::method::is_timeout(&*e) { std::panic::resume_unwind(e) } else { Abort })
    }

    fn pool_index<T: PartialEq + Clone>(pool: &[T], extra: &mut Vec<T>, v: &T) -> i64 {
        if let Some(p) = pool.iter().skip(1).position(|x| x == v) {
            return p as i64 + 1;
        }
        let base = pool.len().max(1);
        if let Some(p) = extra.iter().position(|x| x == v) {
            return (base + p) as i64;
        }
        extra.push(v.clone());
        (base + extra.len() - 1) as i64
    }

    /// `makePush`.
    fn make_push(&mut self, it: &It) -> Option<Ins> {
        let k = it.borrow().k.clone();
        let c = &self.tr.ctx.abc.constants;
        Some(match k {
            K::IntegerValueA { v, .. } => {
                if (-128..=127).contains(&v) {
                    Ins::make(0x24, None, vec![v as i64], Some(Lit::Int(v)))
                } else if (-32768..=32767).contains(&v) {
                    Ins::make(0x25, None, vec![(v & 0xffff) as i64], Some(Lit::Int(v)))
                } else {
                    let i = Self::pool_index(&c.ints, &mut self.extra_ints, &v);
                    Ins::make(0x2d, None, vec![i], Some(Lit::Int(v)))
                }
            }
            K::DoubleValue(d) => {
                let i = match c.doubles.iter().skip(1).position(|x| x.to_bits() == d.to_bits()) {
                    Some(p) => p as i64 + 1,
                    None => Self::pool_index(&c.doubles, &mut self.extra_doubles, &d),
                };
                Ins::make(0x2f, None, vec![i], Some(Lit::Double(d)))
            }
            K::Str(s) => {
                let i = Self::pool_index(&c.strings, &mut self.extra_strings, &s);
                Ins::make(0x2c, None, vec![i], Some(Lit::Str(s)))
            }
            K::True => Ins::make(0x26, None, Vec::new(), None),
            K::False => Ins::make(0x27, None, Vec::new(), None),
            K::Null => Ins::make(0x20, None, Vec::new(), None),
            K::Undefined => Ins::make(0x21, None, Vec::new(), None),
            _ => return None,
        })
    }

    // ---- ZeroJumpsNullPushes ----

    fn remove_zero_jumps(&mut self) -> i32 {
        let mut min = -1;
        let mut i = 0;
        while i < self.code().len() {
            let ins = &self.code().ins[i];
            if ins.code == op::JUMP && ins.ops[0] == 0 {
                if min == -1 {
                    min = i as i32;
                }
                self.code_mut().remove_instruction(i);
                continue;
            }
            i += 1;
        }
        min
    }

    fn remove_null_pushes(&mut self) {
        let mut offsets = self.code().important_offsets(true);
        let mut i: usize = 1;
        while i < self.code().len() {
            let (ins1, ins2) = (self.code().ins[i - 1].clone(), self.code().ins[i].clone());
            if is_pop(&ins2) && !offsets.contains(&ins2.addr) && simple_push(&ins1) {
                self.code_mut().remove_instruction(i - 1);
                self.code_mut().remove_instruction(i - 1);
                i = (i - 1).max(1);
                offsets = self.code().important_offsets(true);
            } else if i >= 2 {
                let ins0 = self.code().ins[i - 2].clone();
                if is_pop(&ins2) && ins1.code == 0x96 && !offsets.contains(&ins2.addr) && !offsets.contains(&ins1.addr) && simple_push(&ins0) {
                    for _ in 0..3 {
                        self.code_mut().remove_instruction(i - 2);
                    }
                    i = (i - 2).max(1);
                    offsets = self.code().important_offsets(true);
                } else {
                    i += 1;
                }
            } else {
                i += 1;
            }
        }
    }

    // ---- GetSet ----

    fn get_set(&mut self) -> R<()> {
        self.code_mut().remove_dead_code();
        if self.code().is_empty() {
            return Ok(());
        }
        let mut ld = self.new_ld();
        let out = empty_list();
        let st = new_stack(false);
        let mut i = 0;
        while i < self.code().len() {
            let ins = &self.code().ins[i];
            if ins.code != op::NEWFUNCTION && self.pops(ins) > 0 {
                i += 1;
                continue;
            }
            self.reset(&mut ld);
            out.borrow_mut().clear();
            st.borrow_mut().reset_simulation();
            self.get_set_from(&mut ld, &out, &st, i)?;
            i += 1;
        }
        Ok(())
    }

    fn get_set_from(&mut self, ld: &mut Ld, out: &List, st: &St, mut idx: usize) -> R<()> {
        let mut processed = 0;
        loop {
            if idx >= self.code().len() || processed > EXECUTION_LIMIT {
                break;
            }
            let ins = self.code().ins[idx].clone();
            if let Some(reg) = ins.set_local_reg() {
                let top_reg = {
                    let mut s = st.borrow_mut();
                    if s.is_empty() {
                        None
                    } else {
                        match &s.peek().borrow().k {
                            K::LocalReg { reg, .. } => Some(*reg),
                            _ => None,
                        }
                    }
                };
                if top_reg == Some(reg) {
                    st.borrow_mut().pop();
                    self.code_mut().replace_instruction(idx, deob_pop());
                    idx += 1;
                    continue;
                }
            }
            if ins.code == op::NEWFUNCTION {
                if self.code().ins.get(idx + 1).is_some_and(is_pop) {
                    self.code_mut().remove_instruction(idx + 1);
                    self.code_mut().remove_instruction(idx);
                    continue;
                }
            } else {
                if st.borrow().len() < self.pops(&ins) {
                    return Ok(());
                }
                self.translate(ld, out, st, idx, None)?;
            }
            if !(ins.set_local_reg().is_some() || ins.code == op::KILL || ins.get_local_reg().is_some()) {
                break;
            }
            idx += 1;
            processed += 1;
        }
        Ok(())
    }

    // ---- SimpleOld ----

    fn flush(&mut self, pending: &mut BTreeMap<usize, Ins>) {
        if pending.is_empty() {
            return;
        }
        let mut addrs = Vec::new();
        let mut deltas = vec![0i64];
        for (&k, v) in pending.iter() {
            let o = &self.code().ins[k];
            addrs.push(o.addr);
            deltas.push(deltas.last().unwrap() + v.len - o.len);
        }
        let delta = |a: i64| deltas[addrs.partition_point(|&x| x < a)];
        self.code_mut().update_offsets(&|a| a + delta(a), &|j, t, o| o + delta(t) - delta(j));
        for (k, mut v) in std::mem::take(pending) {
            v.addr = self.code().ins[k].addr;
            self.code_mut().ins[k] = v;
        }
    }

    fn put(&self, pending: &mut BTreeMap<usize, Ins>, idx: usize, mut ins: Ins) {
        ins.addr = self.code().ins[idx].addr;
        pending.insert(idx, ins);
    }

    /// `removeObfuscationIfs`.
    fn remove_obfuscation_ifs(&mut self, inline: &[u32]) -> R<()> {
        if self.code().is_empty() {
            return Ok(());
        }
        let mut static_regs: HashMap<i32, It> = HashMap::new();
        for id in inline {
            if let Some(reg) = self.code().index_of(*id).and_then(|p| self.code().ins[p].get_local_reg()) {
                static_regs.insert(reg, undefined(None, None));
            }
        }
        let mut jump_targets = rustc_hash::FxHashSet::default();
        for ins in &self.code().ins {
            if ins.code == op::JUMP {
                jump_targets.insert(self.code().adr2pos(ins.target_address()).map_or(-1, |p| p as i64));
            }
        }
        let mut ld = self.new_ld();
        let mut pending: BTreeMap<usize, Ins> = BTreeMap::new();
        let mut important = Some(self.code().important_offsets(self.tr.is_static));
        let mut i = 0;
        while i < self.code().len() {
            if self.pops(&self.code().ins[i]) > 0 {
                i += 1;
                continue;
            }
            self.reset(&mut ld);
            let mut min = -1i64;
            if self.execute(&mut ld, &mut pending, &mut important, &mut static_regs, i, inline, &jump_targets, &mut min)? && min < i as i64 + 1 {
                i = min.max(0) as usize;
                continue;
            }
            i += 1;
        }
        self.flush(&mut pending);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn execute(&mut self, ld: &mut Ld, pending: &mut BTreeMap<usize, Ins>, important: &mut Option<HashSet<i64>>, static_regs: &mut HashMap<i32, It>, mut idx: usize, inline: &[u32], jump_targets: &rustc_hash::FxHashSet<i64>, min_ref: &mut i64) -> R<bool> {
        let out = empty_list();
        let st = new_stack(false);
        let mut processed = 0;
        let mut min = i64::MAX;
        loop {
            if idx >= self.code().len() || processed > EXECUTION_LIMIT {
                break;
            }
            let mut ins = pending.get(&idx).cloned().unwrap_or_else(|| self.code().ins[idx].clone());
            if ins.is_if_type() {
                self.flush(pending);
                ins = self.code().ins[idx].clone();
            }
            if st.borrow().len() < self.pops(&ins) {
                return Ok(false);
            }
            if is_pop(&ins) && !st.borrow().is_empty() {
                let top = st.borrow_mut().peek();
                let fsrc = match &top.borrow().k {
                    K::NewFunction { .. } => Some(top.borrow().src),
                    _ => None,
                };
                if let Some(src) = fsrc {
                    self.flush(pending);
                    let next_id = self.code().ins.get(idx + 1).map(|i| i.id);
                    if let Some(f) = src.filter(|&f| self.code().ins.get(f).is_some_and(|i| i.code == op::NEWFUNCTION)) {
                        self.code_mut().remove_instruction(f);
                        min = min.min(f as i64);
                    }
                    let n = self.code().index_of(ins.id).ok_or(Abort)?;
                    self.code_mut().remove_instruction(n);
                    min = min.min(n as i64);
                    idx = match next_id {
                        None => self.code().len(),
                        Some(id) => self.code().index_of(id).unwrap_or(self.code().len()),
                    };
                    *important = None;
                    continue;
                }
            }
            self.translate(ld, &out, &st, idx, pending.get(&idx).cloned().as_ref())?;
            if inline.contains(&ins.id) {
                if let Some(reg) = ins.set_local_reg() {
                    let prev_dup = idx >= 1 && self.code().ins[idx - 1].code == op::DUP;
                    let jt = |p: i64| jump_targets.contains(&p);
                    if (prev_dup && !jt(idx as i64 - 2)) || !jt(idx as i64 - 1) {
                        let v = ld.local_regs.borrow().get(&reg).cloned().ok_or(Abort)?;
                        static_regs.insert(reg, not_coerced(&v));
                        self.put(pending, idx, deob_pop());
                        min = min.min(idx as i64);
                        *important = None;
                    }
                }
            }
            if let Some(reg) = ins.get_local_reg() {
                if let Some(v) = static_regs.get(&reg).cloned() {
                    if st.borrow().is_empty() {
                        return Ok(false);
                    }
                    st.borrow_mut().pop();
                    let Some(push) = self.make_push(&v) else { return Ok(false) };
                    self.put(pending, idx, push.clone());
                    min = min.min(idx as i64);
                    st.borrow_mut().push(v);
                    ins = push;
                    *important = None;
                }
            }
            let mut ok = executable(ins.name);
            if ins.code == 0x66 {
                ok = false;
                let top = st.borrow_mut().peek();
                let empty_array = match &top.borrow().k {
                    K::GetProperty { obj, .. } => matches!(&obj.borrow().k, K::NewArray { values } if values.borrow().is_empty()),
                    _ => return Err(Abort),
                };
                if empty_array {
                    st.borrow_mut().pop();
                    st.borrow_mut().push(undefined(None, None));
                    ok = true;
                }
            }
            if !ok {
                break;
            }
            if let Some(reg) = ins.get_local_reg() {
                if let Some(v) = static_regs.get(&reg).cloned() {
                    if st.borrow().is_empty() {
                        return Ok(false);
                    }
                    st.borrow_mut().pop();
                    st.borrow_mut().push(v);
                } else if reg > 0 {
                    break;
                }
            }
            if is_pop(&ins) {
                self.put(pending, idx, deob_pop());
                min = min.min(idx as i64);
                idx += 1;
            } else if ins.code == op::JUMP {
                idx = self.code().adr2pos(ins.target_address()).ok_or(Abort)?;
            } else if ins.is_if_type() {
                let if_addr = self.code().pos2adr(idx);
                if important.is_none() {
                    *important = Some(self.code().important_offsets(false));
                }
                if important.as_ref().unwrap().contains(&if_addr) {
                    return Ok(false);
                }
                if st.borrow().is_empty() {
                    return Ok(false);
                }
                let top = st.borrow_mut().pop();
                let res = result_as_bool(&top);
                let nidx = self.code().adr2pos(ins.target_address()).ok_or(Abort)?;
                let tar_id = self.code().ins.get(nidx).ok_or(Abort)?.id;
                let count = self.pops(&ins);
                if res {
                    self.code_mut().replace_instruction(idx, Ins::make(op::JUMP, None, vec![0], None));
                    min = min.min(idx as i64);
                    let tp = self.code().index_of(tar_id).ok_or(Abort)?;
                    let ta = self.code().ins[tp].addr;
                    let j = &mut self.code_mut().ins[idx];
                    j.ops[0] = ta - j.addr - j.len;
                    for _ in 0..count {
                        self.code_mut().insert_instruction(idx, deob_pop(), true);
                    }
                } else {
                    min = min.min(idx as i64);
                    self.code_mut().replace_instruction(idx, deob_pop());
                    for _ in 1..count {
                        self.code_mut().insert_instruction(idx, deob_pop(), true);
                    }
                }
                let m2 = self.code_mut().remove_dead_code() as i64;
                if m2 != -1 && m2 < min {
                    min = m2;
                }
                let m3 = self.remove_zero_jumps() as i64;
                if m3 != -1 && m3 < min {
                    min = m3;
                }
                *important = None;
                *min_ref = min;
                return Ok(true);
            } else {
                idx += 1;
            }
            processed += 1;
        }
        Ok(false)
    }

    fn simple(&mut self) -> R<()> {
        self.code_mut().remove_dead_code();
        self.remove_obfuscation_ifs(&[])?;
        self.remove_zero_jumps();
        self.remove_null_pushes();
        Ok(())
    }

    // ---- RegistersOld ----

    fn repeated_assignments(&self) -> HashSet<i32> {
        let mut assigned = HashSet::new();
        let mut repeated = HashSet::new();
        if !self.code().exceptions.is_empty() {
            return repeated;
        }
        for ins in &self.code().ins {
            if ins.is_branch() || ins.code == op::JUMP || ins.code == op::NEWFUNCTION {
                return HashSet::new();
            }
            if let Some(r) = ins.set_local_reg() {
                if !assigned.insert(r) {
                    repeated.insert(r);
                }
            }
        }
        repeated
    }

    fn registers(&mut self) -> R<()> {
        self.code_mut().remove_dead_code();
        let mut ignored: HashSet<i32> = (0..self.reserved as i32).collect();
        ignored.extend(self.repeated_assignments());
        let mut listed_regs: Vec<i32> = Vec::new();
        let mut listed_bodies: Vec<Code> = Vec::new();
        let mut ignored_gets: HashSet<i32> = HashSet::new();
        loop {
            let Some((reg, assign)) = self.first_register_setter(&ignored, &ignored_gets)? else { break };
            if let Some(li) = listed_regs.iter().position(|&r| r == reg) {
                self.tr.code = listed_bodies.swap_remove(li);
                listed_bodies.truncate(li);
                ignored.insert(reg);
                for i in (li..listed_regs.len()).rev() {
                    let r = listed_regs.remove(i);
                    ignored_gets.remove(&r);
                }
                continue;
            }
            let before = self.code().clone();
            let (is_set, is_get) = (assign.set_local_reg().is_some(), assign.get_local_reg().is_some());
            if is_set || is_get {
                self.remove_obfuscation_ifs(&[assign.id])?;
            }
            if is_get {
                ignored_gets.insert(reg);
            }
            listed_regs.push(reg);
            listed_bodies.push(before);
        }
        self.code_mut().remove_dead_code();
        Ok(())
    }

    fn first_register_setter(&mut self, ignored: &HashSet<i32>, ignored_gets: &HashSet<i32>) -> R<Option<(i32, Ins)>> {
        if self.code().is_empty() {
            return Ok(None);
        }
        let n = self.code().len();
        let mut visited = vec![false; n];
        let mut starts: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
        for (e, ex) in self.code().exceptions.iter().enumerate() {
            let s = self.code().adr2pos_nearest(ex.start as i64).ok_or(Abort)?;
            let t = self.code().adr2pos(ex.target as i64).ok_or(Abort)?;
            starts.entry(s).or_default().push((e, t));
        }
        let out = empty_list();
        let mut ld = self.new_ld();
        self.init_regs(&ld);
        ld.local_regs.borrow_mut().insert(0, null(None, None));
        let mut to_visit = VecDeque::from([(0, new_stack(true))]);
        'outer: while let Some((mut idx, st)) = to_visit.pop_front() {
            loop {
                if idx >= self.code().len() || visited[idx] {
                    break;
                }
                visited[idx] = true;
                if let Some(v) = starts.get(&idx) {
                    for &(e, t) in v {
                        let s2 = Rc::new(RefCell::new(st.borrow().duplicate()));
                        s2.borrow_mut().push(mk(K::ExceptionItem(self.code().exceptions[e].clone()), None, None, prec::PRIMARY, None));
                        to_visit.push_back((t, s2));
                    }
                }
                let ins = self.code().ins[idx].clone();
                if st.borrow().len() < self.pops(&ins) {
                    continue 'outer;
                }
                if matches!(ins.code, op::RETURNVALUE | op::THROW | op::RETURNVOID) {
                    break;
                }
                self.translate(&mut ld, &out, &st, idx, None)?;
                if let Some(r) = ins.set_local_reg() {
                    if !ignored.contains(&r) {
                        return Ok(Some((r, ins)));
                    }
                } else if let Some(r) = ins.get_local_reg() {
                    if !ignored.contains(&r) && !ignored_gets.contains(&r) {
                        return Ok(Some((r, ins)));
                    }
                } else if ins.code != op::KILL && ins.code != op::DEBUG {
                    for (k, o) in ins.kinds.iter().zip(&ins.ops) {
                        if *k == crate::abc::opcodes::Operand::LocalRegIndex && !ignored.contains(&(*o as i32)) {
                            return Ok(Some((*o as i32, ins)));
                        }
                    }
                }
                idx += 1;
                if ins.code == op::JUMP {
                    idx = self.code().adr2pos(ins.target_address()).ok_or(Abort)?;
                }
                if ins.is_branch() {
                    let b = self.code().branches(self.code().index_of(ins.id).ok_or(Abort)?);
                    idx = *b.first().ok_or(Abort)? as usize;
                    for &x in &b[1..] {
                        let x = x as usize;
                        if visited.get(x).copied().unwrap_or(true) {
                            continue;
                        }
                        to_visit.push_back((x, Rc::new(RefCell::new(st.borrow().duplicate()))));
                    }
                }
            }
        }
        Ok(None)
    }

    // ---- Jumps ----

    fn jumps(&mut self) {
        jumps(self.code_mut());
    }

    fn remove_traps(&mut self) -> R<()> {
        self.get_set()?;
        self.simple()?;
        self.registers()?;
        self.jumps();
        self.remove_zero_jumps();
        self.remove_null_pushes();
        Ok(())
    }
}

/// `AVM2DeobfuscatorJumps`: jumps to a jump go straight to its target.
fn jumps(code: &mut Code) {
    let starts: Vec<usize> = code.exceptions.iter().filter_map(|e| code.adr2pos_nearest(e.start as i64)).collect();
    loop {
        let mut found = false;
        let refs = code.visit_refs();
        for i in 0..code.len() {
            let ins = code.ins[i].clone();
            if ins.code != op::JUMP {
                continue;
            }
            let target = ins.target_address();
            let mismatch = |src: i64, code: &Code| code.exceptions.iter().any(|e| (src >= e.start as i64 && src < e.end as i64) != (target >= e.start as i64 && target < e.end as i64));
            if mismatch(ins.addr, code) || starts.contains(&i) {
                continue;
            }
            for &r in refs.get(i).map(Vec::as_slice).unwrap_or(&[]) {
                if r < 0 {
                    continue;
                }
                let r = r as usize;
                let src = code.ins[r].clone();
                if src.code == op::JUMP || (src.is_if_type() && r + 1 != i) {
                    if mismatch(src.addr, code) {
                        continue;
                    }
                    let new = target - (src.addr + src.len);
                    if code.ins[r].ops[0] != new {
                        code.ins[r].ops[0] = new;
                        found = true;
                    }
                }
            }
        }
        code.remove_dead_code();
        if !found {
            break;
        }
    }
}

fn real_refs(refs: &[Vec<i32>], ip: usize) -> Option<usize> {
    Some(refs.get(ip)?.iter().filter(|&&r| r >= 0).count())
}

/// `AVM2DeobfuscatorGroupParts`: a block reached only by one jump is moved to where it jumps.
fn group_parts(code: &mut Code) -> Option<()> {
    code.remove_dead_code();
    let mut refs = code.visit_refs();
    let mut i: i64 = 0;
    while (i as usize) < code.len() {
        let iu = i as usize;
        let ins = code.ins[iu].clone();
        if ins.code == op::JUMP {
            let target_addr = ins.target_address();
            let target_ip = code.adr2pos(target_addr)?;
            if real_refs(&refs, target_ip)? == 1 {
                let mut start_ip = 0;
                for j in (0..=iu).rev() {
                    let s = &code.ins[j];
                    if j < iu && (s.is_if_type() || s.code == op::LOOKUPSWITCH) {
                        start_ip = j + 1;
                        break;
                    }
                    let src = code.pos2adr(j);
                    let mismatch = code.exceptions.iter().any(|e| (src >= e.start as i64 && src < e.end as i64) != (target_addr >= e.start as i64 && target_addr < e.end as i64));
                    if mismatch {
                        start_ip = j + 1;
                        break;
                    } else if real_refs(&refs, j)? > 1 {
                        start_ip = j;
                        break;
                    }
                }
                if start_ip < iu {
                    let mut moved = Vec::new();
                    for _ in start_ip..iu {
                        moved.push(code.ins[start_ip].clone());
                        code.remove_instruction(start_ip);
                    }
                    let mut new_target = target_ip;
                    if target_ip > iu {
                        new_target -= moved.len();
                    }
                    for (m, x) in moved.into_iter().enumerate() {
                        code.insert_instruction(new_target + m, x, false);
                    }
                    i = -1;
                    refs = code.visit_refs();
                }
            }
        }
        i += 1;
    }
    jumps(code);
    Some(())
}

/// `MethodBody.getLocalReservedCount`.
fn reserved_count(ctx: &Ctx, method: usize) -> usize {
    let mi = &ctx.abc.methods[method];
    let mut n = mi.param_types.len() + 1;
    if mi.flags & method_flags::NEED_ARGUMENTS != 0 {
        n += 1;
    }
    if mi.flags & method_flags::NEED_REST != 0 {
        n += 1;
    }
    n
}

/// Constants new pushes need appended to the pool, in index order.
#[derive(Default)]
struct Extras {
    ints: Vec<i32>,
    doubles: Vec<f64>,
    strings: Vec<String>,
}

fn run(ctx: &Ctx, body: &MethodBody, code: Code, method: usize, is_static: bool, script_index: i32, class_index: i32) -> Option<(Code, Extras)> {
    let tr = Tr {
        ctx,
        body,
        code,
        method,
        is_static,
        script_index,
        class_index,
        local_reg_names: HashMap::new(),
        fqn: Vec::new(),
        swf_version: ctx.swf_version,
        call_stack: vec![method],
        path: String::new(),
    };
    let mut d = Deob { tr, reserved: reserved_count(ctx, method), max_regs: body.max_regs, extra_ints: Vec::new(), extra_doubles: Vec::new(), extra_strings: Vec::new() };
    let r = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| d.remove_traps())) {
        Ok(r) => r,
        Err(e) if super::method::is_timeout(&*e) => std::panic::resume_unwind(e),
        Err(_) => Err(Abort),
    };
    r.ok()?;
    let extras = Extras { ints: d.extra_ints, doubles: d.extra_doubles, strings: d.extra_strings };
    Some((d.tr.code, extras))
}

/// The fixed code with traps removed, or None when a pass fails.
pub fn deobfuscate(ctx: &Ctx, body: &MethodBody, code: Code, method: usize, is_static: bool, script_index: i32, class_index: i32) -> Option<Code> {
    let (mut code, _) = run(ctx, body, code, method, is_static, script_index, class_index)?;
    code.remove_labels_and_debug_line();
    Some(code)
}

/// Stores `code` as the method's body, adding the constants its new pushes use.
fn store(abc: &mut Abc, bi: usize, code: &Code, extras: Extras) {
    let c = &mut abc.constants;
    if c.ints.is_empty() {
        c.ints.push(0);
    }
    if c.doubles.is_empty() {
        c.doubles.push(0.0);
    }
    if c.strings.is_empty() {
        c.strings.push(String::new());
    }
    c.ints.extend(extras.ints);
    c.doubles.extend(extras.doubles);
    c.strings.extend(extras.strings);
    let (bytes, exceptions) = encode_body(code);
    let body = &mut abc.bodies[bi];
    body.code = bytes;
    body.exceptions = exceptions;
}

/// Re-encodes `code` from offset 0, relocating every branch target, switch case and exception
/// boundary to the instruction it pointed at. An instruction whose encoded length differs from its
/// decoded length shifts everything after it: a non-minimal `pushshort -1` (6 bytes) re-encodes to
/// 4 bytes, so the offsets after it must move with their instructions instead of being copied.
fn encode_body(code: &Code) -> (Vec<u8>, Vec<Exception>) {
    let enc = |x: &Ins, ops: Vec<i64>| -> Vec<u8> {
        let (c, name) = if x.name == "deobfuscatepop" { (op::POP, "pop") } else { (x.code, x.name) };
        crate::abc::asm::encode(&crate::abc::opcodes::Instruction { offset: x.addr as usize, len: x.len as usize, code: c, name, kinds: x.kinds, operands: ops })
    };
    // `new_addrs[i]` is where instruction `i` starts once the ones before it are re-encoded.
    let mut new_addrs: Vec<i64> = Vec::with_capacity(code.ins.len() + 1);
    new_addrs.push(0);
    let mut bytes = Vec::new();
    let mut changed = false;
    for (i, x) in code.ins.iter().enumerate() {
        let b = enc(x, x.ops.clone());
        let len = b.len() as i64;
        bytes.extend_from_slice(&b);
        new_addrs.push(new_addrs[i] + len);
        if len != x.len || new_addrs[i] != x.addr {
            changed = true;
        }
    }
    let mut exceptions = code.exceptions.clone();
    if !changed {
        return (bytes, exceptions);
    }
    let end_old = code.end_offset();
    let end_new = new_addrs[code.ins.len()];
    // An address in the decoded code's space, moved to its place in the re-encoded code.
    // Check out-of-range targets before `adr2pos_nearest` so negative targets never clamp to 0.
    let remap = |old: i64| -> i64 {
        if old < 0 {
            old
        } else if old > end_old {
            end_new + (old - end_old)
        } else if let Some(p) = code.adr2pos(old) {
            new_addrs[p]
        } else if let Some(p) = code.adr2pos_nearest(old) {
            new_addrs[p]
        } else {
            end_new + (old - end_old)
        }
    };
    let mut out: Vec<u8> = Vec::with_capacity(end_new as usize);
    for (i, x) in code.ins.iter().enumerate() {
        let at = x.addr;
        let start = new_addrs[i];
        let mut ops = x.ops.clone();
        for (k, kind) in x.kinds.iter().enumerate() {
            match kind {
                // Relative to the end of the instruction.
                Operand::Offset => {
                    if let Some(o) = ops.get(k).copied() {
                        ops[k] = remap(at + x.len + o) - new_addrs[i + 1];
                    }
                }
                // Relative to the start of the instruction.
                Operand::CaseBaseoffset => {
                    if let Some(o) = ops.get(k).copied() {
                        ops[k] = remap(at + o) - start;
                    }
                }
                Operand::OptCaseOffsets => {
                    for j in k + 1..ops.len() {
                        let moved_to = remap(at + ops[j]);
                        ops[j] = moved_to - start;
                    }
                }
                _ => {}
            }
        }
        out.extend_from_slice(&enc(x, ops));
    }
    for e in &mut exceptions {
        e.start = remap(e.start as i64).max(0) as usize;
        e.end = remap(e.end as i64).max(0) as usize;
        e.target = remap(e.target as i64).max(0) as usize;
    }
    (out, exceptions)
}

/// Whether any branch or switch target in `code` is outside the body or does not land on an
/// instruction boundary, or whether an exception table start/handler does not land on an
/// instruction or its end is outside the body (`end == code.len()` is legal). Unreachable bad
/// targets are already validated against raw offsets by disassembly (`overlap_error`); this
/// check covers damage introduced or left visible on `Code`.
fn has_damaged_targets(code: &Code) -> bool {
    let end = code.end_offset();
    let on_instruction = |t: i64| t >= 0 && t < end && code.adr2pos(t).is_some();
    let on_end = |t: i64| t >= 0 && t <= end && code.adr2pos(t).is_some();
    let branch_damaged = code.ins.iter().any(|ins| {
        ins.is_branch()
            && ins
                .offsets()
                .into_iter()
                .any(|t| t < 0 || t > end || code.adr2pos(t).is_none())
    });
    branch_damaged
        || code.exceptions.iter().any(|e| {
            !on_instruction(e.start as i64)
                || !on_end(e.end as i64)
                || !on_instruction(e.target as i64)
        })
}

/// `MethodBody.removeTraps`, the permanent form: rewrites the body in place. False when a pass
/// fails; the body is then left as it was.
pub fn remove_traps(abc: &mut Abc, method: usize, is_static: bool, script_index: i32, class_index: i32) -> bool {
    let Some(bi) = abc.body_of.get(method).copied().flatten() else { return false };
    let r = {
        let ctx = Ctx::new(abc, super::ctx::Config::default());
        let body = &abc.bodies[bi];
        let (code, decode_damaged) = super::code::disassemble_code(abc, body);
        if decode_damaged || has_damaged_targets(&code) {
            return false;
        }
        run(&ctx, body, code, method, is_static, script_index, class_index)
    };
    let Some((code, extras)) = r else { return false };
    store(abc, bi, &code, extras);
    true
}

/// Batch version of [`remove_traps`] that constructs [`Ctx`] once per wave instead of once per
/// method, avoiding O(methods * classes) overhead on large ABCs. When `fix_jumps` is true, repairs
/// jump offsets on each body before trap removal; methods whose pass fails are left untouched.
pub(crate) fn remove_traps_batch(
    abc: &mut Abc,
    targets: &[(usize, bool, i32, i32)],
    fix_jumps: bool,
) {
    if targets.is_empty() {
        return;
    }
    let mut ready = Vec::new();
    let mut with_extras = Vec::new();
    {
        let ctx = Ctx::new(abc, super::ctx::Config::default());
        for &(method, is_static, script_index, class_index) in targets {
            let Some(bi) = abc.body_of.get(method).copied().flatten() else {
                continue;
            };
            let Some(body) = abc.bodies.get(bi) else {
                continue;
            };
            let (mut code, decode_error, overlap_error) = super::code::disassemble_code_parts(abc, body);
            if decode_error {
                continue;
            }
            let damaged_targets = overlap_error || has_damaged_targets(&code);
            if damaged_targets && !fix_jumps {
                continue;
            }
            if fix_jumps {
                code.fix_jumps();
            }
            if has_damaged_targets(&code) {
                continue;
            }
            // A damaged body may only be rewritten when trap removal changed something; a
            // `fix_jumps`-only rewrite would alter the original bytes with nothing to show for it.
            let repair_only = damaged_targets.then(|| encode_body(&code).0);
            if let Some((cleaned, extras)) = run(&ctx, body, code, method, is_static, script_index, class_index) {
                if repair_only.is_some_and(|before| encode_body(&cleaned).0 == before) {
                    continue;
                }
                if extras.ints.is_empty() && extras.doubles.is_empty() && extras.strings.is_empty() {
                    ready.push((bi, cleaned));
                } else {
                    with_extras.push((method, is_static, script_index, class_index));
                }
            }
        }
    }
    for (bi, cleaned) in ready {
        store(abc, bi, &cleaned, Extras::default());
    }
    for (method, is_static, script_index, class_index) in with_extras {
        let Some(bi) = abc.body_of.get(method).copied().flatten() else {
            continue;
        };
        let r = {
            let ctx = Ctx::new(abc, super::ctx::Config::default());
            let body = &abc.bodies[bi];
            let (mut code, decode_error, overlap_error) = super::code::disassemble_code_parts(abc, body);
            if decode_error {
                continue;
            }
            let damaged_targets = overlap_error || has_damaged_targets(&code);
            if damaged_targets && !fix_jumps {
                continue;
            }
            if fix_jumps {
                code.fix_jumps();
            }
            if has_damaged_targets(&code) {
                continue;
            }
            let repair_only = damaged_targets.then(|| encode_body(&code).0);
            run(&ctx, body, code, method, is_static, script_index, class_index)
                .filter(|(cleaned, _)| {
                    !repair_only.is_some_and(|before| encode_body(cleaned).0 == before)
                })
        };
        if let Some((cleaned, extras)) = r {
            store(abc, bi, &cleaned, extras);
        }
    }
}

/// Optional group-parts pass on a stored body; false when it fails, leaving the body as it was.
pub fn group_parts_in_place(abc: &mut Abc, method: usize) -> bool {
    let Some(bi) = abc.body_of.get(method).copied().flatten() else { return false };
    let (mut code, decode_damaged) = super::code::disassemble_code(abc, &abc.bodies[bi]);
    if decode_damaged || has_damaged_targets(&code) {
        return false;
    }
    let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| group_parts(&mut code).is_some())).unwrap_or(false);
    if ok {
        store(abc, bi, &code, Extras::default());
    }
    ok
}

/// `AVM2DeobfuscatorJumps` alone on a stored body.
pub fn jumps_in_place(abc: &mut Abc, method: usize) {
    let Some(bi) = abc.body_of.get(method).copied().flatten() else { return };
    let (mut code, decode_damaged) = super::code::disassemble_code(abc, &abc.bodies[bi]);
    if decode_damaged || has_damaged_targets(&code) {
        return;
    }
    jumps(&mut code);
    store(abc, bi, &code, Extras::default());
}

/// `MethodBody.removeDeadCode`.
pub fn remove_dead_code(abc: &mut Abc, method: usize) {
    let Some(bi) = abc.body_of.get(method).copied().flatten() else { return };
    let (mut code, decode_damaged) = super::code::disassemble_code(abc, &abc.bodies[bi]);
    if decode_damaged || has_damaged_targets(&code) {
        return;
    }
    code.remove_dead_code();
    store(abc, bi, &code, Extras::default());
}

/// `removeLabelsAndDebugLine` on a stored body.
pub fn remove_labels_and_debug_line(abc: &mut Abc, method: usize) {
    let Some(bi) = abc.body_of.get(method).copied().flatten() else { return };
    let (mut code, decode_damaged) = super::code::disassemble_code(abc, &abc.bodies[bi]);
    if decode_damaged || has_damaged_targets(&code) {
        return;
    }
    code.remove_labels_and_debug_line();
    store(abc, bi, &code, Extras::default());
}

fn traits_remove_traps(abc: &mut Abc, traits: &[crate::abc::Trait], script: i32, class: i32, is_static: bool) -> usize {
    let mut n = 0;
    for t in traits {
        match t.data {
            TraitData::Method { method, .. } | TraitData::Getter { method, .. } | TraitData::Setter { method, .. } | TraitData::Function { method, .. } => n += remove_traps(abc, method, is_static, script, class) as usize,
            TraitData::Class { class: c, .. } => {
                let (iinit, cinit) = (abc.instances[c].iinit, abc.classes[c].cinit);
                n += remove_traps(abc, iinit, false, script, c as i32) as usize;
                n += remove_traps(abc, cinit, true, script, c as i32) as usize;
                let it = abc.instances[c].traits.clone();
                n += traits_remove_traps(abc, &it, script, c as i32, false);
                let st = abc.classes[c].traits.clone();
                n += traits_remove_traps(abc, &st, script, c as i32, true);
            }
            _ => {}
        }
    }
    n
}

/// Removes traps from one script's initializer and all of its traits.
pub fn remove_traps_script(abc: &mut Abc, script: usize) -> usize {
    let Some(sc) = abc.scripts.get(script) else { return 0 };
    let init = sc.init;
    let traits = sc.traits.clone();
    let mut n = remove_traps(abc, init, true, script as i32, -1) as usize;
    n += traits_remove_traps(abc, &traits, script as i32, -1, true);
    n
}

/// Removes traps from every trait method of every script.
pub fn remove_traps_all(abc: &mut Abc) -> usize {
    let mut n = 0;
    for s in 0..abc.scripts.len() {
        let traits = abc.scripts[s].traits.clone();
        n += traits_remove_traps(abc, &traits, s as i32, -1, true);
    }
    n
}

/// `AVM2DeobfuscatorGroupParts` on every body; how many it rewrote.
pub fn group_parts_all(abc: &mut Abc) -> usize {
    let mut n = 0;
    for bi in 0..abc.bodies.len() {
        let m = abc.bodies[bi].method;
        n += group_parts_in_place(abc, m) as usize;
    }
    n
}

/// `ABC.removeDeadCode`.
pub fn remove_dead_code_all(abc: &mut Abc) {
    for bi in 0..abc.bodies.len() {
        let m = abc.bodies[bi].method;
        remove_dead_code(abc, m);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abc::{Abc, Constants, MethodBody, MethodInfo};

    fn minimal_abc(code: Vec<u8>) -> Abc {
        Abc {
            minor: 16,
            major: 46,
            constants: Constants::default(),
            methods: vec![MethodInfo {
                param_types: Vec::new(),
                return_type: 0,
                name: 0,
                flags: 0,
                optional: Vec::new(),
                param_names: Vec::new(),
            }],
            metadata: Vec::new(),
            instances: Vec::new(),
            classes: Vec::new(),
            scripts: Vec::new(),
            bodies: vec![MethodBody {
                method: 0,
                max_stack: 4,
                max_regs: 1,
                init_scope_depth: 0,
                max_scope_depth: 1,
                code,
                exceptions: Vec::new(),
                traits: Vec::new(),
            }],
            body_of: vec![Some(0)],
        }
    }

    #[test]
    fn remove_null_pushes_at_index_zero_does_not_underflow() {
        // pushtrue (0x26), pop (0x29), returnvoid (0x47)
        let mut abc = minimal_abc(vec![0x26, 0x29, 0x47]);
        assert!(remove_traps(&mut abc, 0, true, 0, -1));
        assert_eq!(abc.bodies[0].code, vec![0x47]);

        // pushtrue (0x26), not (0x96), pop (0x29), returnvoid (0x47)
        let mut abc_not = minimal_abc(vec![0x26, 0x96, 0x29, 0x47]);
        assert!(remove_traps(&mut abc_not, 0, true, 0, -1));
        assert_eq!(abc_not.bodies[0].code, vec![0x47]);

        // nested: pushtrue, pushtrue, pop, pop, returnvoid
        let mut abc_nested = minimal_abc(vec![0x26, 0x26, 0x29, 0x29, 0x47]);
        assert!(remove_traps(&mut abc_nested, 0, true, 0, -1));
        assert_eq!(abc_nested.bodies[0].code, vec![0x47]);
    }

    /// One method and one body per byte string, so a batch can visit several bodies.
    fn abc_with_bodies(codes: Vec<Vec<u8>>) -> Abc {
        let methods: Vec<MethodInfo> = (0..codes.len())
            .map(|_| MethodInfo { param_types: Vec::new(), return_type: 0, name: 0, flags: 0, optional: Vec::new(), param_names: Vec::new() })
            .collect();
        let bodies: Vec<MethodBody> = codes
            .iter()
            .enumerate()
            .map(|(method, code)| MethodBody { method, max_stack: 4, max_regs: 2, init_scope_depth: 0, max_scope_depth: 1, code: code.clone(), exceptions: Vec::new(), traits: Vec::new() })
            .collect();
        Abc {
            minor: 16,
            major: 46,
            constants: Constants::default(),
            methods,
            metadata: Vec::new(),
            instances: Vec::new(),
            classes: Vec::new(),
            scripts: Vec::new(),
            bodies,
            body_of: (0..codes.len()).map(Some).collect(),
        }
    }

    #[test]
    fn damaged_bodies_are_left_byte_identical() {
        // `0x00` is not in the opcode table and `0x24` (pushbyte) is missing its operand, so all
        // three bodies are damaged: no pass may rewrite them with the disassembler's nop fill.
        // (`0xfe`/`0x01` would *not* work here: this table defines `verifyop` and `bkpt`, so that
        // pair decodes cleanly.)
        let mut abc = abc_with_bodies(vec![vec![0x00, 0x01], vec![0x00, 0x02], vec![0x24]]);
        assert!(!remove_traps(&mut abc, 0, true, 0, -1));
        assert_eq!(abc.bodies[0].code, vec![0x00, 0x01]);

        remove_traps_batch(&mut abc, &[(0, true, 0, -1), (1, true, 0, -1), (2, true, 0, -1)], true);
        assert_eq!(abc.bodies[0].code, vec![0x00, 0x01]);
        assert_eq!(abc.bodies[1].code, vec![0x00, 0x02]);
        assert_eq!(abc.bodies[2].code, vec![0x24]);
        assert_ne!(abc.bodies[0].code, abc.bodies[1].code);

        assert!(!group_parts_in_place(&mut abc, 1));
        jumps_in_place(&mut abc, 0);
        remove_dead_code(&mut abc, 1);
        remove_labels_and_debug_line(&mut abc, 2);
        assert_eq!(abc.bodies[0].code, vec![0x00, 0x01]);
        assert_eq!(abc.bodies[1].code, vec![0x00, 0x02]);
        assert_eq!(abc.bodies[2].code, vec![0x24]);
    }

    #[test]
    fn pushshort_minus_one_encodes_minimally() {
        let ins = crate::abc::opcodes::Instruction {
            offset: 0,
            len: 6,
            code: 0x25,
            name: "pushshort",
            kinds: &[crate::abc::opcodes::Operand::OptS16],
            operands: vec![-1],
        };
        let bytes = crate::abc::asm::encode(&ins);
        assert_eq!(bytes, vec![0x25, 0xff, 0xff, 0x03]);

        let mut ops = Vec::new();
        let (def, len) = crate::abc::opcodes::decode_instruction_at(&bytes, 0, &mut ops).expect("pushshort decodes");
        assert_eq!((def.code, len), (0x25, 4));
        assert_eq!(ops, vec![-1]);

        // The 6-byte form the old encoder wrote decodes to the same operand; re-encoding it
        // shorter keeps the value.
        let mut wide = Vec::new();
        let (_, len) = crate::abc::opcodes::decode_instruction_at(&[0x25, 0xff, 0xff, 0xff, 0xff, 0x0f], 0, &mut wide).expect("pushshort decodes");
        assert_eq!(len, 6);
        assert_eq!(wide, vec![-1]);
    }

    /// A body with a non-minimal `pushshort -1` (6 bytes), a forward `iftrue`, a `lookupswitch`
    /// whose cases include a backward target at offset 0 (so its relative offset changes when the
    /// pushshort shrinks) and one exception entry.
    fn relocation_abc() -> Abc {
        let code = vec![
            0x25, 0xff, 0xff, 0xff, 0xff, 0x0f, // 0: pushshort -1, non-minimal (6 bytes)
            0x24, 0x07, // 6: pushbyte 7
            0x11, 0x0d, 0x00, 0x00, // 8: iftrue +13 -> 25
            0x24, 0x2a, // 12: pushbyte 42
            0x1b, 0x0b, 0x00, 0x00, 0x01, 0x0d, 0x00, 0x00, 0xf2, 0xff, 0xff, // 14: lookupswitch, default -> 25, cases -> 27 and 0
            0x24, 0x05, // 25: pushbyte 5
            0x48, // 27: returnvalue
        ];
        let mut abc = abc_with_bodies(vec![code]);
        abc.bodies[0].exceptions = vec![Exception { start: 8, end: 25, target: 12, type_name: 0, var_name: 0 }];
        abc
    }

    #[test]
    fn store_relocates_targets_when_an_instruction_shrinks() {
        let mut abc = relocation_abc();
        // Label/debug-line stripping re-encodes the body and drops no instruction, so every offset
        // here is predictable.
        remove_labels_and_debug_line(&mut abc, 0);
        assert_eq!(
            abc.bodies[0].code,
            vec![
                0x25, 0xff, 0xff, 0x03, // 0: pushshort -1 (4 bytes)
                0x24, 0x07, // 4: pushbyte 7
                0x11, 0x0d, 0x00, 0x00, // 6: iftrue +13 -> 23
                0x24, 0x2a, // 10: pushbyte 42
                0x1b, 0x0b, 0x00, 0x00, 0x01, 0x0d, 0x00, 0x00, 0xf4, 0xff, 0xff, // 12: lookupswitch, default -> 23, cases -> 25 and 0
                0x24, 0x05, // 23: pushbyte 5
                0x48, // 25: returnvalue
            ]
        );
        let e = &abc.bodies[0].exceptions[0];
        assert_eq!((e.start, e.end, e.target), (6, 23, 10));
    }

    #[test]
    fn trap_removal_leaves_every_target_on_an_instruction_boundary() {
        let mut abc = relocation_abc();
        let before = abc.bodies[0].code.clone();
        remove_traps_batch(&mut abc, &[(0, true, 0, -1)], true);
        let stored = abc.bodies[0].code.clone();
        let changed = stored != before;

        let handlers: Vec<usize> = abc.bodies[0].exceptions.iter().map(|e| e.target).collect();
        let d = crate::abc::opcodes::disassemble_checked_raw(&stored, &handlers, crate::abc::opcodes::Dialect::of(abc.major, abc.minor));
        assert!(!d.has_failures, "the stored body must decode without failures");
        let mut starts: Vec<usize> = d.items.iter().filter_map(|i| i.as_instruction().map(|x| x.offset)).collect();
        starts.push(stored.len());
        for item in &d.items {
            let Some(x) = item.as_instruction() else { continue };
            for t in x.targets() {
                assert!(starts.contains(&t), "branch target {t:#x} is not an instruction boundary in {stored:02x?}");
            }
            // Anything `store` wrote is re-encoded, so a surviving pushshort is the 4-byte form.
            if changed && x.code == 0x25 {
                assert_eq!(x.len, 4, "stored pushshort must be minimal");
            }
        }
        for e in &abc.bodies[0].exceptions {
            for v in [e.start, e.end, e.target] {
                assert!(starts.contains(&v), "exception boundary {v:#x} is not an instruction boundary in {stored:02x?}");
            }
        }
        assert!(stored.len() <= before.len(), "re-encoding must not grow the body");
    }

    #[test]
    fn negative_and_mid_instruction_jump_bodies_stay_byte_identical_and_preserve_negative_targets() {
        // Body 0: non-minimal pushshort -1 (6 bytes) followed by jump to negative target -6
        // (at addr 6, len 4 -> end 10, offset -16 -> target -6).
        let neg_jump = vec![
            0x25, 0xff, 0xff, 0xff, 0xff, 0x0f, // 0: pushshort -1 (6 bytes)
            0x10, 0xf0, 0xff, 0xff, // 6: jump -16 -> target -6
            0x47, // 10: returnvoid
        ];
        // Body 1: jump past end of code (+100).
        let past_end = vec![
            0x25, 0xff, 0xff, 0xff, 0xff, 0x0f, // 0: pushshort -1 (6 bytes)
            0x10, 0x64, 0x00, 0x00, // 6: jump +100 -> target 110
            0x47,
        ];
        // Body 2: iftrue +1 landing in the middle of pushbyte 1 (at offset 5 inside 4..6).
        let mid_ins = vec![
            0x11, 0x01, 0x00, 0x00, // 0: iftrue +1 -> target 5
            0x24, 0x01, // 4: pushbyte 1
            0x47, // 6: returnvoid
        ];

        // Direct `encode_body` check: shrinking pushshort must preserve target -6, never clamp to 0.
        let abc_direct = abc_with_bodies(vec![neg_jump.clone()]);
        let (code_direct, _) = super::super::code::disassemble_code(&abc_direct, &abc_direct.bodies[0]);
        assert_eq!(code_direct.adr2pos_nearest(-6), None);
        let (reencoded, _) = encode_body(&code_direct);
        let mut ops = Vec::new();
        let (def, len) = crate::abc::opcodes::decode_instruction_at(&reencoded, 4, &mut ops).unwrap();
        assert_eq!(def.code, 0x10);
        // Instruction is now at offset 4, len 4 (end 8); target must still be -6 => offset -14.
        assert_eq!(4 + len as i64 + ops[0], -6);

        // In-place deobf entrypoints leave all three damaged bodies byte-identical.
        let mut abc = abc_with_bodies(vec![neg_jump.clone(), past_end.clone(), mid_ins.clone()]);
        for m in 0..3 {
            assert!(!remove_traps(&mut abc, m, true, 0, -1), "method {m}");
            assert!(!group_parts_in_place(&mut abc, m), "method {m}");
            jumps_in_place(&mut abc, m);
            remove_dead_code(&mut abc, m);
            remove_labels_and_debug_line(&mut abc, m);
        }
        remove_traps_batch(&mut abc, &[(0, true, 0, -1), (1, true, 0, -1), (2, true, 0, -1)], false);
        assert_eq!(abc.bodies[0].code, neg_jump);
        assert_eq!(abc.bodies[1].code, past_end);
        assert_eq!(abc.bodies[2].code, mid_ins);
    }

    #[test]
    fn unreachable_damaged_targets_keep_evidence_and_stay_byte_identical() {
        // Body 0: unreachable iftrue +1 lands mid-instruction inside the following pushbyte.
        let unreachable_mid = vec![
            0x47, // 0: returnvoid (reachable)
            0x11, 0x01, 0x00, 0x00, // 1: unreachable iftrue +1 -> 6 (mid pushbyte)
            0x24, 0x01, // 5: pushbyte 1
            0x47, // 7: returnvoid
        ];
        // Body 1: unreachable jump to a negative target (-16 from end 5 -> -11).
        let unreachable_neg = vec![0x47, 0x10, 0xf0, 0xff, 0xff, 0x47];
        // Body 2: unreachable iftrue past the end (+100 -> 105).
        let unreachable_oob = vec![0x47, 0x11, 0x64, 0x00, 0x00, 0x47];
        // Body 3: a legal nested unreachable branch graph must not be flagged as damaged.
        // 0: returnvoid; 1: iftrue -> 5; 5: iftrue -> 9; 9: returnvoid.
        let legal_nested = vec![
            0x47,
            0x11, 0x00, 0x00, 0x00,
            0x11, 0x00, 0x00, 0x00,
            0x47,
        ];
        // Body 4: legal unreachable branch targeting an unreachable instruction and the code end.
        let legal_end = vec![0x47, 0x11, 0x00, 0x00, 0x00, 0x47];

        let broken = [unreachable_mid.clone(), unreachable_neg.clone(), unreachable_oob.clone()];
        for m in 0..broken.len() {
            let one = abc_with_bodies(vec![broken[m].clone()]);
            let (code, decode_damaged) = super::super::code::disassemble_code(&one, &one.bodies[0]);
            assert!(decode_damaged, "body {m} must surface raw unreachable target damage");
            assert!(has_damaged_targets(&code), "body {m} keeps the damaged target for checks");
        }

        let mut abc = abc_with_bodies(vec![
            unreachable_mid.clone(),
            unreachable_neg.clone(),
            unreachable_oob.clone(),
            legal_nested.clone(),
            legal_end.clone(),
        ]);
        for m in 0..3 {
            assert!(!remove_traps(&mut abc, m, true, 0, -1), "method {m}");
            assert!(!group_parts_in_place(&mut abc, m), "method {m}");
            jumps_in_place(&mut abc, m);
            remove_dead_code(&mut abc, m);
            remove_labels_and_debug_line(&mut abc, m);
        }
        remove_traps_batch(&mut abc, &[(0, true, 0, -1), (1, true, 0, -1), (2, true, 0, -1)], false);
        assert_eq!(abc.bodies[0].code, unreachable_mid);
        assert_eq!(abc.bodies[1].code, unreachable_neg);
        assert_eq!(abc.bodies[2].code, unreachable_oob);

        // Legal unreachable branches decode without damage and `remove_traps` may rewrite them.
        for m in 3..5 {
            let one = abc_with_bodies(vec![abc.bodies[m].code.clone()]);
            let (_, decode_damaged) = super::super::code::disassemble_code(&one, &one.bodies[0]);
            assert!(!decode_damaged, "legal unreachable body {m} must not be flagged");
        }
        assert!(remove_traps(&mut abc, 3, true, 0, -1), "legal nested body converts");
        assert!(remove_traps(&mut abc, 4, true, 0, -1), "legal end-target body converts");
    }

    fn exception_snapshot(abc: &Abc, method: usize) -> Vec<(usize, usize, usize, usize, usize)> {
        let bi = abc.body_of[method].unwrap();
        abc.bodies[bi].exceptions.iter().map(|e| (e.start, e.end, e.target, e.type_name, e.var_name)).collect()
    }

    #[test]
    fn damaged_exception_tables_stay_byte_identical_across_in_place_passes() {
        // 0: pushbyte 1 (0..2), 2: label, 3: returnvoid, end = 4.
        let code = vec![0x24, 0x01, 0x09, 0x47];
        let exceptions = [
            // The protected range starts inside the pushbyte operand.
            vec![Exception { start: 1, end: 4, target: 0, type_name: 0, var_name: 0 }],
            // end past the code end.
            vec![Exception { start: 0, end: 5, target: 0, type_name: 0, var_name: 0 }],
            // handler past the code end.
            vec![Exception { start: 0, end: 4, target: 5, type_name: 0, var_name: 0 }],
            // handler equal to the code end does not name an instruction.
            vec![Exception { start: 0, end: 4, target: 4, type_name: 0, var_name: 0 }],
        ];
        let mut abc = abc_with_bodies(vec![code.clone(); exceptions.len()]);
        let mut expected = Vec::new();
        for (m, ex) in exceptions.into_iter().enumerate() {
            abc.bodies[m].exceptions = ex;
            let before = exception_snapshot(&abc, m);
            let (decoded, _) = super::super::code::disassemble_code(&abc, &abc.bodies[m]);
            assert!(has_damaged_targets(&decoded), "method {m} must be flagged from its exception table");
            expected.push(before);
        }
        for m in 0..abc.bodies.len() {
            assert!(!remove_traps(&mut abc, m, true, 0, -1), "method {m}");
            assert!(!group_parts_in_place(&mut abc, m), "method {m}");
            jumps_in_place(&mut abc, m);
            remove_dead_code(&mut abc, m);
            remove_labels_and_debug_line(&mut abc, m);
            assert_eq!(abc.bodies[m].code, code, "method {m} code changed");
            assert_eq!(exception_snapshot(&abc, m), expected[m], "method {m} exception table changed");
        }
        let targets: Vec<(usize, bool, i32, i32)> = (0..abc.bodies.len()).map(|m| (m, true, 0, -1)).collect();
        remove_traps_batch(&mut abc, &targets, false);
        remove_traps_batch(&mut abc, &targets, true);
        for m in 0..abc.bodies.len() {
            assert_eq!(abc.bodies[m].code, code, "batch method {m} code changed");
            assert_eq!(exception_snapshot(&abc, m), expected[m], "batch method {m} exception table changed");
        }
    }

    #[test]
    fn legal_exception_end_at_code_len_is_preserved_and_passes_run() {
        // 0: label, 1: returnvoid; protected range spans the whole body.
        let mut abc = abc_with_bodies(vec![vec![0x09, 0x47]]);
        abc.bodies[0].exceptions = vec![Exception { start: 0, end: 2, target: 1, type_name: 0, var_name: 0 }];
        let (decoded, _) = super::super::code::disassemble_code(&abc, &abc.bodies[0]);
        assert!(!has_damaged_targets(&decoded), "legal end == code.len() must be accepted");
        remove_labels_and_debug_line(&mut abc, 0);
        assert_eq!(abc.bodies[0].code, vec![0x47]);
        let e = &abc.bodies[0].exceptions[0];
        assert_eq!((e.start, e.end, e.target), (0, 1, 0), "end shifts from the old code end to the new code end");

        // Trap removal also runs on a legal body whose protected range ends at code.len().
        let trap_code = vec![0x26, 0x29, 0x47];
        let trap_ex = vec![Exception { start: 0, end: 3, target: 2, type_name: 0, var_name: 0 }];
        let mut abc_trap = abc_with_bodies(vec![trap_code.clone()]);
        abc_trap.bodies[0].exceptions = trap_ex.clone();
        let (decoded, _) = super::super::code::disassemble_code(&abc_trap, &abc_trap.bodies[0]);
        assert!(!has_damaged_targets(&decoded), "legal trap body must not be flagged");
        assert!(remove_traps(&mut abc_trap, 0, true, 0, -1));
        assert_eq!(abc_trap.bodies[0].code, vec![0x47]);
        let e = &abc_trap.bodies[0].exceptions[0];
        assert_eq!((e.start, e.end, e.target), (0, 1, 0));

        let mut abc_batch = abc_with_bodies(vec![trap_code]);
        abc_batch.bodies[0].exceptions = trap_ex;
        remove_traps_batch(&mut abc_batch, &[(0, true, 0, -1)], true);
        assert_eq!(abc_batch.bodies[0].code, vec![0x47]);
        let e = &abc_batch.bodies[0].exceptions[0];
        assert_eq!((e.start, e.end, e.target), (0, 1, 0));
    }
}
