//! Simplifications on converted AVM2 source trees.

use std::rc::Rc;

use rustc_hash::FxHashSet;

use super::code::Code;
use super::item::{children, prec, Bin, It, List, K};

pub(super) fn simplify(items: &List, code: &Code) {
    if items.borrow().is_empty() {
        return;
    }
    // The tree can share subexpressions and jump targets. Visit each node once, bottom-up.
    let mut seen = FxHashSet::default();
    let mut work: Vec<_> = items
        .borrow()
        .iter()
        .rev()
        .cloned()
        .map(|item| (item, false))
        .collect();
    let mut has_jumps = false;
    let mut blocks = vec![items.clone()];
    while let Some((item, expanded)) = work.pop() {
        super::method::check_deadline();
        if expanded {
            fold_literal(&item, code);
            continue;
        }
        if !seen.insert(Rc::as_ptr(&item)) {
            continue;
        }
        match &item.borrow().k {
            K::Goto { .. } | K::Label { .. } => has_jumps = true,
            K::If {
                on_true, on_false, ..
            } => blocks.extend([on_true.clone(), on_false.clone()]),
            K::While { cmds, .. }
            | K::DoWhile { cmds, .. }
            | K::For { cmds, .. }
            | K::ForIn { cmds, .. }
            | K::ForEachIn { cmds, .. }
            | K::Block { cmds } => blocks.push(cmds.clone()),
            K::Switch { case_cmds, .. } => blocks.extend(case_cmds.iter().cloned()),
            K::Try {
                try_cmds,
                catch_cmds,
                finally,
                ..
            } => {
                blocks.push(try_cmds.clone());
                blocks.extend(catch_cmds.iter().cloned());
                if let Some(fin) = finally {
                    blocks.push(fin.clone());
                }
            }
            K::With { items, .. } | K::Package { items, .. } => blocks.push(items.clone()),
            _ => {}
        }
        work.push((item.clone(), true));
        work.extend(
            children(&item, false)
                .into_iter()
                .rev()
                .map(|child| (child, false)),
        );
    }
    if !has_jumps {
        for block in blocks.into_iter().rev() {
            prune_branches(&block);
        }
    }
}

fn fold_literal(item: &It, code: &Code) {
    let replacement = {
        let node = item.borrow();
        match &node.k {
            K::Bin { op, l, r } => fold_binary(
                *op,
                l,
                r,
                node.src.and_then(|i| code.ins.get(i)).map(|i| i.name),
            ),
            K::Ternar {
                expr,
                on_true,
                on_false,
            } => bool_value(expr).and_then(|yes| {
                let chosen = if yes { on_true } else { on_false };
                let chosen = chosen.borrow();
                match &chosen.k {
                    K::True
                    | K::False
                    | K::Boolean(_)
                    | K::IntegerValue(_)
                    | K::IntegerValueA { .. }
                    | K::Str(_) => Some(chosen.k.clone()),
                    _ => None,
                }
            }),
            _ => None,
        }
    };
    if let Some(kind) = replacement {
        let mut node = item.borrow_mut();
        // A negative literal is rendered with a leading minus. Keep it separate from an
        // enclosing unary minus, where adjacent signs would form a decrement token.
        node.k = match int_value(&kind) {
            Some(v) if v < 0 => K::IntegerValueA {
                v,
                formatted: format!("({v})"),
            },
            _ => kind,
        };
        node.prec = prec::PRIMARY;
        node.value = None;
    }
}

fn fold_binary(op: Bin, left: &It, right: &It, opcode: Option<&str>) -> Option<K> {
    let left = left.borrow();
    let right = right.borrow();
    if let (Bin::Add, K::Str(a), K::Str(b)) = (op, &left.k, &right.k) {
        // Bound allocations when a shared expression repeatedly doubles a string.
        if opcode == Some("add") && a.len().saturating_add(b.len()) <= 64 * 1024 {
            return Some(K::Str(format!("{a}{b}")));
        }
    }
    let (a, b) = (int_value(&left.k)?, int_value(&right.k)?);
    let value = match (op, opcode) {
        (Bin::Add, Some("add_i")) => a.wrapping_add(b),
        (Bin::Sub, Some("subtract_i")) => a.wrapping_sub(b),
        (Bin::Mul, Some("multiply_i")) => a.wrapping_mul(b),
        (Bin::BitXor, _) => a ^ b,
        (Bin::BitOr, _) => a | b,
        (Bin::BitAnd, _) => a & b,
        (Bin::Eq | Bin::StrictEq, _) => return Some(K::Boolean(a == b)),
        (Bin::Neq | Bin::StrictNeq, _) => return Some(K::Boolean(a != b)),
        (Bin::Lt, _) => return Some(K::Boolean(a < b)),
        (Bin::Le, _) => return Some(K::Boolean(a <= b)),
        (Bin::Gt, _) => return Some(K::Boolean(a > b)),
        (Bin::Ge, _) => return Some(K::Boolean(a >= b)),
        _ => return None,
    };
    Some(K::IntegerValueA {
        v: value,
        formatted: value.to_string(),
    })
}

fn int_value(kind: &K) -> Option<i32> {
    match kind {
        K::IntegerValue(n) | K::IntegerValueA { v: n, .. } => Some(*n),
        _ => None,
    }
}

fn bool_value(item: &It) -> Option<bool> {
    match item.borrow().k {
        K::True => Some(true),
        K::False => Some(false),
        K::Boolean(value) => Some(value),
        _ => None,
    }
}

fn prune_branches(block: &List) {
    let mut original = std::mem::take(&mut *block.borrow_mut());
    let mut rewritten = Vec::with_capacity(original.len());
    for item in original.drain(..) {
        super::method::check_deadline();
        let parts = {
            let item = item.borrow();
            match &item.k {
                K::If {
                    expr,
                    on_true,
                    on_false,
                    ..
                } => bool_value(expr).map(|yes| {
                    if yes {
                        (on_true.clone(), on_false.clone())
                    } else {
                        (on_false.clone(), on_true.clone())
                    }
                }),
                _ => None,
            }
        };
        if let Some((live, dead)) = parts {
            // AS3 declarations are method-scoped even when their initializer is unreachable.
            if !Rc::ptr_eq(block, &live) && !Rc::ptr_eq(block, &dead) && can_discard(&dead) {
                rewritten.extend(live.borrow().iter().cloned());
                continue;
            }
        }
        rewritten.push(item);
    }
    *block.borrow_mut() = rewritten;
}

fn can_discard(block: &List) -> bool {
    let mut seen = FxHashSet::default();
    let mut work = block.borrow().clone();
    while let Some(item) = work.pop() {
        super::method::check_deadline();
        if !seen.insert(Rc::as_ptr(&item)) {
            continue;
        }
        match &item.borrow().k {
            K::Declaration { .. }
            | K::SetLocal { .. }
            | K::SetSlot { .. }
            | K::InitProperty { .. }
            | K::StoreNewActivation { .. }
            | K::SetTemporary { .. }
            | K::DuplicateSource { .. }
            | K::TraitSlotConst { .. }
            | K::Label { .. }
            | K::Goto { .. }
            | K::Push { .. }
            | K::Pop
            | K::Unparsed(_)
            | K::Try { .. }
            | K::With { .. }
            | K::WithEnd { .. }
            | K::ScriptEnd => return false,
            _ => {}
        }
        work.extend(children(&item, false));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::item::{bare, bin, empty_list, if_item, integer_a, new_list};
    use super::*;
    use crate::abc::{Abc, MethodBody};

    fn code() -> Code {
        Code::new(
            &Abc::empty(),
            &MethodBody {
                method: 0,
                max_stack: 2,
                max_regs: 1,
                init_scope_depth: 0,
                max_scope_depth: 0,
                code: vec![0xC5, 0xA0], // add_i, add
                exceptions: vec![],
                traits: vec![],
            },
        )
    }

    #[test]
    fn only_integer_opcode_wraps() {
        let sum = |src| {
            bin(
                Bin::Add,
                Some(src),
                None,
                integer_a(None, None, i32::MAX),
                integer_a(None, None, 1),
            )
        };
        let int_add = sum(0);
        let number_add = sum(1);
        let negation = super::super::item::mk(
            K::Un {
                op: super::super::item::Un::Neg,
                ty: None,
            },
            None,
            None,
            prec::UNARY,
            Some(int_add.clone()),
        );
        let items = new_list(vec![negation.clone(), number_add.clone()]);
        simplify(&items, &code());
        assert_eq!(int_value(&int_add.borrow().k), Some(i32::MIN));
        assert!(matches!(number_add.borrow().k, K::Bin { .. }));
        use super::super::{
            ctx::{Config, Ctx, LocalData},
            print,
        };
        let abc = Abc::empty();
        let ctx = Ctx::new(&abc, Config::default());
        assert_eq!(
            print::to_str(&negation, &LocalData::new(&ctx)),
            "-(-2147483648)"
        );
    }

    #[test]
    fn prunes_a_large_block_of_constant_branches() {
        let items = new_list(
            (0..4096)
                .map(|_| {
                    if_item(
                        None,
                        None,
                        bare(K::False, prec::PRIMARY),
                        empty_list(),
                        empty_list(),
                    )
                })
                .collect(),
        );
        simplify(&items, &code());
        assert!(items.borrow().is_empty());
    }

    #[test]
    fn prunes_constant_branch_but_retains_effects_and_declarations() {
        let ret = bare(K::ReturnVoid, prec::NOPRECEDENCE);
        let removed = if_item(
            None,
            None,
            bare(K::True, prec::PRIMARY),
            new_list(vec![ret.clone()]),
            empty_list(),
        );
        let declaration = bare(
            K::Declaration {
                assignment: ret.clone(),
                ty: None,
                type_is_null: true,
                show_value: false,
            },
            prec::NOPRECEDENCE,
        );
        let keeps_binding = if_item(
            None,
            None,
            bare(K::False, prec::PRIMARY),
            new_list(vec![declaration]),
            empty_list(),
        );
        let call = bare(
            K::Call {
                receiver: bare(K::Null, prec::PRIMARY),
                function: bare(K::Undefined, prec::PRIMARY),
                args: empty_list(),
            },
            prec::PRIMARY,
        );
        let condition = bin(Bin::And, None, None, call, bare(K::False, prec::PRIMARY));
        let keeps_call = if_item(
            None,
            None,
            condition,
            new_list(vec![ret.clone()]),
            empty_list(),
        );
        let items = new_list(vec![removed, keeps_binding.clone(), keeps_call.clone()]);
        for _ in 0..2 {
            simplify(&items, &code());
            let items = items.borrow();
            assert_eq!(items.len(), 3);
            assert!(Rc::ptr_eq(&items[0], &ret));
            assert!(Rc::ptr_eq(&items[1], &keeps_binding));
            assert!(Rc::ptr_eq(&items[2], &keeps_call));
        }
    }

    #[test]
    fn prunes_constant_branches_inside_try_and_with() {
        let keep_try = bare(K::ReturnVoid, prec::NOPRECEDENCE);
        let keep_catch = bare(K::ReturnVoid, prec::NOPRECEDENCE);
        let keep_finally = bare(K::ReturnVoid, prec::NOPRECEDENCE);
        let keep_with = bare(K::ReturnVoid, prec::NOPRECEDENCE);
        let const_if = |live: It| {
            if_item(
                None,
                None,
                bare(K::True, prec::PRIMARY),
                new_list(vec![live]),
                empty_list(),
            )
        };
        let try_cmds = new_list(vec![const_if(keep_try.clone())]);
        let catch_cmds = vec![new_list(vec![const_if(keep_catch.clone())])];
        let finally_cmds = new_list(vec![const_if(keep_finally.clone())]);
        let try_item = bare(
            K::Try {
                try_cmds: try_cmds.clone(),
                catch_ex: Vec::new(),
                catch_cmds: catch_cmds.clone(),
                finally: Some(finally_cmds.clone()),
                fin_catch_name: String::new(),
            },
            prec::NOPRECEDENCE,
        );
        let with_cmds = new_list(vec![const_if(keep_with.clone())]);
        let with_item = bare(
            K::With {
                scope: bare(K::Null, prec::PRIMARY),
                items: with_cmds.clone(),
            },
            prec::NOPRECEDENCE,
        );
        let items = new_list(vec![try_item, with_item]);
        simplify(&items, &code());
        assert!(Rc::ptr_eq(&try_cmds.borrow()[0], &keep_try));
        assert!(Rc::ptr_eq(&catch_cmds[0].borrow()[0], &keep_catch));
        assert!(Rc::ptr_eq(&finally_cmds.borrow()[0], &keep_finally));
        assert!(Rc::ptr_eq(&with_cmds.borrow()[0], &keep_with));
    }

    #[test]
    fn retains_temp_and_trait_declarations_in_dead_branches() {
        let set_temp = super::super::item::mk(
            K::SetTemporary {
                temp: 1,
                declaration: true,
                ref_count: 1,
                suffix: String::new(),
            },
            None,
            None,
            prec::PRIMARY,
            Some(integer_a(None, None, 1)),
        );
        let dup_src = super::super::item::mk(
            K::DuplicateSource {
                temp: 2,
                declaration: true,
            },
            None,
            None,
            prec::PRIMARY,
            Some(integer_a(None, None, 2)),
        );
        let trait_slot = bare(
            K::TraitSlotConst {
                script: 0,
                class: -1,
                trait_index: 0,
                is_static: false,
                initializer: 0,
                method: 0,
                value: None,
            },
            prec::NOPRECEDENCE,
        );
        let keep_set_temp = if_item(None, None, bare(K::False, prec::PRIMARY), new_list(vec![set_temp]), empty_list());
        let keep_dup_src = if_item(None, None, bare(K::False, prec::PRIMARY), new_list(vec![dup_src]), empty_list());
        let keep_trait_slot = if_item(None, None, bare(K::False, prec::PRIMARY), new_list(vec![trait_slot]), empty_list());
        let items = new_list(vec![keep_set_temp.clone(), keep_dup_src.clone(), keep_trait_slot.clone()]);
        simplify(&items, &code());
        let borrowed = items.borrow();
        assert_eq!(borrowed.len(), 3);
        assert!(Rc::ptr_eq(&borrowed[0], &keep_set_temp));
        assert!(Rc::ptr_eq(&borrowed[1], &keep_dup_src));
        assert!(Rc::ptr_eq(&borrowed[2], &keep_trait_slot));
    }
}
