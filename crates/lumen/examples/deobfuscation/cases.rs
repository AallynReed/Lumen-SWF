use std::collections::BTreeMap;

use super::passes::{bin, run_passes, Arm, Ast, Exit, Expr, Op, Stmt};

fn ast(names: &[&str], body: Vec<Stmt>) -> Ast {
    Ast {
        names: names.iter().map(|name| (*name).into()).collect(),
        body,
    }
}

fn string(s: &str) -> Expr {
    Expr::Str(s.into())
}
fn index(obj: Expr, key: Expr) -> Expr {
    Expr::PublicIndex(Box::new(obj), Box::new(key))
}
fn call(callee: Expr, args: Vec<Expr>) -> Expr {
    Expr::Call(Box::new(callee), args)
}

fn fold_case() -> (Ast, Ast) {
    use Expr::{Int, Local};
    let sum = bin(Op::AddInt, Local(0), Local(1));
    let condition = bin(
        Op::Eq,
        bin(Op::OrBits, bin(Op::Xor, Int(47), Int(47)), Int(0)),
        Int(0),
    );
    let ternary = Expr::Select(
        Box::new(bin(Op::Eq, bin(Op::AddInt, Int(1), Int(1)), Int(2))),
        Box::new(sum.clone()),
        Box::new(bin(Op::SubInt, Local(0), Local(1))),
    );
    let dirty = vec![
        Stmt::If(
            condition,
            vec![
                Stmt::If(
                    bin(Op::Lt, bin(Op::MulInt, Int(3), Int(4)), Int(10)),
                    vec![Stmt::Let(2, Int(99))],
                    vec![],
                ),
                Stmt::Return(ternary),
            ],
            vec![],
        ),
        Stmt::Return(Int(-1)),
    ];
    (
        ast(&["a", "b", "unreachable"], dirty),
        ast(&["a", "b", "unreachable"], vec![Stmt::Return(sum)]),
    )
}

fn names_case() -> (Ast, Ast) {
    use Expr::Local;
    let body = vec![
        Stmt::Let(2, bin(Op::AddInt, Local(0), Local(1))),
        Stmt::Let(3, Expr::Closure(vec![Stmt::Return(Local(2))])),
        Stmt::Eval(index(Local(4), string("§-raw§"))),
        Stmt::Return(call(Local(3), vec![])),
    ];
    (
        ast(
            &["class", "_loc_1", "§_-1a§", "0_fn", "dynObj"],
            body.clone(),
        ),
        ast(&["_loc_2", "_loc_1", "_loc_3", "_loc_4", "dynObj"], body),
    )
}

fn table_case() -> (Ast, Ast) {
    use Expr::{Int, Local};
    let read = |slot| index(Local(2), Int(slot));
    let dirty = vec![
        Stmt::Let(
            2,
            Expr::Array(vec![
                bin(Op::Concat, string("len"), string("gth")),
                bin(Op::Concat, string("sub"), string("str")),
                string("a-b"),
            ]),
        ),
        Stmt::If(
            bin(Op::Gt, index(Local(0), read(0)), Int(4)),
            vec![Stmt::Return(call(
                index(Local(0), read(1)),
                vec![Int(0), Int(2)],
            ))],
            vec![],
        ),
        Stmt::Return(index(Local(1), read(2))),
    ];
    let member = |name: &str| Expr::Member(Box::new(Local(0)), name.into());
    let clean = vec![
        Stmt::If(
            bin(Op::Gt, member("length"), Int(4)),
            vec![Stmt::Return(call(member("substr"), vec![Int(0), Int(2)]))],
            vec![],
        ),
        Stmt::Return(index(Local(1), string("a-b"))),
    ];
    (
        ast(&["s", "obj", "_str"], dirty),
        ast(&["s", "obj", "_str"], clean),
    )
}

fn state_case() -> (Ast, Ast) {
    use Expr::{Int, Local};
    let cond = bin(Op::Gt, Local(0), Int(0));
    let acc = Stmt::Let(1, bin(Op::AddInt, Local(0), Int(10)));
    let positive = bin(Op::MulInt, Local(1), Int(2));
    let fallback = bin(Op::SubInt, Local(1), Int(1));
    let arms = BTreeMap::from([
        (
            0,
            Arm {
                body: vec![],
                exit: Exit::Branch(cond.clone(), 3, 1),
            },
        ),
        (
            1,
            Arm {
                body: vec![],
                exit: Exit::Return(fallback.clone()),
            },
        ),
        (
            2,
            Arm {
                body: vec![acc.clone()],
                exit: Exit::Next(0),
            },
        ),
        (
            3,
            Arm {
                body: vec![],
                exit: Exit::Return(positive.clone()),
            },
        ),
        (
            99,
            Arm {
                body: vec![Stmt::Eval(call(Expr::External("garbage"), vec![]))],
                exit: Exit::Next(1),
            },
        ),
    ]);
    let names = ["x", "acc", "_st"];
    (
        ast(
            &names,
            vec![Stmt::Dispatch {
                state: 2,
                entry: 2,
                arms,
            }],
        ),
        ast(
            &names,
            vec![
                acc,
                Stmt::If(
                    cond,
                    vec![Stmt::Return(positive)],
                    vec![Stmt::Return(fallback)],
                ),
            ],
        ),
    )
}

fn cases() -> [(&'static str, Ast, Ast); 4] {
    let (fold, folded) = fold_case();
    let (names, renamed) = names_case();
    let (table, inlined) = table_case();
    let (state, structured) = state_case();
    [
        ("fold and DCE", fold, folded),
        ("rename bindings", names, renamed),
        ("inline strings", table, inlined),
        ("unflatten switch", state, structured),
    ]
}

pub(super) fn demo() {
    for (case, mut input, expected) in cases() {
        println!("\n=== {case} ===\nInput: {input:?}");
        let stats = run_passes(&mut input);
        assert_eq!(input, expected);
        println!("Output: {input:?}\nChanges: {stats:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::super::passes::Bailout;
    use super::*;

    #[test]
    fn golden_and_idempotency() {
        for (name, mut input, expected) in cases() {
            assert!(run_passes(&mut input).changed, "{name}");
            assert_eq!(input, expected, "{name}");
            assert!(!run_passes(&mut input).changed, "{name}");
            assert_eq!(input, expected, "{name}");
        }
    }

    #[test]
    fn keeps_short_circuit_side_effects_once_in_order() {
        let check = call(Expr::External("checkAndMutate"), vec![]);
        let assignment = Expr::Assign(0, Box::new(Expr::Bool(true)));
        let mut input = ast(
            &["flag"],
            vec![
                Stmt::If(
                    bin(Op::And, check.clone(), Expr::Bool(false)),
                    vec![Stmt::Return(Expr::Int(1))],
                    vec![],
                ),
                Stmt::If(
                    bin(Op::Or, assignment.clone(), Expr::Bool(true)),
                    vec![Stmt::Return(Expr::Int(2))],
                    vec![],
                ),
                Stmt::Return(Expr::Int(0)),
            ],
        );
        run_passes(&mut input);
        assert_eq!(
            input.body,
            vec![
                Stmt::Eval(check),
                Stmt::Eval(assignment),
                Stmt::Return(Expr::Int(2))
            ]
        );
    }

    #[test]
    fn reserves_visible_names_and_keeps_dynamic_keys() {
        let (mut input, expected) = names_case();
        run_passes(&mut input);
        assert_eq!(input, expected);
        assert_eq!(input.names[1], "_loc_1");
        assert_eq!(
            input.body[2],
            Stmt::Eval(index(Expr::Local(4), string("§-raw§")))
        );
    }

    #[test]
    fn refuses_written_escaped_or_out_of_bounds_table() {
        use Expr::{Int, Local};
        for unsafe_use in [
            Stmt::WriteIndex(Local(0), Int(0), string("other")),
            Stmt::Eval(call(index(Local(0), string("push")), vec![string("x")])),
            Stmt::Eval(call(Expr::External("unknown"), vec![Local(0)])),
            Stmt::Eval(index(Local(0), Int(9))),
        ] {
            let table = Stmt::Let(0, Expr::Array(vec![string("length")]));
            let output = Stmt::Return(index(Local(1), index(Local(0), Int(0))));
            let mut input = ast(
                &["_str", "s"],
                vec![table.clone(), unsafe_use, output.clone()],
            );
            let stats = run_passes(&mut input);
            assert_eq!(stats.inlined_reads, 0);
            assert_eq!(stats.removed_tables, 0);
            assert_eq!(input.body.first(), Some(&table));
            assert_eq!(input.body.last(), Some(&output));
        }
    }

    #[test]
    fn preserves_operand_values_in_logical_return() {
        for (op, lhs, rhs) in [(Op::And, 0, false), (Op::Or, 7, true)] {
            let mut input = ast(
                &[],
                vec![Stmt::Return(bin(op, Expr::Int(lhs), Expr::Bool(rhs)))],
            );
            let original = input.clone();
            assert!(!run_passes(&mut input).changed);
            assert_eq!(input, original);
        }
    }

    #[test]
    fn refuses_a_table_rebound_inside_a_branch() {
        let mut input = ast(
            &["table", "flag"],
            vec![
                Stmt::Let(0, Expr::Array(vec![string("old")])),
                Stmt::If(
                    Expr::Local(1),
                    vec![Stmt::Let(0, Expr::Array(vec![string("new")]))],
                    vec![],
                ),
                Stmt::Return(index(Expr::Local(0), Expr::Int(0))),
            ],
        );
        let original = input.clone();
        assert!(!run_passes(&mut input).changed);
        assert_eq!(input, original);
    }

    #[test]
    fn leaves_illegal_member_names_in_brackets() {
        for name in ["a-b", "123", "class"] {
            let mut input = ast(
                &["obj"],
                vec![Stmt::Return(index(Expr::Local(0), string(name)))],
            );
            let original = input.clone();
            assert!(!run_passes(&mut input).changed);
            assert_eq!(input, original);
        }
    }

    #[test]
    fn folding_unlocks_dispatcher_with_unreachable_dynamic_edge() {
        let (mut input, _) = state_case();
        let Stmt::Dispatch { arms, .. } = &mut input.body[0] else {
            unreachable!()
        };
        arms.get_mut(&0).unwrap().exit =
            Exit::Branch(bin(Op::Eq, Expr::Int(2), Expr::Int(2)), 3, 1);
        arms.get_mut(&1).unwrap().exit = Exit::Dynamic(Expr::External("getNextState"));
        let stats = run_passes(&mut input);
        assert_eq!(stats.dispatchers, 1);
        assert_eq!(stats.unreachable_states, 2);
        assert!(stats.bailouts.is_empty());
        assert!(matches!(
            input.body.as_slice(),
            [Stmt::Let(..), Stmt::Return(_)]
        ));
        assert!(!run_passes(&mut input).changed);
    }

    #[test]
    fn bails_on_dynamic_transfers_cycles_and_external_state_uses() {
        for (new_exit, reason) in [
            (
                Exit::Dynamic(call(Expr::External("getNextState"), vec![Expr::Local(0)])),
                Bailout::Dynamic,
            ),
            (Exit::Next(2), Bailout::RevisitedState),
            (Exit::Next(18), Bailout::MissingTarget),
        ] {
            let (mut input, _) = state_case();
            let Stmt::Dispatch { arms, .. } = &mut input.body[0] else {
                unreachable!()
            };
            arms.get_mut(&0).unwrap().exit = new_exit;
            let original = input.clone();
            assert!(run_passes(&mut input).bailouts.contains(&reason));
            assert_eq!(input, original);
        }
        let (mut input, _) = state_case();
        input.body.insert(0, Stmt::Eval(Expr::Local(2)));
        let original = input.clone();
        assert!(run_passes(&mut input).bailouts.contains(&Bailout::StateUse));
        assert_eq!(input, original);
    }
}
