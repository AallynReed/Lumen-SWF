//! AS2 AST hook: inspection without printing, and byte-identical opt-in continuation.

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use lumen::abc::decomp::item::{self, It, K, List};
use lumen::action::asm::parse_pcode;
use lumen::action::decomp::uninit::Uninitialized;
use lumen::action::decomp::{actions_to_source, actions_to_source_with, actions_to_source_with_ast};
use lumen::action::{read_action_list, tag_actions, ActionList};
use lumen::tags::{code, Tag};
use lumen::types::Rect;
use lumen::{Compression, SaveOptions, Swf};

const VERSION: u8 = 10;

/// A script whose outer loop needs its `loop0:` label because a `break` inside the inner loop
/// targets the outer one.
const NESTED_LOOP_PCODE: &str = "ConstantPool \"x\"\nPush 0\nTrace\n\
loc0: Push true\nNot\nIf locExit\n\
loc1: Push true\nNot\nIf locInnerExit\n\
Push 7\nIf locAfter\nJump loc1\n\
locInnerExit: Jump loc0\n\
locExit:\n\
locAfter: Push 1\nTrace\n";

fn list() -> ActionList {
    parse_pcode(NESTED_LOOP_PCODE, VERSION).unwrap()
}

/// The nested-loop script as a minimal uncompressed SWF with one `DoAction` tag, parsed back
/// through the real container path.
fn swf_list() -> ActionList {
    let bytes = list().to_bytes();
    let swf = Swf::new(10, Rect { x_min: 0, x_max: 0, y_min: 0, y_max: 0 }, 24.0, 1, vec![Tag::new(code::DO_ACTION, bytes), Tag::new(code::SHOW_FRAME, vec![]), Tag::new(code::END, vec![])]);
    let data = swf.save(&SaveOptions { compression: Compression::None, encrypt: false }).unwrap();
    let swf = Swf::parse(&data).expect("minimal FWS parses");
    let tag = swf.timeline.tags.iter().find(|t| t.code == code::DO_ACTION).expect("the movie has a DoAction tag");
    let body = tag_actions(tag.code, &tag.body).expect("DoAction body is an action record");
    read_action_list(body, 0, body.len(), swf.header.version)
}

/// Loop ids with their `label_used`, and break/continue ids with `label_required`, as the
/// printer left them.
#[derive(Debug, Default, PartialEq, Eq)]
struct Labels {
    loops: Vec<(i64, bool)>,
    jumps: Vec<(bool, i64, bool)>,
}

fn labels(items: &[It]) -> Labels {
    let mut out = Labels::default();
    let mut seen = HashSet::new();
    for it in items {
        walk(it, &mut out, &mut seen);
    }
    out
}

fn walk(it: &It, out: &mut Labels, seen: &mut HashSet<usize>) {
    if !seen.insert(Rc::as_ptr(it) as usize) {
        return;
    }
    match &it.borrow().k {
        K::While { loop_id, label_used, .. }
        | K::DoWhile { loop_id, label_used, .. }
        | K::For { loop_id, label_used, .. }
        | K::Switch { loop_id, label_used, .. }
        | K::ForIn { loop_id, label_used, .. }
        | K::ForEachIn { loop_id, label_used, .. }
        | K::AForIn { loop_id, label_used, .. } => out.loops.push((*loop_id, *label_used)),
        K::Break { loop_id, label_required, .. } => out.jumps.push((true, *loop_id, *label_required)),
        K::Continue { loop_id, label_required } => out.jumps.push((false, *loop_id, *label_required)),
        _ => {}
    }
    for sub in item::subs(it) {
        for x in sub.borrow().iter() {
            walk(x, out, seen);
        }
    }
}

#[test]
fn hook_sees_finalized_labels_and_skips_source() {
    let list = list();
    let uninit = Uninitialized::default();
    let res = actions_to_source_with_ast(&list, false, None, "", &uninit, &|_: &List| {}, |items| {
        let l = labels(items);
        ControlFlow::Break(l)
    });
    assert_eq!(res.source, None, "inspection only must not build a source");
    assert_eq!(res.ast, Some(Labels { loops: vec![(0, true), (1, false)], jumps: vec![(true, 0, true)] }));
    let baseline = actions_to_source(&list, false, None, "", &uninit).replace("\r\n", "\n");
    assert!(baseline.contains("loop0:\nwhile(true)") && baseline.contains("break loop0;"), "{baseline}");
}

#[test]
fn hook_skips_source_even_with_a_header() {
    let list = list();
    let uninit = Uninitialized::default();
    let res = actions_to_source_with_ast(&list, false, Some("onRelease"), "", &uninit, &|_: &List| {}, |items| ControlFlow::Break(labels(items).jumps));
    assert_eq!(res.source, None);
    assert_eq!(res.ast, Some(vec![(true, 0, true)]));
}

#[test]
fn hook_continue_is_byte_identical() {
    let list = list();
    let uninit = Uninitialized::default();
    for header in [None, Some("onRelease")] {
        let baseline = actions_to_source(&list, false, header, "", &uninit);
        let res = actions_to_source_with_ast(&list, false, header, "", &uninit, &|_: &List| {}, |_| ControlFlow::Continue(())).source;
        assert_eq!(res.as_deref(), Some(baseline.as_str()), "header {header:?}");
        assert!(baseline.contains("loop0:"), "header {header:?}: {baseline}");
    }
}

#[test]
fn legacy_tree_operation_still_runs() {
    let list = list();
    let uninit = Uninitialized::default();
    let calls = AtomicUsize::new(0);
    let op = |l: &List| {
        calls.fetch_add(1, Ordering::SeqCst);
        assert!(!l.borrow().is_empty());
    };
    let plain = actions_to_source_with(&list, false, None, "", &uninit, &op);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let inspected = actions_to_source_with_ast(&list, false, None, "", &uninit, &op, |_| ControlFlow::Break(())).source;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(inspected, None);
    assert_eq!(plain, actions_to_source(&list, false, None, "", &uninit));
}

#[test]
fn hook_panic_keeps_the_error_comment_contract() {
    let list = list();
    let uninit = Uninitialized::default();
    for header in [None, Some("onRelease")] {
        let res = actions_to_source_with_ast(&list, false, header, "", &uninit, &|_: &List| {}, |_| -> ControlFlow<(), ()> { panic!("hook failure") });
        let s = res.source.expect("panicking hook keeps the legacy exception source");
        assert!(s.contains("throw new flash.errors.IllegalOperationError(\"Not decompiled due to error\");"), "{s}");
        assert!(s.contains("Error type: Exception"), "{s}");
        if let Some(h) = header {
            // The hook fails before the real print, so the header was already written from the
            // old code's point of view and must still wrap the comment.
            assert!(s.starts_with(&format!("{h}{{")), "{s}");
            assert!(s.ends_with("}\r\n"), "{s}");
        }
        assert_eq!(res.ast, None);
    }
}

#[test]
fn hook_borrows_local_state() {
    let list = list();
    let uninit = Uninitialized::default();
    let mut seen = 0usize;
    let mut returned = false;
    {
        let res = actions_to_source_with_ast(&list, false, None, "", &uninit, &|_: &List| {}, |items| {
            seen = items.len();
            returned = true;
            ControlFlow::Continue(())
        });
        assert!(res.source.is_some());
    }
    assert!(returned);
    assert!(seen > 0, "the hook ran on a borrowed local counter");
}

#[test]
fn parsed_swf_hook_sees_finalized_labels() {
    let list = swf_list();
    let uninit = Uninitialized::default();
    let res = actions_to_source_with_ast(&list, false, None, "", &uninit, &|_: &List| {}, |items| ControlFlow::Break(labels(items)));
    assert_eq!(res.source, None);
    assert_eq!(res.ast, Some(Labels { loops: vec![(0, true), (1, false)], jumps: vec![(true, 0, true)] }));

    let baseline = actions_to_source(&list, false, None, "", &uninit).replace("\r\n", "\n");
    assert!(baseline.contains("loop0:\nwhile(true)") && baseline.contains("break loop0;"), "{baseline}");
    let continued = actions_to_source_with_ast(&list, false, None, "", &uninit, &|_: &List| {}, |_| ControlFlow::Continue(())).source;
    assert_eq!(continued.as_deref(), Some(actions_to_source(&list, false, None, "", &uninit).as_str()));
}
