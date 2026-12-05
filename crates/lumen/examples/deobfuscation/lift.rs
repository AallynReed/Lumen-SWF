//! Project the fixture's integer method into the owned Pass AST using only public APIs.
//!
//! The example uses `Exporter::new` with deobfuscation disabled and known-valid branch targets.
//! With instruction rewriting or repair, `Item::src` indexes the prepared instruction list and
//! cannot be used to index an independent decode of the original method body.

use lumen::abc::decomp::item::{Bin, It, List, K};
use lumen::abc::decomp::method::Converted;
use lumen::abc::opcodes::{decode, Dialect, Instruction};
use lumen::abc::Abc;

use super::passes::{bin, Ast, Expr, Op, Stmt};

pub(super) fn integer_method(abc: &Abc, method: usize, converted: &Converted) -> Option<Ast> {
    let method_body = abc.body(method)?;
    if !method_body.exceptions.is_empty() {
        return None;
    }
    let instructions = decode(&method_body.code, Dialect::of(abc.major, abc.minor)).ok()?;
    let names = (0..method_body.max_regs)
        .map(|reg| format!("r{reg}"))
        .collect();
    let body = statements(&converted.items, &instructions)?;
    Some(Ast { names, body })
}

fn statements(list: &List, code: &[Instruction]) -> Option<Vec<Stmt>> {
    list.borrow()
        .iter()
        .map(|item| statement(item, code))
        .collect()
}

fn statement(item: &It, code: &[Instruction]) -> Option<Stmt> {
    let item = item.borrow();
    Some(match &item.k {
        K::If {
            expr,
            on_true,
            on_false,
            ..
        } => Stmt::If(
            expression(expr, code)?,
            statements(on_true, code)?,
            statements(on_false, code)?,
        ),
        K::ReturnValue => Stmt::Return(expression(item.value.as_ref()?, code)?),
        K::Declaration { assignment, .. } => statement(assignment, code)?,
        K::SetLocal { reg, set, .. } if set.compound_op.is_none() => Stmt::Let(
            usize::try_from(*reg).ok()?,
            expression(item.value.as_ref()?, code)?,
        ),
        _ => return None,
    })
}

fn expression(item: &It, code: &[Instruction]) -> Option<Expr> {
    let item = item.borrow();
    Some(match &item.k {
        K::IntegerValue(v) | K::IntegerValueA { v, .. } => Expr::Int(*v),
        K::True => Expr::Bool(true),
        K::False => Expr::Bool(false),
        K::Boolean(v) => Expr::Bool(*v),
        K::LocalReg { reg, .. } => Expr::Local(usize::try_from(*reg).ok()?),
        K::Bin { op, l, r } => {
            let origin = item.src.and_then(|src| code.get(src)).map(|i| i.name);
            let op = match (op, origin) {
                (Bin::Add, Some("add_i")) => Op::AddInt,
                (Bin::Sub, Some("subtract_i")) => Op::SubInt,
                (Bin::Mul, Some("multiply_i")) => Op::MulInt,
                (Bin::BitOr, _) => Op::OrBits,
                (Bin::BitXor, _) => Op::Xor,
                (Bin::Eq, _) => Op::Eq,
                (Bin::Lt, _) => Op::Lt,
                _ => return None,
            };
            bin(op, expression(l, code)?, expression(r, code)?)
        }
        K::Ternar {
            expr,
            on_true,
            on_false,
        } => Expr::Select(
            Box::new(expression(expr, code)?),
            Box::new(expression(on_true, code)?),
            Box::new(expression(on_false, code)?),
        ),
        _ => return None,
    })
}
