//! An owned, deliberately small AST for testing the consumer-side rewrites.
//! Binding IDs, int semantics and public member access are explicit input evidence.
//! Some variants are constructed only by regression tests for the rewrite guards.

use std::collections::{BTreeMap, BTreeSet};

const MAX_ITERS: usize = 8;
type Binding = usize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Expr {
    Int(i32),
    Bool(bool),
    Str(String),
    Local(Binding),
    Bin(Op, Box<Expr>, Box<Expr>),
    Select(Box<Expr>, Box<Expr>, Box<Expr>),
    #[cfg_attr(not(test), allow(dead_code))]
    Assign(Binding, Box<Expr>),
    Array(Vec<Expr>),
    PublicIndex(Box<Expr>, Box<Expr>),
    Member(Box<Expr>, String),
    Call(Box<Expr>, Vec<Expr>),
    External(&'static str),
    Closure(Vec<Stmt>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Op {
    AddInt,
    SubInt,
    MulInt,
    Xor,
    OrBits,
    Eq,
    Lt,
    Gt,
    #[cfg_attr(not(test), allow(dead_code))]
    And,
    Or,
    Concat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Stmt {
    Let(Binding, Expr),
    Eval(Expr),
    #[cfg_attr(not(test), allow(dead_code))]
    WriteIndex(Expr, Expr, Expr),
    If(Expr, Vec<Stmt>, Vec<Stmt>),
    Return(Expr),
    Dispatch {
        state: Binding,
        entry: i32,
        arms: BTreeMap<i32, Arm>,
    },
}

// A dispatcher is admitted only after its loop/switch structure, targeting and fallthrough
// have been checked. These edges model terminal transfers back to the same dispatcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Arm {
    pub(super) body: Vec<Stmt>,
    pub(super) exit: Exit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Exit {
    Next(i32),
    Branch(Expr, i32, i32),
    Return(Expr),
    #[cfg_attr(not(test), allow(dead_code))]
    Dynamic(Expr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Ast {
    /// Binding IDs index this table. Captures reuse the enclosing binding's ID.
    pub(super) names: Vec<String>,
    pub(super) body: Vec<Stmt>,
}

#[derive(Clone, Copy, Debug, Ord, PartialOrd, PartialEq, Eq)]
pub(super) enum Bailout {
    StateUse,
    Dynamic,
    MissingTarget,
    RevisitedState,
    NestedDispatcher,
}

#[derive(Debug, Default)]
pub(super) struct Stats {
    pub(super) changed: bool,
    pub(super) iterations: usize,
    pub(super) renamed: usize,
    pub(super) folded: usize,
    pub(super) inlined_reads: usize,
    pub(super) dot_members: usize,
    pub(super) removed_tables: usize,
    pub(super) removed_branches: usize,
    pub(super) dispatchers: usize,
    pub(super) unreachable_states: usize,
    pub(super) bailouts: BTreeSet<Bailout>,
}

impl Stats {
    fn edits(&self) -> usize {
        self.renamed
            + self.folded
            + self.inlined_reads
            + self.dot_members
            + self.removed_tables
            + self.removed_branches
            + self.dispatchers
    }
}

pub(super) fn run_passes(ast: &mut Ast) -> Stats {
    let mut stats = Stats::default();
    for iteration in 1..=MAX_ITERS {
        stats.iterations = iteration;
        let before = stats.edits();
        sanitize_identifiers(&mut ast.names, &mut stats);
        constant_fold_and_inline(&mut ast.body, &mut stats);
        dead_code_elimination(&mut ast.body, &mut stats);
        unflatten_switch(&mut ast.body, &mut stats);
        if stats.edits() == before {
            break;
        }
        stats.changed = true;
    }
    stats
}

fn identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    let first = |b: u8| b.is_ascii_alphabetic() || matches!(b, b'_' | b'$');
    let reserved = "as break case catch class const continue debugger default delete do else extends false finally for function get if implements import in include instanceof interface internal is namespace native new null override package private protected public return set static super switch this throw true try typeof use var void while with each final dynamic abstract boolean byte cast char double enum export float goto intrinsic long prototype short synchronized throws to transient type virtual volatile yield";
    bytes.next().is_some_and(first)
        && bytes.all(|b| first(b) || b.is_ascii_digit())
        && !reserved.split_ascii_whitespace().any(|word| word == name)
}

fn sanitize_identifiers(names: &mut [String], stats: &mut Stats) {
    // Reserve names for the whole closure tree before assigning any replacements.
    let mut used: BTreeSet<_> = names.iter().cloned().collect();
    let mut next = 1;
    for name in names.iter_mut().filter(|name| !identifier(name)) {
        loop {
            let fresh = format!("_loc_{next}");
            next += 1;
            if used.insert(fresh.clone()) {
                *name = fresh;
                stats.renamed += 1;
                break;
            }
        }
    }
}

fn visit_expr(
    expr: &mut Expr,
    binding: &mut impl FnMut(Binding),
    edit: &mut impl FnMut(&mut Expr),
) {
    match expr {
        Expr::Bin(_, left, right) | Expr::PublicIndex(left, right) => {
            visit_expr(left, binding, edit);
            visit_expr(right, binding, edit);
        }
        Expr::Select(cond, yes, no) => {
            visit_expr(cond, binding, edit);
            visit_expr(yes, binding, edit);
            visit_expr(no, binding, edit);
        }
        Expr::Assign(_, value) | Expr::Member(value, _) => visit_expr(value, binding, edit),
        Expr::Call(callee, args) => {
            visit_expr(callee, binding, edit);
            for arg in args {
                visit_expr(arg, binding, edit);
            }
        }
        Expr::Array(items) => {
            for item in items {
                visit_expr(item, binding, edit);
            }
        }
        Expr::Closure(body) => visit_statements(body, binding, edit),
        Expr::Int(_) | Expr::Bool(_) | Expr::Str(_) | Expr::Local(_) | Expr::External(_) => {}
    }
    edit(expr);
}

fn visit_statements(
    body: &mut [Stmt],
    binding: &mut impl FnMut(Binding),
    edit: &mut impl FnMut(&mut Expr),
) {
    for stmt in body {
        match stmt {
            Stmt::Let(id, expr) => {
                binding(*id);
                visit_expr(expr, binding, edit);
            }
            Stmt::Eval(expr) | Stmt::Return(expr) => visit_expr(expr, binding, edit),
            Stmt::WriteIndex(obj, index, value) => {
                visit_expr(obj, binding, edit);
                visit_expr(index, binding, edit);
                visit_expr(value, binding, edit);
            }
            Stmt::If(cond, yes, no) => {
                visit_expr(cond, binding, edit);
                visit_statements(yes, binding, edit);
                visit_statements(no, binding, edit);
            }
            Stmt::Dispatch { state, arms, .. } => {
                binding(*state);
                for arm in arms.values_mut() {
                    visit_statements(&mut arm.body, binding, edit);
                    match &mut arm.exit {
                        Exit::Return(expr) | Exit::Dynamic(expr) | Exit::Branch(expr, ..) => {
                            visit_expr(expr, binding, edit)
                        }
                        Exit::Next(_) => {}
                    }
                }
            }
        }
    }
}

fn is_pure(expr: &Expr) -> bool {
    match expr {
        Expr::Int(_) | Expr::Bool(_) | Expr::Str(_) | Expr::Local(_) => true,
        Expr::Bin(Op::And | Op::Or, left, right) => is_pure(left) && is_pure(right),
        Expr::Bin(..) => fold(expr).is_some(),
        Expr::Select(cond, yes, no) => is_pure(cond) && is_pure(yes) && is_pure(no),
        _ => false,
    }
}

fn fold(expr: &Expr) -> Option<Expr> {
    match expr {
        Expr::Select(cond, yes, no) if matches!(**cond, Expr::Bool(_)) => {
            Some(if **cond == Expr::Bool(true) {
                (**yes).clone()
            } else {
                (**no).clone()
            })
        }
        Expr::Bin(op, left, right) => match (op, &**left, &**right) {
            (Op::AddInt, Expr::Int(a), Expr::Int(b)) => Some(Expr::Int(a.wrapping_add(*b))),
            (Op::SubInt, Expr::Int(a), Expr::Int(b)) => Some(Expr::Int(a.wrapping_sub(*b))),
            (Op::MulInt, Expr::Int(a), Expr::Int(b)) => Some(Expr::Int(a.wrapping_mul(*b))),
            (Op::Xor, Expr::Int(a), Expr::Int(b)) => Some(Expr::Int(a ^ b)),
            (Op::OrBits, Expr::Int(a), Expr::Int(b)) => Some(Expr::Int(a | b)),
            (Op::Eq, Expr::Int(a), Expr::Int(b)) => Some(Expr::Bool(a == b)),
            (Op::Lt, Expr::Int(a), Expr::Int(b)) => Some(Expr::Bool(a < b)),
            (Op::Gt, Expr::Int(a), Expr::Int(b)) => Some(Expr::Bool(a > b)),
            (Op::Concat, Expr::Str(a), Expr::Str(b)) => Some(Expr::Str(format!("{a}{b}"))),
            (Op::And, Expr::Bool(false), _) => Some(Expr::Bool(false)),
            (Op::Or, Expr::Bool(true), _) => Some(Expr::Bool(true)),
            (Op::And, Expr::Bool(true), _) | (Op::Or, Expr::Bool(false), _) => {
                Some((**right).clone())
            }
            _ => None,
        },
        _ => None,
    }
}

fn constant_fold_and_inline(body: &mut Vec<Stmt>, stats: &mut Stats) {
    visit_statements(body, &mut |_| {}, &mut |expr| {
        if let Some(value) = fold(expr) {
            *expr = value;
            stats.folded += 1;
        }
    });

    // Restrict the proof to fresh arrays at method entry. An unmatched use can escape,
    // mutate or rebind the array and invalidates every substitution for that table.
    let mut at = 0;
    while let Some(Stmt::Let(binding, Expr::Array(items))) = body.get(at) {
        let binding = *binding;
        let Some(values): Option<Vec<_>> = items
            .iter()
            .map(|item| match item {
                Expr::Str(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
        else {
            break;
        };
        let mut uses: usize = 0;
        let mut writes = false;
        let mut reads: usize = 0;
        visit_statements(
            &mut body[at + 1..],
            &mut |id| writes |= id == binding,
            &mut |expr| {
                uses += usize::from(
                    matches!(expr, Expr::Local(id) | Expr::Assign(id, _) if *id == binding),
                );
                reads += usize::from(table_read(expr, binding, &values).is_some());
            },
        );
        if writes || uses != reads {
            at += 1;
            continue;
        }
        visit_statements(&mut body[at + 1..], &mut |_| {}, &mut |expr| {
            if let Some(value) = table_read(expr, binding, &values) {
                *expr = Expr::Str(value.to_owned());
                stats.inlined_reads += 1;
            }
        });
        body.remove(at);
        stats.removed_tables += 1;
    }

    visit_statements(body, &mut |_| {}, &mut |expr| {
        let Expr::PublicIndex(obj, key) = expr else {
            return;
        };
        let Expr::Str(name) = &**key else { return };
        if identifier(name) {
            *expr = Expr::Member(obj.clone(), name.clone());
            stats.dot_members += 1;
        }
    });
}

fn table_read<'a>(expr: &Expr, binding: Binding, values: &'a [String]) -> Option<&'a str> {
    let Expr::PublicIndex(table, index) = expr else {
        return None;
    };
    let (Expr::Local(id), Expr::Int(index)) = (&**table, &**index) else {
        return None;
    };
    if *id != binding {
        return None;
    }
    values
        .get(usize::try_from(*index).ok()?)
        .map(String::as_str)
}

fn dead_code_elimination(body: &mut Vec<Stmt>, stats: &mut Stats) {
    // Control flows in this owned subset enter a block only at its first statement.
    let mut cleaned = Vec::with_capacity(body.len());
    for stmt in std::mem::take(body) {
        match stmt {
            Stmt::If(Expr::Bool(cond), mut yes, mut no) => {
                let live = if cond { &mut yes } else { &mut no };
                dead_code_elimination(live, stats);
                cleaned.append(live);
                stats.removed_branches += 1;
            }
            Stmt::If(Expr::Bin(op, left, right), mut yes, mut no)
                if matches!(
                    (op, &*right),
                    (Op::And, Expr::Bool(false)) | (Op::Or, Expr::Bool(true))
                ) =>
            {
                if !is_pure(&left) {
                    cleaned.push(Stmt::Eval(*left));
                }
                let live = if op == Op::Or { &mut yes } else { &mut no };
                dead_code_elimination(live, stats);
                cleaned.append(live);
                stats.removed_branches += 1;
            }
            Stmt::If(cond, mut yes, mut no) => {
                dead_code_elimination(&mut yes, stats);
                dead_code_elimination(&mut no, stats);
                cleaned.push(Stmt::If(cond, yes, no));
            }
            Stmt::Dispatch {
                state,
                entry,
                mut arms,
            } => {
                for arm in arms.values_mut() {
                    dead_code_elimination(&mut arm.body, stats);
                    if let Exit::Branch(Expr::Bool(cond), yes, no) = arm.exit {
                        arm.exit = Exit::Next(if cond { yes } else { no });
                        stats.removed_branches += 1;
                    }
                }
                cleaned.push(Stmt::Dispatch { state, entry, arms });
            }
            other => cleaned.push(other),
        }
    }
    let live = cleaned
        .iter()
        .position(|stmt| matches!(stmt, Stmt::Return(_)))
        .map_or(cleaned.len(), |i| i + 1);
    stats.removed_branches += cleaned.len() - live;
    cleaned.truncate(live);
    *body = cleaned;
}

fn uses_binding(body: &mut [Stmt], binding: Binding) -> bool {
    let mut found = false;
    let mut writes = false;
    visit_statements(body, &mut |id| writes |= id == binding, &mut |expr| {
        found |= matches!(expr, Expr::Local(id) | Expr::Assign(id, _) if *id == binding);
    });
    found || writes
}

fn expr_uses_binding(expr: &mut Expr, binding: Binding) -> bool {
    let mut found = false;
    let mut writes = false;
    visit_expr(expr, &mut |id| writes |= id == binding, &mut |expr| {
        found |= matches!(expr, Expr::Local(id) | Expr::Assign(id, _) if *id == binding);
    });
    found || writes
}

fn unflatten_switch(body: &mut Vec<Stmt>, stats: &mut Stats) {
    let mut offset = 0;
    while offset < body.len() {
        let Stmt::Dispatch { state, .. } = body[offset] else {
            offset += 1;
            continue;
        };
        let outside = uses_binding(&mut body[..offset], state)
            || uses_binding(&mut body[offset + 1..], state);
        let mut visited = BTreeSet::new();
        let Stmt::Dispatch { arms, .. } = &mut body[offset] else {
            unreachable!()
        };
        let inside = arms.values_mut().any(|arm| {
            uses_binding(&mut arm.body, state)
                || match &mut arm.exit {
                    Exit::Return(expr) | Exit::Dynamic(expr) | Exit::Branch(expr, ..) => {
                        expr_uses_binding(expr, state)
                    }
                    Exit::Next(_) => false,
                }
        });
        let structured = if outside || inside {
            Err(Bailout::StateUse)
        } else {
            let Stmt::Dispatch { entry, arms, .. } = &body[offset] else {
                unreachable!()
            };
            expand(*entry, arms, &mut visited).map(|result| (result, arms.len() - visited.len()))
        };
        match structured {
            Ok((structured, unreachable)) => {
                stats.dispatchers += 1;
                stats.unreachable_states += unreachable;
                let len = structured.len();
                body.splice(offset..offset + 1, structured);
                offset += len;
            }
            Err(reason) => {
                stats.bailouts.insert(reason);
                offset += 1;
            }
        }
    }
}

fn expand(
    entry: i32,
    arms: &BTreeMap<i32, Arm>,
    visited: &mut BTreeSet<i32>,
) -> Result<Vec<Stmt>, Bailout> {
    let arm = arms.get(&entry).ok_or(Bailout::MissingTarget)?;
    if !visited.insert(entry) {
        return Err(Bailout::RevisitedState);
    }
    fn supported(body: &[Stmt]) -> bool {
        body.iter().all(|stmt| match stmt {
            Stmt::If(_, yes, no) => supported(yes) && supported(no),
            Stmt::Dispatch { .. } | Stmt::Return(_) => false,
            _ => true,
        })
    }
    if !supported(&arm.body) {
        return Err(Bailout::NestedDispatcher);
    }
    let mut body = arm.body.clone();
    match &arm.exit {
        Exit::Next(next) => body.extend(expand(*next, arms, visited)?),
        Exit::Branch(cond, yes, no) => body.push(Stmt::If(
            cond.clone(),
            expand(*yes, arms, visited)?,
            expand(*no, arms, visited)?,
        )),
        Exit::Return(expr) => body.push(Stmt::Return(expr.clone())),
        Exit::Dynamic(_) => return Err(Bailout::Dynamic),
    }
    Ok(body)
}

pub(super) fn bin(op: Op, left: Expr, right: Expr) -> Expr {
    Expr::Bin(op, Box::new(left), Box::new(right))
}
