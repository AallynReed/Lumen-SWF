//! Text writers for decompiled code, without highlighting.

use std::cell::RefCell;

use super::inspection::ConversionCounts;
use super::item::It;
use super::method::{ClosureRecord, Converted};

const NEW_LINE: &str = "\r\n";
const INDENT: &str = "   ";
const MAX_LINE: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopType {
    Loop,
    Switch,
}

#[derive(Debug, Clone, Copy)]
pub struct LoopWithType {
    pub id: i64,
    pub ty: LoopType,
    pub used: bool,
}

/// A text writer. In "nul" mode it only measures and tracks loop labels, like `NulWriter`.
pub struct Writer {
    nul: bool,
    /// Count line lengths as the file export does: each append once, indentation not at all.
    stream: bool,
    sb: String,
    new_line: bool,
    indent: i32,
    line_length: usize,
    length: usize,
    loops: Vec<LoopWithType>,
    string_added: bool,
    added_stack: Vec<bool>,
    /// Set on the null writer of an inspection pass; closures are then reported to `CLOSURES`.
    inspect: bool,
}

impl Writer {
    pub fn new() -> Writer {
        Writer { nul: false, stream: false, sb: String::new(), new_line: true, indent: 0, line_length: 0, length: 0, loops: Vec::new(), string_added: false, added_stack: Vec::new(), inspect: false }
    }

    pub fn nul() -> Writer {
        Writer { nul: true, ..Writer::new() }
    }

    /// Turns closure reporting on. Only the opt-in pack path turns it on, on the null writer that
    /// takes a root's conversion print; the collector then lives on this thread until the pass
    /// drains it.
    pub(crate) fn set_inspect(&mut self, on: bool) {
        self.inspect = on;
    }

    /// Whether this writer belongs to an opt-in inspection pass. Default writers are never
    /// inspected, so their print path skips closure bookkeeping and never touches `CLOSURES`.
    pub(crate) fn is_inspect(&self) -> bool {
        self.inspect
    }

    /// Opens the closure occurrence of the `NewFunction` item being printed, on an inspecting
    /// writer. The ID is allocated before the closure's body prints, so its children carry it as
    /// their parent. The evidence pass marks the occurrence open, so events and print panics
    /// fired within its body print attribute to it.
    pub(crate) fn closure_scope(&mut self, root: usize, method: usize) -> Option<ClosureScope> {
        if !self.inspect {
            return None;
        }
        let root_occurrence = super::inspection::root_in_flight();
        let scope = CLOSURES.with(|c| c.borrow_mut().begin(root, root_occurrence, method));
        super::inspection::open_closure_occurrence(scope.id, method);
        Some(scope)
    }

    /// Attaches the `K::NewFunction` item whose printing opened the current scope, so the record
    /// carries the site that triggered the conversion. Only meaningful on an inspecting writer.
    pub(crate) fn set_closure_node(&mut self, node: It) {
        if !self.inspect {
            return;
        }
        CLOSURES.with(|c| {
            let mut c = c.borrow_mut();
            if let Some(top) = c.stack.last_mut() {
                top.node = Some(node);
            }
        });
    }

    /// Closes `scope`, recording the conversion under it after its nested closures.
    pub(crate) fn close_closure(&mut self, mut scope: ClosureScope, method: usize, result: Result<Converted, String>) {
        CLOSURES.with(|c| {
            let mut c = c.borrow_mut();
            let node = if c.stack.last().map(|s| s.id) == Some(scope.id) {
                c.stack.pop().and_then(|s| s.node)
            } else {
                None
            };
            c.records.push(ClosureRecord { id: scope.id, parent: scope.parent, root: scope.root, root_occurrence: scope.root_occurrence, method, node, result, events: Vec::new(), print_panics: Vec::new() });
        });
        super::inspection::close_closure_occurrence(scope.id);
        scope.open = false;
    }

    /// Counts a `NewFunction` occurrence that printed a recursive `§§method(N)` reference
    /// instead of converting. Not a conversion count.
    pub(crate) fn note_recursive_reference(&self) {
        if self.inspect {
            CLOSURES.with(|c| c.borrow_mut().counts.recursive_references += 1);
        }
    }

    /// Counts a `NewFunction` occurrence whose method has no body and printed an empty block.
    /// Not a conversion count.
    pub(crate) fn note_no_body(&self) {
        if self.inspect {
            CLOSURES.with(|c| c.borrow_mut().counts.no_body += 1);
        }
    }

    /// Counts a closure conversion actually entered. Called at the conversion's entry, so a
    /// failed conversion still counts.
    pub(crate) fn note_closure_conversion(&self) {
        if self.inspect {
            CLOSURES.with(|c| c.borrow_mut().counts.closures += 1);
        }
    }

    pub fn stream() -> Writer {
        Writer { stream: true, ..Writer::new() }
    }

    pub fn is_nul(&self) -> bool {
        self.nul
    }

    pub fn finish(self) -> String {
        self.sb
    }

    fn put(&mut self, s: &str) {
        if self.new_line {
            self.new_line = false;
            for _ in 0..self.indent.max(0) {
                if !self.stream {
                    self.line_length += INDENT.len();
                }
                self.sb.push_str(INDENT);
            }
        }
        self.sb.push_str(s);
    }

    pub fn append(&mut self, s: &str) -> &mut Self {
        if self.nul {
            self.string_added = true;
            self.length += s.encode_utf16().count();
            self.line_length += s.encode_utf16().count();
            return self;
        }
        self.line_length += if self.stream { 1 } else { 2 } * s.encode_utf16().count();
        self.put(s);
        self
    }

    pub fn append_int(&mut self, v: i64) -> &mut Self {
        self.append(&v.to_string())
    }

    pub fn append_no_hilight(&mut self, s: &str) -> &mut Self {
        if self.nul {
            self.string_added = true;
            self.length += s.encode_utf16().count();
            self.line_length += s.encode_utf16().count();
            return self;
        }
        self.line_length += s.encode_utf16().count();
        self.put(s);
        self
    }

    /// `hilightSpecial`: plain text without the highlight data.
    pub fn special(&mut self, s: &str) -> &mut Self {
        self.append_no_hilight(s)
    }

    pub fn indent(&mut self) -> &mut Self {
        if !self.nul {
            self.indent += 1;
        }
        self
    }

    pub fn unindent(&mut self) -> &mut Self {
        if !self.nul {
            self.indent -= 1;
        }
        self
    }

    pub fn new_line(&mut self) -> &mut Self {
        self.line_length = 0;
        if self.nul {
            return self;
        }
        self.put(NEW_LINE);
        self.new_line = true;
        self
    }

    pub fn len(&self) -> usize {
        if self.nul { self.length } else { self.sb.len() }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn start_block(&mut self) -> &mut Self {
        self.new_line();
        self.append("{").new_line().indent()
    }

    pub fn start_block_no_new_line(&mut self) -> &mut Self {
        self.new_line();
        self.append("{")
    }

    pub fn end_block(&mut self) -> &mut Self {
        self.unindent().append("}")
    }

    pub fn space(&mut self) -> &mut Self {
        self.append(" ")
    }

    /// Takes back the spaces written after the last token on this line.
    pub fn trim_space(&mut self) -> &mut Self {
        if self.nul || self.new_line {
            return self;
        }
        let t = self.sb.trim_end_matches(' ').len();
        if t > 0 && !self.sb[..t].ends_with('\n') {
            self.line_length = self.line_length.saturating_sub(self.sb.len() - t);
            self.sb.truncate(t);
        }
        self
    }

    pub fn allow_wrap_here(&mut self) -> &mut Self {
        if self.line_length > MAX_LINE {
            self.new_line();
        }
        self
    }

    /// Spacing before call parentheses is off in the default formatting.
    pub fn space_before_call_parenthesis(&mut self, _args: usize) -> &mut Self {
        self
    }

    pub fn start_loop(&mut self, id: i64, ty: LoopType) {
        if self.nul {
            self.loops.push(LoopWithType { id, ty, used: false });
        }
    }

    pub fn end_loop(&mut self, id: i64) -> Option<LoopWithType> {
        if !self.nul {
            return None;
        }
        let l = self.loops.pop().expect("loop stack");
        assert_eq!(l.id, id, "LoopId mismatch");
        Some(l)
    }

    pub fn current_loop(&self) -> i64 {
        self.loops.last().map_or(-1, |l| l.id)
    }

    pub fn non_switch_loop(&self) -> i64 {
        match self.loops.iter().rev().find(|l| l.ty != LoopType::Switch) {
            Some(l) => l.id,
            None => -1,
        }
    }

    pub fn set_loop_used(&mut self, id: i64) {
        if let Some(l) = self.loops.iter_mut().rev().find(|l| l.id == id) {
            l.used = true;
        }
    }

    pub fn mark(&mut self) {
        self.added_stack.push(self.string_added);
        self.string_added = false;
    }

    pub fn get_mark(&mut self) -> bool {
        let r = self.string_added;
        self.string_added = self.added_stack.pop().unwrap_or(false) || r;
        r
    }
}

impl Default for Writer {
    fn default() -> Self {
        Writer::new()
    }
}

thread_local! {
    /// Closures converted while printing on this thread; touched only during an inspection pass.
    static CLOSURES: RefCell<ClosureState> = const { RefCell::new(ClosureState::new()) };
}

/// An open closure occurrence: allocated before its body prints so children can name it, under
/// the root method whose converted tree is being printed. `records_len` is the log's length at
/// entry, so a scope that fails mid-print can roll its completed descendants back with it.
/// `node` is the `K::NewFunction` item whose printing opened the scope, set by
/// [`Writer::set_closure_node`] right after `begin`.
pub(crate) struct ClosureScope {
    id: usize,
    parent: Option<usize>,
    root: usize,
    /// Occurrence ID of the root conversion instance this print runs under, from
    /// [`root_in_flight`](super::inspection::root_in_flight) at scope open; `None` outside any
    /// root conversion's dry print, never a guessed linkage.
    root_occurrence: Option<usize>,
    /// The `NewFunction` method of the occurrence this scope opens; the evidence pass keys its
    /// per-occurrence events on it.
    method: usize,
    open: bool,
    records_len: usize,
}

impl Drop for ClosureScope {
    fn drop(&mut self) {
        if self.open {
            CLOSURES.with(|c| {
                let mut c = c.borrow_mut();
                if c.stack.last().map(|s| s.id) == Some(self.id) {
                    c.stack.pop();
                }
                // The scope never closed, so its record will never exist; every record pushed
                // while it was open belongs to its subtree and would name a missing parent.
                // Rolling back to the entry length keeps every parent resolvable; the root's
                // `Err` marks the body incomplete.
                c.records.truncate(self.records_len);
            });
            // The occurrence print is over either way: the evidence pass must return to the
            // parent occurrence, so a panicking print does not leave its mark open.
            super::inspection::close_closure_occurrence(self.id);
            self.open = false;
        }
    }
}

/// The per-thread collector: occurrence counter, open occurrence stack, finished records and
/// conversion counts.
struct ClosureState {
    next: usize,
    stack: Vec<OpenScope>,
    records: Vec<ClosureRecord>,
    counts: ConversionCounts,
}

/// One entry of the open-occurrence stack, with the `NewFunction` node that opened it.
struct OpenScope {
    id: usize,
    node: Option<It>,
}

impl Default for ClosureState {
    fn default() -> ClosureState {
        ClosureState::new()
    }
}

impl ClosureState {
    const fn new() -> ClosureState {
        ClosureState { next: 0, stack: Vec::new(), records: Vec::new(), counts: ConversionCounts::EMPTY }
    }

    fn begin(&mut self, root: usize, root_occurrence: Option<usize>, method: usize) -> ClosureScope {
        let id = self.next;
        self.next += 1;
        let parent = self.stack.last().map(|s| s.id);
        self.stack.push(OpenScope { id, node: None });
        ClosureScope { id, parent, root, root_occurrence, method, open: true, records_len: self.records.len() }
    }
}

/// Collects the closures printed while it is alive, and restores the previous collector's state
/// when dropped, including on unwind.
pub(crate) struct ClosureCollector {
    prev: Option<ClosureState>,
}

impl ClosureCollector {
    /// Starts collecting, keeping any outer collector's state aside.
    pub(crate) fn start() -> ClosureCollector {
        ClosureCollector { prev: Some(CLOSURES.with(|s| std::mem::take(&mut *s.borrow_mut()))) }
    }

    /// The conversion counts collected so far, without ending the collection.
    pub(crate) fn counts(&self) -> ConversionCounts {
        CLOSURES.with(|s| s.borrow().counts)
    }

    /// The closures collected, restoring the previous collector's state.
    pub(crate) fn drain(mut self) -> Vec<ClosureRecord> {
        let cur = CLOSURES.with(|s| std::mem::take(&mut *s.borrow_mut()));
        if let Some(prev) = self.prev.take() {
            CLOSURES.with(|s| *s.borrow_mut() = prev);
        }
        cur.records
    }
}

impl Drop for ClosureCollector {
    fn drop(&mut self) {
        if let Some(prev) = self.prev.take() {
            CLOSURES.with(|s| *s.borrow_mut() = prev);
        }
    }
}

#[cfg(test)]
mod scope_tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    use super::*;
    use crate::abc::decomp::method::Converted;

    fn empty_conversion() -> Result<Converted, String> {
        Ok(Converted { items: Rc::new(RefCell::new(Vec::new())), local_reg_names: HashMap::new() })
    }

    /// A parent scope that never closed, as when its body print panics, rolls its completed
    /// descendants back with it: no record names a parent that was never pushed, and records
    /// finished before the failed scope opened survive.
    #[test]
    fn unclosed_scope_rolls_back_its_completed_descendants() {
        let collector = ClosureCollector::start();
        let mut w = Writer::nul();
        w.set_inspect(true);

        // Completed before the failing scope opened; occurrence id 0.
        let sibling = w.closure_scope(0, 0).expect("an inspecting writer opens a scope");
        w.close_closure(sibling, 1, empty_conversion());

        // The failing parent (id 1) opens, its child (id 2) completes under it, then the
        // parent's body print panics and the scope unwinds without `close_closure`.
        let parent = w.closure_scope(0, 0).expect("an inspecting writer opens a scope");
        let child = w.closure_scope(0, 0).expect("an inspecting writer opens a scope");
        w.close_closure(child, 2, empty_conversion());
        drop(parent);

        let records = collector.drain();
        assert_eq!(records.len(), 1, "the failed subtree is rolled back, the earlier sibling stays");
        assert_eq!(records[0].method, 1);
        assert_eq!(records[0].parent, None);
    }

    /// After a rolled-back scope the collector stays usable: the failed occurrence left no open
    /// scope on the stack, so a later closure is a root with a fresh parent chain.
    #[test]
    fn collector_stays_usable_after_rollback() {
        let collector = ClosureCollector::start();
        let mut w = Writer::nul();
        w.set_inspect(true);

        let parent = w.closure_scope(0, 0).expect("an inspecting writer opens a scope");
        let child = w.closure_scope(0, 0).expect("an inspecting writer opens a scope");
        w.close_closure(child, 2, empty_conversion());
        drop(parent);

        let later = w.closure_scope(0, 0).expect("an inspecting writer opens a scope");
        w.close_closure(later, 3, empty_conversion());
        let records = collector.drain();
        assert_eq!(records.len(), 1, "only the closure after the rollback");
        assert_eq!(records[0].method, 3);
        assert_eq!(records[0].parent, None, "the failed occurrence left no open scope behind");
    }
}
