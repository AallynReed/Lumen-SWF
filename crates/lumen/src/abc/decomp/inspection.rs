//! Shared evidence types for the opt-in AS3 AST inspection passes.
//!
//! The evidence describes what the opt-in passes observed: every root conversion with the owner
//! it converted for, every closure conversion entered at print time, the recoveries and failures
//! that fell back, and how many conversions were actually entered. Methods appear only as
//! references (`usize`); identity lives with the ABC, not with the evidence.
//!
//! Two contracts the driver must keep in mind:
//!
//! - Counts are taken at the entry of each observed conversion call. A `NewFunction` occurrence
//!   that resolved to a recursive reference or printed an empty block for a body-less method did
//!   not convert and is counted separately, never as a conversion. Anything the pass did not
//!   observe — notably the final rendering pass of `pack_source_with_ast`, which converts every
//!   closure once more to print it — is outside the counts and is the driver's residual to
//!   annotate; method-tree counts and closure-occurrence counts are not conversion counts.
//! - `absence_trustworthy` rides the evidence snapshot (`PackAst::absence_trustworthy`): the
//!   driver decides whether "this pack shows no converted body for a method" may be read as "the
//!   method was not visited", and propagates that decision through its coverage. Old entries pass
//!   `false`, so absence stays [`Coverage::Unresolved`] there.
//!
//! What the evidence means for a driver's diagnostics:
//!
//! - No AST: [`BodyState::Failed`] / [`ClosureState::Failed`] (the conversion errored — timeout,
//!   translation error), [`BodyState::InFlight`], and [`BodyState::CfgFallbackEmpty`] (the "body"
//!   is an empty list). [`Coverage::NoBody`] and [`Coverage::OutOfRange`] are not conversions at
//!   all; [`Coverage::NotVisited`] only with a trustworthy absence decision.
//! - Degraded AST: [`BodyState::DecoderRecovered`] — the body was built from raw code after the
//!   decoder gave up; the AST exists but may not reflect the real program.
//! - [`PackAst::print_panics`](super::script::PackAst::print_panics) records bodies that
//!   converted successfully and whose rendering panic produced an error comment.
//! - [`PackAst::events`](super::script::PackAst::events) lists recovery and fallback events
//!   in order. Each root also carries its own conversion events in `BodyInstance.events`.

use super::method::Converted;

/// Exact position of a trait inside its owner's trait vector.
///
/// Every field is checked against the ABC before the record is made; when the trait's position
/// cannot be proven (`Partial`), no [`TraitOwner`] is built.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TraitOwner {
    /// Script whose pack the definition came from.
    pub script: usize,
    /// Class index, or -1 for a script trait.
    pub class: i32,
    /// Index in the owner's trait vector (`scripts[script].traits`, `classes[class].traits` or
    /// `instances[class].traits`).
    pub ordinal: usize,
    /// The trait is a class static member.
    pub is_static: bool,
}

/// What a converted root body belongs to, per the decompiler's own traversal.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Owner {
    /// The script initializer of `script`.
    Script { script: usize },
    /// A class initializer (cinit).
    ClassInit { script: usize, class: usize },
    /// An instance initializer (iinit).
    InstanceInit { script: usize, class: usize },
    /// A named trait at an exact position.
    Trait(TraitOwner),
    /// The conversion's owning definition is only known by its script/class scope; the trait
    /// position had no valid evidence, so none is claimed. This is the defensive fallback
    /// conversion `print_body` can run for a body the conversion pass skipped.
    Partial { script: usize, class: i32, method: usize },
}

/// One root conversion instance: a conversion entered once, for one owner.
///
/// A method reachable under several owners converts once per owner; each is a separate instance
/// here, with its own outcome and its own recovery events. The method-keyed views
/// (`PackAst::method`, and the rendering itself) keep only the last conversion — see
/// `PackAst::is_ambiguous`.
#[derive(Clone)]
pub struct BodyInstance {
    /// Occurrence ID of this conversion instance: unique within a pass, the entry order of the
    /// conversion. Closure records name the root instance they printed under by this id, so a
    /// method converted under several owners has its per-owner truth resolvable from
    /// [`PackAst::bodies`](super::script::PackAst::bodies) by id, not by method identity.
    pub id: usize,
    pub owner: Owner,
    /// Method that was converted, as a reference.
    pub method: usize,
    /// The conversion's outcome. `None` only if the pass unwound between the entry count and the
    /// conversion, which fails the whole inspection anyway.
    pub result: Option<Result<Converted, String>>,
    /// Recoveries and fallbacks within this conversion itself, in order — outside any closure
    /// occurrence's print, whose events belong to that closure's record. The complete log
    /// (`PackAst::events`) carries everything.
    pub events: Vec<PassEvent>,
}

impl BodyInstance {
    /// The converted body, when the conversion succeeded.
    pub fn ok(&self) -> Option<&Converted> {
        self.result.as_ref().and_then(|r| r.as_ref().ok())
    }

    /// The typed final state of this instance's conversion, from `result` and this instance's
    /// own `events` alone: `Ok`, `CfgFallbackEmpty`, `DecoderRecovered`, `Failed` or
    /// `InFlight`. It never returns `PrintPanic` — a root print panic lives in the pass's
    /// root print-panic log, which this method does not read; classify it through
    /// `PackAst::body_states`, which combines the two.
    pub fn state(&self) -> BodyState {
        match &self.result {
            None => BodyState::InFlight,
            Some(Err(e)) => BodyState::Failed { timeout: super::method::is_timeout_error(e) },
            Some(Ok(_)) => {
                if self.events.iter().any(|e| matches!(e, PassEvent::CfgFallbackEmpty { .. })) {
                    BodyState::CfgFallbackEmpty
                } else if self.events.iter().any(|e| matches!(e, PassEvent::DecoderRecovery { .. } | PassEvent::DamagedBytecode { .. })) {
                    BodyState::DecoderRecovered
                } else {
                    BodyState::Ok
                }
            }
        }
    }

    /// Whether the root's own print panicked, given the recorded root occurrence IDs.
    pub fn print_panicked(&self, root_occurrences: &[usize]) -> bool {
        self.result.as_ref().is_some_and(|r| r.is_ok()) && root_occurrences.contains(&self.id)
    }
}

/// The typed final state of one root conversion instance.
///
/// `Ok` means a complete AST. `CfgFallbackEmpty` means the CFG passes gave up and the "body" is
/// an empty list — no usable AST. `DecoderRecovered` means the AST was built from raw code after
/// the decoder gave up — a degraded AST. `Failed` means no AST at all. `InFlight` only appears
/// when the pass unwound, which fails the inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyState {
    Ok,
    CfgFallbackEmpty,
    DecoderRecovered,
    /// The conversion succeeded, but the root's own print panicked and an error comment replaced
    /// the printed body. Events outrank it: a body that also degraded is reported degraded.
    PrintPanic,
    Failed {
        /// The failure was the per-method timeout trip.
        timeout: bool,
    },
    InFlight,
}

/// The typed final state of one closure occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosureState {
    /// Converted and printed without degradation; the closure's AST is the record's `result`.
    Ok,
    /// The CFG fallback left the converted closure an empty list — no usable AST.
    CfgFallbackEmpty,
    /// The closure's AST was built from raw code after decoder recovery — degraded.
    DecoderRecovered,
    /// Converted, but the rendering of this occurrence (its own body or a nested print) panicked
    /// and an error comment replaced part of the printed text; the AST still exists.
    PrintPanic,
    /// Not converted; no AST for this occurrence.
    Failed {
        /// The failure was the per-method timeout trip.
        timeout: bool,
    },
}

/// A structured finding the evidence supports on its own; the driver turns these into its
/// diagnostics with its own ids and positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticKind {
    /// A conversion failed (timeout, error or in-flight unwind): no AST for that instance.
    ConversionFailed { timeout: bool },
    /// The CFG fallback left an empty body: no usable AST.
    CfgFallbackEmpty,
    /// The AST was built from raw code after decoder recovery: degraded.
    DecoderRecovered,
    /// Rendering panicked and an error comment replaced the body in the printed text.
    PrintPanic,
    /// One method converted under several distinct owners in this pack; the method-keyed view
    /// keeps only the last conversion, so per-owner truth must come from `bodies()`.
    AmbiguousOwnership,
}

/// One structured finding, bound to the method it concerns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InspectionDiagnostic {
    pub kind: DiagnosticKind,
    pub method: usize,
}

impl std::fmt::Debug for BodyInstance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let outcome = match &self.result {
            Some(Ok(_)) => "ok",
            Some(Err(e)) if super::method::is_timeout_error(e) => "timeout",
            Some(Err(_)) => "failed",
            None => "in-flight",
        };
        f.debug_struct("BodyInstance").field("owner", &self.owner).field("method", &self.method).field("result", &outcome).finish()
    }
}

/// Conversion entries actually observed by one opt-in pass.
///
/// `roots` and `closures` count conversion-call entries (failures included: a failed conversion
/// still ran). `recursive_references` and `no_body` are occurrences that did not convert and are
/// never part of the first two. Counts may exceed the record lists when a scope rolled its
/// subtree back: those conversions ran, they are just not reported as records.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConversionCounts {
    /// Root conversions entered by the pack's traversal.
    pub roots: usize,
    /// Closure conversions entered while printing.
    pub closures: usize,
    /// `NewFunction` occurrences that printed a `§§method(N)` recursive reference instead of a body.
    pub recursive_references: usize,
    /// `NewFunction` occurrences whose method has no body and printed an empty block.
    pub no_body: usize,
}

impl ConversionCounts {
    pub const EMPTY: ConversionCounts = ConversionCounts { roots: 0, closures: 0, recursive_references: 0, no_body: 0 };

    /// Conversions actually entered: roots plus closures. Recursive references and no-body
    /// occurrences are not conversions.
    pub fn conversions(&self) -> usize {
        self.roots + self.closures
    }
}

/// An in-pass recovery or fallback that changed how a body was produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassEvent {
    /// `deobfuscate` could not decode the body; conversion proceeded on the raw code.
    DecoderRecovery { method: usize },
    /// Both graph passes failed; the converted body is an empty list.
    CfgFallbackEmpty { method: usize },
    /// The body's bytecode is damaged: disassembly hit bytes it could not decode (an
    /// unknown opcode, or one whose operands were truncated), or `fix_jumps` dropped
    /// branches whose targets fell outside the code. Conversion proceeds on the
    /// normalized list — the same body text the legacy path prints — but the AST may not
    /// reflect the real program.
    DamagedBytecode { method: usize },
}

/// Coverage of one method within one pack's evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// At least one conversion instance succeeded (a root or a closure record); see
    /// `PackAst::bodies` and `PackAst::closures`.
    Converted,
    /// Conversion instances exist but every one failed (timeout or error); see `PackAst::bodies`
    /// for the error strings and `method::is_timeout_error` for timeout trips.
    Failed,
    /// The method index is beyond the ABC's method table: the driver asked about a method this
    /// ABC cannot answer for.
    OutOfRange,
    /// The method exists and its `body_of` entry is explicitly `None`, with a trustworthy
    /// absence decision: no body in the ABC, legitimately nothing to convert. The parser also
    /// initializes unparsed entries to `None`, so without trust this is [`Coverage::Unresolved`].
    NoBody,
    /// No conversion recorded and absence is trustworthy: not visited by this pack's traversal.
    NotVisited,
    /// No conversion recorded and absence is not trustworthy (old entries pass `false`): the
    /// driver must treat this as unresolved, not as evidence the method was skipped. The method
    /// table has no `body_of` entry at all — the body section did not answer for this method —
    /// so absence here is never evidence either way.
    Unresolved,
}

/// The coverage `method` has in this pack's evidence. Root instances and closure records both
/// count: a method that only ever appears as a closure is covered by its closure records.
pub fn coverage(abc: &super::Abc, ast: &super::script::PackAst<'_>, method: usize) -> Coverage {
    let converted = ast.bodies().iter().any(|b| b.method == method && b.result.as_ref().is_some_and(|r| r.is_ok()))
        || ast.closures().iter().any(|c| c.method == method && c.result.is_ok());
    if converted {
        return Coverage::Converted;
    }
    let attempted = ast.bodies().iter().any(|b| b.method == method) || ast.closures().iter().any(|c| c.method == method);
    if attempted {
        return Coverage::Failed;
    }
    if method >= abc.methods.len() {
        return Coverage::OutOfRange;
    }
    // An explicit `None` entry means "no body", but the parser also initializes unparsed entries
    // to `None`, so only a trustworthy absence decides between a legitimate NoBody and an
    // unresolved one. A missing index (the table is shorter than the method table) means the
    // body section did not answer for this method at all: unresolved either way. A method with a
    // body that this pass never converted is NotVisited only with a trustworthy absence too —
    // otherwise the driver must treat it as unresolved, not as evidence of a skip.
    match abc.body_of.get(method) {
        Some(None) if ast.absence_trustworthy() => return Coverage::NoBody,
        Some(Some(_)) if ast.absence_trustworthy() => {}
        _ => return Coverage::Unresolved,
    }
    Coverage::NotVisited
}

thread_local! {
    /// Fast boolean guard checked before touching `PASS`'s `RefCell`.
    static PASS_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Opt-in pass state; empty and inactive unless a pass guard is alive. The default
    /// conversion path only reads the `PASS_ACTIVE` flag and allocates nothing.
    static PASS: std::cell::RefCell<PassState> = std::cell::RefCell::new(PassState { active: false, bodies: Vec::new(), events: Vec::new(), print_panics: Vec::new(), root_print_panics: Vec::new(), open_body: None, next_body_id: 0, root_local: Vec::new(), open_closures: Vec::new(), closure_events: std::collections::HashMap::new() });
}

/// Whether an opt-in inspection pass is currently active on this thread.
#[inline]
pub(crate) fn is_active() -> bool {
    PASS_ACTIVE.with(|a| a.get())
}

/// The most recent root conversion instance's occurrence id, when any conversion completed: the
/// id a probe print of that instance's moved initializer values names. The pass's `bodies` are
/// drained only at the pass's end, after every probe has run.
pub(crate) fn last_body_id() -> Option<usize> {
    if !is_active() {
        return None;
    }
    PASS.with(|p| {
        let p = p.borrow();
        if !p.active {
            return None;
        }
        p.bodies.last().map(|b| b.id)
    })
}

/// The occurrence ID of the root conversion in flight, if any. Closure prints opened under it
/// name their root instance by this id. A probe print of a moved initializer value runs outside
/// any conversion, but its closures still belong to the initializer method's root instance — the
/// caller proves that id (the `BodyInstance` `note_body_entry` returned) and pins it here for the
/// probe's duration.
pub(crate) fn with_root_in_flight<R>(id: Option<usize>, f: impl FnOnce() -> R) -> R {
    if !is_active() {
        return f();
    }
    let prev = PASS.with(|p| {
        let mut p = p.borrow_mut();
        if !p.active {
            return None;
        }
        std::mem::replace(&mut p.open_body, id)
    });
    let r = f();
    PASS.with(|p| {
        let mut p = p.borrow_mut();
        if p.active {
            p.open_body = prev;
        }
    });
    r
}

/// The occurrence ID of the root conversion in flight, if any. Closure prints opened under it
/// name their root instance by this id.
pub(crate) fn root_in_flight() -> Option<usize> {
    if !is_active() {
        return None;
    }
    PASS.with(|p| {
        let p = p.borrow();
        if p.active {
            p.open_body
        } else {
            None
        }
    })
}

#[derive(Default)]
struct PassState {
    active: bool,
    bodies: Vec<BodyInstance>,
    /// The complete event log, in order.
    events: Vec<PassEvent>,
    print_panics: Vec<usize>,
    /// Root occurrence IDs whose own rendering panicked.
    root_print_panics: Vec<usize>,
    /// Occurrence ID of the root conversion in flight, so closure prints opened under it can
    /// name their root instance by id rather than by method identity.
    open_body: Option<usize>,
    /// Next root occurrence id; the entry order of the conversion.
    next_body_id: usize,
    /// Root-local events of the conversion in flight: events that fired outside any closure
    /// occurrence's print belong to the root instance; events inside a closure print belong to
    /// that closure's record. The complete log always carries everything.
    root_local: Vec<PassEvent>,
    /// The closure occurrence prints in flight, outermost first: `(occurrence id, NewFunction
    /// method)`. Events and print panics that fire during a closure's body print attach to the
    /// innermost open occurrence; everything outside any closure print belongs to the root
    /// instance in flight.
    open_closures: Vec<(usize, usize)>,
    /// Per-occurrence evidence collected so far, keyed by occurrence id. The drain merges it
    /// into the pass's closure records by id.
    closure_events: std::collections::HashMap<usize, ClosureEvents>,
}

/// Activates in-pass evidence collection for one pack; restores the previous state entirely when
/// dropped, unwind included: the active flag plus every collected record, so a failed pass cannot
/// leave evidence (or an open conversion mark) behind for the next one on this thread. The
/// default path never starts one.
pub(crate) struct Pass {
    prev: Option<PassState>,
    prev_active: bool,
}

impl Pass {
    pub(crate) fn start() -> Pass {
        let prev = PASS.with(|p| Some(std::mem::replace(&mut *p.borrow_mut(), PassState::active())));
        let prev_active = PASS_ACTIVE.with(|a| a.replace(true));
        Pass { prev, prev_active }
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        PASS_ACTIVE.with(|a| a.set(self.prev_active));
        if let Some(prev) = self.prev.take() {
            PASS.with(|p| *p.borrow_mut() = prev);
        }
    }
}

impl PassState {
    fn new() -> PassState {
        PassState { active: false, bodies: Vec::new(), events: Vec::new(), print_panics: Vec::new(), root_print_panics: Vec::new(), open_body: None, next_body_id: 0, root_local: Vec::new(), open_closures: Vec::new(), closure_events: std::collections::HashMap::new() }
    }

    /// A fresh, collecting state, as [`Pass::start`] installs it.
    fn active() -> PassState {
        PassState { active: true, ..PassState::new() }
    }
}

/// Records a root conversion entry. No-op outside an opt-in pass. The entry's occurrence id
/// stays open (as `open_body`) until the matching `note_body_result`, so closure prints opened
/// under this root name their root instance by id.
pub(crate) fn note_body_entry(owner: Owner, method: usize) {
    if !is_active() {
        return;
    }
    PASS.with(|p| {
        let mut p = p.borrow_mut();
        if !p.active {
            return;
        }
        let id = p.next_body_id;
        p.next_body_id += 1;
        p.open_body = Some(id);
        p.root_local.clear();
        p.bodies.push(BodyInstance { id, owner, method, result: None, events: Vec::new() });
    });
}

/// Fills the result of the most recent root conversion entry, attaching the root-local events:
/// the ones that fired outside any closure occurrence's print. Events fired while a closure's
/// body was printing belong to that closure's record; the complete log carries everything.
/// `convert_body` never re-enters itself, so the last entry is always the conversion in flight.
/// No-op outside an opt-in pass.
pub(crate) fn note_body_result(result: &Result<Converted, String>) {
    if !is_active() {
        return;
    }
    PASS.with(|p| {
        let mut p = p.borrow_mut();
        if !p.active {
            return;
        }
        p.open_body = None;
        let events = std::mem::take(&mut p.root_local);
        let result = Some(result.clone());
        if let Some(b) = p.bodies.last_mut() {
            b.result = result;
            b.events = events;
        }
    });
}

/// Records a recovery or fallback. No-op outside an opt-in pass. An event fired while a closure
/// occurrence's body is printing attaches to that occurrence's record; otherwise it is
/// root-local and attaches to the root instance in flight. The complete log always carries it.
pub(crate) fn note_event(event: PassEvent) {
    if !is_active() {
        return;
    }
    PASS.with(|p| {
        let mut p = p.borrow_mut();
        if !p.active {
            return;
        }
        if let Some(&(id, _)) = p.open_closures.last() {
            if let Some(c) = p.closure_events.get_mut(&id) {
                c.events.push(event);
            }
        } else if p.open_body.is_some() {
            p.root_local.push(event);
        }
        p.events.push(event);
    });
}

/// Records a printing panic for one method. No-op outside an opt-in pass. The panic is bound to
/// the occurrence whose print panicked: the closure occurrence in flight records it beside its
/// own events, and the pack log keeps it too.
pub(crate) fn note_print_panic(method: usize) {
    if !is_active() {
        return;
    }
    PASS.with(|p| {
        let mut p = p.borrow_mut();
        if !p.active {
            return;
        }
        // Keep the method-level log for diagnostics, and record a root occurrence only when
        // the current conversion or the cached conversion used for printing identifies it.
        p.print_panics.push(method);
        if let Some(&(id, _)) = p.open_closures.last() {
            if let Some(c) = p.closure_events.get_mut(&id) {
                c.print_panics.push(method);
            }
        } else {
            let root = p.open_body.and_then(|id| p.bodies.iter().find(|body| body.id == id))
                .or_else(|| p.bodies.iter().rev().find(|body| body.method == method));
            if let Some(id) = root.filter(|body| body.method == method).map(|body| body.id) {
                p.root_print_panics.push(id);
            }
        }
    });
}

/// Marks the closure occurrence `id` (converting `method`) as the innermost print in flight, so
/// events and print panics fired within its body print attribute to it.
pub(crate) fn open_closure_occurrence(id: usize, method: usize) {
    if !is_active() {
        return;
    }
    PASS.with(|p| {
        let mut p = p.borrow_mut();
        if !p.active {
            return;
        }
        p.closure_events.entry(id).or_insert(ClosureEvents { events: Vec::new(), print_panics: Vec::new() });
        p.open_closures.push((id, method));
    });
}

/// Ends the closure occurrence `id`'s print; the occurrence stack returns to its parent, and a
/// last-close returns the root-local event bound to the log's end.
pub(crate) fn close_closure_occurrence(id: usize) {
    if !is_active() {
        return;
    }
    PASS.with(|p| {
        let mut p = p.borrow_mut();
        if !p.active {
            return;
        }
        if p.open_closures.last().map(|&(i, _)| i) == Some(id) {
            p.open_closures.pop();
        }
    });
}

/// Per-closure-occurrence evidence: the recovery/fallback events and printing panics fired while
/// this occurrence's body printed, keyed by the occurrence's `ClosureRecord::id`.
#[derive(Debug, Clone)]
struct ClosureEvents {
    events: Vec<PassEvent>,
    print_panics: Vec<usize>,
}

/// Drains the collected evidence at the end of a pass. The fifth element is the root print
/// panics: the ones a root instance's own state may read (never a closure occurrence's).
pub(crate) fn take() -> (Vec<BodyInstance>, Vec<PassEvent>, Vec<usize>, Vec<usize>, std::collections::HashMap<usize, (Vec<PassEvent>, Vec<usize>)>) {
    PASS.with(|p| {
        let mut p = p.borrow_mut();
        let closures = p.closure_events.drain().map(|(id, c)| (id, (c.events, c.print_panics))).collect();
        (
            std::mem::take(&mut p.bodies),
            std::mem::take(&mut p.events),
            std::mem::take(&mut p.print_panics),
            std::mem::take(&mut p.root_print_panics),
            closures,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Evidence notes are inert without a pass guard: the default path must not collect.
    #[test]
    fn notes_outside_a_pass_collect_nothing() {
        note_body_entry(Owner::Script { script: 0 }, 1);
        note_event(PassEvent::CfgFallbackEmpty { method: 1 });
        note_print_panic(1);
        open_closure_occurrence(0, 1);
        close_closure_occurrence(0);
        let (bodies, events, panics, _root_panics, closure_evidence) = take();
        assert!(bodies.is_empty() && events.is_empty() && panics.is_empty() && closure_evidence.is_empty());
    }

    /// Inside a pass the notes record, `take` drains, and dropping the guard restores inactive.
    #[test]
    fn pass_collects_and_drains() {
        let _pass = Pass::start();
        note_body_entry(Owner::Script { script: 3 }, 7);
        note_event(PassEvent::DecoderRecovery { method: 7 });
        note_body_result(&Err("boom".into()));
        note_event(PassEvent::DecoderRecovery { method: 7 });
        note_print_panic(9);
        let (bodies, events, panics, _root_panics, closure_evidence) = take();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0].method, 7);
        assert!(bodies[0].result.as_ref().unwrap().is_err(), "the failure is the instance's own result");
        // Events within the conversion attach to the instance; the one fired after it only
        // stays in the complete log.
        assert_eq!(bodies[0].events, vec![PassEvent::DecoderRecovery { method: 7 }]);
        assert_eq!(bodies[0].state(), BodyState::Failed { timeout: false });
        assert_eq!(events, vec![PassEvent::DecoderRecovery { method: 7 }, PassEvent::DecoderRecovery { method: 7 }]);
        assert_eq!(panics, vec![9]);
        assert!(closure_evidence.is_empty(), "no closure print was open");
        assert!(PASS.with(|p| p.borrow().active), "the guard is still alive after a drain");
        drop(_pass);
        assert!(!PASS.with(|p| p.borrow().active));
    }

    /// An event and a print panic fired while a closure occurrence's print is open attach to
    /// that occurrence's evidence, the innermost one for nested prints, and the pack log keeps
    /// everything as well.
    #[test]
    fn events_and_panics_attach_to_the_open_closure_occurrence() {
        let _pass = Pass::start();
        note_body_entry(Owner::Script { script: 0 }, 1);
        // A nested closure print opens (outer id 0, inner id 1); the event fires inside the
        // innermost print.
        open_closure_occurrence(0, 5);
        open_closure_occurrence(1, 6);
        note_event(PassEvent::DecoderRecovery { method: 6 });
        note_print_panic(6);
        close_closure_occurrence(1);
        // Back at the outer closure's print.
        note_event(PassEvent::CfgFallbackEmpty { method: 5 });
        close_closure_occurrence(0);
        note_body_result(&Ok(dummy_converted()));
        let (bodies, events, panics, _root_panics, closure_evidence) = take();
        assert_eq!(events.len(), 2, "the complete log keeps both");
        assert_eq!(panics, vec![6], "the pack log keeps the print panic");
        assert_eq!(bodies.len(), 1);
        assert!(bodies[0].result.as_ref().unwrap().is_ok());
        assert_eq!(closure_evidence.len(), 2);
        let (inner_events, inner_panics) = closure_evidence.get(&1).unwrap();
        assert_eq!(**inner_events, vec![PassEvent::DecoderRecovery { method: 6 }], "the inner occurrence carries its own event");
        assert_eq!(**inner_panics, vec![6], "the print panic fired inside the inner print belongs to it");
        let (outer_events, outer_panics) = closure_evidence.get(&0).unwrap();
        assert_eq!(**outer_events, vec![PassEvent::CfgFallbackEmpty { method: 5 }], "the event after the inner close belongs to the outer print");
        assert!(outer_panics.is_empty());
        // The root instance's own events are only the root-local ones: both fired inside
        // closure prints, so the root keeps none, and the closure states classify from their
        // own records while the root's state stays Ok.
        assert!(bodies[0].events.is_empty(), "events inside closure prints are not root-local: {:?}", bodies[0].events);
        assert_eq!(bodies[0].state(), BodyState::Ok);
        // The closure's events arrive with the drain merged in by the caller; a print panic
        // degrades the occurrence even though a recovery event also fired inside it (the
        // degraded-AST signal outranks the clean one).
        let record = super::super::method::ClosureRecord {
            id: 1,
            parent: Some(0),
            root: 1,
            root_occurrence: Some(0),
            method: 6,
            node: None,
            result: Ok(dummy_converted()),
            events: inner_events.clone(),
            print_panics: inner_panics.clone(),
        };
        assert_eq!(record.state(), ClosureState::PrintPanic, "a print panic degrades the occurrence's state despite its recovery event");
        // Without the panic, the same recovery event alone classifies as degraded AST.
        let recovered = super::super::method::ClosureRecord { id: 1, parent: Some(0), root: 1, root_occurrence: Some(0), method: 6, node: None, result: Ok(dummy_converted()), events: inner_events.clone(), print_panics: Vec::new() };
        assert_eq!(recovered.state(), ClosureState::DecoderRecovered, "the occurrence's own recovery classifies its state");
        let clean = super::super::method::ClosureRecord { id: 0, parent: None, root: 1, root_occurrence: None, method: 5, node: None, result: Ok(dummy_converted()), events: Vec::new(), print_panics: Vec::new() };
        assert_eq!(clean.state(), ClosureState::Ok);
    }

    /// A root-local event (no closure print open) attaches to the root instance and classifies
    /// its state; a later root conversion starts with a fresh root-local buffer.
    #[test]
    fn root_local_events_reach_the_instance() {
        let _pass = Pass::start();
        note_body_entry(Owner::Script { script: 0 }, 1);
        note_event(PassEvent::CfgFallbackEmpty { method: 1 });
        note_body_result(&Ok(dummy_converted()));
        let (bodies, events, panics, _root_panics, closure_evidence) = take();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0].events, vec![PassEvent::CfgFallbackEmpty { method: 1 }], "the root-local event is the instance's own");
        assert_eq!(bodies[0].state(), BodyState::CfgFallbackEmpty);
        assert_eq!(events.len(), 1);
        assert!(panics.is_empty() && closure_evidence.is_empty());
        drop(_pass);
    }

    /// A probe print of a moved initializer value pins the producing root instance: its
    /// occurrences name that instance by id, and the pin ends with the closure.
    #[test]
    fn with_root_in_flight_pins_the_producing_instance() {
        let _pass = Pass::start();
        note_body_entry(Owner::Script { script: 0 }, 1);
        note_body_result(&Ok(dummy_converted()));
        assert_eq!(root_in_flight(), None, "no conversion is in flight after the result");
        let pinned = with_root_in_flight(Some(0), || root_in_flight());
        assert_eq!(pinned, Some(0), "the probe's closures see the producing instance");
        assert_eq!(root_in_flight(), None, "the pin ends with the closure");
        drop(_pass);
    }

    /// A pass that unwinds leaves no state behind: the guard's drop restores the previous state
    /// entirely, so collected bodies, events, panics, open occurrence marks and open-conversion
    /// starts cannot leak into the next pass on this thread.
    #[test]
    fn unwound_pass_leaves_no_state_behind() {
        {
            let _pass = Pass::start();
            note_body_entry(Owner::Script { script: 0 }, 1);
            open_closure_occurrence(0, 2);
            note_event(PassEvent::DecoderRecovery { method: 1 });
            note_print_panic(2);
            // No note_body_result, no close: simulate the unwind here by dropping the guard.
        }
        let (bodies, events, panics, _root_panics, closure_evidence) = take();
        assert!(bodies.is_empty() && events.is_empty() && panics.is_empty() && closure_evidence.is_empty(), "the dropped guard discarded the failed pass's evidence");
        assert!(!PASS.with(|p| p.borrow().active), "inactive after the drop");
        // The next pass on this thread starts clean.
        let _pass = Pass::start();
        note_body_entry(Owner::Script { script: 9 }, 8);
        note_body_result(&Ok(dummy_converted()));
        let (bodies, events, panics, _root_panics, closure_evidence) = take();
        assert_eq!(bodies.len(), 1, "the fresh pass only sees its own conversion");
        assert_eq!(bodies[0].method, 8);
        assert_eq!(bodies[0].state(), BodyState::Ok);
        assert!(events.is_empty() && panics.is_empty() && closure_evidence.is_empty());
        drop(_pass);
    }

    /// A recovered conversion is `DecoderRecovered`, a CFG fallback is `CfgFallbackEmpty`, and a
    /// timeout failure says so; an in-flight instance (unwound pass) is `InFlight`.
    #[test]
    fn body_states_classify_outcomes() {
        let owner = Owner::Script { script: 0 };
        let mut recovered = BodyInstance { id: 0, owner: owner.clone(), method: 1, result: Some(Ok(dummy_converted())), events: vec![PassEvent::DecoderRecovery { method: 1 }] };
        assert_eq!(recovered.state(), BodyState::DecoderRecovered);
        recovered.events = vec![PassEvent::CfgFallbackEmpty { method: 1 }, PassEvent::DecoderRecovery { method: 1 }];
        assert_eq!(recovered.state(), BodyState::CfgFallbackEmpty, "an empty fallback body has no usable AST");
        recovered.events = vec![];
        assert_eq!(recovered.state(), BodyState::Ok);
        let timed_out = BodyInstance { id: 0, owner: owner.clone(), method: 2, result: Some(Err("\u{0}timeout12".into())), events: vec![] };
        assert_eq!(timed_out.state(), BodyState::Failed { timeout: true });
        let failed = BodyInstance { id: 0, owner: owner.clone(), method: 3, result: Some(Err("decompilation failed".into())), events: vec![] };
        assert_eq!(failed.state(), BodyState::Failed { timeout: false });
        let in_flight = BodyInstance { id: 0, owner, method: 4, result: None, events: vec![] };
        assert_eq!(in_flight.state(), BodyState::InFlight);
    }

    fn dummy_converted() -> Converted {
        Converted { items: crate::abc::decomp::item::empty_list(), local_reg_names: std::collections::HashMap::new() }
    }
}
