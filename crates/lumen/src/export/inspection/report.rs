//! The generic report over a raw inventory: locations, diagnostics, coverage and the
//! `R`-generic pack/input/batch report shapes a driver fills. No cross-version matching or
//! comparison summaries live here; drivers build their own on top of these types.
//!
//! `abcs` holds the inventory's manifest (one entry per ABC tag, raw coordinates and
//! completeness); `packs` holds the report (one entry per script pack, the driver's statuses
//! and payloads). The two coverage fields are independent: `inventory_coverage` is the
//! manifest completeness, `ast_coverage` is what the AST-side pass covered.

use super::inventory::{AbcId, InputId, InputView, PackId, PackView};
use super::ObservedCounts;
use crate::export::batch::{BatchStats, Rounds};

/// Coordinates reserved for AST-specific identifiers. The raw inventory never fills them; the
/// AST stage's id types (`TraitOwner`, `TraitRef`, `BodyId`, `ClosureId`, defined under
/// `abc::decomp`) are converted into these — or replace this struct through a re-export — when
/// a driver attaches AST-side evidence to a diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct AstCoords {
    /// Owner of the node in the AST stage's id space.
    pub owner: u64,
    /// The node itself in that id space.
    pub node: u64,
}

/// The coarsest classification of where a diagnostic happened, matching the location kinds the
/// raw inventory can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    Input,
    Tag,
    Abc,
    Pack,
    Trait,
    Body,
    Closure,
}

/// The stable machine key of what a diagnostic found, covering the cases the raw inventory
/// records: SWF-level warnings, truncated tags, trailers, unparsable payloads, body-count/EOF
/// damage, out-of-range or duplicate method/body references, trailing data, and ABCs that
/// yield no packs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticKind {
    /// An entry of `Swf::warnings`.
    SwfWarning,
    /// The tag stream cut the tag off (`Tag::declared_len`/`error`).
    TagTruncated,
    /// Bytes after an End tag: root or nested trailer.
    TrailerBytes,
    /// The tag body is not a parsable ABC (bad header or payload).
    AbcParseFailed,
    /// Bytes after the last parsed item of an ABC.
    AbcTrailingData,
    /// The body section hit EOF mid-body.
    BodiesTruncated,
    /// A body or trait references a method outside `0..method_count`.
    MethodOutOfRange,
    /// A trait references a class outside `0..class_count`.
    ClassOutOfRange,
    /// A script/instance/class init references a method outside the pool.
    InitOutOfRange,
    /// A second (or later) body for a method that already has one.
    DuplicateMethodBody,
    /// The ABC parses but defines no scripts, so it yields no packs.
    ZeroPacks,
    /// A nested DefineSprite the reader could not traverse: a body too small for its
    /// id/frame-count header, a timeline cut off at the nesting depth limit, or a sprite
    /// timeline that never reached an End tag. The sprite's child tags were not walked.
    SpriteUntraversable,
    /// The input could not be read or parsed; the batch reports a synthesized input report.
    LoadFailed,
    /// The driver's plan phase panicked; the input's report stays partial.
    PlanPanicked,
    /// The plan's path/proof preparation could not establish a pack's path (conservative
    /// replay bounds or a preparation panic): the pack stays selectable, its path `None`.
    PlanPreparation,
    /// A pack's conversion (or the null print of it) panicked before any AST existed.
    ConversionPanic,
    /// A pack's AST existed but the inspect callback panicked.
    VisitorPanic,
    /// The pass completed with no usable AST. This covers failed conversions, empty CFG
    /// fallbacks, and empty passes whose absence evidence is untrusted.
    AstUnavailable,
    /// A method's conversion failed on the per-method timeout trip: no AST for that method.
    /// The report-side twin of [`crate::abc::decomp::inspection::DiagnosticKind::ConversionFailed`]
    /// with `timeout: true`.
    Timeout,
    /// A method's conversion failed for a reason other than the timeout trip: no AST for that
    /// method. The report-side twin of
    /// [`crate::abc::decomp::inspection::DiagnosticKind::ConversionFailed`] with `timeout: false`.
    ConversionFailed,
    /// The CFG passes gave up on a method and its converted body is an empty list: no usable
    /// AST for that method. The report-side twin of
    /// [`crate::abc::decomp::inspection::DiagnosticKind::CfgFallbackEmpty`].
    CfgFallbackEmpty,
    /// A method's AST was built from raw code after a decoder recovery: a degraded AST. The
    /// report-side twin of [`crate::abc::decomp::inspection::DiagnosticKind::DecoderRecovered`].
    DecoderRecovered,
    /// Rendering a method panicked and an error comment replaced its body in the printed text.
    /// The report-side twin of [`crate::abc::decomp::inspection::DiagnosticKind::PrintPanic`].
    PrintPanic,
    /// One method converted under more than one distinct owner in this pack; the method-keyed
    /// view keeps only the last conversion. The report-side twin of
    /// [`crate::abc::decomp::inspection::DiagnosticKind::AmbiguousOwnership`].
    AmbiguousOwnership,
    /// A selection id matched no pack: another input, another pass's stamp, an unknown ABC
    /// ordinal or an out-of-range script/pack.
    InvalidSelection,
    /// A driver-side finding the inventory does not classify.
    Other,
}

/// Where a diagnostic happened, from the coarsest location (the input) down to a closure.
/// Ordering follows the variant order (input before tag before ABC ...), so sorted diagnostics
/// read top-down and are byte-identical across passes and thread counts.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Location {
    Input { input: InputId },
    Tag { input: InputId, tag_path: Vec<usize> },
    Abc { input: InputId, tag_path: Vec<usize>, abc: u32 },
    Pack { input: InputId, tag_path: Vec<usize>, abc: u32, script: usize, pack: usize },
    Trait { input: InputId, tag_path: Vec<usize>, abc: u32, script: usize, pack: usize, trait_index: usize, ast: Option<AstCoords> },
    Body { input: InputId, tag_path: Vec<usize>, abc: u32, method: usize, body: Option<usize>, ast: Option<AstCoords> },
    Closure { input: InputId, tag_path: Vec<usize>, abc: u32, method: usize, body: usize, closure: usize, ast: Option<AstCoords> },
}

impl Location {
    pub fn input(input: InputId) -> Location {
        Location::Input { input }
    }

    pub fn tag(input: InputId, tag_path: Vec<usize>) -> Location {
        Location::Tag { input, tag_path }
    }

    pub fn abc(input: InputId, tag_path: Vec<usize>, abc: u32) -> Location {
        Location::Abc { input, tag_path, abc }
    }

    pub fn pack(input: InputId, tag_path: Vec<usize>, abc: u32, script: usize, pack: usize) -> Location {
        Location::Pack { input, tag_path, abc, script, pack }
    }

    pub fn trait_at(input: InputId, tag_path: Vec<usize>, abc: u32, script: usize, pack: usize, trait_index: usize, ast: Option<AstCoords>) -> Location {
        Location::Trait { input, tag_path, abc, script, pack, trait_index, ast }
    }

    pub fn body(input: InputId, tag_path: Vec<usize>, abc: u32, method: usize, body: Option<usize>, ast: Option<AstCoords>) -> Location {
        Location::Body { input, tag_path, abc, method, body, ast }
    }

    pub fn closure(input: InputId, tag_path: Vec<usize>, abc: u32, method: usize, body: usize, closure: usize, ast: Option<AstCoords>) -> Location {
        Location::Closure { input, tag_path, abc, method, body, closure, ast }
    }

    /// The stage this location belongs to.
    pub fn stage(&self) -> Stage {
        match self {
            Location::Input { .. } => Stage::Input,
            Location::Tag { .. } => Stage::Tag,
            Location::Abc { .. } => Stage::Abc,
            Location::Pack { .. } => Stage::Pack,
            Location::Trait { .. } => Stage::Trait,
            Location::Body { .. } => Stage::Body,
            Location::Closure { .. } => Stage::Closure,
        }
    }

    /// The input every location carries.
    pub fn input_id(&self) -> InputId {
        match self {
            Location::Input { input }
            | Location::Tag { input, .. }
            | Location::Abc { input, .. }
            | Location::Pack { input, .. }
            | Location::Trait { input, .. }
            | Location::Body { input, .. }
            | Location::Closure { input, .. } => *input,
        }
    }
}

/// The scheduler/driver phase a diagnostic belongs to, alongside the [`Stage`] location
/// granularity: two diagnostics at the same pack can come from different phases (the parse's
/// structural evidence vs the execution's conversion), and the phase is the machine key that
/// tells them apart. Ordering follows the variant order, so sorted diagnostics read in run
/// order (Load, Parse, Plan, Convert, Finalize, Inspect) and are byte-identical across
/// passes and thread counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticPhase {
    /// Reading the input bytes (`std::fs::read`) failed or was disturbed.
    Load,
    /// The SWF or an ABC was parsed; the raw inventory's diagnostics default to this phase,
    /// so its call sites need no phase argument.
    Parse,
    /// The driver's planning: selection matching, path resolution, the safety proof.
    Plan,
    /// A pack's conversion (or its null-writer dry run) failed or degraded.
    Convert,
    /// Finishing the AST pass or the report exposed evidence such as rendering failure or ambiguous ownership.
    Finalize,
    /// The caller's inspect callback ran and panicked.
    /// The report still carries the coverage of the completed AST pass.
    Inspect,
}

impl Default for DiagnosticPhase {
    fn default() -> DiagnosticPhase {
        DiagnosticPhase::Parse
    }
}

/// One finding, pinned to a [`Location`] and a [`DiagnosticPhase`]. `kind` is the stable
/// machine key, `message` is for humans; ordering is by location, then stage, then kind,
/// then message, so reports are deterministic regardless of phase annotation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub location: Location,
    pub stage: Stage,
    pub kind: DiagnosticKind,
    pub phase: DiagnosticPhase,
    pub message: String,
}

impl Diagnostic {
    /// A diagnostic in the default phase ([`DiagnosticPhase::Parse`]): the shape every raw
    /// inventory call site already uses, so its callers are untouched.
    pub fn new(stage: Stage, kind: DiagnosticKind, location: Location, message: impl Into<String>) -> Diagnostic {
        Diagnostic { location, stage, kind, phase: DiagnosticPhase::Parse, message: message.into() }
    }

    /// Re-pins this diagnostic to another phase (builder form), e.g. a conversion failure
    /// recorded by the execution phase: `diag.with_phase(DiagnosticPhase::Convert)`.
    pub fn with_phase(mut self, phase: DiagnosticPhase) -> Diagnostic {
        self.phase = phase;
        self
    }
}

impl Ord for Diagnostic {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (&self.location, &self.stage, &self.kind, &self.phase, &self.message).cmp(&(&other.location, &other.stage, &other.kind, &other.phase, &other.message))
    }
}
impl PartialOrd for Diagnostic {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// What a pass covered, at the granularity the report carries. `inventory_coverage` reports
/// the manifest (intact stream, every ABC parsed); `ast_coverage` reports the AST-side pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Coverage {
    /// Everything in scope was looked at.
    Complete,
    /// Some of it was looked at.
    Partial,
    /// A pass ran but did not track what it covered.
    #[default]
    Unknown,
    /// No inspection pass has run; only the raw inventory exists.
    NotRequested,
}

impl Coverage {
    /// Folds the coverages of several inputs for a batch-level field. `NotRequested` is not a
    /// finding: an input that requested nothing is ignored, so only-NotRequested (or empty)
    /// folds to `NotRequested`, any `Partial` degrades to `Partial`, any `Unknown` makes the
    /// fold `Unknown`, and otherwise an all-`Complete` fold is `Complete`.
    pub fn fold<'a>(covs: impl IntoIterator<Item = &'a Coverage>) -> Coverage {
        let mut any_partial = false;
        let mut any_unknown = false;
        let mut any_complete = false;
        let mut any_requested = false;
        for c in covs {
            match c {
                Coverage::Partial => {
                    any_partial = true;
                    any_requested = true;
                }
                Coverage::Unknown => {
                    any_unknown = true;
                    any_requested = true;
                }
                Coverage::Complete => {
                    any_complete = true;
                    any_requested = true;
                }
                Coverage::NotRequested => {}
            }
        }
        if any_partial {
            return Coverage::Partial;
        }
        if !any_requested {
            return Coverage::NotRequested;
        }
        if any_unknown {
            return Coverage::Unknown;
        }
        if any_complete {
            return Coverage::Complete;
        }
        Coverage::NotRequested
    }
}

/// The stable identity of an input, borrowed form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputIdentity<'a> {
    pub id: InputId,
    pub key: &'a str,
}

/// The owned form, for reports that outlive the inventory view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedInputIdentity {
    pub id: InputId,
    pub key: String,
}

impl OwnedInputIdentity {
    pub fn new(id: InputId, key: impl Into<String>) -> OwnedInputIdentity {
        OwnedInputIdentity { id, key: key.into() }
    }
}

/// Where a pack stands in a driver's plan. The driver sets these; the raw inventory starts
/// every pack at `Pending`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum PackStatus {
    /// Received from the inventory, no decision yet.
    #[default]
    Pending,
    /// Chosen for work.
    Selected,
    /// Deliberately not worked on.
    Skipped,
    /// Rejected by the driver (dedup, filter, safety proof).
    Rejected,
    /// Worked on successfully.
    Done,
    /// Worked on and failed.
    Failed,
}

/// The report of one script pack. `R` is the payload an inspection pass produces for the pack;
/// the raw inventory leaves `value: None` until stage 2's pass fills it. `path` is the pack's
/// final `.as` path relative to the scripts folder, `None` before the planning safety proof
/// has established it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackReport<R> {
    pub id: PackId,
    pub path: Option<String>,
    pub status: PackStatus,
    /// What the AST-side pass covered for this pack.
    pub ast_coverage: Coverage,
    pub value: Option<R>,
}

impl<R> PackReport<R> {
    /// The raw pack entry: id only, pending, no AST pass, no path yet.
    pub fn raw(view: &PackView) -> PackReport<()> {
        PackReport { id: view.id(), path: None, status: PackStatus::Pending, ast_coverage: Coverage::NotRequested, value: None }
    }

    pub fn map<S>(self, mut f: impl FnMut(R) -> S) -> PackReport<S> {
        PackReport { id: self.id, path: self.path, status: self.status, ast_coverage: self.ast_coverage, value: self.value.map(&mut f) }
    }
}

/// The manifest entry of one ABC tag: raw coordinates and completeness, no `R`. The tag path
/// lives in `abc.tag_path`; method bodies are read through the parsed ABC, not duplicated here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbcReport {
    pub abc: AbcId,
    pub tag_code: u16,
    /// The DoABC2 name, when the tag carries one.
    pub name: Option<String>,
    /// Whether the payload parsed; failed tags keep only their raw bytes.
    pub parse_ok: bool,
    /// Scripts of the parsed ABC (0 when it did not parse).
    pub scripts: usize,
    /// Packs the inventory enumerated for it.
    pub packs: usize,
    /// The manifest completeness of this tag.
    pub coverage: Coverage,
}

/// The typed work counters of one driver run: the read/parse rounds after entering the driver
/// and the conversion evidence of the executed packs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InspectionStats {
    /// Read/parse rounds after entering the driver: reads of input bytes, `Swf::parse` calls
    /// and ABCs parsed. A serial run reads nothing and parses no SWF (the `Exporter` already
    /// holds its SWF); its single ABC decode round is the inventory build inside the driver.
    pub rounds: Rounds,
    /// Conversion evidence of the executed packs: the opt-in passes' entered root and closure
    /// conversions, plus the packs whose conversion panicked before reporting evidence.
    pub conversions: ObservedCounts,
}

/// The report of one input: identity, the ABC manifest, the pack reports, the two
/// independent coverages, the typed work counters, and the merged diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputReport<R> {
    pub identity: OwnedInputIdentity,
    pub abcs: Vec<AbcReport>,
    pub packs: Vec<PackReport<R>>,
    /// The manifest completeness of the input.
    pub inventory_coverage: Coverage,
    /// What the AST-side pass covered for this input; `NotRequested` on a raw report.
    pub ast_coverage: Coverage,
    /// The typed work counters of the driver run; `None` on a raw report.
    pub stats: Option<InspectionStats>,
    pub diagnostics: Vec<Diagnostic>,
}

impl<R> InputReport<R> {
    pub fn map<S>(self, mut f: impl FnMut(R) -> S) -> InputReport<S> {
        InputReport {
            identity: self.identity,
            abcs: self.abcs,
            packs: self.packs.into_iter().map(|p| p.map(&mut f)).collect(),
            inventory_coverage: self.inventory_coverage,
            ast_coverage: self.ast_coverage,
            stats: self.stats,
            diagnostics: self.diagnostics,
        }
    }
}

/// The report of a batch of inputs, in the order the driver hands them in. Diagnostics, stats
/// and coverages stay on the [`InputReport`] they belong to; the batch level folds the two
/// coverages and carries the scheduler's own phase statistics.
#[derive(Debug)]
pub struct BatchInspectionReport<R> {
    pub inputs: Vec<InputReport<R>>,
    pub inventory_coverage: Coverage,
    pub ast_coverage: Coverage,
    /// The batch run's scheduler statistics (rounds per phase, durations, per-input outcomes).
    /// `None` on a raw report, which never scheduled anything.
    pub batch: Option<BatchStats>,
}

impl<R> BatchInspectionReport<R> {
    pub fn map<S>(self, mut f: impl FnMut(R) -> S) -> BatchInspectionReport<S> {
        BatchInspectionReport {
            inputs: self.inputs.into_iter().map(|i| i.map(&mut f)).collect(),
            inventory_coverage: self.inventory_coverage,
            ast_coverage: self.ast_coverage,
            batch: self.batch,
        }
    }
}

/// The raw-inventory report builders: `R = ()`, every pack `Pending` with `path: None` and
/// `ast_coverage: NotRequested`, diagnostics exactly what the inventory collected,
/// deterministically sorted.
pub mod raw {
    use super::*;

    /// The raw report of one input: one manifest entry per ABC tag, one raw pack entry per
    /// pack, the inventory's diagnostics, the manifest coverage, no AST pass.
    pub fn input_report(inv: &InputView) -> InputReport<()> {
        let mut diagnostics = inv.diagnostics().to_vec();
        diagnostics.sort();
        let abcs = inv.abcs().into_iter().map(|view| AbcReport {
            abc: view.id().clone(),
            tag_code: view.tag_code(),
            name: view.name().map(str::to_owned),
            parse_ok: view.abc().is_some(),
            scripts: view.abc().map(|a| a.scripts.len()).unwrap_or(0),
            packs: view.pack_count(),
            coverage: view.coverage(),
        }).collect();
        let packs = inv.packs().into_iter().map(|p| PackReport::<()>::raw(&p)).collect();
        InputReport { identity: OwnedInputIdentity::new(inv.identity().id, inv.identity().key), abcs, packs, inventory_coverage: inv.coverage(), ast_coverage: Coverage::NotRequested, stats: None, diagnostics }
    }

    /// The raw report of a batch of inventories, in the given order. Each input keeps its own
    /// diagnostics; the batch level only folds the manifest coverage.
    pub fn batch_report<'a>(invs: impl IntoIterator<Item = &'a InputView<'a>>) -> BatchInspectionReport<()> {
        let mut inputs = Vec::new();
        for inv in invs {
            inputs.push(input_report(inv));
        }
        BatchInspectionReport { inventory_coverage: Coverage::fold(inputs.iter().map(|i| &i.inventory_coverage)), ast_coverage: Coverage::fold(inputs.iter().map(|i| &i.ast_coverage)), inputs, batch: None }
    }

    /// The synthesized report of one input that failed before its inventory was built:
    /// identity, one `LoadFailed` diagnostic, unknown manifest coverage, no AST pass.
    pub fn load_failed<R>(id: InputId, key: &str, message: impl Into<String>) -> InputReport<R> {
        InputReport {
            identity: OwnedInputIdentity::new(id, key),
            abcs: Vec::new(),
            packs: Vec::new(),
            inventory_coverage: Coverage::Unknown,
            ast_coverage: Coverage::NotRequested,
            stats: None,
            diagnostics: vec![Diagnostic::new(Stage::Input, DiagnosticKind::LoadFailed, Location::input(id), message)],
        }
    }
}
